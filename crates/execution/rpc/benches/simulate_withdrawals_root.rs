//! Cost of the `eth_simulateV1` withdrawals-root paths.
//!
//! Measures header-root reuse, delegation overhead, and the cost of rooting a complete hashed
//! replacement trie. The delegate is a constant-return stub: these are adapter timings, not RPC
//! latency or provider trie timings. Only the untouched cases are comparable to the old adapter.
//! Run with `cargo bench -p base-execution-rpc --bench simulate_withdrawals_root`.

use alloy_primitives::{Address, B256, U256, keccak256};
use base_common_consensus::Predeploys;
use base_execution_rpc::eth::SimulateStateProvider;
use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use reth_storage_api::{StorageRootProvider, errors::ProviderResult};
use reth_trie_common::HashedStorage;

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

fn bench_adapter_storage_root(c: &mut Criterion) {
    let mut group = c.benchmark_group("simulate_state_provider/storage_root");

    let base_root = B256::repeat_byte(0x11);
    let untouched = HashedStorage::default();

    group.bench_function("reuse/untouched", |b| {
        let provider = SimulateStateProvider::new(&ConstantRootProvider, Some(base_root), false);
        b.iter(|| {
            provider.storage_root(Predeploys::L2_TO_L1_MESSAGE_PASSER, untouched.clone()).unwrap()
        })
    });

    group.bench_function("delegate/untouched", |b| {
        let provider = SimulateStateProvider::new(&ConstantRootProvider, None, false);
        b.iter(|| {
            provider.storage_root(Predeploys::L2_TO_L1_MESSAGE_PASSER, untouched.clone()).unwrap()
        })
    });

    for count in [0usize, 1, 1_000] {
        let storage = HashedStorage::from_iter((1..=count).map(|index| {
            let slot = U256::from(index);
            (keccak256(B256::from(slot)), slot)
        }));
        group.bench_with_input(BenchmarkId::new("replacement", count), &storage, |b, storage| {
            let provider = SimulateStateProvider::new(&ConstantRootProvider, Some(base_root), true);
            b.iter(|| {
                provider.storage_root(Predeploys::L2_TO_L1_MESSAGE_PASSER, storage.clone()).unwrap()
            });
        });
    }

    group.finish();
}

criterion_group!(benches, bench_adapter_storage_root);
criterion_main!(benches);
