//! End-to-end benchmark of the native payload builder's selection loop across consecutive blocks.
//!
//! Each iteration builds [`BLOCKS`] one-shot blocks, the post-Denim shape, through
//! `BasePayloadBuilderCtx::execute_best_transactions`. The pool holds `gated` validity
//! transactions whose balance predicates never become satisfied, plus enough plain transfers to
//! fill every block. Transaction events are enabled, as in production.
//!
//! The first build seals its failed predicates into the pool. Later builds extend that tip
//! without writing any watched balances, so only filler remains in their snapshots.
//!
//! The `workload` group builds one block of transfers, instruction-heavy calls, or mixed contract
//! calls with no gated transactions, to measure execution rather than selection. The `time_limit`
//! group builds the same blocks with an execution time limit, as a dry run and for real; compare it
//! with `workload`, which runs without a limit.

#[path = "fixtures/native_build_loop.rs"]
mod fixture;
#[path = "fixtures/contract_workloads.rs"]
mod workloads;

use std::{hint::black_box, time::Duration};

use alloy_consensus::TxReceipt;
use alloy_primitives::{B256, U256};
use base_execution_payload_builder::{ExecutionLimitConfig, builder::ExecutionInfo};
use base_observability_events::{
    GlobalTransactionEventWriter, TransactionEventProducer, TransactionEventWriterConfig,
};
use criterion::{Criterion, criterion_group, criterion_main};
use evm2::evm::InMemoryDB;
use fixture::{
    Ctx, FILLER_PER_BLOCK, Pool, dormancy_pool, payload_context, populated_rejection_cache,
};
use reth_evm::{
    BundleState,
    execute::{BlockBuilder, BlockExecutor},
};
use workloads::Workload;

/// Consecutive blocks built per iteration.
const BLOCKS: u64 = 10;
/// Gated validity transaction counts to measure.
const GATED_COUNTS: [usize; 2] = [20_000, 40_000];
/// Rejection-cache populations to measure: empty, and the order of magnitude a running builder
/// holds from rejections in earlier blocks.
const REJECTED_COUNTS: [usize; 2] = [0, 10_000];

/// Runs the selection loop for one block and returns the number of included transactions.
fn run_block(ctx: &Ctx, pool: &Pool, db: &InMemoryDB, block: u64) -> usize {
    let mut builder = ctx.block_builder(db.clone()).expect("block builder");
    let mut info = ExecutionInfo::default();
    let (transactions, mut build) = pool.begin(block);
    black_box(
        ctx.execute_best_transactions(&mut info, &mut builder, transactions, Some(&mut build))
            .expect("in-memory execution cannot fail"),
    );
    build.seal(B256::from(U256::from(block)), &BundleState::default());
    let receipts = builder.executor().receipts();
    assert!(receipts.iter().all(TxReceipt::status));
    receipts.len()
}

/// Builds consecutive blocks with no writes to the watched balances.
fn run_blocks(ctx: &Ctx, pool: &Pool, db: &InMemoryDB) {
    for block in 1..=BLOCKS {
        assert_eq!(run_block(ctx, pool, db, block), FILLER_PER_BLOCK);
    }
}

fn native_build_loop_benches(c: &mut Criterion) {
    let events = tempfile::tempdir().expect("temporary event directory");
    GlobalTransactionEventWriter::init(Some(TransactionEventWriterConfig {
        enabled: true,
        ..TransactionEventWriterConfig::disabled(
            TransactionEventProducer::BaseBuilder,
            "bench",
            events.path().join("events.jsonl"),
        )
    }))
    .expect("event writer initializes");

    let mut group = c.benchmark_group("native_build_loop/dormancy");
    group.sample_size(10).measurement_time(Duration::from_secs(20));
    for gated in GATED_COUNTS {
        let (pool, db) = dormancy_pool(gated);
        for rejected in REJECTED_COUNTS {
            // The empty-cache case keeps its original name so earlier results stay comparable.
            let rejected_suffix =
                if rejected == 0 { String::new() } else { format!("/rejected={rejected}") };
            let mut ctx = payload_context(populated_rejection_cache(rejected));
            ctx.builder_config.predicate_eval_hard_cutoff = Duration::MAX;
            group.bench_function(format!("gated={gated}/blocks={BLOCKS}{rejected_suffix}"), |b| {
                b.iter(|| run_blocks(&ctx, &pool, &db))
            });
        }
    }
    group.finish();
}

fn workload_benches(c: &mut Criterion) {
    let limit = |dry_run| Some(ExecutionLimitConfig::new(Duration::from_millis(50), dry_run));
    let settings = [
        ("workload", "", None),
        ("time_limit", "/dry_run", limit(true)),
        ("time_limit", "/drop", limit(false)),
    ];
    for (name, suffix, execution_limit) in settings {
        let mut group = c.benchmark_group(format!("native_build_loop/{name}"));
        group.sample_size(30).measurement_time(Duration::from_secs(20));
        for workload in Workload::ALL {
            let (pool, db) = workload.pool();
            let mut ctx = workload.context();
            ctx.builder_config.execution_limit = execution_limit.clone();
            group.bench_function(format!("{}{suffix}", workload.name()), |b| {
                b.iter(|| assert_eq!(run_block(&ctx, &pool, &db, 1), workload.transactions()))
            });
        }
        group.finish();
    }
}

criterion_group!(benches, native_build_loop_benches, workload_benches);
criterion_main!(benches);
