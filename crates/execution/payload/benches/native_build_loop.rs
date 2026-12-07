//! Benchmarks of the native payload builder's selection loop with transaction events enabled.
//!
//! The resting workload builds [`BLOCKS`] one-shot blocks, the post-Denim shape, through
//! `BasePayloadBuilderCtx::execute_best_transactions`. The pool holds `resting` validity
//! transactions whose balance predicates never become satisfied, plus enough plain transfers to
//! fill every block. Transaction events are enabled, as in production.
//!
//! Only the first block evaluates the resting transactions; later blocks hold them back
//! unevaluated. Every block builds on the same parent state, so the carried set stays valid from
//! block to block. The sealed-evidence workload includes eight orders with 16 predicates each,
//! measuring the selection loop only, not payload sealing or journal throughput.

#[path = "fixtures/native_build_loop.rs"]
mod fixture;

use std::{hint::black_box, time::Duration};

use alloy_primitives::{B256, U256};
use base_common_consensus::Predeploys;
use base_execution_payload_builder::{
    DEFAULT_PREDICATE_BUCKET_ORDERED_THRESHOLD, RestingPredicates, SharedRestingPredicates,
    builder::ExecutionInfo,
};
use base_observability_events::{
    GlobalTransactionEventWriter, TransactionEventProducer, TransactionEventWriterConfig,
};
use criterion::{Criterion, criterion_group, criterion_main};
use fixture::{
    Ctx, FILLER_PER_BLOCK, Pool, build_loop_pool, parkable, payload_context,
    populated_rejection_cache,
};
use reth_evm::execute::{BlockBuilder, BlockExecutor};
use reth_revm::db::State;
use revm::database::{InMemoryDB, TransitionState};

/// Consecutive blocks built per iteration.
const BLOCKS: u64 = 10;
/// Resting validity transaction counts to measure.
const RESTING_COUNTS: [usize; 2] = [20_000, 40_000];
/// Rejection-cache populations to measure: empty, and the order of magnitude a running builder
/// holds from rejections in earlier blocks.
const REJECTED_COUNTS: [usize; 2] = [0, 10_000];

/// Returns the number of receipts and the number of validity orders retained for journaling.
fn run_block(
    ctx: &Ctx,
    pool: &Pool,
    db: &InMemoryDB,
    resting: &SharedRestingPredicates,
) -> (usize, usize) {
    let mut state = State::builder().with_database(db.clone()).with_bundle_update().build();
    state.load_cache_account(Predeploys::L1_BLOCK_INFO).expect("in-memory load cannot fail");
    let mut builder = ctx.block_builder(&mut state).expect("block builder");
    let mut info = ExecutionInfo::default();
    black_box(
        ctx.execute_best_transactions(
            &mut info,
            &mut builder,
            parkable(pool, Some(resting)),
            Some(resting),
            None,
        )
        .expect("in-memory execution cannot fail"),
    );
    (builder.executor().receipts().len(), info.validity_inclusions.len())
}

/// Builds [`BLOCKS`] consecutive blocks, carrying the resting set.
fn run_blocks(ctx: &Ctx, pool: &Pool, db: &InMemoryDB) {
    let mut resting = RestingPredicates::new(DEFAULT_PREDICATE_BUCKET_ORDERED_THRESHOLD);
    let mut parent = B256::ZERO;
    for block in 1..=BLOCKS {
        // The production builder passes the pre-block writes; this loop makes none.
        resting.begin_block(parent, block, Some(&TransitionState::default()));
        let shared = SharedRestingPredicates::new(resting);
        let included = run_block(ctx, pool, db, &shared);
        assert_eq!(included, (FILLER_PER_BLOCK, 0));
        resting = shared.take_predicates();
        parent = B256::from(U256::from(block));
        resting.end_block(parent);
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

    const ORDERS: usize = 8;
    let (pool, db) = build_loop_pool(0, ORDERS);
    let ctx = payload_context(populated_rejection_cache(0));
    c.bench_function("native_build_loop/sealed_evidence/8_orders_16_predicates", |b| {
        b.iter(|| {
            let resting = SharedRestingPredicates::new(RestingPredicates::new(
                DEFAULT_PREDICATE_BUCKET_ORDERED_THRESHOLD,
            ));
            assert_eq!(run_block(&ctx, &pool, &db, &resting), (FILLER_PER_BLOCK, ORDERS));
        });
    });

    let mut group = c.benchmark_group("native_build_loop/resting_predicates");
    group.sample_size(10).measurement_time(Duration::from_secs(20));
    for resting in RESTING_COUNTS {
        let (pool, db) = build_loop_pool(resting, 0);
        for rejected in REJECTED_COUNTS {
            // The empty-cache case keeps its original name so earlier results stay comparable.
            let rejected_suffix =
                if rejected == 0 { String::new() } else { format!("/rejected={rejected}") };
            let ctx = payload_context(populated_rejection_cache(rejected));
            group.bench_function(
                format!("resting={resting}/blocks={BLOCKS}{rejected_suffix}"),
                |b| b.iter(|| run_blocks(&ctx, &pool, &db)),
            );
        }
    }
    group.finish();
}

criterion_group!(benches, native_build_loop_benches);
criterion_main!(benches);
