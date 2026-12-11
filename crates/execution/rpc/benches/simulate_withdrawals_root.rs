//! Cost of the `eth_simulateV1` withdrawals-root paths.
//!
//! Compares the branches `SimulateStateProvider::storage_root` can take for the
//! `L2ToL1MessagePasser` predeploy, and the pre- and post-fix `isthmus::withdrawals_root` for the
//! two account shapes it distinguishes:
//!
//! - `reuse/untouched`: post-Isthmus base block, predeploy storage unmodified. Answers from the
//!   base header root without touching the provider.
//! - `delegate/untouched`: no base root to reuse (pre-Isthmus base block, or a pending base), so
//!   the provider computes the overlay root.
//! - `wiped/K`: a `stateOverrides` entry replaced the predeploy's whole storage. The root is built
//!   from the override's K slots plus any executed writes.
//!
//! The provider is a constant-return stub, so every number isolates the logic this change adds or
//! routes around; the trie walk inside a real provider is identical across both
//! `isthmus::withdrawals_root` variants and is not what differs here.
//!
//! `isthmus/legacy-*` replays the previous implementation (hash every present value, ignore account
//! status) against the same inputs, so the two variants measure the same work.
//!
//! Run with:
//! ```text
//! cargo bench -p base-execution-rpc --bench simulate_withdrawals_root
//! ```

use alloy_primitives::{Address, B256, U256, keccak256, map::B256Map};
use base_common_consensus::Predeploys;
use base_execution_consensus::validation::isthmus;
use base_execution_rpc::eth::SimulateStateProvider;
use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use reth_storage_api::{StorageRootProvider, errors::ProviderResult};
use reth_trie_common::HashedStorage;
use revm::{database::BundleState, state::AccountInfo};

/// Provider whose storage root is a constant, so timings cover only the caller's own work.
struct ConstantRootProvider;

impl StorageRootProvider for ConstantRootProvider {
    fn storage_root(
        &self,
        _address: Address,
        _hashed_storage: HashedStorage,
    ) -> ProviderResult<B256> {
        Ok(B256::repeat_byte(0x22))
    }

    fn storage_proof(
        &self,
        _address: Address,
        slot: B256,
        _hashed_storage: HashedStorage,
    ) -> ProviderResult<reth_trie_common::StorageProof> {
        Ok(reth_trie_common::StorageProof::new(slot))
    }

    fn storage_multiproof(
        &self,
        _address: Address,
        _slots: &[B256],
        _hashed_storage: HashedStorage,
    ) -> ProviderResult<reth_trie_common::StorageMultiProof> {
        Ok(reth_trie_common::StorageMultiProof::empty())
    }
}

/// Slot count of a busy Base block's message-passer writes, used as the "production" size.
const PRODUCTION_SLOTS: usize = 1_000;

/// Builds message-passer storage slots as both a plain map and a hashed one.
fn slots(count: usize) -> (Vec<(U256, U256)>, HashedStorage) {
    let plain: Vec<(U256, U256)> =
        (0..count).map(|index| (U256::from(index + 1), U256::from(index + 0xaa))).collect();
    let hashed = HashedStorage::from_iter(
        plain.iter().map(|(slot, value)| (keccak256(B256::from(*slot)), *value)),
    );
    (plain, hashed)
}

/// Bundle state holding the predeploy's writes for a block.
fn bundle_with_slots(plain: &[(U256, U256)]) -> BundleState {
    let mut bundle = BundleState::default();
    bundle.state.insert(
        Predeploys::L2_TO_L1_MESSAGE_PASSER,
        revm::database::BundleAccount::new(
            Some(AccountInfo::default()),
            Some(AccountInfo::default()),
            plain
                .iter()
                .map(|(slot, value)| {
                    (
                        *slot,
                        revm::database::states::plain_account::StorageSlot::new_changed(
                            U256::ZERO,
                            *value,
                        ),
                    )
                })
                .collect(),
            revm::database::AccountStatus::Changed,
        ),
    );
    bundle
}

/// The previous `isthmus::withdrawals_root`: hash every present value, ignoring account status.
fn legacy_withdrawals_root(state_updates: &BundleState, provider: &ConstantRootProvider) -> B256 {
    let hashed = state_updates
        .state()
        .get(&Predeploys::L2_TO_L1_MESSAGE_PASSER)
        .map(|account| {
            HashedStorage::from_plain_storage(
                account.storage.iter().map(|(slot, value)| (slot, &value.present_value)),
            )
        })
        .unwrap_or_default();
    provider.storage_root(Predeploys::L2_TO_L1_MESSAGE_PASSER, hashed).unwrap()
}

fn bench_adapter_storage_root(c: &mut Criterion) {
    let mut group = c.benchmark_group("simulate_state_provider/storage_root");

    let base_root = B256::repeat_byte(0x11);
    let untouched = HashedStorage::default();

    group.bench_function("reuse/untouched", |b| {
        let provider = SimulateStateProvider::new(
            &ConstantRootProvider,
            Some(base_root),
            None::<B256Map<U256>>,
        );
        b.iter(|| {
            provider.storage_root(Predeploys::L2_TO_L1_MESSAGE_PASSER, untouched.clone()).unwrap()
        })
    });

    group.bench_function("delegate/untouched", |b| {
        let provider =
            SimulateStateProvider::new(&ConstantRootProvider, None, None::<B256Map<U256>>);
        b.iter(|| {
            provider.storage_root(Predeploys::L2_TO_L1_MESSAGE_PASSER, untouched.clone()).unwrap()
        })
    });

    for count in [1usize, PRODUCTION_SLOTS] {
        let (_, hashed) = slots(count);
        let wiped: B256Map<U256> = hashed.storage.clone();

        group.bench_with_input(BenchmarkId::new("wiped", count), &count, |b, _| {
            let provider = SimulateStateProvider::new(
                &ConstantRootProvider,
                Some(base_root),
                Some(wiped.clone()),
            );
            b.iter(|| {
                provider
                    .storage_root(Predeploys::L2_TO_L1_MESSAGE_PASSER, HashedStorage::default())
                    .unwrap()
            })
        });

        // The wipe has to fold in writes executed by the simulated calls.
        group.bench_with_input(BenchmarkId::new("wiped+executed", count), &count, |b, _| {
            let provider = SimulateStateProvider::new(
                &ConstantRootProvider,
                Some(base_root),
                Some(wiped.clone()),
            );
            b.iter(|| {
                provider.storage_root(Predeploys::L2_TO_L1_MESSAGE_PASSER, hashed.clone()).unwrap()
            })
        });
    }

    group.finish();
}

fn bench_isthmus_withdrawals_root(c: &mut Criterion) {
    let mut group = c.benchmark_group("isthmus/withdrawals_root");
    let provider = ConstantRootProvider;

    for count in [1usize, PRODUCTION_SLOTS] {
        let (plain, _) = slots(count);
        let bundle = bundle_with_slots(&plain);

        group.bench_with_input(BenchmarkId::new("current/withdrawals", count), &count, |b, _| {
            b.iter(|| isthmus::withdrawals_root(&bundle, &provider).unwrap())
        });
        group.bench_with_input(BenchmarkId::new("legacy/withdrawals", count), &count, |b, _| {
            b.iter(|| legacy_withdrawals_root(&bundle, &provider))
        });
    }

    // A destroyed predeploy: the fix reports the empty trie without consulting the provider.
    let mut destroyed = BundleState::default();
    destroyed.state.insert(
        Predeploys::L2_TO_L1_MESSAGE_PASSER,
        revm::database::BundleAccount::new(
            Some(AccountInfo::default()),
            None,
            Default::default(),
            revm::database::AccountStatus::Destroyed,
        ),
    );
    group.bench_function("current/destroyed", |b| {
        b.iter(|| isthmus::withdrawals_root(&destroyed, &provider).unwrap())
    });
    group.bench_function("legacy/destroyed", |b| {
        b.iter(|| legacy_withdrawals_root(&destroyed, &provider))
    });

    group.finish();
}

criterion_group!(benches, bench_adapter_storage_root, bench_isthmus_withdrawals_root);
criterion_main!(benches);
