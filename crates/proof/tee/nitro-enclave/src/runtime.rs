//! Enclave runtime and vsock listener.

use std::{fmt::Display, future::Future, io, sync::Arc, time::Duration};

use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::Semaphore,
};
#[cfg(target_os = "linux")]
use tokio_vsock::{VMADDR_CID_ANY, VsockAddr, VsockListener};
#[cfg(target_os = "linux")]
use tracing::info;
use tracing::{debug, warn};

use crate::EnclaveHandler;
#[cfg(target_os = "linux")]
use crate::{Frame, Server};

/// Fixed vsock port the enclave listens on.
pub const VSOCK_PORT: u32 = 8000;

/// Maximum number of concurrent connections accepted by the enclave runtime.
pub const MAX_CONCURRENT_CONNECTIONS: usize = 32;

/// Backoff delay after a transient `accept()` error before retrying.
pub const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(50);

/// Concurrency-bounded connection accept loop shared by [`NitroEnclave`] and tests.
#[derive(Clone, Debug)]
pub struct ConnectionAcceptor {
    handler: EnclaveHandler,
    max_connections: usize,
    accept_error_backoff: Duration,
}

impl ConnectionAcceptor {
    /// Create an acceptor with the default connection limit and error backoff.
    #[must_use]
    pub const fn new(handler: EnclaveHandler) -> Self {
        Self::with_limits(handler, MAX_CONCURRENT_CONNECTIONS, ACCEPT_ERROR_BACKOFF)
    }

    /// Create an acceptor with explicit concurrency limit and accept-error backoff.
    #[must_use]
    pub const fn with_limits(
        handler: EnclaveHandler,
        max_connections: usize,
        accept_error_backoff: Duration,
    ) -> Self {
        Self { handler, max_connections, accept_error_backoff }
    }

    /// Accept connections until `accept` returns `None`, bounding concurrency and
    /// recovering from transient accept errors.
    pub async fn run<F, Fut, S, P>(self, mut accept: F)
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Option<io::Result<(S, P)>>>,
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
        P: Display + Send + 'static,
    {
        let semaphore = Arc::new(Semaphore::new(self.max_connections));

        loop {
            let Ok(permit) = Arc::clone(&semaphore).acquire_owned().await else {
                break;
            };

            let Some(accepted) = accept().await else {
                break;
            };

            match accepted {
                Ok((stream, peer)) => {
                    debug!(peer = %peer, "accepted connection");
                    let handler = self.handler.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        if let Err(e) = handler.serve(stream).await {
                            warn!(error = %e, peer = %peer, "connection failed");
                        }
                    });
                }
                Err(e) => {
                    drop(permit);
                    warn!(error = %e, "failed to accept connection; backing off");
                    tokio::time::sleep(self.accept_error_backoff).await;
                }
            }
        }
    }
}

/// Nitro Enclave runtime.
#[cfg(target_os = "linux")]
#[derive(Clone, Debug)]
pub struct NitroEnclave {
    handler: EnclaveHandler,
}

#[cfg(target_os = "linux")]
impl NitroEnclave {
    /// Create a new enclave runtime with the RAM-derived default frame size limit.
    pub fn new() -> eyre::Result<Self> {
        Self::with_max_frame_bytes(Frame::default_max_frame_bytes())
    }

    /// Create a new enclave runtime with an explicit maximum frame size in bytes.
    pub fn with_max_frame_bytes(max_frame_bytes: usize) -> eyre::Result<Self> {
        let server = Arc::new(Server::new()?);
        info!(
            address = %server.signer_address(),
            max_frame_bytes = max_frame_bytes,
            "enclave initialized"
        );
        Ok(Self { handler: EnclaveHandler::with_max_frame_bytes(server, max_frame_bytes) })
    }

    /// Listen on vsock, prove blocks, return results.
    pub async fn run(self) -> eyre::Result<()> {
        let listener = VsockListener::bind(VsockAddr::new(VMADDR_CID_ANY, VSOCK_PORT))?;
        info!(
            cid = VMADDR_CID_ANY,
            port = VSOCK_PORT,
            max_connections = MAX_CONCURRENT_CONNECTIONS,
            "listening on vsock"
        );

        ConnectionAcceptor::new(self.handler)
            .run(|| async {
                Some(
                    listener
                        .accept()
                        .await
                        .map(|(stream, peer)| (stream, format!("{}:{}", peer.cid(), peer.port()))),
                )
            })
            .await;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use tokio::{
        io::{DuplexStream, duplex},
        sync::Notify,
        time::timeout,
    };

    use super::*;
    use crate::{EnclaveRequest, EnclaveResponse, Frame, Server};

    #[tokio::test]
    async fn transient_accept_error_recovers_and_serves_next_connection() {
        let handler = EnclaveHandler::new(Arc::new(Server::new_local().unwrap()));
        let (mut host, enclave) = duplex(64 * 1024);

        let mut events: VecDeque<io::Result<(DuplexStream, &'static str)>> = VecDeque::from([
            Err(io::Error::new(io::ErrorKind::ConnectionAborted, "transient error")),
            Ok((enclave, "peer-1")),
        ]);

        let acceptor = ConnectionAcceptor::with_limits(handler, 4, Duration::from_millis(5));
        let loop_task = tokio::spawn(async move {
            acceptor.run(|| std::future::ready(events.pop_front())).await;
        });

        Frame::write(&mut host, &EnclaveRequest::SignerPublicKey).await.unwrap();
        let response: EnclaveResponse =
            timeout(Duration::from_secs(2), Frame::read(&mut host)).await.unwrap().unwrap();
        assert!(matches!(response, EnclaveResponse::SignerPublicKey(k) if k.len() == 65));

        loop_task.await.unwrap();
    }

    #[tokio::test]
    async fn connection_semaphore_caps_concurrent_connections() {
        let handler = EnclaveHandler::new(Arc::new(Server::new_local().unwrap()));
        let (mut host1, enclave1) = duplex(64 * 1024);
        let (mut host2, enclave2) = duplex(64 * 1024);
        let (mut host3, enclave3) = duplex(64 * 1024);

        let accepted_third = Arc::new(Notify::new());
        let accepted_third_clone = Arc::clone(&accepted_third);

        let mut queue: VecDeque<(DuplexStream, &'static str)> =
            VecDeque::from([(enclave1, "p1"), (enclave2, "p2"), (enclave3, "p3")]);

        let acceptor = ConnectionAcceptor::with_limits(handler, 2, Duration::from_millis(5));
        let loop_task = tokio::spawn(async move {
            acceptor
                .run(|| {
                    let next = queue.pop_front();
                    if let Some((_, "p3")) = &next {
                        accepted_third_clone.notify_one();
                    }
                    std::future::ready(next.map(Ok))
                })
                .await;
        });

        // First two connections are open and idle; the 3rd must not be accepted yet.
        assert!(
            timeout(Duration::from_millis(50), accepted_third.notified()).await.is_err(),
            "3rd connection should wait while 2 permits are held"
        );

        // Complete the first connection to free a permit.
        Frame::write(&mut host1, &EnclaveRequest::SignerPublicKey).await.unwrap();
        let resp1: EnclaveResponse = Frame::read(&mut host1).await.unwrap();
        assert!(matches!(resp1, EnclaveResponse::SignerPublicKey(_)));

        // Now the 3rd connection is accepted and served.
        timeout(Duration::from_secs(2), accepted_third.notified()).await.unwrap();
        Frame::write(&mut host3, &EnclaveRequest::SignerPublicKey).await.unwrap();
        let resp3: EnclaveResponse = Frame::read(&mut host3).await.unwrap();
        assert!(matches!(resp3, EnclaveResponse::SignerPublicKey(_)));

        // Finish the second connection so all tasks exit cleanly.
        Frame::write(&mut host2, &EnclaveRequest::SignerPublicKey).await.unwrap();
        let resp2: EnclaveResponse = Frame::read(&mut host2).await.unwrap();
        assert!(matches!(resp2, EnclaveResponse::SignerPublicKey(_)));

        loop_task.await.unwrap();
    }
}
