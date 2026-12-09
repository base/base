//! Benchmarks historical `Proof::overlay_account_proof` and `TrieWitness::overlay_witness`
//! reads when a contract receives a burst of new storage slots in blocks after the queried height.
//!
//! Each scenario uses its own `RocksdbProofsStorage` instance so sibling accounts do not
//! cross-contaminate measurements, and queries historical block `H = 1` after `FUTURE_SLOTS`
//! additional slots are written across subsequent blocks and flushed to `RocksDB` SSTs:
//!
//! - `empty_at_h`: contract exists at `H` with `0` live slots.
//! - `sparse_at_h`: contract exists at `H` with `1` live slot.
//! - `populated_at_h`: contract exists at `H` with `100` live slots and consistent storage trie
//!   branch nodes at `H`.

use std::{hint::black_box, sync::Arc};

use alloy_eips::{BlockNumHash, NumHash, eip1898::BlockWithParent};
use alloy_primitives::{Address, B256, U256, keccak256};
use base_execution_trie::{
    BaseProofsHashedAccountCursorFactory, BaseProofsInitialStateStore, BaseProofsStorage,
    BaseProofsStore, BaseProofsTrieCursorFactory, BlockStateDiff, RocksdbProofsStorage,
    proof::{DatabaseProof, DatabaseTrieWitness},
    provider::BaseProofsStateProviderRef,
};
use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use reth_primitives_traits::Account;
use reth_provider::{StateRootProvider, noop::NoopProvider};
use reth_trie::{proof::Proof, witness::TrieWitness};
use reth_trie_common::{
    ExecutionWitnessMode, HashedPostState, HashedStorage, TrieInput, updates::TrieUpdates,
};
use tempfile::TempDir;

const FUTURE_SLOTS: usize = 50_000;
const FUTURE_BLOCKS: u64 = 50;
const POPULATED_LIVE_SLOTS: usize = 100;

type Storage = BaseProofsStorage<Arc<RocksdbProofsStorage>>;

struct ScenarioFixture {
    _dir: TempDir,
    storage: Storage,
    query_block: u64,
    address: Address,
    live_slot: Option<B256>,
}

fn address_for(seed: &str) -> Address {
    Address::from_word(keccak256(seed.as_bytes()))
}

fn slot_for(label: &str, index: usize) -> B256 {
    let mut input = [0u8; 40];
    input[..32].copy_from_slice(keccak256(label.as_bytes()).as_slice());
    input[32..].copy_from_slice(&(index as u64).to_be_bytes());
    keccak256(input)
}

fn block_hash(number: u64) -> B256 {
    B256::left_padding_from(&number.to_be_bytes())
}

fn block_for(number: u64) -> BlockWithParent {
    BlockWithParent::new(block_hash(number - 1), NumHash::new(number, block_hash(number)))
}

const fn account(nonce: u64) -> Account {
    Account { nonce, balance: U256::from_limbs([nonce + 1, 0, 0, 0]), bytecode_hash: None }
}

fn create_scenario(name: &str, live_slots: usize) -> ScenarioFixture {
    let dir = TempDir::new().expect("create temp dir");
    let rocksdb = Arc::new(RocksdbProofsStorage::new(dir.path()).expect("create RocksDB storage"));
    let storage: Storage = BaseProofsStorage::from(Arc::clone(&rocksdb));

    let address = address_for(name);
    let hashed_address = keccak256(address);

    rocksdb.set_initial_state_anchor(BlockNumHash::new(0, block_hash(0))).expect("set anchor");
    rocksdb.commit_initial_state().expect("commit initial state");

    let mut block1_state = HashedPostState::default();
    block1_state.accounts.insert(hashed_address, Some(account(1)));
    let live_slot = (live_slots > 0).then(|| slot_for(&format!("{name}-live"), 0));
    if live_slots > 0 {
        let label = format!("{name}-live");
        block1_state.storages.insert(
            hashed_address,
            HashedStorage::from_iter((0..live_slots).map(|i| {
                let slot = slot_for(&label, i);
                (keccak256(slot), U256::from((i + 1) as u64))
            })),
        );
    }

    let (_, block1_trie_updates) =
        BaseProofsStateProviderRef::new(Box::<NoopProvider>::default(), &storage, 0)
            .state_root_with_updates(block1_state.clone())
            .expect("compute block 1 state root");
    storage
        .store_trie_updates(
            block_for(1),
            BlockStateDiff {
                sorted_trie_updates: block1_trie_updates.into_sorted(),
                sorted_post_state: block1_state.into_sorted(),
            },
        )
        .expect("store block 1");

    let future_label = format!("{name}-future");
    let slots_per_block = FUTURE_SLOTS / FUTURE_BLOCKS as usize;
    for offset in 0..FUTURE_BLOCKS {
        let block_number = 2 + offset;
        let start = offset as usize * slots_per_block;
        let end = start + slots_per_block;
        let mut post_state = HashedPostState::default();
        let slots = (start..end)
            .map(|i| (keccak256(slot_for(&future_label, i)), U256::from((i + 1) as u64)));
        post_state.storages.insert(hashed_address, HashedStorage::from_iter(slots));
        storage
            .store_trie_updates(
                block_for(block_number),
                BlockStateDiff {
                    sorted_trie_updates: TrieUpdates::default().into_sorted(),
                    sorted_post_state: post_state.into_sorted(),
                },
            )
            .expect("store future block");
    }

    rocksdb.flush_and_compact().expect("flush and compact");

    ScenarioFixture { _dir: dir, storage, query_block: 1, address, live_slot }
}

fn witness_target(address: Address, slot: Option<B256>) -> HashedPostState {
    let hashed_address = keccak256(address);
    let mut target = HashedPostState::default();
    target.accounts.insert(hashed_address, Some(account(2)));
    if let Some(slot) = slot {
        target.storages.insert(
            hashed_address,
            HashedStorage::from_iter([(keccak256(slot), U256::from(99u64))]),
        );
    }
    target
}

fn future_storage_benches(c: &mut Criterion) {
    let scenarios = [
        ("empty_at_h", create_scenario("empty_at_h", 0)),
        ("sparse_at_h", create_scenario("sparse_at_h", 1)),
        ("populated_at_h", create_scenario("populated_at_h", POPULATED_LIVE_SLOTS)),
    ];

    let mut group = c.benchmark_group("future_storage_reads");
    group.sample_size(10);

    for (name, fixture) in &scenarios {
        let proof_slots: Vec<B256> = fixture.live_slot.into_iter().collect();
        group.bench_function(BenchmarkId::new("overlay_account_proof", name), |b| {
            b.iter(|| {
                let proof = Proof::<
                    BaseProofsTrieCursorFactory<'_, '_, Arc<RocksdbProofsStorage>>,
                    BaseProofsHashedAccountCursorFactory<'_, '_, Arc<RocksdbProofsStorage>>,
                >::overlay_account_proof(
                    &fixture.storage,
                    fixture.query_block,
                    TrieInput::default(),
                    fixture.address,
                    &proof_slots,
                )
                .expect("overlay_account_proof");
                black_box(proof);
            });
        });

        let target = witness_target(fixture.address, fixture.live_slot);
        group.bench_function(BenchmarkId::new("overlay_witness", name), |b| {
            b.iter(|| {
                let witness = TrieWitness::<
                    BaseProofsTrieCursorFactory<'_, '_, Arc<RocksdbProofsStorage>>,
                    BaseProofsHashedAccountCursorFactory<'_, '_, Arc<RocksdbProofsStorage>>,
                >::overlay_witness(
                    &fixture.storage,
                    fixture.query_block,
                    TrieInput::default(),
                    target.clone(),
                    ExecutionWitnessMode::Legacy,
                )
                .expect("overlay_witness");
                black_box(witness);
            });
        });
    }

    group.finish();
}

criterion_group!(benches, future_storage_benches);
criterion_main!(benches);
