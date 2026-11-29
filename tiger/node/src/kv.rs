//! `tiger kv` (feature `kv`, experimental): the stateless executor with its partial state in a
//! distributed, strongly consistent key-value store (FoundationDB) instead of MDBX or a
//! per-block witness, to measure what a shared remote state store costs a following node.
//!
//! The store holds the partial state in the same shape as a partial datadir, one key family each:
//! `a` + hashed address → the account's trie leaf (nonce, balance, storage root, code hash);
//! `s` + hashed address + hashed slot → the slot's trie leaf; `c` + hash → bytecode; `t` + the
//! `TigerNodes` key → every trie node referenced by hash (and each root), by owner and nibble
//! path; `b` + number → block hash; `h` → the header of the block the state is at.
//!
//! A block runs in one store transaction, so every read sees one snapshot, and its writes
//! commit atomically. Reads are batched, never one round trip per `SLOAD`: execution answers
//! state it does not hold yet as absent, collects the keys, and fetches them all at once; then
//! it executes again, so a block costs one round trip per dependency level (a slot whose key
//! depends on a value read before it). The state root then fetches, in one more round, every
//! node on the paths of the keys the block changed (all path prefixes down to the deepest node
//! seen so far), and one round per node a deletion collapses into. Trie nodes are checked by
//! hash against the parent state root and every block's state root against its header; flat
//! values are trusted as a local datadir's are. An in-memory cache of what was read and written
//! stays coherent across blocks because this executor is the store's only writer.
//!
//! - `tiger kv seed --blocks <file> --witnesses <file> (--cluster <fdb.cluster> | --mem)`: writes
//!   the state before the first block as far as any of the blocks' witnesses reveal it: every
//!   witness node reachable from that state root, at its path, with its leaves' flat values and
//!   the code they name. State the blocks create later comes only from the executor's writes.
//! - `tiger kv follow --chain base --blocks <file> (--cluster <file> | --mem --witnesses <file>)
//!   [--count <n>] [--no-cache] [--record-access <file> | --access <file>]`: executes the blocks
//!   in order over the store, checks each, and writes each block's state; `--mem` seeds an
//!   in-memory store first. Prints per-phase percentiles. `--record-access` saves the keys each
//!   block read (what a block access list names); `--access` fetches them before each block,
//!   accounts and slots in one round and then their code, as a node given access lists would.
//! - `tiger kv witness --chain base --blocks <file> --witnesses <file> [--count <n>]`: the
//!   stateless-from-witness baseline: each block from its own witness, in memory.
//!
//! The witnesses file holds, per block in order: a little-endian `u64` number, then the
//! witness's state nodes, codes and headers, each list a `u32` count of `u32`-length-prefixed
//! items.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    io::Read,
    path::Path,
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use alloy_consensus::Header;
use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Address, B256, Bytes, KECCAK256_EMPTY, U256, keccak256};
use alloy_rlp::Decodable;
use alloy_trie::{EMPTY_ROOT_HASH, Nibbles, nodes::TrieNode};
use base_common_consensus::Predeploys;
use base_common_genesis::BaseFeature;
use base_tiger_evm::{BaseBlockExecutor, Transactions};
use base_tiger_trie::{HashedState, NodeSource as TrieNodes, PartialState, SparseTrie, StateTries, TrieError, storage_leaf};
use evm2::{
    AccountInfo as EvmAccount, BlockStateAccumulator,
    bytecode::Bytecode,
    evm::{Database, Db, DynDatabase},
    registry::HandlerError,
};

use crate::{BlockExecution, Genesis, ParentState, StateReadError, WitnessNodes, WitnessState, block_changes};

/// One block's view of a store: reads at one snapshot, writes applied atomically by `commit`.
pub trait KvTxn {
    /// The values of `keys` (`None`: absent), read together.
    fn get_many(&mut self, keys: &[Vec<u8>]) -> Result<Vec<Option<Vec<u8>>>, String>;
    /// Sets `key`.
    fn set(&mut self, key: &[u8], value: &[u8]);
    /// Removes `key`.
    fn clear(&mut self, key: &[u8]);
    /// Removes every key that starts with `prefix`.
    fn clear_prefix(&mut self, prefix: &[u8]);
    /// Commits the writes.
    fn commit(self: Box<Self>) -> Result<(), String>;
}

/// A key-value store.
pub trait Kv {
    /// Starts a transaction.
    fn begin(&self) -> Result<Box<dyn KvTxn + '_>, String>;
}

/// An in-memory store, for the same executor without a network.
#[derive(Debug, Default)]
pub struct MemKv(Mutex<BTreeMap<Vec<u8>, Vec<u8>>>);

/// A write buffered in a [`MemTxn`].
#[derive(Debug)]
enum MemWrite {
    Set(Vec<u8>, Vec<u8>),
    Clear(Vec<u8>),
    ClearPrefix(Vec<u8>),
}

/// A transaction on a [`MemKv`] (no isolation: one writer only).
#[derive(Debug)]
pub struct MemTxn<'a> {
    kv: &'a MemKv,
    writes: Vec<MemWrite>,
}

impl Kv for MemKv {
    fn begin(&self) -> Result<Box<dyn KvTxn + '_>, String> {
        Ok(Box::new(MemTxn { kv: self, writes: Vec::new() }))
    }
}

impl KvTxn for MemTxn<'_> {
    fn get_many(&mut self, keys: &[Vec<u8>]) -> Result<Vec<Option<Vec<u8>>>, String> {
        let map = self.kv.0.lock().expect("store lock");
        Ok(keys.iter().map(|key| map.get(key).cloned()).collect())
    }

    fn set(&mut self, key: &[u8], value: &[u8]) {
        self.writes.push(MemWrite::Set(key.to_vec(), value.to_vec()));
    }

    fn clear(&mut self, key: &[u8]) {
        self.writes.push(MemWrite::Clear(key.to_vec()));
    }

    fn clear_prefix(&mut self, prefix: &[u8]) {
        self.writes.push(MemWrite::ClearPrefix(prefix.to_vec()));
    }

    fn commit(self: Box<Self>) -> Result<(), String> {
        let mut map = self.kv.0.lock().expect("store lock");
        for write in self.writes {
            match write {
                MemWrite::Set(key, value) => _ = map.insert(key, value),
                MemWrite::Clear(key) => _ = map.remove(&key),
                MemWrite::ClearPrefix(prefix) => map.retain(|key, _| !key.starts_with(&prefix)),
            }
        }
        Ok(())
    }
}

/// The store's keys (see the module docs).
#[derive(Debug)]
struct Keys;

impl Keys {
    const HEAD: &'static [u8] = b"h";
    const FAMILIES: [&'static [u8]; 6] = [b"a", b"s", b"c", b"t", b"b", b"h"];

    fn account(hashed: B256) -> Vec<u8> {
        [b"a", hashed.as_slice()].concat()
    }

    fn storage(hashed: B256) -> Vec<u8> {
        [b"s", hashed.as_slice()].concat()
    }

    fn slot(hashed: B256, slot: B256) -> Vec<u8> {
        [b"s", hashed.as_slice(), slot.as_slice()].concat()
    }

    fn code(hash: B256) -> Vec<u8> {
        [b"c", hash.as_slice()].concat()
    }

    fn node(owner: Option<B256>, path: &Nibbles) -> Vec<u8> {
        [b"t".as_slice(), &PartialState::node_key(owner, path)].concat()
    }

    /// Every node of the storage trie of `owner` (`PartialState::node_key`'s storage prefix).
    fn storage_trie(owner: B256) -> Vec<u8> {
        [b"t\x01", owner.as_slice()].concat()
    }

    fn block_hash(number: u64) -> Vec<u8> {
        [b"b".as_slice(), &number.to_be_bytes()].concat()
    }
}

/// Path prefixes fetched below a node the state root missed, for each changed key under it.
const LOOKAHEAD: usize = 8;

/// Most cached entries; the cache empties when it grows past them.
const MAX_CACHED: usize = 8_000_000;

/// The deepest stored trie node seen so far in the account trie and in any storage trie, which
/// bounds the path prefixes fetched for a key.
#[derive(Debug, Clone, Copy)]
struct Depths {
    account: usize,
    storage: usize,
}

/// One block's store reads.
#[derive(Debug, Default, Clone, Copy)]
struct ReadStats {
    /// Fetch rounds while executing (dependency levels the cache did not hold).
    exec_rounds: usize,
    /// Fetch rounds for the state root.
    root_rounds: usize,
    /// Keys fetched.
    keys: usize,
    /// Bytes fetched.
    bytes: usize,
    /// Time waiting on the store.
    wait: Duration,
    /// Executions of the block (validation and discovery passes).
    passes: usize,
    /// Transactions executed on their own in discovery passes.
    executed: usize,
    /// Time computing the state root, with its node fetches.
    root: Duration,
}

/// The state before a block, read from a store through `known`.
struct KvState<'a> {
    txn: RefCell<Box<dyn KvTxn + 'a>>,
    /// What is known of the store at the parent block, by key (`None`: absent).
    known: RefCell<HashMap<Vec<u8>, Option<Vec<u8>>>>,
    /// The keys fetched in this block.
    fetched: RefCell<HashSet<Vec<u8>>>,
    /// The keys execution read that are not known yet.
    misses: RefCell<BTreeSet<Vec<u8>>>,
    /// Reads answered as missing so far (a key missed twice counts twice).
    missed: std::cell::Cell<usize>,
    root: B256,
    /// A storage root the parent header names (the Isthmus message passer's), by address.
    storage_root: Option<(Address, B256)>,
    block_hashes: HashMap<u64, B256>,
    depths: RefCell<Depths>,
    tries: RefCell<Option<(HashedState, StateTries)>>,
    error: RefCell<Option<String>>,
    stats: RefCell<ReadStats>,
    /// When recording access lists: every account, slot and code key read since the last
    /// validation began.
    accessed: Option<RefCell<BTreeSet<Vec<u8>>>>,
}

impl std::fmt::Debug for KvState<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KvState").field("root", &self.root).finish_non_exhaustive()
    }
}

/// Trie nodes from what a [`KvState`] knows (the trie checks each node's hash).
struct KnownNodes<'s>(&'s RefCell<HashMap<Vec<u8>, Option<Vec<u8>>>>);

impl TrieNodes for KnownNodes<'_> {
    fn node(&self, owner: Option<B256>, path: &Nibbles, _hash: B256) -> Result<Option<Vec<u8>>, TrieError> {
        Ok(self.0.borrow().get(&Keys::node(owner, path)).cloned().flatten())
    }

    fn persisted(&self) -> bool {
        true
    }
}

impl<'a> KvState<'a> {
    fn fail(&self, error: String) -> String {
        self.error.borrow_mut().get_or_insert(error).clone()
    }

    /// Reads `keys` from the store in one round and adds them to what is known.
    fn fetch(&self, keys: Vec<Vec<u8>>) -> Result<(), String> {
        if keys.is_empty() {
            return Ok(());
        }
        let started = Instant::now();
        // `TIGER_READ_LATENCY` delays each round as it delays each datadir read: a store that
        // far away.
        base_tiger_trie::ReadLatency::wait();
        let values = self.txn.borrow_mut().get_many(&keys).map_err(|error| self.fail(error))?;
        let mut stats = self.stats.borrow_mut();
        stats.wait += started.elapsed();
        stats.keys += keys.len();
        let (mut known, mut fetched, mut depths) = (self.known.borrow_mut(), self.fetched.borrow_mut(), self.depths.borrow_mut());
        for (key, value) in keys.into_iter().zip(values) {
            if let Some(value) = &value {
                stats.bytes += key.len() + value.len();
                // A node key is `t`, the owner tag (and owner), then the packed path and its length.
                if key[0] == b't' {
                    let depth = usize::from(key[key.len() - 1]);
                    let deepest = if key[1] == 0 { &mut depths.account } else { &mut depths.storage };
                    *deepest = (*deepest).max(depth);
                }
            }
            fetched.insert(key.clone());
            known.insert(key, value);
        }
        Ok(())
    }

    /// Fetches the keys execution missed, in one round.
    fn fetch_misses(&self) -> Result<(), String> {
        let misses = std::mem::take(&mut *self.misses.borrow_mut());
        self.stats.borrow_mut().exec_rounds += 1;
        self.fetch(misses.into_iter().collect())
    }

    /// The value at `key`, recording it as missed when not known.
    fn read(&self, key: Vec<u8>) -> Option<Vec<u8>> {
        if let Some(accessed) = &self.accessed {
            accessed.borrow_mut().insert(key.clone());
        }
        if let Some(value) = self.known.borrow().get(&key) {
            return value.clone();
        }
        self.misses.borrow_mut().insert(key);
        self.missed.set(self.missed.get() + 1);
        None
    }

    fn account(&self, address: &Address) -> Result<Option<EvmAccount>, StateReadError> {
        let Some(leaf) = self.read(Keys::account(keccak256(address))) else { return Ok(None) };
        let (account, _) = PartialState::decode_account_leaf(&leaf).map_err(|error| StateReadError(self.fail(error.to_string())))?;
        Ok(Some(EvmAccount {
            balance: account.balance,
            nonce: account.nonce,
            code_hash: account.bytecode_hash.unwrap_or(KECCAK256_EMPTY),
            code: None,
            ..EvmAccount::default()
        }))
    }

    fn storage(&self, address: &Address, slot: &U256) -> Result<U256, StateReadError> {
        let key = Keys::slot(keccak256(address), keccak256(slot.to_be_bytes::<32>()));
        let Some(leaf) = self.read(key) else { return Ok(U256::ZERO) };
        PartialState::decode_storage_leaf(&leaf).map_err(|error| StateReadError(self.fail(error.to_string())))
    }

    fn code(&self, hash: &B256) -> Bytecode {
        if *hash == KECCAK256_EMPTY {
            return Bytecode::new();
        }
        self.read(Keys::code(*hash)).map_or_else(Bytecode::new, |code| Bytecode::new_raw(code.into()))
    }

    /// The storage root of the account with hashed address `key`, if known.
    fn known_storage_root(&self, key: B256) -> Option<B256> {
        let leaf = self.known.borrow().get(&Keys::account(key)).cloned()?;
        Some(leaf.map_or(EMPTY_ROOT_HASH, |leaf| PartialState::decode_account_leaf(&leaf).map_or(EMPTY_ROOT_HASH, |(_, root)| root)))
    }

    /// Fetches, in one round, the path prefixes of every key `state` changes from the first node
    /// not known down to the deepest stored node seen in such a trie (plus one).
    fn prefetch_paths(&self, state: &HashedState) -> Result<(), String> {
        let source = KnownNodes(&self.known);
        let depths = *self.depths.borrow();
        let mut keys = BTreeSet::new();
        let mut walk = |trie: &mut SparseTrie, owner: Option<B256>, key: B256, deepest: usize| {
            if let Err(TrieError::MissingNode { path, .. }) = trie.get(&source, key) {
                let nibbles = Nibbles::unpack(key);
                for len in path.len()..=(deepest + 1).clamp(path.len(), 64) {
                    keys.insert(Keys::node(owner, &nibbles.slice(..len)));
                }
            }
        };
        let mut accounts = SparseTrie::new(None, self.root);
        for key in state.accounts.keys().chain(state.storages.keys()) {
            walk(&mut accounts, None, *key, depths.account);
        }
        for (key, storage) in &state.storages {
            let Some(storage_root) = self.known_storage_root(*key).filter(|_| !storage.wiped) else { continue };
            let mut trie = SparseTrie::new(Some(*key), storage_root);
            for slot in storage.slots.keys() {
                walk(&mut trie, Some(*key), *slot, depths.storage);
            }
        }
        let known = self.known.borrow();
        let keys: Vec<_> = keys.into_iter().filter(|key| !known.contains_key(key)).collect();
        drop(known);
        if !keys.is_empty() {
            self.stats.borrow_mut().root_rounds += 1;
        }
        self.fetch(keys)?;
        // A deletion can collapse a branch into a sibling no path above holds. Each trie's
        // updates run until their first missing node, every trie in the same pass, so the
        // siblings of all tries come in one round per sibling a single trie needs in turn.
        loop {
            let mut missing = Vec::new();
            let mut probe = |trie: &mut SparseTrie, updates: &mut dyn Iterator<Item = (B256, Option<Vec<u8>>)>| {
                for (key, leaf) in updates {
                    if let Err(TrieError::MissingNode { owner, path, .. }) = trie.update(&source, key, leaf) {
                        missing.push(Keys::node(owner, &path));
                        return;
                    }
                }
            };
            for (key, storage) in &state.storages {
                let Some(storage_root) = self.known_storage_root(*key).filter(|_| !storage.wiped) else { continue };
                let mut slots = storage.slots.iter().map(|(slot, value)| (*slot, (!value.is_zero()).then(|| storage_leaf(*value))));
                probe(&mut SparseTrie::new(Some(*key), storage_root), &mut slots);
            }
            // Any leaf loads the same paths as the real one; only deletions differ.
            let mut accounts = state.accounts.iter().map(|(key, account)| (*key, account.map(|_| vec![0x80])));
            probe(&mut SparseTrie::new(None, self.root), &mut accounts);
            let fetched = self.fetched.borrow();
            missing.retain(|key| !fetched.contains(key));
            drop(fetched);
            if missing.is_empty() {
                return Ok(());
            }
            self.stats.borrow_mut().root_rounds += 1;
            self.fetch(missing)?;
        }
    }

    /// Runs `operation` over the known nodes, fetching each node it misses (with the deeper
    /// path prefixes of the keys of `changes` under it) and running it again.
    fn with_nodes<T>(
        &self,
        changes: Option<&HashedState>,
        mut operation: impl FnMut(&KnownNodes<'_>) -> Result<T, TrieError>,
    ) -> Result<T, String> {
        loop {
            match operation(&KnownNodes(&self.known)) {
                Ok(value) => return Ok(value),
                Err(TrieError::MissingNode { owner, path, hash }) => {
                    let key = Keys::node(owner, &path);
                    if self.fetched.borrow().contains(&key) {
                        return Err(self.fail(format!(
                            "the store has no node {hash} at {path:?} of trie {owner:?} (an incomplete seed or a corrupt store)"
                        )));
                    }
                    let mut keys = BTreeSet::from([key]);
                    let under: Vec<B256> = match (changes, owner) {
                        (None, _) => Vec::new(),
                        (Some(changes), None) => changes.accounts.keys().chain(changes.storages.keys()).copied().collect(),
                        (Some(changes), Some(owner)) => changes.storages.get(&owner).map(|storage| storage.slots.keys().copied().collect()).unwrap_or_default(),
                    };
                    for changed in under {
                        let nibbles = Nibbles::unpack(changed);
                        if nibbles.starts_with(&path) {
                            for len in path.len() + 1..=(path.len() + LOOKAHEAD).min(64) {
                                keys.insert(Keys::node(owner, &nibbles.slice(..len)));
                            }
                        }
                    }
                    let known = self.known.borrow();
                    let keys: Vec<_> = keys.into_iter().filter(|key| !known.contains_key(key) || key[..] == Keys::node(owner, &path)[..]).collect();
                    drop(known);
                    self.stats.borrow_mut().root_rounds += 1;
                    self.fetch(keys)?;
                }
                Err(error) => return Err(self.fail(error.to_string())),
            }
        }
    }

    /// Writes the block's state into the transaction and the cache, after its root was computed.
    /// Returns the keys and bytes written.
    fn write_block(&self, header: &Header, hash: B256, changes: &BlockStateAccumulator) -> Result<(usize, usize), String> {
        let (state, mut tries) = self.tries.borrow_mut().take().ok_or("the state root was not computed")?;
        let mut txn = self.txn.borrow_mut();
        let mut wiped: Vec<B256> = state.storages.iter().filter(|(_, storage)| storage.wiped).map(|(key, _)| *key).collect();
        wiped.extend(state.accounts.iter().filter(|(_, account)| account.is_none()).map(|(key, _)| *key));
        {
            let mut known = self.known.borrow_mut();
            for key in &wiped {
                let (storage, trie) = (Keys::storage(*key), Keys::storage_trie(*key));
                txn.clear_prefix(&storage);
                txn.clear_prefix(&trie);
                known.retain(|cached, _| !cached.starts_with(&storage) && !cached.starts_with(&trie));
            }
        }
        let mut writes: Vec<(Vec<u8>, Option<Vec<u8>>)> = Vec::new();
        let touched: BTreeSet<B256> = state.accounts.keys().chain(state.storages.keys()).copied().collect();
        for key in touched {
            let leaf = self.with_nodes(None, |source| tries.accounts.get(source, key))?;
            let exists = leaf.is_some();
            writes.push((Keys::account(key), leaf));
            if let Some(storage) = state.storages.get(&key).filter(|_| exists) {
                for (slot, value) in &storage.slots {
                    writes.push((Keys::slot(key, *slot), (!value.is_zero()).then(|| storage_leaf(*value))));
                }
            }
        }
        for (hash, code) in block_changes(changes).codes {
            writes.push((Keys::code(hash), Some(code.to_vec())));
        }
        let mut nodes = |owner: Option<B256>, trie: &SparseTrie| {
            let changes = trie.changes();
            for (path, node) in changes.writes {
                writes.push((Keys::node(owner, &path), Some(node)));
            }
            for path in changes.deletes {
                writes.push((Keys::node(owner, &path), None));
            }
        };
        nodes(None, &tries.accounts);
        for (key, (_, trie)) in &tries.storages {
            nodes(Some(*key), trie);
        }
        writes.push((Keys::block_hash(header.number), Some(hash.to_vec())));
        writes.push((Keys::HEAD.to_vec(), Some(alloy_rlp::encode(header))));
        let mut known = self.known.borrow_mut();
        let mut written = (writes.len() + 2 * wiped.len(), 0);
        for (key, value) in writes {
            written.1 += key.len() + value.as_ref().map_or(0, Vec::len);
            match &value {
                Some(value) => txn.set(&key, value),
                None => txn.clear(&key),
            }
            known.insert(key, value);
        }
        Ok(written)
    }
}

impl ParentState for KvState<'_> {
    fn database(&self) -> Box<dyn DynDatabase + '_> {
        Box::new(Db::new(KvDb(self)))
    }

    fn state_root_after(&self, changes: &BlockStateAccumulator) -> Result<B256, String> {
        if let Some(missing) = self.missing() {
            return Err(missing);
        }
        let started = Instant::now();
        let state = block_changes(changes).hashed();
        self.prefetch_paths(&state)?;
        let tries = self.with_nodes(Some(&state), |source| StateTries::apply(source, self.root, &state))?;
        self.stats.borrow_mut().root += started.elapsed();
        let root = tries.root;
        *self.tries.borrow_mut() = Some((state, tries));
        Ok(root)
    }

    fn storage_root_after(&self, address: Address, changes: &BlockStateAccumulator) -> Result<B256, String> {
        if self.tries.borrow().is_none() {
            self.state_root_after(changes)?;
        }
        let key = keccak256(address);
        let mut guard = self.tries.borrow_mut();
        let (state, tries) = guard.as_mut().expect("computed above");
        // The parent header carries the message passer's storage root (as for a witness).
        if let Some((_, root)) = self.storage_root.filter(|(passer, _)| *passer == address && !state.storages.contains_key(&key)) {
            return Ok(root);
        }
        self.with_nodes(None, |source| tries.storage_root(source, key))
    }

    fn missing(&self) -> Option<String> {
        if let Some(error) = self.error.borrow().clone() {
            return Some(error);
        }
        let misses = self.misses.borrow().len();
        (misses > 0).then(|| format!("{misses} state reads not fetched yet"))
    }
}

/// The evm2 database over a [`KvState`].
struct KvDb<'s, 'a>(&'s KvState<'a>);

impl Database for KvDb<'_, '_> {
    type Error = StateReadError;

    fn get_account(&mut self, address: &Address) -> Result<Option<EvmAccount>, StateReadError> {
        self.0.account(address)
    }

    fn get_code_by_hash(&mut self, code_hash: &B256) -> Result<Bytecode, StateReadError> {
        Ok(self.0.code(code_hash))
    }

    fn get_storage(&mut self, address: &Address, key: &U256) -> Result<U256, StateReadError> {
        self.0.storage(address, key)
    }

    fn get_block_hash(&mut self, number: &U256) -> Result<B256, StateReadError> {
        let number = number.saturating_to();
        self.0.block_hashes.get(&number).copied().ok_or_else(|| StateReadError(self.0.fail(format!("missing block hash {number}"))))
    }
}

/// One witness from the witnesses file.
struct Witness {
    number: u64,
    state: Vec<Bytes>,
    codes: Vec<Bytes>,
    headers: Vec<Bytes>,
}

/// Calls `each` with the witnesses in `path`, in order, until it returns `false`.
fn read_witnesses(path: &Path, mut each: impl FnMut(Witness) -> Result<bool, String>) -> Result<(), String> {
    let file = std::fs::File::open(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let mut reader = std::io::BufReader::with_capacity(1 << 20, file);
    let mut word = [0u8; 8];
    let mut read_u32 = |reader: &mut std::io::BufReader<std::fs::File>| -> Result<u32, String> {
        reader.read_exact(&mut word[..4]).map_err(|error| error.to_string())?;
        Ok(u32::from_le_bytes(word[..4].try_into().expect("4 bytes")))
    };
    loop {
        let mut number = [0u8; 8];
        match reader.read_exact(&mut number) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) => return Err(error.to_string()),
        }
        let mut lists: [Vec<Bytes>; 3] = Default::default();
        for list in &mut lists {
            let count = read_u32(&mut reader)?;
            for _ in 0..count {
                let mut item = vec![0u8; read_u32(&mut reader)? as usize];
                reader.read_exact(&mut item).map_err(|error| error.to_string())?;
                list.push(item.into());
            }
        }
        let [state, codes, headers] = lists;
        if !each(Witness { number: u64::from_le_bytes(number), state, codes, headers })? {
            return Ok(());
        }
    }
}

/// Writes `writes` in transactions of at most `chunk` keys and 4 MB (FoundationDB takes 10 MB).
fn write_chunked(kv: &dyn Kv, writes: &[(Vec<u8>, Vec<u8>)], chunk: usize) -> Result<(), String> {
    let mut parts = Vec::new();
    let (mut start, mut bytes) = (0, 0);
    for (index, (key, value)) in writes.iter().enumerate() {
        if index - start == chunk || bytes + key.len() + value.len() > 4_000_000 {
            parts.push(&writes[start..index]);
            (start, bytes) = (index, 0);
        }
        bytes += key.len() + value.len();
    }
    parts.push(&writes[start..]);
    for (index, part) in parts.into_iter().enumerate() {
        let mut attempt = 0;
        loop {
            let mut txn = kv.begin()?;
            for (key, value) in part {
                txn.set(key, value);
            }
            match txn.commit() {
                Ok(()) => break,
                Err(error) if attempt < 5 => {
                    eprintln!("tiger kv: seed chunk {index}: {error}, retrying");
                    attempt += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

/// The state before `blocks` as far as their witnesses reveal it (see `tiger kv seed`).
fn seed(kv: &dyn Kv, blocks: &[alloy_consensus::Block<base_common_consensus::BaseTxEnvelope>], witnesses: &Path) -> Result<(), String> {
    let started = Instant::now();
    let first = blocks.first().ok_or("no blocks")?;
    let mut nodes: HashMap<B256, Bytes> = HashMap::new();
    let mut codes: HashMap<B256, Bytes> = HashMap::new();
    let mut headers: HashMap<B256, Header> = HashMap::new();
    let mut count = 0;
    read_witnesses(witnesses, |witness| {
        count += 1;
        nodes.extend(witness.state.into_iter().map(|node| (keccak256(&node), node)));
        codes.extend(witness.codes.into_iter().map(|code| (keccak256(&code), code)));
        for raw in witness.headers {
            let header: Header = alloy_rlp::decode_exact(&raw).map_err(|error| error.to_string())?;
            headers.insert(keccak256(&raw), header);
        }
        Ok(count < blocks.len())
    })?;
    let parent = headers.get(&first.header.parent_hash).ok_or("no witness holds the first block's parent header")?.clone();
    eprintln!("tiger kv: {count} witnesses, {} distinct nodes, {} codes ({:.1}s)", nodes.len(), codes.len(), started.elapsed().as_secs_f64());

    let mut writes: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    // (owner, path, node RLP, whether the node is stored under its own key)
    let mut stack: Vec<(Option<B256>, Nibbles, Bytes, bool)> = Vec::new();
    if let Some(root) = nodes.get(&parent.state_root) {
        stack.push((None, Nibbles::new(), root.clone(), true));
    }
    let mut referenced_codes = BTreeSet::new();
    while let Some((owner, path, rlp, stored)) = stack.pop() {
        if stored {
            writes.push((Keys::node(owner, &path), rlp.to_vec()));
        }
        let child = |path: Nibbles, child: &alloy_trie::nodes::RlpNode| match child.as_hash() {
            Some(hash) => nodes.get(&hash).map(|node| (owner, path, node.clone(), true)),
            None => Some((owner, path, Bytes::copy_from_slice(child.as_slice()), false)),
        };
        match TrieNode::decode(&mut &rlp[..]).map_err(|error| format!("witness node: {error}"))? {
            TrieNode::EmptyRoot => {}
            TrieNode::Branch(branch) => {
                let mut items = branch.stack.iter();
                for nibble in 0..16u8 {
                    if branch.state_mask.is_bit_set(nibble) {
                        let mut child_path = path;
                        child_path.push(nibble);
                        stack.extend(child(child_path, items.next().expect("one item per set bit")));
                    }
                }
            }
            TrieNode::Extension(extension) => stack.extend(child(path.join(&extension.key), &extension.child)),
            TrieNode::Leaf(leaf) => {
                let key = B256::from_slice(&path.join(&leaf.key).pack());
                match owner {
                    None => {
                        let (account, storage_root) = PartialState::decode_account_leaf(&leaf.value).map_err(|error| error.to_string())?;
                        writes.push((Keys::account(key), leaf.value.clone()));
                        if let Some(code_hash) = account.bytecode_hash {
                            referenced_codes.insert(code_hash);
                        }
                        if let Some(root) = nodes.get(&storage_root) {
                            stack.push((Some(key), Nibbles::new(), root.clone(), true));
                        }
                    }
                    Some(owner) => writes.push((Keys::slot(owner, key), leaf.value.clone())),
                }
            }
        }
    }
    for hash in referenced_codes {
        if let Some(code) = codes.get(&hash) {
            writes.push((Keys::code(hash), code.to_vec()));
        }
    }
    for (hash, header) in &headers {
        if header.number < first.header.number {
            writes.push((Keys::block_hash(header.number), hash.to_vec()));
        }
    }
    writes.push((Keys::HEAD.to_vec(), alloy_rlp::encode(&parent)));
    let bytes: usize = writes.iter().map(|(key, value)| key.len() + value.len()).sum();
    eprintln!("tiger kv: seeding {} keys, {:.1} MB, at block {} root {}", writes.len(), bytes as f64 / 1e6, parent.number, parent.state_root);
    let mut clear = kv.begin()?;
    for family in Keys::FAMILIES {
        clear.clear_prefix(family);
    }
    clear.commit()?;
    write_chunked(kv, &writes, 2000)?;
    eprintln!("tiger kv: seeded in {:.1}s", started.elapsed().as_secs_f64());
    Ok(())
}

/// Per-block access lists: none, recorded while following, or fetched before each block.
#[derive(Debug)]
enum Access {
    None,
    Record(Vec<Vec<Vec<u8>>>),
    Prefetch(Vec<Vec<Vec<u8>>>),
}

impl Access {
    /// Writes recorded lists to `path`: per block a `u32` count of `u8`-length-prefixed keys.
    fn save(&self, path: &Path) -> Result<(), String> {
        let Self::Record(lists) = self else { return Ok(()) };
        let mut out = Vec::new();
        for list in lists {
            out.extend_from_slice(&(list.len() as u32).to_le_bytes());
            for key in list {
                out.push(u8::try_from(key.len()).expect("short keys"));
                out.extend_from_slice(key);
            }
        }
        std::fs::write(path, out).map_err(|error| format!("{}: {error}", path.display()))
    }

    fn load(path: &Path) -> Result<Self, String> {
        let bytes = std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
        let (mut lists, mut rest) = (Vec::new(), bytes.as_slice());
        while let Some((count, tail)) = rest.split_first_chunk::<4>() {
            let mut list = Vec::new();
            rest = tail;
            for _ in 0..u32::from_le_bytes(*count) {
                let (len, tail) = rest.split_first().ok_or("truncated access lists")?;
                let (key, tail) = tail.split_at_checked(usize::from(*len)).ok_or("truncated access lists")?;
                list.push(key.to_vec());
                rest = tail;
            }
            lists.push(list);
        }
        Ok(Self::Prefetch(lists))
    }
}

/// One followed block's timings and reads.
#[derive(Debug, Clone)]
struct Followed {
    /// Execution and state root, with every store read: what validation takes.
    validate: Duration,
    /// Writing the block and committing the store transaction.
    commit: Duration,
    reads: ReadStats,
    /// The block's transactions.
    transactions: usize,
    /// Rounds each transaction after the first took on its own (see `tx_rounds` in `follow`).
    tx_rounds: Vec<usize>,
    /// Keys and bytes the block wrote (its state diff in the store's shape).
    written: (usize, usize),
}

fn follow(
    kv: &dyn Kv,
    genesis: &Genesis,
    blocks: &[alloy_consensus::Block<base_common_consensus::BaseTxEnvelope>],
    cache: bool,
    access: &mut Access,
) -> Result<Vec<Followed>, String> {
    let spec = &genesis.chain;
    let mut known: HashMap<Vec<u8>, Option<Vec<u8>>> = HashMap::new();
    let mut depths = Depths { account: 9, storage: 6 };
    let first = blocks.first().ok_or("no blocks")?.header.number;
    let mut block_hashes: HashMap<u64, B256> = HashMap::new();
    {
        let numbers: Vec<u64> = (first.saturating_sub(crate::BLOCK_HASH_WINDOW)..first).collect();
        let keys: Vec<Vec<u8>> = numbers.iter().map(|number| Keys::block_hash(*number)).collect();
        for (number, hash) in numbers.into_iter().zip(kv.begin()?.get_many(&keys)?) {
            if let Some(hash) = hash {
                block_hashes.insert(number, B256::from_slice(&hash));
            }
        }
    }
    let mut out = Vec::with_capacity(blocks.len());
    for block in blocks {
        let header = &block.header;
        let hash = header.hash_slow();
        let raw: Vec<Bytes> = block.body.transactions.iter().map(|tx| tx.encoded_2718().into()).collect();
        let decoded: Vec<_> = Transactions::decode_all(&raw).into_iter().filter_map(Result::ok).map(|(_, tx)| tx).collect();
        let started = Instant::now();
        let mut txn = kv.begin()?;
        let head = txn.get_many(&[Keys::HEAD.to_vec()])?.pop().flatten().ok_or("the store has no head")?;
        let parent: Header = alloy_rlp::decode_exact(&head).map_err(|error| error.to_string())?;
        if parent.hash_slow() != header.parent_hash {
            return Err(format!("the store is at block {} {}, not block {}'s parent", parent.number, parent.hash_slow(), header.number));
        }
        let mut state = KvState {
            txn: RefCell::new(txn),
            known: RefCell::new(std::mem::take(&mut known)),
            fetched: RefCell::default(),
            misses: RefCell::default(),
            missed: std::cell::Cell::new(0),
            root: parent.state_root,
            storage_root: parent
                .withdrawals_root
                .filter(|_| spec.is_active(BaseFeature::L2ToL1MessageRoot, parent.timestamp))
                .map(|root| (Predeploys::L2_TO_L1_MESSAGE_PASSER, root)),
            block_hashes: std::mem::take(&mut block_hashes),
            depths: RefCell::new(depths),
            tries: RefCell::new(None),
            error: RefCell::new(None),
            stats: RefCell::default(),
            accessed: matches!(access, Access::Record(_)).then(RefCell::default),
        };
        // An access list (the keys the block reads, as a block access list would carry) is
        // fetched before executing: accounts and slots in one round, then the code they name.
        if let Access::Prefetch(lists) = access {
            let list = lists.get(out.len()).ok_or("the access lists end before the blocks")?;
            for family in [b'a', b'c'] {
                let known = state.known.borrow();
                let keys: Vec<Vec<u8>> = list
                    .iter()
                    .filter(|key| (key[0] == b'c') == (family == b'c') && !known.contains_key(*key))
                    .cloned()
                    .collect();
                drop(known);
                if !keys.is_empty() {
                    state.stats.borrow_mut().exec_rounds += 1;
                    state.fetch(keys)?;
                }
            }
        }
        // Per transaction: discovery passes it took, each one round (an `eth_call`'s depth).
        let mut tx_rounds = vec![0usize; decoded.len()];
        let validated = loop {
            if let Some(accessed) = &state.accessed {
                accessed.borrow_mut().clear();
            }
            {
                let mut stats = state.stats.borrow_mut();
                stats.passes += 1;
                stats.executed += decoded.len();
            }
            let validated = BlockExecution { chain: spec }.validate(header, &raw, &parent, &state);
            if let Some(error) = state.error.borrow().clone() {
                return Err(format!("block {}: {error}", header.number));
            }
            if state.misses.borrow().is_empty() {
                break validated.map_err(|error| format!("block {}: {error}", header.number))?;
            }
            state.fetch_misses()?;
            // Validation stops at the first transaction a guessed value fails. Discovery passes
            // run each transaction that still misses state on its own over the parent state
            // (after the first, the L1 info deposit fees read), as the prewarm's run-ahead does,
            // until none misses; validation then catches reads that depend on earlier
            // transactions' writes.
            let mut pending: Vec<usize> = (1..decoded.len()).collect();
            let env = BlockExecution::env(header);
            loop {
                state.stats.borrow_mut().passes += 1;
                pending.retain(|index| {
                    let before = state.missed.get();
                    state.stats.borrow_mut().executed += 1;
                    tx_rounds[*index] += 1;
                    if let Ok(mut executor) = BaseBlockExecutor::for_block(spec, &env, state.database())
                        && !matches!(executor.execute_transaction(&decoded[0]), Err(HandlerError::Fatal(_)))
                    {
                        let _ = executor.execute_transaction(&decoded[*index]);
                    }
                    state.missed.get() > before
                });
                if state.misses.borrow().is_empty() {
                    break;
                }
                state.fetch_misses()?;
            }
        };
        let validate = started.elapsed();
        if let Some(invalid) = &validated.invalid {
            return Err(format!("block {} {hash} is invalid over the store: {invalid}", header.number));
        }
        let executed = validated.executed.ok_or("a valid block executed")?;
        let commit_started = Instant::now();
        let written = state.write_block(header, hash, &executed.changes)?;
        if let (Access::Record(lists), Some(accessed)) = (&mut *access, &state.accessed) {
            lists.push(accessed.take().into_iter().collect());
        }
        let reads = *state.stats.borrow();
        depths = *state.depths.borrow();
        known = std::mem::take(&mut *state.known.borrow_mut());
        block_hashes = std::mem::take(&mut state.block_hashes);
        state.txn.into_inner().commit()?;
        let commit = commit_started.elapsed();
        block_hashes.insert(header.number, hash);
        block_hashes.retain(|number, _| *number + crate::BLOCK_HASH_WINDOW > header.number);
        if !cache || known.len() > MAX_CACHED {
            known.clear();
        }
        out.push(Followed { validate, commit, reads, transactions: decoded.len(), tx_rounds: tx_rounds.split_off(1.min(tx_rounds.len())), written });
    }
    Ok(out)
}

/// Each block from its own witness, as a stateless node validates it (the baseline).
fn from_witnesses(
    genesis: &Genesis,
    blocks: &[alloy_consensus::Block<base_common_consensus::BaseTxEnvelope>],
    witnesses: &Path,
) -> Result<Vec<Duration>, String> {
    let spec = &genesis.chain;
    let mut hashes: HashMap<u64, B256> = HashMap::new();
    let mut parents: HashMap<B256, Header> = HashMap::new();
    let mut out = Vec::with_capacity(blocks.len());
    let mut index = 0;
    read_witnesses(witnesses, |witness| {
        let block = &blocks[index];
        if witness.number != block.header.number {
            return Err(format!("witness {} for block {}", witness.number, block.header.number));
        }
        for raw in &witness.headers {
            let header: Header = alloy_rlp::decode_exact(raw).map_err(|error| error.to_string())?;
            hashes.insert(header.number, keccak256(raw));
            parents.insert(keccak256(raw), header);
        }
        let parent = parents.get(&block.header.parent_hash).cloned().ok_or("no parent header")?;
        let raw: Vec<Bytes> = block.body.transactions.iter().map(|tx| tx.encoded_2718().into()).collect();
        let message_passer_root = parent
            .withdrawals_root
            .filter(|_| spec.is_active(BaseFeature::L2ToL1MessageRoot, parent.timestamp))
            .map(|root| (Predeploys::L2_TO_L1_MESSAGE_PASSER, root));
        let window: Vec<(u64, B256)> = hashes
            .iter()
            .filter(|(number, _)| **number < block.header.number && **number + crate::BLOCK_HASH_WINDOW >= block.header.number)
            .map(|(number, hash)| (*number, *hash))
            .collect();
        let started = Instant::now();
        let state = Rc::new(WitnessState::new(
            parent.state_root,
            Arc::new(WitnessNodes::new(&witness.state, &witness.codes)),
            window,
            message_passer_root,
        ));
        let validated = BlockExecution { chain: spec }
            .validate(&block.header, &raw, &parent, &state)
            .map_err(|error| format!("block {}: {error}", block.header.number))?;
        out.push(started.elapsed());
        if let Some(invalid) = validated.invalid {
            return Err(format!("block {} is invalid from its witness: {invalid}", block.header.number));
        }
        let hash = block.header.hash_slow();
        hashes.insert(block.header.number, hash);
        parents.insert(hash, block.header.clone());
        index += 1;
        Ok(index < blocks.len())
    })?;
    Ok(out)
}

/// Prints the mean, p50, p90, p99 and max of `values`.
fn print_percentiles(name: &str, mut values: Vec<f64>) {
    if values.is_empty() {
        return;
    }
    values.sort_by(f64::total_cmp);
    let at = |p: f64| values[((values.len() as f64 * p) as usize).min(values.len() - 1)];
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    println!(
        "{name:>16}: mean {mean:9.2}  p50 {:9.2}  p90 {:9.2}  p99 {:9.2}  max {:9.2}",
        at(0.5),
        at(0.9),
        at(0.99),
        values[values.len() - 1]
    );
}

/// Runs `tiger kv <args>`.
pub fn run(args: &[String]) -> Result<(), String> {
    let flag = |name: &str| args.iter().any(|arg| arg == name);
    let value = |name: &str| -> Option<&str> {
        args.iter().position(|arg| arg == name).and_then(|index| args.get(index + 1)).map(String::as_str)
    };
    let required = |name: &str| value(name).ok_or_else(|| format!("tiger kv needs {name}"));
    let mut blocks = crate::bench::read_blocks(&required("--blocks")?.into())?;
    if let Some(count) = value("--count") {
        blocks.truncate(count.parse().map_err(|error| format!("--count: {error}"))?);
    }
    let store = || -> Result<Box<dyn Kv>, String> {
        match value("--cluster") {
            Some(cluster) => Ok(Box::new(crate::Fdb::open(cluster)?)),
            None if flag("--mem") => Ok(Box::new(MemKv::default())),
            None => Err("tiger kv needs --cluster <fdb.cluster> or --mem".into()),
        }
    };
    let genesis = || Genesis::load(value("--chain").unwrap_or("base"), &[]);
    match args.first().map(String::as_str) {
        Some("seed") => seed(&*store()?, &blocks, Path::new(required("--witnesses")?)),
        Some("follow") => {
            let kv = store()?;
            if flag("--mem") {
                seed(&*kv, &blocks, Path::new(required("--witnesses")?))?;
            }
            let mut access = match (value("--access"), value("--record-access")) {
                (Some(path), _) => Access::load(Path::new(path))?,
                (None, Some(_)) => Access::Record(Vec::new()),
                (None, None) => Access::None,
            };
            let started = Instant::now();
            let followed = follow(&*kv, &genesis()?, &blocks, !flag("--no-cache"), &mut access)?;
            let elapsed = started.elapsed();
            if let Some(path) = value("--record-access") {
                access.save(Path::new(path))?;
            }
            println!(
                "followed {} blocks in {:.2}s ({:.1} blocks/s), every state root matched its header",
                followed.len(),
                elapsed.as_secs_f64(),
                followed.len() as f64 / elapsed.as_secs_f64()
            );
            let ms = |pick: fn(&Followed) -> Duration| followed.iter().map(|f| pick(f).as_secs_f64() * 1e3).collect::<Vec<_>>();
            print_percentiles("validate ms", ms(|f| f.validate));
            print_percentiles("root ms", ms(|f| f.reads.root));
            print_percentiles("store wait ms", ms(|f| f.reads.wait));
            print_percentiles("commit ms", ms(|f| f.commit));
            print_percentiles("newpayload ms", ms(|f| f.validate + f.commit));
            let count = |pick: fn(&Followed) -> usize| followed.iter().map(|f| pick(f) as f64).collect::<Vec<_>>();
            print_percentiles("exec rounds", count(|f| f.reads.exec_rounds));
            print_percentiles("root rounds", count(|f| f.reads.root_rounds));
            print_percentiles("round trips", count(|f| f.reads.exec_rounds + f.reads.root_rounds));
            print_percentiles("passes", count(|f| f.reads.passes));
            print_percentiles("work x", followed.iter().map(|f| f.reads.executed as f64 / f.transactions.max(1) as f64).collect());
            print_percentiles("keys fetched", count(|f| f.reads.keys));
            print_percentiles("kB fetched", followed.iter().map(|f| f.reads.bytes as f64 / 1e3).collect());
            print_percentiles("keys written", followed.iter().map(|f| f.written.0 as f64).collect());
            print_percentiles("kB written", followed.iter().map(|f| f.written.1 as f64 / 1e3).collect());
            print_percentiles("tx rounds", followed.iter().flat_map(|f| f.tx_rounds.iter().map(|r| *r as f64)).collect());
            Ok(())
        }
        Some("witness") => {
            let timings = from_witnesses(&genesis()?, &blocks, Path::new(required("--witnesses")?))?;
            println!("validated {} blocks from their witnesses, every state root matched its header", timings.len());
            print_percentiles("validate ms", timings.iter().map(|t| t.as_secs_f64() * 1e3).collect());
            Ok(())
        }
        _ => Err("usage: tiger kv seed|follow|witness (see node/src/kv.rs)".into()),
    }
}
