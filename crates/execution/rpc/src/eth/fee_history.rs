//! Delegation to reth's unmodified fee-history algorithm.

use std::sync::Arc;

use reth_rpc_eth_api::{
    EthApiTypes, RpcNodeCore, RpcNodeCoreExt,
    helpers::{
        EthFees, LoadBlock, LoadFee, LoadPendingBlock, SpawnBlocking,
        pending_block::PendingEnvBuilder,
    },
};
use reth_rpc_eth_types::{
    EthApiSettings, EthStateCache, FeeHistoryCache, GasPriceOracle, PendingBlock,
};
use reth_storage_api::ProviderHeader;
use reth_tasks::{
    Runtime,
    pool::{BlockingTaskGuard, BlockingTaskPool},
};

/// Forwards fee-history inputs while retaining reth's default `EthFees` implementation.
///
/// Rust cannot call an overridden trait default as a super method. This adapter lets Base
/// normalize the successful result without copying reth's cache, range, or reward logic.
#[derive(Clone, Debug)]
pub struct RethFeeHistory<T>(pub T);

impl<T: LoadFee> EthApiTypes for RethFeeHistory<T> {
    type Error = T::Error;
    type NetworkTypes = T::NetworkTypes;
    type RpcConvert = T::RpcConvert;

    fn eth_api_settings(&self) -> &EthApiSettings {
        self.0.eth_api_settings()
    }
    fn converter(&self) -> &Self::RpcConvert {
        self.0.converter()
    }
}

impl<T: LoadFee> RpcNodeCore for RethFeeHistory<T> {
    type Primitives = T::Primitives;
    type Provider = T::Provider;
    type Pool = T::Pool;
    type Evm = T::Evm;
    type Network = T::Network;

    fn pool(&self) -> &Self::Pool {
        self.0.pool()
    }
    fn evm_config(&self) -> &Self::Evm {
        self.0.evm_config()
    }
    fn network(&self) -> &Self::Network {
        self.0.network()
    }
    fn provider(&self) -> &Self::Provider {
        self.0.provider()
    }
}

impl<T: LoadFee> RpcNodeCoreExt for RethFeeHistory<T> {
    fn cache(&self) -> &EthStateCache<Self::Primitives> {
        self.0.cache()
    }
}

impl<T: LoadFee> SpawnBlocking for RethFeeHistory<T> {
    fn io_task_spawner(&self) -> &Runtime {
        self.0.io_task_spawner()
    }
    fn tracing_task_pool(&self) -> &BlockingTaskPool {
        self.0.tracing_task_pool()
    }
    fn tracing_task_guard(&self) -> &BlockingTaskGuard {
        self.0.tracing_task_guard()
    }
    fn blocking_io_task_guard(&self) -> &Arc<tokio::sync::Semaphore> {
        self.0.blocking_io_task_guard()
    }
}

impl<T: LoadFee> LoadPendingBlock for RethFeeHistory<T> {
    fn pending_block(&self) -> &tokio::sync::Mutex<Option<PendingBlock<Self::Primitives>>> {
        self.0.pending_block()
    }
    fn pending_env_builder(&self) -> &dyn PendingEnvBuilder<Self::Evm> {
        self.0.pending_env_builder()
    }
}

impl<T: LoadFee> LoadBlock for RethFeeHistory<T> {}

impl<T: LoadFee> LoadFee for RethFeeHistory<T> {
    fn gas_oracle(&self) -> &GasPriceOracle<Self::Provider> {
        self.0.gas_oracle()
    }
    fn fee_history_cache(&self) -> &FeeHistoryCache<ProviderHeader<Self::Provider>> {
        self.0.fee_history_cache()
    }
}

impl<T: LoadFee> EthFees for RethFeeHistory<T> {}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use alloy_consensus::Header;
    use alloy_primitives::U256;
    use alloy_rpc_types_eth::BlockNumberOrTag;
    use base_common_consensus::{BaseBlock, BasePrimitives, JovianExtraData};
    use base_common_rpc_types::BaseRpcTypes;
    use base_execution_chainspec::BaseChainSpec;
    use base_execution_evm::BaseEvmConfig;
    use base_execution_txpool::{
        BaseOrdering, BasePooledTransaction, BaseTransactionPool, BaseTransactionValidator,
    };
    use reth_chain_state::CanonStateNotification;
    use reth_chainspec::BaseFeeParams;
    use reth_execution_types::{Chain, ExecutionOutcome};
    use reth_network_api::noop::NoopNetwork;
    use reth_primitives_traits::RecoveredBlock;
    use reth_provider::test_utils::MockEthProvider;
    use reth_rpc::EthApi;
    use reth_rpc_convert::RpcConverter;
    use reth_rpc_eth_api::{
        RpcNodeCoreExt,
        helpers::{EthFees, LoadFee, SpawnBlocking},
        node::RpcNodeCoreAdapter,
    };
    use reth_rpc_eth_types::fee_history::fee_history_cache_new_blocks_task;
    use reth_tasks::Runtime;
    use reth_transaction_pool::{
        Pool, PoolConfig, blobstore::InMemoryBlobStore, validate::EthTransactionValidatorBuilder,
    };

    use crate::{
        BaseEthApi, BaseTimeCache,
        eth::{receipt::BaseReceiptConverter, transaction::BaseTxInfoMapper},
    };

    type Provider = MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>;
    type Evm = BaseEvmConfig<BaseChainSpec>;
    type TestPool = BaseTransactionPool<
        Provider,
        InMemoryBlobStore,
        Evm,
        BasePooledTransaction,
        BaseOrdering<BasePooledTransaction>,
    >;
    type Node = RpcNodeCoreAdapter<Provider, TestPool, NoopNetwork, Evm>;
    type Convert = RpcConverter<
        BaseRpcTypes,
        Evm,
        BaseReceiptConverter<Provider>,
        (),
        BaseTxInfoMapper<Provider>,
    >;

    /// Builds the existing RPC benchmark harness with one empty block and optional live cache entry.
    async fn setup(header: Header, cached: bool) -> BaseEthApi<Node, Convert> {
        let tasks = Runtime::test();
        let spec = Arc::new(BaseChainSpec::mainnet());
        let provider = MockEthProvider::<BasePrimitives>::new()
            .with_chain_spec(Arc::clone(&spec))
            .with_genesis_block();
        let block = BaseBlock { header, body: Default::default() };
        assert_eq!(
            block.body.transactions.len(),
            0,
            "fixture must contain no transactions, including blobs"
        );
        provider.add_block(block.header.hash_slow(), block.clone());
        let evm = BaseEvmConfig::base(spec);
        let validator = EthTransactionValidatorBuilder::new(provider.clone(), evm.clone())
            .build_with_tasks(tasks.clone(), InMemoryBlobStore::default())
            .map(|inner| BaseTransactionValidator::new(inner).require_l1_data_gas_fee(false));
        let pool = BaseTransactionPool::new(
            Pool::new(
                validator,
                BaseOrdering::default(),
                InMemoryBlobStore::default(),
                PoolConfig::default(),
            ),
            BaseOrdering::default(),
        );
        let base_time = BaseTimeCache::default();
        let converter =
            RpcConverter::new(BaseReceiptConverter::new(provider.clone(), base_time.clone()))
                .with_mapper(BaseTxInfoMapper::new(provider.clone(), base_time.clone()));
        let inner = EthApi::builder(provider.clone(), pool, NoopNetwork::default(), evm)
            .with_rpc_converter(converter)
            .task_spawner(tasks)
            .build_inner();
        let api = BaseEthApi::new(inner, None, U256::ZERO, base_time);
        if cached {
            let recovered = RecoveredBlock::new_unhashed(block, Vec::new());
            let chain = Chain::new(
                [recovered],
                ExecutionOutcome { first_block: 1, receipts: vec![vec![]], ..Default::default() },
                Default::default(),
            );
            fee_history_cache_new_blocks_task(
                api.fee_history_cache().clone(),
                futures::stream::iter([CanonStateNotification::Commit { new: Arc::new(chain) }]),
                provider,
                api.cache().clone(),
            )
            .await;
        }
        assert_eq!(
            api.fee_history_cache().get_history(1, 1).await.is_some(),
            cached,
            "fixture must force the requested cache path"
        );
        api
    }

    /// Verifies DA footprint never appears as blob utilization on a cache miss.
    #[tokio::test]
    async fn post_jovian_fee_history_cache_miss() {
        // Before the fix, the empty-cache path returns 1293224 / 1179648 = 1.0962795681423612.
        check_ratio(false).await;
    }

    /// Verifies live cached blocks with no blob transactions report exactly zero.
    #[tokio::test]
    async fn post_jovian_fee_history_cache_hit() {
        // Regression guard: this path already returned zero before the fix. Keep it to
        // ensure normalizing cache misses cannot change live cached responses.
        check_ratio(true).await;
    }

    /// Checks the complete response shape and all fee fields for a single block.
    async fn check_ratio(cached: bool) {
        // Elasticity 2 makes the target 40_000_000 / 2 = 20_000_000 gas.
        // Gas used equals target and exceeds DA footprint, so the next execution fee
        // stays 1_000_000. Osaka's target is 786_432, so DA - target = 506_792.
        // At base fee 1_000_000, EIP-7918 instead scales excess to 1_293_224 * 3 / 9
        // = 431_074. fake_exponential(1, 431_074, 5_007_716) integer-divides to 1;
        // even the unscaled excess 506_792 yields 1 with that Osaka update fraction.
        let extra_data = JovianExtraData::encode([0; 8].into(), BaseFeeParams::new(50, 2), 0)
            .expect("fixture fee parameters must encode");
        let api = setup(
            Header {
                number: 1,
                timestamp: 1_800_000_000,
                gas_limit: 40_000_000,
                gas_used: 20_000_000,
                base_fee_per_gas: Some(1_000_000),
                excess_blob_gas: Some(0),
                blob_gas_used: Some(1_293_224),
                extra_data,
                ..Default::default()
            },
            cached,
        )
        .await;
        let result = EthFees::fee_history(&api, 1, BlockNumberOrTag::Number(1), None)
            .await
            .expect("fee history must succeed");
        assert_eq!(
            result.blob_gas_used_ratio,
            vec![0.0],
            "Base has no blob transactions, including when the header contains DA footprint"
        );
        assert_eq!(result.oldest_block, 1, "oldest block must remain unchanged");
        assert_eq!(
            result.gas_used_ratio,
            vec![0.5],
            "execution gas utilization must remain unchanged"
        );
        assert_eq!(
            result.base_fee_per_gas,
            vec![1_000_000, 1_000_000],
            "current and next execution base fees must equal the literal fixture fee at target gas"
        );
        assert_eq!(
            result.base_fee_per_blob_gas,
            vec![1, 1],
            "zero excess blob gas must retain the existing blob fees"
        );
        assert_eq!(result.reward, None, "unrequested rewards must remain absent");
        api.io_task_spawner().graceful_shutdown();
    }
}
