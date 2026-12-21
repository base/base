//! Dry-run [`ZkProver`] for local SP1 execution statistics.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use base_proof_zk_host::{ZkProver, ZkProverError, ZkSessionState};
use base_prover_service_protocol::{
    ExecutionStats, ProofResult, SessionType, SnarkPlonkProofRequest, SnarkPlonkProofResult,
    ZkProofRequest, ZkProofResult, ZkVm,
};
use sp1_sdk::{
    Elf, ExecutionReport, SP1Stdin,
    blocking::{LightProver, Prover},
};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::utils::get_range_elf_embedded;
use crate::succinct::{
    OpSuccinctWitnessProvider, SuccinctRpcConfig, SuccinctZkProverBuildError,
    SuccinctZkProverBuilder,
};

macro_rules! backend_error {
    ($($arg:tt)*) => {
        ZkProverError::Backend(std::io::Error::other(format!($($arg)*)).into())
    };
}

/// Prefix marking a dry-run STARK (range) backend session id.
pub const DRY_RUN_STARK_PREFIX: &str = "dry-run-stark-";

/// Prefix marking a dry-run SNARK (aggregation) backend session id.
pub const DRY_RUN_SNARK_PREFIX: &str = "dry-run-snark-";

/// Default maximum number of uncollected dry-run results retained in memory.
pub const DEFAULT_MAX_COMPLETED_RESULTS: usize = 256;

/// Default time-to-live for uncollected dry-run results before eviction.
pub const DEFAULT_COMPLETED_RESULT_TTL: Duration = Duration::from_secs(3600);

/// Bounded FIFO + TTL store for process-local dry-run [`ProofResult`] values.
///
/// Ensures cancelled, failed, or uncollected dry-run jobs cannot retain proof results in memory
/// indefinitely.
#[derive(Debug)]
pub struct DryRunResultStore {
    entries: HashMap<String, (ProofResult, Instant, u64)>,
    order: VecDeque<(String, u64)>,
    next_seq: u64,
    max_entries: usize,
    ttl: Duration,
}

impl Default for DryRunResultStore {
    fn default() -> Self {
        Self::new()
    }
}

impl DryRunResultStore {
    /// Create a store with [`DEFAULT_MAX_COMPLETED_RESULTS`] and [`DEFAULT_COMPLETED_RESULT_TTL`].
    pub fn new() -> Self {
        Self::with_limits(DEFAULT_MAX_COMPLETED_RESULTS, DEFAULT_COMPLETED_RESULT_TTL)
    }

    /// Create a store with explicit capacity and TTL limits.
    pub fn with_limits(max_entries: usize, ttl: Duration) -> Self {
        Self { entries: HashMap::new(), order: VecDeque::new(), next_seq: 0, max_entries, ttl }
    }

    /// Number of currently stored entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no entries are stored.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Evict expired entries and prune stale front tombstones as of `now`.
    pub fn evict_expired(&mut self, now: Instant) {
        while let Some((key, seq)) = self.order.front() {
            match self.entries.get(key) {
                Some((_, inserted_at, entry_seq)) if entry_seq == seq => {
                    if now.saturating_duration_since(*inserted_at) >= self.ttl {
                        let (expired_key, _) = self.order.pop_front().expect("front exists");
                        self.entries.remove(&expired_key);
                    } else {
                        break;
                    }
                }
                _ => {
                    self.order.pop_front();
                }
            }
        }
    }

    /// Insert a result at the current instant, evicting expired entries and oldest overflow.
    pub fn insert(&mut self, key: String, result: ProofResult) {
        self.insert_at(key, result, Instant::now());
    }

    /// Insert a result at an explicit `now` timestamp, evicting expired entries and oldest overflow.
    pub fn insert_at(&mut self, key: String, result: ProofResult, now: Instant) {
        self.evict_expired(now);
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.entries.insert(key.clone(), (result, now, seq));
        self.order.push_back((key, seq));

        while self.entries.len() > self.max_entries {
            let Some((oldest_key, oldest_seq)) = self.order.pop_front() else {
                break;
            };
            if self
                .entries
                .get(&oldest_key)
                .is_some_and(|(_, _, entry_seq)| *entry_seq == oldest_seq)
            {
                self.entries.remove(&oldest_key);
                warn!(
                    backend_session_id = %oldest_key,
                    max_entries = self.max_entries,
                    "evicting oldest uncollected dry-run result at capacity"
                );
            }
        }

        // Compact tombstones left by out-of-order removals so the FIFO queue stays O(max_entries).
        let compact_threshold = self.max_entries.saturating_mul(2).max(16);
        if self.order.len() > compact_threshold {
            self.order.retain(|(k, s)| {
                self.entries.get(k).is_some_and(|(_, _, entry_seq)| entry_seq == s)
            });
        }
    }

    /// Returns `true` if `key` is present and unexpired at the current instant.
    pub fn contains_key(&mut self, key: &str) -> bool {
        self.contains_key_at(key, Instant::now())
    }

    /// Returns `true` if `key` is present and unexpired as of `now`.
    pub fn contains_key_at(&mut self, key: &str, now: Instant) -> bool {
        self.evict_expired(now);
        self.entries.contains_key(key)
    }

    /// Remove and return the result for `key` if present and unexpired at the current instant.
    pub fn remove(&mut self, key: &str) -> Option<ProofResult> {
        self.remove_at(key, Instant::now())
    }

    /// Remove and return the result for `key` if present and unexpired as of `now`.
    pub fn remove_at(&mut self, key: &str, now: Instant) -> Option<ProofResult> {
        self.evict_expired(now);
        self.entries.remove(key).map(|(result, _, _)| result)
    }
}

/// [`ZkProver`] that generates a witness and executes the range program locally.
#[derive(Clone, Debug)]
pub struct DryRunZkProver {
    provider: OpSuccinctWitnessProvider,
    range_cycle_limit: u64,
    completed_results: Arc<Mutex<DryRunResultStore>>,
}

impl DryRunZkProver {
    /// Create a dry-run prover with a witness provider and range cycle limit.
    pub fn new(provider: OpSuccinctWitnessProvider, range_cycle_limit: u64) -> Self {
        Self {
            provider,
            range_cycle_limit,
            completed_results: Arc::new(Mutex::new(DryRunResultStore::new())),
        }
    }

    /// Builds a dry-run backend.
    pub async fn build_until_cancelled(
        rpc: SuccinctRpcConfig,
        range_cycle_limit: u64,
        witness_provider: Option<OpSuccinctWitnessProvider>,
        cancel: &CancellationToken,
    ) -> Result<Option<Arc<dyn ZkProver>>, SuccinctZkProverBuildError> {
        info!(backend = "dry_run", "using local SP1 dry-run backend");
        let provider = match witness_provider {
            Some(provider) => provider,
            None => {
                let Some(provider) =
                    SuccinctZkProverBuilder::build_witness_provider(rpc, cancel).await?
                else {
                    return Ok(None);
                };
                provider
            }
        };

        Ok(Some(Arc::new(Self::new(provider, range_cycle_limit))))
    }

    /// Execute the range program with SP1's light prover and return execution statistics.
    ///
    /// Cancellation note: SP1's blocking execution is not interruptible once dispatched. Dropping
    /// this future does not stop an already-running local execution task.
    pub async fn execute_range_program(
        stdin: SP1Stdin,
        range_cycle_limit: u64,
    ) -> Result<ExecutionStats, ZkProverError> {
        let (execution_result, execution_ms) = tokio::task::spawn_blocking(move || {
            info!(range_cycle_limit = range_cycle_limit, "starting local SP1 zkVM execution");

            let execution_start = std::time::Instant::now();
            let prover = LightProver::new();
            let result = prover
                .execute(Elf::Static(get_range_elf_embedded()), stdin)
                .cycle_limit(range_cycle_limit)
                .calculate_gas(true)
                .deferred_proof_verification(false)
                .run();
            let execution_ms =
                u64::try_from(execution_start.elapsed().as_millis()).unwrap_or(u64::MAX);

            (result, execution_ms)
        })
        .await
        .map_err(|e| backend_error!("SP1 execution task failed to join: {e}"))?;
        let (_, report) =
            execution_result.map_err(|e| backend_error!("SP1 execution failed: {e}"))?;

        Self::execution_stats(report, execution_ms)
    }

    /// Convert an SP1 execution report into [`ExecutionStats`], rejecting failed guest runs.
    ///
    /// SP1 returns `Ok` when the guest panics and reports the failure only via the exit code.
    pub fn execution_stats(
        report: ExecutionReport,
        execution_ms: u64,
    ) -> Result<ExecutionStats, ZkProverError> {
        if report.exit_code != 0 {
            return Err(backend_error!(
                "range program exited with non-zero exit code {}",
                report.exit_code
            ));
        }

        Ok(ExecutionStats {
            total_instruction_cycles: report.total_instruction_count(),
            total_sp1_gas: report.gas().unwrap_or_else(|| {
                warn!("gas calculation returned None despite calculate_gas(true)");
                0
            }),
            cycle_tracker: report.cycle_tracker.into_iter().collect(),
            witness_generation_ms: 0,
            execution_ms,
        })
    }

    /// Generate the witness, execute it locally, and return an empty-proof dry-run result.
    pub async fn prove_range(
        &self,
        request: &ZkProofRequest,
        request_session_id: &str,
    ) -> Result<ProofResult, ZkProverError> {
        let witness_start = std::time::Instant::now();
        let stdin = self
            .provider
            .generate_range_witness(request)
            .await
            .map_err(|e| backend_error!("witness generation failed: {e}"))?;

        let witness_generation_ms =
            u64::try_from(witness_start.elapsed().as_millis()).unwrap_or(u64::MAX);

        info!(request_session_id = %request_session_id, "starting dry-run SP1 execution");

        let mut execution_stats =
            Self::execute_range_program(stdin, self.range_cycle_limit).await?;
        // Histogram latency is recorded in the provider; this field keeps the dry-run API contract.
        execution_stats.witness_generation_ms = witness_generation_ms;

        info!(
            request_session_id = %request_session_id,
            total_instruction_cycles = execution_stats.total_instruction_cycles,
            total_sp1_gas = execution_stats.total_sp1_gas,
            execution_ms = execution_stats.execution_ms,
            tracked_sections = execution_stats.cycle_tracker.len(),
            "dry-run SP1 execution completed"
        );

        Ok(ProofResult::Compressed(ZkProofResult {
            zk_vm: ZkVm::Sp1,
            proof: Vec::new().into(),
            execution_stats: Some(execution_stats),
        }))
    }

    /// Deterministic backend session id for a request's initial range (STARK) stage.
    pub fn backend_session_id(request_session_id: &str) -> String {
        Self::backend_session_id_for_type(SessionType::Stark, request_session_id)
    }

    /// Deterministic backend session id for a given stage.
    pub fn backend_session_id_for_type(
        session_type: SessionType,
        request_session_id: &str,
    ) -> String {
        match session_type {
            SessionType::Stark => format!("{DRY_RUN_STARK_PREFIX}{request_session_id}"),
            SessionType::Snark => format!("{DRY_RUN_SNARK_PREFIX}{request_session_id}"),
        }
    }

    /// Swap a completed range result for its aggregation (SNARK) result under
    /// `backend_session_id`, returning that id. The lock is held across the whole check-remove-
    /// insert so the swap is atomic and idempotent on crash-resume.
    pub fn advance_range_to_snark(
        completed_results: &Mutex<DryRunResultStore>,
        backend_session_id: String,
        completed_backend_session_id: &str,
    ) -> Result<String, ZkProverError> {
        Self::advance_range_to_snark_at(
            completed_results,
            backend_session_id,
            completed_backend_session_id,
            Instant::now(),
        )
    }

    /// Timestamp-parameterized variant of [`Self::advance_range_to_snark`].
    pub fn advance_range_to_snark_at(
        completed_results: &Mutex<DryRunResultStore>,
        backend_session_id: String,
        completed_backend_session_id: &str,
        now: Instant,
    ) -> Result<String, ZkProverError> {
        let mut store = completed_results
            .lock()
            .map_err(|e| backend_error!("dry-run result store lock poisoned: {e}"))?;

        if store.contains_key_at(&backend_session_id, now) {
            return Ok(backend_session_id);
        }

        let range_result = store.remove_at(completed_backend_session_id, now).ok_or_else(|| {
            ZkProverError::BackendSessionNotFound {
                backend_session_id: completed_backend_session_id.to_owned(),
            }
        })?;
        let execution_stats = match range_result {
            ProofResult::Compressed(proof) => proof.execution_stats,
            _ => return Err(backend_error!("dry-run range result had unexpected proof type")),
        };
        let result = ProofResult::SnarkPlonk(SnarkPlonkProofResult {
            proof: ZkProofResult { zk_vm: ZkVm::Sp1, proof: Vec::new().into(), execution_stats },
        });
        store.insert_at(backend_session_id.clone(), result, now);

        Ok(backend_session_id)
    }
}

/// Dry-run submission is synchronous: `submit` runs local SP1 execution before returning a
/// completed backend session id. Results are process-local and non-durable.
#[async_trait]
impl ZkProver for DryRunZkProver {
    async fn submit(
        &self,
        request: &ZkProofRequest,
        request_session_id: &str,
    ) -> Result<String, ZkProverError> {
        let backend_session_id = Self::backend_session_id(request_session_id);
        let result = self.prove_range(request, request_session_id).await?;
        self.completed_results
            .lock()
            .map_err(|e| backend_error!("dry-run result store lock poisoned: {e}"))?
            .insert(backend_session_id.clone(), result);

        Ok(backend_session_id)
    }

    async fn submit_next(
        &self,
        _request: &SnarkPlonkProofRequest,
        request_session_id: &str,
        completed_backend_session_id: &str,
    ) -> Result<String, ZkProverError> {
        let backend_session_id =
            Self::backend_session_id_for_type(SessionType::Snark, request_session_id);
        Self::advance_range_to_snark(
            &self.completed_results,
            backend_session_id,
            completed_backend_session_id,
        )
    }

    async fn poll(&self, backend_session_id: &str) -> Result<ZkSessionState, ZkProverError> {
        let contains_result = self
            .completed_results
            .lock()
            .map_err(|e| backend_error!("dry-run result store lock poisoned: {e}"))?
            .contains_key(backend_session_id);
        if contains_result { Ok(ZkSessionState::Completed) } else { Ok(ZkSessionState::NotFound) }
    }

    async fn cancel(&self, backend_session_id: &str) -> Result<(), ZkProverError> {
        self.completed_results
            .lock()
            .map_err(|e| backend_error!("dry-run result store lock poisoned: {e}"))?
            .remove(backend_session_id);
        Ok(())
    }

    async fn download(
        &self,
        _session_type: SessionType,
        backend_session_id: &str,
    ) -> Result<ProofResult, ZkProverError> {
        self.completed_results
            .lock()
            .map_err(|e| backend_error!("dry-run result store lock poisoned: {e}"))?
            .remove(backend_session_id)
            .ok_or_else(|| ZkProverError::BackendSessionNotFound {
                backend_session_id: backend_session_id.to_owned(),
            })
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::Mutex,
        time::{Duration, Instant},
    };

    use base_proof_zk_host::ZkProverError;
    use base_prover_service_protocol::{ProofResult, SnarkPlonkProofResult, ZkProofResult, ZkVm};
    use sp1_sdk::ExecutionReport;

    use super::{DRY_RUN_SNARK_PREFIX, DRY_RUN_STARK_PREFIX, DryRunResultStore, DryRunZkProver};

    fn stark_key(session: &str) -> String {
        format!("{DRY_RUN_STARK_PREFIX}{session}")
    }

    fn snark_key(session: &str) -> String {
        format!("{DRY_RUN_SNARK_PREFIX}{session}")
    }

    fn empty_proof() -> ZkProofResult {
        ZkProofResult { zk_vm: ZkVm::Sp1, proof: Vec::new().into(), execution_stats: None }
    }

    #[test]
    fn advance_range_to_snark_swaps_range_result_for_snark() {
        let session = "session-1";
        let mut inner = DryRunResultStore::new();
        inner.insert(stark_key(session), ProofResult::Compressed(empty_proof()));
        let store = Mutex::new(inner);

        let snark_id =
            DryRunZkProver::advance_range_to_snark(&store, snark_key(session), &stark_key(session))
                .unwrap();

        assert_eq!(snark_id, snark_key(session));
        let mut guard = store.lock().unwrap();
        assert!(!guard.contains_key(&stark_key(session)), "range result should be consumed");
        assert!(matches!(guard.remove(&snark_key(session)), Some(ProofResult::SnarkPlonk(_))));
    }

    #[test]
    fn advance_range_to_snark_is_idempotent_on_resume() {
        let session = "session-1";
        let mut inner = DryRunResultStore::new();
        inner.insert(
            snark_key(session),
            ProofResult::SnarkPlonk(SnarkPlonkProofResult { proof: empty_proof() }),
        );
        let store = Mutex::new(inner);

        let snark_id =
            DryRunZkProver::advance_range_to_snark(&store, snark_key(session), &stark_key(session))
                .unwrap();

        assert_eq!(snark_id, snark_key(session));
        assert_eq!(store.lock().unwrap().len(), 1, "store should be unchanged on resume");
    }

    #[test]
    fn execution_stats_rejects_non_zero_exit_code() {
        let mut report = ExecutionReport::default();
        report.exit_code = 1;

        let err = DryRunZkProver::execution_stats(report, 0)
            .expect_err("a panicking range program must not report success");

        assert!(format!("{err:?}").contains("non-zero exit code 1"), "unexpected error: {err:?}");
    }

    #[test]
    fn result_store_evicts_oldest_entry_when_capacity_exceeded() {
        let t0 = Instant::now();
        let mut store = DryRunResultStore::with_limits(2, Duration::from_secs(60));

        store.insert_at(stark_key("s1"), ProofResult::Compressed(empty_proof()), t0);
        store.insert_at(stark_key("s2"), ProofResult::Compressed(empty_proof()), t0);
        store.insert_at(stark_key("s3"), ProofResult::Compressed(empty_proof()), t0);

        assert_eq!(store.len(), 2);
        assert!(!store.contains_key_at(&stark_key("s1"), t0), "oldest entry should be evicted");
        assert!(store.contains_key_at(&stark_key("s2"), t0));
        assert!(store.contains_key_at(&stark_key("s3"), t0));
    }

    #[test]
    fn result_store_reinserting_existing_key_does_not_evict_live_entries() {
        let t0 = Instant::now();
        let mut store = DryRunResultStore::with_limits(2, Duration::from_secs(60));

        store.insert_at(stark_key("s1"), ProofResult::Compressed(empty_proof()), t0);
        store.insert_at(stark_key("s2"), ProofResult::Compressed(empty_proof()), t0);
        store.insert_at(stark_key("s1"), ProofResult::Compressed(empty_proof()), t0);

        assert_eq!(store.len(), 2);
        assert!(store.contains_key_at(&stark_key("s1"), t0));
        assert!(store.contains_key_at(&stark_key("s2"), t0));
    }

    #[test]
    fn result_store_evicts_entries_after_ttl() {
        let t0 = Instant::now();
        let ttl = Duration::from_secs(30);
        let mut store = DryRunResultStore::with_limits(8, ttl);

        store.insert_at(stark_key("s1"), ProofResult::Compressed(empty_proof()), t0);
        store.insert_at(
            stark_key("s2"),
            ProofResult::Compressed(empty_proof()),
            t0 + Duration::from_secs(20),
        );

        let t1 = t0 + ttl;
        assert!(!store.contains_key_at(&stark_key("s1"), t1), "s1 should expire at ttl");
        assert!(store.contains_key_at(&stark_key("s2"), t1), "s2 should remain unexpired");
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn result_store_remove_cleans_up_cancelled_entry_idempotently() {
        let t0 = Instant::now();
        let mut store = DryRunResultStore::with_limits(4, Duration::from_secs(60));

        store.insert_at(stark_key("s1"), ProofResult::Compressed(empty_proof()), t0);
        assert!(store.remove_at(&stark_key("s1"), t0).is_some());
        assert!(!store.contains_key_at(&stark_key("s1"), t0));
        assert!(store.remove_at(&stark_key("s1"), t0).is_none());
    }

    #[test]
    fn advance_range_to_snark_at_capacity_preserves_other_live_entries() {
        let t0 = Instant::now();
        let mut inner = DryRunResultStore::with_limits(2, Duration::from_secs(60));
        inner.insert_at(stark_key("s1"), ProofResult::Compressed(empty_proof()), t0);
        inner.insert_at(stark_key("s2"), ProofResult::Compressed(empty_proof()), t0);
        let store = Mutex::new(inner);

        let snark_id = DryRunZkProver::advance_range_to_snark_at(
            &store,
            snark_key("s1"),
            &stark_key("s1"),
            t0,
        )
        .unwrap();

        assert_eq!(snark_id, snark_key("s1"));
        let mut guard = store.lock().unwrap();
        assert_eq!(guard.len(), 2);
        assert!(guard.contains_key_at(&stark_key("s2"), t0));
        assert!(guard.contains_key_at(&snark_key("s1"), t0));
    }

    #[test]
    fn advance_range_to_snark_returns_not_found_after_ttl_expiry() {
        let t0 = Instant::now();
        let ttl = Duration::from_secs(10);
        let mut inner = DryRunResultStore::with_limits(4, ttl);
        inner.insert_at(stark_key("s1"), ProofResult::Compressed(empty_proof()), t0);
        let store = Mutex::new(inner);

        let err = DryRunZkProver::advance_range_to_snark_at(
            &store,
            snark_key("s1"),
            &stark_key("s1"),
            t0 + ttl,
        )
        .unwrap_err();

        assert!(matches!(err, ZkProverError::BackendSessionNotFound { .. }), "unexpected: {err:?}");
    }
}
