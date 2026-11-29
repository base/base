//! The parent state a block executes on, behind one trait so block building and validation run
//! the same code over a stateless witness (the diff adapter) and over the node's database.

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

use alloy_primitives::{Address, B256, Bytes, U256, map::HashMap};
use base_tiger_trie::{
    AccountInfo, AccountProof, BlockChanges, PreparedRoot, StateView, TrieError,
};
use evm2::{
    AccountInfo as EvmAccount, BlockStateAccumulator,
    bytecode::Bytecode,
    evm::{AccountChangeRef, Database, Db, DynDatabase, StateChangeSink, StorageChange},
};

use crate::{WitnessDb, WitnessState};

/// The state before a block: reads for the EVM and roots after the block's changes.
pub trait ParentState {
    /// The EVM's view of this state.
    fn database(&self) -> Box<dyn DynDatabase + '_>;
    /// The state root after `changes`.
    fn state_root_after(&self, changes: &BlockStateAccumulator) -> Result<B256, String>;
    /// The storage root of `address` after `changes`.
    fn storage_root_after(
        &self,
        address: Address,
        changes: &BlockStateAccumulator,
    ) -> Result<B256, String>;
    /// The first read this state could not serve (a witness or partial state missing data).
    fn missing(&self) -> Option<String>;
    /// The keys this state records ([`NodeState::recording`]), `None` when it does not.
    fn reads(&self) -> Option<&RefCell<crate::Reads>> {
        None
    }
}

/// The storage slots one transaction loaded, for the loads evm2 serves without reading the state
/// ([`base_tiger_evm::BaseBlockExecutor::execute_transaction_reading`]), such as slots of an
/// account deleted earlier in the block, which base-reth's witness names. Slots of an account
/// the transaction created are left out: base-reth loads none of them.
#[derive(Debug, Default)]
pub struct SlotReads {
    slots: Vec<(Address, U256)>,
    created: Vec<Address>,
}

impl SlotReads {
    /// Adds the slots to `reads`.
    pub fn record(self, reads: &mut crate::Reads) {
        for (address, slot) in self.slots {
            if !self.created.contains(&address) {
                reads.storage.entry(address).or_default().insert(slot);
            }
        }
    }
}

impl StateChangeSink for SlotReads {
    type Error = std::convert::Infallible;

    fn account(&mut self, change: AccountChangeRef<'_>) -> Result<(), Self::Error> {
        if change.created {
            self.created.push(change.address);
        }
        Ok(())
    }

    fn storage(&mut self, change: StorageChange) -> Result<(), Self::Error> {
        self.slots.push((change.address, change.key));
        Ok(())
    }

    fn storage_read(&mut self, address: Address, key: U256, _: U256) -> Result<(), Self::Error> {
        self.slots.push((address, key));
        Ok(())
    }
}

/// One transaction's committed state changes in plain keys, collected as the executor commits
/// it (in the order it commits them: a storage wipe before the slots written after it).
#[derive(Debug, Default)]
pub struct TransactionChanges(pub BlockChanges);

impl StateChangeSink for TransactionChanges {
    type Error = core::convert::Infallible;

    fn account(&mut self, change: AccountChangeRef<'_>) -> Result<(), Self::Error> {
        let info = change.current.map(|info| AccountInfo { nonce: info.nonce, balance: info.balance, code_hash: info.code_hash });
        self.0.accounts.push((change.address, info));
        Ok(())
    }

    fn storage_wipe(&mut self, address: Address) -> Result<(), Self::Error> {
        self.0.wiped.push(address);
        Ok(())
    }

    fn storage(&mut self, change: StorageChange) -> Result<(), Self::Error> {
        self.0.storage.push((change.address, change.key, change.current));
        Ok(())
    }
}

impl ParentState for Rc<WitnessState> {
    fn database(&self) -> Box<dyn DynDatabase + '_> {
        Box::new(Db::new(WitnessDb(Rc::clone(self))))
    }

    fn state_root_after(&self, changes: &BlockStateAccumulator) -> Result<B256, String> {
        WitnessState::state_root_after(self, changes).map_err(|error| error.to_string())
    }

    fn storage_root_after(
        &self,
        address: Address,
        changes: &BlockStateAccumulator,
    ) -> Result<B256, String> {
        WitnessState::storage_root_after(self, address, changes).map_err(|error| error.to_string())
    }

    fn missing(&self) -> Option<String> {
        WitnessState::missing(self).map(|error| error.to_string())
    }
}

/// The values before a block of every account and slot it touched, in [`BlockChanges`]' form:
/// what reverts the block (its wipes are not reverted: the caller checks for them).
pub fn block_befores(changes: &BlockStateAccumulator) -> BlockChanges {
    let mut out = BlockChanges::default();
    for (address, account) in changes.accounts_sorted() {
        let info = account.original.as_ref().map(|info| AccountInfo {
            nonce: info.nonce,
            balance: info.balance,
            code_hash: info.code_hash,
        });
        out.accounts.push((address, info));
    }
    for (key, slot) in changes.storage() {
        out.storage.push((key.address(), key.key(), slot.original));
    }
    out.storage.sort_by_key(|(address, slot, _)| (*address, *slot));
    out
}

/// A block's state changes in the state database's form.
pub fn block_changes(changes: &BlockStateAccumulator) -> BlockChanges {
    let mut out = BlockChanges::default();
    for (address, account) in changes.accounts_sorted() {
        let info = account.current.as_ref().map(|info| AccountInfo {
            nonce: info.nonce,
            balance: info.balance,
            code_hash: info.code_hash,
        });
        out.accounts.push((address, info));
    }
    out.wiped = changes.storage_wipes_sorted();
    for (key, slot) in changes.storage() {
        out.storage.push((key.address(), key.key(), slot.current));
    }
    out.storage.sort_by_key(|(address, slot, _)| (*address, *slot));
    for (hash, code) in changes.code() {
        let bytes = code.original_bytes();
        if !bytes.is_empty() {
            out.codes.push((*hash, bytes));
        }
    }
    out
}

/// A run-ahead state's reads: the slots fetched for it, where it sends the ones not fetched yet,
/// how many reads it has answered with a guess, and the guess.
type AheadReads = (std::sync::Arc<crate::prewarm::Fetches>, std::sync::mpsc::Sender<(Address, U256)>, Cell<usize>, Cell<U256>);

/// The node's state after one stored block: a database view at a canonical block plus the
/// in-memory blocks of a side branch on top, and the block hashes `BLOCKHASH` reads.
///
/// It holds an MDBX read transaction: keep it for one request or one block's execution.
#[derive(Debug)]
pub struct NodeState<'d> {
    view: StateView<'d>,
    block_hashes: std::sync::Arc<HashMap<u64, B256>>,
    missing: RefCell<Option<String>>,
    /// Whether a read failed for state not held locally (a partial, stateless datadir).
    unknown: Cell<bool>,
    /// The trie changes of the last `state_root_after`, for the commit to reuse.
    prepared: RefCell<Option<PreparedRoot>>,
    /// When collecting ([`Self::collecting`]): the state reads that were not local.
    misses: Option<RefCell<Misses>>,
    /// When recording ([`Self::recording`]): every key the execution read, cache hits included.
    reads: Option<RefCell<crate::Reads>>,
    /// The cross-block execution cache, when this is the state at the cache's head.
    cache: Option<(std::sync::Arc<crate::ExecCache>, u64)>,
    /// When running ahead ([`Self::running_ahead`]): the slots fetched for it, where it sends
    /// the ones not fetched yet, and how many reads it has answered with a guess.
    ahead: Option<AheadReads>,
    /// When timing reads ([`Self::timing_reads`]): where datadir storage reads are counted.
    slow: Option<&'d crate::prewarm::SlowReads<'d>>,
    /// When set ([`Self::stopping_on`]): reads that would go to the datadir fail once it is.
    stop: Option<&'d std::sync::atomic::AtomicBool>,
    /// Time spent computing state and storage roots on this state.
    root_time: Cell<std::time::Duration>,
}

/// The accounts, storage slots and code a block's execution read that a partial state does not
/// hold, collected so they can be fetched in one round.
#[derive(Debug, Default)]
pub struct Misses {
    /// Accounts.
    pub accounts: BTreeSet<Address>,
    /// Storage slots by account.
    pub storage: BTreeMap<Address, BTreeSet<U256>>,
    /// Code, by hash, with an account that holds it.
    pub codes: BTreeMap<B256, Option<Address>>,
    /// When the state root missed a trie node: the accounts the block deleted (with no slots)
    /// and the storage slots it set to zero, by account.
    pub deleted: BTreeMap<Address, BTreeSet<U256>>,
    /// An account read with each code hash, to fetch the code of.
    code_owners: HashMap<B256, Address>,
}

impl Misses {
    /// Whether nothing was missed by key (a missing trie node or block hash is not a key).
    pub fn is_empty(&self) -> bool {
        self.accounts.is_empty() && self.storage.is_empty() && self.codes.is_empty()
    }
}

impl<'d> NodeState<'d> {
    /// The datadir's tip when this state opened.
    pub const fn stored_tip(&self) -> u64 {
        self.view.tip()
    }

    /// The state of `view`, reading block hashes from `block_hashes`.
    pub fn new(view: StateView<'d>, block_hashes: std::sync::Arc<HashMap<u64, B256>>) -> Self {
        Self {
            view,
            block_hashes,
            missing: RefCell::new(None),
            unknown: Cell::new(false),
            prepared: RefCell::new(None),
            misses: None,
            reads: None,
            cache: None,
            ahead: None,
            slow: None,
            stop: None,
            root_time: Cell::new(std::time::Duration::ZERO),
        }
    }

    /// This state reading through `cache`, which must hold the same state (the cache's head).
    pub(crate) fn with_cache(mut self, cache: std::sync::Arc<crate::ExecCache>) -> Self {
        let generation = cache.generation();
        self.cache = Some((cache, generation));
        self
    }

    /// This state with reads of state that is not local answered as absent (zero, empty) and
    /// recorded in [`Self::take_misses`] instead of failing, so one execution finds many of the
    /// keys a block needs. The execution still reports the first miss as missing state.
    pub fn collecting(mut self) -> Self {
        self.misses = Some(RefCell::new(Misses::default()));
        self
    }

    /// This state recording every key read (cache hits included) for [`Self::take_reads`], so a
    /// full node can build the block's execution witness from proofs alone, without executing it
    /// again.
    pub fn recording(mut self) -> Self {
        self.reads = Some(RefCell::new(crate::Reads::default()));
        self
    }

    /// The keys recorded so far (empty when not recording).
    pub fn take_reads(&self) -> crate::Reads {
        self.reads.as_ref().map(|reads| std::mem::take(&mut *reads.borrow_mut())).unwrap_or_default()
    }

    /// This state with storage reads that neither the execution cache nor `fetches` answer sent
    /// to `fetch` and answered with a guess (zero until [`Self::ahead_guess`]) instead of read, so a speculative execution never waits
    /// on the datadir and names the slots it reaches while fetchers read them (a prewarm's
    /// run-ahead). Its values are wrong wherever it misses: only for speculation that discards
    /// them. None when not cached.
    pub(crate) fn running_ahead(
        mut self,
        fetches: std::sync::Arc<crate::prewarm::Fetches>,
        fetch: std::sync::mpsc::Sender<(Address, U256)>,
    ) -> Option<Self> {
        self.cache.as_ref()?;
        self.ahead = Some((fetches, fetch, Cell::new(0), Cell::new(U256::ZERO)));
        Some(self)
    }

    /// This state with each datadir storage read timed into `slow` (a prewarm worker's state).
    pub(crate) fn timing_reads(mut self, slow: &'d crate::prewarm::SlowReads<'d>) -> Self {
        self.slow = Some(slow);
        self
    }

    /// This state with reads that miss the execution cache failing once `stop` is set, so a
    /// speculation over it (a prewarm thread) ends at its next read when the block it
    /// speculates for is done, instead of holding up the block's import while it reads on.
    pub(crate) fn stopping_on(mut self, stop: &'d std::sync::atomic::AtomicBool) -> Self {
        self.stop = Some(stop);
        self
    }

    /// Fails when this state's [`Self::stopping_on`] flag is set.
    fn check_stop(&self) -> Result<(), String> {
        match self.stop {
            Some(stop) if stop.load(std::sync::atomic::Ordering::Relaxed) => Err(self.record("the speculation was stopped")),
            _ => Ok(()),
        }
    }

    /// How many storage reads a run-ahead state has answered with a guess so far.
    pub(crate) fn ahead_misses(&self) -> usize {
        self.ahead.as_ref().map_or(0, |(_, _, misses, _)| misses.get())
    }

    /// Answers a run-ahead state's later unfetched reads with `guess`.
    pub(crate) fn ahead_guess(&self, guess: U256) {
        if let Some((_, _, _, current)) = &self.ahead {
            current.set(guess);
        }
    }

    /// The reads collected as missing (empty when not collecting).
    pub fn take_misses(&self) -> Misses {
        let mut misses = self
            .misses
            .as_ref()
            .map(|misses| std::mem::take(&mut *misses.borrow_mut()))
            .unwrap_or_default();
        for (hash, owner) in &mut misses.codes {
            *owner = misses.code_owners.get(hash).copied();
        }
        misses
    }

    /// Records `miss` when collecting and `error` is state that is not local.
    fn collect(&self, error: &TrieError, miss: impl FnOnce(&mut Misses)) -> bool {
        match &self.misses {
            Some(misses) if error.is_unknown() => {
                miss(&mut misses.borrow_mut());
                true
            }
            _ => false,
        }
    }

    fn record(&self, error: impl ToString) -> String {
        self.missing.borrow_mut().get_or_insert_with(|| error.to_string()).clone()
    }

    fn record_trie(&self, error: TrieError) -> String {
        if error.is_unknown() {
            self.unknown.set(true);
        }
        self.record(error)
    }

    /// Whether a failed read needed state this datadir does not hold (a stateless node's
    /// partial state), rather than failing on unreadable data.
    pub fn is_unknown(&self) -> bool {
        self.unknown.get()
    }

    /// The account at `address`.
    pub fn account(&self, address: &Address) -> Result<Option<AccountInfo>, String> {
        if let Some(reads) = &self.reads {
            reads.borrow_mut().accounts.insert(*address);
        }
        if let Some(account) = self.cache.as_ref().and_then(|(cache, generation)| cache.account(*generation, address)) {
            return Ok(account);
        }
        self.check_stop()?;
        match self.view.account(*address) {
            Ok(account) => {
                if let Some((cache, generation)) = &self.cache {
                    cache.put_account(*generation, *address, account);
                }
                if let (Some(misses), Some(account)) = (&self.misses, &account) {
                    misses.borrow_mut().code_owners.insert(account.code_hash, *address);
                }
                Ok(account)
            }
            Err(error) if self.collect(&error, |misses| _ = misses.accounts.insert(*address)) => {
                self.record_trie(error);
                Ok(None)
            }
            Err(error) => Err(self.record_trie(error)),
        }
    }

    /// The value of storage `slot` of `address`.
    pub fn storage(&self, address: &Address, slot: &U256) -> Result<U256, String> {
        if let Some(reads) = &self.reads {
            reads.borrow_mut().storage.entry(*address).or_default().insert(*slot);
        }
        if let Some(value) = self.cache.as_ref().and_then(|(cache, generation)| cache.storage(*generation, address, slot)) {
            return Ok(value);
        }
        self.check_stop()?;
        if let Some((fetches, fetch, misses, guess)) = &self.ahead {
            return Ok(fetches.read(*address, *slot, fetch).unwrap_or_else(|| {
                misses.set(misses.get() + 1);
                guess.get()
            }));
        }
        let started = self.slow.as_ref().map(|_| std::time::Instant::now());
        let read = self.view.storage(*address, *slot);
        if let (Some(slow), Some(started)) = (&self.slow, started) {
            slow.read(started.elapsed());
        }
        match read {
            Ok(value) => {
                if let Some((cache, generation)) = &self.cache {
                    cache.put_storage(*generation, *address, *slot, value);
                }
                Ok(value)
            }
            Err(error)
                if self.collect(&error, |misses| {
                    _ = misses.storage.entry(*address).or_default().insert(*slot)
                }) =>
            {
                self.record_trie(error);
                Ok(U256::ZERO)
            }
            Err(error) => Err(self.record_trie(error)),
        }
    }

    /// The code with hash `hash`.
    pub fn code(&self, hash: &B256) -> Result<Bytes, String> {
        self.bytecode(hash).map(|code| code.original_bytes())
    }

    /// The code with hash `hash`, analyzed for execution. The execution cache keeps it analyzed
    /// across blocks (evm2 keeps it within one).
    pub fn bytecode(&self, hash: &B256) -> Result<Bytecode, String> {
        if let Some(reads) = &self.reads {
            reads.borrow_mut().codes.insert(*hash);
        }
        if let Some(code) = self.cache.as_ref().and_then(|(cache, _)| cache.code(hash)) {
            return Ok(code);
        }
        self.check_stop()?;
        match self.view.code(*hash) {
            Ok(Some(code)) => {
                let code = Bytecode::new_raw(code);
                // Code is addressed by its hash, so it is never stale.
                if let Some((cache, _)) = &self.cache {
                    cache.put_code(*hash, code.clone());
                }
                Ok(code)
            }
            Ok(None) => {
                self.unknown.set(true);
                let error = self.record(format!("missing bytecode {hash}"));
                match &self.misses {
                    Some(misses) => {
                        misses.borrow_mut().codes.insert(*hash, None);
                        Ok(Bytecode::new())
                    }
                    None => Err(error),
                }
            }
            Err(error) if self.collect(&error, |misses| _ = misses.codes.insert(*hash, None)) => {
                self.record_trie(error);
                Ok(Bytecode::new())
            }
            Err(error) => Err(self.record_trie(error)),
        }
    }

    /// The `eth_getProof` proof of `address` and `slots`.
    pub fn proof(&self, address: Address, slots: &[U256]) -> Result<AccountProof, String> {
        self.check_stop()?;
        self.view.proof(address, slots).map_err(|error| self.record_trie(error))
    }

    /// The proof of the account with hashed address `key` and its hashed `slots`: any path, so a
    /// witness can include the nodes along a deleted key's siblings.
    pub fn proof_hashed(&self, key: B256, slots: &[B256]) -> Result<AccountProof, String> {
        self.check_stop()?;
        self.view.proof_hashed(key, slots).map_err(|error| self.record_trie(error))
    }

    /// The trie changes behind the last state root computed after a block on this state, which
    /// [`base_tiger_trie::StateDb::commit_prepared`] reuses when the block is committed.
    pub fn take_prepared(&self) -> Option<PreparedRoot> {
        self.prepared.borrow_mut().take()
    }

    /// Time spent computing state and storage roots on this state, for timing a block's
    /// validation: the rest is execution.
    pub fn root_time(&self) -> std::time::Duration {
        self.root_time.get()
    }

    /// Whether reads go through the cross-block execution cache.
    pub fn is_cached(&self) -> bool {
        self.cache.is_some()
    }

    /// The hash of ancestor block `number`.
    pub fn block_hash(&self, number: u64) -> Result<B256, String> {
        if let Some(reads) = &self.reads {
            reads.borrow_mut().block_numbers.insert(number);
        }
        self.block_hashes.get(&number).copied().ok_or_else(|| self.record(format!("missing block hash {number}")))
    }
}

impl ParentState for NodeState<'_> {
    fn database(&self) -> Box<dyn DynDatabase + '_> {
        Box::new(Db::new(NodeDb(self)))
    }

    fn state_root_after(&self, changes: &BlockStateAccumulator) -> Result<B256, String> {
        let started = std::time::Instant::now();
        let changes = block_changes(changes);
        let prepared = self.view.prepare_root(&changes);
        self.root_time.set(self.root_time.get() + started.elapsed());
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                // A deletion can collapse a branch into a sibling no read loaded; the deleted
                // keys let the caller find that sibling in the block's post-state proofs.
                if let (Some(misses), TrieError::MissingNode { .. }) = (&self.misses, &error) {
                    let mut misses = misses.borrow_mut();
                    for (address, account) in &changes.accounts {
                        if account.is_none() {
                            misses.deleted.entry(*address).or_default();
                        }
                    }
                    for (address, slot, value) in &changes.storage {
                        if value.is_zero() {
                            misses.deleted.entry(*address).or_default().insert(*slot);
                        }
                    }
                }
                return Err(self.record(error));
            }
        };
        let root = prepared.root;
        *self.prepared.borrow_mut() = Some(prepared);
        Ok(root)
    }

    fn storage_root_after(
        &self,
        address: Address,
        changes: &BlockStateAccumulator,
    ) -> Result<B256, String> {
        let started = std::time::Instant::now();
        // The block's root, computed just before over the same changes, already hashed them.
        let root = match &*self.prepared.borrow() {
            Some(prepared) => self.view.storage_root_after_hashed(address, prepared.hashed()),
            None => self.view.storage_root_after(address, &block_changes(changes)),
        };
        self.root_time.set(self.root_time.get() + started.elapsed());
        root.map_err(|error| {
            self.collect(&error, |misses| _ = misses.accounts.insert(address));
            self.record(error)
        })
    }

    fn missing(&self) -> Option<String> {
        self.missing.borrow().clone()
    }

    fn reads(&self) -> Option<&RefCell<crate::Reads>> {
        self.reads.as_ref()
    }
}

/// An error reading the node's state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateReadError(pub String);

impl core::fmt::Display for StateReadError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StateReadError {}

/// The evm2 database over a [`NodeState`].
#[derive(Debug)]
pub struct NodeDb<'s, 'd>(pub &'s NodeState<'d>);

impl Database for NodeDb<'_, '_> {
    type Error = StateReadError;

    fn get_account(&mut self, address: &Address) -> Result<Option<EvmAccount>, StateReadError> {
        Ok(self.0.account(address).map_err(StateReadError)?.map(|account| EvmAccount {
            balance: account.balance,
            nonce: account.nonce,
            code_hash: account.code_hash,
            code: None,
            ..EvmAccount::default()
        }))
    }

    fn get_code_by_hash(&mut self, code_hash: &B256) -> Result<Bytecode, StateReadError> {
        self.0.bytecode(code_hash).map_err(StateReadError)
    }

    fn get_storage(&mut self, address: &Address, key: &U256) -> Result<U256, StateReadError> {
        self.0.storage(address, key).map_err(StateReadError)
    }

    fn get_block_hash(&mut self, number: &U256) -> Result<B256, StateReadError> {
        self.0.block_hash(number.saturating_to()).map_err(StateReadError)
    }
}
