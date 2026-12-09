//! An in-memory chain and signed transactions, for tests and benchmarks of the mempool.

use std::sync::Arc;

use alloy_consensus::{SignableTransaction, TxEip1559};
use alloy_eips::{BlockNumHash, eip2718::Encodable2718};
use alloy_primitives::{
    Address, B256, Bytes, Signature, TxHash, TxKind, U256, keccak256,
    map::{HashMap, HashSet},
};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use base_common_consensus::BasePooledTransaction;
use base_common_genesis::BaseUpgrade;
use base_common_l1_fees::L1FeeParams;
use base_mempool::{AccountState, Block, Change, Changes, Env, Op, StorageSlot};
use base_mempool_check::{
    Head, Predicate, State, StateError, Submission, Validity, test_utils::MemoryState,
};
use parking_lot::Mutex;

use crate::{BuildAttributes, ChainBlock, ChainSource};

/// Chain id of the test chain.
pub const CHAIN_ID: u64 = 8453;
/// Gas limit of every test block.
pub const GAS_LIMIT: u64 = 60_000_000;
/// Base fee of every test block.
pub const BASE_FEE: u64 = 1_000_000;
/// Time between test blocks, in milliseconds.
pub const BLOCK_TIME_MS: u64 = 200;
/// Timestamp of the first test block, in milliseconds.
pub const GENESIS_MS: u64 = 1_700_000_000_000;
/// One gwei.
pub const GWEI: u128 = 1_000_000_000;
/// A block-number bound within the expiry window of a young test chain: the check refuses
/// predicates without one ([`Validity::check_expiry`]).
pub const EXPIRY: Predicate =
    Predicate::BlockNumber { op: Op::Le, value: U256::from_limbs([30, 0, 0, 0]) };

/// The L1 fee parameters of every test block.
pub fn l1_fees() -> L1FeeParams {
    L1FeeParams {
        l1_base_fee: U256::from(20 * GWEI),
        l1_base_fee_scalar: U256::from(2_269),
        l1_blob_base_fee: Some(U256::from(3 * GWEI)),
        l1_blob_base_fee_scalar: Some(U256::from(1_055_762)),
        operator_fee_scalar: Some(U256::from(1_500)),
        operator_fee_constant: Some(U256::from(7_000)),
        da_footprint_gas_scalar: Some(U256::from(400)),
        ..L1FeeParams::default()
    }
}

/// The signer number `n`.
pub fn signer(n: u64) -> PrivateKeySigner {
    PrivateKeySigner::from_bytes(&B256::from(U256::from(n + 1))).expect("a valid key")
}

/// An EIP-1559 transfer from `signer` at `nonce`, paying `max_fee` and `tip` per gas, signed.
pub fn transfer(signer: &PrivateKeySigner, nonce: u64, max_fee: u128, tip: u128) -> Submission {
    transfer_with_gas(signer, nonce, max_fee, tip, 21_000)
}

/// [`transfer`] reserving `gas`.
pub fn transfer_with_gas(
    signer: &PrivateKeySigner,
    nonce: u64,
    max_fee: u128,
    tip: u128,
    gas: u64,
) -> Submission {
    transfer_with_input(signer, nonce, max_fee, tip, gas, Bytes::new())
}

/// [`transfer_with_gas`] carrying `input` as calldata.
pub fn transfer_with_input(
    signer: &PrivateKeySigner,
    nonce: u64,
    max_fee: u128,
    tip: u128,
    gas: u64,
    input: Bytes,
) -> Submission {
    let tx = TxEip1559 {
        chain_id: CHAIN_ID,
        nonce,
        gas_limit: gas,
        max_fee_per_gas: max_fee,
        max_priority_fee_per_gas: tip,
        to: TxKind::Call(Address::repeat_byte(0xee)),
        value: U256::from(1),
        input,
        ..TxEip1559::default()
    };
    let signature: Signature =
        signer.sign_hash_sync(&tx.signature_hash()).expect("signing in memory succeeds");
    let pooled: BasePooledTransaction = tx.into_signed(signature).into();
    let raw: Bytes = pooled.encoded_2718().into();
    Submission { raw, sender: None, validity: Validity::default() }
}

/// `submission` with the validity predicates `predicates`.
pub fn with_predicates(mut submission: Submission, predicates: Vec<Predicate>) -> Submission {
    submission.validity = Validity { predicates, signature: None };
    submission
}

/// The hash of a submitted transaction.
pub fn hash_of(submission: &Submission) -> TxHash {
    keccak256(&submission.raw)
}

/// A [`MemoryState`] shared between the chain and the checks reading it.
#[derive(Debug, Clone)]
pub struct SharedState(pub Arc<MemoryState>);

impl State for SharedState {
    fn account(&self, address: Address) -> Result<AccountState, StateError> {
        self.0.account(address)
    }

    fn code(&self, address: Address) -> Result<Bytes, StateError> {
        self.0.code(address)
    }

    fn storage(&self, slot: StorageSlot) -> Result<U256, StateError> {
        self.0.storage(slot)
    }
}

/// The blocks and states a [`MemoryChain`] holds.
#[derive(Debug, Default)]
pub struct Blocks {
    blocks: HashMap<B256, Arc<ChainBlock>>,
    states: HashMap<B256, Arc<MemoryState>>,
    forgotten: HashSet<B256>,
    tip: B256,
    forks: Vec<(u64, BaseUpgrade)>,
    salt: u64,
}

/// A chain held in memory: blocks are made by editing their parent's state, and their changes
/// are the difference. A block can be forgotten, as a node drops abandoned and old blocks.
#[derive(Debug)]
pub struct MemoryChain {
    blocks: Mutex<Blocks>,
}

impl MemoryChain {
    /// A chain whose genesis holds `state` and whose rules are those of `upgrade`, with a fork
    /// to each upgrade in `forks` from the block number paired with it.
    pub fn new(mut state: MemoryState, upgrade: BaseUpgrade, forks: &[(u64, BaseUpgrade)]) -> Self {
        state.set_l1_fees(&l1_fees());
        let mut blocks = Blocks::default();
        blocks.forks.push((0, upgrade));
        blocks.forks.extend_from_slice(forks);
        let chain = Self { blocks: Mutex::new(blocks) };
        let genesis = chain.insert(B256::ZERO, 0, Changes::default(), Vec::new(), state);
        chain.set_tip(genesis);
        chain
    }

    /// Adds a child of `parent` whose state is the parent's edited by `edit`, including `txs`.
    /// It does not become the tip.
    pub fn child(
        &self,
        parent: B256,
        txs: Vec<TxHash>,
        edit: impl FnOnce(&mut MemoryState),
    ) -> B256 {
        let (number, before) = {
            let blocks = self.blocks.lock();
            (blocks.blocks[&parent].block().id.number + 1, Arc::clone(&blocks.states[&parent]))
        };
        let mut after = (*before).clone();
        edit(&mut after);
        let changes = Self::diff(&before, &after);
        self.insert(parent, number, changes, txs, after)
    }

    /// Adds `count` empty blocks on `parent` and returns the last one.
    pub fn extend_empty(&self, mut parent: B256, count: usize) -> B256 {
        for _ in 0..count {
            parent = self.child(parent, Vec::new(), |_| {});
        }
        parent
    }

    /// Makes `hash` the canonical head.
    pub fn set_tip(&self, hash: B256) {
        self.blocks.lock().tip = hash;
    }

    /// Drops `hash` from memory, as a node drops a block; its state stays readable.
    pub fn forget(&self, hash: B256) {
        self.blocks.lock().forgotten.insert(hash);
    }

    /// The canonical head.
    pub fn tip_hash(&self) -> B256 {
        self.blocks.lock().tip
    }

    /// The block with hash `hash`, forgotten or not.
    pub fn id(&self, hash: B256) -> BlockNumHash {
        self.blocks.lock().blocks[&hash].block().id
    }

    /// What a builder sets in the child of `hash`.
    pub fn attributes_after(&self, hash: B256) -> BuildAttributes {
        let env = *self.blocks.lock().blocks[&hash].env();
        BuildAttributes { timestamp_ms: env.timestamp_ms, tx_gas_limit: env.tx_gas_limit }
    }

    fn insert(
        &self,
        parent: B256,
        number: u64,
        changes: Changes,
        txs: Vec<TxHash>,
        state: MemoryState,
    ) -> B256 {
        let mut blocks = self.blocks.lock();
        blocks.salt += 1;
        let hash = keccak256([parent.as_slice(), &blocks.salt.to_be_bytes()].concat());
        let id = BlockNumHash { number, hash };
        let timestamp_ms = GENESIS_MS + number * BLOCK_TIME_MS;
        let upgrade = blocks
            .forks
            .iter()
            .rev()
            .find(|(from, _)| *from <= number + 1)
            .map(|(_, upgrade)| *upgrade)
            .expect("genesis has an upgrade");
        let head = Head::read(&state, id, timestamp_ms, GAS_LIMIT, upgrade).expect("a valid head");
        let env = Env {
            number: number + 1,
            timestamp_ms: timestamp_ms + BLOCK_TIME_MS,
            base_fee: BASE_FEE,
            tx_gas_limit: GAS_LIMIT,
            prices: head.prices(),
            rules: upgrade as u64,
        };
        let block = Block { id, parent, changes, txs, onces: Vec::new() };
        blocks.blocks.insert(hash, Arc::new(ChainBlock::new(block, head, env)));
        blocks.states.insert(hash, Arc::new(state));
        hash
    }

    fn diff(before: &MemoryState, after: &MemoryState) -> Changes {
        let mut changes = Changes::default();
        let addresses: HashSet<Address> =
            before.accounts.keys().chain(after.accounts.keys()).copied().collect();
        for address in addresses {
            let (old, new) = (before.accounts.get(&address), after.accounts.get(&address));
            let (old, new) = (old.copied().unwrap_or_default(), new.copied().unwrap_or_default());
            if old != new {
                changes.accounts.push((address, Change { before: old, after: new }));
            }
        }
        let slots: HashSet<StorageSlot> =
            before.storage.keys().chain(after.storage.keys()).copied().collect();
        for slot in slots {
            let (old, new) = (before.storage.get(&slot), after.storage.get(&slot));
            let (old, new) = (old.copied().unwrap_or_default(), new.copied().unwrap_or_default());
            if old != new {
                changes.storage.push((slot, Change { before: old, after: new }));
            }
        }
        changes
    }
}

impl ChainSource for MemoryChain {
    fn tip(&self) -> B256 {
        self.blocks.lock().tip
    }

    fn block(&self, hash: B256) -> Option<Arc<ChainBlock>> {
        let blocks = self.blocks.lock();
        if blocks.forgotten.contains(&hash) {
            return None;
        }
        blocks.blocks.get(&hash).cloned()
    }

    fn state(&self, hash: B256) -> Result<Box<dyn State>, StateError> {
        let blocks = self.blocks.lock();
        let state = blocks.states.get(&hash).ok_or_else(|| StateError("unknown block".into()))?;
        Ok(Box::new(SharedState(Arc::clone(state))))
    }
}
