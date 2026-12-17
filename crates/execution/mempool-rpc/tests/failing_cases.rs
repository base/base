//! Failing cases: each test asserts the intended behavior of the replica RPC where the current
//! code differs, so it fails until the bug it names is fixed.

use core::num::NonZeroUsize;
use std::sync::{Arc, atomic::AtomicBool};

use alloy_eips::BlockNumHash;
use alloy_primitives::{Address, B256, Bytes, U256};
use base_common_genesis::BaseUpgrade;
use base_common_l1_fees::L1FeeParams;
use base_mempool::{AccountState, Block, Changes, Env, StorageSlot};
use base_mempool_actor::{ChainBlock, ChainSource, Mempool, MempoolConfig, MempoolMode};
use base_mempool_check::{Head, State, StateError};
use base_mempool_rpc::{InsertResponse, ReplicaApiImpl, ReplicaApiServer};

/// Empty state: every account is empty and every slot zero.
struct EmptyState;

impl State for EmptyState {
    fn account(&self, _address: Address) -> Result<AccountState, StateError> {
        Ok(Default::default())
    }

    fn code(&self, _address: Address) -> Result<Bytes, StateError> {
        Ok(Default::default())
    }

    fn storage(&self, _slot: StorageSlot) -> Result<U256, StateError> {
        Ok(U256::ZERO)
    }
}

/// A chain of one block, with empty state.
struct Genesis(Arc<ChainBlock>);

impl Genesis {
    fn new() -> Self {
        let id = BlockNumHash { number: 0, hash: B256::repeat_byte(1) };
        let fees = L1FeeParams {
            l1_blob_base_fee: Some(U256::ZERO),
            l1_blob_base_fee_scalar: Some(U256::ZERO),
            ..L1FeeParams::default()
        };
        let head = Head::new(id, 1_000_000, 30_000_000, BaseUpgrade::Jovian, fees).unwrap();
        let env = Env {
            number: 1,
            timestamp_ms: 1_000_000,
            base_fee_per_gas: 1,
            prices: head.prices(),
            rules: 0,
        };
        let block = Block {
            id,
            parent: B256::ZERO,
            changes: Changes::default(),
            txs: Vec::new(),
            one_time_ids: Vec::new(),
        };
        Self(Arc::new(ChainBlock::new(block, head, env)))
    }
}

impl ChainSource for Genesis {
    fn head(&self) -> B256 {
        self.0.hash()
    }

    fn block(&self, hash: B256) -> Option<Arc<ChainBlock>> {
        (hash == self.0.hash()).then(|| Arc::clone(&self.0))
    }

    fn state(&self, _hash: B256) -> Result<Box<dyn State>, StateError> {
        Ok(Box::new(EmptyState))
    }
}

/// A sequencer that leads restarts: its pool is empty and not
/// reloaded yet. Today its replica RPC answers the ingress's ping as the leader at once, so
/// users get verdicts from a pool that lacks what the other replicas hold. Intended: it answers
/// as a follower until the pool is reloaded.
#[tokio::test]
async fn a_leader_answers_as_a_follower_until_its_pool_is_reloaded() {
    let config = MempoolConfig { workers: NonZeroUsize::MIN, ..MempoolConfig::new(8453) };
    let (mempool, threads) = Mempool::start(config, Arc::new(Genesis::new())).unwrap();
    let api = ReplicaApiImpl::new(MempoolMode::On(mempool.clone()))
        .with_leader(Arc::new(AtomicBool::new(true)));
    assert!(!mempool.is_reloaded(), "precondition: the pool is not reloaded");

    let answer = api.insert_validated_transactions_v2(Vec::new(), false).await;
    mempool.stop();
    threads.join().unwrap();
    assert_eq!(
        answer.unwrap(),
        InsertResponse::Follower(0),
        "a pool not reloaded answered as leader"
    );
}
