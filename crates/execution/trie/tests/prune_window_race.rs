//! Verifies that retention-window validation and historical reads share one atomic snapshot so a
//! concurrent prune commit cannot produce a hybrid or unverifiable proof.

use std::sync::Arc;

use alloy_eips::{BlockNumHash, NumHash, eip1898::BlockWithParent};
use alloy_primitives::{Address, B256, U256, keccak256};
use base_execution_trie::{
    BaseProofsInitialStateStore, BaseProofsStorage, BaseProofsStore, BlockStateDiff,
    RocksdbProofsStorage, provider::BaseProofsStateProviderRef,
};
use reth_primitives_traits::Account;
use reth_provider::{
    AccountReader, HashedPostStateProvider, ProviderError, StateProofProvider, StateProvider,
    StateRootProvider, noop::NoopProvider,
};
use reth_revm::{
    db::{AccountStatus, BundleAccount, BundleState, states::StorageSlot},
    state::AccountInfo,
};
use reth_trie_common::{
    MultiProofTargetsV2, TrieInput,
    root::{state_root_unhashed, storage_root_unhashed},
};
use tempfile::TempDir;

const TARGET_ADDRESS: Address = Address::repeat_byte(0x11);
const ANCHOR_ADDRESS: Address = Address::repeat_byte(0x22);
const TARGET_SLOT: B256 = B256::repeat_byte(0x01);

fn block_hash(number: u64) -> B256 {
    B256::from(U256::from(number))
}

fn block_ref(number: u64) -> BlockWithParent {
    BlockWithParent::new(block_hash(number - 1), NumHash::new(number, block_hash(number)))
}

const fn account(nonce: u64, balance: u64) -> Account {
    Account { nonce, balance: U256::from_limbs([balance, 0, 0, 0]), bytecode_hash: None }
}

fn account_info(nonce: u64, balance: u64) -> AccountInfo {
    AccountInfo { nonce, balance: U256::from(balance), ..Default::default() }
}

fn expected_root_101() -> B256 {
    let target_storage = storage_root_unhashed([(TARGET_SLOT, U256::from(42))]);
    let anchor_storage = storage_root_unhashed(std::iter::empty::<(B256, U256)>());
    state_root_unhashed([
        (TARGET_ADDRESS, account(1, 1_000).into_trie_account(target_storage)),
        (ANCHOR_ADDRESS, account(1, 500).into_trie_account(anchor_storage)),
    ])
}

fn expected_root_102() -> B256 {
    let target_storage = storage_root_unhashed([(TARGET_SLOT, U256::from(99))]);
    let anchor_storage = storage_root_unhashed(std::iter::empty::<(B256, U256)>());
    state_root_unhashed([
        (TARGET_ADDRESS, account(2, 2_000).into_trie_account(target_storage)),
        (ANCHOR_ADDRESS, account(1, 500).into_trie_account(anchor_storage)),
    ])
}

fn bundle_101() -> BundleState {
    let mut bundle = BundleState::default();
    bundle.state.insert(
        TARGET_ADDRESS,
        BundleAccount::new(
            None,
            Some(account_info(1, 1_000)),
            [(
                U256::from_be_bytes(TARGET_SLOT.0),
                StorageSlot::new_changed(U256::ZERO, U256::from(42)),
            )]
            .into_iter()
            .collect(),
            AccountStatus::InMemoryChange,
        ),
    );
    bundle.state.insert(
        ANCHOR_ADDRESS,
        BundleAccount::new(
            None,
            Some(account_info(1, 500)),
            Default::default(),
            AccountStatus::InMemoryChange,
        ),
    );
    bundle
}

fn bundle_102() -> BundleState {
    let mut bundle = BundleState::default();
    bundle.state.insert(
        TARGET_ADDRESS,
        BundleAccount::new(
            Some(account_info(1, 1_000)),
            Some(account_info(2, 2_000)),
            [(
                U256::from_be_bytes(TARGET_SLOT.0),
                StorageSlot::new_changed(U256::from(42), U256::from(99)),
            )]
            .into_iter()
            .collect(),
            AccountStatus::Changed,
        ),
    );
    bundle
}

fn persist_block<S: BaseProofsStore + Clone>(
    storage: &BaseProofsStorage<S>,
    block_number: u64,
    bundle: &BundleState,
    expected_root: B256,
) {
    let parent_provider =
        BaseProofsStateProviderRef::new(Box::<NoopProvider>::default(), storage, block_number - 1);
    let hashed_state = parent_provider.hashed_post_state(bundle).unwrap();
    let (root, trie_updates) =
        parent_provider.state_root_with_updates(hashed_state.clone()).unwrap();
    assert_eq!(root, expected_root, "computed root mismatch at block {block_number}");
    drop(parent_provider);

    storage
        .store_trie_updates(
            block_ref(block_number),
            BlockStateDiff {
                sorted_post_state: hashed_state.into_sorted(),
                sorted_trie_updates: trie_updates.into_sorted(),
            },
        )
        .unwrap();
}

fn run_prune_window_race<S: BaseProofsStore + BaseProofsInitialStateStore + 'static>(store: S) {
    let storage: BaseProofsStorage<Arc<S>> = BaseProofsStorage::from(Arc::new(store));

    // Empty storage must reject requests with StateForNumberNotFound.
    let empty_err = BaseProofsStateProviderRef::try_new_in_window(
        Box::<NoopProvider>::default(),
        &storage,
        100,
    )
    .expect_err("empty storage must reject window check");
    assert!(matches!(empty_err, ProviderError::StateForNumberNotFound(100)));

    // Seed an empty anchor at block 100, then write blocks 101 and 102.
    storage.set_initial_state_anchor(BlockNumHash::new(100, block_hash(100))).unwrap();
    storage.commit_initial_state().unwrap();

    let root_101 = expected_root_101();
    let root_102 = expected_root_102();
    persist_block(&storage, 101, &bundle_101(), root_101);
    persist_block(&storage, 102, &bundle_102(), root_102);

    // Out-of-window block above latest must be rejected.
    let future_err = BaseProofsStateProviderRef::try_new_in_window(
        Box::<NoopProvider>::default(),
        &storage,
        103,
    )
    .expect_err("block above latest must be rejected");
    assert!(matches!(future_err, ProviderError::StateForNumberNotFound(103)));

    // Acquire a window-validated provider at block 101 BEFORE pruning advances earliest to 102.
    let provider_101 = BaseProofsStateProviderRef::try_new_in_window(
        Box::<NoopProvider>::default(),
        &storage,
        101,
    )
    .expect("block 101 is inside the retained window before pruning");

    // Run the pruner on a separate thread while `provider_101` is open, simulating the RPC vs
    // pruner race. Pruning to 102 deletes block 101's superseded versions of TARGET_ADDRESS and
    // TARGET_SLOT.
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                storage.prune_earliest_state(block_ref(102)).unwrap();
            })
            .join()
            .unwrap();
    });
    assert_eq!(storage.get_earliest_block_number().unwrap(), Some((102, block_hash(102))));

    // Because `provider_101` pinned its snapshot during the window check, all proof and state reads
    // must still observe the consistent pre-prune view at block 101 rather than a hybrid state.
    let proof_101 =
        provider_101.proof(TrieInput::default(), TARGET_ADDRESS, &[TARGET_SLOT]).unwrap();
    proof_101
        .verify(root_101)
        .expect("pinned provider proof must verify against canonical block 101 state root");
    assert_eq!(proof_101.storage_proofs.len(), 1);
    assert_eq!(proof_101.storage_proofs[0].value, U256::from(42));
    assert_eq!(provider_101.basic_account(&TARGET_ADDRESS).unwrap(), Some(account(1, 1_000)));
    assert_eq!(provider_101.storage(TARGET_ADDRESS, TARGET_SLOT).unwrap(), Some(U256::from(42)));
    assert_eq!(provider_101.state_root(Default::default()).unwrap(), root_101);

    let mut targets_v2 = MultiProofTargetsV2::default();
    let hashed_target = keccak256(TARGET_ADDRESS);
    targets_v2.account_targets.push(hashed_target.into());
    targets_v2.storage_targets.insert(hashed_target, vec![keccak256(TARGET_SLOT).into()]);
    let multiproof_101 = provider_101.multiproof_v2(targets_v2, false).unwrap();
    assert_eq!(multiproof_101.account_proof(TARGET_ADDRESS, &[TARGET_SLOT]).unwrap(), proof_101);

    drop(provider_101);

    // Any new request for block 101 after the prune commit must see the updated earliest floor in
    // its snapshot and fail closed with StateForNumberNotFound.
    let pruned_err = BaseProofsStateProviderRef::try_new_in_window(
        Box::<NoopProvider>::default(),
        &storage,
        101,
    )
    .expect_err("pruned block 101 must be rejected after prune commit");
    assert!(matches!(pruned_err, ProviderError::StateForNumberNotFound(101)));

    // Block 102 remains in the retained window and produces a valid proof for its canonical state.
    let provider_102 = BaseProofsStateProviderRef::try_new_in_window(
        Box::<NoopProvider>::default(),
        &storage,
        102,
    )
    .expect("block 102 remains inside the retained window");
    let proof_102 =
        provider_102.proof(TrieInput::default(), TARGET_ADDRESS, &[TARGET_SLOT]).unwrap();
    proof_102
        .verify(root_102)
        .expect("retained block 102 proof must verify against canonical state root");
    assert_eq!(proof_102.storage_proofs[0].value, U256::from(99));
}

#[test]
fn rocksdb_pinned_window_prevents_prune_race() {
    let dir = TempDir::new().unwrap();
    run_prune_window_race(RocksdbProofsStorage::new(dir.path()).unwrap());
}
