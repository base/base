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
use evm2::{AccountInfo, PendingState};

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
    let mut created_and_destroyed = PendingState::default();
    created_and_destroyed.insert_account(address, None, None);
    let mut destroyed_existing = PendingState::default();
    destroyed_existing.insert_account(
        address,
        Some(AccountInfo { nonce: 1, ..Default::default() }),
        None,
    );
    let mut slot_write = PendingState::default();
    slot_write.insert_account(address, Some(AccountInfo::default()), Some(AccountInfo::default()));
    slot_write.insert_storage(address, U256::ZERO, U256::ZERO, U256::from(1));
    let cases = [
        ("created_and_destroyed", created_and_destroyed),
        ("destroyed_existing", destroyed_existing),
        ("slot_write", slot_write),
    ];

    let mut group = c.benchmark_group("affected_by_state");
    for parked in PARKED {
        let index = parked_index(address, parked);
        for (name, state) in &cases {
            group.bench_with_input(BenchmarkId::new(*name, parked), state, |b, state| {
                b.iter(|| black_box(index.affected_by_state(black_box(&state.changes()))));
            });
        }
    }
    group.finish();
}

criterion_group!(benches, bench_affected_by_state);
criterion_main!(benches);
