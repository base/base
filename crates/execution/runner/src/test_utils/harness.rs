//! Unified test harness combining node and engine helpers.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use alloy_eips::{BlockHashOrNumber, eip7685::Requests};
use alloy_primitives::{B64, B256, Bytes};
use alloy_provider::{Provider, RootProvider};
use alloy_rpc_client::RpcClient;
use alloy_rpc_types::BlockNumberOrTag;
use alloy_rpc_types_engine::PayloadAttributes;
use base_common_consensus::{BaseBlock, BaseTxEnvelope};
use base_common_network::Base;
use base_common_rpc_types::GenesisInfo;
use base_common_rpc_types_engine::BasePayloadAttributes;
use base_execution_chainspec::BaseChainSpec;
use base_execution_payload_builder::BasePayloadBuilderAttributes;
use base_test_utils::build_test_genesis;
use eyre::{Result, eyre};
use reth_primitives_traits::{Block as BlockT, RecoveredBlock};
use reth_provider::{BlockNumReader, BlockReader, BlockReaderIdExt, ChainSpecProvider};
use reth_rpc_server_types::RpcModuleSelection;
use tokio::time::sleep;

use crate::{
    BaseNodeExtension, FromExtensionConfig,
    test_utils::{
        BLOCK_BUILD_DELAY_MS, BLOCK_TIME_SECONDS, GAS_LIMIT, NODE_STARTUP_DELAY_MS,
        engine::{EngineApi, IpcEngine},
        node::{LocalNode, LocalNodeProvider, LocalNodeRetention, LocalNodeRpc},
        tracing::init_silenced_tracing,
    },
};

/// A block that has been built and accepted via `engine_newPayload` but not yet
/// promoted to the canonical head via a forkchoice update.
#[derive(Debug, Clone, Copy)]
pub struct PreparedBlock {
    /// Hash of the parent the new block was built on.
    pub parent_hash: B256,
    /// Hash of the newly-built block.
    pub new_block_hash: B256,
    /// Number of the newly-built block.
    pub new_block_number: u64,
}

/// Builder for configuring and launching a test harness.
#[derive(Debug, Default)]
pub struct TestHarnessBuilder {
    extensions: Vec<Box<dyn BaseNodeExtension>>,
    chain_spec: Option<Arc<BaseChainSpec>>,
    rpc: LocalNodeRpc,
    engine_api_store: Option<PathBuf>,
    retention: Option<LocalNodeRetention>,
}

impl TestHarnessBuilder {
    /// Create a new builder with no extensions.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add an extension to be applied during node launch using its config type.
    pub fn with_ext<T: FromExtensionConfig + 'static>(mut self, config: T::Config) -> Self {
        self.extensions.push(Box::new(T::from_config(config)));
        self
    }

    /// Add a pre-constructed extension to be applied during node launch.
    ///
    /// Prefer [`with_ext`](Self::with_ext) for simpler configuration.
    pub fn with_extension(mut self, ext: impl BaseNodeExtension + 'static) -> Self {
        self.extensions.push(Box::new(ext));
        self
    }

    /// Set a custom chain spec for the test harness.
    ///
    /// If not provided, the default genesis is built programmatically.
    pub fn with_chain_spec(mut self, chain_spec: Arc<BaseChainSpec>) -> Self {
        self.chain_spec = Some(chain_spec);
        self
    }

    /// Set the node's `--rpc.gascap`, the gas bound for `eth_call` and
    /// `eth_estimateGas`. Defaults to reth's default.
    pub const fn with_rpc_gas_cap(mut self, rpc_gas_cap: u64) -> Self {
        self.rpc.gas_cap = Some(rpc_gas_cap);
        self
    }

    /// Record every engine API message to `dir`, as `--debug.engine-api-store` does.
    pub fn with_engine_api_store(mut self, dir: PathBuf) -> Self {
        self.engine_api_store = Some(dir);
        self
    }

    /// Prune the node's history as `--prune.*` and `--static-files.*` flags would, for tests
    /// of short-retention nodes.
    pub fn with_retention(mut self, retention: LocalNodeRetention) -> Self {
        self.retention = Some(retention);
        self
    }

    /// Set the node's `--rpc.max-logs-per-response`.
    pub const fn with_max_logs_per_response(mut self, max: u64) -> Self {
        self.rpc.max_logs_per_response = Some(max);
        self
    }

    /// Serve `modules` over HTTP and WS, as `--http.api` and `--ws.api` do, instead of the
    /// default modules.
    pub fn with_rpc_modules(mut self, modules: RpcModuleSelection) -> Self {
        self.rpc.modules = Some(modules);
        self
    }

    /// Serve `modules` over HTTP only, independently from `--ws.api`.
    pub fn with_http_rpc_modules(mut self, modules: RpcModuleSelection) -> Self {
        self.rpc.http_modules = Some(modules);
        self
    }

    /// Serve `modules` over WS only, independently from `--http.api`.
    pub fn with_ws_rpc_modules(mut self, modules: RpcModuleSelection) -> Self {
        self.rpc.ws_modules = Some(modules);
        self
    }

    /// Set the node's `--rpc-cache.max-blocks` and `--rpc-cache.max-receipts`, for tests that
    /// need blocks and receipts to leave the RPC state cache.
    pub const fn with_rpc_cache_blocks(mut self, max: u32) -> Self {
        self.rpc.cache_blocks = Some(max);
        self
    }

    /// Build and launch the test harness.
    pub async fn build(self) -> Result<TestHarness> {
        init_silenced_tracing();

        let chain_spec = self.chain_spec.unwrap_or_else(|| {
            let genesis = build_test_genesis();
            Arc::new(BaseChainSpec::from_genesis(genesis))
        });

        let node = LocalNode::new(
            self.extensions,
            chain_spec,
            self.rpc,
            self.engine_api_store,
            self.retention,
        )
        .await?;
        let engine = node.engine_api()?;

        sleep(Duration::from_millis(NODE_STARTUP_DELAY_MS)).await;

        Ok(TestHarness { node, engine })
    }
}

/// High-level façade that bundles a local node, engine API client, and common helpers.
#[derive(Debug)]
pub struct TestHarness {
    node: LocalNode,
    engine: EngineApi<IpcEngine>,
}

impl TestHarness {
    /// Launch a new harness using the default configuration (no extensions).
    pub async fn new() -> Result<Self> {
        TestHarnessBuilder::new().build().await
    }

    /// Create a builder for configuring the test harness with extensions.
    pub fn builder() -> TestHarnessBuilder {
        TestHarnessBuilder::new()
    }

    /// Create a harness from pre-built parts.
    ///
    /// This is useful when you need to capture extension state before building the harness.
    pub const fn from_parts(node: LocalNode, engine: EngineApi<IpcEngine>) -> Self {
        Self { node, engine }
    }

    /// Return a Base JSON-RPC provider connected to the harness node.
    pub fn provider(&self) -> RootProvider<Base> {
        self.node.provider().expect("provider should always be available after node initialization")
    }

    /// Access the low-level blockchain provider for direct database queries.
    pub fn blockchain_provider(&self) -> LocalNodeProvider {
        self.node.blockchain_provider()
    }

    /// Data directory of the harness node (see [`LocalNode::datadir`]).
    pub fn datadir(&self) -> &Path {
        self.node.datadir()
    }

    /// HTTP URL for sending JSON-RPC requests to the local node.
    pub fn rpc_url(&self) -> String {
        format!("http://{}", self.node.http_api_addr)
    }

    /// Websocket URL for subscribing to JSON-RPC notifications.
    pub fn ws_url(&self) -> String {
        format!("ws://{}", self.node.ws_api_addr)
    }

    /// Return a JSON-RPC client connected to the harness node.
    pub fn rpc_client(&self) -> Result<RpcClient> {
        let url = self.rpc_url().parse()?;
        Ok(RpcClient::new_http(url))
    }

    /// Direct access to the IPC-backed Engine API client.
    pub const fn engine(&self) -> &EngineApi<IpcEngine> {
        &self.engine
    }

    /// Build a block using the provided transactions and push it through the engine
    /// up to (but not including) the final canonical forkchoice update.
    ///
    /// Returns the parent hash and the new block hash so callers can issue the
    /// final FCU themselves — useful for benchmarks that want to time only the
    /// canonical FCU step.
    pub async fn prepare_unsafe_block(&self, transactions: Vec<Bytes>) -> Result<PreparedBlock> {
        self.prepare_unsafe_block_with_labels(transactions, None).await
    }

    /// Like [`Self::prepare_unsafe_block`], with `labels` as the safe and finalized hashes of
    /// the payload forkchoice update (see [`EngineApi::update_forkchoice_with_labels`]).
    pub async fn prepare_unsafe_block_with_labels(
        &self,
        transactions: Vec<Bytes>,
        labels: Option<(B256, B256)>,
    ) -> Result<PreparedBlock> {
        let latest_block = self
            .provider()
            .get_block_by_number(BlockNumberOrTag::Latest)
            .await?
            .ok_or_else(|| eyre!("No genesis block found"))?;

        let parent_hash = latest_block.header.hash;
        let new_block_number = latest_block.header.number + 1;
        let parent_beacon_block_root =
            latest_block.header.parent_beacon_block_root.unwrap_or(B256::ZERO);
        let chain_spec = self.node.blockchain_provider().chain_spec();
        let next_timestamp = if let Some(schedule) = chain_spec.denim_timestamp_schedule()? {
            schedule.block_timestamp_parts(new_block_number).0
        } else {
            latest_block.header.timestamp + BLOCK_TIME_SECONDS
        };

        let min_base_fee = latest_block.header.base_fee_per_gas.unwrap_or_default();
        let base_fee_params = chain_spec.base_fee_params_at_timestamp(next_timestamp);
        let eip_1559_params = ((base_fee_params.max_change_denominator as u64) << 32)
            | (base_fee_params.elasticity_multiplier as u64);

        let payload_attributes = BasePayloadBuilderAttributes::<BaseTxEnvelope>::try_new(
            parent_hash,
            BasePayloadAttributes {
                payload_attributes: PayloadAttributes {
                    timestamp: next_timestamp,
                    parent_beacon_block_root: Some(parent_beacon_block_root),
                    withdrawals: Some(vec![]),
                    slot_number: None,
                    ..Default::default()
                },
                transactions: Some(transactions),
                gas_limit: Some(GAS_LIMIT),
                no_tx_pool: Some(true),
                min_base_fee: Some(min_base_fee),
                eip_1559_params: Some(B64::from(eip_1559_params)),
            },
            3,
        )?;

        let forkchoice_result = self
            .engine
            .update_forkchoice_with_labels(
                parent_hash,
                parent_hash,
                labels,
                Some(payload_attributes),
            )
            .await?;

        let payload_id = forkchoice_result
            .payload_id
            .ok_or_else(|| eyre!("Forkchoice update did not return payload ID"))?;

        sleep(Duration::from_millis(BLOCK_BUILD_DELAY_MS)).await;

        let azul_active = GenesisInfo::extract_from(&chain_spec.genesis.config.extra_fields)
            .and_then(|genesis_info| genesis_info.base.azul)
            .is_some_and(|activation_time| next_timestamp >= activation_time);

        let (execution_payload, execution_requests): (_, Vec<Bytes>) = if azul_active {
            let payload_envelope = self.engine.get_payload_v5(payload_id).await?;
            (payload_envelope.execution_payload, payload_envelope.execution_requests)
        } else {
            let payload_envelope = self.engine.get_payload_v4(payload_id).await?;
            (payload_envelope.execution_payload, payload_envelope.execution_requests)
        };

        let execution_requests = if execution_requests.is_empty() {
            Requests::default()
        } else {
            Requests::new(execution_requests)
        };

        let payload_status = self
            .engine
            .new_payload(execution_payload, vec![], parent_beacon_block_root, execution_requests)
            .await?;

        if payload_status.status.is_invalid() {
            return Err(eyre!("Engine rejected payload: {:?}", payload_status));
        }

        let new_block_hash = payload_status
            .latest_valid_hash
            .ok_or_else(|| eyre!("Payload status missing latest_valid_hash"))?;

        Ok(PreparedBlock { parent_hash, new_block_hash, new_block_number })
    }

    /// Build a block using the provided transactions and push it through the engine.
    pub async fn build_block_from_transactions(&self, transactions: Vec<Bytes>) -> Result<()> {
        let PreparedBlock { parent_hash, new_block_hash, new_block_number } =
            self.prepare_unsafe_block(transactions).await?;

        self.engine.update_forkchoice(parent_hash, new_block_hash, None).await?;
        self.wait_for_header(new_block_hash, new_block_number).await?;

        Ok(())
    }

    /// Like [`Self::build_block_from_transactions`], with `safe` and `finalized` as the labels of
    /// both forkchoice updates instead of the parent (`B256::ZERO` leaves a label unset), so a
    /// test can hold finality while the head advances.
    pub async fn build_block_with_labels(
        &self,
        transactions: Vec<Bytes>,
        safe: B256,
        finalized: B256,
    ) -> Result<()> {
        let labels = Some((safe, finalized));
        let PreparedBlock { parent_hash, new_block_hash, new_block_number } =
            self.prepare_unsafe_block_with_labels(transactions, labels).await?;

        self.engine
            .update_forkchoice_with_labels(parent_hash, new_block_hash, labels, None)
            .await?;
        self.wait_for_header(new_block_hash, new_block_number).await?;

        Ok(())
    }

    /// Wait for a given block to become available
    pub async fn wait_for_header(&self, block_hash: B256, block_number: u64) -> Result<()> {
        const HEADER_PERSIST_TIMEOUT: Duration = Duration::from_secs(5);
        const HEADER_PERSIST_POLL_INTERVAL: Duration = Duration::from_millis(10);

        let deadline = tokio::time::Instant::now() + HEADER_PERSIST_TIMEOUT;
        let provider = self.blockchain_provider();

        loop {
            let latest_header =
                provider.sealed_header_by_number_or_tag(BlockNumberOrTag::Latest)?;
            if provider.best_block_number()? >= block_number
                && latest_header.is_some_and(|header| {
                    header.number == block_number && header.hash() == block_hash
                })
            {
                return Ok(());
            }

            if tokio::time::Instant::now() >= deadline {
                return Err(eyre!(
                    "timed out waiting for canonical header {block_hash} at block {block_number} to persist"
                ));
            }

            sleep(HEADER_PERSIST_POLL_INTERVAL).await;
        }
    }

    /// Advance the canonical chain by `n` empty blocks.
    pub async fn advance_chain(&self, n: u64) -> Result<()> {
        for _ in 0..n {
            self.build_block_from_transactions(vec![]).await?;
        }
        Ok(())
    }

    /// Return the latest recovered block as seen by the local blockchain provider.
    pub fn latest_block(&self) -> RecoveredBlock<BaseBlock> {
        let provider = self.blockchain_provider();
        let best_number = provider.best_block_number().expect("able to read best block number");
        let block = provider
            .block(BlockHashOrNumber::Number(best_number))
            .expect("able to load canonical block")
            .expect("canonical block exists");
        BlockT::try_into_recovered(block).expect("able to recover canonical block")
    }

    /// Return the chain specification used by the harness.
    pub fn chain_spec(&self) -> Arc<BaseChainSpec> {
        self.node.blockchain_provider().chain_spec()
    }

    /// Return the chain ID used by the harness.
    pub fn chain_id(&self) -> u64 {
        self.chain_spec().chain().id()
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::U256;
    use alloy_provider::Provider;
    use base_execution_consensus::BaseBeaconConsensus;
    use base_test_utils::{Account, DEVNET_CHAIN_ID};
    use reth_chainspec::EthChainSpec;
    use reth_consensus::HeaderValidator;
    use reth_provider::HeaderProvider;

    use super::*;

    #[tokio::test]
    async fn test_harness_setup() -> Result<()> {
        let harness = TestHarness::new().await?;

        let provider = harness.provider();
        let chain_id = provider.get_chain_id().await?;
        assert_eq!(chain_id, DEVNET_CHAIN_ID);

        let alice_balance = provider.get_balance(Account::Alice.address()).await?;
        assert!(alice_balance > U256::ZERO);

        let block_number = provider.get_block_number().await?;
        harness.advance_chain(5).await?;
        let new_block_number = provider.get_block_number().await?;
        assert_eq!(new_block_number, block_number + 5);

        Ok(())
    }

    /// Block 1 passes full consensus validation against the test genesis. reth skips that
    /// validation when the locally built block reaches the engine tree before `newPayload`
    /// does, so an invalid block 1 was accepted or rejected depending on that race; this
    /// checks it directly. The genesis `extra_data` must be Jovian-encoded (Jovian is active
    /// at genesis): with any other encoding the base fee after genesis cannot be computed.
    #[tokio::test]
    async fn first_block_is_valid_against_the_test_genesis() -> Result<()> {
        let harness = TestHarness::new().await?;
        harness.advance_chain(1).await?;
        let provider = harness.blockchain_provider();
        let genesis = provider.sealed_header(0)?.expect("genesis header");
        let first = provider.sealed_header(1)?.expect("block 1 header");
        let chain_spec = harness.chain_spec();
        assert_eq!(
            chain_spec.next_block_base_fee(genesis.header(), first.timestamp),
            Some(980_000_000),
            "the base fee after genesis is the genesis fee lowered by 1/50 for an empty parent"
        );
        assert_eq!(first.base_fee_per_gas, Some(980_000_000), "block 1 carries that base fee");
        let validated =
            BaseBeaconConsensus::new(chain_spec).validate_header_against_parent(&first, &genesis);
        assert!(
            validated.is_ok(),
            "block 1 is valid against genesis without relying on the built-payload shortcut: \
             {validated:?}"
        );
        Ok(())
    }
}
