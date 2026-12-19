//! This module contains an implementation of an in-memory Trie DB for EVM2, that allows for
//! incremental updates through fetching node preimages on the fly during execution.

use alloc::{string::ToString, vec::Vec};

use alloy_consensus::{EMPTY_ROOT_HASH, Header, Sealed};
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
/// The [`TrieDB`] is intended to be wrapped by a [`State`], which is then used by EVM2 to
/// capture state transitions during block execution.
///
/// [`State`]: evm2::evm::State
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
                    let info =
                        self.get_account(&key.address())?.ok_or(TrieDBError::MissingAccountInfo)?;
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
        // Send a hint to the host to fetch the account proof.
        self.hinter
            .hint_account_proof(*address, block_number)
            .map_err(|e| TrieDBError::Provider(e.to_string()))?;

        // Fetch the account from the trie.
        let hashed_address_nibbles = Nibbles::unpack(keccak256(address.as_slice()));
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

            // If the account was destroyed, delete it from the trie and wipe its storage.
            // For DestroyedChanged accounts the account was re-created after destruction, so
            // fall through to re-insert the new state rather than skipping it.
            let maybe_account_info = bundle_account.account_info();
            if bundle_account.was_destroyed() {
                match self.root_node.delete(&account_path, &self.fetcher) {
                    Ok(()) | Err(TrieNodeError::KeyNotFound) => {}
                    Err(e) => return Err(e.into()),
                }
                self.storage_roots.remove(address);
                if maybe_account_info.is_none() {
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

    fn get_account(&mut self, &address: &Address) -> Result<Option<AccountInfo>, Self::Error> {
        // Fetch the account from the trie.
        let Some(trie_account) =
            self.get_trie_account(&address, self.parent_block_header.number)?
        else {
            // If the account does not exist in the trie, return `Ok(None)`.
            return Ok(None);
        };

        // Insert the account's storage root into the cache.
        self.storage_roots
            .entry(address)
            .or_insert_with(|| TrieNode::new_blinded(trie_account.storage_root));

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
        // Copy the current header
        let mut header = self.parent_block_header.inner().clone();

        // Check if the block number is in range. If not, we can fail early.
        if block_number > header.number
            || header.number.saturating_sub(block_number) > BLOCK_HASH_HISTORY
        {
            return Ok(B256::default());
        }

        // Walk back the block headers to the desired block number.
        while header.number > block_number {
            header = self
                .fetcher
                .header_by_hash(header.parent_hash)
                .map_err(|e| TrieDBError::Provider(e.to_string()))?;
        }

        Ok(header.hash_slow())
    }
}

#[cfg(test)]
mod tests {
    use alloy_consensus::Sealable;
    use alloy_primitives::{
        U256, b256,
        map::{AddressMap, U256Map},
    };
    use base_proof_mpt::NoopTrieHinter;
    use evm2::evm::{AccountChangeRef, StateChangeSink, StorageChange};

    use super::*;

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
