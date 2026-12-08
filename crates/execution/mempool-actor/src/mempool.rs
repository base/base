//! The mempool as the node uses it: start it on a chain, submit transactions, build, report.

use core::{fmt, num::NonZeroUsize};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use alloy_primitives::{Address, B256, TxHash, keccak256};
use base_mempool::{AuditError, Config, Key};
use base_mempool_check::{Check, CheckConfig, Head, Submission};
use parking_lot::Mutex;
use tokio::sync::{Notify, oneshot};

use crate::{
    Actor, BuildAttributes, BuildView, ChainSource, CheckJob, CheckQueue, Later, Mailbox,
    MempoolMetrics, PoolEvents, ReadTable, Report, TxRecord, Verdict, Waiters, Worker,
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
    /// Most submission jobs, of up to [`Mempool::ADMIT_BATCH`] transactions, waiting for a
    /// worker; beyond it submissions are answered [`Later::Busy`].
    pub max_queued_checks: NonZeroUsize,
    /// Most Ready transactions handed to one build.
    pub max_build_txs: usize,
    /// Whether the pool writes its transitions to the process's transaction journal. Off for a
    /// shadow pool, whose node's own pool journals them.
    pub journal: bool,
}

impl MempoolConfig {
    /// The default configuration for chain `chain_id`.
    pub fn new(chain_id: u64) -> Self {
        Self {
            pool: Config::default(),
            check: CheckConfig::new(chain_id),
            workers: thread::available_parallelism().unwrap_or(NonZeroUsize::MIN),
            max_queued_checks: NonZeroUsize::new(64).expect("nonzero"),
            max_build_txs: 20_000,
            journal: true,
        }
    }
}

/// Why a pool may lack transactions its peers hold: see [`Mempool::ask_reload`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReloadCause {
    /// The node sending transactions lost some for this pool since its last delivered batch.
    Gap,
    /// This pool refused transactions for reasons of its own ([`Later::is_local`]), which
    /// nobody sends again.
    Shed,
}

impl ReloadCause {
    /// Its metric label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Gap => "gap",
            Self::Shed => "shed",
        }
    }
}

/// Why the mempool did not start.
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    /// The node does not hold its canonical head.
    #[error("the canonical head {0} is not available")]
    TipUnavailable(B256),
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
    /// Whether the pool is loaded: see [`Mempool::is_loaded`].
    pub(crate) loaded: AtomicBool,
    /// Asks for a reload of the peers' pools: see [`Mempool::ask_reload`].
    pub(crate) reload: Notify,
    /// The pool's journal.
    pub(crate) events: PoolEvents,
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

    /// Longest [`Self::submit_waiting`] waits for room in the check queue.
    pub const MAX_WAIT: Duration = Duration::from_secs(2);

    /// Starts an empty pool at the node's canonical head, its actor thread and its check
    /// workers.
    pub fn start(
        config: MempoolConfig,
        chain: Arc<dyn ChainSource>,
    ) -> Result<(Self, Threads), StartError> {
        let tip = chain.tip();
        let head = chain.block(tip).ok_or(StartError::TipUnavailable(tip))?;
        let shared = Arc::new(Shared {
            mailbox: Mailbox::default(),
            checks: CheckQueue::new(config.max_queued_checks),
            head: Mutex::new(*head.head()),
            table: ReadTable::default(),
            chain,
            check: Check::new(config.check),
            loaded: AtomicBool::new(false),
            reload: Notify::new(),
            events: PoolEvents { on: config.journal },
        });
        MempoolMetrics::loaded().set(0.0);
        let actor = Actor::new(Arc::clone(&shared), config.pool, config.max_build_txs, head);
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

    /// Checks and admits `txs`; one verdict each, in order. One the pool already holds is
    /// answered [`Verdict::Held`] at once from the read table, so a resubmission, a reload from
    /// a peer or a replay costs a hash lookup, not a check. Batches beyond
    /// [`Self::ADMIT_BATCH`] are split, and a batch the check queue has no room for is
    /// answered [`Later::Busy`].
    pub async fn submit(&self, txs: Vec<Submission>) -> Vec<Verdict> {
        self.submit_with(txs, false).await
    }

    /// Checks and admits `txs` as [`Self::submit`] does, but waits for room in the check queue,
    /// up to [`Self::MAX_WAIT`] from the call, before answering [`Later::Busy`]. For a trusted
    /// caller that keeps a bounded number of requests in flight: the wait is its back-pressure.
    pub async fn submit_waiting(&self, txs: Vec<Submission>) -> Vec<Verdict> {
        self.submit_with(txs, true).await
    }

    async fn submit_with(&self, txs: Vec<Submission>, wait: bool) -> Vec<Verdict> {
        let received = Instant::now();
        let deadline = received + Self::MAX_WAIT;
        let mut verdicts: Vec<Option<Verdict>> = Vec::with_capacity(txs.len());
        let mut unknown = Vec::with_capacity(txs.len());
        for tx in txs {
            if self.shared.table.get(&keccak256(&tx.raw)).is_some() {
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
            let job = CheckJob::Submit { txs: chunk, received, reply };
            let queued = if wait {
                self.shared.checks.submit_waiting(job, deadline).await
            } else {
                self.shared.checks.submit(job)
            };
            answers.push((indices, queued.ok().map(|()| answer)));
        }
        for (indices, answer) in answers {
            let chunk = match answer {
                Some(answer) => answer.await.unwrap_or_default(),
                None => {
                    MempoolMetrics::busy().increment(indices.len() as u64);
                    Vec::new()
                }
            };
            for (index, verdict) in indices.into_iter().zip(chunk) {
                verdicts[index] = Some(verdict);
            }
        }
        // What the queue had no room for, or the stopping pool dropped, is busy.
        verdicts
            .into_iter()
            .map(|verdict| verdict.unwrap_or(Verdict::NotNow(Later::Busy)))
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

    /// Reports a transaction that failed in a build on `parent`; the pool parks it. The
    /// builder reports every failure: if the next block does not explain it, by a change to
    /// the transaction's lane, an account it charges or a key its conditions read, the pool
    /// raises an alert.
    pub fn report(&self, parent: B256, tx: TxHash) {
        self.shared.mailbox.report(Report::Failed { parent, tx });
    }

    /// Removes a transaction no block can include, whatever the state: one the builder's
    /// resource limits exclude for good. Every build would skip it otherwise, and it would hold
    /// a place among the Ready transactions a build is offered.
    pub fn refuse(&self, tx: TxHash) {
        self.shared.mailbox.report(Report::Refused(tx));
    }

    /// Tells the pool the node's canonical head may have moved. It carries nothing: the pool
    /// reads the head and pulls the blocks it misses, so a lost or late call loses nothing.
    ///
    /// The node calls it on every change of its canonical head. A build on a parent behind the
    /// head leaves the pool at that parent until the next message, and the call for the head
    /// is already queued.
    pub fn chain_changed(&self) {
        self.shared.mailbox.chain();
    }

    /// The pooled transaction with hash `hash`.
    pub fn get(&self, hash: &TxHash) -> Option<TxRecord> {
        self.shared.table.get(hash)
    }

    /// The pooled transactions sent by `sender`, in admission order.
    pub fn by_sender(&self, sender: Address) -> Vec<TxRecord> {
        self.shared.table.by_sender(sender)
    }

    /// The Parked transactions a write to `key` may make Ready, for a build executing on the
    /// pool's head, as a copy the build consumes with [`Waiters::wake`]. Each is the first
    /// Parked transaction of its lane, it waits only on user conditions on state, and its first
    /// unmet one is on `key`. The next transaction of the same
    /// lane cannot join the same block, so it is not listed. Each still needs
    /// [`Predicate::holds`](base_mempool::Predicate::holds) at the block's values when it comes
    /// up, and ranks by [`Wakeable::standing`](base_mempool::Wakeable::standing) at the block's
    /// base fee.
    ///
    /// The cost is one copy of the key's waiters, so a build that takes each key once does work
    /// bounded by the number of wakeable transactions, whatever its writes do.
    ///
    /// The index is live: a transaction admitted during the build may be listed, valid at the
    /// parent, so the builder executes or skips it.
    pub fn waiters(&self, key: Key) -> Waiters {
        self.shared.table.waiters(key)
    }

    /// A page of the pool for a peer that loads it: see [`ReadTable::page`].
    pub fn page(
        &self,
        after: Option<Address>,
        limit: NonZeroUsize,
        max_bytes: usize,
    ) -> (Vec<TxRecord>, Option<Address>) {
        self.shared.table.page(after, limit, max_bytes)
    }

    /// Whether the pool is loaded: it loaded a peer's pool at start, or found none to load
    /// from. Only a loaded pool serves its own to peers, so a starting pool never loads another
    /// starting one, itself included.
    pub fn is_loaded(&self) -> bool {
        self.shared.loaded.load(Ordering::Acquire)
    }

    /// Marks the pool loaded.
    pub fn mark_loaded(&self) {
        self.shared.loaded.store(true, Ordering::Release);
        MempoolMetrics::loaded().set(1.0);
    }

    /// Asks the node to load its peers' pools again, because this pool may lack transactions
    /// they hold, for `cause`. Asks nobody waits for yet are kept as one, so a flood of them is
    /// one reload: see [`Self::reload_asked`].
    pub fn ask_reload(&self, cause: ReloadCause) {
        MempoolMetrics::reload_requests(cause.label()).increment(1);
        self.shared.reload.notify_one();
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

    /// Stops the actor and the workers; queued requests are answered as if busy.
    pub fn stop(&self) {
        self.shared.stop();
    }
}
