//! Starts the pool on a reth node and ties its threads to the node's tasks.

use std::sync::Arc;

use base_mempool_actor::{Mempool, MempoolConfig};
use futures::StreamExt;
use reth_tasks::TaskExecutor;
use tokio_stream::wrappers::BroadcastStream;

use crate::{RethChain, RethProvider, RethStartError};

/// The mempool of a reth node.
#[derive(Debug, Clone, Copy)]
pub struct RethMempool;

impl RethMempool {
    /// Starts the pool at the node's canonical head and keeps it on the node's chain until the
    /// node shuts down. A panic in the pool stops the node.
    pub fn start<P: RethProvider>(
        provider: P,
        executor: &TaskExecutor,
        config: MempoolConfig,
    ) -> Result<Mempool, RethStartError> {
        // Subscribe before reading the head so a block arriving during startup is not missed.
        let events = BroadcastStream::new(provider.subscribe_to_canonical_state());
        let chain = Arc::new(RethChain::new(provider)?);
        let (mempool, threads) = Mempool::start(config, chain)?;
        executor.spawn_critical_blocking_task("mempool", async move {
            if let Err(panic) = threads.join() {
                std::panic::resume_unwind(panic);
            }
        });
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
