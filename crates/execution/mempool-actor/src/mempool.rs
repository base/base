//! The mempool as the node uses it: start it on a chain, submit transactions, build, report.

use core::{fmt, num::NonZeroUsize};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Instant,
};

use alloy_primitives::{Address, B256, TxHash, keccak256};
use base_mempool::{AuditError, Conditional, Config, Key};
use base_mempool_check::{Check, CheckConfig, Head, Submission};
use parking_lot::Mutex;
use tokio::sync::{Notify, oneshot};

use crate::{
    Actor, BuildAttributes, BuildView, ChainSource, CheckQueue, Discard, Failure, KeyWakeables,
    Mailbox, MempoolMetrics, ReadTable, Report, TxRecord, Verdict, Worker,
};

/// Configuration of the mempool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MempoolConfig {
    /// The pool's limits and parameters.
    pub pool: Config,
    /// The check's policy.
    pub check: CheckConfig,
    /// Number of check workers. The default takes every core; on a sequencer the node sets it
    /// to leave cores to block execution.
    pub workers: NonZeroUsize,
}

impl MempoolConfig {
    /// The default configuration for chain `chain_id`.
    pub fn new(chain_id: u64) -> Self {
        Self {
            pool: Config::default(),
            check: CheckConfig::new(chain_id),
            workers: thread::available_parallelism().unwrap_or(NonZeroUsize::MIN),
        }
    }
}

/// Why the mempool did not start.
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    /// The node does not hold its canonical head.
    #[error("the canonical head {0} is not available")]
    HeadUnavailable(B256),
    /// A thread could not be spawned.
    #[error("cannot spawn a mempool thread: {0}")]
    Spawn(#[from] std::io::Error),
}

/// What the actor, the workers and the handles share.
pub struct Shared {
    /// The actor's mailbox.
    pub(crate) mailbox: Mailbox,
    /// The queue in front of the check workers.
    pub(crate) checks: CheckQueue,
    /// The pool's head, which checks read at.
    pub(crate) head: Mutex<Head>,
    /// The read table.
    pub(crate) table: ReadTable,
    /// The chain.
    pub(crate) chain: Arc<dyn ChainSource>,
    /// The check.
    pub(crate) check: Check,
    /// Whether the pool is reloaded: see [`Mempool::is_reloaded`].
    pub(crate) reloaded: AtomicBool,
    /// Asks for a reload of the other replicas' pools: see [`Mempool::ask_reload`].
    pub(crate) reload: Notify,
}

impl fmt::Debug for Shared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Shared")
            .field("head", &self.head.lock().id())
            .field("table", &self.table.len())
            .finish_non_exhaustive()
    }
}

impl Shared {
    /// Coalesces missing transactions into a single request to the replica reloader.
    pub fn ask_reload(&self) {
        MempoolMetrics::reload_requests().increment(1);
        self.reload.notify_one();
    }

    /// Stops the actor and the workers.
    pub(crate) fn stop(&self) {
        self.mailbox.stop();
        self.checks.stop();
    }
}

/// Stops every mempool thread when the thread holding it panics: a panic in the pool stops the
/// node, which sees it when joining [`Threads`].
#[derive(Debug)]
pub struct StopOnPanic(Arc<Shared>);

impl Drop for StopOnPanic {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.stop();
        }
    }
}

/// The mempool's threads: the actor and the check workers.
#[derive(Debug)]
pub struct Threads {
    handles: Vec<JoinHandle<()>>,
}

impl Threads {
    /// Waits for every thread to end, after [`Mempool::stop`] or a panic. Returns an error if
    /// any thread panicked; the node must then stop.
    pub fn join(self) -> thread::Result<()> {
        let mut result = Ok(());
        for handle in self.handles {
            if let Err(panic) = handle.join() {
                result = result.and(Err(panic));
            }
        }
        result
    }
}

/// A handle on the mempool. Cloning it is cheap; every clone talks to the same pool.
#[derive(Debug, Clone)]
pub struct Mempool {
    shared: Arc<Shared>,
}

impl Mempool {
    /// Most transactions the actor admits between two looks at its mailbox: one check job.
    pub const ADMIT_BATCH: usize = 100;

    /// Starts an empty pool at the node's canonical head, its actor thread and its check
    /// workers.
    pub fn start(
        config: MempoolConfig,
        chain: Arc<dyn ChainSource>,
    ) -> Result<(Self, Threads), StartError> {
        let hash = chain.head();
        let head = chain.block(hash).ok_or(StartError::HeadUnavailable(hash))?;
        let shared = Arc::new(Shared {
            mailbox: Mailbox::default(),
            checks: CheckQueue::default(),
            head: Mutex::new(*head.head()),
            table: ReadTable::default(),
            chain,
            check: Check::new(config.check),
            reloaded: AtomicBool::new(false),
            reload: Notify::new(),
        });
        MempoolMetrics::reloaded().set(0.0);
        let actor = Actor::new(Arc::clone(&shared), config.pool, head);
        let mut threads = Threads { handles: Vec::with_capacity(config.workers.get() + 1) };
        let spawned =
            Self::spawn(&shared, "mempool-actor".into(), move || actor.run()).and_then(|handle| {
                threads.handles.push(handle);
                for index in 0..config.workers.get() {
                    let worker = Worker::new(Arc::clone(&shared));
                    let name = format!("mempool-check-{index}");
                    threads.handles.push(Self::spawn(&shared, name, move || worker.run())?);
                }
                Ok(())
            });
        if let Err(error) = spawned {
            shared.stop();
            let _ = threads.join();
            return Err(error.into());
        }
        Ok((Self { shared }, threads))
    }

    fn spawn(
        shared: &Arc<Shared>,
        name: String,
        run: impl FnOnce() + Send + 'static,
    ) -> std::io::Result<JoinHandle<()>> {
        let guard = StopOnPanic(Arc::clone(shared));
        thread::Builder::new().name(name).spawn(move || {
            let _guard = guard;
            run();
        })
    }

    /// Checks and admits `txs`; one verdict each, in order. One the pool already holds with the
    /// same predicates is answered [`Verdict::Held`] at once from the read table, so a
    /// resubmission, a reload from a replica or a replay costs a hash lookup, not a check. With
    /// other predicates it is checked, and the pool refuses it
    /// ([`PoolRefusal::OtherPredicates`](base_mempool::PoolRefusal::OtherPredicates)): the pooled
    /// copy keeps its own. [`Pool::admit`](base_mempool::Pool::admit) defines which transactions are
    /// duplicates; this lookup is only a conservative fast path, and what it misses the pool
    /// answers. Batches beyond [`Self::ADMIT_BATCH`] are split into jobs the workers take in
    /// parallel. A job the check queue refuses because it is stopping answers each of its
    /// transactions [`Failure::Stopping`].
    pub async fn submit(&self, txs: Vec<Submission>) -> Vec<Verdict> {
        let received = Instant::now();
        let mut verdicts: Vec<Option<Verdict>> = Vec::with_capacity(txs.len());
        let mut unknown = Vec::with_capacity(txs.len());
        for tx in txs {
            let pooled = self.shared.table.get(&keccak256(&tx.raw));
            if pooled.is_some_and(|record| {
                let pooled = record.tx.predicates();
                tx.validity.predicates.len() == pooled.len()
                    && tx.validity.predicates.iter().zip(pooled).enumerate().all(
                        |(index, (predicate, pooled))| {
                            predicate.pool_predicate(index).is_ok_and(|p| p == *pooled)
                        },
                    )
            }) {
                verdicts.push(Some(Verdict::Held));
            } else {
                unknown.push((verdicts.len(), tx));
                verdicts.push(None);
            }
        }
        let mut answers = Vec::new();
        let mut unknown = unknown.into_iter().peekable();
        while unknown.peek().is_some() {
            let (indices, chunk): (Vec<usize>, Vec<Submission>) =
                unknown.by_ref().take(Self::ADMIT_BATCH).unzip();
            let (reply, answer) = oneshot::channel();
            if self.shared.checks.submit(chunk, received, reply) {
                answers.push((indices, answer));
            } else {
                for index in indices {
                    verdicts[index] = Some(Verdict::Failed(Failure::Stopping));
                }
            }
        }
        for (indices, answer) in answers {
            for (index, verdict) in indices.into_iter().zip(answer.await.unwrap_or_default()) {
                verdicts[index] = Some(verdict);
            }
        }
        // What the stopping pool dropped.
        verdicts
            .into_iter()
            .map(|verdict| verdict.unwrap_or(Verdict::Failed(Failure::Stopping)))
            .collect()
    }

    /// The Ready transactions at `parent` for a block with `attributes`, or `None` when the
    /// node no longer holds `parent` in memory or the mempool stopped: the block then carries
    /// no pool transactions. Blocks until the actor answers, so call it from the payload job's
    /// blocking thread, never from an async task.
    pub fn build(&self, parent: B256, attributes: BuildAttributes) -> Option<BuildView> {
        let start = Instant::now();
        let view = self.shared.mailbox.build(parent, attributes);
        MempoolMetrics::build_seconds().record(start.elapsed().as_secs_f64());
        view
    }

    /// Files what a completed build did not include, once; an empty report sends nothing. The
    /// pool removes the transactions it rejected: every build would try them again otherwise,
    /// and they would hold a place among the Ready transactions a build is offered. A report
    /// from a parent the pool has left is ignored.
    pub fn report(&self, report: Report) {
        if !report.rejected.is_empty() {
            self.shared.mailbox.report(report);
        }
    }

    /// Tells the pool the node's canonical head may have moved. It carries nothing: the pool
    /// reads the head and pulls the blocks it misses, so a lost or late call loses nothing.
    pub fn chain_changed(&self) {
        self.shared.mailbox.chain();
    }

    /// Drops `target` locally. A reload can restore a copy held by a peer. Returns the hashes of the
    /// transactions it removed, or `None` once the mempool stopped. A transaction out of the pool
    /// for a recheck, or still in its check, is not pooled, so it is not dropped. Does not block:
    /// the actor answers it between two messages, after any build in progress.
    pub async fn discard(&self, target: Discard) -> Option<Vec<TxHash>> {
        self.shared.mailbox.discard(target).await.ok()
    }

    /// The pooled transaction with hash `hash`.
    pub fn get(&self, hash: &TxHash) -> Option<TxRecord> {
        self.shared.table.get(hash)
    }

    /// The pooled transactions sent by `sender`, in admission order.
    pub fn by_sender(&self, sender: Address) -> Vec<TxRecord> {
        self.shared.table.by_sender(sender)
    }

    /// The Parked transactions a write to `key` may make Ready, for a build on `parent` with a
    /// view at sequence `seq`: see [`ReadTable::wakeables`]. A copy, which the build consumes
    /// with [`KeyWakeables::wake`].
    pub fn wakeables(&self, key: Key, parent: B256, seq: u64) -> KeyWakeables {
        self.shared.table.wakeables(key, parent, seq)
    }

    /// A page of the pool for a replica that reloads it: see [`ReadTable::page`].
    pub fn page(&self, after: Option<TxHash>, max_bytes: usize) -> (Vec<TxRecord>, Option<TxHash>) {
        self.shared.table.page(after, max_bytes)
    }

    /// Whether the pool is reloaded: it reloaded a replica's pool at start, or found none to reload
    /// from. Only a reloaded pool serves its own to replicas, so a starting pool never reloads
    /// another starting one, itself included.
    pub fn is_reloaded(&self) -> bool {
        self.shared.reloaded.load(Ordering::Acquire)
    }

    /// Marks the pool reloaded.
    pub fn mark_reloaded(&self) {
        self.shared.reloaded.store(true, Ordering::Release);
        MempoolMetrics::reloaded().set(1.0);
    }

    /// Asks the node to reload the other replicas' pools after a delivery gap. Asks nobody waits for yet are kept
    /// as one, so a flood of them is one reload: see [`Self::reload_asked`].
    pub fn ask_reload(&self) {
        self.shared.ask_reload();
    }

    /// Waits until a reload is asked for, or returns at once if one was asked for since the
    /// last wait.
    pub async fn reload_asked(&self) {
        self.shared.reload.notified().await;
    }

    /// Number of pooled transactions.
    pub fn len(&self) -> usize {
        self.shared.table.len()
    }

    /// Whether the pool holds nothing.
    pub fn is_empty(&self) -> bool {
        self.shared.table.is_empty()
    }

    /// The head checks read at: the pool's head.
    pub fn head(&self) -> Head {
        *self.shared.head.lock()
    }

    /// Audits the pool and compares the read table with it, between two messages of the actor,
    /// or `None` once the mempool stopped. Walks the whole pool: for tests and diagnostics.
    pub fn audit(&self) -> Option<Result<(), AuditError>> {
        self.shared.mailbox.audit()
    }

    /// Stops the actor and the workers; queued requests are answered [`Failure::Stopping`].
    pub fn stop(&self) {
        self.shared.stop();
    }
}
