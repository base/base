//! The benchmarked node and the consensus-layer side of the Engine API.

use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use alloy_eips::Encodable2718;
use alloy_primitives::{B64, B256, Bytes, bytes};
use alloy_rpc_types_engine::{ForkchoiceState, PayloadAttributes, PayloadId};
use base_builder_core::{NativePayloadServiceBuilder, NoopMeteringProvider};
use base_common_consensus::BaseTimeUpdateTx;
use base_common_rpc_types_engine::{BaseExecutionPayloadEnvelopeV5, BasePayloadAttributes};
use base_execution_chainspec::BaseChainSpec;
use base_node_runner::{BaseNodeRunner, LaunchedBaseNode};
use base_txpool_rpc::{SendRawTransactionValidityConfig, SendRawTransactionValidityExtension};
use eyre::{Result, bail, eyre};
use reth_db::{ClientVersion, init_db, mdbx::DatabaseArguments};
use reth_node_builder::{NodeBuilder, NodeConfig};
use reth_node_core::args::{DatadirArgs, NetworkArgs, RpcServerArgs};
use reth_tasks::{Runtime, RuntimeBuilder, RuntimeConfig, TokioConfig};
use tokio::{runtime::Handle, sync::broadcast::error::RecvError, time::timeout};

use crate::{BenchArgs, FEE_RECIPIENT};

/// Base Sepolia L1-info deposit used as every block's first system transaction; the same
/// bytes as `base_node_runner::test_utils::L1_BLOCK_INFO_DEPOSIT_TX`.
pub const L1_BLOCK_INFO_DEPOSIT_TX: Bytes = bytes!(
    "0x7ef90104a06c0c775b6b492bab9d7e81abdf27f77cafb698551226455a82f559e0f93fea3794deaddeaddeaddeaddeaddeaddeaddeaddead00019442000000000000000000000000000000000000158080830f424080b8b0098999be000008dd00101c1200000000000000020000000068869d6300000000015f277f000000000000000000000000000000000000000000000000000000000d42ac290000000000000000000000000000000000000000000000000000000000000001abf52777e63959936b1bf633a2a643f0da38d63deffe49452fed1bf8a44975d50000000000000000000000005050f69a9786f081509234f1a7f4684b5e5b76c9000000000000000000000000"
);

/// Parent beacon block root requested in every payload attribute and passed back on import, as
/// the consensus layer does from the attributes.
pub const PARENT_BEACON_BLOCK_ROOT: B256 = B256::ZERO;

/// Longest wait for an Engine API call or shutdown.
pub const ENGINE_TIMEOUT: Duration = Duration::from_secs(60);

/// Canonical head tracked by the driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChainHead {
    /// Block hash.
    pub hash: B256,
    /// Block number.
    pub number: u64,
    /// Block gas limit.
    pub gas_limit: u64,
}

/// A build started by a forkchoice update with attributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartedBuild {
    /// Payload id returned by the FCU.
    pub payload_id: PayloadId,
    /// Parent of the payload.
    pub parent_hash: B256,
    /// Number of the payload.
    pub number: u64,
    /// When the FCU was sent.
    pub sent_at: Instant,
    /// When the FCU returned.
    pub returned_at: Instant,
}

/// Engine API timings of importing a payload.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImportTimings {
    /// `newPayloadV4` duration in milliseconds.
    pub new_payload_ms: f64,
    /// Head-only FCU duration in milliseconds.
    pub fcu_ms: f64,
}

/// A launched production node: `BaseNodeRunner` with the native payload service, MDBX, the
/// real Base transaction pool, EVM, and state root.
#[derive(Debug)]
pub struct BenchNode {
    /// The launched node.
    pub launched: LaunchedBaseNode,
    /// Task runtime owning the node's tasks.
    pub runtime: Runtime,
    /// Chain spec.
    pub chain_spec: Arc<BaseChainSpec>,
    /// HTTP JSON-RPC endpoint.
    pub rpc_url: String,
    /// Canonical head.
    pub head: ChainHead,
    min_base_fee: u64,
}

impl BenchNode {
    /// Launches the node on `datadir` with the production builder, pool, and engine flags.
    pub async fn launch(
        args: &BenchArgs,
        chain_spec: Arc<BaseChainSpec>,
        datadir: &Path,
    ) -> Result<Self> {
        let mut network = NetworkArgs::default().with_unused_ports();
        network.discovery.disable_discovery = true;
        let mut rpc = RpcServerArgs::default().with_unused_ports().with_http();
        rpc.http_api = Some("eth".parse()?);
        // The benchmark talks to the node in process and over HTTP only.
        rpc.ipcdisable = true;
        let mut config = NodeConfig::new(Arc::clone(&chain_spec))
            .with_network(network)
            .with_rpc(rpc)
            .with_unused_ports()
            .with_txpool(args.txpool.clone())
            .with_datadir_args(DatadirArgs {
                datadir: datadir.to_string_lossy().parse()?,
                ..Default::default()
            });
        config.engine = args.engine.clone();
        let db = init_db(config.datadir().db(), DatabaseArguments::new(ClientVersion::default()))?;
        let runtime = RuntimeBuilder::new(
            RuntimeConfig::default().with_tokio(TokioConfig::existing_handle(Handle::current())),
        )
        .build()?;

        let mut rollup_args = args.builder.rollup_args.clone();
        Self::size_validity_pool(&mut rollup_args, args);
        let builder_config =
            args.builder.clone().into_builder_config(Arc::new(NoopMeteringProvider))?;
        let mut runner = BaseNodeRunner::new(rollup_args)
            .with_da_config(builder_config.da_config.clone())
            .with_gas_limit_config(builder_config.gas_limit_config.clone())
            .with_manifest_precheck_enabled(builder_config.manifest_precheck_enabled)
            .with_service_builder(NativePayloadServiceBuilder::new(builder_config));
        runner.install_ext::<SendRawTransactionValidityExtension>(
            SendRawTransactionValidityConfig {
                max_validity_predicates: args.builder.validity_max_predicates,
                max_validity_expiry_secs: args.workload.max_validity_expiry_secs,
                validity_signature_mode: args.builder.validity_signature_mode,
                ..Default::default()
            },
        );
        let launched = runner
            .launch(NodeBuilder::new(config).with_database(db).with_launch_context(runtime.clone()))
            .await?;
        let address = launched
            .handle
            .node
            .rpc_server_handle()
            .http_local_addr()
            .ok_or_else(|| eyre!("HTTP RPC did not bind"))?;
        let genesis = chain_spec.genesis_header();
        let head = ChainHead {
            hash: chain_spec.genesis_hash(),
            number: genesis.number,
            gas_limit: genesis.gas_limit,
        };
        Ok(Self {
            launched,
            runtime,
            chain_spec,
            rpc_url: format!("http://{address}"),
            head,
            min_base_fee: args.workload.min_base_fee,
        })
    }

    /// Sizes unset validity-pool limits to hold the whole workload, so admission measures the
    /// pool rather than its default cap. Explicit `--rollup.validity-pool-*` flags win.
    fn size_validity_pool(rollup_args: &mut base_node_core::args::RollupArgs, args: &BenchArgs) {
        let capacity = args.workload.validity_txs
            + args.churn_senders()
            + args.churn.target_occupancy.unwrap_or_default();
        rollup_args.validity_pool_max_count.get_or_insert_with(|| capacity.max(1));
        // Megabytes; a validity transaction with 16 predicates is well under 4 KiB.
        rollup_args.validity_pool_max_size.get_or_insert_with(|| (capacity * 4 / 1024).max(1024));
    }

    /// Sends an FCU with attributes for the next block, carrying the L1-info deposit and the
    /// Denim `BaseTimeUpdateTx` as the consensus layer does.
    pub async fn start_build(&mut self) -> Result<StartedBuild> {
        self.drain_ready_hints();
        let number = self.head.number + 1;
        let schedule = self
            .chain_spec
            .denim_timestamp_schedule()?
            .ok_or_else(|| eyre!("Denim must be active at genesis"))?;
        let (timestamp, millis) = schedule.block_timestamp_parts(number);
        let deposits = vec![
            L1_BLOCK_INFO_DEPOSIT_TX,
            BaseTimeUpdateTx::new(millis)?.into_deposit_tx(number).encoded_2718().into(),
        ];
        let params = self.chain_spec.base_fee_params_at_timestamp(timestamp);
        let attributes = BasePayloadAttributes {
            payload_attributes: PayloadAttributes {
                timestamp,
                prev_randao: B256::ZERO,
                suggested_fee_recipient: FEE_RECIPIENT,
                withdrawals: Some(vec![]),
                parent_beacon_block_root: Some(PARENT_BEACON_BLOCK_ROOT),
                ..Default::default()
            },
            transactions: Some(deposits),
            no_tx_pool: Some(false),
            gas_limit: Some(self.head.gas_limit),
            eip_1559_params: Some(B64::from(
                ((params.max_change_denominator as u64) << 32)
                    | params.elasticity_multiplier as u64,
            )),
            min_base_fee: Some(self.min_base_fee),
        };
        let parent_hash = self.head.hash;
        let state = ForkchoiceState {
            head_block_hash: parent_hash,
            safe_block_hash: parent_hash,
            finalized_block_hash: parent_hash,
        };
        let sent_at = Instant::now();
        let response = timeout(
            ENGINE_TIMEOUT,
            self.launched.engine_api.fork_choice_updated_v3(state, Some(attributes)),
        )
        .await??;
        let returned_at = Instant::now();
        if !response.payload_status.status.is_valid() {
            bail!("FCU with attributes rejected: {:?}", response.payload_status);
        }
        let payload_id = response.payload_id.ok_or_else(|| eyre!("FCU did not start a build"))?;
        Ok(StartedBuild { payload_id, parent_hash, number, sent_at, returned_at })
    }

    /// Drops hints left over from earlier builds.
    fn drain_ready_hints(&mut self) {
        while !matches!(
            self.launched.payload_ready.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty
                | tokio::sync::broadcast::error::TryRecvError::Closed)
        ) {}
    }

    /// Waits for the frozen-payload hint of `build`, returning when it arrived, or `None` if
    /// none arrived within `limit`.
    pub async fn wait_ready(&mut self, build: &StartedBuild, limit: Duration) -> Option<Instant> {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            match tokio::time::timeout_at(deadline, self.launched.payload_ready.recv()).await {
                Ok(Ok(hint))
                    if hint.payload_id == build.payload_id
                        && hint.parent_hash == build.parent_hash =>
                {
                    return Some(Instant::now());
                }
                Ok(Ok(_) | Err(RecvError::Lagged(_))) => {}
                Ok(Err(RecvError::Closed)) | Err(_) => return None,
            }
        }
    }

    /// Calls `getPayloadV5`, the version the consensus layer uses once Osaka (Azul) is active,
    /// as it is from genesis here.
    pub async fn get_payload(&self, id: PayloadId) -> Result<BaseExecutionPayloadEnvelopeV5> {
        Ok(timeout(ENGINE_TIMEOUT, self.launched.engine_api.get_payload_v5(id)).await??)
    }

    /// Imports `envelope` with `newPayloadV4` and makes it canonical with a head-only FCU.
    pub async fn import(
        &mut self,
        envelope: BaseExecutionPayloadEnvelopeV5,
    ) -> Result<ImportTimings> {
        let payload = &envelope.execution_payload.payload_inner.payload_inner.payload_inner;
        let head = ChainHead {
            hash: payload.block_hash,
            number: payload.block_number,
            gas_limit: payload.gas_limit,
        };
        let parent_hash = payload.parent_hash;
        let started = Instant::now();
        let status = timeout(
            ENGINE_TIMEOUT,
            self.launched
                .engine_api
                .new_payload_v4(envelope.execution_payload, PARENT_BEACON_BLOCK_ROOT),
        )
        .await??;
        let new_payload_ms = started.elapsed().as_secs_f64() * 1e3;
        if !status.status.is_valid() {
            bail!("built payload rejected on import: {status:?}");
        }
        let started = Instant::now();
        let response = timeout(
            ENGINE_TIMEOUT,
            self.launched.engine_api.fork_choice_updated_v3(
                ForkchoiceState {
                    head_block_hash: head.hash,
                    safe_block_hash: parent_hash,
                    finalized_block_hash: parent_hash,
                },
                None,
            ),
        )
        .await??;
        let fcu_ms = started.elapsed().as_secs_f64() * 1e3;
        if !response.payload_status.status.is_valid() {
            bail!("head FCU rejected: {:?}", response.payload_status);
        }
        self.head = head;
        Ok(ImportTimings { new_payload_ms, fcu_ms })
    }

    /// Shuts the node down gracefully.
    pub async fn shutdown(self) -> Result<()> {
        timeout(ENGINE_TIMEOUT, self.runtime.initiate_graceful_shutdown()?.ignore_guard()).await?;
        timeout(ENGINE_TIMEOUT, self.launched.handle.node_exit_future).await??;
        Ok(())
    }
}
