//! Reads of the proofs history at one block: cursors over each key's newest version at or below
//! the block, and `eth_getProof` proofs over them with the trie walker the node's own proofs use.

use alloy_primitives::{B256, U256};
use alloy_trie::{BranchNodeCompact, EMPTY_ROOT_HASH, HashBuilder, Nibbles, proof::ProofRetainer};
use base_tiger_store::{Account, TrieCodec};
use base_tiger_trie::{
    AccountProof, HashedCursor, PrefixSet, StorageProof, TrieCursor, TrieElement, TrieError, TrieNodeIter, TrieWalker,
    account_leaf, nibble_keys, storage_leaf,
};
use rocksdb::{DB, DBRawIteratorWithThreadMode, Snapshot};

use crate::{History, ProofsStore, Window, row_block, row_key, total_order};

/// A consistent read view of the proofs history: one snapshot and the window it holds.
pub struct HistoricalState<'a> {
    store: &'a ProofsStore,
    snapshot: Snapshot<'a>,
    /// The blocks this view serves.
    pub window: Window,
}

impl std::fmt::Debug for HistoricalState<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HistoricalState").field("window", &self.window).finish()
    }
}

impl ProofsStore {
    /// A read view, `None` before the store is initialized.
    pub fn reader(&self) -> Result<Option<HistoricalState<'_>>, String> {
        let snapshot = self.db.snapshot();
        let window = Window::read(|key| snapshot.get_cf(self.cf("ProofWindow"), [key]).map_err(|error| error.to_string()))?;
        Ok(window.map(|window| HistoricalState { store: self, snapshot, window }))
    }
}

impl HistoricalState<'_> {
    /// The proof of the account with hashed address `key` and its hashed `slots` after `block`.
    pub fn proof(&self, block: u64, key: B256, slots: &[B256]) -> Result<AccountProof, TrieError> {
        assert!((self.window.earliest.0..=self.window.latest.0).contains(&block), "block {block} outside {:?}", self.window);
        let target = Nibbles::unpack(key);
        let walker = TrieWalker::new(self.trie_cursor(None, block), PrefixSet::new(vec![target]), false)?;
        let mut builder = HashBuilder::default().with_proof_retainer(ProofRetainer::new(vec![target]));
        let accounts = AccountCursor(Versioned::new(self, History::Account, block));
        let mut iter = TrieNodeIter::new(walker, accounts);
        let mut proof = AccountProof { key, account: None, storage_root: EMPTY_ROOT_HASH, proof: Vec::new(), storage: Vec::new() };
        while let Some(element) = iter.try_next()? {
            match element {
                TrieElement::Branch(path, hash, stored) => builder.add_branch(path, hash, stored),
                TrieElement::Leaf(address, account) => {
                    let targets = if address == key { slots } else { &[] };
                    let (root, storage) = self.storage_proof(block, address, targets)?;
                    if address == key {
                        proof.account = Some(account);
                        proof.storage_root = root;
                        proof.storage = storage;
                    }
                    builder.add_leaf(Nibbles::unpack(address), &account_leaf(&account, root));
                }
            }
        }
        if builder.root() != EMPTY_ROOT_HASH {
            proof.proof = builder.take_proof_nodes().matching_nodes_sorted(&target).into_iter().map(|(_, node)| node).collect();
        }
        if proof.account.is_none() {
            proof.storage = slots.iter().map(|slot| StorageProof { slot: *slot, value: U256::ZERO, proof: Vec::new() }).collect();
        }
        Ok(proof)
    }

    /// The storage root of `address` after `block`, with proofs of `targets` (request order).
    fn storage_proof(&self, block: u64, address: B256, targets: &[B256]) -> Result<(B256, Vec<StorageProof>), TrieError> {
        let mut slots = StorageCursor { inner: Versioned::new(self, History::Storage, block), address };
        if targets.is_empty() && slots.seek(B256::ZERO)?.is_none() {
            return Ok((EMPTY_ROOT_HASH, Vec::new()));
        }
        let paths = nibble_keys(targets);
        let walker = TrieWalker::new(self.trie_cursor(Some(address), block), PrefixSet::new(paths.clone()), false)?;
        let mut builder = HashBuilder::default();
        if !targets.is_empty() {
            builder = builder.with_proof_retainer(ProofRetainer::new(paths));
        }
        let mut iter = TrieNodeIter::new(walker, slots);
        let mut values = Vec::with_capacity(targets.len());
        while let Some(element) = iter.try_next()? {
            match element {
                TrieElement::Branch(path, hash, stored) => builder.add_branch(path, hash, stored),
                TrieElement::Leaf(slot, value) => {
                    if targets.contains(&slot) {
                        values.push((slot, value));
                    }
                    builder.add_leaf(Nibbles::unpack(slot), &storage_leaf(value));
                }
            }
        }
        let root = builder.root();
        if targets.is_empty() {
            return Ok((root, Vec::new()));
        }
        let nodes = builder.take_proof_nodes();
        let proofs = targets
            .iter()
            .map(|slot| {
                let value = values.iter().find(|(s, _)| s == slot).map_or(U256::ZERO, |(_, v)| *v);
                let proof = if root == EMPTY_ROOT_HASH {
                    Vec::new()
                } else {
                    nodes.matching_nodes_sorted(&Nibbles::unpack(*slot)).into_iter().map(|(_, node)| node).collect()
                };
                StorageProof { slot: *slot, value, proof }
            })
            .collect();
        Ok((root, proofs))
    }

    fn trie_cursor(&self, owner: Option<B256>, block: u64) -> NodeCursor<'_> {
        let table = if owner.is_some() { History::StorageTrie } else { History::AccountTrie };
        NodeCursor { inner: Versioned::new(self, table, block), owner: owner.map_or_else(Vec::new, |owner| owner.to_vec()) }
    }
}

/// A history key (without its block) and its value (without the block prefix).
pub type Row = (Vec<u8>, Vec<u8>);

/// Each key's newest live version at or below `block` in one history family, in key order.
struct Versioned<'s> {
    iter: DBRawIteratorWithThreadMode<'s, DB>,
    table: History,
    block: u64,
    /// The key last returned.
    current: Option<Vec<u8>>,
}

impl<'s> Versioned<'s> {
    fn new(state: &'s HistoricalState<'_>, table: History, block: u64) -> Self {
        let mut options = total_order();
        options.set_snapshot(&state.snapshot);
        let iter = state.store.db.raw_iterator_cf_opt(state.store.cf(table.name()), options);
        Self { iter, table, block, current: None }
    }

    /// The first live key at or after `key`, with its value.
    fn seek(&mut self, key: &[u8]) -> Result<Option<Row>, TrieError> {
        self.iter.seek(row_key(key, u64::MAX));
        self.resolve()
    }

    /// The first live key after the last one returned.
    fn next(&mut self) -> Result<Option<Row>, TrieError> {
        let Some(key) = self.current.take() else { return Ok(None) };
        self.skip(&key);
        self.resolve()
    }

    /// Moves to the first row of the key after `key`: its oldest possible row is block 0.
    fn skip(&mut self, key: &[u8]) {
        let last = row_key(key, 0);
        self.iter.seek(&last);
        if self.iter.key() == Some(&last[..]) {
            self.iter.next();
        }
    }

    /// Resolves the live key at or after the iterator's row, which is a key's newest row.
    fn resolve(&mut self) -> Result<Option<Row>, TrieError> {
        let len = self.table.key_len();
        loop {
            let Some(raw) = self.iter.key() else {
                self.iter.status().map_err(|error| TrieError::Store(error.to_string()))?;
                self.current = None;
                return Ok(None);
            };
            if raw.len() != len + 8 {
                return Err(TrieError::Corrupt(format!("{} key of {} bytes", self.table.name(), raw.len())));
            }
            let key = raw[..len].to_vec();
            if row_block(raw) > self.block {
                self.iter.seek(row_key(&key, self.block));
                if !self.iter.key().is_some_and(|raw| raw.len() == len + 8 && raw.starts_with(&key)) {
                    continue;
                }
            }
            let value = self.iter.value().expect("the iterator is on a row");
            if value.len() > 8 {
                let value = value[8..].to_vec();
                self.current = Some(key.clone());
                return Ok(Some((key, value)));
            }
            self.skip(&key);
        }
    }
}

/// Account trie or one account's storage trie nodes (keys prefixed by `owner`).
struct NodeCursor<'s> {
    inner: Versioned<'s>,
    owner: Vec<u8>,
}

impl NodeCursor<'_> {
    fn decode(&mut self, found: Option<Row>) -> Result<Option<(Nibbles, BranchNodeCompact)>, TrieError> {
        match found {
            Some((key, value)) if key.starts_with(&self.owner) => {
                Ok(Some((TrieCodec::unpack_key(&key[self.owner.len()..])?, TrieCodec::decode_node(&value)?)))
            }
            _ => {
                self.inner.current = None;
                Ok(None)
            }
        }
    }

    fn key(&self, path: &Nibbles) -> Vec<u8> {
        [&self.owner[..], &TrieCodec::packed_key(path)].concat()
    }
}

impl TrieCursor for NodeCursor<'_> {
    fn seek_exact(&mut self, path: Nibbles) -> Result<Option<(Nibbles, BranchNodeCompact)>, TrieError> {
        let key = self.key(&path);
        let found = self.inner.seek(&key)?.filter(|(found, _)| *found == key);
        self.decode(found)
    }

    fn seek(&mut self, path: Nibbles) -> Result<Option<(Nibbles, BranchNodeCompact)>, TrieError> {
        let found = self.inner.seek(&self.key(&path))?;
        self.decode(found)
    }

    fn next(&mut self) -> Result<Option<(Nibbles, BranchNodeCompact)>, TrieError> {
        let found = self.inner.next()?;
        self.decode(found)
    }

    fn current(&mut self) -> Result<Option<Nibbles>, TrieError> {
        Ok(self.inner.current.as_ref().map(|key| TrieCodec::unpack_key(&key[self.owner.len()..])).transpose()?)
    }
}

/// Hashed accounts.
struct AccountCursor<'s>(Versioned<'s>);

impl HashedCursor for AccountCursor<'_> {
    type Value = Account;

    fn seek(&mut self, key: B256) -> Result<Option<(B256, Account)>, TrieError> {
        let found = self.0.seek(key.as_slice())?;
        found.map(|(key, value)| Ok((B256::from_slice(&key), Account::from_bytes(&value)?))).transpose()
    }

    fn next(&mut self) -> Result<Option<(B256, Account)>, TrieError> {
        let found = self.0.next()?;
        found.map(|(key, value)| Ok((B256::from_slice(&key), Account::from_bytes(&value)?))).transpose()
    }
}

/// One account's hashed slots; a zero value is a cleared slot.
struct StorageCursor<'s> {
    inner: Versioned<'s>,
    address: B256,
}

impl StorageCursor<'_> {
    fn live(&mut self, mut found: Option<Row>) -> Result<Option<(B256, U256)>, TrieError> {
        loop {
            let Some((key, value)) = found.filter(|(key, _)| key.starts_with(self.address.as_slice())) else {
                self.inner.current = None;
                return Ok(None);
            };
            let value = U256::from_be_slice(&value);
            if !value.is_zero() {
                return Ok(Some((B256::from_slice(&key[32..]), value)));
            }
            found = self.inner.next()?;
        }
    }
}

impl HashedCursor for StorageCursor<'_> {
    type Value = U256;

    fn seek(&mut self, slot: B256) -> Result<Option<(B256, U256)>, TrieError> {
        let found = self.inner.seek(&[self.address.as_slice(), slot.as_slice()].concat())?;
        self.live(found)
    }

    fn next(&mut self) -> Result<Option<(B256, U256)>, TrieError> {
        let found = self.inner.next()?;
        self.live(found)
    }
}
