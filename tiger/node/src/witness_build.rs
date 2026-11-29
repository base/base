//! Builds a block's execution witness on a full node, in the shape of base-reth's
//! `debug_executionWitness` (state nodes, codes, key preimages, headers), for the RPC and for tp2p
//! peers, from the keys the block's validation read ([`crate::Reads`], recorded by [`crate::NodeState::recording`]). No
//! execution: only proofs at the parent state.
//!
//! The witness holds:
//! - the parent-state proof of every account and slot the block read (writes are reads: the EVM
//!   loads an account or slot before it changes it);
//! - for each key the block deleted (an account removed, a slot set to zero), the proofs along
//!   the siblings a branch on its path may collapse into, since the post-state root needs those
//!   nodes and no read loads them;
//! - the code of every code hash read;
//! - the headers from the oldest block `BLOCKHASH` read up to the parent;
//! - the preimages of the accounts that exist after the block and of the slots read of them.
//!
//! A stateless node checks every node by hash against its own parent state root, so a witness
//! from a peer can be incomplete but never wrong.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    sync::{Arc, Condvar, Mutex, mpsc},
    time::{Duration, Instant},
};

use alloy_primitives::{Address, B256, Bytes, KECCAK256_EMPTY, U256, keccak256};
use alloy_rlp::Decodable;
use alloy_trie::{Nibbles, nodes::TrieNode};

use base_tiger_trie::AccountProof;

use crate::{Chain, ExecutionWitness, Node, NodeState, RpcError, StoredBlock};

/// The parent state a witness takes its proofs and code from: the node's state
/// ([`NodeState`]), or the proofs-history index for a block deeper than the datadir can revert
/// to cheaply.
pub trait WitnessProofs {
    /// The proof of `address` and its `slots`.
    fn proof(&self, address: Address, slots: &[U256]) -> Result<AccountProof, String>;
    /// The proof of the account with hashed address `key` and its hashed `slots`.
    fn proof_hashed(&self, key: B256, slots: &[B256]) -> Result<AccountProof, String>;
    /// The code with hash `hash`.
    fn code(&self, hash: &B256) -> Result<Bytes, String>;
}

impl WitnessProofs for NodeState<'_> {
    fn proof(&self, address: Address, slots: &[U256]) -> Result<AccountProof, String> {
        NodeState::proof(self, address, slots)
    }

    fn proof_hashed(&self, key: B256, slots: &[B256]) -> Result<AccountProof, String> {
        NodeState::proof_hashed(self, key, slots)
    }

    fn code(&self, hash: &B256) -> Result<Bytes, String> {
        NodeState::code(self, hash)
    }
}

/// base-reth's `ExecutionWitnessMode`, the optional second parameter of `debug_executionWitness`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WitnessMode {
    /// The default, the shape tiger builds.
    Legacy,
    /// The zkEVM execution-specs shape, which tiger does not build.
    Canonical,
}

/// How long `debug_executionWitness` waits for the witness of a block imported moments ago.
const RPC_WITNESS_WAIT: Duration = Duration::from_secs(2);
/// Blocks below the head whose witness may still be building.
const RPC_WITNESS_BUILDING: u64 = 2;

/// Every account, storage slot, code hash and ancestor block hash a block's execution read: what
/// its execution witness must prove ([`crate::NodeState::recording`]).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Reads {
    /// Accounts.
    pub accounts: BTreeSet<Address>,
    /// Storage slots by account.
    pub storage: BTreeMap<Address, BTreeSet<U256>>,
    /// Code hashes.
    pub codes: BTreeSet<B256>,
    /// Ancestor block numbers read by `BLOCKHASH`.
    pub block_numbers: BTreeSet<u64>,
}

/// Witnesses of the most recent blocks a full node imported, built in the background from the
/// keys their validation recorded, so peers (tp2p) or an RPC can be served without executing a
/// block again. Off unless the node is started with it.
#[derive(Debug)]
pub struct WitnessCache {
    reads: Mutex<HashMap<B256, Reads>>,
    built: Mutex<Built>,
    ready: Condvar,
    jobs: Mutex<Option<mpsc::SyncSender<B256>>>,
    capacity: usize,
    /// Only blocks at most this far behind the wall clock are recorded and built (`None`: all).
    max_lag: Option<Duration>,
}

/// Built witnesses by block hash, oldest first.
#[derive(Debug, Default)]
struct Built {
    witnesses: HashMap<B256, (u64, Arc<ExecutionWitness>)>,
    order: VecDeque<B256>,
    listeners: Vec<mpsc::Sender<(B256, u64)>>,
}

/// Threads building witnesses at once.
const WITNESS_BUILDERS: usize = 4;
/// Recorded reads kept for blocks not built yet; more are dropped.
const MAX_PENDING_READS: usize = 256;

impl WitnessCache {
    /// A cache of the last `capacity` witnesses.
    pub fn new(capacity: usize) -> Self {
        Self {
            reads: Mutex::new(HashMap::new()),
            built: Mutex::new(Built::default()),
            ready: Condvar::new(),
            jobs: Mutex::new(None),
            capacity,
            max_lag: None,
        }
    }

    /// This cache recording and building only blocks at most `lag` behind the wall clock, so a
    /// node catching up (from its consensus node, whose head is each block it sends) spends
    /// nothing on witnesses of blocks nobody asks for; `debug_executionWitness` serves those by
    /// executing them again.
    pub fn live_only(mut self, lag: Duration) -> Self {
        self.max_lag = Some(lag);
        self
    }

    /// Whether a block with timestamp `timestamp` (unix seconds) gets its witness built.
    pub fn wants(&self, timestamp: u64) -> bool {
        self.max_lag.is_none_or(|lag| {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
            now.saturating_sub(timestamp) <= lag.as_secs()
        })
    }

    /// Keeps the reads block `hash`'s validation recorded, for its witness once it is stored.
    pub fn put_reads(&self, hash: B256, reads: Reads) {
        let mut pending = self.reads.lock().expect("witness reads");
        if pending.len() >= MAX_PENDING_READS {
            pending.clear();
        }
        pending.insert(hash, reads);
    }

    /// Queues block `hash` (stored valid) for its witness. Dropped when the builder is behind.
    pub fn stored(&self, hash: B256) {
        if let Some(jobs) = &*self.jobs.lock().expect("witness jobs") {
            let _ = jobs.try_send(hash);
        }
    }

    /// The witness of block `hash`, waiting up to `wait` for it to be built.
    pub fn get(&self, hash: &B256, wait: Duration) -> Option<Arc<ExecutionWitness>> {
        let built = self.built.lock().expect("witness cache");
        let (built, _) = self
            .ready
            .wait_timeout_while(built, wait, |built| !built.witnesses.contains_key(hash))
            .expect("witness cache");
        built.witnesses.get(hash).map(|(_, witness)| Arc::clone(witness))
    }

    /// A channel that receives `(hash, number)` of each witness once built.
    pub fn subscribe(&self) -> mpsc::Receiver<(B256, u64)> {
        let (sender, receiver) = mpsc::channel();
        self.built.lock().expect("witness cache").listeners.push(sender);
        receiver
    }

    fn insert(&self, hash: B256, number: u64, witness: ExecutionWitness) {
        let mut built = self.built.lock().expect("witness cache");
        built.witnesses.insert(hash, (number, Arc::new(witness)));
        built.order.push_back(hash);
        while built.order.len() > self.capacity {
            let oldest = built.order.pop_front().expect("over capacity");
            built.witnesses.remove(&oldest);
        }
        built.listeners.retain(|listener| listener.send((hash, number)).is_ok());
        self.ready.notify_all();
    }
}

impl Node {
    /// Starts the threads that build the witness of each block stored valid (no-op without a
    /// witness cache). Several build at once: a full mainnet block's witness takes one about a
    /// block time, and each build only reads the state.
    pub fn start_witness_builder(self: &Arc<Self>) -> Result<(), String> {
        let Some(cache) = &self.witness_cache else { return Ok(()) };
        let (sender, receiver) = mpsc::sync_channel::<B256>(64);
        *cache.jobs.lock().expect("witness jobs") = Some(sender);
        let receiver = Arc::new(Mutex::new(receiver));
        for _ in 0..WITNESS_BUILDERS {
            let (node, receiver) = (Arc::clone(self), Arc::clone(&receiver));
            std::thread::Builder::new()
                .name("witness-build".into())
                .spawn(Node::essential("witness-build", move || {
                    let cache = node.witness_cache.as_ref().expect("checked above");
                    loop {
                        let job = receiver.lock().expect("witness jobs").recv();
                        let Ok(hash) = job else { return };
                        node.build_into_cache(cache, hash);
                    }
                }))
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    fn build_into_cache(&self, cache: &WitnessCache, hash: B256) {
        let Some(reads) = cache.reads.lock().expect("witness reads").remove(&hash) else { return };
        let started = Instant::now();
        let Some((block, built)) = self.build_cached_witness(&hash, &reads, cache.capacity) else { return };
        match built {
            Ok(witness) => {
                if std::env::var_os("TIGER_VALIDATION_LOG").is_some() {
                    crate::Log::line(format!(
                        "tiger: built witness of block {} in {:.1}ms: {} nodes, {} codes, {} keys, {} bytes",
                        block.number(),
                        started.elapsed().as_secs_f64() * 1e3,
                        witness.state.len(),
                        witness.codes.len(),
                        witness.keys.len(),
                        witness.size()
                    ));
                }
                cache.insert(hash, block.number(), witness);
            }
            Err(error) => eprintln!("tiger: building the witness of block {} {hash}: {error}", block.number()),
        }
    }
}

impl Node {
    /// `debug_executionWitness` of `block`, with the mode parameter `mode`: the witness its import
    /// recorded, while it is one of the last `--rpc.witness-blocks` imported, otherwise built by
    /// executing it again ([`Node::historical_witness`]).
    pub fn execution_witness(&self, block: &StoredBlock, mode: Option<&serde_json::Value>) -> Result<ExecutionWitness, RpcError> {
        let mode = match mode.filter(|mode| !mode.is_null()) {
            Some(mode) => serde_json::from_value(mode.clone()).map_err(|error| RpcError::invalid_params(error.to_string()))?,
            None => WitnessMode::Legacy,
        };
        if mode != WitnessMode::Legacy {
            return Err(RpcError::invalid_params("tiger builds only the legacy execution witness".into()));
        }
        let head = self.chain.read().expect("chain lock").head().number();
        let building = |cache: &WitnessCache| {
            head.saturating_sub(block.number()) <= RPC_WITNESS_BUILDING && cache.wants(block.header.timestamp)
        };
        match self.witness_cache.as_ref().and_then(|cache| {
            cache.get(&block.hash, if building(cache) { RPC_WITNESS_WAIT } else { Duration::ZERO })
        }) {
            Some(witness) => Ok(ExecutionWitness::clone(&witness)),
            None => self.historical_witness(block),
        }
    }
}

impl Node {
    /// The witness of stored block `hash` from its recorded `reads`, holding the chain lock only
    /// to take the parent's state parts and the headers, so imports go on while it builds.
    /// `None` for a block no longer held or more than `capacity` blocks below the head (a
    /// backfill outran the builder; the cache would drop it before it is asked for).
    fn build_cached_witness(&self, hash: &B256, reads: &Reads, capacity: usize) -> Option<(Arc<StoredBlock>, Result<ExecutionWitness, String>)> {
        for _ in 0..3 {
            let (block, parts, headers) = {
                let chain = self.chain.read().expect("chain lock");
                let block = chain.block(hash)?;
                if chain.head().number().saturating_sub(block.number()) >= capacity as u64 {
                    return None;
                }
                let parent = chain.block(&block.header.parent_hash)?;
                (Arc::clone(&block), chain.state_parts(&parent), witness_headers(&chain, &parent, reads))
            };
            let parts = match parts {
                Ok(parts) => parts,
                Err(error) => return Some((block, Err(error))),
            };
            match parts.open() {
                Ok(Some(state)) => return Some((Arc::clone(&block), build_witness_with(&block, reads, &state, headers))),
                Ok(None) => {}
                Err(error) => return Some((block, Err(error))),
            }
        }
        None
    }
}

/// A witness as RLP: `[state, codes, headers]`, each a list of byte strings (tp2p carries no
/// key preimages).
pub fn encode_witness(witness: &ExecutionWitness) -> Vec<u8> {
    use alloy_rlp::Encodable;
    let lists = [&witness.state, &witness.codes, &witness.headers];
    let payload: usize = lists.iter().map(|list| list.length()).sum();
    let mut out = Vec::with_capacity(payload + 9);
    alloy_rlp::Header { list: true, payload_length: payload }.encode(&mut out);
    for list in lists {
        list.encode(&mut out);
    }
    out
}

/// Decodes [`encode_witness`]'s format, refusing trailing bytes.
pub fn decode_witness(mut bytes: &[u8]) -> Result<ExecutionWitness, String> {
    let header = alloy_rlp::Header::decode(&mut bytes).map_err(|error| error.to_string())?;
    if !header.list || header.payload_length != bytes.len() {
        return Err("witness is not one RLP list".into());
    }
    let mut list = || Vec::<Bytes>::decode(&mut bytes).map_err(|error| error.to_string());
    let witness = ExecutionWitness { state: list()?, codes: list()?, headers: list()?, keys: Vec::new() };
    if !bytes.is_empty() {
        return Err("trailing bytes after the witness".into());
    }
    Ok(witness)
}

/// The witness of `block`, which `reads` were recorded for, built over its parent's state.
pub fn build_witness(chain: &Chain, block: &StoredBlock, reads: &Reads) -> Result<ExecutionWitness, String> {
    let parent = chain
        .block(&block.header.parent_hash)
        .ok_or_else(|| format!("parent of block {} {} is not held", block.number(), block.hash))?;
    build_witness_with(block, reads, &chain.state_after(&parent)?, witness_headers(chain, &parent, reads))
}

/// The headers a witness carries: from the oldest block hash `reads` read up to `parent`, as
/// base-reth includes them, stopping at the first it does not hold (base-reth's header range
/// ends there, so a range starting below the first block has none). Cheap, so callers take them under the chain lock and build the rest
/// ([`build_witness_with`]) after releasing it.
pub fn witness_headers(chain: &Chain, parent: &StoredBlock, reads: &Reads) -> Vec<Bytes> {
    let hashes = chain.block_hashes(parent);
    let oldest = reads.block_numbers.first().copied().unwrap_or(parent.number()).min(parent.number());
    let mut headers = Vec::new();
    for number in oldest..=parent.number() {
        let Some(ancestor) = hashes.get(&number).and_then(|hash| chain.block(hash)) else { break };
        headers.push(Bytes::from(alloy_rlp::encode(&ancestor.header)));
    }
    headers
}

/// The witness of `block` with the proofs and code from `state`, which must be `block`'s parent
/// state, and `headers` from [`witness_headers`]. It needs no chain lock, which a build of up to
/// seconds must not hold. Deleted keys come from `block.changes`, so a block read back from disk
/// needs them set (from executing it again) for the collapse siblings.
pub fn build_witness_with(
    block: &StoredBlock,
    reads: &Reads,
    state: &dyn WitnessProofs,
    headers: Vec<Bytes>,
) -> Result<ExecutionWitness, String> {
    let mut keys: BTreeMap<Address, BTreeSet<U256>> = reads.accounts.iter().map(|a| (*a, BTreeSet::new())).collect();
    for (address, slots) in &reads.storage {
        keys.entry(*address).or_default().extend(slots.iter().copied());
    }
    // Accounts after the block, for the key preimages (`None` deleted).
    let mut after: HashMap<Address, bool> = HashMap::new();
    // Keys base-reth removes from the trie before its upserts: every account read or changed that
    // is absent or empty after the block, and every slot of a kept account that is zero after it
    // (read as zero or cleared), whether or not the key existed at the parent. The block's
    // in-memory changes give the values after it (absent for a block read back from disk, whose
    // witness then may lack collapse siblings of cleared keys).
    let mut deleted_accounts = Vec::new();
    let mut deleted_slots: BTreeMap<Address, Vec<U256>> = BTreeMap::new();
    let mut slots_after: HashMap<(Address, U256), U256> = HashMap::new();
    if let Some(changes) = &block.changes {
        for (address, account) in &changes.accounts {
            keys.entry(*address).or_default();
            after.insert(*address, account.is_some());
        }
        for (address, slot, value) in &changes.storage {
            keys.entry(*address).or_default().insert(*slot);
            slots_after.insert((*address, *slot), *value);
        }
    }

    let mut nodes = NodeSet::default();
    let mut account_proofs: BTreeMap<Address, Vec<Bytes>> = BTreeMap::new();
    let mut storage_proofs: BTreeMap<(Address, U256), Vec<Bytes>> = BTreeMap::new();
    let mut preimages = Vec::new();
    // Code hashes at the parent, of the accounts the block changed.
    let mut code_before: HashMap<Address, Option<B256>> = HashMap::new();
    // Accounts that exist and are not empty after the block (whose slots base-reth updates).
    let mut kept_accounts: BTreeSet<Address> = BTreeSet::new();
    // Code hashes of the accounts read, at the parent.
    let mut parent_codes: BTreeSet<B256> = BTreeSet::new();
    for (address, slots) in &keys {
        let slots: Vec<U256> = slots.iter().copied().collect();
        let proof = state.proof(*address, &slots)?;
        if after.contains_key(address) {
            code_before.insert(*address, proof.account.map(|account| account.bytecode_hash.unwrap_or(KECCAK256_EMPTY)));
        }
        if let Some(hash) = proof.account.as_ref().and_then(|account| account.bytecode_hash) {
            parent_codes.insert(hash);
        }
        // As base-reth: each account that exists after the block, then the slots read or written
        // of it (a new contract's writes load nothing, but base-reth's cache holds them).
        if after.get(address).copied().unwrap_or(proof.account.is_some()) {
            preimages.push(Bytes::copy_from_slice(address.as_slice()));
            for slot in &slots {
                preimages.push(Bytes::copy_from_slice(B256::from(*slot).as_slice()));
            }
        }
        let kept = after.get(address).copied().unwrap_or(proof.account.is_some());
        let empty_at_parent = proof.account.as_ref().is_none_or(|account| {
            account.nonce == 0 && account.balance.is_zero() && account.bytecode_hash.is_none()
        }) && proof.storage_root == alloy_trie::EMPTY_ROOT_HASH;
        if !kept || (!after.contains_key(address) && empty_at_parent) {
            deleted_accounts.push(*address);
        } else {
            kept_accounts.insert(*address);
            for (slot, storage) in slots.iter().zip(&proof.storage) {
                if slots_after.get(&(*address, *slot)).copied().unwrap_or(storage.value).is_zero() {
                    deleted_slots.entry(*address).or_default().push(*slot);
                }
            }
        }
        nodes.extend(&proof.proof);
        // As base-reth's legacy witness: the storage root node of every account read that exists
        // at the parent, the empty node (0x80) for an empty storage, even with no slot read.
        if proof.account.is_some() {
            if proof.storage_root == alloy_trie::EMPTY_ROOT_HASH {
                nodes.extend(&[Bytes::from_static(&[alloy_rlp::EMPTY_STRING_CODE])]);
            } else if slots.is_empty() {
                let root = state.proof(*address, &[U256::ZERO])?;
                let root = root.storage.first().and_then(|storage| storage.proof.first()).cloned();
                // base-reth's root node joins an extension with its branch and records both.
                if let Some(rlp) = &root
                    && let Ok(TrieNode::Extension(extension)) = TrieNode::decode(&mut &rlp[..])
                {
                    let proof = state.proof_hashed(keccak256(address), &[path_key(&extension.key)])?;
                    nodes.extend(proof.storage.first().map_or(&[][..], |storage| through(&storage.proof, &extension.key)));
                }
                nodes.extend(root.as_slice());
            }
        }
        for (slot, storage) in slots.iter().zip(&proof.storage) {
            nodes.extend(&storage.proof);
            storage_proofs.insert((*address, *slot), storage.proof.clone());
        }
        account_proofs.insert(*address, proof.proof);
    }

    // As base-reth: an updated key (every key read or written is one) absent at the parent whose
    // path leaves an extension makes base-reth reveal the extension's child node.
    let targets: Vec<(Nibbles, &[Bytes])> = account_proofs
        .iter()
        .map(|(address, proof)| (Nibbles::unpack(keccak256(address)), proof.as_slice()))
        .collect();
    for path in split_extensions(&targets) {
        nodes.extend(through(&state.proof_hashed(path_key(&path), &[])?.proof, &path));
    }
    for (address, slots) in keys.iter().filter(|(address, _)| kept_accounts.contains(*address)) {
        let targets: Vec<(Nibbles, &[Bytes])> = slots
            .iter()
            .map(|slot| (Nibbles::unpack(keccak256(B256::from(*slot))), storage_proofs[&(*address, *slot)].as_slice()))
            .collect();
        let children = split_extensions(&targets);
        if children.is_empty() {
            continue;
        }
        let keys: Vec<B256> = children.iter().map(path_key).collect();
        for (storage, path) in state.proof_hashed(keccak256(address), &keys)?.storage.iter().zip(&children) {
            nodes.extend(through(&storage.proof, path));
        }
    }

    // Account trie siblings of deleted accounts.
    let targets: Vec<(Nibbles, &[Bytes])> = deleted_accounts
        .iter()
        .map(|address| (Nibbles::unpack(keccak256(address)), account_proofs[address].as_slice()))
        .collect();
    let all: Vec<(Nibbles, &[Bytes])> = account_proofs
        .iter()
        .map(|(address, proof)| (Nibbles::unpack(keccak256(address)), proof.as_slice()))
        .collect();
    for path in collapse_siblings(&targets, &all) {
        let key = path_key(&path);
        let proof = state.proof_hashed(key, &[])?.proof;
        nodes.extend(&sibling_nodes(&proof, &key));
        if let Some(child) = extension_child(&proof, &key) {
            nodes.extend(through(&state.proof_hashed(path_key(&child), &[])?.proof, &child));
        }
    }
    // Storage trie siblings of zeroed slots, per account.
    for (address, slots) in &deleted_slots {
        let targets: Vec<(Nibbles, &[Bytes])> = slots
            .iter()
            .map(|slot| (Nibbles::unpack(keccak256(B256::from(*slot))), storage_proofs[&(*address, *slot)].as_slice()))
            .collect();
        let all: Vec<(Nibbles, &[Bytes])> = keys[address]
            .iter()
            .map(|slot| (Nibbles::unpack(keccak256(B256::from(*slot))), storage_proofs[&(*address, *slot)].as_slice()))
            .collect();
        let siblings = collapse_siblings(&targets, &all);
        if siblings.is_empty() {
            continue;
        }
        let keys: Vec<B256> = siblings.iter().map(path_key).collect();
        let mut children = Vec::new();
        for (storage, key) in state.proof_hashed(keccak256(address), &keys)?.storage.iter().zip(&keys) {
            nodes.extend(&sibling_nodes(&storage.proof, key));
            children.extend(extension_child(&storage.proof, key));
        }
        if children.is_empty() {
            continue;
        }
        let keys: Vec<B256> = children.iter().map(path_key).collect();
        for (storage, path) in state.proof_hashed(keccak256(address), &keys)?.storage.iter().zip(&children) {
            nodes.extend(through(&storage.proof, path));
        }
    }

    let mut codes = Vec::with_capacity(reads.codes.len());
    for hash in &reads.codes {
        if *hash != KECCAK256_EMPTY && *hash != B256::ZERO {
            codes.push(state.code(hash)?);
        }
    }
    // evm2 caches every code the block loads or sets, so a later load of another account holding
    // the same code reads nothing, where base-reth's stateless executor reads it from the witness
    // (a designator re-set to the one it had, the nonce manager's stub loaded by an earlier
    // transaction): include the code of every account read whose parent code the block cached.
    // This holds more codes than base-reth's witness when no later load needed one.
    for (hash, _) in block.changes.iter().flat_map(|changes| &changes.codes) {
        if parent_codes.contains(hash) && !reads.codes.contains(hash) {
            codes.push(state.code(hash)?);
        }
    }
    // As base-reth's legacy witness (its bundle's new contracts): the code an account ends the
    // block with when that differs from the code it started with, the empty code too (a new
    // account, a cleared delegation). Code set and replaced within the block is not included.
    let mut ended: BTreeSet<B256> = BTreeSet::new();
    for (address, account) in block.changes.iter().flat_map(|changes| &changes.accounts) {
        let Some(account) = account else { continue };
        let hash = account.code_hash;
        let changed = code_before.get(address).copied().flatten() != Some(hash);
        if changed && !reads.codes.contains(&hash) && !parent_codes.contains(&hash) && ended.insert(hash) {
            if hash == KECCAK256_EMPTY {
                codes.push(Bytes::new());
            } else if let Some((_, code)) = block.changes.iter().flat_map(|changes| &changes.codes).find(|(code_hash, _)| *code_hash == hash) {
                codes.push(code.clone());
            }
        }
    }

    Ok(ExecutionWitness { state: nodes.into_vec(), codes, keys: preimages, headers })
}

/// Trie nodes, each once, in first-seen order.
#[derive(Default)]
struct NodeSet {
    seen: std::collections::HashSet<B256>,
    nodes: Vec<Bytes>,
}

impl NodeSet {
    fn extend(&mut self, nodes: &[Bytes]) {
        for node in nodes {
            if self.seen.insert(keccak256(node)) {
                self.nodes.push(node.clone());
            }
        }
    }

    fn into_vec(self) -> Vec<Bytes> {
        self.nodes
    }
}

/// The hashed key whose path starts with `path` and continues with zeros.
fn path_key(path: &Nibbles) -> B256 {
    let mut nibbles = [0u8; 64];
    for (i, nibble) in path.to_vec().into_iter().enumerate().take(64) {
        nibbles[i] = nibble;
    }
    let mut key = [0u8; 32];
    for (i, byte) in key.iter_mut().enumerate() {
        *byte = (nibbles[2 * i] << 4) | nibbles[2 * i + 1];
    }
    B256::from(key)
}

/// The nodes of `proof` (root first) down to and including the node at `path`: a proof of
/// [`path_key`] continues below it to whatever key it reaches, which neither the root nor
/// base-reth's witness needs.
fn through<'p>(proof: &'p [Bytes], path: &Nibbles) -> &'p [Bytes] {
    let mut depth = 0;
    for (index, rlp) in proof.iter().enumerate() {
        if depth >= path.len() {
            return &proof[..=index];
        }
        match TrieNode::decode(&mut &rlp[..]) {
            Ok(TrieNode::Branch(_)) => depth += 1,
            Ok(TrieNode::Extension(extension)) => depth += extension.key.len(),
            _ => return &proof[..=index],
        }
    }
    proof
}

/// The paths of the extension children that updating `targets` reveals. Each target is a hashed
/// key's path with its parent-state proof (root first); a proof that ends at an extension the
/// path leaves is an absent key, and base-reth's sparse trie reveals the extension's child for
/// any update there (an insert splits it; a removal or a rewrite of the same absent value still
/// seeks into it). Present keys and other absent keys (ending at an empty branch slot or another
/// leaf) give nothing.
fn split_extensions(targets: &[(Nibbles, &[Bytes])]) -> Vec<Nibbles> {
    let mut out = Vec::new();
    for (target, proof) in targets {
        let mut depth = 0;
        for rlp in *proof {
            let Ok(node) = TrieNode::decode(&mut &rlp[..]) else { break };
            match node {
                TrieNode::Branch(_) if depth < target.len() => depth += 1,
                TrieNode::Extension(extension) if target.slice(depth..).starts_with(&extension.key) => {
                    depth += extension.key.len();
                }
                TrieNode::Extension(extension) => {
                    let mut child = target.slice(..depth).to_vec();
                    child.extend(extension.key.to_vec());
                    out.push(Nibbles::from_nibbles(child));
                    break;
                }
                _ => break,
            }
        }
    }
    out
}

/// The paths of the children that deleting `targets` may collapse a branch into, as base-reth's
/// legacy witness reveals them when it applies a trie's removals (keys whose value ends zero,
/// absent keys too) before its upserts. Each target is a hashed key's path with its parent-state
/// proof (root first); `all` is every key of the trie with its proof, the nodes base-reth's
/// sparse trie starts from.
///
/// A present target removes the leaf its path ends at: for every branch that loses children so,
/// if at most one child is left, every other child's path is returned, since the post-state root
/// merges the branch into that child. Beyond that, base-reth's sparse trie roots subtries at the
/// nodes two nibbles deep and, before it applies a group of removals to one, reveals the parent
/// branch's other child when the group could empty it (see [`subtrie_siblings`]).
fn collapse_siblings(targets: &[(Nibbles, &[Bytes])], all: &[(Nibbles, &[Bytes])]) -> Vec<Nibbles> {
    // Branch path -> (children present, children whose leaf a target removes).
    let mut branches: BTreeMap<Vec<u8>, (u16, u16)> = BTreeMap::new();
    // Every branch passed: its mask, and the branch above it with the child taken there.
    let mut masks: BTreeMap<Vec<u8>, u16> = BTreeMap::new();
    let mut parents: BTreeMap<Vec<u8>, (Vec<u8>, u8)> = BTreeMap::new();
    for (target, proof) in targets {
        let mut depth = 0;
        // The last branch passed (its path and mask) and the child the target took from it.
        let mut last: Option<(usize, u16)> = None;
        for rlp in *proof {
            let Ok(node) = TrieNode::decode(&mut &rlp[..]) else { break };
            match node {
                TrieNode::Leaf(leaf) => {
                    if let Some((at, mask)) = last.take()
                        && target.slice(depth..) == leaf.key
                    {
                        let entry = branches.entry(target.slice(..at).to_vec()).or_insert((mask, 0));
                        entry.1 |= 1 << target.get_unchecked(at);
                    }
                    break;
                }
                TrieNode::Branch(branch) if depth < target.len() => {
                    masks.insert(target.slice(..depth).to_vec(), branch.state_mask.get());
                    if let Some((at, _)) = last {
                        parents.insert(target.slice(..depth).to_vec(), (target.slice(..at).to_vec(), target.get_unchecked(at)));
                    }
                    last = Some((depth, branch.state_mask.get()));
                    depth += 1;
                    // An embedded child (no node of its own follows) is a short leaf.
                    if branch.state_mask.is_bit_set(target.get_unchecked(depth - 1))
                        && rlp == proof.last().expect("the proof holds this node")
                    {
                        let entry = branches.entry(target.slice(..depth - 1).to_vec()).or_insert((branch.state_mask.get(), 0));
                        entry.1 |= 1 << target.get_unchecked(depth - 1);
                    }
                }
                TrieNode::Extension(extension) if target.slice(depth..).starts_with(&extension.key) => {
                    depth += extension.key.len();
                }
                _ => break,
            }
        }
    }
    // A branch whose every child goes takes its own place in the branch above (through any
    // extension): deepest first, so emptied subtrees of several deleted keys count too.
    let mut emptied: BTreeSet<Vec<u8>> = BTreeSet::new();
    let mut deepest_first: Vec<Vec<u8>> = masks.keys().cloned().collect();
    deepest_first.sort_by_key(|path| std::cmp::Reverse(path.len()));
    for path in deepest_first {
        let (present, deleted) = branches.get(&path).copied().unwrap_or((masks[&path], 0));
        if present & !deleted != 0 {
            continue;
        }
        if let Some((parent, nibble)) = parents.get(&path) {
            branches.entry(parent.clone()).or_insert((masks[parent], 0)).1 |= 1 << nibble;
            let mut child = parent.clone();
            child.push(*nibble);
            emptied.insert(child);
        }
    }
    let mut out = subtrie_siblings(targets, all, &emptied);
    // base-reth's sparse trie asks for a proof of a collapse sibling only when it is blinded:
    // one the proof of a key in `all` holds is revealed, and its zero-padded proof not recorded.
    let mut revealed: BTreeSet<Vec<u8>> = BTreeSet::new();
    for (path, proof) in all {
        let mut depth = 0;
        for pair in proof.windows(2) {
            match TrieNode::decode(&mut &pair[0][..]) {
                Ok(TrieNode::Branch(_)) => depth += 1,
                Ok(TrieNode::Extension(extension)) => depth += extension.key.len(),
                _ => break,
            }
            if depth > path.len() {
                break;
            }
            revealed.insert(path.slice(..depth).to_vec());
        }
    }
    for (path, (present, deleted)) in branches {
        let left = present & !deleted;
        if left.count_ones() > 1 {
            continue;
        }
        for nibble in 0..16u8 {
            if left & (1 << nibble) != 0 {
                let mut child = path.clone();
                child.push(nibble);
                if !revealed.contains(&child) {
                    out.push(Nibbles::from_nibbles(child));
                }
            }
        }
    }
    out
}

/// The nodes base-reth records revealing a collapse sibling: its proof target is the sibling's
/// path padded with zeros ([`path_key`]), so the proof `proof` of that key goes on below the
/// sibling to where the key ends (a branch sibling's child 0, and so on, down to a leaf), and an
/// embedded node the key ends at is recorded on its own.
fn sibling_nodes(proof: &[Bytes], key: &B256) -> Vec<Bytes> {
    let mut nodes = proof.to_vec();
    let Some(TrieNode::Branch(branch)) = proof.last().and_then(|rlp| TrieNode::decode(&mut &rlp[..]).ok()) else {
        return nodes;
    };
    let target = Nibbles::unpack(key);
    let depth = proof_depth(&proof[..proof.len() - 1], &target);
    let nibble = target.get_unchecked(depth);
    let mask = branch.state_mask.get();
    let index = (mask & ((1u16 << nibble) - 1)).count_ones() as usize;
    if mask & (1 << nibble) != 0
        && let Some(child) = branch.stack.get(index)
        && child.as_hash().is_none()
    {
        nodes.push(Bytes::copy_from_slice(child));
    }
    nodes
}

/// The depth below the root that `proof` (root first) leads along `target` to.
fn proof_depth(proof: &[Bytes], target: &Nibbles) -> usize {
    let mut depth = 0;
    for rlp in proof {
        match TrieNode::decode(&mut &rlp[..]) {
            Ok(TrieNode::Branch(_)) => depth += 1,
            Ok(TrieNode::Extension(extension)) => depth += extension.key.len(),
            _ => break,
        }
    }
    depth.min(target.len().saturating_sub(1))
}

/// The path of the branch below the extension `proof` of `key` ends at, when `key` leaves it:
/// base-reth's proof node for an extension joins it with its branch, so revealing a collapse
/// sibling that is (or leads through zeros to) such an extension records both.
fn extension_child(proof: &[Bytes], key: &B256) -> Option<Nibbles> {
    let target = Nibbles::unpack(key);
    let TrieNode::Extension(extension) = TrieNode::decode(&mut &proof.last()?[..]).ok()? else { return None };
    extension.child.as_hash()?;
    let depth = proof_depth(&proof[..proof.len() - 1], &target);
    if target.slice(depth..).starts_with(&extension.key) {
        return None;
    }
    let mut child = target.slice(..depth).to_vec();
    child.extend(extension.key.to_vec());
    Some(Nibbles::from_nibbles(child))
}

/// Path length of base-reth's sparse-trie subtrie roots (its `UPPER_TRIE_MAX_DEPTH`).
const UPPER_TRIE_DEPTH: usize = 2;

/// Where a path goes under a root branch and a branch one nibble deep: its two nibbles, the
/// depth-one branch's mask, and the node two nibbles deep, `None` for an empty slot, else whether
/// it is a leaf the path ends at with its encoding (empty for a child embedded in the branch).
type SubtriePath = (u8, u8, u16, Option<(bool, Bytes)>);

fn subtrie_path(path: &Nibbles, proof: &[Bytes]) -> Option<SubtriePath> {
    if path.len() < UPPER_TRIE_DEPTH {
        return None;
    }
    let Ok(TrieNode::Branch(_)) = TrieNode::decode(&mut &proof.first()?[..]) else { return None };
    let Ok(TrieNode::Branch(branch)) = TrieNode::decode(&mut &proof.get(1)?[..]) else { return None };
    let (first, second) = (path.get_unchecked(0), path.get_unchecked(1));
    let mask = branch.state_mask.get();
    if mask & (1 << second) == 0 {
        return Some((first, second, mask, None));
    }
    let Some(rlp) = proof.get(2) else { return Some((first, second, mask, Some((true, Bytes::new())))) };
    let leaf = matches!(TrieNode::decode(&mut &rlp[..]), Ok(TrieNode::Leaf(leaf)) if path.slice(UPPER_TRIE_DEPTH..) == leaf.key);
    Some((first, second, mask, Some((leaf, rlp.clone()))))
}

/// The siblings base-reth's sparse trie reveals for removals at its subtries (the nodes at
/// [`UPPER_TRIE_DEPTH`] under a root branch and a branch one nibble deep), replaying its
/// `update_leaves` over the targets in key order. The removals reaching one subtrie form a group.
/// Before applying a group, base-reth requests the parent branch's other child when the group has
/// at least as many removals as the subtrie has revealed leaves, the parent has exactly two
/// children and the other is blinded (`check_subtrie_collapse_needs_proof`), and retries the
/// group once the proof arrives. Applying a group that removes the subtrie's root leaf, or every
/// key under it (`emptied`), removes the parent's child, so a later group can see two children
/// where the parent state had three.
fn subtrie_siblings(targets: &[(Nibbles, &[Bytes])], all: &[(Nibbles, &[Bytes])], emptied: &BTreeSet<Vec<u8>>) -> Vec<Nibbles> {
    // Per subtrie: the revealed leaves (their encodings). Per depth-one branch: its mask.
    let mut leaves: BTreeMap<(u8, u8), BTreeSet<Bytes>> = BTreeMap::new();
    let mut masks: BTreeMap<u8, u16> = BTreeMap::new();
    for (path, proof) in all {
        let Some((first, second, mask, node)) = subtrie_path(path, proof) else { continue };
        masks.insert(first, mask);
        if node.is_none() {
            continue;
        }
        let set = leaves.entry((first, second)).or_default();
        match proof.last().map(|rlp| (TrieNode::decode(&mut &rlp[..]), rlp)) {
            Some((Ok(TrieNode::Leaf(_)), rlp)) if proof.len() > UPPER_TRIE_DEPTH => {
                set.insert(rlp.clone());
            }
            _ if proof.len() == UPPER_TRIE_DEPTH => {
                set.insert(Bytes::new());
            }
            _ => {}
        }
    }
    // Removal groups in key order: (subtrie, removals, whether one removes the root leaf).
    let mut sorted: Vec<&(Nibbles, &[Bytes])> = targets.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut pending: Vec<((u8, u8), usize, bool)> = Vec::new();
    for (path, proof) in sorted {
        let Some((first, second, _, Some((root_leaf, _)))) = subtrie_path(path, proof) else { continue };
        let root_leaf = root_leaf || emptied.contains(&vec![first, second]);
        match pending.last_mut() {
            Some((subtrie, count, removes)) if *subtrie == (first, second) => {
                *count += 1;
                *removes |= root_leaf;
            }
            _ => pending.push(((first, second), 1, root_leaf)),
        }
    }
    let mut out = Vec::new();
    // A retried group finds its sibling revealed, so two rounds settle every group.
    for _ in 0..2 {
        let mut deferred = Vec::new();
        for ((first, second), count, removes_root) in pending {
            let mask = masks.get_mut(&first).expect("every target is among `all`");
            if *mask & (1 << second) == 0 {
                continue;
            }
            let held = leaves.get(&(first, second)).map_or(0, BTreeSet::len);
            if count >= held && mask.count_ones() == 2 {
                let sibling = (0..16u8).find(|nibble| *nibble != second && *mask & (1 << nibble) != 0).expect("two children");
                if !leaves.contains_key(&(first, sibling)) {
                    leaves.insert((first, sibling), BTreeSet::new());
                    out.push(Nibbles::from_nibbles([first, sibling]));
                    deferred.push(((first, second), count, removes_root));
                    continue;
                }
            }
            if removes_root {
                *mask &= !(1 << second);
            }
        }
        pending = deferred;
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use alloy_consensus::Header;
    use alloy_eips::eip2718::Encodable2718;
    use alloy_primitives::{Address, B256, Bytes, TxKind, U256, hex, keccak256};
    use base_common_consensus::{BaseTxEnvelope, TxDeposit};
    use serde_json::json;

    use super::build_witness;
    use crate::{BlockExecution, ExecutionWitness, Node, StoredBlock, rpc::test_utils::node_with};

    /// Clears storage slot 1 of itself.
    const CLEARER: &str = "0x00000000000000000000000000000000000000c0";
    /// An empty account, deleted when a call touches it (EIP-161).
    const EMPTY: &str = "0x00000000000000000000000000000000000000ee";

    fn call(to: Address, nonce: u8) -> Bytes {
        call_with_value(to, nonce, 0)
    }

    /// A deposit calling `to` with `value` wei, which it mints.
    fn call_with_value(to: Address, nonce: u8, value: u128) -> Bytes {
        let tx = TxDeposit {
            source_hash: B256::with_last_byte(nonce),
            from: Address::with_last_byte(0x10),
            to: TxKind::Call(to),
            mint: value,
            value: U256::from(value),
            gas_limit: 200_000,
            is_system_transaction: false,
            input: Bytes::new(),
        };
        BaseTxEnvelope::Deposit(alloy_consensus::Sealed::new(tx)).encoded_2718().into()
    }

    /// Builds and stores a child of the genesis block with `transactions`, then validates it
    /// again over a recording state, returning the stored block and the reads.
    fn block_with_reads(node: &Node, transactions: &[Bytes]) -> (Arc<StoredBlock>, crate::Reads) {
        let mut chain = node.chain.write().unwrap();
        let parent = chain.head();
        let header = Header {
            parent_hash: parent.hash,
            number: parent.number() + 1,
            timestamp: parent.header.timestamp + 2,
            gas_limit: parent.header.gas_limit,
            base_fee_per_gas: parent.header.base_fee_per_gas,
            beneficiary: parent.header.beneficiary,
            parent_beacon_block_root: Some(B256::ZERO),
            ..Header::default()
        };
        let state = chain.state_after(&parent).unwrap();
        let built = BlockExecution { chain: &node.spec }
            .build(&BlockExecution::env(&header), jovian_extra_data(), Some(0), transactions, false, &state)
            .unwrap();
        drop(state);
        let executed = built.executed.expect("the block builds");
        let hash = executed.header.hash_slow();
        let header = executed.header.clone();
        chain.insert(hash, &executed, None).unwrap();
        let state = chain.state_after(&parent).unwrap().recording();
        let validated = BlockExecution { chain: &node.spec }.validate(&header, transactions, &parent.header, &state).unwrap();
        assert!(validated.invalid.is_none(), "{:?}", validated.invalid);
        let reads = state.take_reads();
        drop(state);
        (chain.block(&hash).unwrap(), reads)
    }

    /// Jovian extra data: version 1, denominator 50, elasticity 6, minimum base fee 0.
    fn jovian_extra_data() -> Bytes {
        let mut extra = vec![1, 0, 0, 0, 50, 0, 0, 0, 6];
        extra.extend_from_slice(&[0; 8]);
        extra.into()
    }

    fn verify(node: &Node, block: &StoredBlock, witness: ExecutionWitness, transactions: &[Bytes]) -> Result<(), String> {
        let chain = node.chain.read().unwrap();
        let parent = chain.block(&block.header.parent_hash).unwrap();
        node.validate_with_witness(&chain, witness, &block.header, block.hash, transactions, &parent)
            .map(|(validated, _)| assert!(validated.invalid.is_none()))
            .map_err(|error| error.message)
    }

    /// A witness built from recorded reads lets the stateless path validate a block that clears
    /// one of two storage slots (the storage root collapses into the other slot's leaf, which no
    /// read loads) and deletes an empty account; without the collapse siblings it does not.
    #[test]
    fn built_witness_validates_a_block_with_deletions() {
        let node = node_with(
            0,
            json!({ "extraData": "0x0100000032000000060000000000000000", "alloc": {
                CLEARER: { "balance": "0x0", "code": "0x6000600155", "storage": {
                    "0x0000000000000000000000000000000000000000000000000000000000000001": "0x01",
                    "0x0000000000000000000000000000000000000000000000000000000000000002": "0x02"
                } },
                EMPTY: { "balance": "0x0" }
            } }),
        );
        let transactions = [call(CLEARER.parse().unwrap(), 1), call(EMPTY.parse().unwrap(), 2)];
        let (block, reads) = block_with_reads(&node, &transactions);
        let changes = block.changes.as_ref().expect("in-memory block keeps its changes");
        assert!(changes.storage.iter().any(|(_, slot, value)| *slot == U256::from(1) && value.is_zero()));
        assert!(!reads.storage[&CLEARER.parse::<Address>().unwrap()].contains(&U256::from(2)), "slot 2 is never read");

        let witness = {
            let chain = node.chain.read().unwrap();
            build_witness(&chain, &block, &reads).unwrap()
        };
        assert!(!witness.headers.is_empty(), "the parent header is included");
        let encoded = super::encode_witness(&witness);
        assert_eq!(super::encode_witness(&super::decode_witness(&encoded).unwrap()), encoded);
        verify(&node, &block, witness, &transactions).expect("the built witness verifies");

        // Without the deletion info (no collapse siblings) the witness is incomplete.
        let mut bare = (*block).clone();
        bare.changes = None;
        let bare_witness = {
            let chain = node.chain.read().unwrap();
            build_witness(&chain, &bare, &reads).unwrap()
        };
        let error = verify(&node, &block, bare_witness, &transactions).expect_err("siblings are needed");
        assert!(error.contains("incomplete"), "{error}");
    }

    /// evm2 serves a slot of an account deleted earlier in the block as zero without reading the
    /// state, yet base-reth's witness names it. The factory CREATE2s a child whose constructor
    /// self-destructs when sent nothing (deleting it) and otherwise deploys SLOAD(7); the third
    /// deposit calls the redeployed child, whose slot 7 the block deleted.
    #[test]
    fn reads_name_slots_of_an_account_the_block_deleted() {
        // CALLVALUE, JUMPI to 6, else SELFDESTRUCT(0); 6: return runtime SLOAD(7) POP STOP.
        let init = hex!("346006575fff5b6460075450005f526005601bf3");
        // CREATE2(value: CALLVALUE, init, salt 0).
        let mut factory_code = vec![0x73];
        factory_code.extend_from_slice(&init);
        factory_code.extend_from_slice(&hex!("5f525f6014600c34f500"));
        let factory = Address::with_last_byte(0xfa);
        let child = factory.create2(B256::ZERO, keccak256(init));
        let node = node_with(
            0,
            json!({ "extraData": "0x0100000032000000060000000000000000", "alloc": {
                factory.to_string(): { "balance": "0x0", "code": Bytes::from(factory_code) }
            } }),
        );
        let transactions = [call(factory, 1), call_with_value(factory, 2, 1), call(child, 3)];
        let (block, reads) = block_with_reads(&node, &transactions);
        assert!(reads.storage.get(&child).is_some_and(|slots| slots.contains(&U256::from(7))), "{reads:?}");
        let witness = {
            let chain = node.chain.read().unwrap();
            build_witness(&chain, &block, &reads).unwrap()
        };
        verify(&node, &block, witness, &transactions).expect("the witness verifies");
    }

    /// A constructor's read of its own storage loads nothing, for base-reth as for evm2, whether
    /// its creation succeeds or reverts: the reverted creation keeps the slot in the
    /// transaction's loaded state, which names no slot of an account the block never wiped.
    #[test]
    fn reads_name_no_slot_a_reverted_constructor_read() {
        let node = node_with(0, json!({ "extraData": "0x0100000032000000060000000000000000" }));
        let tx = TxDeposit {
            source_hash: B256::with_last_byte(1),
            from: Address::with_last_byte(0x10),
            to: TxKind::Create,
            mint: 0,
            value: U256::ZERO,
            gas_limit: 200_000,
            is_system_transaction: false,
            // SLOAD(5), INVALID.
            input: Bytes::from_static(&hex!("600554fe")),
        };
        let create: Bytes = BaseTxEnvelope::Deposit(alloy_consensus::Sealed::new(tx)).encoded_2718().into();
        let (_, reads) = block_with_reads(&node, &[create]);
        assert!(reads.storage.values().all(|slots| !slots.contains(&U256::from(5))), "{reads:?}");
    }

    /// A slot read as zero is a removal for base-reth's witness, which reveals the sibling of the
    /// leaf the slot's path ends at as if that leaf went: slot 0x18 (hashed b13…) ends at slot 1's
    /// leaf (b10…) in a branch whose other child is slot 0x0e's leaf (bb7…), which no read loads.
    /// The deposit's sender is delegated: base-reth loads a sender with its code, so the
    /// designator is in the witness although the deposit never runs it.
    #[test]
    fn built_witness_reveals_the_sibling_of_the_leaf_a_zero_read_ends_at() {
        const DESIGNATOR: &str = "0xef010000000000000000000000000000000000000000c1";
        let reader: Address = "0x00000000000000000000000000000000000000c1".parse().unwrap();
        let node = node_with(
            0,
            json!({ "extraData": "0x0100000032000000060000000000000000", "alloc": {
                // SLOAD(0x18), POP, STOP.
                "0x00000000000000000000000000000000000000c1": { "balance": "0x0", "code": "0x6018545000", "storage": {
                    "0x0000000000000000000000000000000000000000000000000000000000000001": "0x01",
                    "0x0000000000000000000000000000000000000000000000000000000000000002": "0x02",
                    "0x000000000000000000000000000000000000000000000000000000000000000e": "0x0e"
                } },
                "0x0000000000000000000000000000000000000010": { "balance": "0x0", "code": DESIGNATOR }
            } }),
        );
        let transactions = [call(reader, 1)];
        let (block, reads) = block_with_reads(&node, &transactions);
        assert!(reads.storage[&reader].contains(&U256::from(0x18)));
        let (witness, sibling) = {
            let chain = node.chain.read().unwrap();
            let parent = chain.block(&block.header.parent_hash).unwrap();
            let proof = chain.state_after(&parent).unwrap().proof(reader, &[U256::from(0x0e)]).unwrap();
            (build_witness(&chain, &block, &reads).unwrap(), proof.storage[0].proof.last().unwrap().clone())
        };
        assert!(witness.state.contains(&sibling), "slot 0x0e's leaf");
        assert!(witness.codes.contains(&DESIGNATOR.parse::<Bytes>().unwrap()), "the sender's designator");
        verify(&node, &block, witness, &transactions).expect("the witness verifies");

        // A deposit that fails before execution (a system transaction, rejected since Regolith)
        // loads its sender without code, as base-reth's failed-deposit path does.
        let system = TxDeposit {
            source_hash: B256::with_last_byte(2),
            from: Address::with_last_byte(0x10),
            to: TxKind::Call(reader),
            mint: 0,
            value: U256::ZERO,
            gas_limit: 200_000,
            is_system_transaction: true,
            input: Bytes::new(),
        };
        let transactions = [BaseTxEnvelope::Deposit(alloy_consensus::Sealed::new(system)).encoded_2718().into()];
        let (block, reads) = block_with_reads(&node, &transactions);
        let witness = {
            let chain = node.chain.read().unwrap();
            build_witness(&chain, &block, &reads).unwrap()
        };
        assert!(!witness.codes.contains(&DESIGNATOR.parse::<Bytes>().unwrap()), "no designator for a failed deposit");
        verify(&node, &block, witness, &transactions).expect("the failed deposit's witness verifies");
    }

    /// base-reth applies a storage trie's removals in key order over subtries rooted two nibbles
    /// deep. Clearing slot 197 (bac…) empties subtrie `ba`, which leaves branch `b` with children
    /// `bb` and `bd`; the absent read of slot 5628 (bd1…) then reaches subtrie `bd`, whose leaves
    /// are all blinded, so base-reth reveals `bb`'s leaf (slot 14) although no branch collapses.
    /// In a branch of four leaves, absent reads diverging at three of them (slots 50, 522 and 584
    /// at leaves 11…, 1d… and 1e…) remove nothing, so the fourth (slot 72, 15…) stays out.
    #[test]
    fn built_witness_replays_base_reths_subtrie_removals_in_key_order() {
        let contract: Address = "0x00000000000000000000000000000000000000c2".parse().unwrap();
        let slot = |n: u64| format!("0x{n:064x}");
        let leaf = |node: &Node, block: &StoredBlock, n: u64| {
            let chain = node.chain.read().unwrap();
            let parent = chain.block(&block.header.parent_hash).unwrap();
            let proof = chain.state_after(&parent).unwrap().proof(contract, &[U256::from(n)]).unwrap();
            proof.storage[0].proof.last().unwrap().clone()
        };
        let run = |code: &str, slots: &[u64]| {
            let storage: serde_json::Map<String, serde_json::Value> = slots.iter().map(|n| (slot(*n), json!("0x01"))).collect();
            let node = node_with(
                0,
                json!({ "extraData": "0x0100000032000000060000000000000000", "alloc": {
                    contract.to_string(): { "balance": "0x0", "code": code, "storage": storage }
                } }),
            );
            let transactions = [call(contract, 1)];
            let (block, reads) = block_with_reads(&node, &transactions);
            let witness = {
                let chain = node.chain.read().unwrap();
                build_witness(&chain, &block, &reads).unwrap()
            };
            (node, block, witness, transactions)
        };

        // SSTORE(197, 0), SLOAD(5628), POP, STOP.
        let (node, block, witness, transactions) = run("0x60006100c5556115fc545000", &[5, 14, 197, 305, 400]);
        assert!(witness.state.contains(&leaf(&node, &block, 14)), "bb's leaf");
        assert!(!witness.state.contains(&leaf(&node, &block, 305)), "bd's leaves stay blinded");
        verify(&node, &block, witness, &transactions).expect("the witness verifies");

        // SLOAD(50), SLOAD(522), SLOAD(584), each popped, STOP.
        let (node, block, witness, transactions) = run("0x603254506102 0a54506102485450 00".replace(' ', "").as_str(), &[5, 43, 72, 433, 513]);
        assert!(witness.state.contains(&leaf(&node, &block, 43)), "11's leaf, where slot 50 ends");
        assert!(!witness.state.contains(&leaf(&node, &block, 72)), "15's leaf");
        verify(&node, &block, witness, &transactions).expect("the witness verifies");
    }

    /// An account called without a storage access still has its storage root node in base-reth's
    /// witness; when the root is an extension (slots 43 and 72 hash to 11… and 15…), base-reth's
    /// root node joins it with the branch below, so the witness holds that branch too.
    #[test]
    fn built_witness_holds_the_branch_under_an_extension_storage_root() {
        let contract: Address = "0x00000000000000000000000000000000000000c3".parse().unwrap();
        let node = node_with(
            0,
            json!({ "extraData": "0x0100000032000000060000000000000000", "alloc": {
                contract.to_string(): { "balance": "0x0", "code": "0x00", "storage": {
                    format!("0x{:064x}", 43): "0x01",
                    format!("0x{:064x}", 72): "0x01"
                } }
            } }),
        );
        let transactions = [call(contract, 1)];
        let (block, reads) = block_with_reads(&node, &transactions);
        let (witness, proof) = {
            let chain = node.chain.read().unwrap();
            let parent = chain.block(&block.header.parent_hash).unwrap();
            let proof = chain.state_after(&parent).unwrap().proof(contract, &[U256::from(43)]).unwrap();
            (build_witness(&chain, &block, &reads).unwrap(), proof.storage[0].proof.clone())
        };
        assert_eq!(proof.len(), 3, "an extension, a branch and slot 43's leaf");
        assert!(witness.state.contains(&proof[0]) && witness.state.contains(&proof[1]), "the extension and its branch");
        assert!(!witness.state.contains(&proof[2]), "no leaf");
        verify(&node, &block, witness, &transactions).expect("the witness verifies");
    }

    /// Clearing slot 7 (a6…) leaves the storage root branch only its `b` child, an extension
    /// (slots 218 and 321 share b3…): the root collapses into it, and base-reth's proof of that
    /// sibling records the extension with the branch below it.
    #[test]
    fn built_witness_holds_the_branch_under_an_extension_collapse_sibling() {
        let contract: Address = "0x00000000000000000000000000000000000000c4".parse().unwrap();
        let node = node_with(
            0,
            json!({ "extraData": "0x0100000032000000060000000000000000", "alloc": {
                contract.to_string(): { "balance": "0x0", "code": "0x600060075500", "storage": {
                    format!("0x{:064x}", 7): "0x01",
                    format!("0x{:064x}", 218): "0x01",
                    format!("0x{:064x}", 321): "0x01"
                } }
            } }),
        );
        let transactions = [call(contract, 1)];
        let (block, reads) = block_with_reads(&node, &transactions);
        let (witness, proof) = {
            let chain = node.chain.read().unwrap();
            let parent = chain.block(&block.header.parent_hash).unwrap();
            let proof = chain.state_after(&parent).unwrap().proof(contract, &[U256::from(218)]).unwrap();
            (build_witness(&chain, &block, &reads).unwrap(), proof.storage[0].proof.clone())
        };
        assert_eq!(proof.len(), 4, "the root branch, the extension, its branch and slot 218's leaf");
        assert!(witness.state.contains(&proof[1]) && witness.state.contains(&proof[2]), "the extension and its branch");
        assert!(!witness.state.contains(&proof[3]), "no leaf below");
        verify(&node, &block, witness, &transactions).expect("the witness verifies");
    }

    /// Collapses into a sibling that is not a leaf: clearing slot 7 (a6…) leaves the storage
    /// root branch its `b` child, a branch (slots 338 at b0… and 118 at b5…), and base-reth's
    /// proof of the sibling's zero-padded path goes on to child 0's leaf. Clearing slots 7 and
    /// 113 (a6… and a1…) empties the root's `a` child, a branch, so the root collapses into its
    /// `c` child, slot 3's leaf, which the post-state root needs.
    #[test]
    fn built_witness_reveals_the_collapse_sibling_as_base_reth_proves_it() {
        let contract: Address = "0x00000000000000000000000000000000000000c5".parse().unwrap();
        let run = |code: &str, slots: &[u64]| {
            let storage: serde_json::Map<String, serde_json::Value> =
                slots.iter().map(|n| (format!("0x{n:064x}"), json!("0x01"))).collect();
            let node = node_with(
                0,
                json!({ "extraData": "0x0100000032000000060000000000000000", "alloc": {
                    contract.to_string(): { "balance": "0x0", "code": code, "storage": storage }
                } }),
            );
            let transactions = [call(contract, 1)];
            let (block, reads) = block_with_reads(&node, &transactions);
            let (witness, leaves) = {
                let chain = node.chain.read().unwrap();
                let parent = chain.block(&block.header.parent_hash).unwrap();
                let state = chain.state_after(&parent).unwrap();
                let leaf = |n: u64| state.proof(contract, &[U256::from(n)]).unwrap().storage[0].proof.last().unwrap().clone();
                let witness = build_witness(&chain, &block, &reads).unwrap();
                let leaves: Vec<bool> = slots.iter().map(|n| witness.state.contains(&leaf(*n))).collect();
                (witness, leaves)
            };
            verify(&node, &block, witness, &transactions).expect("the witness verifies");
            leaves
        };

        // SSTORE(7, 0), STOP.
        assert_eq!(run("0x600060075500", &[7, 338, 118]), [true, true, false], "child 0's leaf of the branch sibling");
        // SSTORE(7, 0), SSTORE(113, 0), STOP.
        assert_eq!(run("0x6000600755600060715500", &[7, 113, 3]), [true, true, true], "the remaining leaf");
    }

    /// A collapse sibling that another key's proof already holds is revealed in base-reth's
    /// sparse trie, which then proves nothing more: clearing slot 1 (b1…) leaves the storage
    /// root its `1` child, a branch the write of slot 16 (1b…) passes through, so slot 257's leaf
    /// (10…, on the sibling's zero-padded path) stays out of the witness.
    #[test]
    fn built_witness_proves_no_collapse_sibling_another_key_reveals() {
        let contract: Address = "0x00000000000000000000000000000000000000c5".parse().unwrap();
        let storage: serde_json::Map<String, serde_json::Value> =
            [1u64, 16, 257].iter().map(|n| (format!("0x{n:064x}"), json!("0x01"))).collect();
        let node = node_with(
            0,
            json!({ "extraData": "0x0100000032000000060000000000000000", "alloc": {
                // SSTORE(1, 0), SSTORE(16, 2), STOP.
                contract.to_string(): { "balance": "0x0", "code": "0x6000600155600260105500", "storage": storage }
            } }),
        );
        let transactions = [call(contract, 1)];
        let (block, reads) = block_with_reads(&node, &transactions);
        let (witness, leaf) = {
            let chain = node.chain.read().unwrap();
            let parent = chain.block(&block.header.parent_hash).unwrap();
            let leaf = chain.state_after(&parent).unwrap().proof(contract, &[U256::from(257)]).unwrap().storage[0].proof.last().unwrap().clone();
            (build_witness(&chain, &block, &reads).unwrap(), leaf)
        };
        assert!(!witness.state.contains(&leaf), "slot 257's leaf");
        verify(&node, &block, witness, &transactions).expect("the witness verifies");
    }

    /// A contract the block creates: its code and the slots its constructor writes (which load
    /// nothing) are in the witness, as base-reth's legacy witness holds them.
    #[test]
    fn built_witness_holds_created_code_and_written_slots() {
        // SSTORE(5, 7), then return the runtime code 0x6000.
        let init = Bytes::from(alloy_primitives::hex::decode("600760055560606000536000600153600260 00f3".replace(' ', "")).unwrap());
        let tx = TxDeposit {
            source_hash: B256::with_last_byte(9),
            from: Address::with_last_byte(0x10),
            to: TxKind::Create,
            mint: 0,
            value: U256::ZERO,
            gas_limit: 200_000,
            is_system_transaction: false,
            input: init,
        };
        let create: Bytes = BaseTxEnvelope::Deposit(alloy_consensus::Sealed::new(tx)).encoded_2718().into();
        let node = node_with(0, json!({ "extraData": "0x0100000032000000060000000000000000" }));
        let (block, reads) = block_with_reads(&node, std::slice::from_ref(&create));
        let witness = {
            let chain = node.chain.read().unwrap();
            build_witness(&chain, &block, &reads).unwrap()
        };
        assert!(witness.codes.contains(&Bytes::from_static(&[0x60, 0x00])), "the created code");
        assert!(witness.keys.contains(&Bytes::copy_from_slice(B256::from(U256::from(5)).as_slice())), "the written slot");
        verify(&node, &block, witness, &[create]).expect("the witness verifies");
    }

    /// A new slot whose hashed key leaves the storage root's extension splits it: the witness
    /// carries the extension's child node, as base-reth reveals it, and still verifies.
    #[test]
    fn built_witness_reveals_the_child_of_an_extension_an_insert_splits() {
        use alloy_primitives::keccak256;
        let nibbles = |slot: u64| {
            let hash = keccak256(B256::from(U256::from(slot)));
            (hash[0] >> 4, hash[0] & 0xf)
        };
        // Two stored slots sharing two nibbles (the root is an extension of them) and a new slot
        // sharing only the first.
        let a = 1u64;
        let b = (2..).find(|slot| nibbles(*slot) == nibbles(a)).unwrap();
        let c = (2..).find(|slot| nibbles(*slot).0 == nibbles(a).0 && nibbles(*slot).1 != nibbles(a).1).unwrap();
        let writer = "0x00000000000000000000000000000000000000d0";
        let slot = alloy_primitives::hex::encode(B256::from(U256::from(c)));
        // The new slot written (an insert) or only read (an update to its absent value, which
        // base-reth's sparse trie also seeks).
        for code in [format!("0x60017f{slot}55"), format!("0x7f{slot}5450")] {
        let node = node_with(
            0,
            json!({ "extraData": "0x0100000032000000060000000000000000", "alloc": {
                writer: { "balance": "0x0", "code": code, "storage": {
                    B256::from(U256::from(a)).to_string(): "0x01",
                    B256::from(U256::from(b)).to_string(): "0x01"
                } }
            } }),
        );
        let transactions = [call(writer.parse().unwrap(), 1)];
        let (block, reads) = block_with_reads(&node, &transactions);
        let witness = {
            let chain = node.chain.read().unwrap();
            build_witness(&chain, &block, &reads).unwrap()
        };
        // The branch under the root extension: the node whose proof path is the shared prefix.
        let chain = node.chain.read().unwrap();
        let parent = chain.block(&block.header.parent_hash).unwrap();
        let state = chain.state_after(&parent).unwrap();
        let stored = state.proof(writer.parse().unwrap(), &[U256::from(a), U256::from(b)]).unwrap();
        let branch = &stored.storage[0].proof[1];
        let leaves = [stored.storage[0].proof.last().unwrap(), stored.storage[1].proof.last().unwrap()];
        drop(state);
        drop(chain);
        assert!(witness.state.contains(branch), "the split extension's child is revealed");
        // Only the child: the leaves under it, which no key of the block reaches, are not.
        assert!(leaves.iter().all(|leaf| !witness.state.contains(leaf)), "no leaf below the child");
        verify(&node, &block, witness, &transactions).expect("the witness verifies");
        }
    }

    /// `debug_executionWitness` serves the witness an import recorded: it validates the block
    /// statelessly and names the accounts and slots read, as base-reth's key preimages. Blocks
    /// it does not hold, unknown blocks and the canonical mode fail with base-reth's codes.
    #[test]
    fn rpc_serves_the_witness_import_recorded() {
        let mut node = node_with(
            0,
            json!({ "extraData": "0x0100000032000000060000000000000000", "alloc": {
                CLEARER: { "balance": "0x0", "code": "0x6000600155", "storage": {
                    "0x0000000000000000000000000000000000000000000000000000000000000001": "0x01",
                    "0x0000000000000000000000000000000000000000000000000000000000000002": "0x02"
                } },
                EMPTY: { "balance": "0x0" }
            } }),
        );
        node.witness_cache = Some(super::WitnessCache::new(4));
        let node = Arc::new(node);
        node.start_witness_builder().unwrap();
        let transactions = [call(CLEARER.parse().unwrap(), 1), call(EMPTY.parse().unwrap(), 2)];
        let header = {
            let chain = node.chain.read().unwrap();
            let parent = chain.head();
            let template = Header {
                parent_hash: parent.hash,
                number: 1,
                timestamp: parent.header.timestamp + 2,
                gas_limit: parent.header.gas_limit,
                base_fee_per_gas: parent.header.base_fee_per_gas,
                beneficiary: parent.header.beneficiary,
                parent_beacon_block_root: Some(B256::ZERO),
                ..Header::default()
            };
            let state = chain.state_after(&parent).unwrap();
            let built = BlockExecution { chain: &node.spec }
                .build(&BlockExecution::env(&template), jovian_extra_data(), Some(0), &transactions, false, &state)
                .unwrap();
            built.executed.expect("the block builds").header
        };
        let hash = header.hash_slow();
        let validated = node.validate_block(&header, hash, &transactions).unwrap().unwrap();
        let mut engine = node.engine.lock().unwrap();
        assert!(matches!(node.store_validated(&mut engine, header, hash, validated).unwrap(), crate::Imported::Valid));
        drop(engine);
        node.chain.write().unwrap().set_canonical(hash).unwrap();

        let by_number = node.rpc("debug_executionWitness", &json!(["0x1"])).unwrap();
        let by_hash = node.rpc("debug_executionWitnessByBlockHash", &json!([hash, "legacy"])).unwrap();
        assert_eq!(by_number, by_hash);
        let witness: ExecutionWitness = serde_json::from_value(by_number).unwrap();
        let clearer: Address = CLEARER.parse().unwrap();
        assert!(witness.keys.contains(&Bytes::copy_from_slice(clearer.as_slice())));
        assert!(witness.keys.contains(&Bytes::copy_from_slice(B256::with_last_byte(1).as_slice())));
        let empty: Address = EMPTY.parse().unwrap();
        assert!(!witness.keys.contains(&Bytes::copy_from_slice(empty.as_slice())), "deleted by the block");
        assert!(witness.state.contains(&Bytes::from_static(&[0x80])), "the empty storage of an account read");
        let block = node.chain.read().unwrap().block(&hash).unwrap();
        verify(&node, &block, witness.clone(), &transactions).expect("the served witness verifies");

        // A block the cache does not hold (here, read back without its changes, as from disk) is
        // executed again on its parent's state, without proofs history: the same witness.
        let mut from_disk = (*block).clone();
        from_disk.changes = None;
        let rebuilt = node.historical_witness(&from_disk).unwrap();
        verify(&node, &block, rebuilt.clone(), &transactions).expect("the rebuilt witness verifies");
        let set = |list: &[Bytes]| list.iter().cloned().collect::<std::collections::BTreeSet<_>>();
        assert_eq!(set(&rebuilt.state), set(&witness.state));
        assert_eq!((set(&rebuilt.codes), set(&rebuilt.keys), &rebuilt.headers), (set(&witness.codes), set(&witness.keys), &witness.headers));

        let unknown = node.rpc("debug_executionWitness", &json!(["0x9"])).unwrap_err();
        assert_eq!(unknown.code, -32001, "{}", unknown.message);
        // The first block's parent is unknown: base-reth's header-not-found for its hash.
        let first = node.rpc("debug_executionWitness", &json!(["0x0"])).unwrap_err();
        assert_eq!((first.code, first.message.as_str()), (-32001, format!("block not found: hash {}", B256::ZERO).as_str()));
        // base-reth's pending block is its latest.
        assert_eq!(node.rpc("debug_executionWitness", &json!(["pending"])).unwrap(), by_hash);
        let canonical = node.rpc("debug_executionWitness", &json!(["0x1", "canonical"])).unwrap_err();
        assert_eq!(canonical.code, -32602, "{}", canonical.message);
    }
}
