//! End-to-end benchmark of the native payload builder's selection loop across consecutive blocks.
//!
//! Each iteration builds [`BLOCKS`] one-shot blocks, the post-Denim shape, through
//! `BasePayloadBuilderCtx::execute_best_transactions`. The pool holds `resting` validity
//! transactions whose balance predicates never become satisfied, plus enough plain transfers to
//! fill every block. Transaction events are enabled, as in production.
//!
//! Only the first block evaluates the resting transactions; later blocks hold them back
//! unevaluated. Every block builds on the same parent state, so the carried set stays valid from
//! block to block.
//!
//! For per-block timings with the production validity pool instead of Criterion's pending pool:
//! ```sh
//! NATIVE_CAPACITY=40000,600000,1000000 cargo bench -p base-execution-payload-builder --bench native_build_loop
//! NATIVE_CAPACITY=1000000 NATIVE_WAKE=40000 cargo bench -p base-execution-payload-builder --bench native_build_loop
//! NATIVE_CAPACITY=1000000 NATIVE_BLOCKS=500 cargo bench -p base-execution-payload-builder --bench native_build_loop
//! NATIVE_CAPACITY=1000000 NATIVE_CAPPED=1000000 NATIVE_ARRIVALS=3333 cargo bench -p base-execution-payload-builder --bench native_build_loop
//! NATIVE_CAPACITY=750000 NATIVE_PACED=fixed cargo bench -p base-execution-payload-builder --bench native_build_loop
//! NATIVE_CAPACITY=750000 NATIVE_PACED=mixed cargo bench -p base-execution-payload-builder --bench native_build_loop
//! ```
//! Each mode builds a fresh pool capped at `NATIVE_CAPACITY` validity transactions and `4 GiB`.
//! `NATIVE_PACED` starts empty. Four producers collectively admit batches of 25 every 2 ms
//! alongside 600 builds (`NATIVE_BLOCKS`) spaced 200 ms apart. Each build adds 119 ordinary
//! transfers. Every 50 builds the benchmark tries one executable validity probe if none is pending.
//! `fixed` uses one binding fee cap; `mixed` interleaves diverse binding caps and priority fees.
//! Both alternate base fees by 1% and expire blockers after 300 blocks. Setup precomputes funded
//! transactions, hashes and compressed sizes. Output ends with `batch,id,start_lag_us,due_to_done_us,rejected`
//! rows. Block and batch completion times include scheduling lag. No state roots or networking.
//!
//! `NATIVE_ARRIVALS` selects consecutive canonical commits with fresh ordinary senders and that
//! many higher-tip blockers per subsequent build. The initial `NATIVE_CAPPED` blockers have a
//! binding fee cap. Base fees alternate by 1%. Initial blockers expire in staggered cohorts;
//! the probe and new arrivals get 300 blocks (60 s at a simulated 200 ms cadence). `NATIVE_BLOCKS`
//! may shorten the run. Admission (including fixture setup) and canonical maintenance are timed
//! separately. Headers and mined hash lists model commits without calculating a state root.
//! `probe_evicted=true` means higher bids displaced the probe before selection. The run ends
//! after that row, just as it does when the probe commits or expires.
//!
//! `NATIVE_BLOCKS` runs pool mode from cold until the probe commits or the block count is reached,
//! always with the production predicate budget, without a seed or burst.
//! `NATIVE_CAPACITY` counts validity transactions including one executable probe. `NATIVE_WAKE`
//! gives that many blockers a shared balance predicate and adds a pool-mode wake block. `seed`
//! lifts the 10 ms predicate budget for one block to finish parking. All other rows use defaults.
//! Timings run from before carry through dormancy seal, excluding block assembly, state root,
//! canonical updates and any external finalize signal. `miss` means no commit in the scan.

#[path = "fixtures/capacity.rs"]
mod capacity;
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
    Ctx, FILLER_PER_BLOCK, Pool, parkable, payload_context, populated_rejection_cache, resting_pool,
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

/// Runs the selection loop for one block and returns the number of included transactions.
fn run_block(ctx: &Ctx, pool: &Pool, db: &InMemoryDB, resting: &SharedRestingPredicates) -> usize {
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
    builder.executor().receipts().len()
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
        assert_eq!(included, FILLER_PER_BLOCK);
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

    if let Ok(sizes) = std::env::var("NATIVE_CAPACITY") {
        capacity::run(&sizes);
        return;
    }

    let mut group = c.benchmark_group("native_build_loop/resting_predicates");
    group.sample_size(10).measurement_time(Duration::from_secs(20));
    for resting in RESTING_COUNTS {
        let (pool, db) = resting_pool(resting);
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
