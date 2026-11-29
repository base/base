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

/// The most threads one multiproof walks storage tries on.
pub const PROOF_THREADS: usize = 8;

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
        Ok(self.proofs(block, &[(key, slots.to_vec())])?.remove(0))
    }

    /// The proofs of the accounts with hashed addresses `targets` (with their hashed slots) after
    /// `block`, in order, from one walk of the account trie, as base-reth's multiproof: the
    /// nodes above the targets are read once for all of them.
    pub fn proofs(&self, block: u64, targets: &[(B256, Vec<B256>)]) -> Result<Vec<AccountProof>, TrieError> {
        assert!((self.window.earliest.0..=self.window.latest.0).contains(&block), "block {block} outside {:?}", self.window);
        let paths: Vec<Nibbles> = targets.iter().map(|(key, _)| Nibbles::unpack(key)).collect();
        let (mut nodes, mut accounts) = (Versioned::new(self, History::AccountTrie, block), Versioned::new(self, History::Account, block));
        // One iterator per storage family for every account the walk reaches, not two per account.
        let mut storage = (Versioned::new(self, History::StorageTrie, block), Versioned::new(self, History::Storage, block));
        let walker = TrieWalker::new(NodeCursor { inner: &mut nodes, owner: Vec::new() }, PrefixSet::new(paths.clone()), false)?;
        let mut builder = HashBuilder::default().with_proof_retainer(ProofRetainer::new(paths.clone()));
        let mut iter = TrieNodeIter::new(walker, AccountCursor(&mut accounts));
        let absent = |slots: &[B256]| slots.iter().map(|slot| StorageProof { slot: *slot, value: U256::ZERO, proof: Vec::new() }).collect();
        let mut proofs: Vec<AccountProof> =
            targets.iter().map(|(key, slots)| AccountProof { key: *key, account: None, storage_root: EMPTY_ROOT_HASH, proof: Vec::new(), storage: absent(slots) }).collect();
        // The targets' storage tries are most of a witness's reads: threads walk them over the same
        // snapshot, in key order, while this one walks the account trie and waits only on a target's root.
        let workers = std::thread::available_parallelism().map_or(1, |n| n.get()).clamp(1, PROOF_THREADS).min(targets.len().max(1));
        std::thread::scope(|scope| -> Result<(), TrieError> {
            let (sender, receiver) = std::sync::mpsc::channel();
            for worker in 0..workers {
                let sender = sender.clone();
                scope.spawn(move || {
                    let mut cursors = (Versioned::new(self, History::StorageTrie, block), Versioned::new(self, History::Storage, block));
                    for index in (worker..targets.len()).step_by(workers) {
                        // A closed channel means the walk failed; its error is the answer.
                        if sender.send((index, Self::storage_proof(&mut cursors, targets[index].0, &targets[index].1))).is_err() {
                            return;
                        }
                    }
                });
            }
            // A thread that panics drops its sender; with this one dropped, waiting on it fails.
            drop(sender);
            let mut ready: Vec<Option<Result<(B256, Vec<StorageProof>), TrieError>>> = targets.iter().map(|_| None).collect();
            while let Some(element) = iter.try_next()? {
                match element {
                    TrieElement::Branch(path, hash, stored) => builder.add_branch(path, hash, stored),
                    TrieElement::Leaf(address, account) => {
                        let root = if let Some(index) = targets.iter().position(|(key, _)| *key == address) {
                            while ready[index].is_none() {
                                let (done, proven) = receiver.recv().expect("storage proof threads exited early");
                                ready[done] = Some(proven);
                            }
                            let (root, slots) = ready[index].take().expect("received above")?;
                            proofs[index] = AccountProof { account: Some(account), storage_root: root, storage: slots, ..proofs[index].clone() };
                            root
                        } else {
                            Self::storage_proof(&mut storage, address, &[])?.0
                        };
                        builder.add_leaf(Nibbles::unpack(address), &account_leaf(&account, root));
                    }
                }
            }
            Ok(())
        })?;
        if builder.root() != EMPTY_ROOT_HASH {
            let retained = builder.take_proof_nodes();
            for (proof, path) in proofs.iter_mut().zip(&paths) {
                proof.proof = retained.matching_nodes_sorted(path).into_iter().map(|(_, node)| node).collect();
            }
        }
        Ok(proofs)
    }

    /// The proofs of hashed `slots` of the account with hashed address `key` after `block`,
    /// without walking the account trie.
    pub fn storage_proofs(&self, block: u64, key: B256, slots: &[B256]) -> Result<Vec<StorageProof>, TrieError> {
        let mut cursors = (Versioned::new(self, History::StorageTrie, block), Versioned::new(self, History::Storage, block));
        Ok(Self::storage_proof(&mut cursors, key, slots)?.1)
    }

    /// The storage root of `address`, with proofs of `targets` (request order), through the
    /// storage trie node and slot cursors `cursors`.
    fn storage_proof(cursors: &mut (Versioned<'_>, Versioned<'_>), address: B256, targets: &[B256]) -> Result<(B256, Vec<StorageProof>), TrieError> {
        let mut slots = StorageCursor { inner: &mut cursors.1, address };
        if targets.is_empty() && slots.seek(B256::ZERO)?.is_none() {
            return Ok((EMPTY_ROOT_HASH, Vec::new()));
        }
        let paths = nibble_keys(targets);
        let walker = TrieWalker::new(NodeCursor { inner: &mut cursors.0, owner: address.to_vec() }, PrefixSet::new(paths.clone()), false)?;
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
        let proof = |slot: &B256| if root == EMPTY_ROOT_HASH { Vec::new() } else { nodes.matching_nodes_sorted(&Nibbles::unpack(*slot)).into_iter().map(|(_, node)| node).collect() };
        let value = |slot: &B256| values.iter().find(|(s, _)| s == slot).map_or(U256::ZERO, |(_, v)| *v);
        Ok((root, targets.iter().map(|slot| StorageProof { slot: *slot, value: value(slot), proof: proof(slot) }).collect()))
    }
}

/// Version rows stepped over with `next` before seeking past a key, as base-reth's cursor does.
const MAX_VERSION_STEPS: usize = 8;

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
        // Straight to `key`'s newest row at or below the block (its newer rows sort first); a key
        // without one leaves the iterator on the next key's newest row, which `resolve` handles.
        self.iter.seek(row_key(key, self.block));
        self.resolve()
    }

    /// The live value of exactly `key`: its newest row at or below the block, in one seek.
    fn seek_exact(&mut self, key: &[u8]) -> Result<Option<Vec<u8>>, TrieError> {
        self.iter.seek(row_key(key, self.block));
        self.iter.status().map_err(|error| TrieError::Store(error.to_string()))?;
        let value = self.iter.value().filter(|_| self.on(key)).filter(|value| value.len() > 8).map(|value| value[8..].to_vec());
        self.current = value.as_ref().map(|_| key.to_vec());
        Ok(value)
    }

    /// The first live key after the last one returned.
    fn next(&mut self) -> Result<Option<Row>, TrieError> {
        let Some(key) = self.current.take() else { return Ok(None) };
        self.skip(&key);
        self.resolve()
    }

    /// Whether the iterator is on one of `key`'s rows.
    fn on(&self, key: &[u8]) -> bool {
        self.iter.key().is_some_and(|raw| raw.len() == key.len() + 8 && raw.starts_with(key))
    }

    /// Moves to the first row of the key after `key`: from one of its rows a few steps, as
    /// base-reth's cursor does (most keys have few versions), else a seek past its oldest
    /// possible row (block 0).
    fn skip(&mut self, key: &[u8]) {
        if self.on(key) {
            for _ in 0..MAX_VERSION_STEPS {
                self.iter.next();
                if !self.on(key) {
                    return;
                }
            }
        }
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
            // A few rows newer than the block are stepped over; more take a seek.
            let newer = |this: &Self| this.on(&key) && this.iter.key().is_some_and(|raw| row_block(raw) > this.block);
            for _ in 0..MAX_VERSION_STEPS {
                if !newer(self) {
                    break;
                }
                self.iter.next();
            }
            if newer(self) {
                self.iter.seek(row_key(&key, self.block));
            }
            if !self.on(&key) {
                continue;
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
struct NodeCursor<'c, 's> {
    inner: &'c mut Versioned<'s>,
    owner: Vec<u8>,
}

impl NodeCursor<'_, '_> {
    fn decode(&mut self, found: Option<Row>) -> Result<Option<(Nibbles, BranchNodeCompact)>, TrieError> {
        let Some((key, value)) = found.filter(|(key, _)| key.starts_with(&self.owner)) else {
            self.inner.current = None;
            return Ok(None);
        };
        Ok(Some((TrieCodec::unpack_key(&key[self.owner.len()..])?, TrieCodec::decode_node(&value)?)))
    }

    fn key(&self, path: &Nibbles) -> Vec<u8> {
        [&self.owner[..], &TrieCodec::packed_key(path)].concat()
    }
}

impl TrieCursor for NodeCursor<'_, '_> {
    fn seek_exact(&mut self, path: Nibbles) -> Result<Option<(Nibbles, BranchNodeCompact)>, TrieError> {
        let key = self.key(&path);
        self.inner.seek_exact(&key)?.map(|value| Ok((path, TrieCodec::decode_node(&value)?))).transpose()
    }

    fn seek(&mut self, path: Nibbles) -> Result<Option<(Nibbles, BranchNodeCompact)>, TrieError> {
        let key = self.key(&path);
        self.inner.seek(&key).and_then(|found| self.decode(found))
    }

    fn next(&mut self) -> Result<Option<(Nibbles, BranchNodeCompact)>, TrieError> {
        self.inner.next().and_then(|found| self.decode(found))
    }

    fn current(&mut self) -> Result<Option<Nibbles>, TrieError> {
        Ok(self.inner.current.as_ref().map(|key| TrieCodec::unpack_key(&key[self.owner.len()..])).transpose()?)
    }
}

/// Hashed accounts.
struct AccountCursor<'c, 's>(&'c mut Versioned<'s>);

impl HashedCursor for AccountCursor<'_, '_> {
    type Value = Account;

    fn seek(&mut self, key: B256) -> Result<Option<(B256, Account)>, TrieError> {
        self.0.seek(key.as_slice())?.map(|(key, value)| Ok((B256::from_slice(&key), Account::from_bytes(&value)?))).transpose()
    }

    fn next(&mut self) -> Result<Option<(B256, Account)>, TrieError> {
        self.0.next()?.map(|(key, value)| Ok((B256::from_slice(&key), Account::from_bytes(&value)?))).transpose()
    }
}

/// One account's hashed slots; a zero value is a cleared slot.
struct StorageCursor<'c, 's> {
    inner: &'c mut Versioned<'s>,
    address: B256,
}

impl StorageCursor<'_, '_> {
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

impl HashedCursor for StorageCursor<'_, '_> {
    type Value = U256;

    fn seek(&mut self, slot: B256) -> Result<Option<(B256, U256)>, TrieError> {
        let key = [self.address.as_slice(), slot.as_slice()].concat();
        self.inner.seek(&key).and_then(|found| self.live(found))
    }

    fn next(&mut self) -> Result<Option<(B256, U256)>, TrieError> {
        self.inner.next().and_then(|found| self.live(found))
    }
}
