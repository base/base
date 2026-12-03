//! Test utilities: a fake chain that checks transactions and produces blocks with exact
//! before and after values, and a transaction builder.

use std::sync::Arc;

use alloy_eips::BlockNumHash;
use alloy_primitives::{Address, B256, TxHash, U256, map::HashMap};

use crate::{
    AccountState, Accounts, Block, Change, Changes, Charge, Checked, Cond, Env, Facts, FactsError,
    Fees, Key, LaneId, LaneKey, Prices, Reads, Slot, StorageSlot, Window,
};

/// The hash of test transaction `id`.
pub fn tx_hash(id: u64) -> TxHash {
    B256::from(U256::from(id) + U256::from(1u64 << 32))
}

/// A test transaction, as plain fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestTx {
    /// Unique id; the hash follows from it.
    pub id: u64,
    /// Sender.
    pub sender: Address,
    /// Nonce key.
    pub key: U256,
    /// Nonce, unless `once` is set.
    pub nonce: u64,
    /// One-time id, instead of a nonce. Needs a window that ends.
    pub once: Option<B256>,
    /// Protocol time window.
    pub window: Window,
    /// Fee cap.
    pub max_fee: u128,
    /// Tip cap.
    pub tip: u128,
    /// Gas limit.
    pub gas: u64,
    /// Value sent.
    pub value: U256,
    /// Sponsor paying the fees instead of the sender.
    pub sponsor: Option<Address>,
    /// Other named accounts, which pay nothing.
    pub named: Vec<Address>,
    /// Coinbase tip, paid by the sender.
    pub coinbase_tip: U256,
    /// Encoded size.
    pub size: u32,
    /// L1 fee units.
    pub l1_units: u64,
    /// User conditions.
    pub conds: Vec<Cond>,
}

impl TestTx {
    /// A classic transfer from `sender` at `nonce`.
    pub const fn new(id: u64, sender: Address, nonce: u64) -> Self {
        Self {
            id,
            sender,
            key: U256::ZERO,
            nonce,
            once: None,
            window: Window::ANY,
            max_fee: 100,
            tip: 10,
            gas: 21_000,
            value: U256::ZERO,
            sponsor: None,
            named: Vec::new(),
            coinbase_tip: U256::ZERO,
            size: 100,
            l1_units: 0,
            conds: Vec::new(),
        }
    }

    /// Its hash.
    pub fn hash(&self) -> TxHash {
        tx_hash(self.id)
    }

    /// Its slot.
    pub const fn slot(&self) -> Slot {
        match self.once {
            Some(id) => Slot::Once { id },
            None => Slot::Nonce { key: self.key, nonce: self.nonce },
        }
    }

    /// Its lane.
    pub const fn lane_key(&self) -> LaneKey {
        match self.once {
            Some(id) => LaneKey::Once(id),
            None => LaneKey::Nonce(LaneId { sender: self.sender, key: self.key }),
        }
    }

    /// Its fees.
    pub const fn fees(&self) -> Fees {
        Fees {
            gas_limit: self.gas,
            max_fee_per_gas: self.max_fee,
            max_priority_fee_per_gas: self.tip,
            coinbase_tip: self.coinbase_tip,
            l1_units: self.l1_units,
        }
    }

    /// The accounts it names.
    pub fn accounts(&self) -> Accounts {
        let zero = |account| Charge { account, value: U256::ZERO };
        Accounts {
            sender: Charge { account: self.sender, value: self.value },
            sponsor: self.sponsor.map(zero),
            others: self.named.iter().copied().map(zero).collect(),
        }
    }

    /// Its facts.
    pub fn facts(&self) -> Facts {
        self.try_facts().expect("valid test facts")
    }

    /// Its facts, or why they are refused.
    pub fn try_facts(&self) -> Result<Facts, FactsError> {
        Facts::new(
            self.hash(),
            self.size,
            self.slot(),
            self.fees(),
            self.accounts(),
            self.window,
            &self.conds,
        )
    }
}

/// Values a block sets.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Edits {
    /// Accounts.
    pub accounts: Vec<(Address, AccountState)>,
    /// Storage.
    pub storage: Vec<(StorageSlot, U256)>,
    /// Nonzero-key lanes.
    pub sequences: Vec<(LaneId, u64)>,
    /// Transactions included.
    pub txs: Vec<TxHash>,
    /// One-time ids consumed.
    pub onces: Vec<B256>,
    /// Environment of the next block.
    pub env: Option<Env>,
}

/// A fake chain.
#[derive(Debug, Clone)]
pub struct World {
    /// Head.
    pub head: BlockNumHash,
    /// Environment of the next block.
    pub env: Env,
    /// Account states; absent is the default state.
    pub accounts: HashMap<Address, AccountState>,
    /// Storage; absent is zero.
    pub storage: HashMap<StorageSlot, U256>,
    /// Next nonce of nonzero-key lanes; absent is zero.
    pub sequences: HashMap<LaneId, u64>,
    blocks: Vec<(Arc<Block>, Env)>,
    minted: u64,
}

impl World {
    /// A chain at block zero, with no rollup fees.
    pub fn new() -> Self {
        let env = Env {
            number: 1,
            timestamp_ms: 2_000,
            base_fee: 10,
            tx_gas_limit: 30_000_000,
            prices: Prices::ZERO,
            rules: 0,
        };
        Self {
            head: BlockNumHash { number: 0, hash: B256::ZERO },
            env,
            accounts: HashMap::default(),
            storage: HashMap::default(),
            sequences: HashMap::default(),
            blocks: Vec::new(),
            minted: 0,
        }
    }

    /// State of `address`.
    pub fn account(&self, address: Address) -> AccountState {
        self.accounts.get(&address).copied().unwrap_or_default()
    }

    /// Value of a state key.
    pub fn value(&self, key: Key) -> U256 {
        match key {
            Key::Balance(address) => self.account(address).balance,
            Key::Nonce(address) => U256::from(self.account(address).nonce),
            Key::Storage(slot) => self.storage.get(&slot).copied().unwrap_or_default(),
            _ => self.env.value(key).expect("environment key"),
        }
    }

    /// Next nonce of a lane.
    pub fn lane_nonce(&self, lane: LaneId) -> u64 {
        if lane.key.is_zero() {
            self.account(lane.sender).nonce
        } else {
            self.sequences.get(&lane).copied().unwrap_or_default()
        }
    }

    /// Checks `tx` at the head.
    pub fn check(&self, tx: &TestTx) -> Checked<()> {
        self.check_at(tx, self.head)
    }

    /// Checks `tx` with the state of the head, stamped with head `at`.
    pub fn check_at(&self, tx: &TestTx, at: BlockNumHash) -> Checked<()> {
        let facts = tx.facts();
        let mut accounts: Vec<Address> =
            facts.charges().iter().map(|charge| charge.account).collect();
        let mut storage = Vec::new();
        for key in facts.keys() {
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
            lane_nonce: match tx.lane_key() {
                LaneKey::Nonce(lane) => Some(self.lane_nonce(lane)),
                LaneKey::Once(_) => None,
            },
        };
        Checked::new(Arc::new(()), at, facts, reads).expect("consistent test reads")
    }

    /// Builds the next block from `edits`, applies it to the world and returns it. The
    /// environment of the block after it is then [`Self::env`].
    pub fn extend(&mut self, edits: Edits) -> Arc<Block> {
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
        for (lane, after) in edits.sequences {
            match changes.sequences.iter_mut().find(|(changed, _)| *changed == lane) {
                Some((_, change)) => change.after = after,
                None => {
                    changes.sequences.push((lane, Change { before: self.lane_nonce(lane), after }))
                }
            }
            self.sequences.insert(lane, after);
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
            onces: edits.onces,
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
    pub fn rewind(&mut self) -> Option<Arc<Block>> {
        let (block, env) = self.blocks.pop()?;
        for (address, change) in &block.changes.accounts {
            self.accounts.insert(*address, change.before);
        }
        for (slot, change) in &block.changes.storage {
            self.storage.insert(*slot, change.before);
        }
        for (lane, change) in &block.changes.sequences {
            self.sequences.insert(*lane, change.before);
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
