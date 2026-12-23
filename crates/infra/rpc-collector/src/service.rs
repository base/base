use alloy_network::Ethereum;
use alloy_provider::RootProvider;
use base_common_consensus::Predeploys;
use base_common_network::Base;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::{
    AggregateVerifierRecorder, BalanceRecorder, BatchRecorder, Collector,
    DaFootprintScalarRecorder, EventCountRecorder, EventRule, GasPriceOracleRecorder,
    GasTargetRecorder, HealthServer, L2BlockRecorder, L2ReceiptsRecorder, LatestBlockRecorder,
    MetricNames, Metrics, NodeHealthChecker, OutputRecorder, OutputSource, Recorder, ReorgRecorder,
    Rpc, RpcCollectorArgs, ShadowBlockComposer, ShadowBuilderMonitor, SnapshotsCollector,
    TaskGroup,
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
        let l2_recorders = Self::l2_recorders(&args, &l1, &l2)?;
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
                builder.name.clone(),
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
        tasks.spawn("metrics flusher", |cancel| metrics.run_flusher(cancel));
        tasks.run().await
    }

    /// Recorders run on every L1 block.
    pub fn l1_recorders(
        args: &RpcCollectorArgs,
        l1: &RootProvider<Ethereum>,
    ) -> anyhow::Result<Vec<Box<dyn Recorder<Ethereum>>>> {
        let mut recorders: Vec<Box<dyn Recorder<Ethereum>>> = vec![
            Box::new(LatestBlockRecorder),
            Box::new(BalanceRecorder::native(
                l1.clone(),
                MetricNames::PROPOSER_BALANCE,
                args.ethereum_proposer_address,
            )),
            Box::new(BalanceRecorder::native(
                l1.clone(),
                MetricNames::BATCH_BALANCE,
                args.ethereum_batcher_address,
            )),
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
    ) -> anyhow::Result<Vec<Box<dyn Recorder<Base>>>> {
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
        Ok(recorders)
    }
}
