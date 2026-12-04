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
use base_mempool::Status;
use base_mempool_actor::{BuildAttributes, Mempool};
use tokio::sync::oneshot;
use tracing::warn;

base_metrics::define_metrics! {
    mempool,
    struct = ShadowMetrics,
    #[describe("Pool transactions the live block included in shadow mode: offered by the mempool's build of the block, or else by their status in the mempool when compared (a Ready one offered too late, a Parked one, or one it does not hold). The status is read once the block is sealed: a mempool that already applied the block no longer holds its transactions, so a real miss can count as absent")]
    #[label(name = "status", default = ["offered", "ready", "parked", "absent"])]
    shadow_included: counter,
    #[describe("Shadow builds dropped because the shadow thread was busy with an earlier one")]
    shadow_dropped: counter,
}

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
            ShadowMetrics::shadow_dropped().increment(1);
            return None;
        }
        Some(included)
    }

    /// Builds each request on the mempool, then counts the block's pool transactions: those
    /// the build offered, and the others by their status in the mempool now. A Parked one may
    /// be one the block's own writes woke, and an absent one may have reached the node's pool
    /// first, or the mempool may already have applied the sealed block; a Ready one was offered
    /// too late.
    fn run(mempool: &Mempool, requests: &Receiver<ShadowBuild>) {
        let [offered_count, ready_count, parked_count, absent_count] =
            ["offered", "ready", "parked", "absent"].map(ShadowMetrics::shadow_included);
        let mut last_log: Option<Instant> = None;
        while let Ok((parent, attributes, included)) = requests.recv() {
            let Some(view) = mempool.build(parent, attributes) else { continue };
            let Ok(included) = included.blocking_recv() else { continue };
            let offered: HashSet<TxHash> =
                view.txs.iter().map(|candidate| candidate.tx.hash()).collect();
            for hash in included {
                if offered.contains(&hash) {
                    offered_count.increment(1);
                    continue;
                }
                let record = mempool.get(&hash);
                let (status, counter) = match record.as_ref().map(|record| record.status) {
                    Some(Status::Ready) => ("ready", &ready_count),
                    Some(Status::Parked) => ("parked", &parked_count),
                    None => ("absent", &absent_count),
                };
                counter.increment(1);
                if last_log.is_none_or(|at| at.elapsed() >= Self::LOG_INTERVAL) {
                    last_log = Some(Instant::now());
                    warn!(
                        tx = %hash,
                        status,
                        record = ?record,
                        "the block included a transaction the mempool did not offer"
                    );
                }
            }
        }
    }
}
