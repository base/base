//! Benchmarks for [`DeadlineInspector`] overhead across step check intervals.

use std::{hint::black_box, time::Duration};

use base_execution_lookahead::{DeadlineInspector, LookaheadLimits};
use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use revm::{
    Context, ExecuteEvm, InspectEvm, MainBuilder, MainContext,
    bytecode::Bytecode,
    context::TxEnv,
    database::InMemoryDB,
    primitives::{Address, Bytes, TxKind, U256, address},
    state::AccountInfo,
};

const CALLER: Address = address!("0000000000000000000000000000000000001000");
const TARGET: Address = address!("0000000000000000000000000000000000002000");
const ITERATIONS: u16 = 10_000;
const INTERVALS: [u32; 4] = [16, 64, 256, 1024];

/// Builds a bounded countdown loop bytecode:
/// `PUSH2 iterations; JUMPDEST; PUSH1 1; SWAP1; SUB; DUP1; PUSH1 3; JUMPI; STOP`.
fn countdown_bytecode(iterations: u16) -> Bytecode {
    let [hi, lo] = iterations.to_be_bytes();
    let code = [0x61, hi, lo, 0x5b, 0x60, 0x01, 0x90, 0x03, 0x80, 0x60, 0x03, 0x57, 0x00];
    Bytecode::new_raw(Bytes::copy_from_slice(&code))
}

fn setup_db() -> InMemoryDB {
    let mut db = InMemoryDB::default();
    db.insert_account_info(
        CALLER,
        AccountInfo { balance: U256::from(1_000_000_000u64), ..Default::default() },
    );
    let bytecode = countdown_bytecode(ITERATIONS);
    db.insert_account_info(
        TARGET,
        AccountInfo { code_hash: bytecode.hash_slow(), code: Some(bytecode), ..Default::default() },
    );
    db
}

fn tx_env() -> TxEnv {
    TxEnv::builder()
        .caller(CALLER)
        .kind(TxKind::Call(TARGET))
        .gas_limit(10_000_000)
        .build()
        .expect("valid tx env")
}

fn deadline_inspector_benches(c: &mut Criterion) {
    let db = setup_db();
    let tx = tx_env();
    let mut group = c.benchmark_group("deadline_inspector");

    group.bench_function("baseline_no_inspector", |b| {
        let mut evm = Context::mainnet().with_db(db.clone()).build_mainnet();
        b.iter(|| {
            let result = evm.transact(tx.clone()).expect("evm executes");
            black_box(result.result.is_success())
        });
    });

    group.bench_function("unarmed", |b| {
        let mut inspector = DeadlineInspector::new(64);
        let mut evm =
            Context::mainnet().with_db(db.clone()).build_mainnet_with_inspector(&mut inspector);
        b.iter(|| {
            evm.inspector.disarm();
            let result = evm.inspect_tx(tx.clone()).expect("evm executes");
            black_box(result.result.is_success())
        });
    });

    for interval in INTERVALS {
        group.bench_with_input(BenchmarkId::new("armed", interval), &interval, |b, &interval| {
            let mut inspector = DeadlineInspector::new(interval);
            let mut evm =
                Context::mainnet().with_db(db.clone()).build_mainnet_with_inspector(&mut inspector);
            let limits = LookaheadLimits::with_deadline(Duration::from_secs(60), true);
            b.iter(|| {
                evm.inspector.arm(limits);
                let result = evm.inspect_tx(tx.clone()).expect("evm executes");
                black_box(result.result.is_success())
            });
        });
    }

    group.finish();
}

criterion_group!(benches, deadline_inspector_benches);
criterion_main!(benches);
