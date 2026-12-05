//! Proving pipeline for the proposer.

use std::{
    panic::AssertUnwindSafe,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use base_optimism_rpc::SyncStatus;
use futures::FutureExt;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::{
    Metrics,
    driver::{BlockWatermark, DriverConfig, RecoveredState},
    proof_collector::{CollectorOutcome, ProofCollector},
    proof_dispatcher::ProofDispatcher,
    proof_recovery::{ProofRecovery, ProofRecoveryCache},
};

/// Consecutive retryable collector failures tolerated in-place before restarting
/// the pipeline session for a fresh onchain recovery walk.
const MAX_CONSECUTIVE_BACKOFFS_BEFORE_RESTART: usize = 3;

/// The proving pipeline.
///
/// Runs a single recovery coordinator together with concurrent dispatcher and
/// collector tasks per [`Self::run`] session. The collector chains ready proofs
/// internally and restarts the session only when it needs fresh onchain state.
pub struct ProvingPipeline {
    config: DriverConfig,
    proof_dispatcher: ProofDispatcher,
    proof_recovery: Arc<ProofRecovery>,
    proof_collector: ProofCollector,
}

impl std::fmt::Debug for ProvingPipeline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProvingPipeline").field("config", &self.config).finish_non_exhaustive()
    }
}

impl ProvingPipeline {
    /// Creates a new proving pipeline.
    pub const fn new(
        config: DriverConfig,
        proof_dispatcher: ProofDispatcher,
        proof_recovery: Arc<ProofRecovery>,
        proof_collector: ProofCollector,
    ) -> Self {
        Self { config, proof_dispatcher, proof_recovery, proof_collector }
    }

    /// Runs the proving pipeline until cancelled.
    ///
    /// Each session runs one recovery loop that fans out `(RecoveredState,
    /// SyncStatus)` snapshots to concurrent dispatcher and collector tasks.
    /// Both tasks advance their cursors monotonically within a session;
    /// outcomes that require a fresh recovery walk restart the session with
    /// cancel-aware backoff on panics and consecutive restarts without forward
    /// progress.
    pub async fn run(&self, cancel: CancellationToken) {
        info!(
            poll_interval_secs = self.config.poll_interval.as_secs(),
            submit_timeout_secs = ?self.config.submit_timeout.map(|timeout| timeout.as_secs()),
            "Starting proving pipeline"
        );

        let highest_finalized = BlockWatermark::new();
        let highest_proposed = BlockWatermark::new();
        let mut prev_session_tip: Option<u64> = None;
        let mut previous_restart_stalled = false;

        loop {
            let dispatched_through = BlockWatermark::new();
            let session_tip = BlockWatermark::new();
            let session_advanced = AtomicBool::new(false);
            let (recovery_tx, recovery_rx) =
                watch::channel::<Option<(RecoveredState, SyncStatus)>>(None);

            // recovery_loop and dispatcher_loop intentionally do not return;
            // collector_loop remains the session restart signal. Dropping any
            // loop mid-tick is safe: the next recovery walk rediscovers any
            // already-broadcast L1 transaction from onchain state.
            let session = async {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => None,
                    () = self.recovery_loop(
                        recovery_tx,
                        &highest_finalized,
                        &highest_proposed,
                        &session_tip,
                    ) => Some(false),
                    () = self.dispatcher_loop(
                        recovery_rx.clone(),
                        &dispatched_through,
                    ) => Some(false),
                    already_backed_off = self.collector_loop(
                        recovery_rx,
                        &cancel,
                        &dispatched_through,
                        &highest_proposed,
                        &session_tip,
                        &session_advanced,
                    ) => Some(already_backed_off),
                }
            };
            // Unwind safety: this assertion is scoped to one pipeline session. Session progress
            // lives in the loop-local caches/cursors above and is discarded on panic; `self` only
            // carries shared clients and static config that are reused after a fresh recovery walk.
            match AssertUnwindSafe(session).catch_unwind().await {
                Ok(None) => break,
                Ok(Some(_)) if cancel.is_cancelled() => break,
                Ok(Some(already_backed_off)) => {
                    let current_tip = session_tip.get();
                    let tip_advanced = match (prev_session_tip, current_tip) {
                        (Some(prev), Some(curr)) => curr > prev,
                        _ => false,
                    };
                    prev_session_tip = current_tip;
                    let made_progress = session_advanced.load(Ordering::Acquire) || tip_advanced;

                    if made_progress {
                        previous_restart_stalled = false;
                    } else {
                        if previous_restart_stalled && !already_backed_off {
                            warn!(
                                backoff_secs = self.config.poll_interval.as_secs(),
                                "Consecutive pipeline restarts without progress, backing off"
                            );
                            if cancel
                                .run_until_cancelled(tokio::time::sleep(self.config.poll_interval))
                                .await
                                .is_none()
                            {
                                break;
                            }
                        }
                        previous_restart_stalled = true;
                    }
                }
                Err(panic) => {
                    let panic = panic
                        .downcast_ref::<&'static str>()
                        .copied()
                        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
                        .unwrap_or("unknown panic payload");
                    warn!(
                        panic = %panic,
                        backoff_secs = self.config.poll_interval.as_secs(),
                        "Pipeline loop panicked, backing off before restarting session"
                    );
                    prev_session_tip = session_tip.get();
                    previous_restart_stalled = true;
                    if cancel
                        .run_until_cancelled(tokio::time::sleep(self.config.poll_interval))
                        .await
                        .is_none()
                    {
                        break;
                    }
                }
            }

            info!("Restarting proving pipeline session");
        }

        info!("Proving pipeline stopped");
    }

    async fn recovery_loop(
        &self,
        tx: watch::Sender<Option<(RecoveredState, SyncStatus)>>,
        highest_finalized: &BlockWatermark,
        highest_proposed: &BlockWatermark,
        session_tip: &BlockWatermark,
    ) {
        let mut cache: Option<ProofRecoveryCache> = None;

        loop {
            if let Some((recovered, sync_status)) =
                self.proof_recovery.try_recover_and_plan(&mut cache).await
            {
                Metrics::record_finalized_head(highest_finalized, sync_status.finalized_l2.number);
                Metrics::record_proposed_block(highest_proposed, recovered.l2_block_number);
                session_tip.advance(recovered.l2_block_number);

                if tx.send(Some((recovered, sync_status))).is_err() {
                    break;
                }
            }

            tokio::time::sleep(self.config.poll_interval).await;
        }
    }

    async fn dispatcher_loop(
        &self,
        mut rx: watch::Receiver<Option<(RecoveredState, SyncStatus)>>,
        dispatched_through: &BlockWatermark,
    ) {
        let mut cursor: Option<RecoveredState> = None;

        loop {
            if rx.changed().await.is_err() {
                break;
            }
            let Some((recovered, sync_status)) = rx.borrow_and_update().clone() else {
                continue;
            };

            let _tick_timer = base_metrics::timed!(Metrics::tick_duration_seconds());
            Self::advance_cursor(&mut cursor, recovered);
            let current =
                cursor.as_mut().expect("dispatcher cursor initialized from recovered state");
            self.proof_dispatcher.tick(current, &sync_status, dispatched_through).await;
        }
    }

    /// Returns `true` if the loop already waited a full `poll_interval` backoff
    /// before breaking out to restart the session.
    async fn collector_loop(
        &self,
        mut rx: watch::Receiver<Option<(RecoveredState, SyncStatus)>>,
        cancel: &CancellationToken,
        dispatched_through: &BlockWatermark,
        highest_proposed: &BlockWatermark,
        session_tip: &BlockWatermark,
        session_advanced: &AtomicBool,
    ) -> bool {
        let mut cursor: Option<RecoveredState> = None;
        let mut backed_off = false;
        let mut consecutive_backoffs = 0usize;

        loop {
            let latest = if backed_off {
                backed_off = false;
                rx.borrow_and_update().clone()
            } else {
                None
            };
            let snapshot = match latest {
                Some(snapshot) => snapshot,
                None => {
                    if rx.changed().await.is_err() {
                        return false;
                    }
                    let Some(snapshot) = rx.borrow_and_update().clone() else {
                        continue;
                    };
                    snapshot
                }
            };

            let (recovered, sync_status) = snapshot;
            let finalized_head = sync_status.finalized_l2.number;

            let outcome = {
                let _tick_timer = base_metrics::timed!(Metrics::collector_tick_duration_seconds());

                Self::advance_cursor(&mut cursor, recovered);
                let current =
                    cursor.as_mut().expect("collector cursor initialized from recovered state");
                let before_block = current.l2_block_number;

                let outcome = self
                    .proof_collector
                    .tick(
                        current,
                        finalized_head,
                        dispatched_through.get().unwrap_or(0),
                        highest_proposed,
                        cancel,
                    )
                    .await;

                if current.l2_block_number > before_block {
                    session_tip.advance(current.l2_block_number);
                    session_advanced.store(true, Ordering::Release);
                    consecutive_backoffs = 0;
                }

                outcome
            };

            match outcome {
                CollectorOutcome::Restart => return false,
                CollectorOutcome::Backoff => {
                    consecutive_backoffs += 1;
                    if cancel
                        .run_until_cancelled(tokio::time::sleep(self.config.poll_interval))
                        .await
                        .is_none()
                    {
                        return false;
                    }
                    if consecutive_backoffs >= MAX_CONSECUTIVE_BACKOFFS_BEFORE_RESTART {
                        warn!(
                            consecutive_backoffs,
                            "Consecutive collector failures reached threshold, restarting session"
                        );
                        return true;
                    }
                    backed_off = true;
                }
                CollectorOutcome::Idle => {
                    consecutive_backoffs = 0;
                }
            }
        }
    }

    const fn advance_cursor(cursor: &mut Option<RecoveredState>, recovered: RecoveredState) {
        match cursor.as_mut() {
            Some(current) if recovered.l2_block_number > current.l2_block_number => {
                *current = recovered;
            }
            Some(_) => {}
            None => {
                *cursor = Some(recovered);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{
            Arc, Mutex,
            atomic::{AtomicU64, AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use alloy_primitives::{Address, B256, Bytes, U256};
    use async_trait::async_trait;
    use base_common_genesis::RollupConfig;
    use base_optimism_rpc::OutputAtBlock;
    use base_proof_contracts::{
        AnchorStateRegistryClient, ContractError, DisputeGameFactoryClient, GameAtIndex,
        game_lookup_key,
    };
    use base_proof_primitives::Proposal;
    use base_proof_rpc::{RollupProvider, RpcResult};
    use base_prover_service_client::{ProofRequesterProvider, ProverServiceClientError};
    use base_prover_service_protocol::{
        DeleteProofRequest, DeleteProofsByTeeSignerRequest, GetProofRequest, GetProofResponse,
        ListProofsRequest, ListProofsResponse, ProofStatus, ProveBlockRangeRequest,
        ProveBlockRangeResponse,
    };
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{
        OutputProposer, ProofRecoveryConfig, ProofSubmitter, ProposerError,
        test_utils::{
            MockAggregateVerifier, MockAnchorStateRegistry, MockDisputeGameFactory, MockL1, MockL2,
            MockOutputProposer, MockProofRequester, MockRollupClient, TEST_IMPL_ADDRESS,
            test_anchor_root, test_fixed_interval_resolver, test_sync_status,
        },
    };

    #[derive(Debug, Default)]
    struct RejectingProofRequester {
        prove_count: AtomicUsize,
        panic_on_first_prove: bool,
        panic_always: bool,
    }

    #[async_trait]
    impl ProofRequesterProvider for RejectingProofRequester {
        async fn prove_block_range(
            &self,
            _request: ProveBlockRangeRequest,
        ) -> Result<ProveBlockRangeResponse, ProverServiceClientError> {
            let prove_count = self.prove_count.fetch_add(1, Ordering::SeqCst);
            if self.panic_always || (self.panic_on_first_prove && prove_count == 0) {
                panic!("simulated dispatch panic");
            }
            Err(ProverServiceClientError::Timeout("simulated dispatch failure".into()))
        }

        async fn get_proof(
            &self,
            _request: GetProofRequest,
        ) -> Result<GetProofResponse, ProverServiceClientError> {
            Err(ProverServiceClientError::Timeout("simulated poll failure".into()))
        }

        async fn delete_proof_request(
            &self,
            _request: DeleteProofRequest,
        ) -> Result<(), ProverServiceClientError> {
            unimplemented!("pipeline tests do not delete proofs")
        }

        async fn delete_proofs_by_tee_signer(
            &self,
            _request: DeleteProofsByTeeSignerRequest,
        ) -> Result<u64, ProverServiceClientError> {
            unimplemented!("pipeline tests do not delete proofs")
        }

        async fn list_proofs(
            &self,
            _request: ListProofsRequest,
        ) -> Result<ListProofsResponse, ProverServiceClientError> {
            unimplemented!("pipeline tests do not list proofs")
        }
    }

    /// Rollup client wrapper that counts `sync_status` RPC calls.
    #[derive(Debug)]
    struct CountingRollupClient {
        inner: MockRollupClient,
        sync_status_calls: AtomicUsize,
    }

    impl CountingRollupClient {
        fn new(finalized_head: u64) -> Self {
            Self {
                inner: MockRollupClient {
                    sync_status: test_sync_status(finalized_head, B256::ZERO),
                    output_roots: HashMap::new(),
                    max_safe_block: None,
                },
                sync_status_calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl RollupProvider for CountingRollupClient {
        async fn rollup_config(&self) -> RpcResult<RollupConfig> {
            self.inner.rollup_config().await
        }

        async fn sync_status(&self) -> RpcResult<SyncStatus> {
            self.sync_status_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.sync_status().await
        }

        async fn output_at_block(&self, block_number: u64) -> RpcResult<OutputAtBlock> {
            self.inner.output_at_block(block_number).await
        }

        async fn fresh_output_at_block(&self, block_number: u64) -> RpcResult<OutputAtBlock> {
            self.inner.fresh_output_at_block(block_number).await
        }
    }

    /// Prover requester that counts `prove_block_range` calls and gates proof
    /// readiness up to `ready_through` block number.
    #[derive(Debug)]
    struct GatedProofRequester {
        inner: MockProofRequester,
        prove_calls: AtomicUsize,
        dispatched_blocks: Mutex<Vec<u64>>,
        ready_through: AtomicU64,
    }

    impl GatedProofRequester {
        fn new(ready_through: u64) -> Self {
            Self {
                inner: MockProofRequester::default(),
                prove_calls: AtomicUsize::new(0),
                dispatched_blocks: Mutex::new(Vec::new()),
                ready_through: AtomicU64::new(ready_through),
            }
        }
    }

    #[async_trait]
    impl ProofRequesterProvider for GatedProofRequester {
        async fn prove_block_range(
            &self,
            request: ProveBlockRangeRequest,
        ) -> Result<ProveBlockRangeResponse, ProverServiceClientError> {
            self.prove_calls.fetch_add(1, Ordering::SeqCst);
            if let base_prover_service_protocol::ProofRequestKind::Tee(tee) = &request.proof.request
            {
                self.dispatched_blocks.lock().unwrap().push(tee.proof.claimed_l2_block_number);
            }
            self.inner.prove_block_range(request).await
        }

        async fn get_proof(
            &self,
            request: GetProofRequest,
        ) -> Result<GetProofResponse, ProverServiceClientError> {
            let response = self.inner.get_proof(request.clone()).await?;
            let ready_through = self.ready_through.load(Ordering::SeqCst);
            let block =
                self.inner.requests.lock().unwrap().get(&request.session_id).and_then(|req| {
                    match &req.proof.request {
                        base_prover_service_protocol::ProofRequestKind::Tee(tee) => {
                            Some(tee.proof.claimed_l2_block_number)
                        }
                        _ => None,
                    }
                });
            if let Some(block) = block
                && block > ready_through
            {
                return Ok(GetProofResponse {
                    status: ProofStatus::Running,
                    error_message: None,
                    result: None,
                });
            }
            Ok(response)
        }

        async fn delete_proof_request(
            &self,
            request: DeleteProofRequest,
        ) -> Result<(), ProverServiceClientError> {
            self.inner.delete_proof_request(request).await
        }

        async fn delete_proofs_by_tee_signer(
            &self,
            request: DeleteProofsByTeeSignerRequest,
        ) -> Result<u64, ProverServiceClientError> {
            self.inner.delete_proofs_by_tee_signer(request).await
        }

        async fn list_proofs(
            &self,
            request: ListProofsRequest,
        ) -> Result<ListProofsResponse, ProverServiceClientError> {
            self.inner.list_proofs(request).await
        }
    }

    /// Thread-safe in-memory dispute game factory that can optionally cap the
    /// number of visible games for recovery reads to simulate lagging L1 RPCs.
    #[derive(Debug, Default)]
    struct DynamicFactoryState {
        games: Vec<((u32, B256, Bytes), Address)>,
    }

    #[derive(Debug)]
    struct DynamicFactory {
        state: Arc<Mutex<DynamicFactoryState>>,
        /// Optional upper bound on how many created games are visible via this handle.
        visible_limit: Option<Arc<AtomicUsize>>,
    }

    impl DynamicFactory {
        fn new() -> (Arc<Self>, Arc<Mutex<DynamicFactoryState>>) {
            let state = Arc::new(Mutex::new(DynamicFactoryState::default()));
            (Arc::new(Self { state: Arc::clone(&state), visible_limit: None }), state)
        }

        fn lagging_view(
            state: Arc<Mutex<DynamicFactoryState>>,
            visible_limit: Arc<AtomicUsize>,
        ) -> Arc<Self> {
            Arc::new(Self { state, visible_limit: Some(visible_limit) })
        }
    }

    #[async_trait]
    impl DisputeGameFactoryClient for DynamicFactory {
        async fn game_count(&self) -> Result<u64, ContractError> {
            let total = self.state.lock().unwrap().games.len();
            let visible = self
                .visible_limit
                .as_ref()
                .map_or(total, |limit| total.min(limit.load(Ordering::SeqCst)));
            Ok(visible as u64)
        }

        async fn game_at_index(&self, _: u64) -> Result<GameAtIndex, ContractError> {
            unimplemented!("unused in pipeline tests")
        }

        async fn init_bonds(&self, _: u32) -> Result<U256, ContractError> {
            Ok(U256::ZERO)
        }

        async fn game_impls(&self, _: u32) -> Result<Address, ContractError> {
            Ok(TEST_IMPL_ADDRESS)
        }

        async fn games(
            &self,
            game_type: u32,
            root_claim: B256,
            extra_data: Bytes,
        ) -> Result<Address, ContractError> {
            let guard = self.state.lock().unwrap();
            let total = guard.games.len();
            let visible = self
                .visible_limit
                .as_ref()
                .map_or(total, |limit| total.min(limit.load(Ordering::SeqCst)));
            let key = (game_type, root_claim, extra_data);
            Ok(guard.games[..visible]
                .iter()
                .find(|(k, _)| *k == key)
                .map_or(Address::ZERO, |(_, addr)| *addr))
        }
    }

    /// Output proposer that records every submitted `(l2_block_number, parent_address)`
    /// and inserts the resulting game into `DynamicFactoryState`.
    #[derive(Debug)]
    struct RecordingOutputProposer {
        factory_state: Arc<Mutex<DynamicFactoryState>>,
        submitted: Mutex<Vec<(u64, Address)>>,
        block_interval: u64,
        validate_parent: bool,
    }

    impl RecordingOutputProposer {
        fn new(factory_state: Arc<Mutex<DynamicFactoryState>>, block_interval: u64) -> Self {
            Self {
                factory_state,
                submitted: Mutex::new(Vec::new()),
                block_interval,
                validate_parent: false,
            }
        }

        fn validating_parent(
            factory_state: Arc<Mutex<DynamicFactoryState>>,
            block_interval: u64,
        ) -> Self {
            Self { validate_parent: true, ..Self::new(factory_state, block_interval) }
        }
    }

    #[async_trait]
    impl OutputProposer for RecordingOutputProposer {
        async fn propose_output(
            &self,
            proposal: &Proposal,
            parent_address: Address,
            intermediate_roots: &[B256],
        ) -> Result<(), ProposerError> {
            let mut guard = self.factory_state.lock().unwrap();
            if self.validate_parent
                && parent_address != Address::ZERO
                && !guard.games.iter().any(|(_, addr)| *addr == parent_address)
            {
                return Err(ProposerError::Contract(format!(
                    "parent game {parent_address} missing onchain"
                )));
            }
            self.submitted.lock().unwrap().push((proposal.l2_block_number, parent_address));
            let starting_block = proposal.l2_block_number - self.block_interval;
            let key = game_lookup_key(
                starting_block,
                parent_address,
                self.block_interval,
                self.block_interval,
                intermediate_roots,
            )
            .expect("valid game lookup key");
            let next_byte = (guard.games.len() as u8) + 1;
            let game_addr = Address::with_last_byte(next_byte);
            guard.games.push(((0, key.root_claim, key.extra_data), game_addr));
            Ok(())
        }

        async fn verify_proposal_proof(
            &self,
            _game_address: Address,
            _proposal: &Proposal,
        ) -> Result<(), ProposerError> {
            Ok(())
        }
    }

    fn build_pipeline(
        config: DriverConfig,
        proof_requester: Arc<dyn ProofRequesterProvider>,
        rollup: Arc<dyn RollupProvider>,
        recovery_factory: Arc<dyn DisputeGameFactoryClient>,
        submitter_factory: Arc<dyn DisputeGameFactoryClient>,
        output_proposer: Arc<dyn OutputProposer>,
    ) -> ProvingPipeline {
        let l1 = Arc::new(MockL1::new(1000));
        let l2 = Arc::new(MockL2);
        let anchor_registry: Arc<dyn AnchorStateRegistryClient> =
            Arc::new(MockAnchorStateRegistry {
                anchor_root: test_anchor_root(0),
                anchor_game: Address::ZERO,
            });
        let verifier = Arc::new(MockAggregateVerifier::default());
        let intervals = test_fixed_interval_resolver(100, 100);
        let proof_dispatcher = ProofDispatcher::new(
            Arc::clone(&proof_requester),
            Arc::<MockL1>::clone(&l1),
            l2,
            Arc::clone(&rollup),
            Arc::clone(&intervals),
            config.proposer_address,
        );
        let proof_recovery = Arc::new(ProofRecovery::new(
            ProofRecoveryConfig {
                game_type: config.game_type,
                anchor_state_registry_address: config.anchor_state_registry_address,
                scan_concurrency: config.recovery_scan_concurrency,
            },
            Arc::clone(&rollup),
            anchor_registry,
            recovery_factory,
            Arc::clone(&intervals),
        ));
        let proof_submitter = ProofSubmitter::new(
            output_proposer,
            Arc::clone(&rollup),
            submitter_factory,
            verifier,
            &config,
        );
        let proof_collector = ProofCollector::new(
            proof_requester,
            rollup,
            proof_submitter,
            intervals,
            config.submit_timeout,
        );
        ProvingPipeline::new(config, proof_dispatcher, proof_recovery, proof_collector)
    }

    fn test_pipeline(requester: Arc<RejectingProofRequester>) -> ProvingPipeline {
        let config =
            DriverConfig { poll_interval: Duration::from_millis(10), ..Default::default() };
        let rollup: Arc<dyn RollupProvider> = Arc::new(MockRollupClient {
            sync_status: test_sync_status(200, B256::ZERO),
            output_roots: HashMap::new(),
            max_safe_block: None,
        });
        build_pipeline(
            config,
            requester,
            rollup,
            Arc::new(MockDisputeGameFactory::default()),
            Arc::new(MockDisputeGameFactory::default()),
            Arc::new(MockOutputProposer::default()),
        )
    }

    #[tokio::test]
    async fn dispatcher_failure_keeps_dispatcher_loop_running() {
        let requester = Arc::new(RejectingProofRequester::default());
        let pipeline = test_pipeline(Arc::clone(&requester));
        let cancel = CancellationToken::new();

        assert!(
            tokio::time::timeout(Duration::from_millis(100), pipeline.run(cancel.clone()))
                .await
                .is_err(),
            "dispatcher failures should not end the pipeline"
        );
        cancel.cancel();
        assert!(
            requester.prove_count.load(Ordering::SeqCst) > 1,
            "dispatcher should keep retrying after failures"
        );
    }

    #[tokio::test]
    async fn dispatcher_panic_restarts_pipeline_session() {
        let requester =
            Arc::new(RejectingProofRequester { panic_on_first_prove: true, ..Default::default() });
        let pipeline = test_pipeline(Arc::clone(&requester));
        let cancel = CancellationToken::new();
        let run = pipeline.run(cancel.clone());
        tokio::pin!(run);

        tokio::select! {
            () = &mut run => panic!("pipeline should restart instead of exiting"),
            result = tokio::time::timeout(Duration::from_millis(200), async {
                while requester.prove_count.load(Ordering::SeqCst) < 2 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }) => result.expect("pipeline should retry after dispatcher panic"),
        }

        cancel.cancel();
        tokio::time::timeout(Duration::from_millis(100), &mut run)
            .await
            .expect("pipeline should stop after cancellation");
    }

    #[tokio::test(start_paused = true)]
    async fn happy_path_pipelining_dispatches_once_per_target_without_redispatch() {
        let requester = Arc::new(GatedProofRequester::new(0));
        let rollup = Arc::new(CountingRollupClient::new(400));
        let (factory, factory_state) = DynamicFactory::new();
        let proposer = Arc::new(RecordingOutputProposer::new(Arc::clone(&factory_state), 100));
        let config = DriverConfig { poll_interval: Duration::from_secs(5), ..Default::default() };
        let pipeline = build_pipeline(
            config,
            Arc::clone(&requester) as Arc<dyn ProofRequesterProvider>,
            Arc::clone(&rollup) as Arc<dyn RollupProvider>,
            Arc::clone(&factory) as Arc<dyn DisputeGameFactoryClient>,
            Arc::clone(&factory) as Arc<dyn DisputeGameFactoryClient>,
            Arc::clone(&proposer) as Arc<dyn OutputProposer>,
        );

        let cancel = CancellationToken::new();
        let handle = tokio::spawn({
            let cancel = cancel.clone();
            async move { pipeline.run(cancel).await }
        });

        // Tick 0: recovery runs once, dispatcher dispatches all 4 targets ahead.
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(*requester.dispatched_blocks.lock().unwrap(), vec![100, 200, 300, 400]);
        assert_eq!(requester.prove_calls.load(Ordering::SeqCst), 4);
        assert_eq!(rollup.sync_status_calls.load(Ordering::SeqCst), 1);
        assert!(proposer.submitted.lock().unwrap().is_empty());

        // Release block 100 proof and advance to tick 1: collector lands game 100.
        requester.ready_through.store(100, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(*proposer.submitted.lock().unwrap(), vec![(100, Address::ZERO)]);

        // Advance to tick 2: recovery sees game 100 onchain, yet dispatcher must NOT
        // reset backwards and re-dispatch 200/300/400.
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(requester.prove_calls.load(Ordering::SeqCst), 4);

        // Release remaining proofs and advance to tick 3: collector chains 200 -> 300 -> 400.
        requester.ready_through.store(400, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(
            *proposer.submitted.lock().unwrap(),
            vec![
                (100, Address::ZERO),
                (200, Address::with_last_byte(1)),
                (300, Address::with_last_byte(2)),
                (400, Address::with_last_byte(3)),
            ]
        );
        assert_eq!(
            requester.prove_calls.load(Ordering::SeqCst),
            4,
            "each block should be dispatched exactly once (O(N), not O(N^2))"
        );

        cancel.cancel();
        handle.await.unwrap();
    }

    /// Output proposer that fails every `propose_output` call with a retryable error.
    #[derive(Debug, Default)]
    struct AlwaysFailingOutputProposer {
        attempts: AtomicUsize,
    }

    #[async_trait]
    impl OutputProposer for AlwaysFailingOutputProposer {
        async fn propose_output(
            &self,
            _proposal: &Proposal,
            _parent_address: Address,
            _intermediate_roots: &[B256],
        ) -> Result<(), ProposerError> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            Err(ProposerError::Contract("insufficient funds".into()))
        }

        async fn verify_proposal_proof(
            &self,
            _game_address: Address,
            _proposal: &Proposal,
        ) -> Result<(), ProposerError> {
            Ok(())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn persistent_submit_failure_respects_poll_interval() {
        let requester = Arc::new(MockProofRequester::default());
        let output_proposer = Arc::new(AlwaysFailingOutputProposer::default());
        let rollup: Arc<dyn RollupProvider> = Arc::new(MockRollupClient {
            sync_status: test_sync_status(100, B256::ZERO),
            output_roots: HashMap::new(),
            max_safe_block: None,
        });
        let config = DriverConfig { poll_interval: Duration::from_secs(10), ..Default::default() };
        let pipeline = build_pipeline(
            config,
            requester,
            rollup,
            Arc::new(MockDisputeGameFactory::default()),
            Arc::new(MockDisputeGameFactory::default()),
            Arc::clone(&output_proposer) as Arc<dyn OutputProposer>,
        );

        let cancel = CancellationToken::new();
        let handle = tokio::spawn({
            let cancel = cancel.clone();
            async move { pipeline.run(cancel).await }
        });

        // Initial tick dispatches and attempts first submission.
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(output_proposer.attempts.load(Ordering::SeqCst), 1);

        // Before poll_interval elapses, no retry should occur.
        tokio::time::sleep(Duration::from_secs(8)).await;
        assert_eq!(output_proposer.attempts.load(Ordering::SeqCst), 1);

        // After poll_interval elapses, exactly one retry occurs.
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(output_proposer.attempts.load(Ordering::SeqCst), 2);

        // Another poll_interval yields a third attempt (no tight spin).
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(output_proposer.attempts.load(Ordering::SeqCst), 3);

        // After MAX_CONSECUTIVE_BACKOFFS_BEFORE_RESTART failures, the session restarts
        // and the next attempt still respects poll_interval without double-sleeping or spinning.
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(output_proposer.attempts.load(Ordering::SeqCst), 4);

        cancel.cancel();
        handle.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn panic_recovery_respects_poll_interval() {
        let requester =
            Arc::new(RejectingProofRequester { panic_always: true, ..Default::default() });
        let rollup: Arc<dyn RollupProvider> = Arc::new(MockRollupClient {
            sync_status: test_sync_status(200, B256::ZERO),
            output_roots: HashMap::new(),
            max_safe_block: None,
        });
        let config = DriverConfig { poll_interval: Duration::from_secs(10), ..Default::default() };
        let pipeline = build_pipeline(
            config,
            Arc::clone(&requester) as Arc<dyn ProofRequesterProvider>,
            rollup,
            Arc::new(MockDisputeGameFactory::default()),
            Arc::new(MockDisputeGameFactory::default()),
            Arc::new(MockOutputProposer::default()),
        );

        let cancel = CancellationToken::new();
        let handle = tokio::spawn({
            let cancel = cancel.clone();
            async move { pipeline.run(cancel).await }
        });

        // First session panics immediately on dispatch.
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(requester.prove_count.load(Ordering::SeqCst), 1);

        // Must stay in backoff until poll_interval (10s) has elapsed.
        tokio::time::sleep(Duration::from_secs(8)).await;
        assert_eq!(requester.prove_count.load(Ordering::SeqCst), 1);

        // After 10s, second session runs and panics once.
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(requester.prove_count.load(Ordering::SeqCst), 2);

        // Cancelling during panic backoff stops promptly without waiting for the timer.
        cancel.cancel();
        tokio::time::timeout(Duration::from_millis(50), handle)
            .await
            .expect("pipeline should exit immediately on cancel during panic backoff")
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn consecutive_stalled_restarts_respect_poll_interval() {
        let requester = Arc::new(MockProofRequester::default());
        let output_proposer = Arc::new(MockOutputProposer::default());
        let rollup: Arc<dyn RollupProvider> = Arc::new(MockRollupClient {
            sync_status: test_sync_status(100, B256::ZERO),
            output_roots: HashMap::new(),
            max_safe_block: None,
        });
        // Submitter factory never returns the created game address, triggering
        // SubmitAction::GameAlreadyExists -> CollectorOutcome::Restart with no progress.
        let config = DriverConfig { poll_interval: Duration::from_secs(10), ..Default::default() };
        let pipeline = build_pipeline(
            config,
            requester,
            rollup,
            Arc::new(MockDisputeGameFactory::default()),
            Arc::new(MockDisputeGameFactory::default()),
            Arc::clone(&output_proposer) as Arc<dyn OutputProposer>,
        );

        let cancel = CancellationToken::new();
        let handle = tokio::spawn({
            let cancel = cancel.clone();
            async move { pipeline.run(cancel).await }
        });

        // Session 1 restarts once immediately; session 2 stalls and enters poll_interval backoff.
        tokio::time::sleep(Duration::from_secs(2)).await;
        let count_after_initial = *output_proposer.created.lock().unwrap();
        assert_eq!(count_after_initial, 2);

        // Must stay backed off before poll_interval elapses.
        tokio::time::sleep(Duration::from_secs(7)).await;
        assert_eq!(*output_proposer.created.lock().unwrap(), 2);

        // After poll_interval elapses, one more session attempt runs.
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(*output_proposer.created.lock().unwrap(), 3);

        cancel.cancel();
        handle.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn lagging_l1_read_does_not_regress_collector_cursor() {
        let requester = Arc::new(GatedProofRequester::new(200));
        let rollup: Arc<dyn RollupProvider> = Arc::new(CountingRollupClient::new(400));
        let (submitter_factory, factory_state) = DynamicFactory::new();
        let recovery_visible = Arc::new(AtomicUsize::new(0));
        let recovery_factory =
            DynamicFactory::lagging_view(Arc::clone(&factory_state), Arc::clone(&recovery_visible));
        let proposer = Arc::new(RecordingOutputProposer::new(Arc::clone(&factory_state), 100));
        let config = DriverConfig { poll_interval: Duration::from_secs(5), ..Default::default() };
        let pipeline = build_pipeline(
            config,
            Arc::clone(&requester) as Arc<dyn ProofRequesterProvider>,
            rollup,
            recovery_factory,
            submitter_factory,
            Arc::clone(&proposer) as Arc<dyn OutputProposer>,
        );

        let cancel = CancellationToken::new();
        let handle = tokio::spawn({
            let cancel = cancel.clone();
            async move { pipeline.run(cancel).await }
        });

        // Tick 0: dispatcher dispatches 100..=400; collector chains 100 and 200 in memory.
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(
            *proposer.submitted.lock().unwrap(),
            vec![(100, Address::ZERO), (200, Address::with_last_byte(1))]
        );

        // L1 read RPC lags behind: recovery only sees game 100 (game_count = 1),
        // even though collector already chained through block 200.
        recovery_visible.store(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(5)).await;
        // Collector must NOT regress back to block 100 and re-submit block 200.
        assert_eq!(
            *proposer.submitted.lock().unwrap(),
            vec![(100, Address::ZERO), (200, Address::with_last_byte(1))]
        );

        // Release proofs for 300 and 400 while recovery STILL lags at block 100.
        requester.ready_through.store(400, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(
            *proposer.submitted.lock().unwrap(),
            vec![
                (100, Address::ZERO),
                (200, Address::with_last_byte(1)),
                (300, Address::with_last_byte(2)),
                (400, Address::with_last_byte(3)),
            ]
        );

        cancel.cancel();
        handle.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn stale_cursor_after_l1_reorg_recovers_via_session_restart() {
        let requester = Arc::new(GatedProofRequester::new(100));
        let rollup: Arc<dyn RollupProvider> = Arc::new(CountingRollupClient::new(200));
        let (factory, factory_state) = DynamicFactory::new();
        let proposer =
            Arc::new(RecordingOutputProposer::validating_parent(Arc::clone(&factory_state), 100));
        let config = DriverConfig { poll_interval: Duration::from_secs(5), ..Default::default() };
        let pipeline = build_pipeline(
            config,
            Arc::clone(&requester) as Arc<dyn ProofRequesterProvider>,
            rollup,
            Arc::clone(&factory) as Arc<dyn DisputeGameFactoryClient>,
            Arc::clone(&factory) as Arc<dyn DisputeGameFactoryClient>,
            Arc::clone(&proposer) as Arc<dyn OutputProposer>,
        );

        let cancel = CancellationToken::new();
        let handle = tokio::spawn({
            let cancel = cancel.clone();
            async move { pipeline.run(cancel).await }
        });

        // Tick 0: collector submits block 100 and caches parent_address = 0x01.
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(*proposer.submitted.lock().unwrap(), vec![(100, Address::ZERO)]);

        // Simulate an L1 reorg that drops game 100 while block 200's proof becomes ready.
        // Submitting block 200 against stale parent 0x01 now fails with a retryable contract error.
        factory_state.lock().unwrap().games.clear();
        requester.ready_through.store(200, Ordering::SeqCst);

        // After MAX_CONSECUTIVE_BACKOFFS_BEFORE_RESTART backoffs (3 * 5s), the collector restarts
        // the session, recovers block 0, re-submits block 100, and chains block 200.
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert_eq!(
            *proposer.submitted.lock().unwrap(),
            vec![(100, Address::ZERO), (100, Address::ZERO), (200, Address::with_last_byte(1))]
        );

        cancel.cancel();
        handle.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_restart_after_advance_does_not_double_count_previous_session() {
        let requester = Arc::new(MockProofRequester::default());
        let rollup: Arc<dyn RollupProvider> = Arc::new(CountingRollupClient::new(200));
        let (_, factory_state) = DynamicFactory::new();
        // Both recovery and submitter only see the first game (block 100), so block 200 always hits
        // SubmitAction::GameAlreadyExists -> CollectorOutcome::Restart without advancing.
        let visible = Arc::new(AtomicUsize::new(1));
        let factory = DynamicFactory::lagging_view(Arc::clone(&factory_state), visible);
        let proposer = Arc::new(RecordingOutputProposer::new(Arc::clone(&factory_state), 100));
        let config = DriverConfig { poll_interval: Duration::from_secs(10), ..Default::default() };
        let pipeline = build_pipeline(
            config,
            requester,
            rollup,
            Arc::clone(&factory) as Arc<dyn DisputeGameFactoryClient>,
            factory,
            Arc::clone(&proposer) as Arc<dyn OutputProposer>,
        );

        let cancel = CancellationToken::new();
        let handle = tokio::spawn({
            let cancel = cancel.clone();
            async move { pipeline.run(cancel).await }
        });

        // Session 1 advances 0 -> 100, stalls on 200, restarts immediately (made_progress = true).
        // Session 2 recovers 100 (same tip as session 1), stalls on 200, restarts immediately once.
        // Session 3 recovers 100, stalls on 200, and MUST enter poll_interval backoff immediately
        // (must not double-count session 1's submission as fresh recovery progress).
        tokio::time::sleep(Duration::from_secs(2)).await;
        let attempts_for_200 =
            proposer.submitted.lock().unwrap().iter().filter(|(block, _)| *block == 200).count();
        assert_eq!(attempts_for_200, 3);

        // Must stay backed off before poll_interval elapses.
        tokio::time::sleep(Duration::from_secs(7)).await;
        let attempts_before_backoff_ends =
            proposer.submitted.lock().unwrap().iter().filter(|(block, _)| *block == 200).count();
        assert_eq!(attempts_before_backoff_ends, 3);

        cancel.cancel();
        handle.await.unwrap();
    }
}
