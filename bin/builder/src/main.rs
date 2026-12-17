#![doc = include_str!("../README.md")]
#![doc(issue_tracker_base_url = "https://github.com/base/base/issues/")]
#![cfg_attr(docsrs, feature(doc_cfg, doc_auto_cfg))]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

use std::sync::{Arc, atomic::AtomicBool};

use base_builder_cli::Args;
use base_builder_core::{
    NativePayloadServiceBuilder, ReplicaApiExtension, ReplicaApiExtensionArgs,
    SequencerLeadershipProbe,
};
use base_builder_metering::MeteringStoreExtension;
use base_execution_cli::{Cli, StandardBaseRethNode};
use base_node_runner::BaseNodeRunner;
use base_observability_events::{GlobalTransactionEventWriter, TransactionEventGate};
use base_shadow_indexer::{ShadowIndexerConfig, ShadowIndexerExtension};
use base_txpool_rpc::{
    SendRawTransactionValidityConfig, SendRawTransactionValidityExtension, TxPoolRpcConfig,
    TxPoolRpcExtension,
};

type BuilderCli = Cli<Args>;

#[global_allocator]
static ALLOC: reth_cli_util::allocator::Allocator = reth_cli_util::allocator::new_allocator();

#[cfg(all(feature = "jemalloc-prof", unix))]
#[unsafe(export_name = "malloc_conf")]
static MALLOC_CONF: &[u8] = b"prof:true,prof_active:true,lg_prof_sample:19\0";

fn main() {
    base_reth_cli::init_keccak_cache!();
    base_cli_utils::init_common!();
    base_reth_cli::init_reth!();
    base_reth_cli::init_snapshots!();
    base_reth_cli::init_engine!();

    let cli = base_cli_utils::parse_cli!(BuilderCli);

    cli.run(|builder, builder_args| async move {
        let rollup_args = builder_args.rollup_args.clone();
        let builder =
            StandardBaseRethNode::apply_initial_upgrade_signal(builder, &builder_args).await?;

        let metering_provider: base_builder_core::SharedMeteringProvider =
            Arc::new(builder_args.build_metering_store());
        let transaction_event_gate = TransactionEventGate::default();
        GlobalTransactionEventWriter::init_gated(
            builder_args
                .transaction_events
                .enabled
                .then(|| builder_args.transaction_events.writer_config()),
            transaction_event_gate.clone(),
        )?;
        // Journals only the active sequencer's events, and tells the mempool whether it leads:
        // the probe closes the gate while the consensus node reports this sequencer as inactive.
        // Lives until the node stops.
        let leader = Arc::<AtomicBool>::default();
        let _leadership_probe = builder_args
            .leadership_config(None)?
            .map(|config| {
                SequencerLeadershipProbe::spawn(config, transaction_event_gate, Arc::clone(&leader))
            })
            .transpose()?;

        let replica_api_config = builder_args.replica_api_config();
        let shadow_indexer_config = ShadowIndexerConfig::try_from(&builder_args.shadow_indexer)?;
        let builder_config = builder_args.into_builder_config(Arc::clone(&metering_provider))?;
        let da_config = builder_config.da_config.clone();
        let gas_limit_config = builder_config.gas_limit_config.clone();
        let manifest_precheck_enabled = builder_config.manifest_precheck_enabled;
        let mempool = Arc::clone(&builder_config.mempool);

        let mut runner = BaseNodeRunner::new(rollup_args.clone())
            .with_da_config(da_config)
            .with_gas_limit_config(gas_limit_config)
            .with_manifest_precheck_enabled(manifest_precheck_enabled)
            .with_service_builder(NativePayloadServiceBuilder::new(builder_config));
        runner.install_ext::<MeteringStoreExtension>(Arc::clone(&metering_provider));
        runner.install_ext::<TxPoolRpcExtension>(TxPoolRpcConfig {
            mempool: Arc::clone(&mempool),
            ..Default::default()
        });
        runner.install_ext::<ReplicaApiExtension>(
            ReplicaApiExtensionArgs::from(replica_api_config)
                .with_metering_provider(metering_provider)
                .with_mempool(mempool)
                .with_leader(leader),
        );
        runner.install_ext::<SendRawTransactionValidityExtension>(
            SendRawTransactionValidityConfig {
                max_validity_predicates: replica_api_config.max_validity_predicates,
                validity_signature_mode: replica_api_config.validity_signature_mode,
                ..Default::default()
            },
        );
        runner.install_ext::<ShadowIndexerExtension>(shadow_indexer_config);
        StandardBaseRethNode::install_upgrade_signal_runtime_extension(&mut runner, &rollup_args)?;
        runner.add_started_callback(|| {
            base_cli_utils::register_version_metrics!();
            Ok(())
        });

        runner.run(builder).await
    })
    .unwrap();
}
