use std::{fmt::Debug, time::Duration};

use alloy_network::Network;
use alloy_provider::{Provider, RootProvider};
use async_trait::async_trait;
use futures::future::join_all;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::{Metrics, Rpc};

/// Derives metrics from each block of a chain.
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait Recorder<N: Network>: Debug + Send {
    /// Short name identifying the recorder in logs.
    fn name(&self) -> &'static str;

    /// Records metrics for `block`, which carries full transactions. The collector logs a
    /// returned error; it does not retry the block or affect other recorders.
    async fn record(&mut self, block: &N::BlockResponse, metrics: &Metrics) -> anyhow::Result<()>;
}

/// Walks a chain from its current head and passes each block, in order, to every recorder.
#[derive(Debug)]
pub struct Collector<N: Network> {
    chain: &'static str,
    provider: RootProvider<N>,
    poll_interval: Duration,
    recorders: Vec<Box<dyn Recorder<N>>>,
    metrics: Metrics,
    next_block: Option<u64>,
}

impl<N: Network> Collector<N> {
    /// Creates a collector. `chain` identifies it in logs.
    pub const fn new(
        chain: &'static str,
        provider: RootProvider<N>,
        poll_interval: Duration,
        recorders: Vec<Box<dyn Recorder<N>>>,
        metrics: Metrics,
    ) -> Self {
        Self { chain, provider, poll_interval, recorders, metrics, next_block: None }
    }

    /// Polls until cancelled. Failed fetches are retried on the next poll.
    pub async fn run(mut self, cancel: CancellationToken) -> anyhow::Result<()> {
        let mut ticker = tokio::time::interval(self.poll_interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let poll = async {
            loop {
                ticker.tick().await;
                if let Err(error) = self.poll().await {
                    warn!(chain = self.chain, error = %format!("{error:#}"), "failed to poll chain");
                }
            }
        };
        cancel.run_until_cancelled(poll).await;
        Ok(())
    }

    /// Processes every block available since the last poll. The first successful poll starts at
    /// the chain head.
    pub async fn poll(&mut self) -> anyhow::Result<()> {
        let mut number = match self.next_block {
            Some(number) => number,
            None => {
                let head = self.provider.get_block_number().await?;
                info!(chain = self.chain, block = head, "starting at chain head");
                head
            }
        };
        self.next_block = Some(number);

        while let Some(block) = Rpc::block_by_number(&self.provider, number).await? {
            self.record(number, &block).await;
            debug!(chain = self.chain, block = number, "processed block");
            number += 1;
            self.next_block = Some(number);
        }
        Ok(())
    }

    /// Runs all recorders concurrently on one block and logs their errors.
    pub async fn record(&mut self, number: u64, block: &N::BlockResponse) {
        join_all(self.recorders.iter_mut().map(async |recorder| {
            if let Err(error) = recorder.record(block, &self.metrics).await {
                error!(
                    chain = self.chain,
                    block = number,
                    recorder = recorder.name(),
                    error = %format!("{error:#}"),
                    "failed to record metrics"
                );
            }
        }))
        .await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use alloy_network::Ethereum;
    use alloy_rpc_types_eth::{Block, Header};
    use alloy_transport::mock::Asserter;
    use tokio::sync::Barrier;

    use super::*;
    use crate::{
        MockRecorder,
        test_utils::{MetricsCapture, MockRpc},
    };

    const POLL_INTERVAL: Duration = Duration::from_secs(1);

    fn block(number: u64) -> Block {
        let mut header: Header = Header::default();
        header.inner.number = number;
        Block::empty(header)
    }

    fn collector(
        asserter: &Asserter,
        recorders: Vec<Box<dyn Recorder<Ethereum>>>,
    ) -> Collector<Ethereum> {
        let metrics = MetricsCapture::new().metrics;
        Collector::new("test", MockRpc::provider(asserter), POLL_INTERVAL, recorders, metrics)
    }

    /// Records the numbers of the blocks it is given.
    fn block_log() -> (Arc<Mutex<Vec<u64>>>, Box<MockRecorder<Ethereum>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let mut recorder = MockRecorder::new();
        recorder.expect_record().returning(move |block: &Block, _| {
            log.lock().unwrap().push(block.header.number);
            Ok(())
        });
        (seen, Box::new(recorder))
    }

    #[tokio::test]
    async fn catches_up_in_order_and_resumes_at_the_missing_block() {
        let asserter = Asserter::new();
        let (seen, recorder) = block_log();
        let mut collector = collector(&asserter, vec![recorder]);

        asserter.push_success(&"0x64");
        for number in 100..103 {
            asserter.push_success(&block(number));
        }
        asserter.push_success(&None::<Block>);
        collector.poll().await.unwrap();
        assert_eq!(*seen.lock().unwrap(), [100, 101, 102]);

        asserter.take_requests();
        asserter.push_failure_msg("unavailable");
        collector.poll().await.unwrap_err();
        asserter.push_success(&block(103));
        asserter.push_success(&None::<Block>);
        collector.poll().await.unwrap();
        assert_eq!(*seen.lock().unwrap(), [100, 101, 102, 103]);

        let params: Vec<_> = asserter
            .take_requests()
            .iter()
            .map(|request| request.params().unwrap().get().to_string())
            .collect();
        assert_eq!(params, [r#"["0x67",true]"#, r#"["0x67",true]"#, r#"["0x68",true]"#]);
    }

    #[tokio::test(start_paused = true)]
    async fn retries_a_failed_start_block_and_stops_on_cancellation() {
        let asserter = Asserter::new();
        asserter.push_failure_msg("unavailable");
        asserter.push_success(&"0x64");
        asserter.push_success(&block(100));

        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let mut recorder = MockRecorder::new();
        recorder.expect_record().times(1).returning(move |_, _| {
            stop.cancel();
            Ok(())
        });
        let run = collector(&asserter, vec![Box::new(recorder)]).run(cancel);
        tokio::time::timeout(POLL_INTERVAL * 3, run).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_failing_recorder_does_not_affect_others() {
        let asserter = Asserter::new();
        let mut failing = MockRecorder::new();
        failing.expect_name().return_const("failing");
        failing.expect_record().times(2).returning(|_, _| anyhow::bail!("broken"));
        let (seen, recorder) = block_log();
        let mut collector = collector(&asserter, vec![Box::new(failing), recorder]);

        asserter.push_success(&"0x1");
        asserter.push_success(&block(1));
        asserter.push_success(&block(2));
        asserter.push_success(&None::<Block>);
        collector.poll().await.unwrap();
        assert_eq!(*seen.lock().unwrap(), [1, 2]);
    }

    /// Hand-rolled because a mock's synchronous expectation cannot suspend mid-call.
    #[derive(Debug)]
    struct Rendezvous(Arc<Barrier>);

    #[async_trait]
    impl Recorder<Ethereum> for Rendezvous {
        fn name(&self) -> &'static str {
            "rendezvous"
        }

        async fn record(&mut self, _: &Block, _: &Metrics) -> anyhow::Result<()> {
            self.0.wait().await;
            Ok(())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn recorders_run_concurrently() {
        let barrier = Arc::new(Barrier::new(2));
        let recorders: Vec<Box<dyn Recorder<Ethereum>>> =
            vec![Box::new(Rendezvous(Arc::clone(&barrier))), Box::new(Rendezvous(barrier))];
        let mut collector = collector(&Asserter::new(), recorders);
        tokio::time::timeout(POLL_INTERVAL, collector.record(1, &block(1))).await.unwrap();
    }
}
