//! Test utilities: a fake chain that checks transactions and produces blocks with exact
//! before and after values, and a transaction builder.

use std::sync::Arc;

use alloy_eips::BlockNumHash;
use alloy_primitives::{Address, B256, TxHash, U256, map::HashMap};
use base_mempool::{
    AccountState, Accounts, Block, Change, Changes, Charge, Checked, Conditional, Env, Facts, Fees,
    Key, Predicate, Prices, Reads, ReplaySlot, StorageSlot, Window,
};

/// The hash of test transaction `id`.
pub(crate) fn tx_hash(id: u64) -> TxHash {
    B256::from(U256::from(id) + U256::from(1u64 << 32))
}

/// A test transaction, as plain fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TestTx {
    /// Unique id; the hash follows from it.
    pub(crate) id: u64,
    /// Sender.
    pub(crate) sender: Address,
    /// Nonce, unless `one_time_id` is set: in the account nonce sequence, or in `channel`.
    pub(crate) nonce: u64,
    /// Storage slot of a nonce channel, whose word is the next nonce, instead of the account
    /// nonce.
    pub(crate) channel: Option<StorageSlot>,
    /// One-time id, instead of a nonce. Needs a window that ends. Takes precedence over
    /// `channel`.
    pub(crate) one_time_id: Option<B256>,
    /// Protocol time window.
    pub(crate) window: Window,
    /// Max fee per gas.
    pub(crate) max_fee_per_gas: u128,
    /// Max priority fee per gas.
    pub(crate) max_priority_fee_per_gas: u128,
    /// Gas limit.
    pub(crate) gas: u64,
    /// Value sent.
    pub(crate) value: U256,
    /// Payer paying the fees instead of the sender.
    pub(crate) payer: Option<Address>,
    /// Coinbase tip, paid by the sender.
    pub(crate) coinbase_tip: U256,
    /// Encoded size.
    pub(crate) size: u32,
    /// L1 fee units.
    pub(crate) l1_units: u64,
    /// Predicates.
    pub(crate) predicates: Vec<Predicate>,
}

impl TestTx {
    /// An Ethereum transfer from `sender` at `nonce`.
    pub(crate) const fn new(id: u64, sender: Address, nonce: u64) -> Self {
        Self {
            id,
            sender,
            nonce,
            channel: None,
            one_time_id: None,
            window: Window::ANY,
            max_fee_per_gas: 100,
            max_priority_fee_per_gas: 10,
            gas: 21_000,
            value: U256::ZERO,
            payer: None,
            coinbase_tip: U256::ZERO,
            size: 100,
            l1_units: 0,
            predicates: Vec::new(),
        }
    }

    /// Its hash.
    pub(crate) fn hash(&self) -> TxHash {
        tx_hash(self.id)
    }

    /// Its replay slot.
    pub(crate) const fn replay_slot(&self) -> ReplaySlot {
        match (self.one_time_id, self.channel) {
            (Some(id), _) => ReplaySlot::OneTimeId(id),
            (None, Some(slot)) => ReplaySlot::Channel(slot, self.nonce),
            (None, None) => ReplaySlot::Nonce(self.nonce),
        }
    }

    /// Its fees.
    pub(crate) const fn fees(&self) -> Fees {
        Fees {
            gas_limit: self.gas,
            max_fee_per_gas: self.max_fee_per_gas,
            max_priority_fee_per_gas: self.max_priority_fee_per_gas,
            coinbase_tip: self.coinbase_tip,
            l1_units: self.l1_units,
        }
    }

    /// The accounts it names.
    pub(crate) fn accounts(&self) -> Accounts {
        let zero = |account| Charge { account, value: U256::ZERO };
        Accounts {
            sender: Charge { account: self.sender, value: self.value },
            payer: self.payer.map(zero),
        }
    }

    /// Its facts.
    pub(crate) fn facts(&self) -> Facts {
        Facts::new(self.hash(), self.size, self.replay_slot(), self.fees(), self.accounts(), self)
            .expect("valid test facts")
    }
}

impl Conditional for TestTx {
    fn predicates(&self) -> &[Predicate] {
        &self.predicates
    }

    fn window(&self) -> Window {
        self.window
    }
}

/// Values a block sets.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Edits {
    /// Accounts.
    pub(crate) accounts: Vec<(Address, AccountState)>,
    /// Storage.
    pub(crate) storage: Vec<(StorageSlot, U256)>,
    /// Transactions included.
    pub(crate) txs: Vec<TxHash>,
    /// One-time ids consumed.
    pub(crate) one_time_ids: Vec<B256>,
    /// Environment of the next block.
    pub(crate) env: Option<Env>,
}

/// A fake chain.
#[derive(Debug, Clone)]
pub(crate) struct World {
    /// Head.
    pub(crate) head: BlockNumHash,
    /// Environment of the next block.
    pub(crate) env: Env,
    /// Account states; absent is the default state.
    pub(crate) accounts: HashMap<Address, AccountState>,
    /// Storage; absent is zero.
    pub(crate) storage: HashMap<StorageSlot, U256>,
    blocks: Vec<(Arc<Block>, Env)>,
    minted: u64,
}

impl World {
    /// A chain at block zero, with no rollup fees.
    pub(crate) fn new() -> Self {
        let env = Env {
            number: 1,
            timestamp_ms: 2_000,
            base_fee_per_gas: 10,
            prices: Prices::ZERO,
            rules: 0,
        };
        Self {
            head: BlockNumHash { number: 0, hash: B256::ZERO },
            env,
            accounts: HashMap::default(),
            storage: HashMap::default(),
            blocks: Vec::new(),
            minted: 0,
        }
    }

    /// State of `address`.
    pub(crate) fn account(&self, address: Address) -> AccountState {
        self.accounts.get(&address).copied().unwrap_or_default()
    }

    /// Value of a state key.
    pub(crate) fn value(&self, key: Key) -> U256 {
        match key {
            Key::Balance(address) => self.account(address).balance,
            Key::Nonce(address) => U256::from(self.account(address).nonce),
            Key::Storage(slot) => self.storage.get(&slot).copied().unwrap_or_default(),
            _ => self.env.value(key).expect("environment key"),
        }
    }

    /// Checks `tx` at the head.
    pub(crate) fn check(&self, tx: &TestTx) -> Checked<TestTx> {
        self.check_at(tx, self.head)
    }

    /// Checks `tx` with the state of the head, stamped with head `at`.
    pub(crate) fn check_at(&self, tx: &TestTx, at: BlockNumHash) -> Checked<TestTx> {
        let facts = tx.facts();
        let mut accounts: Vec<Address> =
            facts.charges().iter().map(|charge| charge.account).collect();
        let mut storage = Vec::new();
        let next_nonce_key = facts.lane_key().next_nonce_key();
        for key in next_nonce_key
            .into_iter()
            .chain(tx.predicate_conditions().map(|(_, condition)| condition.key))
        {
            match key {
                Key::Balance(address) | Key::Nonce(address) => accounts.push(address),
                Key::Storage(slot) => storage.push((slot, self.value(Key::Storage(slot)))),
                _ => {}
            }
        }
        accounts.sort();
        accounts.dedup();
        storage.sort();
        storage.dedup();
        let reads = Reads {
            accounts: accounts
                .into_iter()
                .map(|address| (address, self.account(address)))
                .collect(),
            storage,
        };
        Checked::new(Arc::new(tx.clone()), at, facts, reads).expect("consistent test reads")
    }

    /// Builds the next block from `edits`, applies it to the world and returns it. The
    /// environment of the block after it is then [`Self::env`].
    pub(crate) fn extend(&mut self, edits: Edits) -> Arc<Block> {
        let mut changes = Changes::default();
        for (address, after) in edits.accounts {
            match changes.accounts.iter_mut().find(|(changed, _)| *changed == address) {
                Some((_, change)) => change.after = after,
                None => changes
                    .accounts
                    .push((address, Change { before: self.account(address), after })),
            }
            self.accounts.insert(address, after);
        }
        for (slot, after) in edits.storage {
            match changes.storage.iter_mut().find(|(changed, _)| *changed == slot) {
                Some((_, change)) => change.after = after,
                None => changes
                    .storage
                    .push((slot, Change { before: self.value(Key::Storage(slot)), after })),
            }
            self.storage.insert(slot, after);
        }
        self.minted += 1;
        let id = BlockNumHash {
            number: self.head.number + 1,
            hash: B256::from(U256::from(self.minted)),
        };
        let block = Arc::new(Block {
            id,
            parent: self.head.hash,
            changes,
            txs: edits.txs,
            one_time_ids: edits.one_time_ids,
        });
        self.blocks.push((Arc::clone(&block), self.env));
        self.head = id;
        let previous = self.env;
        self.env = edits.env.unwrap_or(Env {
            number: id.number + 1,
            timestamp_ms: previous.timestamp_ms + 2_000,
            ..previous
        });
        block
    }

    /// Undoes the head block and returns it, if any. The environment of the block after its
    /// parent is then [`Self::env`].
    pub(crate) fn rewind(&mut self) -> Option<Arc<Block>> {
        let (block, env) = self.blocks.pop()?;
        for (address, change) in &block.changes.accounts {
            self.accounts.insert(*address, change.before);
        }
        for (slot, change) in &block.changes.storage {
            self.storage.insert(*slot, change.before);
        }
        self.head = block.parent_id();
        self.env = env;
        Some(block)
    }
}

impl Default for World {
    fn default() -> Self {
        Self::new()
    }
}
