//! Enclave side of the Enclave link: answers one request per connection.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncWrite},
    runtime::Handle,
    sync::Semaphore,
    time::timeout,
};
use tracing::info;

use crate::{
    EnclaveFailure, EnclaveRequest, EnclaveResponse, Frame, Server, TransportError, TransportResult,
};

/// Deadline for receiving a complete request frame from the host.
///
/// Must be generous enough to cover large [`EnclaveRequest::Prove`] payloads,
/// which include the full preimage bundle and can be many megabytes over vsock.
/// A single timeout applies to all request types because the request type is
/// unknown until the frame has been fully read.
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// RAII cancellation guard that signals an in-flight blocking proof to stop if the caller drops
/// the request future before completion.
#[derive(Debug)]
pub struct ProofCancellation {
    cancelled: Arc<AtomicBool>,
    armed: bool,
}

impl ProofCancellation {
    /// Create an armed cancellation guard.
    #[must_use]
    pub fn new() -> Self {
        Self { cancelled: Arc::new(AtomicBool::new(false)), armed: true }
    }

    /// Clone the shared cancellation flag checked by the blocking proof task.
    #[must_use]
    pub fn flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancelled)
    }

    /// Disarm the guard once the blocking proof has finished normally.
    pub const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Default for ProofCancellation {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ProofCancellation {
    fn drop(&mut self) {
        if self.armed {
            self.cancelled.store(true, Ordering::Relaxed);
        }
    }
}

/// Answers Enclave link requests with one enclave [`Server`].
#[derive(Debug, Clone)]
pub struct EnclaveHandler {
    server: Arc<Server>,
    prove_semaphore: Arc<Semaphore>,
}

impl EnclaveHandler {
    /// Maximum number of concurrent proof executions inside the enclave.
    pub const MAX_CONCURRENT_PROOFS: usize = 1;

    /// Create a handler backed by the given server.
    pub fn new(server: Arc<Server>) -> Self {
        Self { server, prove_semaphore: Arc::new(Semaphore::new(Self::MAX_CONCURRENT_PROOFS)) }
    }

    /// Returns true if a proof is currently executing on this handler.
    #[must_use]
    pub fn is_proving(&self) -> bool {
        self.prove_semaphore.available_permits() == 0
    }

    /// Reads one request from `stream`, runs it, and writes the response.
    pub async fn serve(
        &self,
        mut stream: impl AsyncRead + AsyncWrite + Unpin,
    ) -> TransportResult<()> {
        let request: EnclaveRequest = timeout(REQUEST_READ_TIMEOUT, Frame::read(&mut stream))
            .await
            .map_err(|_| TransportError::Timeout)??;
        let response = self.respond(request).await;
        Frame::write(&mut stream, &response).await
    }

    async fn respond(&self, request: EnclaveRequest) -> EnclaveResponse {
        if let Err(failure) = request.validate() {
            return EnclaveResponse::Failure(failure);
        }

        match request {
            EnclaveRequest::Prove(preimages) => {
                let preimage_count = preimages.len();
                let total_value_bytes: usize = preimages.iter().map(|(_, v)| v.len()).sum();
                info!(
                    preimage_count = preimage_count,
                    total_value_bytes = total_value_bytes,
                    "received prove request"
                );
                let Ok(permit) = Arc::clone(&self.prove_semaphore).try_acquire_owned() else {
                    drop(preimages);
                    return EnclaveResponse::Failure(EnclaveFailure::Proof(
                        "enclave busy: another proof is already in progress".into(),
                    ));
                };
                let server = Arc::clone(&self.server);
                let handle = Handle::current();
                let mut cancel = ProofCancellation::new();
                let cancel_flag = cancel.flag();
                let result = tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    handle.block_on(server.prove_cancellable(preimages, cancel_flag))
                })
                .await;
                cancel.disarm();
                match result {
                    Ok(Ok(result)) => EnclaveResponse::Prove(Box::new(result)),
                    Ok(Err(e)) => EnclaveResponse::Failure(EnclaveFailure::Proof(e.to_string())),
                    Err(e) => EnclaveResponse::Failure(EnclaveFailure::Proof(format!(
                        "proof task failed: {e}"
                    ))),
                }
            }
            EnclaveRequest::SignerPublicKey => {
                info!("received signer public key request");
                EnclaveResponse::SignerPublicKey(self.server.signer_public_key())
            }
            EnclaveRequest::SignerAttestation { user_data, nonce } => {
                info!(
                    has_nonce = nonce.is_some(),
                    has_user_data = user_data.is_some(),
                    "received signer attestation request"
                );
                // NSM calls are blocking FFI. `spawn_blocking` keeps them off the async
                // executor on both multi-thread and current-thread runtimes.
                let server = Arc::clone(&self.server);
                match tokio::task::spawn_blocking(move || {
                    server.signer_attestation(user_data, nonce)
                })
                .await
                {
                    Ok(Ok(doc)) => EnclaveResponse::SignerAttestation(doc),
                    Ok(Err(e)) => {
                        EnclaveResponse::Failure(EnclaveFailure::Attestation(e.to_string()))
                    }
                    Err(e) => EnclaveResponse::Failure(EnclaveFailure::Attestation(format!(
                        "attestation task failed: {e}"
                    ))),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::keccak256;
    use base_proof_preimage::{PreimageKey, PreimageKeyType};
    use tokio::io::duplex;

    use super::*;

    async fn round_trip(request: EnclaveRequest) -> EnclaveResponse {
        let handler = EnclaveHandler::new(Arc::new(Server::new_local().unwrap()));
        let (mut host, enclave) = duplex(64 * 1024);
        let serve = tokio::spawn(async move { handler.serve(enclave).await });
        Frame::write(&mut host, &request).await.unwrap();
        let response = Frame::read(&mut host).await.unwrap();
        serve.await.unwrap().unwrap();
        response
    }

    #[tokio::test]
    async fn oversized_nonce_is_rejected_as_invalid_request() {
        let response = round_trip(EnclaveRequest::SignerAttestation {
            user_data: None,
            nonce: Some(vec![0; EnclaveRequest::MAX_NONCE_BYTES + 1]),
        })
        .await;
        assert!(matches!(response, EnclaveResponse::Failure(EnclaveFailure::InvalidRequest(_))));
    }

    #[tokio::test]
    async fn nonce_at_limit_reaches_nsm() {
        // Outside a Nitro enclave the NSM is unavailable, so a request that passes
        // the limit check fails at attestation instead.
        let response = round_trip(EnclaveRequest::SignerAttestation {
            user_data: Some(vec![0; EnclaveRequest::MAX_USER_DATA_BYTES]),
            nonce: Some(vec![0; EnclaveRequest::MAX_NONCE_BYTES]),
        })
        .await;
        assert!(matches!(response, EnclaveResponse::Failure(EnclaveFailure::Attestation(_))));
    }

    fn cpu_heavy_preimages(count: usize, value_size: usize) -> Vec<(PreimageKey, Vec<u8>)> {
        (0..count)
            .map(|i| {
                let mut value = vec![0u8; value_size];
                value[..8].copy_from_slice(&(i as u64).to_le_bytes());
                let key = PreimageKey::new(keccak256(&value).0, PreimageKeyType::Keccak256);
                (key, value)
            })
            .collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn signer_public_key_remains_responsive_during_cpu_bound_prove() {
        let handler = EnclaveHandler::new(Arc::new(Server::new_local().unwrap()));
        // Enough valid Keccak256 preimages to keep the blocking proof thread hashing while we
        // exercise the single Tokio worker thread with SignerPublicKey and a concurrent Prove.
        let preimages = cpu_heavy_preimages(256, 32 * 1024);

        let prove_handler = handler.clone();
        let (mut prove_host, prove_enclave) = duplex(1024 * 1024);
        let prove_task = tokio::spawn(async move { prove_handler.serve(prove_enclave).await });
        Frame::write(&mut prove_host, &EnclaveRequest::Prove(preimages)).await.unwrap();

        // Wait until the proof has acquired the permit and is actively executing.
        let start = tokio::time::Instant::now();
        while !handler.is_proving() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "timed out waiting for prove to start"
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        // On a 1-worker runtime, SignerPublicKey can only succeed while proving if the proof is
        // isolated off the async worker thread.
        let key_handler = handler.clone();
        let (mut key_host, key_enclave) = duplex(64 * 1024);
        let key_task = tokio::spawn(async move { key_handler.serve(key_enclave).await });
        Frame::write(&mut key_host, &EnclaveRequest::SignerPublicKey).await.unwrap();
        let key_response: EnclaveResponse =
            timeout(Duration::from_secs(2), Frame::read(&mut key_host)).await.unwrap().unwrap();
        assert!(matches!(key_response, EnclaveResponse::SignerPublicKey(k) if k.len() == 65));
        key_task.await.unwrap().unwrap();

        let prove_response: EnclaveResponse =
            timeout(Duration::from_secs(10), Frame::read(&mut prove_host)).await.unwrap().unwrap();
        assert!(matches!(prove_response, EnclaveResponse::Failure(EnclaveFailure::Proof(_))));
        prove_task.await.unwrap().unwrap();
        assert!(!handler.is_proving());
    }

    #[tokio::test]
    async fn concurrent_prove_is_rejected_immediately_as_busy() {
        let handler = EnclaveHandler::new(Arc::new(Server::new_local().unwrap()));
        let held_permit = Arc::clone(&handler.prove_semaphore).try_acquire_owned().unwrap();

        let (mut host, enclave) = duplex(64 * 1024);
        let busy_handler = handler.clone();
        let serve = tokio::spawn(async move { busy_handler.serve(enclave).await });
        Frame::write(&mut host, &EnclaveRequest::Prove(Vec::new())).await.unwrap();

        let response: EnclaveResponse =
            timeout(Duration::from_secs(2), Frame::read(&mut host)).await.unwrap().unwrap();
        assert!(
            matches!(response, EnclaveResponse::Failure(EnclaveFailure::Proof(ref msg)) if msg.contains("busy")),
            "expected busy rejection, got {response:?}"
        );
        serve.await.unwrap().unwrap();

        drop(held_permit);
        assert!(!handler.is_proving());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn dropping_serve_cancels_blocking_prove_and_releases_permit_on_exit() {
        let handler = EnclaveHandler::new(Arc::new(Server::new_local().unwrap()));
        let preimages = cpu_heavy_preimages(512, 32 * 1024);

        let prove_handler = handler.clone();
        let (mut prove_host, prove_enclave) = duplex(1024 * 1024);
        let prove_task = tokio::spawn(async move { prove_handler.serve(prove_enclave).await });
        Frame::write(&mut prove_host, &EnclaveRequest::Prove(preimages)).await.unwrap();

        let start = tokio::time::Instant::now();
        while !handler.is_proving() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "timed out waiting for prove to start"
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        // Abort the async serve task; ProofCancellation signals the blocking thread to stop,
        // and the permit is released only once the blocking thread actually exits.
        prove_task.abort();
        let _ = prove_task.await;

        let cancel_start = tokio::time::Instant::now();
        while handler.is_proving() {
            assert!(
                cancel_start.elapsed() < Duration::from_secs(5),
                "blocking proof did not release permit after cancellation"
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}
