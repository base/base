//! Per-commit cost of finding the parked validity transactions a committed transaction may wake.
//!
//! The builder calls `ParkedPredicateIndex::affected_by_state` once per committed transaction.
//! Each arm parks storage predicates on distinct slots of one address, then measures one call:
//!
//! - `created_and_destroyed`: the address is created and self-destructed in the same transaction,
//!   so its storage is empty before and after and no storage predicate can change.
//! - `destroyed_existing`: an existing account is destroyed, so every storage predicate on the
//!   address is woken.
//! - `slot_write`: one slot of the address is written.
//!
//! ```sh
//! cargo bench -p base-execution-txpool --bench predicate_wake
//! ```

use std::hint::black_box;

use alloy_primitives::{Address, B256, U256};
use base_execution_txpool::{ParkedPredicateIndex, ValidityOperator, ValidityPredicate};
use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use evm2::evm::{AccountChanges, StorageOverlay, StorageSlot, Tracked};

/// Parked population sizes on the written address.
const PARKED: [u64; 2] = [1_000, 10_000];

fn parked_index(address: Address, parked: u64) -> ParkedPredicateIndex<()> {
    let mut index = ParkedPredicateIndex::default();
    for slot in 0..parked {
        let predicate = ValidityPredicate::Storage {
            address,
            slot: U256::from(slot),
            mask: U256::MAX,
            op: ValidityOperator::GreaterThan,
            value: U256::from(10),
        };
        index.park(B256::from(U256::from(slot)), (), predicate);
    }
    index
}

fn bench_affected_by_state(c: &mut Criterion) {
    let address = Address::with_last_byte(1);
    let empty_storage = StorageOverlay::default();
    let mut slot_write_storage = StorageOverlay::default();
    slot_write_storage.slots.insert(
        U256::ZERO,
        StorageSlot {
            value: Tracked::from_parts(U256::ZERO, U256::from(1)),
            is_warm: false,
            _non_exhaustive: (),
        },
    );
    let cases = [
        (
            "created_and_destroyed",
            AccountChanges {
                address,
                original: None,
                current: None,
                created: true,
                selfdestructed: true,
                touched: true,
                code: None,
                storage: &empty_storage,
            },
        ),
        (
            "destroyed_existing",
            AccountChanges {
                address,
                original: None,
                current: None,
                created: false,
                selfdestructed: true,
                touched: true,
                code: None,
                storage: &empty_storage,
            },
        ),
        (
            "slot_write",
            AccountChanges {
                address,
                original: None,
                current: None,
                created: false,
                selfdestructed: false,
                touched: true,
                code: None,
                storage: &slot_write_storage,
            },
        ),
    ];

    let mut group = c.benchmark_group("affected_by_state");
    for parked in PARKED {
        let index = parked_index(address, parked);
        for (name, changes) in &cases {
            group.bench_with_input(BenchmarkId::new(*name, parked), changes, |b, changes| {
                b.iter(|| black_box(index.affected_by_state([black_box(*changes)])));
            });
        }
    }
    group.finish();
}

criterion_group!(benches, bench_affected_by_state);
criterion_main!(benches);
