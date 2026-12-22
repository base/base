//! This module contains an implementation of an in-memory Trie DB for EVM2, that allows for
//! incremental updates through fetching node preimages on the fly during execution.

use alloc::{string::ToString, vec::Vec};

use alloy_consensus::{EMPTY_ROOT_HASH, Header, Sealable, Sealed};
use alloy_primitives::{
    Address, B256, U256, keccak256,
    map::{HashMap, hash_map::Entry},
};
use alloy_rlp::{Decodable, Encodable};
use alloy_trie::{Nibbles, TrieAccount};
use base_proof_mpt::{TrieHinter, TrieNode, TrieNodeError};
use evm2::{
    AccountInfo, BlockStateAccumulator,
    block::{
        BundleState,
        bundle_state::{AccountStatus, BundleAccount, StorageSlot},
    },
    bytecode::Bytecode,
    constants::BLOCK_HASH_HISTORY,
    evm::Database,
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
/// The [`TrieDB`] is intended to be wrapped by [`CacheDB`] over [`Db`], which is then used by EVM2
/// to capture state transitions during block execution.
///
/// One [`TrieDB`] can execute consecutive blocks. Once [`TrieDB::state_root`] seals a block and
/// [`TrieDB::set_parent_block_header`] moves to it, the next block reads the nodes that earlier
/// blocks wrote from memory instead of fetching them again. Nodes a block wrote are not in the
/// parent state, so fetching them would add a copy of every rewritten path to the witness for
/// each block. Sealing drops the fetched nodes on the paths the block read, bounding memory by
/// the nodes written in the range: the witness already holds them, so fetching them again adds
/// nothing to it.
///
/// [`CacheDB`]: evm2::evm::CacheDB
/// [`Db`]: evm2::evm::Db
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
    /// Accounts and hashed addresses read from the state trie since the last seal.
    read_accounts: Vec<(Address, B256)>,
    /// Accounts and hashed slot keys read from storage tries since the last seal.
    read_slots: Vec<(Address, B256)>,
    /// The parent block hash of the current block.
    parent_block_header: Sealed<Header>,
    /// Ancestors of the parent block header fetched by [`Database::get_block_hash`], ordered from the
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
            read_accounts: Vec::new(),
            read_slots: Vec::new(),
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

    /// Resets the trie back to the current parent block header's state root, clearing any
    /// in-memory nodes, cached storage tries, read tracking, and ancestor headers.
    pub(crate) fn reset(&mut self) {
        self.root_node = TrieNode::new_blinded(self.parent_block_header.state_root);
        self.storage_roots.clear();
        self.read_accounts.clear();
        self.read_slots.clear();
        self.ancestors.clear();
    }

    /// Materializes the changes needed to reconstruct the trie. EVM2 emits storage-only
    /// changes separately, without repeating unchanged account metadata.
    pub fn bundle(&mut self, changes: &BlockStateAccumulator) -> TrieDBResult<BundleState> {
        let mut bundle = BundleState::default();
        for (address, delta) in changes.accounts() {
            let status = if delta.current.is_none() {
                AccountStatus::Destroyed
            } else {
                AccountStatus::Changed
            };
            bundle.state.insert(
                address,
                BundleAccount::new(
                    delta.original.clone(),
                    delta.current.clone(),
                    Default::default(),
                    status,
                ),
            );
        }
        for address in changes.storage_wipes() {
            match bundle.state.entry(address) {
                Entry::Occupied(mut entry) => {
                    if entry.get().info.is_some() {
                        entry.get_mut().status = AccountStatus::DestroyedChanged;
                    }
                }
                Entry::Vacant(entry) => {
                    if let Some(info) = self.get_account(&address)? {
                        entry.insert(BundleAccount::new(
                            Some(info.clone()),
                            Some(info),
                            Default::default(),
                            AccountStatus::DestroyedChanged,
                        ));
                    }
                }
            }
        }
        for (key, delta) in changes.storage() {
            let account = match bundle.state.entry(key.address()) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let Some(info) = self.get_account(&key.address())? else {
                        continue;
                    };
                    entry.insert(BundleAccount::new(
                        Some(info.clone()),
                        Some(info),
                        Default::default(),
                        AccountStatus::Changed,
                    ))
                }
            };
            // A wipe must reinsert even a value that matches the pre-block value.
            let original = if account.was_destroyed() { U256::ZERO } else { delta.original };
            account.storage.insert(key.key(), StorageSlot::new_changed(original, delta.current));
        }
        Ok(bundle)
    }

    /// Applies a [`BundleState`] changeset to the [`TrieNode`] and recomputes the state root hash.
    ///
    /// Every existing account in `bundle` must have had its account loaded via
    /// [`Database::get_account`] since the last call (either during EVM2 execution or by
    /// [`TrieDB::bundle`]) so that its storage trie is cached. Otherwise this returns
    /// [`TrieDBError::MissingStorageRoot`].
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
        let root = self.root_node.seal();
        self.prune_reads();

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
        // Send a hint to the host to fetch the account proof.
        self.hinter
            .hint_account_proof(*address, block_number)
            .map_err(|e| TrieDBError::Provider(e.to_string()))?;

        // Fetch the account from the trie.
        let hashed_address = keccak256(address.as_slice());
        self.read_accounts.push((*address, hashed_address));
        let hashed_address_nibbles = Nibbles::unpack(hashed_address);
        let Some(trie_account_rlp) = self.root_node.open(&hashed_address_nibbles, &self.fetcher)?
        else {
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
                    // An account absent from the parent state has no leaf to delete. Deleting
                    // anyway would unblind its path, so the next seal would keep it in memory.
                    if bundle_account.original_info.is_some() {
                        match self.root_node.delete(&account_path, &self.fetcher) {
                            Ok(()) | Err(TrieNodeError::KeyNotFound) => {}
                            Err(e) => return Err(e.into()),
                        }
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

            // An existing account that was not destroyed must have its storage trie cached.
            if bundle_account.original_info.is_some()
                && !bundle_account.was_destroyed()
                && !self.storage_roots.contains_key(address)
            {
                return Err(TrieDBError::MissingStorageRoot(*address));
            }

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
            let root = acc_storage_root.seal();
            trie_account.storage_root = root;

            // RLP encode the trie account for insertion.
            let mut account_buf = Vec::with_capacity(trie_account.length());
            trie_account.encode(&mut account_buf);

            // Insert or update the account in the trie.
            self.root_node.insert(&account_path, account_buf.into(), &self.fetcher)?;
        }

        Ok(())
    }

    /// Drops the fetched trie nodes on the paths read since the last seal, then the cached storage
    /// tries of the accounts read that keep no node in memory.
    ///
    /// Dropping a cached storage trie relies on [`Database::get_account`] caching it again before
    /// EVM2 reads or writes the account's storage in a later block.
    fn prune_reads(&mut self) {
        for (_, hashed_address) in &self.read_accounts {
            self.root_node.prune_fetched(&Nibbles::unpack(hashed_address));
        }
        for (address, hashed_slot_key) in self.read_slots.drain(..) {
            if let Some(storage_root) = self.storage_roots.get_mut(&address) {
                storage_root.prune_fetched(&Nibbles::unpack(hashed_slot_key));
            }
        }
        for (address, _) in self.read_accounts.drain(..) {
            if self.storage_roots.get(&address).is_some_and(TrieNode::is_unopened) {
                self.storage_roots.remove(&address);
            }
        }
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

    fn get_account(&mut self, &address: &Address) -> Result<Option<AccountInfo>, Self::Error> {
        // Fetch the account from the trie.
        let Some(trie_account) =
            self.get_trie_account(&address, self.parent_block_header.number)?
        else {
            // If the account does not exist in the trie, return `Ok(None)`.
            return Ok(None);
        };

        // Cache the account's storage root, keeping a storage trie cached by an earlier block when
        // it still commits to that root. Re-blinding it would fetch the nodes that block wrote
        // from the oracle again, adding a copy of every rewritten path to the witness per block.
        if self
            .storage_roots
            .get(&address)
            .is_none_or(|storage_root| storage_root.blind() != trie_account.storage_root)
        {
            self.storage_roots.insert(address, TrieNode::new_blinded(trie_account.storage_root));
        }

        // Return a partial DB account. The storage and code are not loaded out-right, and are
        // loaded optimistically in the `Database` trait implementation.
        Ok(Some(AccountInfo {
            balance: trie_account.balance,
            nonce: trie_account.nonce,
            code_hash: trie_account.code_hash,
            code: None,
            ..Default::default()
        }))
    }

    fn get_code_by_hash(&mut self, &code_hash: &B256) -> Result<Bytecode, Self::Error> {
        self.fetcher
            .bytecode_by_hash(code_hash)
            .map(Bytecode::from_stored)
            .map_err(|e| TrieDBError::Provider(e.to_string()))
    }

    fn get_storage(&mut self, &address: &Address, &index: &U256) -> Result<U256, Self::Error> {
        // EVM2 may request storage without first requesting the account.
        if !self.storage_roots.contains_key(&address) && self.get_account(&address)?.is_none() {
            return Ok(U256::ZERO);
        }
        // Send a hint to the host to fetch the storage proof.
        self.hinter
            .hint_storage_proof(address, index, self.parent_block_header.number)
            .map_err(|e| TrieDBError::Provider(e.to_string()))?;

        // Fetch the account's storage root from the cache. If storage is being accessed, the
        // account should have been loaded into the cache by the `get_account` method. If the
        // account was non-existing, the storage root will not be present.
        match self.storage_roots.get_mut(&address) {
            None => {
                // If the storage root for the account does not exist, return zero.
                Ok(U256::ZERO)
            }
            Some(storage_root) => {
                // Fetch the storage slot from the trie.
                let hashed_slot_key = keccak256(index.to_be_bytes::<32>().as_slice());
                self.read_slots.push((address, hashed_slot_key));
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

    fn get_block_hash(&mut self, number: &U256) -> Result<B256, Self::Error> {
        let block_number = number.saturating_to::<u64>();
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

    use alloy_primitives::{
        Bytes, U256, b256,
        map::{AddressMap, U256Map},
    };
    use alloy_trie::KECCAK_EMPTY;
    use base_proof_mpt::{NoopTrieHinter, NoopTrieProvider, TrieProvider};
    use evm2::evm::{AccountChangeRef, StateChangeSink, StorageChange};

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
        let block_hash = db.get_block_hash(&U256::from(block_number)).unwrap();
        assert_eq!(block_hash, B256::default());
    }

    #[test]
    fn test_block_hash_below_range() {
        let mut db = new_test_db();
        db.parent_block_header =
            Header { number: BLOCK_HASH_HISTORY + 10, ..Default::default() }.seal_slow();
        let block_number = 0;
        let block_hash = db.get_block_hash(&U256::from(block_number)).unwrap();
        assert_eq!(block_hash, B256::default());
    }

    #[test]
    fn test_block_hash_provider_missing_hash() {
        let mut db = new_test_db();
        db.parent_block_header = Header { number: 10, ..Default::default() }.seal_slow();
        let block_number = 5;
        let block_hash = db.get_block_hash(&U256::from(block_number)).unwrap();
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
                assert_eq!(
                    db.get_block_hash(&U256::from(number)).unwrap(),
                    chain[number as usize].hash()
                );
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
        assert_eq!(db.get_block_hash(&U256::from(target)).unwrap(), chain[target as usize].hash());
        assert_eq!(*db.fetcher.fetched_hashes.borrow(), [chain[target as usize].hash()]);

        // A full sweep of the history reads exactly the 256 ancestor headers.
        let mut db = chain_db(&chain);
        for number in tip - BLOCK_HASH_HISTORY..tip {
            assert_eq!(
                db.get_block_hash(&U256::from(number)).unwrap(),
                chain[number as usize].hash()
            );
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
            assert_eq!(
                db.get_block_hash(&U256::from(number)).unwrap(),
                first[number as usize].hash()
            );
        }

        db.set_parent_block_header(second.last().unwrap().clone());
        for number in 0..=tip {
            assert_eq!(
                db.get_block_hash(&U256::from(number)).unwrap(),
                second[number as usize].hash()
            );
        }
    }

    #[test]
    fn test_block_hash_fetch_error_is_returned_and_retried() {
        let tip = 20;
        let chain = build_chain(tip, 3);
        let mut db = chain_db(&chain);
        assert_eq!(
            db.get_block_hash(&U256::from(tip - 3)).unwrap(),
            chain[tip as usize - 3].hash()
        );

        db.fetcher.fail_fetches.set(true);
        assert!(matches!(db.get_block_hash(&U256::from(5)), Err(TrieDBError::Provider(_))));

        db.fetcher.fail_fetches.set(false);
        for number in 0..tip {
            assert_eq!(
                db.get_block_hash(&U256::from(number)).unwrap(),
                chain[number as usize].hash()
            );
        }
    }

    fn bundle_with_account(address: Address, account: BundleAccount) -> BundleState {
        let mut state = AddressMap::default();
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

    #[test]
    fn storage_only_changes_preserve_account_and_reinsert_wiped_slots() {
        let mut db = new_test_db();
        let address = Address::repeat_byte(0x09);
        insert_account(&mut db, address);
        let mut changes = BlockStateAccumulator::new();
        StateChangeSink::storage(
            &mut changes,
            StorageChange { address, key: U256::ONE, original: U256::ZERO, current: U256::ONE },
        )
        .unwrap();
        let bundle = db.bundle(&changes).unwrap();
        let root = db.state_root(&bundle).unwrap();
        assert_eq!(db.get_storage(&address, &U256::ONE).unwrap(), U256::ONE);
        assert_eq!(db.get_account(&address).unwrap().unwrap().balance, U256::from(100));

        let mut changes = BlockStateAccumulator::new();
        changes.storage_wipe(address).unwrap();
        StateChangeSink::storage(
            &mut changes,
            StorageChange { address, key: U256::ONE, original: U256::ONE, current: U256::ONE },
        )
        .unwrap();
        let bundle = db.bundle(&changes).unwrap();
        assert_eq!(db.state_root(&bundle).unwrap(), root);
    }

    // A destroyed account (info = None) that already lived in the parent trie must be
    // removed from the state root for every account status that maps to "account is gone".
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
        let mut storage = U256Map::default();
        let slot_key = U256::from(1u64);
        storage.insert(slot_key, StorageSlot::new_changed(U256::ZERO, U256::from(42u64)));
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

        let mut storage = U256Map::default();
        storage.insert(U256::from(1u64), StorageSlot::new_changed(U256::from(5u64), U256::ZERO));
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
    // delete is a no-op, for every account status that maps to "account is gone".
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

    // Sealing an account created and destroyed within the block must not open the state trie, or
    // the opened nodes would stay in memory for the rest of the range.
    #[test]
    fn test_destroyed_new_account_leaves_state_trie_unopened() {
        let accounts = (1..=8u8)
            .map(|i| (Address::repeat_byte(i), (u64::from(i), BTreeMap::new())))
            .collect::<BTreeMap<_, _>>();
        let mut provider = PreimageProvider::default();
        let parent_root = build_state(&accounts, &mut provider);
        let parent = Header { state_root: parent_root, ..Default::default() }.seal_slow();
        let mut db = TrieDB::new(parent, provider, NoopTrieHinter);

        let bundle = bundle_with_account(
            Address::repeat_byte(0x42),
            BundleAccount::new(None, None, Default::default(), AccountStatus::Destroyed),
        );
        assert_eq!(db.state_root(&bundle).unwrap(), parent_root);
        assert!(db.root_node.is_unopened());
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
            db.get_account(address).unwrap().unwrap();
            for slot in slots.keys() {
                db.get_storage(address, slot).unwrap();
            }
        }
        assert_eq!(db.state_root(&BundleState::default()).unwrap(), parent_root);

        // Balance-only change (storage read only), one slot updated, one slot cleared, and one
        // account destroyed. As EVM2 does, each changed account is loaded after the last seal.
        for i in [3, 9, 20] {
            db.get_account(&Address::repeat_byte(i)).unwrap().unwrap();
        }
        let info = |balance: u64| AccountInfo {
            balance: U256::from(balance),
            nonce: 1,
            code_hash: KECCAK_EMPTY,
            ..Default::default()
        };
        let mut state = AddressMap::default();
        state.insert(
            Address::repeat_byte(3),
            BundleAccount::new(
                Some(info(30)),
                Some(info(31)),
                Default::default(),
                AccountStatus::Changed,
            ),
        );
        let mut storage = U256Map::default();
        storage.insert(U256::from(4), StorageSlot::new_changed(U256::from(4001), U256::from(7)));
        storage.insert(U256::from(5), StorageSlot::new_changed(U256::from(5001), U256::ZERO));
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

    #[test]
    fn test_state_root_rejects_existing_account_without_cached_storage() {
        let address = Address::repeat_byte(1);
        let accounts = BTreeMap::from([(address, (10, BTreeMap::from([(U256::ONE, U256::ONE)])))]);
        let mut provider = PreimageProvider::default();
        let parent_root = build_state(&accounts, &mut provider);
        let parent = Header { state_root: parent_root, ..Default::default() }.seal_slow();
        let mut db = TrieDB::new(parent, provider, NoopTrieHinter);

        let info = AccountInfo { balance: U256::from(11), ..Default::default() };
        let mut state = AddressMap::default();
        state.insert(
            address,
            BundleAccount::new(
                Some(AccountInfo { balance: U256::from(10), ..Default::default() }),
                Some(info),
                Default::default(),
                AccountStatus::Changed,
            ),
        );
        let bundle = BundleState { state, ..Default::default() };
        assert!(matches!(
            db.state_root(&bundle),
            Err(TrieDBError::MissingStorageRoot(missing)) if missing == address
        ));
    }

    /// Serves the nodes of a [`PreimageProvider`], recording the commitment of every node fetched.
    /// Hand-rolled because the tests compare the recorded commitments across blocks, which
    /// `mockall` expectations cannot express concisely.
    #[derive(Debug, Default)]
    struct RecordingProvider {
        preimages: PreimageProvider,
        fetched: RefCell<Vec<B256>>,
    }

    impl RecordingProvider {
        /// Returns the set of commitments fetched since the last call.
        fn take_fetched(&self) -> BTreeSet<B256> {
            self.fetched.take().into_iter().collect()
        }
    }

    impl TrieProvider for RecordingProvider {
        type Error = String;

        fn trie_node_by_hash(&self, key: B256) -> Result<TrieNode, Self::Error> {
            self.fetched.borrow_mut().push(key);
            self.preimages.trie_node_by_hash(key)
        }
    }

    impl TrieDBProvider for RecordingProvider {
        fn bytecode_by_hash(&self, code_hash: B256) -> Result<Bytes, Self::Error> {
            self.preimages.bytecode_by_hash(code_hash)
        }

        fn header_by_hash(&self, hash: B256) -> Result<Header, Self::Error> {
            self.preimages.header_by_hash(hash)
        }
    }

    /// Reads every account and slot of `accounts` through `db`, checking the values read.
    fn read_state<F: TrieDBProvider>(
        db: &mut TrieDB<F, NoopTrieHinter>,
        accounts: &BTreeMap<Address, (u64, BTreeMap<U256, U256>)>,
    ) {
        for (address, (balance, slots)) in accounts {
            assert_eq!(db.get_account(address).unwrap().unwrap().balance, U256::from(*balance));
            for (slot, value) in slots {
                assert_eq!(db.get_storage(address, slot).unwrap(), *value, "{address} slot {slot}");
            }
        }
    }

    /// Seals `bundle` as the block after `parent`, moving `db` and `parent` to the sealed block.
    fn seal_next_block<F: TrieDBProvider>(
        db: &mut TrieDB<F, NoopTrieHinter>,
        parent: &mut Sealed<Header>,
        bundle: &BundleState,
    ) -> B256 {
        let root = db.state_root(bundle).unwrap();
        *parent = Header {
            number: parent.number + 1,
            parent_hash: parent.hash(),
            state_root: root,
            ..Default::default()
        }
        .seal_slow();
        db.set_parent_block_header(parent.clone());
        root
    }

    fn account_info(balance: u64) -> AccountInfo {
        AccountInfo {
            balance: U256::from(balance),
            nonce: 1,
            code_hash: KECCAK_EMPTY,
            ..Default::default()
        }
    }

    // The nodes fetched for a block's reads are already in the witness, so sealing the block drops
    // them and the next block fetches them again, adding nothing to the witness. The nodes the
    // block wrote stay in memory: the provider holds only the parent state, so fetching one fails.
    #[test]
    fn test_seal_drops_nodes_fetched_for_reads() {
        let writer = Address::repeat_byte(7);
        let slot = U256::from(3);
        // Values differ between accounts, so no two storage tries share a node.
        let mut accounts = (1..=40u8)
            .map(|i| {
                let slots = (0..16u64)
                    .map(|s| (U256::from(s), U256::from(u64::from(i) * 1000 + s)))
                    .collect();
                (Address::repeat_byte(i), (u64::from(i), slots))
            })
            .collect::<BTreeMap<_, _>>();
        let mut preimages = PreimageProvider::default();
        let mut parent =
            Header { state_root: build_state(&accounts, &mut preimages), ..Default::default() }
                .seal_slow();

        // The parent nodes on the written paths, which the write replaces.
        let mut written_paths = TrieDB::new(
            parent.clone(),
            RecordingProvider { preimages: preimages.clone(), ..Default::default() },
            NoopTrieHinter,
        );
        written_paths.get_account(&writer).unwrap().unwrap();
        written_paths.get_storage(&writer, &slot).unwrap();
        let replaced = written_paths.fetcher.take_fetched();

        let mut db = TrieDB::new(
            parent.clone(),
            RecordingProvider { preimages, ..Default::default() },
            NoopTrieHinter,
        );
        read_state(&mut db, &accounts);
        let first_block_fetched = db.fetcher.take_fetched();

        let mut storage = U256Map::default();
        storage.insert(slot, StorageSlot::new_changed(accounts[&writer].1[&slot], U256::from(1)));
        let info = account_info(accounts[&writer].0);
        let bundle = bundle_with_account(
            writer,
            BundleAccount::new(Some(info.clone()), Some(info), storage, AccountStatus::Changed),
        );
        let root = seal_next_block(&mut db, &mut parent, &bundle);
        accounts.get_mut(&writer).unwrap().1.insert(slot, U256::from(1));
        assert_eq!(root, build_state(&accounts, &mut PreimageProvider::default()));
        assert_eq!(db.storage_roots().keys().collect::<Vec<_>>(), [&writer]);

        read_state(&mut db, &accounts);
        assert_eq!(db.fetcher.take_fetched(), &first_block_fetched - &replaced);
        assert_eq!(db.state_root(&BundleState::default()).unwrap(), root);
    }

    // An account written in one block and destroyed in the next is gone from every later block
    // executed by the same TrieDB.
    #[test]
    fn test_consecutive_blocks_write_then_destroy_account() {
        let destroyed = Address::repeat_byte(5);
        let slot = U256::from(1);
        let mut accounts = (1..=8u8)
            .map(|i| {
                let slots = (0..4u64)
                    .map(|s| (U256::from(s), U256::from(u64::from(i) * 100 + s + 1)))
                    .collect();
                (Address::repeat_byte(i), (u64::from(i), slots))
            })
            .collect::<BTreeMap<_, _>>();
        let mut provider = PreimageProvider::default();
        let mut parent =
            Header { state_root: build_state(&accounts, &mut provider), ..Default::default() }
                .seal_slow();
        let mut db = TrieDB::new(parent.clone(), provider, NoopTrieHinter);
        let info = account_info(accounts[&destroyed].0);

        db.get_account(&destroyed).unwrap().unwrap();
        let previous = db.get_storage(&destroyed, &slot).unwrap();
        let mut storage = U256Map::default();
        storage.insert(slot, StorageSlot::new_changed(previous, U256::from(42)));
        let bundle = bundle_with_account(
            destroyed,
            BundleAccount::new(
                Some(info.clone()),
                Some(info.clone()),
                storage,
                AccountStatus::Changed,
            ),
        );
        let root = seal_next_block(&mut db, &mut parent, &bundle);
        accounts.get_mut(&destroyed).unwrap().1.insert(slot, U256::from(42));
        assert_eq!(root, build_state(&accounts, &mut PreimageProvider::default()));

        db.get_account(&destroyed).unwrap().unwrap();
        assert_eq!(db.get_storage(&destroyed, &slot).unwrap(), U256::from(42));
        let bundle = bundle_with_account(
            destroyed,
            BundleAccount::new(Some(info), None, Default::default(), AccountStatus::Destroyed),
        );
        let root = seal_next_block(&mut db, &mut parent, &bundle);
        accounts.remove(&destroyed);
        assert_eq!(root, build_state(&accounts, &mut PreimageProvider::default()));

        assert_eq!(db.get_account(&destroyed).unwrap(), None);
        assert_eq!(db.get_storage(&destroyed, &slot).unwrap(), U256::ZERO);
        assert_eq!(seal_next_block(&mut db, &mut parent, &BundleState::default()), root);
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

        let TrieNode::Branch(branch) = &parent_trie else {
            panic!("expected root branch for 2 accounts with distinct first nibbles");
        };
        let recreated_nibble = (keccak256(recreated)[0] >> 4) as usize;
        let sibling_nibble = (keccak256(sibling)[0] >> 4) as usize;
        assert_ne!(recreated_nibble, sibling_nibble);
        let sibling_hash = branch.child(sibling_nibble).unwrap().blind();

        // Witness holds only nodes on the recreated account's path (root branch + recreated leaf);
        // the untouched sibling leaf is omitted, matching debug_executePayload.
        let mut witness_nodes = BTreeMap::new();
        record_node(&parent_trie, &mut witness_nodes);
        record_node(branch.child(recreated_nibble).unwrap(), &mut witness_nodes);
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
        assert!(db.get_account(&recreated).unwrap().is_some());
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

    #[test]
    fn test_bundle_create_and_selfdestruct_never_in_trie() {
        let address = Address::repeat_byte(0x07);
        let slot = U256::from(1);

        // Same-transaction CREATE + SSTORE + SELFDESTRUCT emits storage_wipe, storage, then
        // account(None -> None) in AccountChanges::visit order.
        let mut same_tx = BlockStateAccumulator::new();
        same_tx.storage_wipe(address).unwrap();
        StateChangeSink::storage(
            &mut same_tx,
            StorageChange { address, key: slot, original: U256::ZERO, current: U256::from(5) },
        )
        .unwrap();
        same_tx
            .account(AccountChangeRef {
                address,
                original: None,
                current: None,
                created: true,
                selfdestructed: true,
            })
            .unwrap();

        let mut db = new_test_db();
        let bundle = db.bundle(&same_tx).unwrap();
        assert!(bundle.state.is_empty());
        assert_eq!(db.state_root(&bundle).unwrap(), EMPTY_ROOT_HASH);

        // Cross-transaction CREATE + SSTORE in tx1 followed by SELFDESTRUCT in tx2.
        let info = AccountInfo { nonce: 1, ..Default::default() };
        let mut cross_tx = BlockStateAccumulator::new();
        cross_tx.storage_wipe(address).unwrap();
        StateChangeSink::storage(
            &mut cross_tx,
            StorageChange { address, key: slot, original: U256::ZERO, current: U256::from(5) },
        )
        .unwrap();
        cross_tx
            .account(AccountChangeRef {
                address,
                original: None,
                current: Some(&info),
                created: true,
                selfdestructed: false,
            })
            .unwrap();
        cross_tx.storage_wipe(address).unwrap();
        cross_tx
            .account(AccountChangeRef {
                address,
                original: Some(&info),
                current: None,
                created: false,
                selfdestructed: true,
            })
            .unwrap();

        let mut db = new_test_db();
        let bundle = db.bundle(&cross_tx).unwrap();
        assert!(bundle.state.is_empty());
        assert_eq!(db.state_root(&bundle).unwrap(), EMPTY_ROOT_HASH);
    }

    #[test]
    fn test_bundle_skips_orphan_storage_wipe_for_absent_account() {
        let address = Address::repeat_byte(0x0a);
        let mut acc = BlockStateAccumulator::new();
        acc.storage_wipe(address).unwrap();

        let mut db = new_test_db();
        let bundle = db.bundle(&acc).unwrap();
        assert!(bundle.state.is_empty());
        assert_eq!(db.state_root(&bundle).unwrap(), EMPTY_ROOT_HASH);
    }

    #[test]
    fn test_bundle_drops_pre_selfdestruct_slot_on_cross_tx_recreate() {
        let address = Address::repeat_byte(0x0b);
        let slot1 = U256::from(1);
        let slot2 = U256::from(2);
        let info = AccountInfo { nonce: 1, balance: U256::ZERO, ..Default::default() };

        // tx1: CREATE2 at `address`, SSTORE(1, 5), SELFDESTRUCT.
        // tx2: CREATE2 at `address`, SSTORE(2, 9).
        let mut acc = BlockStateAccumulator::new();
        acc.storage_wipe(address).unwrap();
        StateChangeSink::storage(
            &mut acc,
            StorageChange { address, key: slot1, original: U256::ZERO, current: U256::from(5) },
        )
        .unwrap();
        acc.account(AccountChangeRef {
            address,
            original: None,
            current: Some(&info),
            created: true,
            selfdestructed: false,
        })
        .unwrap();
        acc.storage_wipe(address).unwrap();
        acc.account(AccountChangeRef {
            address,
            original: Some(&info),
            current: None,
            created: false,
            selfdestructed: true,
        })
        .unwrap();
        acc.storage_wipe(address).unwrap();
        StateChangeSink::storage(
            &mut acc,
            StorageChange { address, key: slot2, original: U256::ZERO, current: U256::from(9) },
        )
        .unwrap();
        acc.account(AccountChangeRef {
            address,
            original: None,
            current: Some(&info),
            created: true,
            selfdestructed: false,
        })
        .unwrap();

        let mut db = new_test_db();
        let bundle = db.bundle(&acc).unwrap();
        let account = bundle.state.get(&address).expect("recreated account must exist in bundle");
        assert!(
            !account.storage.contains_key(&slot1),
            "slot 1 written before SELFDESTRUCT must not survive recreate",
        );
        assert_eq!(account.storage.get(&slot2).map(|s| s.present_value), Some(U256::from(9)));
    }

    #[test]
    fn test_get_code_by_hash_accepts_non_designator_ef01_bytecode() {
        #[derive(Debug)]
        struct FixedCodeProvider(alloy_primitives::Bytes);

        impl base_proof_mpt::TrieProvider for FixedCodeProvider {
            type Error = TrieDBError;

            fn trie_node_by_hash(&self, _key: B256) -> Result<TrieNode, Self::Error> {
                Ok(TrieNode::Empty)
            }
        }

        impl TrieDBProvider for FixedCodeProvider {
            fn bytecode_by_hash(
                &self,
                _hash: B256,
            ) -> Result<alloy_primitives::Bytes, Self::Error> {
                Ok(self.0.clone())
            }

            fn header_by_hash(&self, _hash: B256) -> Result<Header, Self::Error> {
                Ok(Header::default())
            }
        }

        let raw = alloy_primitives::Bytes::from_static(&[0xef, 0x01, 0x00, 0x60, 0x01]);
        let mut db = TrieDB::new(
            Header::default().seal_slow(),
            FixedCodeProvider(raw.clone()),
            NoopTrieHinter,
        );
        let bytecode = db.get_code_by_hash(&B256::ZERO).unwrap();
        assert_eq!(bytecode.original_bytes(), raw);
    }
}
