//! Integrated execution, builder, and consensus sequencer command.

use std::sync::{Arc, atomic::AtomicBool};

use base_builder_cli::Args as BuilderArgs;
use base_builder_core::{
    NativePayloadServiceBuilder, ReplicaApiExtension, ReplicaApiExtensionArgs,
    SequencerLeadershipProbe,
};
use base_builder_metering::MeteringStoreExtension;
use base_consensus_cli::{
    CliMetrics, ConsensusNodeArgs, ConsensusNodeConfigArgs, ConsensusNodeOverrides,
    ConsensusNodeStartOptions, EmbeddedSequencerConsensusNodeConfigArgs,
};
use base_consensus_engine::{EngineEndpoint, InMemoryTransport};
use base_execution_chainspec::BaseChainSpec;
use base_execution_cli::{
    ExecutionNodeConfigArgs, StandardBaseRethNode, chainspec::chain_value_parser,
};
use base_node_runner::BaseNodeRunner;
use base_observability_events::{GlobalTransactionEventWriter, TransactionEventGate};
use base_shadow_indexer::{ShadowIndexerConfig, ShadowIndexerExtension};
use base_txpool_rpc::{
    SendRawTransactionValidityConfig, SendRawTransactionValidityExtension, TxPoolRpcConfig,
    TxPoolRpcExtension,
};
use base_upgrade_signal::UpgradeSignalStartupMode;
use clap::Args;
use reth_cli_runner::CliRunner;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::config::ResolvedChainConfig;

/// Arguments for `base sequencer`.
#[derive(Args, Clone, Debug)]
pub(crate) struct SequencerCommand {
    /// Execution chain spec to use instead of the root chain selection.
    #[arg(long = "execution-chain", value_parser = chain_value_parser)]
    pub(crate) execution_chain: Option<Arc<BaseChainSpec>>,

    /// Embedded execution node arguments.
    #[command(flatten)]
    pub(crate) execution: ExecutionNodeConfigArgs,

    /// Embedded builder arguments.
    #[command(flatten)]
    pub(crate) builder: BuilderArgs,

    /// Embedded consensus sequencer arguments.
    #[command(flatten)]
    pub(crate) consensus: EmbeddedSequencerConsensusNodeConfigArgs,
}

impl SequencerCommand {
    /// Runs the `sequencer` flavor with execution, builder, and consensus in one process.
    pub(crate) fn run(self, resolved_chain: ResolvedChainConfig) -> eyre::Result<()> {
        let Self { execution_chain, execution, mut builder, consensus } = self;
        let mut execution_chain = match execution_chain {
            Some(chain) => chain,
            None => resolved_chain.execution_chain_spec()?,
        };
        let consensus_chain = resolved_chain.consensus_chain_args();
        let mut consensus_config: ConsensusNodeConfigArgs = consensus.into();
        builder.rollup_args.upgrade_signal.apply_chain_default(execution_chain.chain().id());
        builder
            .rollup_args
            .upgrade_signal_l1_rpc
            .apply_default_from(&consensus_config.l1_rpc_args.l1_eth_rpc);
        consensus_config.upgrade_signal = builder.rollup_args.upgrade_signal.clone();
        // The consensus node runs in this process, so its own admin API answers whether this
        // sequencer is active unless a consensus URL is configured explicitly.
        let transaction_events = builder.transaction_events.clone();
        let leadership_config =
            builder.leadership_config(consensus_config.rpc_flags.local_admin_url())?;
        if transaction_events.enabled && leadership_config.is_none() {
            // Journaling must not keep a sequencer from starting, but an ungated journal on a
            // standby repeats the leader's rows, so say so where the operator will see it.
            warn!(
                rpc_disabled = consensus_config.rpc_flags.rpc_disabled,
                enable_admin = consensus_config.rpc_flags.enable_admin,
                "transaction event journal is not gated on sequencer leadership: the embedded \
                 consensus admin RPC is unavailable and no consensus URL is configured; every \
                 sequencer, standbys included, journals"
            );
        }
        let consensus_args = ConsensusNodeArgs::new(consensus_chain, consensus_config);
        let mut rollup_config = consensus_args.load_rollup_config()?;
        Arc::make_mut(&mut execution_chain).block_time = Some(rollup_config.block_time);

        let rollup_args = builder.rollup_args.clone();
        let sequencer_rpc = rollup_args.sequencer.clone();
        let metering_provider: base_builder_core::SharedMeteringProvider =
            Arc::new(builder.build_metering_store());
        let replica_api_config = builder.replica_api_config();
        // This command builds its `BaseNodeRunner` directly, so it initializes the builder's
        // transaction event journal itself. The gate keeps the journal to the active sequencer.
        // A probed gate starts closed: execution serves RPC before the embedded consensus node
        // can answer, and a sequencer cannot be active before that, so an open gate would only
        // let every standby journal during startup.
        let transaction_event_gate = TransactionEventGate::new(leadership_config.is_none());
        let leader = Arc::<AtomicBool>::default();
        GlobalTransactionEventWriter::init_gated(
            transaction_events.enabled.then(|| transaction_events.writer_config()),
            transaction_event_gate.clone(),
        )?;
        // Build the shadow-indexer config before `into_builder_config` consumes `builder`. The
        // config carries an `enabled` flag (false unless ENABLE_SHADOW_INDEXER is set), so the
        // ExEx is installed unconditionally and no-ops for non-shadow sequencers.
        let shadow_indexer_config = ShadowIndexerConfig::try_from(&builder.shadow_indexer)?;
        let builder_config = builder.into_builder_config(Arc::clone(&metering_provider))?;
        let da_config = builder_config.da_config.clone();
        let gas_limit_config = builder_config.gas_limit_config.clone();
        let manifest_precheck_enabled = builder_config.manifest_precheck_enabled;
        let mempool = Arc::clone(&builder_config.mempool);

        CliRunner::try_default_runtime()?.run_command_until_exit(|ctx| async move {
            // Lives until the node stops; dropping it stops the leadership polling.
            let _leadership_probe = leadership_config
                .map(|config| {
                    SequencerLeadershipProbe::spawn(
                        config,
                        transaction_event_gate,
                        Arc::clone(&leader),
                    )
                })
                .transpose()?;
            rollup_args
                .upgrade_signal
                .apply_startup_to_sinks(
                    &rollup_args.upgrade_signal_l1_rpc,
                    "integrated sequencer startup",
                    execution_chain.chain().id(),
                    Arc::make_mut(&mut execution_chain),
                    &mut rollup_config,
                )
                .await?;

            let upgrade_signal_l1_rpc =
                rollup_args.upgrade_signal_l1_rpc.upgrade_signal_l1_rpc.clone();
            let execution =
                execution.into_runtime_config(execution_chain).with_unified_auth_endpoint();

            let task_executor = ctx.task_executor.clone();
            let builder = execution.into_default_node_builder(ctx)?;
            let mut runner = BaseNodeRunner::new(rollup_args.clone())
                .with_da_config(da_config)
                .with_gas_limit_config(gas_limit_config)
                .with_manifest_precheck_enabled(manifest_precheck_enabled)
                .with_service_builder(NativePayloadServiceBuilder::new(builder_config));
            runner.install_ext::<MeteringStoreExtension>(Arc::clone(&metering_provider));
            runner.install_ext::<TxPoolRpcExtension>(TxPoolRpcConfig {
                sequencer_rpc,
                mempool: Arc::clone(&mempool),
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
            StandardBaseRethNode::install_upgrade_signal_runtime_extension(
                &mut runner,
                &rollup_args,
            )?;

            let launched = runner.launch(builder).await?;
            // Execution launch installs the shared reth recorder. The standalone metrics flag
            // controls a separate endpoint, not emission into this recorder.
            CliMetrics::init_rollup_config(&rollup_config);
            let _upgrade_countdown_metrics =
                CliMetrics::spawn_upgrade_countdown_recorder(rollup_config.clone());

            let l2_engine = EngineEndpoint::InMemory {
                transport: InMemoryTransport { module: launched.auth_module },
                engine_api: launched.engine_api,
            };
            let handle = launched.handle;
            // Keep the execution node handle alive until both services have coordinated shutdown.
            let execution_node = handle.node;
            let execution_exit = handle.node_exit_future;

            let consensus_cancellation = CancellationToken::new();
            let consensus_exit = consensus_args.start_with_options(
                ConsensusNodeStartOptions::new(rollup_config)
                    .with_payload_ready(launched.payload_ready)
                    .with_overrides(ConsensusNodeOverrides::embedded_execution(
                        l2_engine,
                        upgrade_signal_l1_rpc,
                    ))
                    .with_cancellation(consensus_cancellation.clone())
                    .with_upgrade_signal_startup_mode(UpgradeSignalStartupMode::AlreadyApplied),
            );
            tokio::pin!(execution_exit);
            tokio::pin!(consensus_exit);

            let result = tokio::select! {
                result = &mut execution_exit => {
                    consensus_cancellation.cancel();
                    let consensus_result = consensus_exit.await;
                    result?;
                    consensus_result
                }
                result = &mut consensus_exit => {
                    let consensus_result = result;
                    task_executor
                        .initiate_graceful_shutdown()
                        .map_err(|e| eyre::eyre!("failed to signal execution node shutdown: {e}"))?
                        .ignore_guard()
                        .await;
                    let execution_result = execution_exit.await;
                    consensus_result?;
                    execution_result
                }
            };

            drop(execution_node);
            result
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use base_builder_core::MeteringProvider;
    use base_consensus_cli::ConsensusNodeConfigArgs;
    use clap::{CommandFactory, Parser};

    use crate::{cli::BaseCli, commands::BaseCommand};

    const REQUIRED_CONSENSUS_ARGS: &[&str] =
        &["--l1-eth-rpc", "http://localhost:8545", "--l1-beacon", "http://localhost:5052"];
    const SEQUENCER_KEY: &str = "bcc617ea05150ff60490d3c6058630ba94ae9f12a02a87efd291349ca0e54e0a";

    fn sequencer_args(args: &'static [&'static str]) -> Vec<&'static str> {
        let mut full_args = Vec::from(args);
        full_args.extend_from_slice(REQUIRED_CONSENSUS_ARGS);
        full_args
    }

    #[test]
    fn parses_execution_consensus_builder_and_sequencer_args() {
        let cli = BaseCli::parse_from(sequencer_args(&[
            "base",
            "sequencer",
            "--port",
            "30333",
            "--rpc.port",
            "9546",
            "--builder.predicate-eval-hard-cutoff-ms",
            "25",
            "--rollup.sequencer",
            "http://localhost:8545",
            "--rollup.sequencer-headers",
            "Authorization: Bearer token",
            "--sequencer.stopped",
            "--conductor.rpc",
            "http://localhost:9090",
            "--p2p.sequencer.key",
            SEQUENCER_KEY,
        ]));

        let BaseCommand::Sequencer(sequencer) = cli.command else {
            panic!("expected sequencer command");
        };

        assert_eq!(sequencer.execution.network.port, 30333);
        assert_eq!(sequencer.consensus.rpc_flags.listen_port, 9546);
        assert_eq!(sequencer.builder.predicate_eval_hard_cutoff_ms, 25);
        assert_eq!(
            sequencer.builder.rollup_args.sequencer.as_deref(),
            Some("http://localhost:8545")
        );
        assert_eq!(
            sequencer.builder.rollup_args.sequencer_headers,
            vec!["Authorization: Bearer token"]
        );
        assert!(sequencer.consensus.sequencer_flags.stopped);
        assert_eq!(
            sequencer.consensus.sequencer_flags.conductor_rpc.as_ref().map(url::Url::as_str),
            Some("http://localhost:9090/")
        );
        assert!(sequencer.consensus.p2p_flags.signer.sequencer_key.is_some());
    }

    #[test]
    fn parses_shadow_indexer_args_and_builds_config() {
        use base_shadow_indexer::ShadowIndexerConfig;

        let cli = BaseCli::parse_from(sequencer_args(&[
            "base",
            "sequencer",
            "--p2p.sequencer.key",
            SEQUENCER_KEY,
            "--enable-shadow-indexer",
            "--shadow-indexer.db-host",
            "shadow-db.internal",
            "--shadow-indexer.db-password",
            "hunter2",
        ]));

        let BaseCommand::Sequencer(sequencer) = cli.command else {
            panic!("expected sequencer command");
        };

        assert!(sequencer.builder.shadow_indexer.enable_shadow_indexer);
        let config = ShadowIndexerConfig::try_from(&sequencer.builder.shadow_indexer)
            .expect("shadow indexer config should build from valid args");
        assert!(config.enabled);
    }

    #[test]
    fn parses_resource_metering_schedule_in_sequencer_command() {
        let dir = tempfile::tempdir().expect("tempdir");
        let schedule_path = dir.path().join("schedule.json");
        std::fs::write(
            &schedule_path,
            r#"{
                "version": 1,
                "dimensions": [{
                    "name": "compute",
                    "blockLimit": 1000,
                    "transactionLimit": 500,
                    "baseGasWeight": 1,
                    "operations": [{"name": "SSTORE", "gasUsedWeight": 2, "countCost": 10}],
                    "dryRun": true
                }]
            }"#,
        )
        .expect("write temp schedule");

        let schedule_path_str = schedule_path.to_str().expect("utf-8 schedule path");
        let args = sequencer_args(&[
            "base",
            "sequencer",
            "--p2p.sequencer.key",
            SEQUENCER_KEY,
            "--builder.enable-resource-metering",
        ]);
        let cli = BaseCli::try_parse_from(
            args.into_iter().chain(["--payload.resource-metering-schedule", schedule_path_str]),
        )
        .expect("sequencer command should accept --payload.resource-metering-schedule");

        let BaseCommand::Sequencer(sequencer) = cli.command else {
            panic!("expected sequencer command");
        };

        assert!(sequencer.builder.enable_resource_metering);
        assert_eq!(
            sequencer.builder.resource_metering_schedule.as_deref(),
            Some(schedule_path.as_path())
        );

        let metering_provider: base_builder_core::SharedMeteringProvider =
            Arc::new(sequencer.builder.build_metering_store());
        let builder_config = sequencer
            .builder
            .into_builder_config(Arc::clone(&metering_provider))
            .expect("valid schedule should build active BuilderConfig");

        assert!(builder_config.resource_metering.enabled);
        assert!(builder_config.resource_metering.is_active());
        assert_eq!(builder_config.resource_metering.schedule.dimensions.len(), 1);
    }

    #[test]
    fn builder_and_sequencer_parse_identical_metering_flags_envs_and_validation() {
        #[derive(clap::Parser)]
        struct StandaloneBuilderCli {
            #[command(flatten)]
            args: base_builder_cli::Args,
        }
        let builder_cmd = StandaloneBuilderCli::command();
        let seq_cmd = BaseCli::command();
        let seq_sub = seq_cmd.find_subcommand("sequencer").expect("sequencer subcommand");
        for cmd in [&builder_cmd, seq_sub] {
            let enable = cmd
                .get_arguments()
                .find(|a| a.get_long() == Some("builder.enable-resource-metering"))
                .unwrap();
            assert_eq!(
                enable.get_env(),
                Some(std::ffi::OsStr::new("BUILDER_ENABLE_RESOURCE_METERING"))
            );
            let sched = cmd
                .get_arguments()
                .find(|a| a.get_long() == Some("payload.resource-metering-schedule"))
                .unwrap();
            assert_eq!(
                sched.get_env(),
                Some(std::ffi::OsStr::new("PAYLOAD_RESOURCE_METERING_SCHEDULE"))
            );
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let valid_path = dir.path().join("valid.json");
        std::fs::write(&valid_path, r#"{"version":1,"dimensions":[{"name":"compute","blockLimit":1000,"transactionLimit":500,"baseGasWeight":1,"dryRun":true}]}"#).unwrap();
        let valid_str = valid_path.to_str().unwrap();
        let b_on = StandaloneBuilderCli::try_parse_from([
            "base-builder",
            "--builder.enable-resource-metering",
            "--payload.resource-metering-schedule",
            valid_str,
        ])
        .unwrap()
        .args;
        let BaseCommand::Sequencer(s_on) = BaseCli::try_parse_from(
            sequencer_args(&[
                "base",
                "sequencer",
                "--p2p.sequencer.key",
                SEQUENCER_KEY,
                "--builder.enable-resource-metering",
            ])
            .into_iter()
            .chain(["--payload.resource-metering-schedule", valid_str]),
        )
        .unwrap()
        .command
        else {
            panic!()
        };
        let b_store = Arc::new(b_on.build_metering_store());
        let s_store = Arc::new(s_on.builder.build_metering_store());
        assert!(b_store.is_enabled() && s_store.is_enabled());
        let b_cfg = b_on.into_builder_config(b_store).unwrap();
        let s_cfg = s_on.builder.into_builder_config(s_store).unwrap();
        assert!(b_cfg.resource_metering.is_active() && s_cfg.resource_metering.is_active());
        assert_eq!(b_cfg.resource_metering.schedule, s_cfg.resource_metering.schedule);
        let no_dry_run = dir.path().join("missing-dry-run.json");
        std::fs::write(&no_dry_run, r#"{"version":1,"dimensions":[{"name":"compute","blockLimit":1000,"baseGasWeight":1}]}"#).unwrap();
        let no_dry_str = no_dry_run.to_str().unwrap();
        let b_bad = StandaloneBuilderCli::try_parse_from([
            "base-builder",
            "--builder.enable-resource-metering",
            "--payload.resource-metering-schedule",
            no_dry_str,
        ])
        .unwrap()
        .args;
        let BaseCommand::Sequencer(s_bad) = BaseCli::try_parse_from(
            sequencer_args(&[
                "base",
                "sequencer",
                "--p2p.sequencer.key",
                SEQUENCER_KEY,
                "--builder.enable-resource-metering",
            ])
            .into_iter()
            .chain(["--payload.resource-metering-schedule", no_dry_str]),
        )
        .unwrap()
        .command
        else {
            panic!()
        };
        let b_err = b_bad
            .into_builder_config(Arc::new(base_builder_metering::MeteringStore::default()))
            .unwrap_err()
            .to_string();
        let s_err = s_bad
            .builder
            .into_builder_config(Arc::new(base_builder_metering::MeteringStore::default()))
            .unwrap_err()
            .to_string();
        assert_eq!(b_err, s_err);
        assert!(b_err.contains(no_dry_str));
    }

    #[test]
    fn shadow_indexer_defaults_to_disabled() {
        let cli = BaseCli::parse_from(sequencer_args(&[
            "base",
            "sequencer",
            "--p2p.sequencer.key",
            SEQUENCER_KEY,
        ]));

        let BaseCommand::Sequencer(sequencer) = cli.command else {
            panic!("expected sequencer command");
        };

        assert!(!sequencer.builder.shadow_indexer.enable_shadow_indexer);
    }

    #[test]
    fn parses_without_l2_engine_rpc() {
        let cli = BaseCli::parse_from(sequencer_args(&[
            "base",
            "sequencer",
            "--p2p.sequencer.key",
            SEQUENCER_KEY,
        ]));

        assert!(matches!(cli.command, BaseCommand::Sequencer(_)));
    }

    #[test]
    fn parses_upgrade_signal_args() {
        let cli = BaseCli::parse_from(sequencer_args(&[
            "base",
            "sequencer",
            "--p2p.sequencer.key",
            SEQUENCER_KEY,
            "--upgrade-signal.contract",
            "0x0000000000000000000000000000000000000001",
        ]));

        let BaseCommand::Sequencer(sequencer) = cli.command else {
            panic!("expected sequencer command");
        };

        assert_eq!(
            sequencer
                .builder
                .rollup_args
                .upgrade_signal
                .contract_address
                .map(|address| address.to_string()),
            Some("0x0000000000000000000000000000000000000001".to_string())
        );
    }

    #[test]
    fn preserves_explicit_upgrade_signal_l1_rpc() {
        let cli = BaseCli::parse_from(sequencer_args(&[
            "base",
            "sequencer",
            "--p2p.sequencer.key",
            SEQUENCER_KEY,
            "--upgrade-signal.contract",
            "0x0000000000000000000000000000000000000001",
            "--upgrade-signal.l1-rpc",
            "http://finalized-l1:8545",
        ]));

        let BaseCommand::Sequencer(mut sequencer) = cli.command else {
            panic!("expected sequencer command");
        };
        let consensus_config: ConsensusNodeConfigArgs = sequencer.consensus.clone().into();

        sequencer
            .builder
            .rollup_args
            .upgrade_signal_l1_rpc
            .apply_default_from(&consensus_config.l1_rpc_args.l1_eth_rpc);

        assert_eq!(
            sequencer
                .builder
                .rollup_args
                .upgrade_signal_l1_rpc
                .upgrade_signal_l1_rpc
                .as_ref()
                .map(|url| url.as_str()),
            Some("http://finalized-l1:8545/")
        );
    }

    #[test]
    fn rejects_sequencer_mode_arg() {
        let err = BaseCli::try_parse_from(sequencer_args(&[
            "base",
            "sequencer",
            "--mode",
            "sequencer",
            "--p2p.sequencer.key",
            SEQUENCER_KEY,
        ]))
        .unwrap_err();

        let rendered = err.to_string();
        assert!(rendered.contains("--mode"));
    }
}
