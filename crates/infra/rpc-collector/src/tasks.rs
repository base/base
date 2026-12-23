use std::{collections::HashMap, time::Duration};

use anyhow::{Context, anyhow};
use async_trait::async_trait;
use tokio::{
    task::{Id, JoinError, JoinSet},
    time::MissedTickBehavior,
};
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

use crate::ErrorChain;

/// Supervises long-running tasks that are expected to run until cancellation.
#[derive(Debug)]
pub struct TaskGroup {
    cancel: CancellationToken,
    tasks: JoinSet<anyhow::Result<()>>,
    names: HashMap<Id, String>,
}

impl TaskGroup {
    /// Longest shutdown wait before remaining tasks are aborted.
    pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(15);

    /// Creates an empty group stopped by `cancel`.
    pub fn new(cancel: CancellationToken) -> Self {
        Self { cancel, tasks: JoinSet::new(), names: HashMap::new() }
    }

    /// Starts a task. `start` receives the token that tells the task to stop.
    pub fn spawn<F>(&mut self, name: impl Into<String>, start: impl FnOnce(CancellationToken) -> F)
    where
        F: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let handle = self.tasks.spawn(start(self.cancel.clone()));
        self.names.insert(handle.id(), name.into());
    }

    /// Runs until cancellation, then waits for all tasks to stop. A task that stops earlier, or
    /// panics, cancels the others and is returned as an error.
    pub async fn run(mut self) -> anyhow::Result<()> {
        let cancel = self.cancel.clone();
        let result = match cancel.run_until_cancelled(self.tasks.join_next_with_id()).await {
            Some(Some(outcome)) => {
                let (name, result) = self.identify(outcome);
                match result {
                    // A task can react to cancellation before this function observes it.
                    Ok(()) if cancel.is_cancelled() => Ok(()),
                    Ok(()) => Err(anyhow!("{name} stopped unexpectedly")),
                    Err(error) => Err(error.context(format!("{name} failed"))),
                }
            }
            Some(None) | None => Ok(()),
        };
        cancel.cancel();

        let drain = async {
            while let Some(outcome) = self.tasks.join_next_with_id().await {
                let (name, result) = self.identify(outcome);
                if let Err(error) = result {
                    error!(
                        task = %name,
                        error = %ErrorChain(error.as_ref()),
                        "task failed during shutdown"
                    );
                }
            }
        };
        if tokio::time::timeout(Self::SHUTDOWN_TIMEOUT, drain).await.is_err() {
            error!(remaining = self.tasks.len(), "timed out waiting for tasks to stop");
        } else {
            info!("all tasks stopped");
        }
        result
    }

    /// Resolves a finished task to its name and result, treating a panic as an error.
    pub fn identify(
        &self,
        outcome: Result<(Id, anyhow::Result<()>), JoinError>,
    ) -> (String, anyhow::Result<()>) {
        let (id, result) = match outcome {
            Ok((id, result)) => (id, result),
            Err(error) => (error.id(), Err(error).context("task panicked")),
        };
        (self.names.get(&id).cloned().unwrap_or_default(), result)
    }
}

/// A service that repeats an operation until shutdown.
#[async_trait]
pub trait Poller: Send + Sized + 'static {
    /// Time between polls.
    fn poll_interval(&self) -> Duration;

    /// Performs the operation once. It reports its own failures.
    async fn poll(&mut self);

    /// Polls right away and then every interval until cancelled, which also interrupts a poll in
    /// progress. A poll that takes longer than the interval delays the following ones.
    async fn run(mut self, cancel: CancellationToken) -> anyhow::Result<()> {
        let mut ticker = tokio::time::interval(self.poll_interval());
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let polls = async {
            loop {
                ticker.tick().await;
                self.poll().await;
            }
        };
        cancel.run_until_cancelled(polls).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn until_cancelled(cancel: CancellationToken) -> anyhow::Result<()> {
        cancel.cancelled().await;
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_stops_all_tasks() {
        let cancel = CancellationToken::new();
        let mut tasks = TaskGroup::new(cancel.clone());
        tasks.spawn("one", until_cancelled);
        tasks.spawn("two", until_cancelled);
        cancel.cancel();
        tasks.run().await.unwrap();
    }

    #[tokio::test]
    async fn a_task_stopping_right_after_cancellation_is_not_an_error() {
        let mut tasks = TaskGroup::new(CancellationToken::new());
        tasks.spawn("steady", until_cancelled);
        tasks.spawn("prompt", async |cancel| {
            cancel.cancel();
            Ok(())
        });
        tasks.run().await.unwrap();
    }

    #[tokio::test]
    async fn an_early_exit_stops_the_group_with_an_error() {
        let cancel = CancellationToken::new();
        let mut tasks = TaskGroup::new(cancel.clone());
        tasks.spawn("steady", until_cancelled);
        tasks.spawn("quitter", async |_| Ok(()));
        let error = tasks.run().await.unwrap_err();
        assert_eq!(error.to_string(), "quitter stopped unexpectedly");
        assert!(cancel.is_cancelled());
    }

    #[tokio::test]
    async fn a_panic_stops_the_group_with_an_error() {
        let mut tasks = TaskGroup::new(CancellationToken::new());
        tasks.spawn("steady", until_cancelled);
        tasks.spawn("broken", async |_| panic!("boom"));
        assert_eq!(tasks.run().await.unwrap_err().to_string(), "broken failed");
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_is_bounded() {
        let cancel = CancellationToken::new();
        let mut tasks = TaskGroup::new(cancel.clone());
        tasks.spawn("stuck", async |_| std::future::pending().await);
        cancel.cancel();
        let limit = TaskGroup::SHUTDOWN_TIMEOUT + Duration::from_secs(1);
        tokio::time::timeout(limit, tasks.run()).await.unwrap().unwrap();
    }
}
