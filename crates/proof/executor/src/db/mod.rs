//! This module contains an implementation of an in-memory Trie DB for [`revm`], that allows for
//! incremental updates through fetching node preimages on the fly during execution.

use alloc::{string::ToString, vec::Vec};

use alloy_consensus::{EMPTY_ROOT_HASH, Header, Sealable, Sealed};
use alloy_primitives::{Address, B256, U256, keccak256};
use alloy_rlp::{Decodable, Encodable};
use alloy_trie::{Nibbles, TrieAccount};
use base_proof_mpt::{OpenMode, TrieHinter, TrieNode, TrieNodeError};
use revm::{
    Database,
    database::{BundleState, states::StorageSlot},
    primitives::{BLOCK_HASH_HISTORY, HashMap},
    state::{AccountInfo, Bytecode},
};

use crate::errors::{TrieDBError, TrieDBResult};

mod traits;
pub use traits::{NoopTrieDBProvider, TrieDBProvider};

/// A Trie DB that caches open state in-memory.
///
/// When accounts that don't already exist within the cached [`TrieNode`] are queried, the database
/// fetches the preimages of the trie nodes on the path to the account using the `PreimageFetcher`
/// (`F` generic). This allows for data to be fetched in a verifiable manner given an initial
/// trusted state root as it is needed during execution.
///
/// The [`TrieDB`] is intended to be wrapped by a [`State`], which is then used by [`revm`] to
/// capture state transitions during block execution.
///
/// [`State`]: revm::database::State
#[derive(Debug, Clone)]
pub struct TrieDB<F, H>
where
    F: TrieDBProvider,
    H: TrieHinter,
{
    /// The [`TrieNode`] representation of the root node.
    root_node: TrieNode,
    /// Storage roots of accounts within the trie.
    storage_roots: HashMap<Address, TrieNode>,
    /// The parent block hash of the current block.
    parent_block_header: Sealed<Header>,
    /// Ancestors of the parent block header fetched by [`Database::block_hash`], ordered from the
    /// parent's parent backwards. Bounded by [`BLOCK_HASH_HISTORY`] and cleared whenever the
    /// parent block header changes.
    ancestors: Vec<Sealed<Header>>,
    /// The [`TrieDBProvider`]
    pub fetcher: F,
    /// The [`TrieHinter`]
    pub hinter: H,
}

impl<F, H> TrieDB<F, H>
where
    F: TrieDBProvider,
    H: TrieHinter,
{
    /// Creates a new [`TrieDB`] with the given root node.
    pub fn new(parent_block_header: Sealed<Header>, fetcher: F, hinter: H) -> Self {
        Self {
            root_node: TrieNode::new_blinded(parent_block_header.state_root),
            storage_roots: Default::default(),
            parent_block_header,
            ancestors: Vec::new(),
            fetcher,
            hinter,
        }
    }

    /// Returns the mapping of [Address]es to storage roots.
    pub const fn storage_roots(&self) -> &HashMap<Address, TrieNode> {
        &self.storage_roots
    }

    /// Returns a reference to the current parent block header of the trie DB.
    pub const fn parent_block_header(&self) -> &Sealed<Header> {
        &self.parent_block_header
    }

    /// Sets the parent block header of the trie DB. Should be called after a block has been
    /// executed and the Header has been created.
    ///
    /// ## Takes
    /// - `parent_block_header`: The parent block header of the current block.
    pub fn set_parent_block_header(&mut self, parent_block_header: Sealed<Header>) {
        self.parent_block_header = parent_block_header;
        self.ancestors.clear();
    }

    /// Applies a [`BundleState`] changeset to the [`TrieNode`] and recomputes the state root hash.
    ///
    /// ## Takes
    /// - `bundle`: The [`BundleState`] changeset to apply to the trie DB.
    ///
    /// ## Returns
    /// - `Ok(B256)`: The new state root hash of the trie DB.
    /// - `Err(_)`: If the state root hash could not be computed.
    pub fn state_root(&mut self, bundle: &BundleState) -> TrieDBResult<B256> {
        debug!(target: "client_executor", "Recomputing state root");

        // Update the accounts in the trie with the changeset.
        self.update_accounts(bundle)?;

        // Recompute the root hash of the trie.
        let root = self.root_node.blind();

        debug!(
            target: "client_executor",
            "Recomputed state root: {root}",
        );

        // Extract the new state root from the root node.
        Ok(root)
    }

    /// Fetches the [`TrieAccount`] of an account from the trie DB.
    ///
    /// ## Takes
    /// - `address`: The address of the account.
    ///
    /// ## Returns
    /// - `Ok(Some(TrieAccount))`: The [`TrieAccount`] of the account.
    /// - `Ok(None)`: If the account does not exist in the trie.
    /// - `Err(_)`: If the account could not be fetched.
    pub fn get_trie_account(
        &mut self,
        address: &Address,
        block_number: u64,
    ) -> TrieDBResult<Option<TrieAccount>> {
        self.read_trie_account(address, block_number, OpenMode::RetainCommitments)
    }

    /// Fetches the [`TrieAccount`] of an account from the trie DB, like
    /// [`TrieDB::get_trie_account`], without retaining the commitments of the trie nodes the read
    /// opens. See [`TrieNode::open_unsealed`].
    ///
    /// Use it only for reads after the trie's last seal: a later [`TrieDB::state_root`] rehashes
    /// every node this read opened.
    pub fn get_trie_account_unsealed(
        &mut self,
        address: &Address,
        block_number: u64,
    ) -> TrieDBResult<Option<TrieAccount>> {
        self.read_trie_account(address, block_number, OpenMode::DropCommitments)
    }

    /// Hints and reads the [`TrieAccount`] of an account, opening the state trie as `mode` says.
    fn read_trie_account(
        &mut self,
        address: &Address,
        block_number: u64,
        mode: OpenMode,
    ) -> TrieDBResult<Option<TrieAccount>> {
        // Send a hint to the host to fetch the account proof.
        self.hinter
            .hint_account_proof(*address, block_number)
            .map_err(|e| TrieDBError::Provider(e.to_string()))?;

        // Fetch the account from the trie.
        let hashed_address_nibbles = Nibbles::unpack(keccak256(address.as_slice()));
        let trie_account_rlp =
            self.root_node.open_with_mode(&hashed_address_nibbles, &self.fetcher, mode)?;
        let Some(trie_account_rlp) = trie_account_rlp else {
            return Ok(None);
        };

        // Decode the trie account from the RLP bytes.
        TrieAccount::decode(&mut trie_account_rlp.as_ref())
            .map_err(TrieNodeError::RLPError)
            .map_err(Into::into)
            .map(Some)
    }

    /// Modifies the accounts in the storage trie with the given [`BundleState`] changeset.
    ///
    /// ## Takes
    /// - `bundle`: The [`BundleState`] changeset to apply to the trie DB.
    ///
    /// ## Returns
    /// - `Ok(())` if the accounts were successfully updated.
    /// - `Err(_)` if the accounts could not be updated.
    fn update_accounts(&mut self, bundle: &BundleState) -> TrieDBResult<()> {
        // Sort the storage keys prior to applying the changeset, to ensure that the order of
        // application is deterministic between runs.
        let mut sorted_state =
            bundle.state().iter().map(|(k, v)| (k, keccak256(*k), v)).collect::<Vec<_>>();
        sorted_state.sort_by_key(|(_, hashed_addr, _)| *hashed_addr);

        for (address, hashed_address, bundle_account) in sorted_state {
            if bundle_account.status.is_not_modified() {
                continue;
            }

            // Compute the path to the account in the trie.
            let account_path = Nibbles::unpack(hashed_address.as_slice());

            // If the account was destroyed, always wipe its cached storage trie. Only delete the
            // account leaf when it is gone at end of block; for DestroyedChanged accounts, fall
            // through to overwrite the leaf in place so we never collapse a 2-child branch and
            // unblind an untouched sibling that the execution witness omits.
            let maybe_account_info = bundle_account.account_info();
            if bundle_account.was_destroyed() {
                self.storage_roots.remove(address);
                if maybe_account_info.is_none() {
                    match self.root_node.delete(&account_path, &self.fetcher) {
                        Ok(()) | Err(TrieNodeError::KeyNotFound) => {}
                        Err(e) => return Err(e.into()),
                    }
                    continue;
                }
            }

            let account_info = maybe_account_info.ok_or(TrieDBError::MissingAccountInfo)?;

            let mut trie_account = TrieAccount {
                balance: account_info.balance,
                nonce: account_info.nonce,
                code_hash: account_info.code_hash,
                ..Default::default()
            };

            // Update the account's storage root
            let acc_storage_root = self
                .storage_roots
                .entry(*address)
                .or_insert_with(|| TrieNode::new_blinded(EMPTY_ROOT_HASH));

            // Sort the hashed storage keys prior to applying the changeset, to ensure that the
            // order of application is deterministic between runs.
            let mut sorted_storage = bundle_account
                .storage
                .iter()
                .map(|(k, v)| (keccak256(k.to_be_bytes::<32>()), v))
                .collect::<Vec<_>>();
            sorted_storage.sort_by_key(|(slot, _)| *slot);

            sorted_storage.into_iter().try_for_each(|(hashed_key, value)| {
                Self::change_storage(acc_storage_root, hashed_key, value, &self.fetcher)
            })?;

            // Recompute the account storage root.
            let root = acc_storage_root.blind();
            trie_account.storage_root = root;

            // RLP encode the trie account for insertion.
            let mut account_buf = Vec::with_capacity(trie_account.length());
            trie_account.encode(&mut account_buf);

            // Insert or update the account in the trie.
            self.root_node.insert(&account_path, account_buf.into(), &self.fetcher)?;
        }

        Ok(())
    }

    /// Modifies a storage slot of an account in the Merkle Patricia Trie.
    fn change_storage(
        storage_root: &mut TrieNode,
        hashed_key: B256,
        value: &StorageSlot,
        fetcher: &F,
    ) -> TrieDBResult<()> {
        if !value.is_changed() {
            return Ok(());
        }

        let hashed_slot_key = Nibbles::unpack(hashed_key.as_slice());
        if value.present_value.is_zero() {
            // Prune the slot; tolerate a no-op delete (e.g. zeroing write after a
            // DestroyedChanged storage wipe leaves an empty trie).
            match storage_root.delete(&hashed_slot_key, fetcher) {
                Ok(()) | Err(TrieNodeError::KeyNotFound) => {}
                Err(e) => return Err(e.into()),
            }
        } else {
            // RLP encode the storage slot value and update the trie.
            let mut rlp_buf = Vec::with_capacity(value.present_value.length());
            value.present_value.encode(&mut rlp_buf);
            storage_root.insert(&hashed_slot_key, rlp_buf.into(), fetcher)?;
        }

        Ok(())
    }
}

impl<F, H> Database for TrieDB<F, H>
where
    F: TrieDBProvider,
    H: TrieHinter,
{
    type Error = TrieDBError;

    fn basic(&mut self, address: Address) -> Result<Option<AccountInfo>, Self::Error> {
        // Fetch the account from the trie.
        let Some(trie_account) =
            self.get_trie_account(&address, self.parent_block_header.number)?
        else {
            // If the account does not exist in the trie, return `Ok(None)`.
            return Ok(None);
        };

        // Insert the account's storage root into the cache.
        self.storage_roots.insert(address, TrieNode::new_blinded(trie_account.storage_root));

        // Return a partial DB account. The storage and code are not loaded out-right, and are
        // loaded optimistically in the `Database` + `DatabaseRef` trait implementations.
        Ok(Some(AccountInfo {
            balance: trie_account.balance,
            nonce: trie_account.nonce,
            code_hash: trie_account.code_hash,
            code: None,
            account_id: None,
        }))
    }

    fn code_by_hash(&mut self, code_hash: B256) -> Result<Bytecode, Self::Error> {
        self.fetcher
            .bytecode_by_hash(code_hash)
            .map(Bytecode::new_raw)
            .map_err(|e| TrieDBError::Provider(e.to_string()))
    }

    fn storage(&mut self, address: Address, index: U256) -> Result<U256, Self::Error> {
        // Send a hint to the host to fetch the storage proof.
        self.hinter
            .hint_storage_proof(address, index, self.parent_block_header.number)
            .map_err(|e| TrieDBError::Provider(e.to_string()))?;

        // Fetch the account's storage root from the cache. If storage is being accessed, the
        // account should have been loaded into the cache by the `basic` method. If the account was
        // non-existing, the storage root will not be present.
        match self.storage_roots.get_mut(&address) {
            None => {
                // If the storage root for the account does not exist, return zero.
                Ok(U256::ZERO)
            }
            Some(storage_root) => {
                // Fetch the storage slot from the trie.
                let hashed_slot_key = keccak256(index.to_be_bytes::<32>().as_slice());
                match storage_root.open(&Nibbles::unpack(hashed_slot_key), &self.fetcher)? {
                    Some(slot_value) => {
                        // Decode the storage slot value.
                        let int_slot = U256::decode(&mut slot_value.as_ref())
                            .map_err(TrieNodeError::RLPError)?;
                        Ok(int_slot)
                    }
                    None => {
                        // If the storage slot does not exist, return zero.
                        Ok(U256::ZERO)
                    }
                }
            }
        }
    }

    fn block_hash(&mut self, block_number: u64) -> Result<B256, Self::Error> {
        let parent_number = self.parent_block_header.number;

        // Check if the block number is in range. If not, we can fail early.
        if block_number > parent_number || parent_number - block_number > BLOCK_HASH_HISTORY {
            return Ok(B256::default());
        }

        // Resolves the hash from a header on the walk once the walk has reached the target. The
        // target's hash is never taken from its child's parent hash: the target header itself is
        // always fetched, so the witness carries the same preimages older proof programs read.
        let resolve =
            |header: &Sealed<Header>| (header.number <= block_number).then(|| header.hash());

        // Reuse the ancestors walked by earlier lookups before fetching any new ones.
        if let Some(hash) =
            core::iter::once(&self.parent_block_header).chain(&self.ancestors).find_map(resolve)
        {
            return Ok(hash);
        }

        // Continue the walk from the deepest known ancestor, remembering each fetched header.
        let mut parent_hash =
            self.ancestors.last().unwrap_or(&self.parent_block_header).parent_hash;
        loop {
            let header = self
                .fetcher
                .header_by_hash(parent_hash)
                .map_err(|e| TrieDBError::Provider(e.to_string()))?
                .seal_slow();
            let resolved = resolve(&header);
            parent_hash = header.parent_hash;
            if self.ancestors.len() < BLOCK_HASH_HISTORY as usize {
                self.ancestors.push(header);
            }
            if let Some(hash) = resolved {
                return Ok(hash);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::{
        collections::{BTreeMap, BTreeSet},
        format,
        string::String,
    };
    use core::cell::{Cell, RefCell};

    use alloy_primitives::{Bytes, U256, b256};
    use alloy_trie::KECCAK_EMPTY;
    use base_proof_mpt::{NoopTrieHinter, NoopTrieProvider, TrieProvider};
    use revm::database::{AccountStatus, BundleAccount, states::StorageSlot as RvmStorageSlot};

    use super::*;
    use crate::PreimageProvider;

    fn new_test_db() -> TrieDB<NoopTrieDBProvider, NoopTrieHinter> {
        TrieDB::new(Header::default().seal_slow(), NoopTrieDBProvider, NoopTrieHinter)
    }

    #[test]
    fn test_trie_db_storage_roots() {
        let db = new_test_db();
        let storage_roots = db.storage_roots();
        assert!(storage_roots.is_empty());
    }

    #[test]
    fn test_block_hash_above_range() {
        let mut db = new_test_db();
        db.parent_block_header = Header { number: 10, ..Default::default() }.seal_slow();
        let block_number = 11;
        let block_hash = db.block_hash(block_number).unwrap();
        assert_eq!(block_hash, B256::default());
    }

    #[test]
    fn test_block_hash_below_range() {
        let mut db = new_test_db();
        db.parent_block_header =
            Header { number: BLOCK_HASH_HISTORY + 10, ..Default::default() }.seal_slow();
        let block_number = 0;
        let block_hash = db.block_hash(block_number).unwrap();
        assert_eq!(block_hash, B256::default());
    }

    #[test]
    fn test_block_hash_provider_missing_hash() {
        let mut db = new_test_db();
        db.parent_block_header = Header { number: 10, ..Default::default() }.seal_slow();
        let block_number = 5;
        let block_hash = db.block_hash(block_number).unwrap();
        assert_eq!(
            block_hash,
            b256!("78dec18c6d7da925bbe773c315653cdc70f6444ed6c1de9ac30bdb36cff74c3b")
        );
    }

    /// Serves headers from an in-memory chain and records the hash of every `header_by_hash` call.
    #[derive(Debug, Default)]
    struct CountingHeaderProvider {
        headers: HashMap<B256, Header>,
        header_fetches: Cell<usize>,
        fetched_hashes: RefCell<Vec<B256>>,
        fail_fetches: Cell<bool>,
    }

    impl TrieProvider for CountingHeaderProvider {
        type Error = String;

        fn trie_node_by_hash(&self, _key: B256) -> Result<TrieNode, Self::Error> {
            Ok(TrieNode::Empty)
        }
    }

    impl TrieDBProvider for CountingHeaderProvider {
        fn bytecode_by_hash(&self, _code_hash: B256) -> Result<Bytes, Self::Error> {
            Ok(Bytes::default())
        }

        fn header_by_hash(&self, hash: B256) -> Result<Header, Self::Error> {
            self.header_fetches.set(self.header_fetches.get() + 1);
            self.fetched_hashes.borrow_mut().push(hash);
            if self.fail_fetches.get() {
                return Err("header unavailable".to_string());
            }
            self.headers.get(&hash).cloned().ok_or_else(|| "unknown header".to_string())
        }
    }

    /// Builds a linked chain of headers numbered `0..=tip`, tagged with `salt` so that chains
    /// built with different salts have different hashes. Returns the headers indexed by number.
    fn build_chain(tip: u64, salt: u64) -> Vec<Sealed<Header>> {
        let mut chain: Vec<Sealed<Header>> = Vec::new();
        for number in 0..=tip {
            let parent_hash = chain.last().map(|parent| parent.hash()).unwrap_or_default();
            chain.push(
                Header { number, parent_hash, timestamp: salt, ..Default::default() }.seal_slow(),
            );
        }
        chain
    }

    fn chain_db(chain: &[Sealed<Header>]) -> TrieDB<CountingHeaderProvider, NoopTrieHinter> {
        let provider = CountingHeaderProvider {
            headers: chain.iter().map(|h| (h.hash(), h.inner().clone())).collect(),
            ..Default::default()
        };
        TrieDB::new(chain.last().unwrap().clone(), provider, NoopTrieHinter)
    }

    #[test]
    fn test_block_hash_fetches_each_ancestor_at_most_once() {
        let tip = BLOCK_HASH_HISTORY + 44;
        let chain = build_chain(tip, 0);
        let depths: Vec<u64> = (1..=BLOCK_HASH_HISTORY).collect();
        let descending = depths.clone();
        let ascending: Vec<u64> = depths.iter().rev().copied().collect();
        // 97 is coprime with 256, so this visits every depth exactly once in a scrambled order.
        let scrambled: Vec<u64> =
            (0..BLOCK_HASH_HISTORY).map(|i| (i * 97) % BLOCK_HASH_HISTORY + 1).collect();

        for order in [descending, ascending, scrambled] {
            let mut db = chain_db(&chain);
            for depth in order {
                let number = tip - depth;
                assert_eq!(db.block_hash(number).unwrap(), chain[number as usize].hash());
            }
            // Each of the 256 ancestors in range is fetched at most once, whatever the order.
            assert!(
                db.fetcher.header_fetches.get() <= BLOCK_HASH_HISTORY as usize,
                "header fetches: {}",
                db.fetcher.header_fetches.get()
            );
        }
    }

    #[test]
    fn test_block_hash_fetches_target_header() {
        let tip = BLOCK_HASH_HISTORY + 44;
        let chain = build_chain(tip, 4);

        // A lookup of block n must read header n itself, so the witness carries the same
        // preimages that older proof programs read when they replay it.
        let mut db = chain_db(&chain);
        let target = tip - 1;
        assert_eq!(db.block_hash(target).unwrap(), chain[target as usize].hash());
        assert_eq!(*db.fetcher.fetched_hashes.borrow(), [chain[target as usize].hash()]);

        // A full sweep of the history reads exactly the 256 ancestor headers.
        let mut db = chain_db(&chain);
        for number in tip - BLOCK_HASH_HISTORY..tip {
            assert_eq!(db.block_hash(number).unwrap(), chain[number as usize].hash());
        }
        let fetched: BTreeSet<B256> = db.fetcher.fetched_hashes.borrow().iter().copied().collect();
        let expected: BTreeSet<B256> = chain[(tip - BLOCK_HASH_HISTORY) as usize..tip as usize]
            .iter()
            .map(|h| h.hash())
            .collect();
        assert_eq!(fetched, expected);
    }

    #[test]
    fn test_block_hash_follows_new_parent_header() {
        let tip = 40;
        let first = build_chain(tip, 1);
        let second = build_chain(tip, 2);
        let mut db = chain_db(&first);
        db.fetcher.headers.extend(second.iter().map(|h| (h.hash(), h.inner().clone())));
        for number in 0..tip {
            assert_eq!(db.block_hash(number).unwrap(), first[number as usize].hash());
        }

        db.set_parent_block_header(second.last().unwrap().clone());
        for number in 0..=tip {
            assert_eq!(db.block_hash(number).unwrap(), second[number as usize].hash());
        }
    }

    #[test]
    fn test_block_hash_fetch_error_is_returned_and_retried() {
        let tip = 20;
        let chain = build_chain(tip, 3);
        let mut db = chain_db(&chain);
        assert_eq!(db.block_hash(tip - 3).unwrap(), chain[tip as usize - 3].hash());

        db.fetcher.fail_fetches.set(true);
        assert!(matches!(db.block_hash(5), Err(TrieDBError::Provider(_))));

        db.fetcher.fail_fetches.set(false);
        for number in 0..tip {
            assert_eq!(db.block_hash(number).unwrap(), chain[number as usize].hash());
        }
    }

    fn bundle_with_account(address: Address, account: BundleAccount) -> BundleState {
        let mut state = revm::primitives::HashMap::default();
        state.insert(address, account);
        BundleState { state, ..Default::default() }
    }

    // Pre-populate the trie with a live account so that subsequent destroy bundles have
    // something to delete (TrieNode::delete errors on a missing key).
    fn insert_account(db: &mut TrieDB<NoopTrieDBProvider, NoopTrieHinter>, address: Address) {
        let account = BundleAccount::new(
            None,
            Some(AccountInfo { balance: U256::from(100u64), ..Default::default() }),
            Default::default(),
            AccountStatus::InMemoryChange,
        );
        db.state_root(&bundle_with_account(address, account)).unwrap();
    }

    // A destroyed account (info = None) that already lived in the parent trie must be
    // removed from the state root for every revm status that maps to "account is gone".
    #[test]
    fn test_destroyed_accounts_removed_from_trie() {
        for status in [AccountStatus::Destroyed, AccountStatus::DestroyedAgain] {
            let mut db = new_test_db();
            let address = Address::repeat_byte(0x01);
            insert_account(&mut db, address);

            let root = db
                .state_root(&bundle_with_account(
                    address,
                    BundleAccount::new(
                        Some(AccountInfo::default()),
                        None,
                        Default::default(),
                        status,
                    ),
                ))
                .unwrap();
            assert_eq!(root, EMPTY_ROOT_HASH, "{status:?} account must not appear in trie");
        }
    }

    // A DestroyedChanged account (destroyed then given a new balance) must appear in the state
    // root with its new state.
    #[test]
    fn test_destroyed_changed_account_reinserted() {
        let mut db = new_test_db();
        let address = Address::repeat_byte(0x02);
        insert_account(&mut db, address);

        let new_info =
            AccountInfo { balance: U256::from(1_000_000_000_000_000_000u64), ..Default::default() };
        let root = db
            .state_root(&bundle_with_account(
                address,
                BundleAccount::new(
                    Some(AccountInfo::default()),
                    Some(new_info),
                    Default::default(),
                    AccountStatus::DestroyedChanged,
                ),
            ))
            .unwrap();
        assert_ne!(root, EMPTY_ROOT_HASH, "DestroyedChanged account must be re-inserted into trie");
    }

    // A DestroyedChanged account with new storage slots must have those slots present in the
    // trie — this exercises the or_insert_with(EMPTY_ROOT_HASH) + storage loop path and
    // confirms the old storage is wiped and only new slots survive.
    #[test]
    fn test_destroyed_changed_account_storage_wiped_and_reinserted() {
        let mut db = new_test_db();
        let address = Address::repeat_byte(0x04);
        insert_account(&mut db, address);

        // Re-create the account with one new storage slot.
        let mut storage = revm::primitives::HashMap::default();
        let slot_key = U256::from(1u64);
        storage.insert(slot_key, RvmStorageSlot::new_changed(U256::ZERO, U256::from(42u64)));
        let new_info =
            AccountInfo { balance: U256::from(1_000_000_000_000_000_000u64), ..Default::default() };
        let root = db
            .state_root(&bundle_with_account(
                address,
                BundleAccount::new(
                    Some(AccountInfo::default()),
                    Some(new_info),
                    storage,
                    AccountStatus::DestroyedChanged,
                ),
            ))
            .unwrap();
        assert_ne!(
            root, EMPTY_ROOT_HASH,
            "DestroyedChanged account with storage must appear in trie"
        );
    }

    // A DestroyedChanged account that was never in the parent trie (e.g. CREATE+SELFDESTRUCT+
    // re-CREATE in a single block) must not fail when the delete is a no-op.
    #[test]
    fn test_destroyed_changed_new_account_never_in_trie() {
        let mut db = new_test_db();
        let address = Address::repeat_byte(0x05);
        // No insert_account — this address has never existed in the parent trie.

        let new_info =
            AccountInfo { balance: U256::from(1_000_000_000_000_000_000u64), ..Default::default() };
        let root = db
            .state_root(&bundle_with_account(
                address,
                BundleAccount::new(
                    None,
                    Some(new_info),
                    Default::default(),
                    AccountStatus::DestroyedChanged,
                ),
            ))
            .unwrap();
        assert_ne!(
            root, EMPTY_ROOT_HASH,
            "DestroyedChanged account never in parent trie must be re-inserted"
        );
    }

    // A zeroing storage write on a DestroyedChanged account must tolerate the
    // post-wipe empty storage trie.
    #[test]
    fn test_destroyed_changed_account_zeroing_storage_on_empty_trie() {
        let mut db = new_test_db();
        let address = Address::repeat_byte(0x08);
        insert_account(&mut db, address);

        let mut storage = revm::primitives::HashMap::default();
        storage.insert(U256::from(1u64), RvmStorageSlot::new_changed(U256::from(5u64), U256::ZERO));
        let new_info =
            AccountInfo { balance: U256::from(1_000_000_000_000_000_000u64), ..Default::default() };
        let root = db
            .state_root(&bundle_with_account(
                address,
                BundleAccount::new(
                    Some(AccountInfo::default()),
                    Some(new_info),
                    storage,
                    AccountStatus::DestroyedChanged,
                ),
            ))
            .unwrap();
        assert_ne!(
            root, EMPTY_ROOT_HASH,
            "DestroyedChanged account with a zeroing storage write must not abort state_root",
        );
    }

    // A destroyed account whose address was never written to the parent trie (e.g.
    // CREATE+SELFDESTRUCT within a single block) must not abort state_root when the
    // delete is a no-op, for every revm status that maps to "account is gone".
    #[test]
    fn test_destroyed_accounts_never_in_trie() {
        for status in [AccountStatus::Destroyed, AccountStatus::DestroyedAgain] {
            let mut db = new_test_db();
            let address = Address::repeat_byte(0x06);

            let root = db
                .state_root(&bundle_with_account(
                    address,
                    BundleAccount::new(None, None, Default::default(), status),
                ))
                .unwrap();
            assert_eq!(root, EMPTY_ROOT_HASH, "fresh {status:?} account must not appear in trie");
        }
    }

    fn storage_leaves(slots: &BTreeMap<U256, U256>) -> BTreeMap<B256, Vec<u8>> {
        slots
            .iter()
            .map(|(slot, value)| (keccak256(slot.to_be_bytes::<32>()), alloy_rlp::encode(value)))
            .collect()
    }

    /// Computes the state root of `accounts` from scratch, adding its nodes to `provider`.
    fn build_state(
        accounts: &BTreeMap<Address, (u64, BTreeMap<U256, U256>)>,
        provider: &mut PreimageProvider,
    ) -> B256 {
        let mut leaves = BTreeMap::new();
        for (address, (balance, slots)) in accounts {
            let account = TrieAccount {
                nonce: 1,
                balance: U256::from(*balance),
                storage_root: provider.add_trie(&storage_leaves(slots)),
                code_hash: KECCAK_EMPTY,
            };
            leaves.insert(keccak256(address), alloy_rlp::encode(account));
        }
        provider.add_trie(&leaves)
    }

    // Reading every account and slot before sealing must not change the state root: it must equal
    // the root of the post-state built from scratch.
    #[test]
    fn test_state_root_after_reads_matches_post_state_from_scratch() {
        let mut accounts = (1..=40u8)
            .map(|i| {
                let slots = (0..12u64).map(|s| (U256::from(s), U256::from(s * 1000 + 1))).collect();
                (Address::repeat_byte(i), (u64::from(i) * 10, slots))
            })
            .collect::<BTreeMap<_, _>>();
        let mut provider = PreimageProvider::default();
        let parent_root = build_state(&accounts, &mut provider);
        let parent = Header { state_root: parent_root, ..Default::default() }.seal_slow();
        let mut db = TrieDB::new(parent, provider, NoopTrieHinter);

        for (address, (_, slots)) in &accounts {
            db.basic(*address).unwrap().unwrap();
            for slot in slots.keys() {
                db.storage(*address, *slot).unwrap();
            }
        }
        assert_eq!(db.state_root(&BundleState::default()).unwrap(), parent_root);

        // Balance-only change (storage read only), one slot updated, one slot cleared, and one
        // account destroyed.
        let info = |balance: u64| AccountInfo {
            balance: U256::from(balance),
            nonce: 1,
            code_hash: KECCAK_EMPTY,
            ..Default::default()
        };
        let mut state = revm::primitives::HashMap::default();
        state.insert(
            Address::repeat_byte(3),
            BundleAccount::new(
                Some(info(30)),
                Some(info(31)),
                Default::default(),
                AccountStatus::Changed,
            ),
        );
        let mut storage = revm::primitives::HashMap::default();
        storage.insert(U256::from(4), RvmStorageSlot::new_changed(U256::from(4001), U256::from(7)));
        storage.insert(U256::from(5), RvmStorageSlot::new_changed(U256::from(5001), U256::ZERO));
        state.insert(
            Address::repeat_byte(9),
            BundleAccount::new(Some(info(90)), Some(info(90)), storage, AccountStatus::Changed),
        );
        state.insert(
            Address::repeat_byte(20),
            BundleAccount::new(Some(info(200)), None, Default::default(), AccountStatus::Destroyed),
        );
        let root = db.state_root(&BundleState { state, ..Default::default() }).unwrap();

        accounts.get_mut(&Address::repeat_byte(3)).unwrap().0 = 31;
        let slots = &mut accounts.get_mut(&Address::repeat_byte(9)).unwrap().1;
        slots.insert(U256::from(4), U256::from(7));
        slots.remove(&U256::from(5));
        accounts.remove(&Address::repeat_byte(20));
        assert_eq!(root, build_state(&accounts, &mut PreimageProvider::default()));
    }

    // An account read after the trie is sealed must not keep the commitments of the nodes it
    // opens, including nodes an earlier execution read opened with their commitments.
    #[test]
    fn test_unsealed_account_read_after_seal_drops_commitments_on_its_path() {
        fn path_keeps_commitment(mut node: &TrieNode, mut path: Nibbles) -> bool {
            loop {
                match node {
                    TrieNode::Blinded(blinded) if blinded.opened().is_some() => return true,
                    TrieNode::Branch { stack } => {
                        node = &stack[path.get(0).unwrap() as usize];
                        path = path.slice(1..);
                    }
                    TrieNode::Extension { prefix, node: child } => {
                        path = path.slice(prefix.len()..);
                        node = child;
                    }
                    _ => return false,
                }
            }
        }

        let accounts = (1..=40u8)
            .map(|i| (Address::repeat_byte(i), (u64::from(i), BTreeMap::new())))
            .collect::<BTreeMap<_, _>>();
        let mut provider = PreimageProvider::default();
        let parent_root = build_state(&accounts, &mut provider);
        let parent = Header { state_root: parent_root, ..Default::default() }.seal_slow();
        let mut db = TrieDB::new(parent, provider, NoopTrieHinter);

        let executed = Address::repeat_byte(7);
        let unread = Address::repeat_byte(33);
        db.basic(executed).unwrap().unwrap();
        assert_eq!(db.state_root(&BundleState::default()).unwrap(), parent_root);

        for address in [executed, unread] {
            let account = db.get_trie_account_unsealed(&address, 0).unwrap().unwrap();
            assert_eq!(account.balance, U256::from(accounts[&address].0));
            let path = Nibbles::unpack(keccak256(address));
            assert!(!path_keeps_commitment(&db.root_node, path), "{address} keeps a commitment");
        }
        assert_eq!(db.state_root(&BundleState::default()).unwrap(), parent_root);
    }

    // A DestroyedChanged account on a 2-child branch must commit with only the nodes on its own
    // path (what a block execution witness holds). Deleting its leaf before re-inserting it
    // collapses the branch and tries to unblind the untouched sibling leaf.
    #[test]
    fn test_destroyed_changed_account_needs_no_sibling_node() {
        struct PathOnlyWitnessProvider {
            nodes: BTreeMap<B256, Bytes>,
            requested: RefCell<Vec<B256>>,
        }

        impl TrieProvider for PathOnlyWitnessProvider {
            type Error = String;

            fn trie_node_by_hash(&self, key: B256) -> Result<TrieNode, Self::Error> {
                self.requested.borrow_mut().push(key);
                let preimage =
                    self.nodes.get(&key).ok_or_else(|| format!("missing preimage for {key}"))?;
                TrieNode::decode(&mut preimage.as_ref()).map_err(|e| format!("{e}"))
            }
        }

        impl TrieDBProvider for PathOnlyWitnessProvider {
            fn bytecode_by_hash(&self, _code_hash: B256) -> Result<Bytes, Self::Error> {
                Ok(Bytes::default())
            }

            fn header_by_hash(&self, _hash: B256) -> Result<Header, Self::Error> {
                Ok(Header::default())
            }
        }

        fn account_rlp(balance: u64, storage_root: B256) -> Bytes {
            let account =
                TrieAccount { balance: U256::from(balance), storage_root, ..Default::default() };
            let mut buf = Vec::new();
            account.encode(&mut buf);
            buf.into()
        }

        fn record_node(node: &TrieNode, out: &mut BTreeMap<B256, Bytes>) -> B256 {
            let mut buf = Vec::new();
            node.encode(&mut buf);
            let hash = keccak256(&buf);
            out.insert(hash, buf.into());
            hash
        }

        let recreated = Address::repeat_byte(0x0a);
        let sibling = Address::repeat_byte(0x0b);
        let recreated_path = Nibbles::unpack(keccak256(recreated));
        let sibling_path = Nibbles::unpack(keccak256(sibling));

        let old_storage_root =
            b256!("1111111111111111111111111111111111111111111111111111111111111111");
        let mut parent_trie = TrieNode::Empty;
        parent_trie
            .insert(&recreated_path, account_rlp(1, old_storage_root), &NoopTrieProvider)
            .unwrap();
        parent_trie
            .insert(&sibling_path, account_rlp(5, EMPTY_ROOT_HASH), &NoopTrieProvider)
            .unwrap();
        let parent_root = parent_trie.blind();

        let TrieNode::Branch { stack } = &parent_trie else {
            panic!("expected root branch for 2 accounts with distinct first nibbles");
        };
        let recreated_nibble = (keccak256(recreated)[0] >> 4) as usize;
        let sibling_nibble = (keccak256(sibling)[0] >> 4) as usize;
        assert_ne!(recreated_nibble, sibling_nibble);
        let sibling_hash = stack[sibling_nibble].blind();

        // Witness holds only nodes on the recreated account's path (root branch + recreated leaf);
        // the untouched sibling leaf is omitted, matching debug_executePayload.
        let mut witness_nodes = BTreeMap::new();
        record_node(&parent_trie, &mut witness_nodes);
        record_node(&stack[recreated_nibble], &mut witness_nodes);
        assert!(!witness_nodes.contains_key(&sibling_hash));

        let mut expected_trie = TrieNode::Empty;
        expected_trie
            .insert(&recreated_path, account_rlp(2, EMPTY_ROOT_HASH), &NoopTrieProvider)
            .unwrap();
        expected_trie
            .insert(&sibling_path, account_rlp(5, EMPTY_ROOT_HASH), &NoopTrieProvider)
            .unwrap();
        let expected_root = expected_trie.blind();

        let mut db = TrieDB::new(
            Header { state_root: parent_root, ..Default::default() }.seal_slow(),
            PathOnlyWitnessProvider { nodes: witness_nodes, requested: RefCell::new(Vec::new()) },
            NoopTrieHinter,
        );
        // Populate `db.storage_roots` with the pre-destruction storage root, matching real execution.
        assert!(db.basic(recreated).unwrap().is_some());
        let bundle = bundle_with_account(
            recreated,
            BundleAccount::new(
                Some(AccountInfo { balance: U256::from(1u64), ..Default::default() }),
                Some(AccountInfo { balance: U256::from(2u64), ..Default::default() }),
                Default::default(),
                AccountStatus::DestroyedChanged,
            ),
        );

        let root = db
            .state_root(&bundle)
            .expect("committing DestroyedChanged account must not require sibling node");
        assert_eq!(root, expected_root);
        let requested = db.fetcher.requested.borrow();
        assert!(!requested.contains(&sibling_hash));
        assert!(!requested.contains(&old_storage_root));
    }
}
