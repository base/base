use std::{fmt, future::Future, sync::Arc};

use anyhow::Result;
use async_trait::async_trait;
use base_proof_host::{Host, HostConfig, HostError};
use base_proof_preimage::{BidirectionalChannel, Channel, NativeChannel};
use tokio::task::JoinHandle;

use crate::{
    fetcher::OPSuccinctDataFetcher,
    witness_generation::{DefaultWitnessData, WitnessGenerator},
};

/// Starts a preimage hint/oracle server.
#[async_trait]
pub trait PreimageServerStarter {
    /// Launch the server on the given hint and preimage channels.
    async fn start_server<C>(
        &self,
        hint: C,
        preimage: C,
    ) -> Result<JoinHandle<Result<(), HostError>>, HostError>
    where
        C: Channel + Send + Sync + 'static;
}

#[async_trait]
impl PreimageServerStarter for HostConfig {
    async fn start_server<C>(
        &self,
        hint: C,
        preimage: C,
    ) -> Result<JoinHandle<Result<(), HostError>>, HostError>
    where
        C: Channel + Send + Sync + 'static,
    {
        Host::new(self.clone()).start_server(hint, preimage).await
    }
}

/// Host for Succinct proof generation with Ethereum data availability.
#[derive(Clone)]
pub struct SuccinctHost {
    /// L1/L2 data fetcher.
    pub fetcher: Arc<OPSuccinctDataFetcher>,
    witness_generator: Arc<WitnessGenerator>,
}

impl fmt::Debug for SuccinctHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SuccinctHost").finish_non_exhaustive()
    }
}

impl SuccinctHost {
    /// Create a new host from a data fetcher.
    pub fn new(fetcher: Arc<OPSuccinctDataFetcher>) -> Self {
        Self { fetcher, witness_generator: Arc::new(WitnessGenerator::new()) }
    }

    /// Run the host and client program.
    ///
    /// Returns the witness which can be supplied to the zkVM.
    pub async fn run(&self, args: &HostConfig) -> Result<DefaultWitnessData> {
        let witness_generator = Arc::clone(&self.witness_generator);
        Self::run_with_starter(args, move |preimage, hint| async move {
            witness_generator.run(preimage, hint).await
        })
        .await
    }

    async fn run_with_starter<S, F, Fut>(starter: &S, run_client: F) -> Result<DefaultWitnessData>
    where
        S: PreimageServerStarter,
        F: FnOnce(NativeChannel, NativeChannel) -> Fut,
        Fut: Future<Output = Result<DefaultWitnessData>>,
    {
        let preimage = BidirectionalChannel::new()?;
        let hint = BidirectionalChannel::new()?;

        let server_task = starter.start_server(hint.host, preimage.host).await?;
        let mut server_guard = AbortOnDrop::new(server_task);
        let client_fut = run_client(preimage.client, hint.client);
        tokio::pin!(client_fut);

        tokio::select! {
            server_result = server_guard.handle_mut() => {
                server_guard.disarm();
                Err(map_server_exit(server_result).into())
            }
            witness_result = &mut client_fut => {
                match witness_result {
                    Ok(witness) => Ok(witness),
                    Err(witness_err) => {
                        if server_guard.is_finished()
                            && let Some(handle) = server_guard.take()
                            && let Ok(Err(host_err)) = handle.await
                        {
                            return Err(host_err.into());
                        }
                        Err(witness_err)
                    }
                }
            }
        }
    }
}

fn map_server_exit(
    result: std::result::Result<std::result::Result<(), HostError>, tokio::task::JoinError>,
) -> HostError {
    match result {
        Ok(Err(err)) => err,
        Err(join_err) => HostError::ServerPanicked(join_err),
        Ok(Ok(())) => HostError::ServerExitedUnexpectedly,
    }
}

/// Aborts a spawned [`JoinHandle`] when dropped unless disarmed.
struct AbortOnDrop<T>(Option<JoinHandle<T>>);

impl<T> AbortOnDrop<T> {
    const fn new(handle: JoinHandle<T>) -> Self {
        Self(Some(handle))
    }

    const fn handle_mut(&mut self) -> &mut JoinHandle<T> {
        self.0.as_mut().expect("server handle present")
    }

    fn is_finished(&self) -> bool {
        self.0.as_ref().is_some_and(JoinHandle::is_finished)
    }

    const fn take(&mut self) -> Option<JoinHandle<T>> {
        self.0.take()
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use tokio::sync::Notify;

    use super::*;

    struct DropFlag(Arc<AtomicBool>, Arc<Notify>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
            self.1.notify_waiters();
        }
    }

    struct HangingServerStarter {
        dropped: Arc<AtomicBool>,
        drop_notify: Arc<Notify>,
    }

    #[async_trait]
    impl PreimageServerStarter for HangingServerStarter {
        async fn start_server<C>(
            &self,
            _hint: C,
            _preimage: C,
        ) -> Result<JoinHandle<Result<(), HostError>>, HostError>
        where
            C: Channel + Send + Sync + 'static,
        {
            let guard = DropFlag(Arc::clone(&self.dropped), Arc::clone(&self.drop_notify));
            Ok(tokio::spawn(async move {
                let _guard = guard;
                std::future::pending::<()>().await;
                Ok(())
            }))
        }
    }

    struct FailingServerStarter;

    #[async_trait]
    impl PreimageServerStarter for FailingServerStarter {
        async fn start_server<C>(
            &self,
            _hint: C,
            _preimage: C,
        ) -> Result<JoinHandle<Result<(), HostError>>, HostError>
        where
            C: Channel + Send + Sync + 'static,
        {
            Ok(tokio::spawn(async move { Err(HostError::Custom("server boom".to_string())) }))
        }
    }

    #[tokio::test]
    async fn server_task_aborted_when_witness_generation_succeeds() {
        let dropped = Arc::new(AtomicBool::new(false));
        let drop_notify = Arc::new(Notify::new());
        let starter = HangingServerStarter {
            dropped: Arc::clone(&dropped),
            drop_notify: Arc::clone(&drop_notify),
        };

        let witness = SuccinctHost::run_with_starter(&starter, |_, _| async {
            tokio::task::yield_now().await;
            Ok(DefaultWitnessData::default())
        })
        .await
        .unwrap();
        let _ = witness;

        let notified = drop_notify.notified();
        if !dropped.load(Ordering::SeqCst) {
            notified.await;
        }
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn server_task_aborted_when_witness_generation_fails() {
        let dropped = Arc::new(AtomicBool::new(false));
        let drop_notify = Arc::new(Notify::new());
        let starter = HangingServerStarter {
            dropped: Arc::clone(&dropped),
            drop_notify: Arc::clone(&drop_notify),
        };

        let err = SuccinctHost::run_with_starter(&starter, |_, _| async {
            tokio::task::yield_now().await;
            Err(anyhow::anyhow!("witness failure"))
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("witness failure"));

        let notified = drop_notify.notified();
        if !dropped.load(Ordering::SeqCst) {
            notified.await;
        }
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn server_task_aborted_when_run_future_is_cancelled() {
        let dropped = Arc::new(AtomicBool::new(false));
        let drop_notify = Arc::new(Notify::new());
        let starter = HangingServerStarter {
            dropped: Arc::clone(&dropped),
            drop_notify: Arc::clone(&drop_notify),
        };
        let started = Arc::new(Notify::new());
        let started_clone = Arc::clone(&started);

        let run_handle = tokio::spawn(async move {
            let _ = SuccinctHost::run_with_starter(&starter, move |_, _| async move {
                started_clone.notify_one();
                std::future::pending::<Result<DefaultWitnessData>>().await
            })
            .await;
        });

        started.notified().await;
        run_handle.abort();
        let _ = run_handle.await;

        if !dropped.load(Ordering::SeqCst) {
            drop_notify.notified().await;
        }
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn server_host_error_is_surfaced() {
        let err = SuccinctHost::run_with_starter(&FailingServerStarter, |_, _| async {
            std::future::pending::<Result<DefaultWitnessData>>().await
        })
        .await
        .unwrap_err();

        let host_err = err.downcast_ref::<HostError>().expect("expected HostError");
        assert!(matches!(host_err, HostError::Custom(msg) if msg == "server boom"));
    }
}
