//! Starts the pool on a reth node and ties its threads to the node's tasks.

use std::sync::Arc;

use base_mempool_actor::{Mempool, MempoolConfig};
use futures::StreamExt;
use reth_tasks::TaskExecutor;
use tokio_stream::wrappers::BroadcastStream;
use tracing::error;

use crate::{RethChain, RethProvider, RethStartError};

/// The mempool of a reth node.
#[derive(Debug, Clone, Copy)]
pub struct RethMempool;

impl RethMempool {
    /// Starts the pool at the node's canonical head and keeps it on the node's chain until the
    /// node shuts down.
    ///
    /// Every change of the canonical chain wakes the pool, a missed one too: the pool reads
    /// the head and pulls the blocks it lacks. When `critical`, a panic in the pool stops the
    /// node; otherwise it is logged and the pool stays stopped while the node runs: builds
    /// get no pool transactions and submissions are answered busy.
    ///
    /// The pool reads the head's state from reth's in-memory chain, so reth must keep the head
    /// in memory (`--engine.memory-block-buffer-target` above 0, as by default).
    pub fn start<P: RethProvider>(
        provider: P,
        executor: &TaskExecutor,
        config: MempoolConfig,
        critical: bool,
    ) -> Result<Mempool, RethStartError> {
        let chain = Arc::new(RethChain::new(provider.clone())?);
        let (mempool, threads) = Mempool::start(config, chain)?;
        if critical {
            executor.spawn_critical_blocking_task("mempool", async move {
                if let Err(panic) = threads.join() {
                    std::panic::resume_unwind(panic);
                }
            });
        } else {
            executor.spawn_blocking(move || {
                if threads.join().is_err() {
                    error!("the mempool panicked and stopped; the node runs without it");
                }
            });
        }
        let events = BroadcastStream::new(provider.subscribe_to_canonical_state());
        let handle = mempool.clone();
        executor.spawn_with_graceful_shutdown_signal(|shutdown| async move {
            let mut events = events.take_until(shutdown);
            while events.next().await.is_some() {
                handle.chain_changed();
            }
            handle.stop();
        });
        Ok(mempool)
    }
}
