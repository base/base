//! Admission throughput through the check workers and the actor, build latency and wake lookups
//! on a full pool, with and without a full validity budget of transactions waiting on state
//! (each on its own storage slot, or all on one), the latency of a build that first applies a
//! full block, and the time a round of checks again takes on a large pool.

use std::{
    hint::black_box,
    num::NonZeroUsize,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use alloy_primitives::{Address, B256, TxHash, U256};
use base_common_genesis::BaseUpgrade;
use base_mempool::{Key, Op, Status, StorageSlot};
use base_mempool_actor::{
    ChainSource, Mempool, MempoolConfig, Threads, Verdict,
    test_utils::{CHAIN_ID, EXPIRY, GWEI, MemoryChain, hash_of, signer, transfer, with_predicates},
};
use base_mempool_check::{Predicate, Submission, test_utils::MemoryState};
use criterion::{
    BatchSize, BenchmarkGroup, Criterion, Throughput, criterion_group, criterion_main,
    measurement::WallTime,
};
use tokio::runtime::Runtime;

const SENDERS: u64 = 2_000;
const NONCES: u64 = 4;
/// Validity transactions waiting on state in each build bench, and whether they all wait on one
/// storage slot; 40k fills the default validity budget.
const WAITING: [(u64, bool); 3] = [(0, false), (40_000, false), (40_000, true)];
const WORKERS: usize = 8;
/// Accounts and storage slots a full block changes in the apply bench: about what 1,000
/// transactions write.
const BLOCK_CHANGES: u64 = 1_000;
/// Ready transactions in each large build bench: four fifths regular transfers (`NONCES` per
/// sender), one fifth validity transactions whose condition holds, each on its own slot.
const LARGE_READY: [u64; 2] = [50_000, 100_000];
/// Senders in the recheck bench: `NONCES` transactions each, 100k in all.
const RECHECKED_SENDERS: u64 = 25_000;
const CONTRACT: Address = Address::repeat_byte(0xc0);

fn genesis() -> MemoryState {
    let mut state = MemoryState::default();
    for n in 0..SENDERS + WAITING[1].0 {
        state.fund(signer(n).address(), U256::from(10u128.pow(24)));
    }
    state
}

/// Ready transfers from `senders` senders: `NONCES` each, fees varying by sender.
fn transfers(senders: u64) -> Vec<Submission> {
    (0..senders)
        .flat_map(|n| {
            let signer = signer(n);
            let tip = GWEI + u128::from(n % 97) * GWEI / 100;
            (0..NONCES)
                .map(move |nonce| transfer(&signer, nonce, 10 * GWEI, tip))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// `count` validity transactions, each waiting for its own storage slot to be 1, or for slot 0
/// to hold its own value. Either way, writing 1 to slot 0 wakes the first one only.
fn waiting(count: u64, one_slot: bool) -> Vec<Submission> {
    (0..count)
        .map(|n| {
            let (slot, value) = if one_slot { (0, n + 1) } else { (n, 1) };
            let predicate = Predicate::Storage {
                address: CONTRACT,
                slot: U256::from(slot),
                mask: U256::MAX,
                op: Op::Eq,
                value: U256::from(value),
            };
            let predicates = vec![predicate, EXPIRY];
            with_predicates(transfer(&signer(SENDERS + n), 0, 10 * GWEI, GWEI), predicates)
        })
        .collect()
}

fn start(chain: &Arc<MemoryChain>) -> (Mempool, Threads) {
    let config = MempoolConfig {
        workers: NonZeroUsize::new(WORKERS).unwrap(),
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
    let recovered = transfers(SENDERS);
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
    for (waiting_txs, one_slot) in WAITING {
        let chain = Arc::new(MemoryChain::new(genesis(), BaseUpgrade::Jovian, &[]));
        let (mempool, threads) = start(&chain);
        let held = runtime.block_on(async {
            submit_all(&mempool, &transfers(SENDERS)).await
                + submit_all(&mempool, &waiting(waiting_txs, one_slot)).await
        });
        assert_eq!(held, (SENDERS * NONCES + waiting_txs) as usize);
        let head = chain.tip_hash();
        let view = mempool.build(head, chain.attributes_after(head)).expect("the mempool runs");
        assert_eq!(view.txs.len(), (SENDERS * NONCES) as usize);
        let first = Key::Storage(StorageSlot { address: CONTRACT, slot: U256::ZERO });
        let woken = mempool.wake_index(first, head).wake(U256::ZERO, U256::from(1));
        assert_eq!(woken.len(), usize::from(waiting_txs > 0));
        let name = format!("{waiting_txs}_waiting{}", if one_slot { "_one_slot" } else { "" });
        build_group(&mut group, &mempool, &chain, &name);
        // A build's first write to the key: it copies the key's wake_index, then wakes. The builds
        // above moved the pool to a sibling, and wake_index are served at the pool's head only.
        mempool.build(head, chain.attributes_after(head)).expect("the mempool runs");
        group.bench_function(format!("wake_index/{name}"), |b| {
            b.iter(|| black_box(mempool.wake_index(first, head).wake(U256::ZERO, U256::from(1))));
        });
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
    name: &str,
) {
    let head = chain.tip_hash();
    let attributes = chain.attributes_after(head);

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

    group.bench_function(format!("at_head/{name}"), |b| {
        b.iter(|| black_box(mempool.build(head, attributes)));
    });
    let mut turn = 0;
    group.bench_function(format!("reorg_each_build/{name}"), |b| {
        b.iter(|| {
            turn ^= 1;
            let parent = siblings[turn];
            black_box(mempool.build(parent, chain.attributes_after(parent)))
        });
    });
}

/// A build on a large pool, at the head, so the time is the handoff of the Ready transactions:
/// the round trip the writer spends on it, and apart, dropping the view on the builder's thread.
fn bench_build_large(c: &mut Criterion) {
    let runtime = Runtime::new().unwrap();
    let mut group = c.benchmark_group("build_large");
    group.sample_size(20).measurement_time(Duration::from_secs(5));
    for ready in LARGE_READY {
        let (regular_senders, validity) = (ready * 4 / 5 / NONCES, ready / 5);
        let mut state = MemoryState::default();
        for n in 0..regular_senders + validity {
            state.fund(signer(n).address(), U256::from(10u128.pow(24)));
        }
        let chain = Arc::new(MemoryChain::new(state, BaseUpgrade::Jovian, &[]));
        let (mempool, threads) = start(&chain);
        let holding: Vec<Submission> = (0..validity)
            .map(|n| {
                let predicate = Predicate::Storage {
                    address: CONTRACT,
                    slot: U256::from(n),
                    mask: U256::MAX,
                    op: Op::Eq,
                    value: U256::ZERO,
                };
                let sender = signer(regular_senders + n);
                let tx = transfer(&sender, 0, 10 * GWEI, GWEI + u128::from(n % 89) * GWEI / 100);
                with_predicates(tx, vec![predicate, EXPIRY])
            })
            .collect();
        let held = runtime.block_on(async {
            submit_all(&mempool, &transfers(regular_senders)).await
                + submit_all(&mempool, &holding).await
        });
        assert_eq!(held, ready as usize);
        let head = chain.tip_hash();
        let attributes = chain.attributes_after(head);
        let view = mempool.build(head, attributes).expect("the mempool runs");
        assert_eq!(view.txs.len(), ready as usize);
        group.throughput(Throughput::Elements(ready));
        group.bench_function(format!("at_head/{ready}"), |b| {
            b.iter_custom(|iters| {
                let mut total = Duration::ZERO;
                for _ in 0..iters {
                    let start = Instant::now();
                    let view = mempool.build(head, attributes);
                    total += start.elapsed();
                    drop(black_box(view));
                }
                total
            });
        });
        group.bench_function(format!("drop_view/{ready}"), |b| {
            b.iter_batched(
                || mempool.build(head, attributes),
                |view| drop(black_box(view)),
                BatchSize::PerIteration,
            );
        });
        mempool.stop();
        threads.join().unwrap();
    }
    group.finish();
}

/// The latency of a build as the sequencer sees it: the parent is a new full block the pool has
/// not applied yet, since a build outranks the chain notification. The build applies it inline,
/// sets the block's environment, and lists the 8k Ready transactions. The block changes the
/// balance of `BLOCK_CHANGES` pool senders, so their funding is walked again, and as many storage
/// slots; it consumes no nonce, so the pool keeps its size.
fn bench_apply_and_build(c: &mut Criterion) {
    let runtime = Runtime::new().unwrap();
    let mut state = MemoryState::default();
    for n in 0..SENDERS {
        state.fund(signer(n).address(), U256::from(10u128.pow(24)));
    }
    // Every block keeps a copy of the state, so this chain funds the pool's senders only.
    let chain = Arc::new(MemoryChain::new(state, BaseUpgrade::Jovian, &[]));
    let (mempool, threads) = start(&chain);
    let held = runtime.block_on(submit_all(&mempool, &transfers(SENDERS)));
    assert_eq!(held, (SENDERS * NONCES) as usize);
    let changed: Vec<Address> = (0..BLOCK_CHANGES).map(|n| signer(n).address()).collect();
    let mut round = 0u64;
    let mut next_block = || {
        round += 1;
        chain.child(chain.tip_hash(), Vec::new(), |state| {
            for (n, address) in changed.iter().enumerate() {
                state.accounts.get_mut(address).unwrap().balance -= U256::from(1);
                state.set_storage(CONTRACT, U256::from(n), U256::from(round));
            }
        })
    };

    let mut group = c.benchmark_group("build");
    group.sample_size(10).warm_up_time(Duration::from_millis(500));
    group.measurement_time(Duration::from_secs(2));
    group.bench_function(format!("apply_block/{BLOCK_CHANGES}_accounts"), |b| {
        b.iter_custom(|iters| {
            let mut total = Duration::ZERO;
            for _ in 0..iters {
                let parent = next_block();
                let attributes = chain.attributes_after(parent);
                let start = Instant::now();
                let view = mempool.build(parent, attributes).expect("the mempool runs");
                total += start.elapsed();
                assert_eq!(view.txs.len(), (SENDERS * NONCES) as usize);
                chain.set_tip(parent);
            }
            total
        });
    });
    group.finish();
    mempool.stop();
    threads.join().unwrap();
}

/// A round of checks again on a pool of 100k Ready transactions: from the block that starts it
/// until every transaction is Ready again. A rules change keeps each one pooled and Parked
/// meanwhile; a resync drops them all and each comes back as a new arrival.
fn bench_recheck(c: &mut Criterion) {
    let runtime = Runtime::new().unwrap();
    // Every block switches the rules, so each new head checks every transaction again.
    let forks: Vec<(u64, BaseUpgrade)> = (2..10_000)
        .map(|number| {
            (number, if number % 2 == 0 { BaseUpgrade::Azul } else { BaseUpgrade::Jovian })
        })
        .collect();
    let chain = Arc::new(MemoryChain::new(genesis(), BaseUpgrade::Jovian, &forks));
    let (mempool, threads) = start(&chain);
    let txs = transfers(RECHECKED_SENDERS);
    assert_eq!(runtime.block_on(submit_all(&mempool, &txs)), txs.len());
    let hashes: Vec<TxHash> = txs.iter().map(hash_of).collect();

    let mut group = c.benchmark_group("recheck");
    group.sample_size(10);
    group.bench_function(format!("rules_change/{}", txs.len()), |b| {
        b.iter_custom(|iters| {
            (0..iters)
                .map(|_| round(&mempool, &chain, &hashes, chain.extend_empty(chain.tip_hash(), 1)))
                .sum()
        });
    });
    group.bench_function(format!("resync/{}", txs.len()), |b| {
        b.iter_custom(|iters| {
            (0..iters)
                .map(|_| {
                    // The node dropped the block in between: the walk is lost.
                    let gap = chain.extend_empty(chain.tip_hash(), 1);
                    chain.forget(gap);
                    round(&mempool, &chain, &hashes, chain.extend_empty(gap, 1))
                })
                .sum()
        });
    });
    group.finish();
    mempool.stop();
    threads.join().unwrap();
}

/// Makes `next` the tip and times until the pool is there and every one of `hashes` is Ready.
fn round(mempool: &Mempool, chain: &MemoryChain, hashes: &[TxHash], next: B256) -> Duration {
    let start = Instant::now();
    chain.set_tip(next);
    mempool.chain_changed();
    while mempool.head().id().hash != next {
        thread::sleep(Duration::from_micros(50));
    }
    for hash in hashes {
        while mempool.get(hash).map(|record| record.status) != Some(Status::Ready) {
            thread::sleep(Duration::from_micros(50));
        }
    }
    start.elapsed()
}

criterion_group!(
    benches,
    bench_admit,
    bench_build,
    bench_build_large,
    bench_apply_and_build,
    bench_recheck
);
criterion_main!(benches);
