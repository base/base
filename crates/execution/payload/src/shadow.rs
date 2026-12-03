//! Shadow mode on the build path: the node's pool builds the block, while a thread of its own
//! asks the mempool for the same build and compares what the block included with what the
//! mempool offered.

use std::{
    collections::HashSet,
    io,
    sync::mpsc::{self, Receiver, SyncSender},
    thread,
    time::{Duration, Instant},
};

use alloy_primitives::{B256, TxHash};
use base_mempool_actor::{BuildAttributes, Mempool, MempoolMetrics};
use tokio::sync::oneshot;
use tracing::warn;

/// A build to compare: its parent, its attributes, and where the block's pool transactions
/// arrive once it is built.
pub type ShadowBuild = (B256, BuildAttributes, oneshot::Receiver<Vec<TxHash>>);

/// The handle of the shadow thread, which compares one build at a time. The live build never
/// waits on it: a build that finds it busy is dropped.
#[derive(Debug, Clone)]
pub struct ShadowBuilds {
    requests: SyncSender<ShadowBuild>,
}

impl ShadowBuilds {
    /// The shortest time between two logs of a transaction the mempool did not offer.
    pub const LOG_INTERVAL: Duration = Duration::from_secs(1);

    /// Starts the shadow thread on `mempool`. It ends once every handle is dropped.
    pub fn spawn(mempool: Mempool) -> io::Result<Self> {
        // A rendezvous channel: a request goes through only while the thread waits for one.
        let (requests, receiver) = mpsc::sync_channel(0);
        thread::Builder::new()
            .name("mempool-shadow".into())
            .spawn(move || Self::run(&mempool, &receiver))?;
        Ok(Self { requests })
    }

    /// Asks for the shadow build of the child of `parent` with `attributes`, unless the thread
    /// is busy: then the build is dropped and counted. Send the block's pool transactions on the
    /// returned sender once the block is built; dropping it abandons the comparison.
    pub fn start(
        &self,
        parent: B256,
        attributes: BuildAttributes,
    ) -> Option<oneshot::Sender<Vec<TxHash>>> {
        let (included, receiver) = oneshot::channel();
        if self.requests.try_send((parent, attributes, receiver)).is_err() {
            MempoolMetrics::shadow_dropped().increment(1);
            return None;
        }
        Some(included)
    }

    /// Builds each request on the mempool, timing the round trip, then counts the block's pool
    /// transactions by whether the build offered them as Ready.
    fn run(mempool: &Mempool, requests: &Receiver<ShadowBuild>) {
        let mut last_log: Option<Instant> = None;
        while let Ok((parent, attributes, included)) = requests.recv() {
            let start = Instant::now();
            let view = mempool.build(parent, attributes);
            MempoolMetrics::build_seconds().record(start.elapsed().as_secs_f64());
            let Some(view) = view else { continue };
            let Ok(included) = included.blocking_recv() else { continue };
            let ready: HashSet<TxHash> =
                view.txs.iter().map(|candidate| candidate.tx.hash()).collect();
            for hash in included {
                let offered = ready.contains(&hash);
                MempoolMetrics::shadow_included(if offered { "true" } else { "false" })
                    .increment(1);
                if !offered && last_log.is_none_or(|at| at.elapsed() >= Self::LOG_INTERVAL) {
                    last_log = Some(Instant::now());
                    warn!(
                        tx = %hash,
                        record = ?mempool.get(&hash),
                        "the block included a transaction the mempool did not offer"
                    );
                }
            }
        }
    }
}
