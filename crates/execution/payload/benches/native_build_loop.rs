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
//! The mempool variant builds the same blocks through
//! `BasePayloadBuilderCtx::execute_mempool_transactions`, from a mempool holding the same
//! workload: the resting transactions wait on their balance there, so no build offers them.

#[path = "fixtures/native_build_loop.rs"]
mod fixture;

use std::{hint::black_box, sync::Arc, time::Duration};

use alloy_primitives::{B256, U256};
use base_common_consensus::Predeploys;
use base_common_genesis::BaseUpgrade;
use base_execution_payload_builder::{
    DEFAULT_PREDICATE_BUCKET_ORDERED_THRESHOLD, RestingPredicates, SharedRestingPredicates,
    builder::ExecutionInfo,
};
use base_mempool::Op;
use base_mempool_actor::{
    ChainSource, Mempool, MempoolConfig, Threads, Verdict,
    test_utils::{CHAIN_ID, EXPIRY, GWEI, MemoryChain, signer, transfer, with_predicates},
};
use base_mempool_check::{Predicate, Submission, test_utils::MemoryState};
use base_observability_events::{
    GlobalTransactionEventWriter, TransactionEventProducer, TransactionEventWriterConfig,
};
use criterion::{Criterion, criterion_group, criterion_main};
use fixture::{
    Ctx, FILLER_PER_BLOCK, Pool, parkable, payload_context, populated_rejection_cache, resting_pool,
};
use reth_evm::execute::{BlockBuilder, BlockExecutor};
use reth_primitives_traits::SealedHeader;
use reth_revm::db::State;
use revm::{
    database::{InMemoryDB, TransitionState},
    state::AccountInfo,
};
use tokio::runtime::Runtime;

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

/// A mempool holding `resting` transactions waiting on a balance that never comes, each from its
/// own sender, plus one block of filler transfers, its chain, and the block state funding every
/// sender.
fn resting_mempool(resting: usize) -> (Mempool, Threads, Arc<MemoryChain>, InMemoryDB) {
    let senders = (resting + FILLER_PER_BLOCK) as u64;
    let mut genesis = MemoryState::default();
    let mut db = InMemoryDB::default();
    for n in 0..senders {
        let address = signer(n).address();
        genesis.fund(address, U256::from(u128::MAX));
        db.insert_account_info(
            address,
            AccountInfo { balance: U256::from(u128::MAX), ..Default::default() },
        );
    }
    let chain = Arc::new(MemoryChain::new(genesis, BaseUpgrade::Jovian, &[]));
    let (mempool, threads) =
        Mempool::start(MempoolConfig::new(CHAIN_ID), Arc::clone(&chain) as Arc<dyn ChainSource>)
            .expect("the mempool starts");
    let txs: Vec<Submission> = (0..senders)
        .map(|n| {
            if n < resting as u64 {
                let predicate = Predicate::Balance {
                    address: signer(senders + n).address(),
                    op: Op::Eq,
                    value: U256::ONE,
                };
                with_predicates(transfer(&signer(n), 0, 10 * GWEI, 10), vec![predicate, EXPIRY])
            } else {
                transfer(&signer(n), 0, 10 * GWEI, 1)
            }
        })
        .collect();
    let verdicts = Runtime::new().expect("a runtime").block_on(async {
        let mut verdicts = Vec::new();
        for batch in txs.chunks(Mempool::ADMIT_BATCH) {
            verdicts.extend(mempool.submit(batch.to_vec()).await);
        }
        verdicts
    });
    assert!(verdicts.iter().all(|verdict| *verdict == Verdict::Held));
    (mempool, threads, chain, db)
}

/// Builds [`BLOCKS`] blocks on the mempool's head, each from the mempool.
fn run_mempool_blocks(ctx: &Ctx, mempool: &Mempool, db: &InMemoryDB) {
    for _ in 0..BLOCKS {
        let mut state = State::builder().with_database(db.clone()).with_bundle_update().build();
        state.load_cache_account(Predeploys::L1_BLOCK_INFO).expect("in-memory load cannot fail");
        let mut builder = ctx.block_builder(&mut state).expect("block builder");
        let mut info = ExecutionInfo::default();
        black_box(
            ctx.execute_mempool_transactions(
                &mut info,
                &mut builder,
                mempool,
                Some(&TransitionState::default()),
            )
            .expect("in-memory execution cannot fail"),
        );
        assert_eq!(builder.executor().receipts().len(), FILLER_PER_BLOCK);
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

    let mut group = c.benchmark_group("native_build_loop/mempool");
    group.sample_size(10).measurement_time(Duration::from_secs(20));
    for resting in RESTING_COUNTS {
        let (mempool, threads, chain, db) = resting_mempool(resting);
        let mut ctx = payload_context(populated_rejection_cache(0));
        let parent = ctx.config.parent_header.header().clone();
        ctx.config.parent_header = Arc::new(SealedHeader::new(parent, chain.tip_hash()));
        group.bench_function(format!("resting={resting}/blocks={BLOCKS}"), |b| {
            b.iter(|| run_mempool_blocks(&ctx, &mempool, &db))
        });
        mempool.stop();
        threads.join().expect("the mempool threads end");
    }
    group.finish();
}

criterion_group!(benches, native_build_loop_benches);
criterion_main!(benches);
