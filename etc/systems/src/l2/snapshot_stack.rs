//! L1-free snapshot-backed L2 stack for development and benchmarking.

use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use alloy_provider::{Provider, RootProvider};
use alloy_rpc_types_engine::JwtSecret;
use alloy_rpc_types_eth::SyncStatus as EthSyncStatus;
use base_common_genesis::{BaseFeature, BaseUpgrade, RollupConfig, SystemConfig};
use base_common_network::Base;
use base_consensus_node::StandalonePrefund;
use base_execution_chainspec::BaseChainSpec;
use base_execution_payload_builder::PostStateRootCohort;
use base_execution_txpool::ValiditySignatureMode;
use eyre::{Result, WrapErr, ensure};
use reth_ethereum_forks::ForkCondition;
use reth_primitives_traits::SealedHeader;
use url::Url;

use super::{
    ChainSpecSource, InProcessBuilder, InProcessBuilderConfig, InProcessClient,
    InProcessClientConfig, InProcessFollowConsensus, InProcessFollowConsensusConfig,
    InProcessNodeRuntime, InProcessStandaloneSequencer, InProcessStandaloneSequencerConfig,
    L2ContainerConfig, SnapshotBoundary,
};
use crate::{DevnetBlockInterval, DevnetSnapshotConfig, RootManifestArgs};

const SNAPSHOT_STARTUP_LEAD: Duration = Duration::from_secs(30);
const SNAPSHOT_EL_READY_TIMEOUT: Duration = Duration::from_secs(30);
const SNAPSHOT_ADVANCE_TIMEOUT: Duration = Duration::from_secs(60);

/// Configuration for an L1-free snapshot-backed L2 stack.
#[derive(Debug, Clone)]
pub struct SnapshotL2StackConfig {
    /// Caller-owned writable snapshot datadirs and expected identity.
    pub snapshot: DevnetSnapshotConfig,
    /// Optional stable port assignments.
    pub container_config: Option<L2ContainerConfig>,
}

/// A running builder/standalone-sequencer/follow-client snapshot stack.
#[derive(Debug)]
pub struct SnapshotL2Stack {
    builder: InProcessBuilder,
    boundary: SnapshotBoundary,
    standalone_consensus: Option<InProcessStandaloneSequencer>,
    client: Option<InProcessClient>,
    follow_consensus: Option<InProcessFollowConsensus>,
    follow_config: Option<InProcessFollowConsensusConfig>,
    block_interval: DevnetBlockInterval,
    block_gas_limit: u64,
    rollup_config: Arc<RollupConfig>,
    chain_id: u64,
}

impl SnapshotL2Stack {
    /// Starts an L1-free stack from separate builder and client snapshot datadirs.
    pub async fn start(config: SnapshotL2StackConfig) -> Result<Self> {
        let mut stack = Self::start_sequencer(config).await?;
        stack.start_validator().await?;
        stack.wait_for_validator().await?;
        Ok(stack)
    }

    /// Starts only the sequencing phase of an L1-free snapshot stack.
    pub async fn start_sequencer(config: SnapshotL2StackConfig) -> Result<Self> {
        let container = config.container_config.as_ref();
        let prefund = config
            .snapshot
            .prefund
            .map(|value| StandalonePrefund { address: value.address, amount: value.amount });
        let block_interval = config.snapshot.block_interval;
        let mut chain = config.snapshot.chain.resolve()?;
        let first_block_timestamp = Self::schedule_anchor(SystemTime::now())?;
        if let Some(experiment) = &config.snapshot.root_experiment {
            experiment.apply(&mut chain, first_block_timestamp);
        }
        let canonical_rollup_config = Arc::clone(&chain.rollup_config);
        let chain_spec = Arc::new(Self::chain_spec(
            (*chain.chain_spec).clone(),
            first_block_timestamp,
            block_interval,
        ));
        let jwt_secret = JwtSecret::random();
        // Experiment cohorts re-execute their own blocks instead of trusting the built output, so
        // the builder validates every timestamp and needs the anchored execution schedule. The
        // head comes from the restored datadir because the builder must start before RPC can
        // report the boundary.
        let experiment_head = config
            .snapshot
            .root_experiment
            .as_ref()
            .map(|_| {
                RootManifestArgs::static_tip(
                    &config.snapshot.builder_datadir,
                    chain.chain_spec.genesis().number.unwrap_or_default(),
                )
            })
            .transpose()?
            .map(|(number, _)| number);
        let builder_chain_spec = match experiment_head {
            Some(head) => Arc::new(Self::anchored_chain_spec(
                (*chain.chain_spec).clone(),
                head,
                first_block_timestamp,
                block_interval,
            )?),
            None => Arc::clone(&chain_spec),
        };

        let deferred_lag = config
            .snapshot
            .root_experiment
            .as_ref()
            .filter(|experiment| experiment.cohort == PostStateRootCohort::Deferred)
            .map(|experiment| experiment.lag);
        let builder_persistence_threshold = deferred_lag.unwrap_or(0);
        let builder_persistence_backpressure_threshold = block_interval
            .snapshot_persistence_backpressure_threshold()
            .max(builder_persistence_threshold.saturating_add(1));

        let builder = InProcessBuilder::start(InProcessBuilderConfig {
            runtime: InProcessNodeRuntime::Host,
            engine_sharing: config.snapshot.builder_engine,
            chain_spec: builder_chain_spec,
            datadir: Some(config.snapshot.builder_datadir),
            jwt_secret,
            http_port: container.and_then(|value| value.builder_http_port),
            ws_port: container.and_then(|value| value.builder_ws_port),
            auth_port: container.and_then(|value| value.builder_auth_port),
            p2p_port: container.and_then(|value| value.builder_p2p_port),
            metrics_port: None,
            extra_extensions: Vec::new(),
            validity_signature_mode: ValiditySignatureMode::Off,
            persistence_threshold: Some(builder_persistence_threshold),
            persistence_backpressure_threshold: Some(builder_persistence_backpressure_threshold),
            txpool_max_transactions: Some(150_000),
            txpool_max_size_mb: Some(1_024),
            txpool_max_account_slots: Some(1_024),
            root_experiment: config.snapshot.root_experiment.clone(),
        })
        .await
        .wrap_err("failed to start snapshot builder")?;
        let boundary = SnapshotBoundary::read(
            builder.rpc_url()?,
            Arc::clone(&canonical_rollup_config),
            chain.l2_chain_id,
            config.snapshot.expected_head,
        )
        .await
        .wrap_err("snapshot preflight failed")?;
        ensure!(
            first_block_timestamp > boundary.head.timestamp,
            "snapshot boundary timestamp must be earlier than the local schedule anchor"
        );
        ensure!(
            experiment_head.is_none_or(|head| head == boundary.head.number),
            "builder execution schedule was anchored at a different head than the snapshot boundary"
        );
        let system_config = Self::with_snapshot_overrides(
            boundary.system_config,
            block_interval,
            config.snapshot.block_gas_limit,
            config.snapshot.eip1559_elasticity_override,
        );
        let block_gas_limit = system_config.gas_limit;
        let rollup_config = Arc::new(Self::anchored_rollup_config(
            (*canonical_rollup_config).clone(),
            boundary.head.number,
            first_block_timestamp,
            block_interval,
        )?);
        // The builder starts before the boundary is known; the client validates the produced range,
        // so it needs the execution schedule anchored like the rollup config.
        let client_chain_spec = Arc::new(Self::anchored_chain_spec(
            (*chain.chain_spec).clone(),
            boundary.head.number,
            first_block_timestamp,
            block_interval,
        )?);

        let builder_rpc_url = builder.rpc_url()?.to_string();
        let client_config = config.snapshot.client_datadir.map(|datadir| InProcessClientConfig {
            runtime: InProcessNodeRuntime::Host,
            chain_spec: ChainSpecSource::Parsed(client_chain_spec),
            datadir: Some(datadir),
            jwt_secret,
            builder_rpc_url,
            builder_p2p_enode: builder.p2p_enode(),
            http_port: container.and_then(|value| value.client_http_port),
            ws_port: container.and_then(|value| value.client_ws_port),
            auth_port: container.and_then(|value| value.client_auth_port),
            p2p_port: container.and_then(|value| value.client_p2p_port),
            metrics_port: None,
            persistence_threshold: Some(0),
            persistence_backpressure_threshold: Some(
                block_interval.snapshot_persistence_backpressure_threshold(),
            ),
            state_root_task_compare_updates: false,
            tx_forwarding_config: None,
            upgrade_signal: None,
            extra_extensions: Vec::new(),
            validity_signature_mode: ValiditySignatureMode::Off,
        });
        let client = match client_config {
            Some(client_config) => Some(
                InProcessClient::start(client_config)
                    .await
                    .wrap_err("failed to start snapshot client")?,
            ),
            None => None,
        };
        Self::wait_for_el_ready(builder.rpc_url()?, SNAPSHOT_EL_READY_TIMEOUT).await?;
        if let Some(client) = &client {
            Self::wait_for_el_ready(client.rpc_url()?, SNAPSHOT_EL_READY_TIMEOUT).await?;
        }
        Self::ensure_schedule_anchor_is_future(first_block_timestamp, SystemTime::now())?;

        let unused_l1_url = Url::parse("http://127.0.0.1:1").expect("valid unused L1 URL");
        let follow_config = match &client {
            Some(client) => Some(InProcessFollowConsensusConfig {
                rollup_config: rollup_config.as_ref().clone(),
                jwt_secret,
                l1_rpc_url: unused_l1_url,
                local_l2_rpc_url: client.rpc_url()?,
                source_l2_rpc_url: builder.rpc_url()?,
                l2_engine_url: client.engine_url()?,
                rpc_port: container.and_then(|value| value.client_consensus_rpc_port),
                // Keep catch-up observable by the per-block Prometheus scraper. This does not
                // alter measured execution latency; it only prevents multiple canonical inserts
                // between scrapes while the validator processes the already-produced range.
                insert_delay: Duration::from_millis(100),
                upgrade_signal: None,
            }),
            None => None,
        };
        let mut standalone_consensus =
            InProcessStandaloneSequencer::start(InProcessStandaloneSequencerConfig {
                rollup_config: rollup_config.as_ref().clone(),
                jwt_secret,
                l2_engine_url: builder.engine_url()?,
                l1_info: boundary.l1_info,
                system_config,
                prefund,
                schedule_delay: Duration::ZERO,
            })
            .await
            .wrap_err("failed to start snapshot standalone consensus")?;

        let target = boundary
            .head
            .number
            .checked_add(2)
            .ok_or_else(|| eyre::eyre!("snapshot boundary block number overflow"))?;
        tokio::select! {
            result = Self::wait_for_block(builder.rpc_url()?, target, SNAPSHOT_ADVANCE_TIMEOUT) => {
                result.wrap_err("snapshot builder did not produce two descendants")?;
            }
            error = standalone_consensus.next_error() => {
                eyre::bail!("standalone consensus failed before advancing snapshot: {error}");
            }
        }

        Ok(Self {
            builder,
            boundary,
            standalone_consensus: Some(standalone_consensus),
            client,
            follow_consensus: None,
            follow_config,
            block_interval,
            block_gas_limit,
            rollup_config: canonical_rollup_config,
            chain_id: chain.l2_chain_id,
        })
    }

    /// Stops block production while leaving the builder RPC available as validator input.
    pub async fn stop_sequencer(&mut self) -> Result<()> {
        let consensus = self
            .standalone_consensus
            .take()
            .ok_or_else(|| eyre::eyre!("snapshot sequencer is not running"))?;
        consensus.shutdown().await;
        Ok(())
    }

    /// Starts the full validator so it can process the sequencer's canonical range.
    pub async fn start_validator(&mut self) -> Result<()> {
        ensure!(self.follow_consensus.is_none(), "snapshot validator is already running");
        let config = self
            .follow_config
            .take()
            .ok_or_else(|| eyre::eyre!("snapshot validator configuration is unavailable"))?;
        let follow_consensus = InProcessFollowConsensus::start(config)
            .await
            .wrap_err("failed to start snapshot follow consensus")?;
        self.follow_consensus = Some(follow_consensus);
        Ok(())
    }

    /// Waits until the validator reaches the sequencer's current canonical head.
    pub async fn wait_for_validator(&self) -> Result<()> {
        let target =
            RootProvider::<Base>::new_http(self.builder.rpc_url()?).get_block_number().await?;
        Self::wait_for_block(self.client()?.rpc_url()?, target, Duration::from_secs(30))
            .await
            .wrap_err("snapshot validator did not catch up to the sequencer")
    }

    /// Anchors the deterministic local block schedule at the first post-snapshot block.
    ///
    /// The two-second cadence keeps the legacy schedule, so it clears any configured Denim
    /// activation and rejects snapshot heads that are already past Denim.
    pub fn anchored_rollup_config(
        mut config: RollupConfig,
        boundary_number: u64,
        first_block_timestamp: u64,
        block_interval: DevnetBlockInterval,
    ) -> Result<RollupConfig> {
        let first_block_number = boundary_number
            .checked_add(1)
            .ok_or_else(|| eyre::eyre!("snapshot boundary block number overflow"))?;
        if block_interval == DevnetBlockInterval::TwoSeconds {
            ensure!(
                !config.is_feature_active_cascading(
                    BaseFeature::SubsecondBlocks,
                    config.l2_block_timestamp(boundary_number)
                ),
                "two-second snapshot continuation requires a pre-Denim snapshot head"
            );
        }
        let blocks_since_genesis = first_block_number
            .checked_sub(config.genesis.l2.number)
            .ok_or_else(|| eyre::eyre!("snapshot boundary predates configured L2 genesis"))?;
        let legacy_elapsed = blocks_since_genesis
            .checked_mul(config.block_time)
            .ok_or_else(|| eyre::eyre!("snapshot schedule offset overflow"))?;
        config.genesis.l2_time = first_block_timestamp
            .checked_sub(legacy_elapsed)
            .ok_or_else(|| eyre::eyre!("snapshot is too far ahead to anchor locally"))?;
        match block_interval {
            DevnetBlockInterval::TwoSeconds => {
                config.clear_upgrade_activation_timestamp(BaseUpgrade::Denim);
            }
            DevnetBlockInterval::TwoHundredMilliseconds => {
                config.set_upgrade_activation_timestamp(BaseUpgrade::Denim, first_block_timestamp);
            }
        }
        let (planned_timestamp, planned_millis) =
            config.l2_block_timestamp_parts(first_block_number);
        ensure!(
            (planned_timestamp, planned_millis) == (first_block_timestamp, 0),
            "failed to anchor first local snapshot descendant"
        );
        Ok(config)
    }

    /// Builds the execution chain specification for a local snapshot schedule.
    ///
    /// Denim activates at the anchor for the 200ms cadence and never for the two-second cadence,
    /// matching [`Self::anchored_rollup_config`].
    pub fn chain_spec(
        mut chain_spec: BaseChainSpec,
        first_block_timestamp: u64,
        block_interval: DevnetBlockInterval,
    ) -> BaseChainSpec {
        let denim = match block_interval {
            DevnetBlockInterval::TwoSeconds => ForkCondition::Never,
            DevnetBlockInterval::TwoHundredMilliseconds => {
                ForkCondition::Timestamp(first_block_timestamp)
            }
        };
        chain_spec.set_fork(BaseUpgrade::Denim, denim);
        chain_spec
    }

    /// Builds the execution chain specification that validates a local snapshot continuation.
    ///
    /// [`Self::chain_spec`] only moves Denim, but the execution layer counts its block timestamp
    /// schedule from the genesis header timestamp. At the 200ms cadence this shifts that
    /// timestamp like [`Self::anchored_rollup_config`] shifts `genesis.l2_time`, so both layers
    /// expect the first local block at the anchor. The genesis hash is kept: a restored datadir
    /// must still match it, and the timestamp schedule is the only reader of this field.
    pub fn anchored_chain_spec(
        chain_spec: BaseChainSpec,
        boundary_number: u64,
        first_block_timestamp: u64,
        block_interval: DevnetBlockInterval,
    ) -> Result<BaseChainSpec> {
        let mut chain_spec = Self::chain_spec(chain_spec, first_block_timestamp, block_interval);
        if block_interval == DevnetBlockInterval::TwoSeconds {
            return Ok(chain_spec);
        }
        let first_block_number = boundary_number
            .checked_add(1)
            .ok_or_else(|| eyre::eyre!("snapshot boundary block number overflow"))?;
        let genesis = &chain_spec.inner.genesis_header;
        let legacy_block_time = chain_spec
            .block_time
            .ok_or_else(|| eyre::eyre!("chain spec has no legacy block time"))?;
        let legacy_elapsed = first_block_number
            .checked_sub(genesis.number)
            .and_then(|blocks| blocks.checked_mul(legacy_block_time))
            .ok_or_else(|| eyre::eyre!("snapshot boundary predates the chain spec genesis"))?;
        let mut header = genesis.header().clone();
        header.timestamp = first_block_timestamp
            .checked_sub(legacy_elapsed)
            .ok_or_else(|| eyre::eyre!("snapshot is too far ahead to anchor locally"))?;
        chain_spec.inner.genesis_header = SealedHeader::new(header, genesis.hash());
        let planned = chain_spec
            .denim_timestamp_schedule()?
            .map(|schedule| schedule.block_timestamp_parts(first_block_number));
        ensure!(
            planned == Some((first_block_timestamp, 0)),
            "failed to anchor the execution schedule at the first local snapshot descendant"
        );
        Ok(chain_spec)
    }

    /// Applies local snapshot overrides to the recovered system configuration.
    fn with_snapshot_overrides(
        mut system_config: SystemConfig,
        block_interval: DevnetBlockInterval,
        block_gas_limit: Option<u64>,
        elasticity_override: Option<u32>,
    ) -> SystemConfig {
        system_config.gas_limit =
            block_gas_limit.unwrap_or_else(|| block_interval.snapshot_block_gas_limit());
        if let Some(elasticity) = elasticity_override {
            system_config.eip1559_elasticity = Some(elasticity);
        }
        system_config
    }

    fn schedule_anchor(now: SystemTime) -> Result<u64> {
        now.duration_since(UNIX_EPOCH)
            .wrap_err("system clock is before Unix epoch")?
            .as_secs()
            .checked_add(SNAPSHOT_STARTUP_LEAD.as_secs())
            .ok_or_else(|| eyre::eyre!("snapshot schedule anchor overflow"))
    }

    fn ensure_schedule_anchor_is_future(first_block_timestamp: u64, now: SystemTime) -> Result<()> {
        let now =
            now.duration_since(UNIX_EPOCH).wrap_err("system clock is before Unix epoch")?.as_secs();
        ensure!(
            first_block_timestamp > now,
            "snapshot builder startup exhausted the {}s schedule lead; retry or increase the lead",
            SNAPSHOT_STARTUP_LEAD.as_secs()
        );
        Ok(())
    }

    async fn wait_for_block(rpc_url: Url, target: u64, timeout: Duration) -> Result<()> {
        let provider = RootProvider::<Base>::new_http(rpc_url);
        tokio::time::timeout(timeout, async {
            loop {
                let block_number = provider.get_block_number().await?;
                if block_number >= target {
                    return Ok::<_, eyre::Report>(());
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .wrap_err("timed out waiting for snapshot chain advancement")??;
        Ok(())
    }

    async fn wait_for_el_ready(rpc_url: Url, timeout: Duration) -> Result<()> {
        let provider = RootProvider::<Base>::new_http(rpc_url.clone());
        tokio::time::timeout(timeout, async {
            loop {
                if matches!(provider.syncing().await?, EthSyncStatus::None) {
                    return Ok::<_, eyre::Report>(());
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .wrap_err_with(|| format!("timed out waiting for snapshot EL readiness at {rpc_url}"))??;
        Ok(())
    }

    /// Returns the validated immutable snapshot boundary.
    pub const fn boundary(&self) -> &SnapshotBoundary {
        &self.boundary
    }

    /// Returns the configured interval between locally produced blocks.
    pub const fn block_interval(&self) -> DevnetBlockInterval {
        self.block_interval
    }

    /// Returns the block gas limit for locally produced descendants.
    pub const fn block_gas_limit(&self) -> u64 {
        self.block_gas_limit
    }

    /// Returns the L2 chain ID of the continued snapshot.
    pub const fn chain_id(&self) -> u64 {
        self.chain_id
    }

    /// Returns the builder RPC URL.
    pub fn builder_rpc_url(&self) -> Result<Url> {
        self.builder.rpc_url()
    }

    /// Returns the builder WebSocket RPC URL.
    pub fn builder_ws_url(&self) -> Result<Url> {
        self.builder.ws_url()
    }

    /// Returns the client RPC URL.
    pub fn client_rpc_url(&self) -> Result<Url> {
        self.client()?.rpc_url()
    }

    /// Returns the builder Prometheus metrics URL.
    pub fn builder_metrics_url(&self) -> Result<Url> {
        self.builder.metrics_url()
    }

    /// Returns the client Prometheus metrics URL.
    pub fn client_metrics_url(&self) -> Result<Url> {
        self.client()?.metrics_url()
    }

    /// Reads the builder's current head using the same boundary decoder as startup preflight.
    pub async fn current_builder_boundary(&self) -> Result<SnapshotBoundary> {
        SnapshotBoundary::read(
            self.builder.rpc_url()?,
            Arc::clone(&self.rollup_config),
            self.chain_id,
            None,
        )
        .await
    }

    fn client(&self) -> Result<&InProcessClient> {
        self.client.as_ref().ok_or_else(|| eyre::eyre!("snapshot stack has no follow client"))
    }

    /// Gracefully stops consensus tasks before dropping their execution nodes.
    pub async fn shutdown(mut self) -> Result<()> {
        if let Some(consensus) = self.standalone_consensus.take() {
            consensus.shutdown().await;
        }
        if let Some(consensus) = self.follow_consensus.take() {
            consensus.shutdown().await;
        }
        tokio::try_join!(self.builder.shutdown(), async {
            if let Some(client) = self.client { client.shutdown().await } else { Ok(()) }
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use base_common_chains::{ChainConfig, Upgrades};
    use base_common_genesis::{BaseUpgrade, SystemConfig};
    use base_execution_chainspec::BaseChainSpec;
    use base_execution_payload_builder::PostStateRootCohort;
    use reth_ethereum_forks::ForkCondition;

    use super::{SNAPSHOT_STARTUP_LEAD, SnapshotL2Stack};
    use crate::{DevnetBlockInterval, SnapshotChainConfig, SnapshotRootExperiment};

    #[test]
    fn persistence_backpressure_window_scales_with_cadence() {
        assert_eq!(
            DevnetBlockInterval::TwoSeconds.snapshot_persistence_backpressure_threshold(),
            16
        );
        assert_eq!(
            DevnetBlockInterval::TwoHundredMilliseconds
                .snapshot_persistence_backpressure_threshold(),
            160
        );
    }

    #[test]
    fn anchors_two_second_schedule_at_first_descendant() {
        let config = SnapshotL2Stack::anchored_rollup_config(
            ChainConfig::mainnet().rollup_config(),
            30_000_000,
            2_000_000_000,
            DevnetBlockInterval::TwoSeconds,
        )
        .unwrap();

        assert_eq!(config.l2_block_timestamp_parts(30_000_001), (2_000_000_000, 0));
        assert_eq!(config.l2_block_timestamp_parts(30_000_002), (2_000_000_002, 0));
        assert!(!config.is_denim_active(u64::MAX));
    }

    #[test]
    fn two_second_cl_and_el_never_activate_denim() {
        let chain_spec = SnapshotL2Stack::chain_spec(
            BaseChainSpec::mainnet(),
            2_000_000_000,
            DevnetBlockInterval::TwoSeconds,
        );

        assert_eq!(chain_spec.fork(BaseUpgrade::Denim), ForkCondition::Never);
    }

    #[test]
    fn two_second_schedule_rejects_denim_snapshot_head() {
        let mut canonical = ChainConfig::mainnet().rollup_config();
        canonical.set_upgrade_activation_timestamp(BaseUpgrade::Denim, canonical.genesis.l2_time);

        let error = SnapshotL2Stack::anchored_rollup_config(
            canonical,
            30_000_000,
            2_000_000_000,
            DevnetBlockInterval::TwoSeconds,
        )
        .unwrap_err();

        assert!(error.to_string().contains("pre-Denim snapshot head"));
    }

    #[test]
    fn anchors_subsecond_schedule_with_rollover() {
        let config = SnapshotL2Stack::anchored_rollup_config(
            ChainConfig::mainnet().rollup_config(),
            30_000_000,
            2_000_000_000,
            DevnetBlockInterval::TwoHundredMilliseconds,
        )
        .unwrap();

        assert_eq!(config.l2_block_timestamp_parts(30_000_001), (2_000_000_000, 0));
        assert_eq!(config.l2_block_timestamp_parts(30_000_002), (2_000_000_000, 200));
        assert_eq!(config.l2_block_timestamp_parts(30_000_005), (2_000_000_000, 800));
        assert_eq!(config.l2_block_timestamp_parts(30_000_006), (2_000_000_001, 0));
    }

    #[test]
    fn subsecond_cl_and_el_activate_denim_at_same_timestamp() {
        let activation = 2_000_000_000;
        let rollup = SnapshotL2Stack::anchored_rollup_config(
            ChainConfig::mainnet().rollup_config(),
            30_000_000,
            activation,
            DevnetBlockInterval::TwoHundredMilliseconds,
        )
        .unwrap();
        let chain_spec = SnapshotL2Stack::chain_spec(
            BaseChainSpec::mainnet(),
            activation,
            DevnetBlockInterval::TwoHundredMilliseconds,
        );

        assert!(!rollup.is_denim_active(activation - 1));
        assert!(rollup.is_denim_active(activation));
        assert!(!chain_spec.is_denim_active_at_timestamp(activation - 1));
        assert!(chain_spec.is_denim_active_at_timestamp(activation));
        assert_eq!(chain_spec.fork(BaseUpgrade::Denim), ForkCondition::Timestamp(activation));
    }

    /// Mainnet block 62,736,129 anchored at 2026-11-27T19:32:28Z: before anchoring the genesis
    /// timestamp, the execution layer expected 1,797,453,314 and rejected every replayed block.
    #[test]
    fn subsecond_cl_and_el_agree_on_every_local_block_timestamp() {
        let (boundary, anchor) = (62_736_128, 1_795_807_948);
        let rollup = SnapshotL2Stack::anchored_rollup_config(
            ChainConfig::mainnet().rollup_config(),
            boundary,
            anchor,
            DevnetBlockInterval::TwoHundredMilliseconds,
        )
        .unwrap();
        let chain_spec = SnapshotL2Stack::anchored_chain_spec(
            BaseChainSpec::mainnet(),
            boundary,
            anchor,
            DevnetBlockInterval::TwoHundredMilliseconds,
        )
        .unwrap();
        let schedule = chain_spec.denim_timestamp_schedule().unwrap().unwrap();

        assert_eq!(chain_spec.genesis_hash(), BaseChainSpec::mainnet().genesis_hash());
        assert!(!schedule.is_subsecond_active_at_block(boundary));
        for number in boundary + 1..boundary + 12 {
            assert!(schedule.is_subsecond_active_at_block(number));
            assert_eq!(
                schedule.block_timestamp_parts(number),
                rollup.l2_block_timestamp_parts(number)
            );
        }
        assert_eq!(schedule.block_timestamp_parts(boundary + 1), (anchor, 0));
    }

    /// Mainnet block 64,032,128 anchored at 1,796,084,286: the deferred root builder validates its
    /// own blocks, and without an anchored spec it expected 1,797,961,218 for the first one.
    #[test]
    fn deferred_experiment_builder_spec_accepts_first_local_block() {
        let (boundary, anchor) = (64_032_128, 1_796_084_286);
        let mut chain = SnapshotChainConfig::default().resolve().unwrap();
        let genesis_hash = chain.chain_spec.genesis_hash();
        SnapshotRootExperiment {
            cohort: PostStateRootCohort::Deferred,
            lag: 1,
            snapshot_manifest: None,
        }
        .apply(&mut chain, anchor);
        let unanchored = SnapshotL2Stack::chain_spec(
            (*chain.chain_spec).clone(),
            anchor,
            DevnetBlockInterval::TwoHundredMilliseconds,
        );
        assert_eq!(
            unanchored
                .denim_timestamp_schedule()
                .unwrap()
                .unwrap()
                .block_timestamp_parts(boundary + 1)
                .0,
            1_797_961_218
        );
        let chain_spec = SnapshotL2Stack::anchored_chain_spec(
            (*chain.chain_spec).clone(),
            boundary,
            anchor,
            DevnetBlockInterval::TwoHundredMilliseconds,
        )
        .unwrap();
        let schedule = chain_spec.denim_timestamp_schedule().unwrap().unwrap();

        assert_eq!(schedule.block_timestamp_parts(boundary + 1), (anchor, 0));
        assert_eq!(chain_spec.validate_deferred_state_root_schedule().unwrap(), Some(anchor));
        assert_eq!(chain_spec.genesis_hash(), genesis_hash);
    }

    #[test]
    fn snapshot_overrides_replace_gas_limit_and_elasticity() {
        let original = SystemConfig {
            gas_limit: 1_200_000_000,
            eip1559_denominator: Some(50),
            eip1559_elasticity: Some(6),
            min_base_fee: Some(5_000_000),
            ..Default::default()
        };

        let overridden = SnapshotL2Stack::with_snapshot_overrides(
            original,
            DevnetBlockInterval::TwoSeconds,
            Some(12_000_000_000),
            Some(1),
        );

        assert_eq!(overridden.eip1559_elasticity, Some(1));
        assert_eq!(overridden.eip1559_denominator, original.eip1559_denominator);
        assert_eq!(overridden.gas_limit, 12_000_000_000);
        assert_eq!(overridden.min_base_fee, original.min_base_fee);
    }

    #[test]
    fn snapshot_gas_limit_defaults_follow_block_interval() {
        let original = SystemConfig { gas_limit: 1_200_000_000, ..Default::default() };

        let two_second = SnapshotL2Stack::with_snapshot_overrides(
            original,
            DevnetBlockInterval::TwoSeconds,
            None,
            None,
        );
        let subsecond = SnapshotL2Stack::with_snapshot_overrides(
            original,
            DevnetBlockInterval::TwoHundredMilliseconds,
            None,
            None,
        );

        assert_eq!(two_second.gas_limit, 10_000_000_000);
        assert_eq!(subsecond.gas_limit, 1_000_000_000);
    }

    #[test]
    fn schedule_anchor_uses_startup_lead() {
        let now = std::time::UNIX_EPOCH + std::time::Duration::from_secs(2_000_000_000);

        let anchor = SnapshotL2Stack::schedule_anchor(now).unwrap();

        assert_eq!(anchor, 2_000_000_000 + SNAPSHOT_STARTUP_LEAD.as_secs());
        SnapshotL2Stack::ensure_schedule_anchor_is_future(anchor, now).unwrap();
    }

    #[test]
    fn schedule_anchor_rejects_exhausted_lead() {
        let anchor = 2_000_000_010;
        let now = std::time::UNIX_EPOCH + std::time::Duration::from_secs(anchor);

        let error = SnapshotL2Stack::ensure_schedule_anchor_is_future(anchor, now)
            .expect_err("anchor at current time should be stale");

        assert!(error.to_string().contains("exhausted"));
    }
}
