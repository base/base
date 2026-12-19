//! Temporary scale probe (not committed).
#[path = "fixtures/native_build_loop.rs"]
mod fixture;
use std::time::{Duration, Instant};

use alloy_primitives::{B256, U256};
use base_common_consensus::Predeploys;
use base_execution_payload_builder::builder::ExecutionInfo;
use fixture::{Pool, payload_context, populated_rejection_cache, scenario_pool};
use reth_evm::execute::{BlockBuilder, BlockExecutor};
use reth_revm::db::State;
#[global_allocator]
static ALLOC: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;
fn main() {
    let n: usize = std::env::var("N").unwrap().parse().unwrap();
    let cutoff: u64 =
        std::env::var("CUTOFF_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(u64::MAX);
    let t = Instant::now();
    let f = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
    let (pool, db) = scenario_pool(n, f("ELIGIBLE"), f("WAKE"));
    eprintln!("N={n} populate={:?}", t.elapsed());
    let mut ctx = payload_context(populated_rejection_cache(0));
    ctx.builder_config.predicate_eval_hard_cutoff = Duration::from_millis(cutoff);
    let blocks: u64 = std::env::var("BLOCKS").ok().and_then(|v| v.parse().ok()).unwrap_or(8);
    let rss = || {
        let mut u: libc::rusage = unsafe { std::mem::zeroed() };
        unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) };
        u.ru_maxrss / 1024
    };
    eprintln!("rss_kb={}", rss());
    for block in 1..=blocks {
        let t = Instant::now();
        let mut state = State::builder().with_database(db.clone()).with_bundle_update().build();
        state.load_cache_account(Predeploys::L1_BLOCK_INFO).unwrap();
        let mut builder = ctx.block_builder(&mut state).unwrap();
        let mut info = ExecutionInfo::default();
        let t0 = Instant::now();
        let (txs, mut build) = Pool::begin(&pool, block);
        let snap = t0.elapsed();
        ctx.execute_best_transactions(&mut info, &mut builder, txs, Some(&mut build)).unwrap();
        let exec = t0.elapsed();
        build.seal(B256::from(U256::from(block)), Vec::new());
        let n_rec = builder.executor().receipts().len();
        eprintln!(
            "block={block} snapshot={snap:?} select+exec={exec:?} seal_total={:?} included={n_rec}",
            t.elapsed()
        );
    }
}
