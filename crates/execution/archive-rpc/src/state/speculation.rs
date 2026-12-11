//! Speculative read-ahead over archived state with bounded task queues and key caps (T6).

use std::{
    collections::{HashMap, HashSet},
    fmt,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Instant,
};

use alloy_primitives::{Address, B256};
use base_execution_rpc::Speculator;
use reth_storage_api::StateProviderBox;
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    task::AbortHandle,
};

use super::{ArchiveStateProvider, ExecutionFailure};
use crate::ArchiveProvider;

/// Tracks background archive reads started by speculative passes of one execution.
#[derive(Debug)]
pub struct Speculation {
    /// Node-wide permits bounding concurrent speculative archive reads.
    pub permits: Arc<Semaphore>,
    /// Node-wide permits bounding queued and running speculative read tasks before spawning.
    pub queue: Arc<Semaphore>,
    /// Maximum distinct state keys this execution may claim for speculative read-ahead.
    pub max_keys: usize,
    /// Keys whose read a pass already claimed: `(address, None)` for account, `(address, Some(slot))`
    /// for storage.
    pub started: Mutex<HashSet<(Address, Option<B256>)>>,
    /// Speculative reads currently queued or running.
    pub in_flight: AtomicUsize,
    /// Notified when `in_flight` drops to 0 or [`Self::stop`] runs.
    pub idle: tokio::sync::Notify,
    /// Set once the real execution concludes; stops both future claims and in-progress passes.
    pub stopped: Arc<AtomicBool>,
    /// Monotonic ID generator for active task registrations.
    pub next_task_id: AtomicU64,
    /// Active background task abort handles keyed by task ID; entries are removed as tasks
    /// finish and drained on [`Self::stop`].
    pub tasks: Mutex<HashMap<u64, Option<AbortHandle>>>,
}

impl Speculation {
    /// Creates a speculation coordinator drawing on node-wide concurrency `permits`, node-wide
    /// `queue` capacity, and per-execution distinct key cap `max_keys`.
    pub fn new(permits: Arc<Semaphore>, queue: Arc<Semaphore>, max_keys: usize) -> Self {
        Self {
            permits,
            queue,
            max_keys,
            started: Mutex::default(),
            in_flight: AtomicUsize::new(0),
            idle: tokio::sync::Notify::new(),
            stopped: Arc::new(AtomicBool::new(false)),
            next_task_id: AtomicU64::new(0),
            tasks: Mutex::default(),
        }
    }

    /// Returns true once [`Self::stop`] has been called.
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// Stops speculation on execution completion and aborts all spawned read tasks.
    pub fn stop(&self) {
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        self.stopped.store(true, Ordering::Release);
        for (_, task) in tasks.drain() {
            if let Some(task) = task {
                task.abort();
            }
        }
        drop(tasks);
        self.idle.notify_waiters();
    }

    /// Reserves a tracking slot in [`Self::tasks`] before spawning, returning `None` if already
    /// stopped.
    pub fn reserve(&self) -> Option<u64> {
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        if self.is_stopped() {
            return None;
        }
        let id = self.next_task_id.fetch_add(1, Ordering::Relaxed);
        tasks.insert(id, None);
        Some(id)
    }

    /// Registers `task` under reserved `id` to abort on [`Self::stop`]; aborts immediately if
    /// already stopped, and drops `task` if the task already finished before registration.
    pub fn register(&self, id: u64, task: AbortHandle) {
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        if self.is_stopped() {
            drop(tasks);
            task.abort();
        } else if let Some(slot) = tasks.get_mut(&id) {
            *slot = Some(task);
        }
    }

    /// Removes completed task `id` from [`Self::tasks`] so finished abort handles are dropped
    /// immediately rather than retained until [`Self::stop`].
    pub fn finish(&self, id: u64) {
        self.tasks.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
    }

    /// Number of currently tracked (unfinished) task handles.
    pub fn active_tasks(&self) -> usize {
        self.tasks.lock().unwrap_or_else(PoisonError::into_inner).len()
    }

    /// Returns `true` if `key` has not yet been claimed, speculation is active, and fewer than
    /// `max_keys` distinct keys have been claimed by this execution.
    pub fn claim(&self, key: (Address, Option<B256>)) -> bool {
        if self.is_stopped() {
            return false;
        }
        let mut started = self.started.lock().unwrap_or_else(PoisonError::into_inner);
        if started.len() >= self.max_keys {
            return false;
        }
        started.insert(key)
    }

    /// Number of distinct keys claimed so far.
    pub fn claimed(&self) -> usize {
        self.started.lock().unwrap_or_else(PoisonError::into_inner).len()
    }

    /// Resolves when all currently claimed reads have finished or [`Self::stop`] runs.
    pub async fn settled(&self) {
        loop {
            let idle = self.idle.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            if self.is_stopped() || self.in_flight.load(Ordering::Acquire) == 0 {
                return;
            }
            idle.await;
        }
    }

    /// Resolves as soon as [`Self::stop`] has been called.
    pub async fn wait_stopped(&self) {
        loop {
            let idle = self.idle.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            if self.is_stopped() {
                return;
            }
            idle.await;
        }
    }
}

/// RAII guard tracking one queued or active speculative read task.
#[derive(Debug)]
pub struct SpeculativeRead {
    /// Execution's speculation coordinator.
    pub speculation: Arc<Speculation>,
    /// Reserved task ID removed from [`Speculation::tasks`] when this read completes or aborts.
    pub task_id: u64,
    /// Node-wide queue permit released when this task finishes or aborts.
    pub queue_permit: OwnedSemaphorePermit,
}

impl SpeculativeRead {
    /// Increments the active read counter and holds `queue_permit` until drop.
    pub fn new(
        speculation: Arc<Speculation>,
        task_id: u64,
        queue_permit: OwnedSemaphorePermit,
    ) -> Self {
        speculation.in_flight.fetch_add(1, Ordering::AcqRel);
        Self { speculation, task_id, queue_permit }
    }
}

impl Drop for SpeculativeRead {
    fn drop(&mut self) {
        self.speculation.finish(self.task_id);
        if self.speculation.in_flight.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.speculation.idle.notify_waiters();
        }
    }
}

/// Turns an [`ArchiveStateProvider`] into a speculative pass provider answering unresolved keys
/// from the node's latest state while launching their real archive reads in the background.
pub struct Guess {
    /// Node's latest state; mutex only provides `Sync` for single-pass reads.
    pub state: Mutex<StateProviderBox>,
    /// Execution's speculative read tracker.
    pub speculation: Arc<Speculation>,
}

impl fmt::Debug for Guess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Guess").field("speculation", &self.speculation).finish_non_exhaustive()
    }
}

/// [`Speculator`] driving up to `passes` speculative passes against the node's latest state.
#[derive(Debug)]
pub struct ArchiveSpeculator<P> {
    /// Detached template sharing the pinned backend state session.
    pub template: ArchiveStateProvider<P>,
    /// Shared speculation coordinator.
    pub speculation: Arc<Speculation>,
    /// Maximum passes to run.
    pub passes: usize,
    /// `(passes_started, keys_claimed_at_pass_start)`.
    pub progress: Mutex<(usize, usize)>,
    /// Node-wide runner semaphore; acquired lazily on the first pass (or eagerly before
    /// `replay_ahead` spawns) so calls that never speculate do not consume runner slots.
    pub runners: Arc<Semaphore>,
    /// Node-wide runner slot held once speculation starts until this speculator drops.
    pub runner_permit: Mutex<Option<OwnedSemaphorePermit>>,
}

impl<P: ArchiveProvider> ArchiveSpeculator<P> {
    /// Creates a speculator for `state` capped at `passes`, sharing node-wide concurrency `permits`
    /// and `queue` capacity, capping distinct keys at `max_keys`, and acquiring a runner slot from
    /// `runners` lazily on the first pass.
    pub fn new(
        state: &ArchiveStateProvider<P>,
        passes: usize,
        permits: Arc<Semaphore>,
        queue: Arc<Semaphore>,
        max_keys: usize,
        runners: Arc<Semaphore>,
    ) -> Self {
        Self {
            template: state.detached(),
            speculation: Arc::new(Speculation::new(permits, queue, max_keys)),
            passes,
            progress: Mutex::default(),
            runners,
            runner_permit: Mutex::new(None),
        }
    }

    /// Attempts to claim a node-wide runner slot if not already held, returning `false` when all
    /// runner slots are busy.
    pub fn try_acquire_runner(&self) -> bool {
        let mut guard = self.runner_permit.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.is_some() {
            return true;
        }
        let Ok(permit) = Arc::clone(&self.runners).try_acquire_owned() else {
            return false;
        };
        *guard = Some(permit);
        true
    }

    /// Returns true once the real execution concluded or this execution's deadline expired.
    pub fn is_cancelled(&self) -> bool {
        self.speculation.is_stopped() || Instant::now() >= self.template.deadline
    }
}

impl<P: ArchiveProvider> Speculator for ArchiveSpeculator<P> {
    fn next_pass(&self) -> Option<StateProviderBox> {
        let mut progress = self.progress.lock().unwrap_or_else(PoisonError::into_inner);
        let (passes, claimed) = *progress;
        if passes >= self.passes || self.is_cancelled() {
            return None;
        }
        if passes == 0 {
            if !self.try_acquire_runner() {
                return None;
            }
            let session = Arc::clone(&self.template.session);
            let speculation = Arc::clone(&self.speculation);
            let prepare = async move {
                tokio::select! {
                    biased;
                    () = speculation.wait_stopped() => {}
                    () = session.prepare_speculation() => {}
                }
                Ok(())
            };
            self.template.executor.run(prepare, self.template.deadline).ok()?;
        } else {
            if self.speculation.claimed() == claimed {
                return None;
            }
            let speculation = Arc::clone(&self.speculation);
            let settled = async move {
                speculation.settled().await;
                Ok(())
            };
            self.template.executor.run(settled, self.template.deadline).ok()?;
        }
        if self.is_cancelled() {
            return None;
        }
        *progress = (passes + 1, self.speculation.claimed());
        let latest = self.template.provider.latest().ok()?;
        Some(Box::new(self.template.speculative(latest, Arc::clone(&self.speculation))))
    }

    fn stopped(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.speculation.stopped)
    }
}

impl<P: ArchiveProvider> ArchiveStateProvider<P> {
    /// Returns a speculative copy over the same session guessing unresolved keys from `state`.
    pub fn speculative(&self, state: StateProviderBox, speculation: Arc<Speculation>) -> Self {
        Self { guess: Some(Guess { state: Mutex::new(state), speculation }), ..self.detached() }
    }

    /// Returns a non-guessing copy sharing the backend session with an isolated failure slot.
    pub fn detached(&self) -> Self {
        Self {
            number: self.number,
            session: Arc::clone(&self.session),
            provider: self.provider.clone(),
            executor: Arc::clone(&self.executor),
            deadline: self.deadline,
            failure: ExecutionFailure::default(),
            guess: None,
        }
    }

    /// Launches a background archive warm read for `(address, slot)` if not yet claimed. Acquires
    /// a node-wide queue permit BEFORE spawning so saturated queues never spawn unbounded parked
    /// tasks while still allowing passes to pipeline reads past concurrency permit saturation;
    /// skipped keys stay unclaimed so a later pass can warm them once queued reads complete.
    pub fn read_ahead(&self, guess: &Guess, address: Address, slot: Option<B256>) {
        if guess.speculation.is_stopped() || Instant::now() >= self.deadline {
            return;
        }
        let Ok(queue_permit) = Arc::clone(&guess.speculation.queue).try_acquire_owned() else {
            return;
        };
        if !guess.speculation.claim((address, slot)) {
            return;
        }
        let Some(task_id) = guess.speculation.reserve() else {
            return;
        };
        let running = SpeculativeRead::new(Arc::clone(&guess.speculation), task_id, queue_permit);
        let permits = Arc::clone(&guess.speculation.permits);
        let session = Arc::clone(&self.session);
        let task = self.executor.spawn_until(
            async move {
                let _running = running;
                let Ok(_permit) = permits.acquire_owned().await else { return };
                session.warm_key(address, slot).await;
            },
            self.deadline,
        );
        if let Some(task) = task {
            guess.speculation.register(task_id, task);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use alloy_primitives::U256;
    use async_trait::async_trait;
    use base_archive::{AccountInfo, ArchiveError, ArchiveStateSession};
    use base_execution_chainspec::BaseChainSpec;
    use base_node_runner::BaseNode;
    use base_test_utils::build_test_genesis;
    use reth_provider::{
        providers::BlockchainProvider, test_utils::create_test_provider_factory_with_node_types,
    };
    use reth_storage_api::{AccountReader, StateProviderFactory};
    use tokio::sync::Notify;

    use super::{super::ExecutionFailure, *};
    use crate::ArchiveExecutor;

    #[derive(Debug)]
    struct GateSession {
        gate: Arc<Notify>,
        released: AtomicBool,
        prepared: AtomicBool,
        prefetched: Mutex<HashSet<Address>>,
        warmed: Mutex<Vec<(Address, Option<B256>)>>,
    }

    impl GateSession {
        fn new() -> Self {
            Self {
                gate: Arc::new(Notify::new()),
                released: AtomicBool::new(false),
                prepared: AtomicBool::new(false),
                prefetched: Mutex::default(),
                warmed: Mutex::default(),
            }
        }

        fn release(&self) {
            self.released.store(true, Ordering::Release);
            self.gate.notify_waiters();
        }

        fn warmed(&self) -> Vec<(Address, Option<B256>)> {
            self.warmed.lock().unwrap_or_else(PoisonError::into_inner).clone()
        }
    }

    #[async_trait]
    impl ArchiveStateSession for GateSession {
        async fn account(&self, _address: Address) -> Result<Option<AccountInfo>, ArchiveError> {
            Ok(None)
        }

        async fn storage(&self, _address: Address, _slot: B256) -> Result<U256, ArchiveError> {
            Ok(U256::ZERO)
        }

        fn supports_speculation(&self) -> bool {
            true
        }

        async fn prepare_speculation(&self) {
            self.prepared.store(true, Ordering::Release);
        }

        fn known_account(&self, address: Address) -> Option<Option<AccountInfo>> {
            if !self.prepared.load(Ordering::Acquire) {
                return None;
            }
            self.prefetched
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(&address)
                .then_some(Some(AccountInfo {
                    nonce: 7,
                    balance: U256::from(42),
                    code_hash: B256::ZERO,
                }))
        }

        async fn warm_key(&self, address: Address, slot: Option<B256>) {
            while !self.released.load(Ordering::Acquire) {
                let notified = self.gate.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.released.load(Ordering::Acquire) {
                    break;
                }
                notified.await;
            }
            self.warmed.lock().unwrap_or_else(PoisonError::into_inner).push((address, slot));
        }

        async fn conclude(&self, outcome: Result<(), ArchiveError>) -> Result<(), ArchiveError> {
            outcome
        }

        fn record_aborted(&self, _failure: Option<&ArchiveError>) {}
    }

    #[tokio::test]
    async fn speculation_deduplicates_claims_and_stops_cleanly() {
        let queue = Arc::new(Semaphore::new(8));
        let spec = Arc::new(Speculation::new(Arc::new(Semaphore::new(4)), Arc::clone(&queue), 16));
        let key = (Address::repeat_byte(0x11), None);
        assert!(spec.claim(key));
        assert!(!spec.claim(key), "duplicate claim rejected");
        assert_eq!(spec.claimed(), 1);

        let id = spec.reserve().expect("reserved");
        let permit = Arc::clone(&queue).try_acquire_owned().expect("queue slot");
        let guard = SpeculativeRead::new(Arc::clone(&spec), id, permit);
        assert_eq!(spec.in_flight.load(Ordering::Acquire), 1);
        assert_eq!(spec.active_tasks(), 1);
        drop(guard);
        spec.settled().await;
        assert_eq!(spec.active_tasks(), 0, "completed read removes its task slot before stop");

        let before_id = spec.reserve().expect("reserved");
        let before = tokio::spawn(std::future::pending::<()>());
        spec.register(before_id, before.abort_handle());
        spec.stop();
        assert!(!spec.claim((Address::repeat_byte(0x22), None)), "stopped rejects new claims");
        assert!(spec.reserve().is_none(), "stopped rejects new reservations");
        assert!(before.await.unwrap_err().is_cancelled(), "stop aborts registered tasks");

        // A read_ahead racing stop() cannot leak an unaborted task handle.
        let late = tokio::spawn(std::future::pending::<()>());
        spec.register(999, late.abort_handle());
        assert!(late.await.unwrap_err().is_cancelled(), "register after stop aborts immediately");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn speculation_bounds_queue_before_spawning_drops_completed_handles_and_caps_keys() {
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let factory = create_test_provider_factory_with_node_types::<BaseNode>(chain_spec);
        reth_db_common::init::init_genesis(&factory).expect("genesis");
        let provider = BlockchainProvider::new(factory).expect("provider");
        let executor = Arc::new(ArchiveExecutor::new().expect("executor"));

        // 1 concurrency permit, 3 queue slots, 4 max distinct keys per execution.
        let permits = Arc::new(Semaphore::new(1));
        let queue = Arc::new(Semaphore::new(3));
        let session = Arc::new(GateSession::new());
        let speculation = Arc::new(Speculation::new(Arc::clone(&permits), Arc::clone(&queue), 4));
        let state = ArchiveStateProvider {
            number: 0,
            session: Arc::clone(&session) as Arc<dyn ArchiveStateSession>,
            provider: provider.clone(),
            executor: Arc::clone(&executor),
            deadline: Instant::now() + Duration::from_secs(30),
            failure: ExecutionFailure::default(),
            guess: None,
        };
        let guess = Guess {
            state: Mutex::new(provider.latest().expect("latest")),
            speculation: Arc::clone(&speculation),
        };

        // Even with only 1 concurrency permit (saturated by key 0), keys 0..3 queue up to the
        // queue capacity (3) without dropping hot reads; keys 3..6 are refused BEFORE spawning
        // and stay unclaimed so a later pass can warm them once queued tasks finish.
        for i in 0..6u8 {
            state.read_ahead(&guess, Address::repeat_byte(i + 1), None);
        }
        assert_eq!(
            speculation.claimed(),
            3,
            "queue cap must bound queued reads at 3 even when concurrency is 1"
        );
        assert_eq!(
            speculation.in_flight.load(Ordering::Acquire),
            3,
            "only 3 tasks must be spawned when queue capacity is 3"
        );
        assert_eq!(speculation.active_tasks(), 3, "active task map tracks only the 3 queued tasks");
        assert_eq!(queue.available_permits(), 0, "all 3 queue slots held while tasks are queued");

        // Release the gate so the 3 queued reads complete serially through the 1 concurrency permit.
        session.release();
        speculation.settled().await;
        assert_eq!(
            speculation.active_tasks(),
            0,
            "completed task abort handles must be dropped before stop()"
        );
        assert_eq!(queue.available_permits(), 3, "completed tasks release all queue slots");
        assert_eq!(session.warmed().len(), 3, "all 3 queued keys were warmed");

        // Next pass: skipped key 4 is still unclaimed and succeeds, hitting max_keys = 4; keys
        // 5 and 6 exceed max_keys and are refused without spawning tasks or growing `started`.
        for i in 3..6u8 {
            state.read_ahead(&guess, Address::repeat_byte(i + 1), None);
        }
        speculation.settled().await;
        assert_eq!(
            speculation.claimed(),
            4,
            "distinct keys claimed per execution must be capped at max_keys"
        );
        assert_eq!(session.warmed().len(), 4, "exactly max_keys keys warmed across passes");
        assert_eq!(speculation.active_tasks(), 0, "completed handles remain empty");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn prepare_speculation_avoids_burning_claims_on_prefetched_keys() {
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let factory = create_test_provider_factory_with_node_types::<BaseNode>(chain_spec);
        reth_db_common::init::init_genesis(&factory).expect("genesis");
        let provider = BlockchainProvider::new(factory).expect("provider");
        let executor = Arc::new(ArchiveExecutor::new().expect("executor"));

        let session = Arc::new(GateSession::new());
        let prefetched_addr = Address::repeat_byte(0xaa);
        let cold_addr = Address::repeat_byte(0xbb);
        session.prefetched.lock().unwrap().insert(prefetched_addr);
        session.release();

        let state = ArchiveStateProvider {
            number: 0,
            session: Arc::clone(&session) as Arc<dyn ArchiveStateSession>,
            provider,
            executor,
            deadline: Instant::now() + Duration::from_secs(30),
            failure: ExecutionFailure::default(),
            guess: None,
        };
        let runners = Arc::new(Semaphore::new(1));
        let speculator = ArchiveSpeculator::new(
            &state,
            2,
            Arc::new(Semaphore::new(4)),
            Arc::new(Semaphore::new(16)),
            1, // max_keys = 1: would be exhausted if prefetched_addr burned a claim slot
            Arc::clone(&runners),
        );
        // Runner permit is acquired lazily on the first `next_pass`, not at construction.
        assert_eq!(runners.available_permits(), 1);

        let pass = speculator.next_pass().expect("pass 1");
        assert_eq!(runners.available_permits(), 0);
        let account = pass.basic_account(&prefetched_addr).expect("account").expect("known");
        assert_eq!(account.nonce, 7, "prefetched account is served directly on pass 1");
        assert_eq!(
            speculator.speculation.claimed(),
            0,
            "prefetched key must not consume a speculative claim slot"
        );
        let _ = pass.basic_account(&cold_addr).expect("cold guess");
        speculator.speculation.settled().await;
        assert_eq!(speculator.speculation.claimed(), 1, "only cold key consumes claim slot");
        assert_eq!(
            session.warmed(),
            vec![(cold_addr, None)],
            "warm_key runs only for un-prefetched cold keys"
        );
    }
}
