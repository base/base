//! Fixture for the native build-loop workload: a pool of never-satisfied gated validity
//! transactions plus one block of filler transfers, and a post-Denim payload context, shared by
//! the wall-clock bench (`native_build_loop.rs`) and the deterministic instruction-count gate
//! (`native_build_loop_iai.rs`) so both measure the same workload.

#[path = "../../../txpool/benches/support/pool.rs"]
mod pool;

use std::{sync::Arc, time::Duration};

use alloy_consensus::{Header, SignableTransaction, TxEip1559};
use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Address, B256, Bytes, Signature, TxKind, U256, keccak256};
use base_common_chains::BaseUpgrade;
use base_common_consensus::{BaseTransactionSigned, BaseTxEnvelope};
use base_execution_chainspec::{BaseChainSpec, BaseChainSpecBuilder};
use base_execution_evm::BaseEvmConfig;
use base_execution_payload_builder::{
    BasePayloadBuilderAttributes, ParkableBestPayloadTransactions, REJECTION_CACHE_MAX_CAPACITY,
    REJECTION_CACHE_TTL, RejectionCache, builder::BasePayloadBuilderCtx, config::BaseBuilderConfig,
    payload::EthPayloadBuilderAttributes,
};
use base_execution_txpool::{
    BasePooledTransaction, DormancyBuild, ParkableTransactionPool, ValidityOperator,
    ValidityPredicate,
};
use evm2::evm::{AccountInfo, InMemoryDB};
use pool::BenchPool;
use reth_basic_payload_builder::PayloadConfig;
use reth_ethereum_forks::ForkCondition;
use reth_payload_builder::PayloadId;
use reth_primitives_traits::{Recovered, SealedHeader};
use reth_provider::test_utils::ExtendedAccount;
use reth_transaction_pool::{
    BestTransactionsAttributes, PoolTransaction, TransactionOrigin, TransactionPool,
};

pub(crate) struct Pool {
    pool: BenchPool,
    // Keep the validation tasks alive for the duration of the benchmark.
    _runtime: tokio::runtime::Runtime,
}

pub(crate) type Ctx = BasePayloadBuilderCtx<BaseEvmConfig, BaseChainSpec>;

/// Plain transfers that fill each block.
pub(crate) const FILLER_PER_BLOCK: usize = 120;
const TRANSFER_GAS: u64 = 21_000;
/// Sender indexes start here so they do not collide with the watched predicate addresses.
const SENDER_OFFSET: usize = 1_000_000;
const DENIM_TIMESTAMP: u64 = 1;

/// A hash-derived address, so hash maps see keys distributed like real addresses whatever the
/// process's random hash seed; sequential small keys cluster under some seeds.
fn address(index: usize) -> Address {
    Address::from_word(keccak256(index.to_be_bytes()))
}

/// Builds an executable call to `to`, which is a plain transfer when `to` has no code. Gated
/// transfers outbid filler on the first scan.
pub(crate) fn transaction(
    sender_index: usize,
    to: Address,
    gas_limit: u64,
    priority_fee: u128,
    predicates: Vec<ValidityPredicate>,
) -> BasePooledTransaction {
    let tx = TxEip1559 {
        chain_id: pool::chain_id(),
        nonce: 0,
        gas_limit,
        max_fee_per_gas: 1_000_000_000_000,
        max_priority_fee_per_gas: priority_fee,
        to: TxKind::Call(to),
        // Distinguishes otherwise identical transfers from different senders.
        value: U256::from(sender_index),
        access_list: Default::default(),
        input: Bytes::new(),
    };
    let envelope = BaseTxEnvelope::Eip1559(tx.into_signed(Signature::test_signature()));
    let encoded_length = envelope.encode_2718_len();
    let sender = address(SENDER_OFFSET + sender_index);
    BasePooledTransaction::new(
        Recovered::new_unchecked(BaseTransactionSigned::from(envelope), sender),
        encoded_length,
    )
    .with_validity_predicates(predicates)
}

/// Admit gated transactions and one block of filler before measurement. Nothing writes
/// the watched balances, so the first seal should leave every gated sender dormant.
pub(crate) fn dormancy_pool(gated: usize) -> (Pool, InMemoryDB) {
    let mut db = InMemoryDB::default();
    let recipient = Address::repeat_byte(0xee);
    let transactions = (0..gated + FILLER_PER_BLOCK)
        .map(|index| {
            if index < gated {
                transaction(
                    index,
                    recipient,
                    TRANSFER_GAS,
                    10,
                    vec![
                        ValidityPredicate::BlockNumber {
                            op: ValidityOperator::LessThanOrEqual,
                            value: U256::from(1_000),
                        },
                        ValidityPredicate::Balance {
                            address: address(index),
                            op: ValidityOperator::Equal,
                            value: U256::ONE,
                        },
                    ],
                )
            } else {
                transaction(index, recipient, TRANSFER_GAS, 1, Vec::new())
            }
        })
        .collect();
    (Pool::admit(transactions, &mut db), db)
}

impl Pool {
    /// Funds each transaction's sender in the pool's state and `db`, then admits it.
    pub(crate) fn admit(transactions: Vec<BasePooledTransaction>, db: &mut InMemoryDB) -> Self {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let pool = runtime.block_on(async {
            let (pool, client) = pool::build_pool(FILLER_PER_BLOCK);
            let count = transactions.len();
            for tx in transactions {
                let balance = U256::from(u128::MAX);
                client.add_account(tx.sender(), ExtendedAccount::new(0, balance));
                db.insert_account_info(&tx.sender(), AccountInfo::default().with_balance(balance));
                pool.add_transaction(TransactionOrigin::External, tx)
                    .await
                    .expect("admit benchmark transaction");
            }
            assert_eq!(pool.pool_size().pending, count);
            pool
        });
        Self { pool, _runtime: runtime }
    }

    pub(crate) fn begin(
        &self,
        block: u64,
    ) -> (ParkableBestPayloadTransactions<BasePooledTransaction>, DormancyBuild) {
        // Each iteration starts at parent zero, off the previous iteration's sealed tip.
        let parent = B256::from(U256::from(block - 1));
        let build = self
            .pool
            .begin_dormancy_build(parent, block, Some(&[]), Duration::MAX)
            .expect("exclusive benchmark build");
        let best = self.pool.best_transactions_with_attributes_and_parking(
            BestTransactionsAttributes::new(0, None),
            Some(&build),
        );
        (ParkableBestPayloadTransactions::new(best), build)
    }
}

/// A rejection cache with the builder's default sizing, holding `rejected` hashes of transactions
/// that are not in the pool, as a running builder accumulates from earlier blocks.
pub(crate) fn populated_rejection_cache(rejected: usize) -> RejectionCache {
    let cache = RejectionCache::new(REJECTION_CACHE_MAX_CAPACITY, REJECTION_CACHE_TTL);
    for index in 0..rejected {
        cache.insert(B256::from(U256::from(index) | (U256::from(1) << 255)));
    }
    cache.run_pending_tasks();
    cache
}

/// A Denim payload context whose gas limit fits exactly one block of filler.
pub(crate) fn payload_context(rejection_cache: RejectionCache) -> Ctx {
    payload_context_with_gas_limit(rejection_cache, FILLER_PER_BLOCK as u64 * TRANSFER_GAS)
}

/// A Denim payload context for a block of `gas_limit` gas.
pub(crate) fn payload_context_with_gas_limit(
    rejection_cache: RejectionCache,
    gas_limit: u64,
) -> Ctx {
    let chain_spec = Arc::new(
        BaseChainSpecBuilder::base_mainnet()
            .with_fork(BaseUpgrade::Denim, ForkCondition::Timestamp(DENIM_TIMESTAMP))
            .build(),
    );
    let parent = Arc::new(SealedHeader::seal_slow(Header { gas_limit, ..Default::default() }));
    let payload_id = PayloadId::new([0; 8]);
    let attributes = BasePayloadBuilderAttributes::<BaseTxEnvelope> {
        payload_attributes: EthPayloadBuilderAttributes {
            id: payload_id,
            parent: parent.hash(),
            timestamp: DENIM_TIMESTAMP,
            parent_beacon_block_root: Some(B256::ZERO),
            ..Default::default()
        },
        gas_limit: Some(gas_limit),
        ..Default::default()
    };
    BasePayloadBuilderCtx {
        evm_config: BaseEvmConfig::base(Arc::clone(&chain_spec)),
        builder_config: BaseBuilderConfig { rejection_cache, ..BaseBuilderConfig::default() },
        chain_spec,
        config: PayloadConfig::new(parent, attributes, payload_id),
        cancel: Default::default(),
        best_payload: None,
    }
}
