//! Enclave runtime and vsock listener.

use std::{future::Future, io, sync::Arc, time::Duration};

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
use crate::Server;

/// Fixed vsock port the enclave listens on.
pub const VSOCK_PORT: u32 = 8000;

/// Maximum number of concurrent connections accepted by the enclave runtime.
pub const MAX_CONCURRENT_CONNECTIONS: usize = 32;

/// Backoff delay after a transient `accept()` error before retrying.
pub const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(50);

/// Maximum consecutive transient `accept()` errors before exiting so host supervision can restart
/// a wedged enclave (e.g., on an unrecoverable file-descriptor leak).
pub const MAX_CONSECUTIVE_ACCEPT_ERRORS: usize = 60;

/// Peer address for an accepted enclave connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerAddr {
    /// Peer context identifier.
    pub cid: u32,
    /// Peer port number.
    pub port: u32,
}

/// Concurrency-bounded connection accept loop shared by [`NitroEnclave`] and tests.
#[derive(Clone, Debug)]
pub struct ConnectionAcceptor {
    handler: EnclaveHandler,
    max_connections: usize,
    accept_error_backoff: Duration,
    max_consecutive_accept_errors: usize,
}

impl ConnectionAcceptor {
    /// Create an acceptor with the default connection limit and error backoff.
    #[must_use]
    pub const fn new(handler: EnclaveHandler) -> Self {
        Self::with_limits(
            handler,
            MAX_CONCURRENT_CONNECTIONS,
            ACCEPT_ERROR_BACKOFF,
            MAX_CONSECUTIVE_ACCEPT_ERRORS,
        )
    }

    /// Create an acceptor with explicit concurrency limit, accept-error backoff, and consecutive
    /// transient error limit.
    ///
    /// # Panics
    ///
    /// Panics if `max_connections` or `max_consecutive_accept_errors` is zero.
    #[must_use]
    pub const fn with_limits(
        handler: EnclaveHandler,
        max_connections: usize,
        accept_error_backoff: Duration,
        max_consecutive_accept_errors: usize,
    ) -> Self {
        assert!(max_connections > 0, "max_connections must be at least 1");
        assert!(
            max_consecutive_accept_errors > 0,
            "max_consecutive_accept_errors must be at least 1"
        );
        Self { handler, max_connections, accept_error_backoff, max_consecutive_accept_errors }
    }

    /// Returns true if an `accept()` error is transient and worth retrying after backoff.
    ///
    /// Terminal listener errors (such as `EBADF` or `EINVAL`) return false so the enclave exits
    /// and the host supervision loop can detect and replace it.
    #[must_use]
    pub fn is_transient_accept_error(err: &io::Error) -> bool {
        if matches!(
            err.kind(),
            io::ErrorKind::ConnectionAborted
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::Interrupted
                | io::ErrorKind::WouldBlock
                | io::ErrorKind::TimedOut
                | io::ErrorKind::OutOfMemory
        ) {
            return true;
        }

        // POSIX fd/buffer exhaustion errors that are transient under connection bursts.
        #[cfg(target_os = "linux")]
        const TRANSIENT_ERRNOS: &[i32] = &[
            12,  // ENOMEM
            23,  // ENFILE
            24,  // EMFILE
            105, // ENOBUFS
        ];
        #[cfg(target_os = "macos")]
        const TRANSIENT_ERRNOS: &[i32] = &[
            12, // ENOMEM
            23, // ENFILE
            24, // EMFILE
            55, // ENOBUFS
        ];
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        const TRANSIENT_ERRNOS: &[i32] = &[];

        err.raw_os_error().is_some_and(|code| TRANSIENT_ERRNOS.contains(&code))
    }

    /// Accept connections until `accept` returns `None`, bounding concurrency, retrying
    /// transient accept errors, and propagating terminal listener errors.
    pub async fn run<F, Fut, S>(self, mut accept: F) -> io::Result<()>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Option<io::Result<(S, PeerAddr)>>>,
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let semaphore = Arc::new(Semaphore::new(self.max_connections));
        let mut consecutive_transient_errors = 0usize;

        loop {
            let Ok(permit) = Arc::clone(&semaphore).acquire_owned().await else {
                break;
            };

            let Some(accepted) = accept().await else {
                break;
            };

            match accepted {
                Ok((stream, peer)) => {
                    consecutive_transient_errors = 0;
                    debug!(cid = peer.cid, port = peer.port, "accepted connection");
                    let handler = self.handler.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        if let Err(e) = handler.serve(stream).await {
                            warn!(
                                error = %e,
                                cid = peer.cid,
                                port = peer.port,
                                "connection failed"
                            );
                        }
                    });
                }
                Err(e) if Self::is_transient_accept_error(&e) => {
                    drop(permit);
                    consecutive_transient_errors += 1;
                    if consecutive_transient_errors >= self.max_consecutive_accept_errors {
                        warn!(
                            error = %e,
                            consecutive_errors = consecutive_transient_errors,
                            "consecutive transient accept errors exceeded limit; exiting"
                        );
                        return Err(e);
                    }
                    warn!(
                        error = %e,
                        consecutive_errors = consecutive_transient_errors,
                        "transient accept error; backing off"
                    );
                    tokio::time::sleep(self.accept_error_backoff).await;
                }
                Err(e) => return Err(e),
            }
        }

        Ok(())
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
    /// Create a new enclave runtime.
    pub fn new() -> eyre::Result<Self> {
        let server = Arc::new(Server::new()?);
        info!(address = %server.signer_address(), "enclave initialized");
        Ok(Self { handler: EnclaveHandler::new(server) })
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
                Some(listener.accept().await.map(|(stream, peer)| {
                    (stream, PeerAddr { cid: peer.cid(), port: peer.port() })
                }))
            })
            .await?;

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

        let mut events: VecDeque<io::Result<(DuplexStream, PeerAddr)>> = VecDeque::from([
            Err(io::Error::new(io::ErrorKind::ConnectionAborted, "transient error")),
            Ok((enclave, PeerAddr { cid: 3, port: 1001 })),
        ]);

        let acceptor = ConnectionAcceptor::with_limits(handler, 4, Duration::from_millis(5), 3);
        let loop_task =
            tokio::spawn(
                async move { acceptor.run(|| std::future::ready(events.pop_front())).await },
            );

        Frame::write(&mut host, &EnclaveRequest::SignerPublicKey).await.unwrap();
        let response: EnclaveResponse =
            timeout(Duration::from_secs(2), Frame::read(&mut host)).await.unwrap().unwrap();
        assert!(matches!(response, EnclaveResponse::SignerPublicKey(k) if k.len() == 65));

        loop_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn terminal_accept_error_stops_acceptor_and_returns_err() {
        let handler = EnclaveHandler::new(Arc::new(Server::new_local().unwrap()));
        let mut events: VecDeque<io::Result<(DuplexStream, PeerAddr)>> =
            VecDeque::from([Err(io::Error::new(io::ErrorKind::InvalidInput, "bad listener fd"))]);

        let acceptor = ConnectionAcceptor::with_limits(handler, 4, Duration::from_millis(5), 3);
        let err = acceptor.run(|| std::future::ready(events.pop_front())).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[tokio::test]
    async fn consecutive_transient_accept_errors_exit_after_limit() {
        let handler = EnclaveHandler::new(Arc::new(Server::new_local().unwrap()));
        let mut events: VecDeque<io::Result<(DuplexStream, PeerAddr)>> = VecDeque::from([
            Err(io::Error::new(io::ErrorKind::ConnectionAborted, "burst 1")),
            Err(io::Error::new(io::ErrorKind::ConnectionAborted, "burst 2")),
            Err(io::Error::new(io::ErrorKind::ConnectionAborted, "burst 3")),
        ]);

        let acceptor = ConnectionAcceptor::with_limits(handler, 4, Duration::from_millis(1), 3);
        let err = acceptor.run(|| std::future::ready(events.pop_front())).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
    }

    #[tokio::test]
    async fn connection_semaphore_caps_concurrent_connections() {
        let handler = EnclaveHandler::new(Arc::new(Server::new_local().unwrap()));
        let (mut host1, enclave1) = duplex(64 * 1024);
        let (mut host2, enclave2) = duplex(64 * 1024);
        let (mut host3, enclave3) = duplex(64 * 1024);

        let accepted_third = Arc::new(Notify::new());
        let accepted_third_clone = Arc::clone(&accepted_third);

        let mut queue: VecDeque<(DuplexStream, PeerAddr)> = VecDeque::from([
            (enclave1, PeerAddr { cid: 3, port: 1 }),
            (enclave2, PeerAddr { cid: 3, port: 2 }),
            (enclave3, PeerAddr { cid: 3, port: 3 }),
        ]);

        let acceptor = ConnectionAcceptor::with_limits(handler, 2, Duration::from_millis(5), 3);
        let loop_task = tokio::spawn(async move {
            acceptor
                .run(|| {
                    let next = queue.pop_front();
                    if let Some((_, PeerAddr { port: 3, .. })) = &next {
                        accepted_third_clone.notify_one();
                    }
                    std::future::ready(next.map(Ok))
                })
                .await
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

        loop_task.await.unwrap().unwrap();
    }

    #[test]
    fn classifies_transient_and_terminal_accept_errors() {
        assert!(ConnectionAcceptor::is_transient_accept_error(&io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "aborted",
        )));
        assert!(ConnectionAcceptor::is_transient_accept_error(&io::Error::new(
            io::ErrorKind::Interrupted,
            "eintr",
        )));
        assert!(ConnectionAcceptor::is_transient_accept_error(&io::Error::from_raw_os_error(24)));
        assert!(!ConnectionAcceptor::is_transient_accept_error(&io::Error::new(
            io::ErrorKind::InvalidInput,
            "einval",
        )));
        assert!(!ConnectionAcceptor::is_transient_accept_error(&io::Error::new(
            io::ErrorKind::PermissionDenied,
            "eperm",
        )));
    }
}
