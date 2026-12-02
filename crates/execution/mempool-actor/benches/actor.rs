//! Admission throughput through the check workers and the actor, and build latency on a full
//! pool, with and without a full validity budget of transactions waiting on state.

use std::{hint::black_box, num::NonZeroUsize, sync::Arc, time::Duration};

use alloy_primitives::{Address, U256};
use base_common_genesis::BaseUpgrade;
use base_mempool::{Key, Op, StorageSlot};
use base_mempool_actor::{
    Build, ChainSource, Mempool, MempoolConfig, Threads, Verdict,
    test_utils::{CHAIN_ID, GWEI, MemoryChain, signer, transfer, with_predicates},
};
use base_mempool_check::{Predicate, Submission, test_utils::MemoryState};
use criterion::{
    BatchSize, BenchmarkGroup, Criterion, Throughput, criterion_group, criterion_main,
    measurement::WallTime,
};
use tokio::runtime::Runtime;

const SENDERS: u64 = 2_000;
const NONCES: u64 = 4;
/// Validity transactions waiting on state in each build bench; the second fills the default
/// validity budget.
const WAITING: [u64; 2] = [0, 40_000];
const WORKERS: usize = 8;
const CONTRACT: Address = Address::repeat_byte(0xc0);

fn genesis() -> MemoryState {
    let mut state = MemoryState::default();
    for n in 0..SENDERS + WAITING[1] {
        state.fund(signer(n).address(), U256::from(10u128.pow(24)));
    }
    state
}

/// Ready transfers: `NONCES` per sender, fees varying by sender.
fn transfers() -> Vec<Submission> {
    (0..SENDERS)
        .flat_map(|n| {
            let signer = signer(n);
            let tip = GWEI + u128::from(n % 97) * GWEI / 100;
            (0..NONCES)
                .map(move |nonce| transfer(&signer, nonce, 10 * GWEI, tip))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// `count` validity transactions, each waiting on its own storage slot.
fn waiting(count: u64) -> Vec<Submission> {
    (0..count)
        .map(|n| {
            let predicate = Predicate::Storage {
                address: CONTRACT,
                slot: U256::from(n),
                mask: U256::MAX,
                op: Op::Eq,
                value: U256::from(1),
            };
            with_predicates(transfer(&signer(SENDERS + n), 0, 10 * GWEI, GWEI), vec![predicate])
        })
        .collect()
}

fn start(chain: &Arc<MemoryChain>) -> (Mempool, Threads) {
    let config = MempoolConfig {
        workers: NonZeroUsize::new(WORKERS).unwrap(),
        max_queued_checks: 1_024,
        ..MempoolConfig::new(CHAIN_ID)
    };
    Mempool::start(config, Arc::clone(chain) as Arc<dyn ChainSource>).unwrap()
}

/// Submits `txs` in concurrent batches of one admission each, as many RPC calls would.
async fn submit_all(mempool: &Mempool, txs: &[Submission]) -> usize {
    let tasks: Vec<_> = txs
        .chunks(Mempool::ADMIT_BATCH)
        .map(|batch| {
            let (mempool, batch) = (mempool.clone(), batch.to_vec());
            tokio::spawn(async move { mempool.submit(batch).await })
        })
        .collect();
    let mut held = 0;
    for task in tasks {
        held += task.await.unwrap().iter().filter(|verdict| **verdict == Verdict::Held).count();
    }
    held
}

fn bench_admit(c: &mut Criterion) {
    let runtime = Runtime::new().unwrap();
    let chain = Arc::new(MemoryChain::new(genesis(), BaseUpgrade::Jovian, &[]));
    let recovered = transfers();
    let forwarded: Vec<Submission> = recovered
        .iter()
        .enumerate()
        .map(|(i, tx)| Submission {
            sender: Some(signer(i as u64 / NONCES).address()),
            ..tx.clone()
        })
        .collect();

    let mut group = c.benchmark_group("admit");
    group.sample_size(10).measurement_time(Duration::from_secs(10));
    group.throughput(Throughput::Elements(recovered.len() as u64));
    for (name, txs) in [("recover_sender", &recovered), ("forwarded_sender", &forwarded)] {
        group.bench_function(name, |b| {
            b.iter_batched(
                || start(&chain),
                |(mempool, threads)| {
                    let held = runtime.block_on(submit_all(&mempool, txs));
                    assert_eq!(held, txs.len());
                    mempool.stop();
                    threads.join().unwrap();
                },
                BatchSize::PerIteration,
            );
        });
    }
    group.finish();
}

fn bench_build(c: &mut Criterion) {
    let runtime = Runtime::new().unwrap();
    let mut group = c.benchmark_group("build");
    for waiting_txs in WAITING {
        let chain = Arc::new(MemoryChain::new(genesis(), BaseUpgrade::Jovian, &[]));
        let (mempool, threads) = start(&chain);
        let held = runtime.block_on(async {
            submit_all(&mempool, &transfers()).await
                + submit_all(&mempool, &waiting(waiting_txs)).await
        });
        assert_eq!(held, (SENDERS * NONCES + waiting_txs) as usize);
        let head = chain.tip_hash();
        let env = chain.env_after(head);
        let Build::AtParent(view) = mempool.build(head, env) else { panic!("fallback") };
        assert_eq!(view.txs.len(), (SENDERS * NONCES) as usize);
        let first = Key::Storage(StorageSlot { address: CONTRACT, slot: U256::ZERO });
        assert_eq!(mempool.waiting_on(first).len(), usize::from(waiting_txs > 0));
        build_group(&mut group, &mempool, &chain, waiting_txs);
        mempool.stop();
        threads.join().unwrap();
    }
    group.finish();
}

/// Builds at the head, and on alternating sibling blocks.
fn build_group(
    group: &mut BenchmarkGroup<'_, WallTime>,
    mempool: &Mempool,
    chain: &MemoryChain,
    waiting_txs: u64,
) {
    let head = chain.tip_hash();
    let env = chain.env_after(head);

    // Two sibling blocks, each spending one nonce of 100 senders: building on each in turn
    // rewinds one block and applies the other, a reorg on every build.
    let spend = |nonce: u64| {
        move |state: &mut MemoryState| {
            for n in 0..100 {
                state.set_nonce(signer(n).address(), nonce);
            }
        }
    };
    let siblings =
        [chain.child(head, Vec::new(), spend(1)), chain.child(head, Vec::new(), spend(2))];

    group.bench_function(format!("at_head/{waiting_txs}_waiting"), |b| {
        b.iter(|| black_box(mempool.build(head, env)));
    });
    let mut turn = 0;
    group.bench_function(format!("reorg_each_build/{waiting_txs}_waiting"), |b| {
        b.iter(|| {
            turn ^= 1;
            let parent = siblings[turn];
            black_box(mempool.build(parent, chain.env_after(parent)))
        });
    });
}

criterion_group!(benches, bench_admit, bench_build);
criterion_main!(benches);
