use alloy_network::Ethereum;
use alloy_provider::RootProvider;
use base_common_consensus::Predeploys;
use base_common_network::Base;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::{
    AggregateVerifierRecorder, BalanceRecorder, BatchRecorder, Collector,
    DaFootprintScalarRecorder, EventCountRecorder, EventRule, GasPriceOracleRecorder,
    GasTargetRecorder, HealthServer, L1BlockRecorder, L2BlockRecorder, L2ReceiptsRecorder,
    MetricNames, Metrics, NodeHealthChecker, OutputRecorder, OutputSource, Poller, Recorder,
    ReorgRecorder, Rpc, RpcCollectorArgs, ShadowBlockComposer, ShadowBuilderMonitor,
    SnapshotsCollector, TaskGroup,
};

/// The collector process: wires configuration, recorders and services together.
#[derive(Debug)]
pub struct RpcCollector;

impl RpcCollector {
    /// Runs all services until cancelled. An unexpected stop of any service is an error.
    pub async fn run(args: RpcCollectorArgs, cancel: CancellationToken) -> anyhow::Result<()> {
        for builder in args.canary_builders.0.iter().filter(|builder| builder.has_ignored_field) {
            warn!(canary = %builder.name, "ignoring deprecated third field of canary builder");
        }

        let metrics = Metrics::connect(&args.statsd)?;
        let l1 = Rpc::connect::<Ethereum>(&args.l1_rpc_url, Rpc::REQUEST_TIMEOUT)?;
        let l2 = Rpc::connect::<Base>(&args.l2_rpc_url, Rpc::REQUEST_TIMEOUT)?;
        let l1_recorders = Self::l1_recorders(&args, &l1)?;
        let l2_recorders = Self::l2_recorders(&args, &l1, &l2);
        let health = HealthServer::bind(HealthServer::ADDRESS).await?;

        let l1_collector =
            Collector::new("l1", l1, args.poll_l1_interval, l1_recorders, metrics.clone());
        let l2_collector =
            Collector::new("l2", l2, args.poll_l2_interval, l2_recorders, metrics.clone());

        let mut tasks = TaskGroup::new(cancel);
        tasks.spawn("L1 collector", |cancel| l1_collector.run(cancel));
        tasks.spawn("L2 collector", |cancel| l2_collector.run(cancel));

        let l1_nodes = NodeHealthChecker::l1(&args, metrics.clone())?;
        let l2_nodes = NodeHealthChecker::l2(&args, metrics.clone())?;
        tasks.spawn("L1 node health checks", |cancel| l1_nodes.run(cancel));
        tasks.spawn("L2 node health checks", |cancel| l2_nodes.run(cancel));

        for builder in &args.canary_builders.0 {
            let provider = Rpc::connect::<Base>(&builder.rpc_url, Rpc::PROBE_TIMEOUT)?;
            let monitor = ShadowBuilderMonitor::new(
                builder,
                provider.clone(),
                args.poll_shadow_builder_interval,
                args.shadow_builder_grace_period,
                metrics.clone(),
            );
            let composer = ShadowBlockComposer::new(
                builder,
                provider,
                args.poll_shadow_builder_interval,
                metrics.clone(),
            );
            tasks.spawn(format!("shadow builder monitor {}", builder.name), |cancel| {
                monitor.run(cancel)
            });
            tasks.spawn(format!("shadow block composer {}", builder.name), |cancel| {
                composer.run(cancel)
            });
        }

        if let Some(snapshots) = SnapshotsCollector::from_args(&args, metrics.clone())? {
            tasks.spawn("snapshots collector", |cancel| snapshots.run(cancel));
        }

        tasks.spawn("health server", |cancel| health.run(cancel));
        Self::run_tasks(tasks, metrics).await
    }

    /// Runs the tasks while flushing metrics, then sends the metrics left once all have stopped.
    pub async fn run_tasks(mut tasks: TaskGroup, metrics: Metrics) -> anyhow::Result<()> {
        let flusher = metrics.clone();
        tasks.spawn("metrics flusher", |cancel| flusher.run_flusher(cancel));
        let result = tasks.run().await;
        metrics.close().await;
        result
    }

    /// Recorders run on every L1 block.
    pub fn l1_recorders(
        args: &RpcCollectorArgs,
        l1: &RootProvider<Ethereum>,
    ) -> anyhow::Result<Vec<Box<dyn Recorder<Ethereum>>>> {
        let mut recorders: Vec<Box<dyn Recorder<Ethereum>>> = vec![
            Box::new(L1BlockRecorder),
            Box::new(ReorgRecorder::new(l1.clone())),
            Box::new(EventCountRecorder::new(l1.clone(), EventRule::l1(args))),
            Box::new(BatchRecorder {
                inbox: args.ethereum_batch_inbox_address,
                batcher: args.ethereum_batcher_address,
            }),
        ];
        let source = args.output_source()?;
        recorders.push(Box::new(OutputRecorder::new(l1.clone(), source)));
        if let OutputSource::DisputeGameFactory(factory) = source {
            recorders.push(Box::new(AggregateVerifierRecorder::new(l1.clone(), factory)));
        }
        for (metric, account) in [
            (MetricNames::PROPOSER_BALANCE, args.ethereum_proposer_address),
            (MetricNames::BATCH_BALANCE, args.ethereum_batcher_address),
        ] {
            recorders.push(Box::new(BalanceRecorder::native(l1.clone(), metric, account)));
        }
        for call in &args.l1_contract_balance_calls.0 {
            recorders.push(Box::new(BalanceRecorder::from_call(l1.clone(), call.clone())));
        }
        Ok(recorders)
    }

    /// Recorders run on every L2 block.
    pub fn l2_recorders(
        args: &RpcCollectorArgs,
        l1: &RootProvider<Ethereum>,
        l2: &RootProvider<Base>,
    ) -> Vec<Box<dyn Recorder<Base>>> {
        let mut recorders: Vec<Box<dyn Recorder<Base>>> = vec![
            Box::new(L2BlockRecorder),
            Box::new(L2ReceiptsRecorder::new(l2.clone())),
            Box::new(GasTargetRecorder::new(l1.clone(), args.l1_system_config_address)),
            Box::new(DaFootprintScalarRecorder::new(l2.clone())),
            Box::new(GasPriceOracleRecorder::new(l2.clone())),
            Box::new(ReorgRecorder::new(l2.clone())),
            Box::new(EventCountRecorder::new(l2.clone(), EventRule::l2(args))),
        ];
        for (metric, vault) in [
            (MetricNames::SEQUENCER_BALANCE, Predeploys::SEQUENCER_FEE_VAULT),
            (MetricNames::BASE_FEE_BALANCE, Predeploys::BASE_FEE_VAULT),
            (MetricNames::L1_FEE_BALANCE, Predeploys::L1_FEE_VAULT),
        ] {
            recorders.push(Box::new(BalanceRecorder::native(l2.clone(), metric, vault)));
        }
        for call in &args.l2_contract_balance_calls.0 {
            recorders.push(Box::new(BalanceRecorder::from_call(l2.clone(), call.clone())));
        }
        recorders
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use alloy_transport::mock::Asserter;
    use cadence::MetricSink;
    use rstest::rstest;

    use super::*;
    use crate::{
        DefaultTags,
        test_utils::{MockRpc, TestArgs},
    };

    const FACTORY: &str =
        "--dispute-game-factory-address=0x1111111111111111111111111111111111111111";
    const ORACLE: &str = "--output-oracle-address=0x2222222222222222222222222222222222222222";

    #[rstest]
    #[case::dispute_games(&[FACTORY, ORACLE], Some(true))]
    #[case::output_oracle(&[ORACLE], Some(false))]
    #[case::neither(&[], None)]
    fn aggregate_verifiers_need_a_dispute_game_factory(
        #[case] args: &[&str],
        #[case] expected: Option<bool>,
    ) {
        let l1 = MockRpc::provider(&Asserter::new());
        let recorders = RpcCollector::l1_recorders(&TestArgs::parse(args), &l1).ok();
        let watched = recorders.map(|recorders| {
            recorders.iter().any(|recorder| recorder.name() == "aggregate_verifier")
        });
        assert_eq!(watched, expected);
    }

    /// Holds metrics back until it is dropped, like the buffer of a real sink, and sends slowly.
    #[derive(Default)]
    struct BufferingSink {
        buffered: AtomicUsize,
        sent: Arc<AtomicUsize>,
    }

    impl MetricSink for BufferingSink {
        fn emit(&self, metric: &str) -> io::Result<usize> {
            self.buffered.fetch_add(1, Ordering::Relaxed);
            Ok(metric.len())
        }
    }

    impl Drop for BufferingSink {
        fn drop(&mut self) {
            std::thread::sleep(Duration::from_millis(100));
            self.sent.store(self.buffered.load(Ordering::Relaxed), Ordering::Relaxed);
        }
    }

    #[rstest]
    #[case::stopped(true)]
    #[case::failed(false)]
    #[tokio::test]
    async fn sends_metrics_emitted_while_tasks_drain(#[case] succeeds: bool) {
        let sink = BufferingSink::default();
        let sent = Arc::clone(&sink.sent);
        let metrics = Metrics::with_queue(sink, &DefaultTags::default());

        let mut tasks = TaskGroup::new(CancellationToken::new());
        let emitter = metrics.clone();
        tasks.spawn("draining", async move |cancel| {
            cancel.cancelled().await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            emitter.count("c", 1, &[]);
            Ok(())
        });
        tasks.spawn("stopping", async move |cancel| {
            anyhow::ensure!(succeeds, "broken");
            cancel.cancel();
            Ok(())
        });

        assert_eq!(RpcCollector::run_tasks(tasks, metrics).await.is_ok(), succeeds);
        assert_eq!(sent.load(Ordering::Relaxed), 1);
    }
}
