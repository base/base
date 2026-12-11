//! Dedicated async runtime bridging synchronous EVM state reads to async archive reads.
//!
//! reth runs execution closures on a tokio blocking thread inside an outer `block_on`, so a
//! state provider cannot call `block_on` on the caller runtime or wait on tasks whose blocking
//! pool it occupies. Reads are spawned onto this runtime and awaited via a bounded synchronous
//! channel instead.

use std::{
    cell::Cell,
    sync::mpsc::{self, RecvTimeoutError},
    time::Instant,
};

use base_archive::ArchiveError;
use tokio::{
    runtime::{Builder, Runtime},
    task::AbortHandle,
};

thread_local! {
    static ON_ARCHIVE_EXEC: Cell<bool> = const { Cell::new(false) };
}

/// Dedicated tokio runtime serving synchronous EVM state reads against the archive.
#[derive(Debug)]
pub struct ArchiveExecutor {
    runtime: Option<Runtime>,
}

impl ArchiveExecutor {
    /// Worker threads for I/O-bound archive reads.
    pub const WORKERS: usize = 2;

    /// Starts the runtime.
    pub fn new() -> std::io::Result<Self> {
        let runtime = Builder::new_multi_thread()
            .worker_threads(Self::WORKERS)
            .thread_name("archive-exec")
            .enable_all()
            .on_thread_start(|| ON_ARCHIVE_EXEC.set(true))
            .build()?;
        Ok(Self { runtime: Some(runtime) })
    }

    /// Spawns `task` on the runtime, aborted at `deadline`; returns `None` when shut down or past
    /// `deadline`.
    pub fn spawn_until(
        &self,
        task: impl Future<Output = ()> + Send + 'static,
        deadline: Instant,
    ) -> Option<AbortHandle> {
        let runtime = self.runtime.as_ref().filter(|_| Instant::now() < deadline)?;
        let task = runtime.spawn(async move {
            let _ = tokio::time::timeout_at(deadline.into(), task).await;
        });
        Some(task.abort_handle())
    }

    /// Runs `read` on the dedicated runtime and waits up to `deadline`. Reads past `deadline`
    /// are rejected or aborted; nested calls from an `archive-exec` thread fail immediately.
    pub fn run<T: Send + 'static>(
        &self,
        read: impl Future<Output = Result<T, ArchiveError>> + Send + 'static,
        deadline: Instant,
    ) -> Result<T, ArchiveError> {
        if ON_ARCHIVE_EXEC.get() {
            return Err(ArchiveError::Local {
                reason: "archive state read from an archive-exec thread".to_string(),
            });
        }
        let Some(runtime) = &self.runtime else {
            return Err(ArchiveError::Local { reason: "archive runtime is shut down".to_string() });
        };
        if Instant::now() >= deadline {
            return Err(ArchiveError::store("request", "execution deadline exceeded"));
        }
        let (tx, rx) = mpsc::sync_channel(1);
        let task = runtime.spawn(async move {
            let _ = tx.send(read.await);
        });
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => {
                task.abort();
                Err(ArchiveError::store("request", "execution deadline exceeded"))
            }
            Err(RecvTimeoutError::Disconnected) => Err(ArchiveError::Local {
                reason: "archive read ended without an answer".to_string(),
            }),
        }
    }
}

impl Drop for ArchiveExecutor {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use super::*;

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    #[test]
    fn reads_from_reths_spawner_path_are_answered() {
        let caller = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .expect("caller runtime");
        let executor = Arc::new(ArchiveExecutor::new().expect("runtime"));
        let handle = caller.handle().clone();
        let inner = Arc::clone(&executor);
        let answer = caller
            .block_on(caller.spawn_blocking(move || {
                handle.block_on(async move {
                    inner.run(
                        async {
                            tokio::task::spawn_blocking(|| 7u64)
                                .await
                                .map_err(|err| ArchiveError::Local { reason: err.to_string() })
                        },
                        soon(),
                    )
                })
            }))
            .expect("blocking task joins");
        assert_eq!(answer, Ok(7));
    }

    #[test]
    fn deadline_aborts_and_self_calls_or_panics_fail_fast() {
        let executor = Arc::new(ArchiveExecutor::new().expect("runtime"));
        let (dropped_tx, dropped_rx) = mpsc::channel::<()>();
        let (polled_tx, polled_rx) = mpsc::channel::<()>();
        let result: Result<(), _> = executor.run(
            async move {
                let _guard = dropped_tx;
                polled_tx.send(()).expect("polled");
                tokio::time::sleep(Duration::from_secs(60)).await;
                Ok(())
            },
            Instant::now() + Duration::from_millis(50),
        );
        assert_eq!(result, Err(ArchiveError::store("request", "execution deadline exceeded")));
        assert_eq!(polled_rx.try_recv(), Ok(()));
        assert_eq!(
            dropped_rx.recv_timeout(Duration::from_secs(5)),
            Err(RecvTimeoutError::Disconnected)
        );

        let inner = Arc::clone(&executor);
        let nested = executor.run(async move { Ok(inner.run(async { Ok(1u8) }, soon())) }, soon());
        assert!(matches!(nested, Ok(Err(ArchiveError::Local { .. }))));

        let panicked: Result<(), _> = executor.run(async { panic!("boom") }, soon());
        assert!(matches!(panicked, Err(ArchiveError::Local { .. })));
    }
}
