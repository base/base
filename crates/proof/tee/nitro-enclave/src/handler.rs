//! Enclave side of the Enclave link: answers one request per connection.

use std::{sync::Arc, time::Duration};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::Semaphore,
    time::{Instant, timeout, timeout_at},
};
use tracing::{debug, info, warn};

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

/// Maximum idle gap between payload reads once the 8-byte frame header has arrived.
///
/// By the time the header is written, the host has already serialized the payload in RAM and
/// streams continuously over vsock. Bounding post-header stalls prevents a wedged peer from
/// holding the large-request gate for the full [`REQUEST_READ_TIMEOUT`].
const REQUEST_READ_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Deadline for writing a complete response frame back to the host.
///
/// Enclave responses (`ProofResult`, public key, attestation) are small, so a
/// stalled peer must not hold a connection task open indefinitely.
const RESPONSE_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// Total deadline for writing a typed rejection frame and shutting down the write half.
const REJECTION_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum time to linger-drain incoming bytes after shutting down the write half on a rejection,
/// so `close()` does not trigger a socket reset while unread payload bytes remain in the RX buffer.
const REJECTION_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);

/// Maximum incoming bytes to discard during rejection linger-drain. Larger than the client's
/// throttled write yield interval (`896 KiB`) so the host polls the rejection frame and closes its
/// end before this cap is reached.
const REJECTION_MAX_DRAIN_BYTES: usize = 4 * 1024 * 1024;

/// Answers Enclave link requests with one enclave [`Server`].
#[derive(Debug, Clone)]
pub struct EnclaveHandler {
    server: Arc<Server>,
    max_frame_bytes: usize,
    large_request_permit: Arc<Semaphore>,
}

impl EnclaveHandler {
    /// Requests up to this payload size bypass the single large-request gate so control requests
    /// (`SignerPublicKey`, `SignerAttestation`) stay responsive while a large `Prove` request is
    /// streaming or executing.
    pub const CONTROL_FRAME_MAX_BYTES: usize = 1024 * 1024;

    /// Create a handler backed by the given server with the RAM-derived default frame limit.
    pub fn new(server: Arc<Server>) -> Self {
        Self::with_max_frame_bytes(server, Frame::default_max_frame_bytes())
    }

    /// Create a handler backed by the given server and explicit per-frame limit.
    pub fn with_max_frame_bytes(server: Arc<Server>, max_frame_bytes: usize) -> Self {
        Self { server, max_frame_bytes, large_request_permit: Arc::new(Semaphore::new(1)) }
    }

    /// Configured maximum per-frame payload size in bytes.
    #[must_use]
    pub const fn max_frame_bytes(&self) -> usize {
        self.max_frame_bytes
    }

    /// Reads one request from `stream`, runs it, and writes the response.
    pub async fn serve(&self, stream: impl AsyncRead + AsyncWrite + Unpin) -> TransportResult<()> {
        self.serve_with_timeouts(
            stream,
            REQUEST_READ_TIMEOUT,
            REQUEST_READ_IDLE_TIMEOUT,
            RESPONSE_WRITE_TIMEOUT,
        )
        .await
    }

    async fn serve_with_timeouts(
        &self,
        mut stream: impl AsyncRead + AsyncWrite + Unpin,
        read_timeout: Duration,
        read_idle_timeout: Duration,
        write_timeout: Duration,
    ) -> TransportResult<()> {
        let read_deadline = Instant::now() + read_timeout;
        let len =
            match timeout_at(read_deadline, Frame::read_len(&mut stream, self.max_frame_bytes))
                .await
            {
                Ok(Ok(len)) => len,
                Ok(Err(err @ TransportError::FrameTooLarge { len, max })) => {
                    warn!(len, max, "rejected oversized request frame");
                    Self::reject_request(
                        &mut stream,
                        EnclaveFailure::InvalidRequest(err.to_string()),
                        write_timeout,
                    )
                    .await;
                    return Ok(());
                }
                Ok(Err(err)) => return Err(err),
                Err(_) => return Err(TransportError::Timeout),
            };

        let large_permit = if len > Self::CONTROL_FRAME_MAX_BYTES {
            match Arc::clone(&self.large_request_permit).try_acquire_owned() {
                Ok(permit) => Some(permit),
                Err(_) => {
                    debug!(len, "rejected concurrent large request: enclave busy");
                    Self::reject_request(&mut stream, EnclaveFailure::Busy, write_timeout).await;
                    return Ok(());
                }
            }
        } else {
            None
        };

        let request: EnclaveRequest = timeout_at(
            read_deadline,
            Frame::read_payload(&mut stream, len, Some(read_idle_timeout)),
        )
        .await
        .map_err(|_| TransportError::Timeout)??;

        // Hold `large_permit` until `respond` finishes and drops `request`, so at most one large
        // witness is resident in enclave RAM at a time.
        let response = self.respond(request).await;
        drop(large_permit);
        timeout(write_timeout, Frame::write(&mut stream, &response))
            .await
            .map_err(|_| TransportError::WriteTimeout)?
    }

    async fn reject_request(
        stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
        failure: EnclaveFailure,
        write_timeout: Duration,
    ) {
        let deadline = Instant::now() + write_timeout.min(REJECTION_WRITE_TIMEOUT);
        let rejection = EnclaveResponse::Failure(failure);
        let Ok(Ok(())) = timeout_at(deadline, async {
            Frame::write(stream, &rejection).await?;
            stream.shutdown().await?;
            Ok::<(), TransportError>(())
        })
        .await
        else {
            return;
        };
        // Linger-drain briefly until the peer closes after reading the rejection so dropping the
        // socket with unread RX bytes does not send an RST that wipes out the rejection frame.
        let drain_deadline = deadline.min(Instant::now() + REJECTION_DRAIN_TIMEOUT);
        let _ = timeout_at(drain_deadline, async {
            let mut discard = [0u8; 8192];
            let mut drained = 0usize;
            while drained < REJECTION_MAX_DRAIN_BYTES {
                match stream.read(&mut discard).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => drained = drained.saturating_add(n),
                }
            }
        })
        .await;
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
                match Box::pin(self.server.prove(preimages)).await {
                    Ok(result) => EnclaveResponse::Prove(Box::new(result)),
                    Err(e) => EnclaveResponse::Failure(EnclaveFailure::Proof(e.to_string())),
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
    use std::{
        future::{Future, poll_fn},
        task::Poll,
    };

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
    async fn handler_enforces_configured_max_frame_bytes() {
        let handler =
            EnclaveHandler::with_max_frame_bytes(Arc::new(Server::new_local().unwrap()), 16);
        let (mut host, enclave) = duplex(64 * 1024);
        let serve = tokio::spawn(async move { handler.serve(enclave).await });

        let oversized =
            EnclaveRequest::SignerAttestation { user_data: Some(vec![0u8; 64]), nonce: None };
        let _ = Frame::write(&mut host, &oversized).await;

        let response: EnclaveResponse = Frame::read(&mut host).await.unwrap();
        assert!(matches!(
            response,
            EnclaveResponse::Failure(EnclaveFailure::InvalidRequest(ref msg))
                if msg.contains("exceeds maximum 16 bytes")
        ));
        drop(host);
        serve.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn handler_times_out_when_peer_stalls_reading_response() {
        let handler = EnclaveHandler::new(Arc::new(Server::new_local().unwrap()));
        // Tiny duplex buffer: request fits if drained, response (65B pubkey + framing) stalls
        // once the peer stops reading.
        let (mut host, enclave) = duplex(16);
        let serve = tokio::spawn(async move {
            handler
                .serve_with_timeouts(
                    enclave,
                    REQUEST_READ_TIMEOUT,
                    REQUEST_READ_IDLE_TIMEOUT,
                    Duration::from_millis(25),
                )
                .await
        });

        Frame::write(&mut host, &EnclaveRequest::SignerPublicKey).await.unwrap();
        let err = serve.await.unwrap().unwrap_err();
        assert!(matches!(err, TransportError::WriteTimeout));
    }

    #[tokio::test]
    async fn handler_gates_large_requests_while_allowing_control_requests() {
        let server = Arc::new(Server::new_local().unwrap());
        let max_bytes = 2 * EnclaveHandler::CONTROL_FRAME_MAX_BYTES;
        let handler = EnclaveHandler::with_max_frame_bytes(server, max_bytes);
        let large_len = (EnclaveHandler::CONTROL_FRAME_MAX_BYTES + 1) as u64;

        // Connection 1 writes a large-frame header and parks waiting for payload bytes. Polling
        // once synchronously acquires the single large-request permit deterministically.
        let (mut host1, enclave1) = duplex(64);
        host1.write_u64(large_len).await.unwrap();
        let serve1 = handler.serve(enclave1);
        tokio::pin!(serve1);
        let state = poll_fn(|cx| Poll::Ready(serve1.as_mut().poll(cx))).await;
        assert!(state.is_pending(), "connection 1 must park waiting for payload bytes");

        // Small control requests bypass the large-request gate and complete cleanly.
        let (mut host_ctrl, enclave_ctrl) = duplex(1024);
        let h_ctrl = handler.clone();
        let serve_ctrl = tokio::spawn(async move { h_ctrl.serve(enclave_ctrl).await });
        Frame::write(&mut host_ctrl, &EnclaveRequest::SignerPublicKey).await.unwrap();
        let ctrl_resp: EnclaveResponse = Frame::read(&mut host_ctrl).await.unwrap();
        assert!(matches!(ctrl_resp, EnclaveResponse::SignerPublicKey(_)));
        serve_ctrl.await.unwrap().unwrap();

        // A second large request within `max_frame_bytes` is rejected immediately on its header.
        let (mut host2, enclave2) = duplex(1024);
        let h2 = handler.clone();
        let serve2 = tokio::spawn(async move { h2.serve(enclave2).await });
        host2.write_u64(large_len).await.unwrap();
        let resp2: EnclaveResponse = Frame::read(&mut host2).await.unwrap();
        assert!(matches!(resp2, EnclaveResponse::Failure(EnclaveFailure::Busy)), "{resp2:?}");
        drop(host2);
        serve2.await.unwrap().unwrap();

        // Closing connection 1 releases the large-request permit for subsequent requests.
        drop(host1);
        let err1 = serve1.await.unwrap_err();
        assert!(matches!(err1, TransportError::Io(_)));
        assert_eq!(handler.large_request_permit.available_permits(), 1);
    }

    #[tokio::test]
    async fn stalled_large_request_releases_gate_on_idle_timeout() {
        let server = Arc::new(Server::new_local().unwrap());
        let max_bytes = 2 * EnclaveHandler::CONTROL_FRAME_MAX_BYTES;
        let handler = EnclaveHandler::with_max_frame_bytes(server, max_bytes);
        let (mut host, enclave) = duplex(64);
        host.write_u64((EnclaveHandler::CONTROL_FRAME_MAX_BYTES + 1) as u64).await.unwrap();

        let err = handler
            .serve_with_timeouts(
                enclave,
                REQUEST_READ_TIMEOUT,
                Duration::from_millis(20),
                RESPONSE_WRITE_TIMEOUT,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, TransportError::Timeout), "{err:?}");
        assert_eq!(handler.large_request_permit.available_permits(), 1);
    }
}
