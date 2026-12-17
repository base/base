//! Bounded cancellation for in-process consensus services, including startup.

use std::{future::Future, net::SocketAddr, time::Duration};

use eyre::{Result, eyre};
use tokio::{sync::oneshot, task::JoinHandle, time::sleep};
use tokio_util::sync::{CancellationToken, DropGuard};
use tracing::{info, warn};

/// Owns a consensus service that must stop even if it does not observe cancellation.
///
/// Dropping the owner requests cancellation. The supervisor gives the service five seconds to
/// finish before dropping its future and the resources it owns. This also covers startup errors
/// and cancellation of the caller's startup or shutdown future.
#[derive(Debug)]
pub struct ConsensusTask {
    handle: JoinHandle<()>,
    cancel_on_drop: DropGuard,
}

impl ConsensusTask {
    /// Maximum time for a service to cooperate with cancellation before it is dropped.
    pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

    /// Spawns and supervises the entire service future, not only its running actors.
    pub fn spawn(
        cancellation: CancellationToken,
        service: impl Future<Output = ()> + Send + 'static,
    ) -> Self {
        let cancel_on_drop = cancellation.clone().drop_guard();
        let handle = tokio::spawn(async move {
            tokio::pin!(service);
            tokio::select! {
                () = &mut service => {}
                () = cancellation.cancelled() => {
                    if tokio::time::timeout(Self::SHUTDOWN_GRACE, &mut service).await.is_err() {
                        warn!("forcing in-process consensus shutdown after grace period");
                    }
                }
            }
            // Drop the service here even when it is stuck in setup or ignores cancellation.
        });
        Self { handle, cancel_on_drop }
    }

    /// Spawns `service` and waits until its RPC endpoint at `rpc_addr` answers.
    ///
    /// Fails immediately if the service stops before the RPC is ready, whether it returns an
    /// error, exits cleanly, or panics.
    pub async fn spawn_until_rpc_ready(
        cancellation: CancellationToken,
        rpc_addr: SocketAddr,
        description: &str,
        service: impl Future<Output = Result<()>> + Send + 'static,
    ) -> Result<Self> {
        let (startup_tx, startup_rx) = oneshot::channel();
        let task = Self::spawn(cancellation, async move {
            let _ = startup_tx.send(service.await);
        });

        tokio::select! {
            result = startup_rx => Err(match result {
                Ok(Err(error)) => error.wrap_err(format!("{description} failed during startup")),
                Ok(Ok(())) => eyre!("{description} exited before its RPC became ready"),
                Err(_) => eyre!("{description} stopped before its RPC became ready"),
            }),
            result = Self::wait_for_rpc(rpc_addr, description) => result.map(|()| task),
        }
    }

    /// Polls the RPC endpoint at `addr` until it responds, for up to 30 seconds.
    pub async fn wait_for_rpc(addr: SocketAddr, description: &str) -> Result<()> {
        const ATTEMPTS: u32 = 60;
        const POLL_INTERVAL: Duration = Duration::from_millis(500);

        let url = format!("http://{addr}");
        let client = reqwest::Client::new();
        let mut attempt = 0;
        loop {
            attempt += 1;
            let error = match client.get(&url).send().await {
                Ok(_) => {
                    info!(attempts = attempt, description = %description, "RPC endpoint is ready");
                    return Ok(());
                }
                Err(error) => error,
            };
            if attempt == ATTEMPTS {
                return Err(eyre!(
                    "{description} at {url} did not become ready within 30s: {error}"
                ));
            }
            sleep(POLL_INTERVAL).await;
        }
    }

    /// Requests cancellation and waits until the service future and its resources are dropped.
    pub async fn shutdown(self) {
        drop(self.cancel_on_drop);
        let _ = self.handle.await;
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::pending,
        net::{Ipv4Addr, TcpListener},
    };

    use super::*;

    /// Returns a loopback address with nothing listening, so the RPC wait cannot succeed.
    fn closed_rpc_addr() -> SocketAddr {
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap()
    }

    fn panicking_service() -> Result<()> {
        panic!("service panicked during startup")
    }

    #[tokio::test]
    async fn startup_fails_fast_when_service_exits_cleanly() {
        let error = tokio::time::timeout(
            Duration::from_secs(2),
            ConsensusTask::spawn_until_rpc_ready(
                CancellationToken::new(),
                closed_rpc_addr(),
                "test RPC",
                async { Ok(()) },
            ),
        )
        .await
        .expect("clean early exit must not wait for the RPC timeout")
        .expect_err("clean early exit must fail startup");

        assert!(error.to_string().contains("exited before its RPC became ready"), "{error}");
    }

    #[tokio::test]
    async fn startup_fails_fast_when_service_panics() {
        let error = tokio::time::timeout(
            Duration::from_secs(2),
            ConsensusTask::spawn_until_rpc_ready(
                CancellationToken::new(),
                closed_rpc_addr(),
                "test RPC",
                async { panicking_service() },
            ),
        )
        .await
        .expect("panic must not wait for the RPC timeout")
        .expect_err("panic must fail startup");

        assert!(error.to_string().contains("stopped before its RPC became ready"), "{error}");
    }

    #[tokio::test]
    async fn shutdown_allows_cooperative_cleanup() {
        let cancellation = CancellationToken::new();
        let node_cancellation = cancellation.clone();
        let (finished, cleanup) = oneshot::channel();
        let task = ConsensusTask::spawn(cancellation, async move {
            node_cancellation.cancelled().await;
            tokio::task::yield_now().await;
            finished.send(()).unwrap();
        });

        tokio::time::timeout(Duration::from_secs(1), task.shutdown()).await.unwrap();
        cleanup.await.expect("service must finish cleanup rather than be aborted immediately");
    }

    #[tokio::test]
    async fn drop_bounds_uncooperative_startup_and_releases_resources() {
        let (resource, released) = oneshot::channel::<()>();
        let (started, ready) = oneshot::channel();
        let task = ConsensusTask::spawn(CancellationToken::new(), async move {
            let _resource = resource;
            started.send(()).unwrap();
            pending::<()>().await;
        });
        ready.await.unwrap();
        drop(task);

        assert!(
            tokio::time::timeout(ConsensusTask::SHUTDOWN_GRACE + Duration::from_secs(1), released)
                .await
                .expect("uncooperative service must be forcibly dropped")
                .is_err(),
            "service must release its owned resources"
        );
    }

    #[tokio::test]
    async fn shutdown_waits_for_forced_resource_release() {
        let (resource, mut released) = oneshot::channel::<()>();
        let task = ConsensusTask::spawn(CancellationToken::new(), async move {
            let _resource = resource;
            pending::<()>().await;
        });

        tokio::time::timeout(
            ConsensusTask::SHUTDOWN_GRACE + Duration::from_secs(1),
            task.shutdown(),
        )
        .await
        .expect("shutdown must not wait indefinitely for cooperation");
        assert_eq!(released.try_recv(), Err(oneshot::error::TryRecvError::Closed));
    }
}
