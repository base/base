//! Enclave side of the Enclave link: answers one request per connection.

use std::{sync::Arc, time::Duration};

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

/// Answers Enclave link requests with one enclave [`Server`].
#[derive(Debug, Clone)]
pub struct EnclaveHandler {
    server: Arc<Server>,
    max_frame_bytes: usize,
    prove_semaphore: Arc<Semaphore>,
}

impl EnclaveHandler {
    /// Maximum number of concurrent proof executions inside the enclave.
    pub const MAX_CONCURRENT_PROOFS: usize = 1;

    /// Create a handler backed by the given server with the default frame size limit.
    pub fn new(server: Arc<Server>) -> Self {
        Self::with_max_frame_bytes(server, Frame::default_max_frame_bytes())
    }

    /// Create a handler backed by the given server and explicit frame size limit.
    pub fn with_max_frame_bytes(server: Arc<Server>, max_frame_bytes: usize) -> Self {
        Self {
            server,
            max_frame_bytes,
            prove_semaphore: Arc::new(Semaphore::new(Self::MAX_CONCURRENT_PROOFS)),
        }
    }

    /// Configured maximum request frame size in bytes.
    #[must_use]
    pub const fn max_frame_bytes(&self) -> usize {
        self.max_frame_bytes
    }

    /// Reads one request from `stream`, runs it, and writes the response.
    pub async fn serve(
        &self,
        mut stream: impl AsyncRead + AsyncWrite + Unpin,
    ) -> TransportResult<()> {
        let request: EnclaveRequest = timeout(
            REQUEST_READ_TIMEOUT,
            Frame::read_with_limit(&mut stream, self.max_frame_bytes),
        )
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
                let Ok(_permit) = Arc::clone(&self.prove_semaphore).acquire_owned().await else {
                    return EnclaveResponse::Failure(EnclaveFailure::Proof(
                        "prove semaphore closed".into(),
                    ));
                };
                let server = Arc::clone(&self.server);
                let handle = Handle::current();
                match tokio::task::spawn_blocking(move || handle.block_on(server.prove(preimages)))
                    .await
                {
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

    #[tokio::test]
    async fn signer_public_key_remains_responsive_while_prove_permit_is_held() {
        let handler = EnclaveHandler::new(Arc::new(Server::new_local().unwrap()));

        // Hold the sole prove permit to simulate an in-flight proof.
        let held_permit = Arc::clone(&handler.prove_semaphore).acquire_owned().await.unwrap();

        // Start a Prove request that must wait on the semaphore.
        let prove_handler = handler.clone();
        let (mut prove_host, prove_enclave) = duplex(64 * 1024);
        let prove_task = tokio::spawn(async move { prove_handler.serve(prove_enclave).await });
        Frame::write(&mut prove_host, &EnclaveRequest::Prove(Vec::new())).await.unwrap();

        // Yield so the prove task reaches the semaphore wait.
        tokio::task::yield_now().await;

        // SignerPublicKey must still respond promptly while Prove is blocked on the semaphore.
        let key_handler = handler.clone();
        let (mut key_host, key_enclave) = duplex(64 * 1024);
        let key_task = tokio::spawn(async move { key_handler.serve(key_enclave).await });
        Frame::write(&mut key_host, &EnclaveRequest::SignerPublicKey).await.unwrap();
        let key_response: EnclaveResponse =
            timeout(Duration::from_secs(2), Frame::read(&mut key_host)).await.unwrap().unwrap();
        assert!(matches!(key_response, EnclaveResponse::SignerPublicKey(k) if k.len() == 65));
        key_task.await.unwrap().unwrap();

        // Prove should still be waiting until the permit is released.
        assert!(!prove_task.is_finished());

        drop(held_permit);
        let prove_response: EnclaveResponse =
            timeout(Duration::from_secs(2), Frame::read(&mut prove_host)).await.unwrap().unwrap();
        assert!(matches!(prove_response, EnclaveResponse::Failure(EnclaveFailure::Proof(_))));
        prove_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn handler_enforces_configured_max_frame_bytes() {
        let handler =
            EnclaveHandler::with_max_frame_bytes(Arc::new(Server::new_local().unwrap()), 16);
        let (mut host, enclave) = duplex(64 * 1024);
        let serve = tokio::spawn(async move { handler.serve(enclave).await });

        let oversized =
            EnclaveRequest::SignerAttestation { user_data: Some(vec![0u8; 64]), nonce: None };
        // Ignore write error if the enclave closes early on rejecting the header.
        let _ = Frame::write(&mut host, &oversized).await;

        let err = serve.await.unwrap().unwrap_err();
        assert!(matches!(err, TransportError::FrameTooLarge { max: 16, .. }));
    }
}
