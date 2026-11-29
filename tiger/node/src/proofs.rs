//! The proofs history (`--proofs-history`, crate `base-tiger-proofs`) in the node: opening it in
//! step with the datadir, pruning it to the window, and execution witnesses of blocks older than
//! the witness cache, as base-reth's proofs-history extension serves them.
//!
//! The history is appended before each persistence commit and unwound after each datadir unwind
//! ([`crate::PersistBatch`], [`Chain`]'s reorg), so after a crash it can only be ahead of the
//! datadir; opening unwinds it to the datadir tip. The history never changes the datadir: one
//! that cannot follow it (behind it, as a base-reth snapshot whose proofs lag its database, or
//! on another branch after a reorg below its earliest block) starts over at the datadir tip.

use std::{cell::RefCell, collections::{BTreeMap, BTreeSet, HashMap}, path::Path, sync::Arc, time::Duration};

use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Address, B256, Bytes, U256, keccak256};
use alloy_trie::EMPTY_ROOT_HASH;
use base_tiger_proofs::{HistoricalState, ProofsStore, Window};
use base_tiger_trie::AccountProof;
use evm2::{BlockStateAccumulator, evm::DynDatabase};

use crate::{
    BlockExecution, Chain, ExecutionWitness, Node, NodeState, ParentState, RpcError, StoredBlock, WitnessProofs,
    block_changes, build_witness_with, witness_headers,
};

/// base-reth's `--proofs-history.window` default: 15 days of 200 ms blocks.
pub const PROOFS_HISTORY_WINDOW: u64 = 6_480_000;
/// Blocks pruned per step, base-reth's `PRUNE_BATCH_SIZE`: a key changed in many of them is
/// scanned once per step, and appends go on while a step scans.
const PRUNE_STEP_BLOCKS: u64 = 2000;
/// How often the pruner checks the window.
const PRUNE_INTERVAL: Duration = Duration::from_secs(15);

/// base-reth's answer for a block outside the proofs window: `ProviderError::StateForNumberNotFound`
/// as an internal error.
pub fn no_state(number: u64) -> RpcError {
    RpcError::internal(format!("no state found for block number {number}"))
}

impl Chain {
    /// Opens the proofs history at `dir` in step with the datadir, which it never changes. A
    /// history ahead of the datadir tip (appended before a commit a crash lost) unwinds to it; any
    /// other that does not end at the tip (empty, lagging, on another branch, or starting above
    /// the tip) is initialized from the datadir's state at the tip. `block_cache` is RocksDB's
    /// block cache in bytes.
    pub fn open_proofs(&mut self, dir: &Path, block_cache: usize) -> Result<(), String> {
        if self.db.is_partial() {
            return Err("--proofs-history needs a full datadir, not a stateless one".into());
        }
        let store = ProofsStore::open(dir, block_cache)?;
        let tip = self.db.tip().map_err(|error| error.to_string())?.ok_or("empty datadir")?;
        let hash = |number| Self::datadir_hash(&self.db.datadir, number);
        // Ahead, it was appended on the tip (reorgs clear a history off the datadir's branch).
        if let Some(window) = store.window()?
            && (window.earliest.0 > tip || (window.latest.0 <= tip && window.latest != (tip, hash(tip)?)))
        {
            eprintln!("tiger: the proofs history (blocks {} to {}) does not follow the datadir tip {tip}; initializing it again", window.earliest.0, window.latest.0);
            store.clear()?;
        }
        if store.window()?.is_some() {
            store.unwind((tip, hash(tip)?))?;
        } else {
            eprintln!("tiger: initializing the proofs history at {} from the state at block {tip}", dir.display());
            store.init(&self.db.datadir.db.read().map_err(|error| error.to_string())?, &self.db.datadir.db, (tip, hash(tip)?))?;
        }
        let window = store.window()?.expect("opened above");
        eprintln!("tiger: proofs history holds blocks {} to {}", window.earliest.0, window.latest.0);
        self.proofs = Some(Arc::new(store));
        Ok(())
    }

    /// Before a reorg unwinds the datadir from `disk` to `fork`: clears the proofs history unless
    /// it can unwind to `fork` on the datadir's branch, which it can when it follows the datadir
    /// (ends at `disk`, or above it appended on it) and holds `fork`. A cleared history answers
    /// `no state found` until the next start initializes it; a stale one is never unwound onto a
    /// branch it was not built on. base-reth's leaves it uncleared, serving nothing.
    pub fn clear_stale_proofs(proofs: &Option<Arc<ProofsStore>>, disk: (u64, B256), fork: u64) {
        let Some(store) = proofs else { return };
        let follows = |window: Window| (window.latest == disk || window.latest.0 > disk.0) && window.earliest.0 <= fork;
        if let Ok(Some(window)) = store.window()
            && !follows(window)
        {
            let result = store.clear();
            eprintln!("tiger: the proofs history (blocks {} to {}) cannot follow a reorg to block {fork}; cleared until restart: {result:?}", window.earliest.0, window.latest.0);
        }
    }

    /// The hash of the datadir's block `number`.
    pub fn datadir_hash(datadir: &base_tiger_store::Datadir, number: u64) -> Result<B256, String> {
        let header = datadir.header(number).map_err(|error| error.to_string())?;
        Ok(header.ok_or_else(|| format!("the datadir has no header {number}"))?.1)
    }
}

impl Node {
    /// Starts the thread that prunes the proofs history to the last `blocks` blocks.
    pub fn start_proofs_pruner(self: &Arc<Self>, blocks: u64) -> Result<(), String> {
        let Some(store) = self.chain.read().expect("chain lock").proofs.clone() else { return Ok(()) };
        let db = Arc::clone(&self.chain.read().expect("chain lock").db);
        let hash = move |number| Chain::datadir_hash(&db.datadir, number);
        std::thread::Builder::new()
            .name("proofs-prune".into())
            .spawn(Node::essential("proofs-prune", move || {
                loop {
                    let step = store.window().and_then(|window| {
                        let Some(window) = window else { return Ok(false) };
                        let target = window.latest.0.saturating_sub(blocks);
                        Ok(store.prune(target, PRUNE_STEP_BLOCKS, &hash)? < target)
                    });
                    match step {
                        Ok(true) => continue,
                        Ok(false) => {}
                        Err(error) => eprintln!("tiger: pruning the proofs history: {error}"),
                    }
                    std::thread::sleep(PRUNE_INTERVAL);
                }
            }))
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    /// `debug_executionWitness` of a block the witness cache does not hold, as base-reth's proofs
    /// history serves it: the block executed again on its parent's state, with every proof at the
    /// parent from the history. A parent above the history (in memory) is proven from the
    /// node's state; one below its window fails as in base-reth. Without proofs history, every
    /// parent is proven from the node's state, the datadir reverted to it, as base-reth without
    /// it serves: correct at any depth, slower the deeper.
    pub fn historical_witness(&self, block: &StoredBlock) -> Result<ExecutionWitness, RpcError> {
        let parent_number = block.number().saturating_sub(1);
        let started = std::time::Instant::now();
        let (store, parent, parts) = {
            let chain = self.chain.read().expect("chain lock");
            let store = chain.proofs.clone();
            // An unknown parent (the chain's first block's): base-reth with proofs history looks
            // the state up by number (no state), without it by the parent's hash (not found).
            let parent = chain.block(&block.header.parent_hash).ok_or_else(|| {
                if store.is_some() {
                    no_state(parent_number)
                } else {
                    RpcError::new(-32001, format!("block not found: hash {}", block.header.parent_hash))
                }
            })?;
            let parts = chain.state_parts(&parent).map_err(RpcError::internal)?;
            (store, parent, parts)
        };
        let history = match &store {
            Some(store) => Some(store.reader().map_err(RpcError::internal)?.ok_or_else(|| no_state(parent_number))?),
            None => None,
        };
        if history.as_ref().is_some_and(|history| parent_number < history.window.earliest.0) {
            return Err(no_state(parent_number));
        }
        let state = parts.open().map_err(RpcError::internal)?.ok_or_else(|| RpcError::internal("the datadir changed under debug_executionWitness".into()))?.recording();
        let transactions: Vec<Bytes> = block.transactions.iter().map(|tx| tx.encoded_2718().into()).collect();
        let validated = BlockExecution { chain: &self.spec }
            .validate(&block.header, &transactions, &parent.header, &Replay { state: &state, header: &block.header })
            .map_err(RpcError::internal)?;
        let executed = match validated {
            crate::Validated { invalid: None, executed: Some(executed) } => executed,
            crate::Validated { invalid, .. } => {
                return Err(RpcError::internal(format!("executing block {} again: {invalid:?}", block.number())));
            }
        };
        let reads = state.take_reads();
        let executed_in = started.elapsed();
        let replayed = StoredBlock { changes: Some(Arc::new(block_changes(&executed.changes))), ..block.clone() };
        // The headers under the chain lock; the proofs, up to seconds, after releasing it.
        let (in_history, headers) = {
            let chain = self.chain.read().expect("chain lock");
            let in_history = history.as_ref().map(|history| chain.canonical_hash(history.window.latest.0) == Some(history.window.latest.1));
            (in_history, witness_headers(&chain, &parent, &reads))
        };
        let built = match (&history, in_history) {
            (Some(history), Some(true)) if parent_number <= history.window.latest.0 => {
                // The proofs of every key the block read or wrote from one multiproof walk, as
                // base-reth builds them; the builder's further proofs (roots, siblings) walk alone.
                let changes = replayed.changes.as_ref().expect("replayed above");
                let accounts = reads.accounts.iter().chain(changes.accounts.iter().map(|(address, _)| address));
                let mut keys: BTreeMap<B256, BTreeSet<B256>> = accounts.map(|address| (keccak256(address), BTreeSet::new())).collect();
                let slots = reads.storage.iter().flat_map(|(address, slots)| slots.iter().map(move |slot| (address, slot)));
                for (address, slot) in slots.chain(changes.storage.iter().map(|(address, slot, _)| (address, slot))) {
                    keys.entry(keccak256(address)).or_default().insert(keccak256(slot.to_be_bytes::<32>()));
                }
                let targets: Vec<(B256, Vec<B256>)> = keys.into_iter().map(|(key, slots)| (key, slots.into_iter().collect())).collect();
                let proofs = history.proofs(parent_number, &targets).map_err(|error| RpcError::internal(error.to_string()))?;
                let proofs = proofs.into_iter().map(|proof| (proof.key, proof)).collect();
                build_witness_with(&replayed, &reads, &HistoryProofs { history, block: parent_number, state: &state, proofs }, headers)
            }
            (Some(history), _) if parent_number <= history.window.latest.0 => return Err(no_state(parent_number)),
            _ => build_witness_with(&replayed, &reads, &state, headers),
        };
        if std::env::var_os("TIGER_VALIDATION_LOG").is_some() {
            crate::Log::line(format!("tiger: historical witness of block {} executed in {executed_in:?}, proven in {:?}", block.number(), started.elapsed() - executed_in));
        }
        built.map_err(RpcError::internal)
    }
}

/// A block's parent state for executing the block again: reads from the node's state, and the
/// roots the block's header already commits to (it was validated when imported).
struct Replay<'a, 'd> {
    state: &'a NodeState<'d>,
    header: &'a alloy_consensus::Header,
}

impl ParentState for Replay<'_, '_> {
    fn database(&self) -> Box<dyn DynDatabase + '_> {
        self.state.database()
    }

    fn state_root_after(&self, _: &BlockStateAccumulator) -> Result<B256, String> {
        Ok(self.header.state_root)
    }

    fn storage_root_after(&self, _: Address, _: &BlockStateAccumulator) -> Result<B256, String> {
        Ok(self.header.withdrawals_root.unwrap_or(EMPTY_ROOT_HASH))
    }

    fn missing(&self) -> Option<String> {
        self.state.missing()
    }

    fn reads(&self) -> Option<&RefCell<crate::Reads>> {
        self.state.reads()
    }
}

/// Proofs at block `block` from the proofs history, `proofs` computed ahead by hashed address;
/// code from the node's state.
struct HistoryProofs<'a, 'd> {
    history: &'a HistoricalState<'a>,
    block: u64,
    state: &'a NodeState<'d>,
    proofs: HashMap<B256, AccountProof>,
}

impl WitnessProofs for HistoryProofs<'_, '_> {
    fn proof(&self, address: Address, slots: &[U256]) -> Result<AccountProof, String> {
        let slots: Vec<B256> = slots.iter().map(|slot| keccak256(slot.to_be_bytes::<32>())).collect();
        self.proof_hashed(keccak256(address), &slots)
    }

    fn proof_hashed(&self, key: B256, slots: &[B256]) -> Result<AccountProof, String> {
        // An account proven ahead needs only its storage trie walked for slots not proven ahead
        // (a storage root, an extension's or a split's child, a collapse sibling).
        if let Some(ahead) = self.proofs.get(&key) {
            let storage: Option<Vec<_>> = slots.iter().map(|slot| ahead.storage.iter().find(|proof| proof.slot == *slot).cloned()).collect();
            let storage = storage.map_or_else(|| self.history.storage_proofs(self.block, key, slots), Ok).map_err(|error| error.to_string())?;
            return Ok(AccountProof { storage, ..ahead.clone() });
        }
        self.history.proof(self.block, key, slots).map_err(|error| error.to_string())
    }

    fn code(&self, hash: &B256) -> Result<Bytes, String> {
        self.state.code(hash)
    }
}

#[cfg(test)]
mod tests {
    use alloy_eips::eip2718::Encodable2718;
    use alloy_primitives::{Address, B256, Bytes, TxKind, U256, keccak256};
    use base_common_consensus::{BaseTxEnvelope, TxDeposit};
    use evm2::evm::BEACON_ROOTS_ADDRESS;
    use serde_json::json;

    use crate::{
        BlockExecution, Node, PROOFS_BLOCK_CACHE,
        rpc::test_utils::{advance, node_with, open},
    };

    /// Clears storage slot 1 of itself (slot 2 stays).
    const CLEARER: &str = "0x00000000000000000000000000000000000000c0";
    /// An empty account, deleted when a call touches it (EIP-161).
    const EMPTY: &str = "0x00000000000000000000000000000000000000ee";
    /// Writes slots `timestamp..timestamp + 12`, each to the timestamp plus its offset, so its
/// storage trie stores branch nodes.
const WRITER: &str = "0x00000000000000000000000000000000000000c1";
const WRITER_CODE: &str = "0x42805542600101805542600201805542600301805542600401805542600501805542600601805542600701805542600801805542600901805542600a01805542600b018055";
const EXTRA_DATA: &str = "0x0100000032000000060000000000000000";

    fn call(to: &str, nonce: u64, mint: u128) -> Bytes {
        let tx = TxDeposit {
            source_hash: B256::left_padding_from(&nonce.to_be_bytes()),
            from: Address::with_last_byte(0x10),
            to: TxKind::Call(to.parse().unwrap()),
            mint,
            value: U256::from(mint),
            gas_limit: 1_000_000,
            is_system_transaction: false,
            input: Bytes::new(),
        };
        BaseTxEnvelope::Deposit(alloy_consensus::Sealed::new(tx)).encoded_2718().into()
    }

    fn genesis() -> serde_json::Value {
        json!({ "extraData": EXTRA_DATA, "alloc": {
            CLEARER: { "balance": "0x0", "code": "0x6000600155", "storage": {
                "0x0000000000000000000000000000000000000000000000000000000000000001": "0x01",
                "0x0000000000000000000000000000000000000000000000000000000000000002": "0x02"
            } },
            EMPTY: { "balance": "0x0" },
            WRITER: { "balance": "0x0", "code": WRITER_CODE }
        } })
    }

    /// `node` restarted, with its proofs history at `dir` opened again.
    fn reopen(node: Node, dir: &std::path::Path) -> Node {
        let datadir = node.chain.read().unwrap().db.datadir.path.clone();
        drop(node);
        let node = open(&datadir, 0, &genesis());
        node.chain.write().unwrap().open_proofs(dir, PROOFS_BLOCK_CACHE).unwrap();
        node
    }

    fn persist(node: &Node) {
        node.chain.write().unwrap().set_persistence(0, 0, None).unwrap();
        while node.persist_once().unwrap() {}
    }

    /// Inserts a sibling of canonical block `number` and returns its hash.
    fn sibling(node: &Node, number: u64) -> B256 {
        let mut chain = node.chain.write().unwrap();
        let parent = chain.canonical_block(number - 1).unwrap();
        let mut header = chain.canonical_block(number).unwrap().header.clone();
        header.timestamp += 1;
        let state = chain.state_after(&parent).unwrap();
        let txs = [call("0x0000000000000000000000000000000000000099", 99, 5)];
        let built = BlockExecution { chain: &node.spec }
            .build(&BlockExecution::env(&header), header.extra_data.clone(), Some(0), &txs, false, &state)
            .unwrap();
        drop(state);
        let executed = built.executed.unwrap();
        let hash = executed.header.hash_slow();
        chain.insert(hash, &executed, None).unwrap();
        hash
    }

    /// Every proof the history gives at every block it holds equals the node's own proof at that
    /// block (its state reverted from the change sets), for accounts created, paid, deleted and
    /// absent, and for slots set, cleared and never set.
    fn assert_history_matches(node: &Node) {
        let chain = node.chain.read().unwrap();
        let store = chain.proofs.clone().unwrap();
        let history = store.reader().unwrap().unwrap();
        assert_eq!(history.window.latest, (chain.db.tip().unwrap().unwrap(), chain.head().hash), "in step with the datadir");
        let accounts: Vec<(Address, Vec<U256>)> = vec![
            (CLEARER.parse().unwrap(), vec![U256::from(1), U256::from(2), U256::from(3)]),
            (EMPTY.parse().unwrap(), vec![]),
            (WRITER.parse().unwrap(), (0..32u64).map(U256::from).collect()),
            (Address::with_last_byte(0x10), vec![]),
            (Address::left_padding_from(&[0x01, 0x07]), vec![]),
            (Address::left_padding_from(&[0x01, 0x20]), vec![]),
            (Address::left_padding_from(&[0x01, 0x31]), vec![]),
            (Address::with_last_byte(0x99), vec![U256::from(7)]),
            (BEACON_ROOTS_ADDRESS, (0..8u64).map(|t| U256::from(t * 2)).chain([U256::from(8193)]).collect()),
        ];
        for number in history.window.earliest.0..=history.window.latest.0 {
            let view = chain.db.view(number, Vec::new()).unwrap();
            for (address, slots) in &accounts {
                let hashed: Vec<B256> = slots.iter().map(|slot| keccak256(slot.to_be_bytes::<32>())).collect();
                let expected = view.proof(*address, slots).unwrap();
                assert_eq!(history.proof(number, keccak256(address), &hashed).unwrap(), expected, "{address} at block {number}");
            }
        }
    }

    /// The history follows imports, persistence batches, a reorg below the datadir tip, a restart
    /// and pruning, and proves every block it holds as the node's state does.
    #[test]
    fn history_proofs_match_the_state_through_reorgs_restarts_and_pruning() {
        let node = node_with(0, genesis());
        let dir = node.chain.read().unwrap().db.datadir.path.join("proofs");
        node.chain.write().unwrap().open_proofs(&dir, PROOFS_BLOCK_CACHE).unwrap();
        for n in 1..=8u64 {
            let txs = match n {
                3 => vec![call(CLEARER, n, 0), call(EMPTY, n + 100, 0)],
                // Enough accounts that the account trie stores branch nodes.
                _ => (0..6).map(|i| call(&format!("{:#042x}", 0x100 + n * 6 + i), n * 6 + i, 1)).chain([call(WRITER, n + 300, 0)]).collect(),
            };
            advance(&node, &txs);
            if n % 3 == 0 {
                persist(&node);
            }
        }
        persist(&node);
        let store = node.chain.read().unwrap().proofs.clone().unwrap();
        for table in ["AccountTrieHistory", "StorageTrieHistory"] {
            assert!(store.db.iterator_cf(store.cf(table), rocksdb::IteratorMode::Start).count() > 0, "{table} holds nodes");
        }
        drop(store);
        assert_history_matches(&node);

        // A sibling of block 5 becomes canonical: the datadir and then the history unwind to 4.
        let sibling = sibling(&node, 5);
        node.chain.write().unwrap().set_canonical(sibling).unwrap();
        assert_eq!(node.chain.read().unwrap().proofs.as_ref().unwrap().window().unwrap().unwrap().latest.0, 4);
        advance(&node, &[call(CLEARER, 200, 3)]);
        persist(&node);
        assert_history_matches(&node);

        // A restart reopens in step; pruning keeps proving the blocks it keeps.
        let node = reopen(node, &dir);
        let store = node.chain.read().unwrap().proofs.clone().unwrap();
        let db = std::sync::Arc::clone(&node.chain.read().unwrap().db);
        let hash = |n: u64| Ok(db.datadir.header(n).unwrap().unwrap().1);
        assert_eq!(store.prune(3, 2, hash).unwrap(), 2);
        assert_eq!(store.prune(3, 64, hash).unwrap(), 3);
        assert_history_matches(&node);

        // A prune scans without the writer lock (its `hash` runs then, and an unwind there does not
        // deadlock), and commits nothing when an unwind ran meanwhile.
        let window = store.window().unwrap().unwrap();
        let racing = |n: u64| {
            let parent = window.latest.0 - 1;
            store.unwind((parent, db.datadir.header(parent).unwrap().unwrap().1)).unwrap();
            Ok(db.datadir.header(n).unwrap().unwrap().1)
        };
        assert_eq!(store.prune(5, 2, racing).unwrap(), window.earliest.0);
        let after = store.window().unwrap().unwrap();
        assert_eq!((after.earliest, after.latest.0), (window.earliest, window.latest.0 - 1));
    }

    /// A reorg below the history's earliest block, which it cannot unwind to, succeeds and clears
    /// the history: it answers `no state found`, appends skip it, and a later reorg onto blocks
    /// it held does not relabel its rows as the new branch's (chaos T15, T16). The next start
    /// initializes it at the datadir tip.
    #[test]
    fn reorg_below_the_history_clears_it_until_restart() {
        let node = node_with(0, genesis());
        let dir = node.chain.read().unwrap().db.datadir.path.join("proofs");
        node.chain.write().unwrap().open_proofs(&dir, PROOFS_BLOCK_CACHE).unwrap();
        for n in 1..=6u64 {
            advance(&node, &[call(WRITER, n, 0)]);
        }
        persist(&node);
        let store = node.chain.read().unwrap().proofs.clone().unwrap();
        let db = std::sync::Arc::clone(&node.chain.read().unwrap().db);
        assert_eq!(store.prune(4, 64, |n| Ok(db.datadir.header(n).unwrap().unwrap().1)).unwrap(), 4);

        let sibling_3 = sibling(&node, 3);
        node.chain.write().unwrap().set_canonical(sibling_3).unwrap();
        assert_eq!((node.chain.read().unwrap().head().hash, db.tip().unwrap(), store.window().unwrap()), (sibling_3, Some(2), None));
        for n in 4..=7u64 {
            advance(&node, &[call(CLEARER, n, 0)]);
        }
        persist(&node);
        // A reorg onto block 4, inside the blocks the history held on the old branch.
        let sibling_5 = sibling(&node, 5);
        node.chain.write().unwrap().set_canonical(sibling_5).unwrap();
        advance(&node, &[call(CLEARER, 9, 0)]);
        persist(&node);
        assert_eq!((db.tip().unwrap(), store.window().unwrap()), (Some(6), None), "nothing relabeled");
        let at = |n: u64| node.rpc("eth_getProof", &json!([WRITER, [], format!("{n:#x}")]));
        assert_eq!(at(5).unwrap_err(), super::no_state(5));
        drop((store, db, at));

        let node = reopen(node, &dir);
        let window = node.chain.read().unwrap().proofs.as_ref().unwrap().window().unwrap().unwrap();
        assert_eq!((window.earliest.0, window.latest.0), (6, 6), "initialized again at the datadir tip");
        advance(&node, &[call(WRITER, 8, 0)]);
        persist(&node);
        assert_history_matches(&node);
    }

    /// Opening never changes the datadir: a history behind it (the node ran without
    /// `--proofs-history` meanwhile, chaos T17) or starting above it (the datadir lost commits)
    /// starts over at the datadir tip, and the datadir opens again with and without the history.
    #[test]
    fn opening_keeps_the_datadir_and_starts_a_history_that_cannot_follow_it_over() {
        let copy = |from: &std::path::Path, to: &std::path::Path| {
            let status = std::process::Command::new("cp").args(["-a", "--no-target-directory"]).arg(from).arg(to).status().unwrap();
            assert!(status.success());
        };
        let node = node_with(0, genesis());
        let datadir = node.chain.read().unwrap().db.datadir.path.clone();
        let dir = datadir.with_extension("proofs");
        node.chain.write().unwrap().open_proofs(&dir, PROOFS_BLOCK_CACHE).unwrap();
        for n in 1..=3u64 {
            advance(&node, &[call(WRITER, n, 0)]);
        }
        persist(&node);
        drop(node);
        let older = datadir.with_extension("older");
        copy(&datadir, &older);

        // Without the history to block 8, then with it again: behind the datadir.
        let node = open(&datadir, 0, &genesis());
        for n in 4..=8u64 {
            advance(&node, &[call(WRITER, n, 0)]);
        }
        persist(&node);
        let node = reopen(node, &dir);
        let window = node.chain.read().unwrap().proofs.as_ref().unwrap().window().unwrap().unwrap();
        assert_eq!((node.chain.read().unwrap().db.tip().unwrap(), window.earliest.0, window.latest.0), (Some(8), 8, 8));
        advance(&node, &[call(CLEARER, 9, 0)]);
        persist(&node);
        assert_history_matches(&node);
        drop(node);

        // The datadir from block 3 under the history from 8 to 9: it starts above the datadir.
        std::fs::remove_dir_all(&datadir).unwrap();
        copy(&older, &datadir);
        let node = open(&datadir, 0, &genesis());
        node.chain.write().unwrap().open_proofs(&dir, PROOFS_BLOCK_CACHE).unwrap();
        let window = node.chain.read().unwrap().proofs.as_ref().unwrap().window().unwrap().unwrap();
        assert_eq!((node.chain.read().unwrap().db.tip().unwrap(), window.earliest.0, window.latest.0), (Some(3), 3, 3));
        advance(&node, &[call(CLEARER, 4, 0)]);
        persist(&node);
        assert_history_matches(&node);
    }

    /// The witness of a stored block, built from the history at its parent, validates the block
    /// statelessly, deletions included.
    #[test]
    fn historical_witness_validates_its_block() {
        let node = node_with(0, genesis());
        let dir = node.chain.read().unwrap().db.datadir.path.join("proofs");
        node.chain.write().unwrap().open_proofs(&dir, PROOFS_BLOCK_CACHE).unwrap();
        let txs = [call(CLEARER, 1, 0), call(EMPTY, 2, 0)];
        advance(&node, &[call("0x0000000000000000000000000000000000000021", 0, 1)]);
        advance(&node, &txs);
        advance(&node, &[call(WRITER, 3, 0), call(BEACON_ROOTS_ADDRESS.to_string().as_str(), 4, 0)]);
        advance(&node, &[call(WRITER, 5, 0), call(CLEARER, 6, 0)]);
        persist(&node);
        let node = reopen(node, &dir);
        let set = |list: &[Bytes]| list.iter().cloned().collect::<std::collections::BTreeSet<_>>();
        for number in 1..=4 {
            let chain = node.chain.read().unwrap();
            let block = chain.canonical_block(number).unwrap();
            assert!(block.changes.is_none(), "read back from the datadir");
            let parent = chain.canonical_block(number - 1).unwrap();
            drop(chain);
            let witness = node.historical_witness(&block).unwrap();
            assert!(!witness.keys.is_empty());
            // The same witness as from the node's state reverted to the parent, without the history.
            let store = node.chain.write().unwrap().proofs.take();
            let reverted = node.historical_witness(&block).unwrap();
            node.chain.write().unwrap().proofs = store;
            assert_eq!((set(&witness.state), set(&witness.codes), set(&witness.keys)), (set(&reverted.state), set(&reverted.codes), set(&reverted.keys)), "block {number}");
            let chain = node.chain.read().unwrap();
            let raw: Vec<Bytes> = block.transactions.iter().map(|tx| tx.encoded_2718().into()).collect();
            let (validated, _) = node.validate_with_witness(&chain, witness, &block.header, block.hash, &raw, &parent).unwrap();
            assert!(validated.invalid.is_none(), "{:?}", validated.invalid);
        }
        let chain = node.chain.read().unwrap();
        assert_eq!(node.historical_witness(&chain.canonical_block(0).unwrap()).unwrap_err(), super::no_state(0));
    }
}
