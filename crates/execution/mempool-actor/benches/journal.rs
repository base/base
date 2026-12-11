//! The pool journal's cost on the actor thread: journaling the moves one block causes, with a
//! file-backed transaction journal open, as on the leading sequencer.

use std::{
    hint::black_box,
    thread,
    time::{Duration, Instant},
};

use alloy_primitives::{B256, U256};
use base_mempool::{Effects, Status};
use base_mempool_actor::PoolJournal;
use base_mempool_check::PooledTx;
use base_observability_events::{
    GlobalTransactionEventWriter, TransactionEventProducer, TransactionEventWriterConfig,
};
use criterion::{Criterion, criterion_group, criterion_main};

/// Transactions one base-fee step moves: about what parks in the band one step crosses.
const MOVES: usize = 20_000;
/// Time the writer thread gets to drain one round before the next, so each round measures the
/// enqueue, not a full queue's drop.
const DRAIN: Duration = Duration::from_millis(300);

fn bench_journal(c: &mut Criterion) {
    let events = tempfile::tempdir().expect("temporary event directory");
    GlobalTransactionEventWriter::init(Some(TransactionEventWriterConfig {
        enabled: true,
        queue_capacity: 2 * MOVES,
        ..TransactionEventWriterConfig::disabled(
            TransactionEventProducer::BaseRethNode,
            "bench",
            events.path().join("events.jsonl"),
        )
    }))
    .expect("event writer initializes");
    let mut fx = Effects::<PooledTx>::default();
    fx.moved = (0..MOVES)
        .map(|n| {
            let status = if n % 2 == 0 { Status::Ready } else { Status::Parked };
            (B256::from(U256::from(n)), status)
        })
        .collect();

    let mut group = c.benchmark_group("journal");
    group.sample_size(10);
    group.bench_function(format!("moves/{MOVES}"), |b| {
        b.iter_custom(|iters| {
            let mut spent = Duration::ZERO;
            for _ in 0..iters {
                let start = Instant::now();
                PoolJournal::record(black_box(&fx), false);
                spent += start.elapsed();
                thread::sleep(DRAIN);
            }
            spent
        })
    });
    group.finish();
}

criterion_group!(benches, bench_journal);
criterion_main!(benches);
