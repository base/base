//! Production transaction pool with a mock state provider for execution benchmarks.

use std::sync::Arc;

use alloy_consensus::TxEip1559;
use base_common_chains::ChainConfig;
use base_common_consensus::BasePrimitives;
use base_execution_chainspec::BaseChainSpec;
use base_execution_evm::BaseEvmConfig;
use base_execution_txpool::{
    BaseL1BlockInfo, BaseOrdering, BaseTransactionPool, BaseTransactionValidator, GuardLimits,
};
use base_test_utils::build_test_genesis_everest;
use reth_provider::test_utils::MockEthProvider;
use reth_tasks::Runtime;
use reth_transaction_pool::{
    Pool, PoolConfig, SubPoolLimit, blobstore::InMemoryBlobStore,
    validate::EthTransactionValidatorBuilder,
};

pub(crate) type Client = MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>;
pub(crate) type BenchPool = BaseTransactionPool<Client, InMemoryBlobStore, BaseEvmConfig>;

const MIB: usize = 1024 * 1024;

pub(crate) const fn chain_id() -> u64 {
    ChainConfig::mainnet().chain_id
}

pub(crate) fn build_pool(queued_limit: usize) -> (BenchPool, Client) {
    let mut genesis = build_test_genesis_everest();
    genesis.config.chain_id = chain_id();
    let chain_spec = Arc::new(BaseChainSpec::from_genesis(genesis));
    let client = MockEthProvider::<BasePrimitives>::new()
        .with_chain_spec(Arc::clone(&chain_spec))
        .with_genesis_block();
    let evm_config = BaseEvmConfig::base(Arc::clone(&chain_spec));
    let blob_store = InMemoryBlobStore::default();
    let validator = EthTransactionValidatorBuilder::new(client.clone(), evm_config)
        .no_shanghai()
        .no_cancun()
        .build_with_tasks(Runtime::test(), blob_store.clone())
        .map(|inner| {
            let validator =
                BaseTransactionValidator::with_block_info(inner, BaseL1BlockInfo::default());
            let header = alloy_consensus::Header { timestamp: 1_700_000_000, ..Default::default() };
            validator.update_l1_block_info::<_, TxEip1559>(&header, &[]);
            validator
        });
    let config = PoolConfig {
        // Room for the 76 000 nonce-free transactions of the largest `dormant_scaling` arm in the
        // txpool `best_transactions` bench.
        pending_limit: SubPoolLimit::new(100_000, 250 * MIB),
        // A KiB per queued transaction, so large queues are not evicted by size.
        queued_limit: SubPoolLimit::new(queued_limit, (queued_limit * 1024).max(25 * MIB)),
        ..PoolConfig::default()
    };
    let ordering = BaseOrdering::default();
    let pool = Pool::new(validator, ordering.clone(), blob_store, config);
    (BaseTransactionPool::new(pool, ordering).with_guard_limits(GuardLimits::default()), client)
}
