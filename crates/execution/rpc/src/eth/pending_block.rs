//! Loads Base pending block for a RPC response.

use alloy_eips::BlockNumberOrTag;
use reth_rpc_eth_api::{
    FromEvmError, RpcConvert, RpcNodeCore, RpcNodeCoreExt,
    helpers::{LoadPendingBlock, SpawnBlocking, pending_block::PendingEnvBuilder},
};
use reth_rpc_eth_types::{
    EthApiError, PendingBlock, block::BlockAndReceipts, builder::config::PendingBlockKind,
    error::FromEthApiError,
};
use reth_storage_api::{BlockReader, BlockReaderIdExt, StateProviderBox};

use crate::{BaseEthApi, BaseEthApiError};

impl<N, Rpc> LoadPendingBlock for BaseEthApi<N, Rpc>
where
    N: RpcNodeCore,
    BaseEthApiError: FromEvmError<N::Evm>,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = BaseEthApiError>,
{
    #[inline]
    fn pending_block(&self) -> &tokio::sync::Mutex<Option<PendingBlock<N::Primitives>>> {
        self.inner.eth_api.pending_block()
    }

    #[inline]
    fn pending_env_builder(&self) -> &dyn PendingEnvBuilder<Self::Evm> {
        self.inner.eth_api.pending_env_builder()
    }

    #[inline]
    fn pending_block_kind(&self) -> PendingBlockKind {
        self.inner.eth_api.pending_block_kind()
    }

    /// Returns a [`StateProviderBox`] on a mem-pool built pending block overlaying latest.
    async fn local_pending_state(&self) -> Result<Option<StateProviderBox>, Self::Error>
    where
        Self: SpawnBlocking,
    {
        Ok(None)
    }

    /// Returns the provider's pending block when present, falling back to the latest canonical
    /// block when pending blocks are enabled.
    async fn local_pending_block(
        &self,
    ) -> Result<Option<BlockAndReceipts<Self::Primitives>>, Self::Error> {
        if self.pending_block_kind().is_none() {
            return Ok(None);
        }

        if let Some(pending) =
            self.provider().pending_block_and_receipts().map_err(Self::Error::from_eth_err)?
        {
            let (block, receipts) = pending.into_parts();
            return Ok(Some(BlockAndReceipts { block, receipts: receipts.into() }));
        }

        // Fall back to latest when no executed pending block is available, matching op-geth.
        // See: <https://github.com/ethereum-optimism/op-geth/blob/f2e69450c6eec9c35d56af91389a1c47737206ca/miner/worker.go#L367-L375>
        let latest = self
            .provider()
            .latest_header()?
            .ok_or(EthApiError::HeaderNotFound(BlockNumberOrTag::Latest.into()))?;

        let latest = self
            .cache()
            .get_block_and_receipts(latest.hash())
            .await
            .map_err(Self::Error::from_eth_err)?
            .map(|(block, receipts)| BlockAndReceipts { block, receipts: receipts.into() });
        Ok(latest)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use alloy_consensus::{BlockBody, Header, Receipt, TxReceipt};
    use alloy_eips::{BlockId, BlockNumberOrTag};
    use alloy_primitives::{Address, B256, Bytes, Log, LogData, U256, logs_bloom};
    use alloy_rpc_types_eth::Filter;
    use base_common_consensus::{
        BaseBlock, BasePrimitives, BaseReceipt, BaseTxEnvelope, DepositReceipt, TxDeposit,
    };
    use base_common_rpc_types::BaseRpcTypes;
    use base_execution_chainspec::BaseChainSpec;
    use base_execution_evm::BaseEvmConfig;
    use base_execution_payload_builder::BasePayloadTypes;
    use base_execution_txpool::BasePooledTransaction;
    use reth_chain_state::{ExecutedBlock, NewCanonicalChain};
    use reth_execution_types::{BlockExecutionOutput, BlockExecutionResult};
    use reth_network_api::noop::NoopNetwork;
    use reth_node_api::{NodeTypes, NodeTypesWithDB, NodeTypesWithDBAdapter};
    use reth_primitives_traits::{RecoveredBlock, SealedBlock};
    use reth_provider::{
        BlockWriter,
        providers::BlockchainProvider,
        test_utils::{MockNodeTypesWithDB, create_test_provider_factory_with_node_types},
    };
    use reth_rpc::{EthApi, EthFilter};
    use reth_rpc_convert::RpcConverter;
    use reth_rpc_eth_api::{
        EthFilterApiServer,
        helpers::{EthBlocks, LoadPendingBlock},
        node::RpcNodeCoreAdapter,
    };
    use reth_rpc_eth_types::{EthFilterConfig, builder::config::PendingBlockKind};
    use reth_storage_api::EmptyBodyStorage;
    use reth_tasks::Runtime;
    use reth_transaction_pool::noop::NoopTransactionPool;
    use reth_trie_common::SortedTrieData;

    use crate::{
        BaseEthApi, BaseTimeCache,
        eth::{receipt::BaseReceiptConverter, transaction::BaseTxInfoMapper},
    };

    #[derive(Debug, Clone, Default)]
    struct TestBaseNodeTypes;

    impl NodeTypes for TestBaseNodeTypes {
        type Primitives = BasePrimitives;
        type ChainSpec = BaseChainSpec;
        type Storage = EmptyBodyStorage<BaseTxEnvelope, Header>;
        type Payload = BasePayloadTypes;
    }

    type TestProvider = BlockchainProvider<
        NodeTypesWithDBAdapter<TestBaseNodeTypes, <MockNodeTypesWithDB as NodeTypesWithDB>::DB>,
    >;
    type TestEvmConfig = BaseEvmConfig<BaseChainSpec>;
    type TestNode = RpcNodeCoreAdapter<
        TestProvider,
        NoopTransactionPool<BasePooledTransaction>,
        NoopNetwork,
        TestEvmConfig,
    >;
    type TestRpcConvert = RpcConverter<
        BaseRpcTypes,
        TestEvmConfig,
        BaseReceiptConverter<TestProvider>,
        (),
        BaseTxInfoMapper<TestProvider>,
    >;

    /// Builds a minimal executed block with an L1-info deposit (index 0) and a log-emitting
    /// deposit transaction (index 1) so `eth_getBlockReceipts` and `eth_getLogs` can both format
    /// receipts and logs for the block.
    fn make_executed_block(
        number: u64,
        parent_hash: B256,
        emitter: Address,
        topic: B256,
    ) -> ExecutedBlock<BasePrimitives> {
        let log = Log {
            address: emitter,
            data: LogData::new_unchecked(vec![topic], Bytes::from_static(&[0xaa])),
        };
        let bloom = logs_bloom([&log]);

        // Pre-Ecotone Bedrock L1BlockInfo calldata (4-byte selector + 8 * 32-byte words = 260 bytes).
        let mut l1_info_input = vec![0u8; 260];
        l1_info_input[..4].copy_from_slice(&[0x01, 0x5d, 0x8e, 0xb9]);
        let l1_info_tx: BaseTxEnvelope = TxDeposit {
            source_hash: B256::with_last_byte(number as u8),
            input: Bytes::from(l1_info_input),
            ..Default::default()
        }
        .into();

        let log_tx: BaseTxEnvelope = TxDeposit {
            source_hash: B256::with_last_byte(number as u8 + 100),
            to: alloy_primitives::TxKind::Call(emitter),
            ..Default::default()
        }
        .into();

        let header = Header {
            number,
            parent_hash,
            timestamp: 1_000 + number * 2,
            logs_bloom: bloom,
            ..Default::default()
        };
        let block = BaseBlock {
            header,
            body: BlockBody { transactions: vec![l1_info_tx, log_tx], ..Default::default() },
        };
        let sealed = SealedBlock::seal_slow(block);
        let senders = vec![Address::ZERO, Address::with_last_byte(number as u8)];
        let recovered = Arc::new(RecoveredBlock::new_sealed(sealed, senders));

        let l1_receipt = BaseReceipt::Deposit(DepositReceipt {
            inner: Receipt { status: true.into(), cumulative_gas_used: 21_000, logs: vec![] },
            deposit_nonce: None,
            deposit_receipt_version: None,
        });
        let log_receipt = BaseReceipt::Deposit(DepositReceipt {
            inner: Receipt { status: true.into(), cumulative_gas_used: 42_000, logs: vec![log] },
            deposit_nonce: Some(number),
            deposit_receipt_version: Some(1),
        });
        let output = Arc::new(BlockExecutionOutput {
            result: BlockExecutionResult {
                receipts: vec![l1_receipt, log_receipt],
                ..Default::default()
            },
            ..Default::default()
        });

        ExecutedBlock::new(recovered, output, SortedTrieData::default())
    }

    fn build_api_and_filter(
        provider: TestProvider,
        chain_spec: Arc<BaseChainSpec>,
        pending_block_kind: PendingBlockKind,
    ) -> (BaseEthApi<TestNode, TestRpcConvert>, EthFilter<BaseEthApi<TestNode, TestRpcConvert>>)
    {
        let base_time = BaseTimeCache::default();
        let converter =
            RpcConverter::new(BaseReceiptConverter::new(provider.clone(), base_time.clone()))
                .with_mapper(BaseTxInfoMapper::new(provider.clone(), base_time.clone()));
        let inner = EthApi::builder(
            provider,
            NoopTransactionPool::new(),
            NoopNetwork::default(),
            BaseEvmConfig::base(chain_spec),
        )
        .with_rpc_converter(converter)
        .pending_block_kind(pending_block_kind)
        .build_inner();
        let api = BaseEthApi::new(inner, None, U256::ZERO, base_time);
        let filter = EthFilter::new(api.clone(), EthFilterConfig::default(), Runtime::test());
        (api, filter)
    }

    fn setup_provider_with_canonical_and_pending(
        emitter: Address,
        topic_one: B256,
        topic_two: B256,
    ) -> (
        TestProvider,
        Arc<BaseChainSpec>,
        ExecutedBlock<BasePrimitives>,
        ExecutedBlock<BasePrimitives>,
    ) {
        let chain_spec = Arc::new(BaseChainSpec::mainnet());
        let factory = create_test_provider_factory_with_node_types::<TestBaseNodeTypes>(
            Arc::clone(&chain_spec),
        );
        let genesis = chain_spec.sealed_genesis_header();
        let genesis_block = RecoveredBlock::new_sealed(
            SealedBlock::from_sealed_parts(genesis.clone(), BlockBody::default()),
            vec![],
        );
        let writer = factory.provider_rw().expect("db writer should open");
        writer.insert_block(&genesis_block).expect("genesis block should insert");
        writer.commit().expect("genesis commit should succeed");
        let block_one = make_executed_block(1, genesis.hash(), emitter, topic_one);
        let block_two =
            make_executed_block(2, block_one.recovered_block().hash(), emitter, topic_two);

        let provider = BlockchainProvider::with_latest(
            factory,
            block_one.recovered_block().clone_sealed_header(),
        )
        .expect("provider should initialize");
        let in_memory = provider.canonical_in_memory_state();
        in_memory.update_chain(NewCanonicalChain::Commit { new: vec![block_one.clone()] });
        in_memory.set_canonical_head(block_one.recovered_block().clone_sealed_header());
        in_memory.set_pending_block(block_two.clone());

        (provider, chain_spec, block_one, block_two)
    }

    #[tokio::test]
    async fn pending_logs_match_provider_pending_block_and_receipts() {
        let emitter = Address::repeat_byte(0x42);
        let topic_one = B256::with_last_byte(1);
        let topic_two = B256::with_last_byte(2);

        let (provider, chain_spec, block_one, block_two) =
            setup_provider_with_canonical_and_pending(emitter, topic_one, topic_two);
        let (api, filter) =
            build_api_and_filter(provider.clone(), chain_spec, PendingBlockKind::Full);

        let block_one_hash = block_one.recovered_block().hash();
        let block_two_hash = block_two.recovered_block().hash();

        // Pending block and receipts both reflect executed block 2 while latest is block 1.
        let pending_block =
            EthBlocks::rpc_block(&api, BlockId::pending(), false).await.unwrap().unwrap();
        assert_eq!(pending_block.header.hash, block_two_hash);
        assert_eq!(pending_block.header.number, 2);

        let pending_receipts =
            EthBlocks::block_receipts(&api, BlockId::pending()).await.unwrap().unwrap();
        let expected_pending_logs = pending_receipts[1].inner.inner.receipt.logs().to_vec();
        assert_eq!(expected_pending_logs.len(), 1);
        assert_eq!(expected_pending_logs[0].inner.block_hash, Some(block_two_hash));
        assert_eq!(expected_pending_logs[0].inner.block_number, Some(2));
        assert_eq!(expected_pending_logs[0].inner.topics(), &[topic_two]);

        // Pending ranges covering block 2 return the executed pending block's logs.
        for pending_filter in [
            Filter::new().from_block(BlockNumberOrTag::Pending).to_block(BlockNumberOrTag::Pending),
            Filter::new().from_block(BlockNumberOrTag::Pending),
            Filter::new().from_block(BlockNumberOrTag::Pending).to_block(2u64),
            Filter::new()
                .from_block(BlockNumberOrTag::Pending)
                .to_block(BlockNumberOrTag::Pending)
                .event_signature(topic_two),
        ] {
            let logs = EthFilterApiServer::logs(&filter, pending_filter.clone()).await.unwrap();
            assert_eq!(
                logs, expected_pending_logs,
                "eth_getLogs({pending_filter:?}) must match eth_getBlockReceipts(pending)"
            );
        }

        // Installed pending log filters also return the executed pending block's logs.
        let filter_id = EthFilterApiServer::new_filter(
            &filter,
            Filter::new().from_block(BlockNumberOrTag::Pending).to_block(BlockNumberOrTag::Pending),
        )
        .await
        .unwrap();
        let filter_logs = EthFilterApiServer::filter_logs(&filter, filter_id).await.unwrap();
        assert_eq!(filter_logs, expected_pending_logs);

        // Non-matching topic or empty ranges ending before the pending block return empty.
        for empty_filter in [
            Filter::new()
                .from_block(BlockNumberOrTag::Pending)
                .to_block(BlockNumberOrTag::Pending)
                .event_signature(topic_one),
            Filter::new().from_block(BlockNumberOrTag::Pending).to_block(1u64),
            Filter::new().from_block(BlockNumberOrTag::Pending).to_block(BlockNumberOrTag::Latest),
        ] {
            let logs = EthFilterApiServer::logs(&filter, empty_filter.clone()).await.unwrap();
            assert!(logs.is_empty(), "eth_getLogs({empty_filter:?}) must be empty");
        }

        // Latest remains anchored to canonical block 1.
        let latest_logs = EthFilterApiServer::logs(
            &filter,
            Filter::new().from_block(BlockNumberOrTag::Latest).to_block(BlockNumberOrTag::Latest),
        )
        .await
        .unwrap();
        assert_eq!(latest_logs.len(), 1);
        assert_eq!(latest_logs[0].inner.block_hash, Some(block_one_hash));
        assert_eq!(latest_logs[0].inner.block_number, Some(1));
        assert_eq!(latest_logs[0].inner.topics(), &[topic_one]);

        // A canonical-to-pending range resolves its upper bound to head without exceeding head.
        let head_bounded_logs = EthFilterApiServer::logs(
            &filter,
            Filter::new().from_block(1u64).to_block(BlockNumberOrTag::Pending),
        )
        .await
        .unwrap();
        assert_eq!(head_bounded_logs, latest_logs);

        // Promote block 2 to canonical (clearing pending): pending falls back to latest (block 2).
        let in_memory = provider.canonical_in_memory_state();
        in_memory.update_chain(NewCanonicalChain::Commit { new: vec![block_two.clone()] });
        in_memory.set_canonical_head(block_two.recovered_block().clone_sealed_header());

        let fallback = api.local_pending_block().await.unwrap().unwrap();
        assert_eq!(fallback.block.hash(), block_two_hash);
        let promoted_pending_logs = EthFilterApiServer::logs(
            &filter,
            Filter::new().from_block(BlockNumberOrTag::Pending).to_block(BlockNumberOrTag::Pending),
        )
        .await
        .unwrap();
        let promoted_latest_logs = EthFilterApiServer::logs(
            &filter,
            Filter::new().from_block(BlockNumberOrTag::Latest).to_block(BlockNumberOrTag::Latest),
        )
        .await
        .unwrap();
        assert_eq!(promoted_pending_logs, expected_pending_logs);
        assert_eq!(promoted_pending_logs, promoted_latest_logs);
    }

    #[tokio::test]
    async fn pending_block_kind_none_disables_pending_block_in_logs() {
        let emitter = Address::repeat_byte(0x42);
        let topic_one = B256::with_last_byte(1);
        let topic_two = B256::with_last_byte(2);

        let (provider, chain_spec, block_one, _block_two) =
            setup_provider_with_canonical_and_pending(emitter, topic_one, topic_two);
        let (api, filter) = build_api_and_filter(provider, chain_spec, PendingBlockKind::None);

        assert!(api.local_pending_block().await.unwrap().is_none());
        assert!(EthBlocks::rpc_block(&api, BlockId::pending(), false).await.unwrap().is_none());
        assert!(EthBlocks::block_receipts(&api, BlockId::pending()).await.unwrap().is_none());

        // With pending blocks disabled, a pending range falls back to the canonical head (block 1),
        // never serving the provider's unpromoted pending block 2.
        let logs = EthFilterApiServer::logs(
            &filter,
            Filter::new().from_block(BlockNumberOrTag::Pending).to_block(BlockNumberOrTag::Pending),
        )
        .await
        .unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].inner.block_hash, Some(block_one.recovered_block().hash()));
        assert_eq!(logs[0].inner.topics(), &[topic_one]);
    }
}
