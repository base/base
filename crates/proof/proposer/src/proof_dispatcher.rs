//! Proof request construction and dispatch helpers for proposer TEE proofs.

use std::{
    collections::VecDeque,
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use alloy_eips::BlockNumberOrTag;
use alloy_primitives::{Address, B256};
use base_optimism_rpc::{L1BlockRef, SyncStatus};
use base_proof_primitives::ProofRequest;
use base_proof_rpc::{L1Provider, L2Provider, RollupProvider};
use base_prover_service_client::ProofRequesterProvider;
use base_prover_service_protocol::{
    DeleteProofRequest, GetProofRequest, PROOF_REQUEST_CANCELLED_MESSAGE, ProofStatus,
};
use tracing::{debug, info, instrument, warn};

use crate::{
    Metrics,
    driver::{DriverConfig, RecoveredState},
    error::ProposerError,
    proof_adapter::{ProposerProofAdapter, TeeSessionKey},
    proposal_intervals::{IntervalResolver, Intervals},
};

/// Tracks the dispatcher's L2 proof frontier and the target blocks currently
/// dispatched ahead of the confirmed tip.
///
/// Unlike [`RecoveredState`], the dispatcher does not track an onchain
/// `parent_address` because proof requests depend only on the agreed L2 block
/// and output root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatcherCursor {
    output_root: B256,
    l2_block_number: u64,
    in_flight_targets: VecDeque<u64>,
    backpressured: bool,
}

impl DispatcherCursor {
    /// Creates a dispatcher cursor positioned at `l2_block_number` and `output_root`
    /// with no in-flight proof requests.
    pub const fn new(l2_block_number: u64, output_root: B256) -> Self {
        Self {
            output_root,
            l2_block_number,
            in_flight_targets: VecDeque::new(),
            backpressured: false,
        }
    }

    /// Creates a dispatcher cursor initialized from an onchain [`RecoveredState`].
    pub const fn from_recovered(recovered: &RecoveredState) -> Self {
        Self::new(recovered.l2_block_number, recovered.output_root)
    }

    /// Returns the L2 block number of the dispatcher's current frontier.
    pub const fn l2_block_number(&self) -> u64 {
        self.l2_block_number
    }

    /// Returns the output root at the dispatcher's current frontier.
    pub const fn output_root(&self) -> B256 {
        self.output_root
    }

    /// Returns the number of dispatched proof ranges not yet confirmed at or below the tip.
    pub fn in_flight(&self) -> usize {
        self.in_flight_targets.len()
    }

    /// Prunes in-flight targets confirmed at or below `confirmed.l2_block_number` and
    /// fast-forwards the cursor when `confirmed` is ahead of the current frontier.
    pub fn advance_confirmed(&mut self, confirmed: &RecoveredState) {
        while self
            .in_flight_targets
            .front()
            .is_some_and(|&block| block <= confirmed.l2_block_number)
        {
            self.in_flight_targets.pop_front();
        }
        if confirmed.l2_block_number > self.l2_block_number {
            self.l2_block_number = confirmed.l2_block_number;
            self.output_root = confirmed.output_root;
        }
    }

    fn record_dispatched(&mut self, target_block: u64, claimed_output_root: B256) {
        self.l2_block_number = target_block;
        self.output_root = claimed_output_root;
        self.in_flight_targets.push_back(target_block);
    }
}

/// Builds and dispatches proposer TEE proof requests.
pub struct ProofDispatcher {
    proof_requester: Arc<dyn ProofRequesterProvider>,
    l1_client: Arc<dyn L1Provider>,
    l2_client: Arc<dyn L2Provider>,
    rollup_client: Arc<dyn RollupProvider>,
    intervals: Arc<IntervalResolver>,
    proposer_address: Address,
    max_in_flight_proofs: NonZeroUsize,
}

impl std::fmt::Debug for ProofDispatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProofDispatcher")
            .field("proposer_address", &self.proposer_address)
            .field("max_in_flight_proofs", &self.max_in_flight_proofs)
            .finish_non_exhaustive()
    }
}

impl ProofDispatcher {
    /// Creates a proof dispatcher.
    pub fn new(
        proof_requester: Arc<dyn ProofRequesterProvider>,
        l1_client: Arc<dyn L1Provider>,
        l2_client: Arc<dyn L2Provider>,
        rollup_client: Arc<dyn RollupProvider>,
        intervals: Arc<IntervalResolver>,
        config: &DriverConfig,
    ) -> Self {
        Self {
            proof_requester,
            l1_client,
            l2_client,
            rollup_client,
            intervals,
            proposer_address: config.proposer_address,
            max_in_flight_proofs: config.max_in_flight_proofs,
        }
    }

    /// Builds a proof request for `target_block` using `current` as the agreed parent, for
    /// a game created with `intervals`.
    async fn build_request(
        &self,
        target_block: u64,
        current: &DispatcherCursor,
        claimed_l2_output_root: B256,
        intervals: Intervals,
        sync_status: &SyncStatus,
    ) -> Result<ProofRequest, ProposerError> {
        let l1_head = Self::select_l1_head_for_target(target_block, sync_status)?;
        let (l1_header, agreed_l2_head) = tokio::try_join!(
            self.l1_client.header_by_hash(l1_head.hash),
            self.l2_client.header_by_number(BlockNumberOrTag::Number(current.l2_block_number)),
        )
        .map_err(ProposerError::Rpc)?;
        if l1_header.hash != l1_head.hash || l1_header.number != l1_head.number {
            return Err(ProposerError::Internal(format!(
                "selected finalized L1 head {}:{} does not match L1 RPC header {}:{}",
                l1_head.number, l1_head.hash, l1_header.number, l1_header.hash
            )));
        }

        info!(
            from_block = current.l2_block_number,
            to_block = target_block,
            l1_head_number = l1_header.number,
            l1_head_hash = %l1_header.hash,
            agreed_l2_head_hash = %agreed_l2_head.hash,
            agreed_l2_output_root = %current.output_root,
            claimed_l2_output_root = %claimed_l2_output_root,
            "Built proof request"
        );

        Ok(ProofRequest {
            l1_head: l1_header.hash,
            agreed_l2_head_hash: agreed_l2_head.hash,
            agreed_l2_output_root: current.output_root,
            claimed_l2_output_root,
            claimed_l2_block_number: target_block,
            proposer: self.proposer_address,
            l1_head_number: l1_header.number,
            schedule_l2_block_number: None,
            intermediate_block_interval: intervals.intermediate_block_interval,
        })
    }

    fn select_l1_head_for_target(
        target_block: u64,
        sync_status: &SyncStatus,
    ) -> Result<L1BlockRef, ProposerError> {
        if target_block > sync_status.finalized_l2.number {
            return Err(ProposerError::Internal(format!(
                "target block {target_block} is above rollup finalized head {}",
                sync_status.finalized_l2.number
            )));
        }

        let l1_head = sync_status.finalized_l1;
        let l1_origin = sync_status.finalized_l2.l1origin.number;
        if l1_head.number < l1_origin {
            return Err(ProposerError::Internal(format!(
                "selected finalized L1 head {} is below finalized L2 origin {l1_origin}",
                l1_head.number
            )));
        }

        Ok(l1_head)
    }

    #[instrument(name = "proposer.dispatch_request", skip_all, fields(session_id), err(Display))]
    async fn dispatch_request(&self, request: ProofRequest) -> Result<String, ProposerError> {
        let session_id =
            ProposerProofAdapter::tee_session_id(&TeeSessionKey::from_proof_request(&request));
        tracing::Span::current().record("session_id", session_id.as_str());
        let mut reset_attempted = false;

        loop {
            let rpc_request = ProposerProofAdapter::tee_prove_block_range_request_with_session_id(
                request.clone(),
                session_id.clone(),
            );
            match self.proof_requester.prove_block_range(rpc_request).await {
                Ok(response) if response.session_id == session_id => return Ok(response.session_id),
                Ok(response) => {
                    return Err(ProposerError::Prover(format!(
                        "prover service returned mismatched session_id: expected {session_id}, got {}",
                        response.session_id
                    )));
                }
                Err(e) if e.is_l1_head_conflict_for_session(&session_id) => {
                    debug!(
                        session_id = %session_id,
                        "prover-service already has this TEE proof session with a different l1_head"
                    );
                    return Ok(session_id);
                }
                Err(e) if e.is_retry_exhausted() && !reset_attempted => {
                    // Failed sessions otherwise hold the dispatcher behind the collector,
                    // forcing the entire exhausted backlog to be reproved serially.
                    match self
                        .proof_requester
                        .get_proof(GetProofRequest { session_id: session_id.clone() })
                        .await
                    {
                        Ok(response) if response.status == ProofStatus::Failed => {
                            if response.error_message.as_deref()
                                == Some(PROOF_REQUEST_CANCELLED_MESSAGE)
                            {
                                return Err(ProposerError::Prover(e.to_string()));
                            }
                            match self
                                .proof_requester
                                .delete_proof_request(DeleteProofRequest {
                                    session_id: session_id.clone(),
                                    expected_status: Some(ProofStatus::Failed),
                                    expected_generation: response.generation,
                                })
                                .await
                            {
                                Ok(()) => {
                                    info!(
                                        session_id = %session_id,
                                        "Deleted exhausted proof request for redispatch"
                                    );
                                }
                                // Another caller concurrently changed or recovered this request.
                                Err(error) if error.is_failed_precondition() => {
                                    info!(
                                        session_id = %session_id,
                                        error = %error,
                                        "Skipped deleting exhausted proof request because its state or generation changed"
                                    );
                                    return Ok(session_id);
                                }
                                Err(error) => return Err(ProposerError::Prover(error.to_string())),
                            }
                        }
                        // Another recovery path may already have requeued or completed it.
                        Ok(_) => return Ok(session_id),
                        // The collector may have deleted it between dispatch and inspection.
                        Err(error) if error.is_not_found() => {}
                        Err(error) => return Err(ProposerError::Prover(error.to_string())),
                    }
                    // At most one reset and resubmission per dispatch. A second terminal
                    // rejection backs off through the normal dispatcher tick interval.
                    reset_attempted = true;
                }
                Err(e) => return Err(ProposerError::Prover(e.to_string())),
            }
        }
    }

    /// Dispatches targets from the current dispatcher cursor up to the
    /// finalized head in `sync_status`, stopping once `max_in_flight_proofs`
    /// ranges are in flight ahead of `confirmed` and advancing
    /// `dispatched_through` monotonically as each target is accepted.
    ///
    /// When saturated, rechecks the proposal interval at `confirmed` and resets
    /// the cursor if the first in-flight target no longer matches (for example,
    /// after a live `gameImpls` upgrade changes the interval).
    pub async fn tick(
        &self,
        current: &mut DispatcherCursor,
        confirmed: &RecoveredState,
        sync_status: &SyncStatus,
        dispatched_through: &AtomicU64,
    ) {
        current.advance_confirmed(confirmed);
        if current.in_flight() >= self.max_in_flight_proofs.get() {
            self.replan_if_interval_shifted(current, confirmed).await;
        }
        Metrics::in_flight_proofs().set(current.in_flight() as f64);

        let finalized_head = sync_status.finalized_l2.number;
        loop {
            if current.l2_block_number >= finalized_head {
                debug!(
                    current_block = current.l2_block_number,
                    finalized_head,
                    "Dispatcher cursor at or above finalized head, waiting for L2 head to advance"
                );
                break;
            }

            if current.in_flight() >= self.max_in_flight_proofs.get() {
                if !current.backpressured {
                    current.backpressured = true;
                    info!(
                        in_flight = current.in_flight(),
                        max_in_flight = self.max_in_flight_proofs.get(),
                        current_block = current.l2_block_number,
                        confirmed_tip = confirmed.l2_block_number,
                        finalized_head,
                        "In-flight proof limit reached, waiting for confirmed tip to advance"
                    );
                } else {
                    debug!(
                        in_flight = current.in_flight(),
                        max_in_flight = self.max_in_flight_proofs.get(),
                        current_block = current.l2_block_number,
                        confirmed_tip = confirmed.l2_block_number,
                        finalized_head,
                        "In-flight proof limit still reached, waiting for confirmed tip to advance"
                    );
                }
                break;
            }
            // Resolved per target: the interval changes at the Denim activation
            // block, so the cursor's own starting block picks the cadence.
            let target =
                match self.intervals.next_target(current.l2_block_number, finalized_head).await {
                    Ok(Some(target)) => target,
                    Ok(None) => {
                        debug!(
                            current_block = current.l2_block_number,
                            finalized_head,
                            "Finalized head below dispatch target, waiting for L2 head to advance"
                        );
                        break;
                    }
                    Err(error) => {
                        Metrics::errors_total(error.metric_label()).increment(1);
                        warn!(
                            starting_block = current.l2_block_number,
                            error = %error,
                            "Failed to resolve proposal intervals, stopping tick at current cursor"
                        );
                        break;
                    }
                };
            let target_block = target.block;

            let Some(claimed_l2_output_root) =
                target.canonical_output_root(self.rollup_client.as_ref()).await
            else {
                break;
            };

            let request = match self
                .build_request(
                    target_block,
                    current,
                    claimed_l2_output_root,
                    target.intervals,
                    sync_status,
                )
                .await
            {
                Ok(request) => request,
                Err(error) => {
                    Metrics::proof_dispatch_total(Metrics::DISPATCH_OUTCOME_BUILD_FAILED)
                        .increment(1);
                    warn!(
                        target_block,
                        error = %error,
                        "Failed to build proof request, will retry next iteration"
                    );
                    break;
                }
            };

            match self.dispatch_request(request).await {
                Ok(session_id) => {
                    Metrics::proof_dispatch_total(Metrics::DISPATCH_OUTCOME_ACCEPTED).increment(1);
                    info!(
                        target_block,
                        session_id = %session_id,
                        from_block = current.l2_block_number,
                        "Proof request accepted by prover service"
                    );
                    current.record_dispatched(target_block, claimed_l2_output_root);
                    Metrics::in_flight_proofs().set(current.in_flight() as f64);
                    dispatched_through.fetch_max(target_block, Ordering::Release);
                }
                Err(error) => {
                    Metrics::proof_dispatch_total(Metrics::DISPATCH_OUTCOME_FAILED).increment(1);
                    Metrics::errors_total(error.metric_label()).increment(1);

                    warn!(
                        target_block,
                        error = %error,
                        "Proof dispatch failed, stopping tick at current cursor"
                    );
                    break;
                }
            }
        }
        if current.in_flight() < self.max_in_flight_proofs.get() {
            current.backpressured = false;
        }
    }

    async fn replan_if_interval_shifted(
        &self,
        current: &mut DispatcherCursor,
        confirmed: &RecoveredState,
    ) {
        let Some(first_in_flight) = current.in_flight_targets.front().copied() else {
            return;
        };
        let intervals = match self.intervals.for_starting_block(confirmed.l2_block_number).await {
            Ok(intervals) => intervals,
            Err(error) => {
                Metrics::errors_total(error.metric_label()).increment(1);
                warn!(
                    starting_block = confirmed.l2_block_number,
                    error = %error,
                    "Failed to recheck saturated proposal interval, keeping cursor"
                );
                return;
            }
        };
        let expected_target = confirmed.l2_block_number.checked_add(intervals.block_interval.get());
        if expected_target != Some(first_in_flight) {
            warn!(
                confirmed_tip = confirmed.l2_block_number,
                expected_target = ?expected_target,
                first_in_flight,
                "In-flight target mismatches proposal interval, resetting cursor"
            );
            *current = DispatcherCursor::from_recovered(confirmed);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, num::NonZeroU64, sync::atomic::AtomicBool, time::Duration};

    use alloy_primitives::{Address, Bytes, U256};
    use async_trait::async_trait;
    use base_proof_contracts::{ContractError, DisputeGameFactoryClient, GameAtIndex};
    use base_prover_service_client::ProverServiceClientError;
    use base_prover_service_protocol::{
        DeleteProofsByTeeSignerRequest, DeleteStaleTeeProofsRequest, GetProofResponse,
        ListProofsRequest, ListProofsResponse, PROOF_REQUEST_NOT_FOUND_MESSAGE, ProofRequestKind,
        ProveBlockRangeRequest, ProveBlockRangeResponse,
    };
    use jsonrpsee::{core::client::Error as JsonRpcClientError, types::ErrorObjectOwned};
    #[cfg(feature = "metrics")]
    use metrics_util::{
        MetricKind,
        debugging::{DebugValue, DebuggingRecorder},
    };
    use mockall::Sequence;

    use super::*;
    use crate::test_utils::{
        MockL1, MockL2, MockProofRequester, MockRollupClient, test_fixed_interval_resolver,
        test_l1_block_ref, test_l1_header, test_l2_block_ref, test_proof_request, test_sync_status,
    };

    const PROPOSER: Address = Address::repeat_byte(0x17);

    mockall::mock! {
        Factory {}

        #[async_trait]
        impl DisputeGameFactoryClient for Factory {
            async fn game_count(&self) -> Result<u64, ContractError>;
            async fn game_at_index(&self, index: u64) -> Result<GameAtIndex, ContractError>;
            async fn init_bonds(&self, game_type: u32) -> Result<U256, ContractError>;
            async fn game_impls(&self, game_type: u32) -> Result<Address, ContractError>;
            async fn games(
                &self,
                game_type: u32,
                root_claim: B256,
                extra_data: Bytes,
            ) -> Result<Address, ContractError>;
        }
    }

    mockall::mock! {
        Requester {}

        #[async_trait]
        impl ProofRequesterProvider for Requester {
            async fn prove_block_range(
                &self,
                request: ProveBlockRangeRequest,
            ) -> Result<ProveBlockRangeResponse, ProverServiceClientError>;
            async fn get_proof(
                &self,
                request: GetProofRequest,
            ) -> Result<GetProofResponse, ProverServiceClientError>;
            async fn delete_proof_request(
                &self,
                request: DeleteProofRequest,
            ) -> Result<(), ProverServiceClientError>;
            async fn delete_proofs_by_tee_signer(
                &self,
                request: DeleteProofsByTeeSignerRequest,
            ) -> Result<u64, ProverServiceClientError>;
            async fn delete_stale_tee_proofs(
                &self,
                request: DeleteStaleTeeProofsRequest,
            ) -> Result<u64, ProverServiceClientError>;
            async fn list_proofs(
                &self,
                request: ListProofsRequest,
            ) -> Result<ListProofsResponse, ProverServiceClientError>;
        }
    }

    fn rpc_error(code: i32, message: &str) -> ProverServiceClientError {
        JsonRpcClientError::Call(ErrorObjectOwned::owned(code, message, None::<()>)).into()
    }

    fn exhausted_error() -> ProverServiceClientError {
        rpc_error(
            ProverServiceClientError::ERROR_RESOURCE_EXHAUSTED,
            "proof request retry budget exhausted",
        )
    }

    fn confirmed_at(l2_block_number: u64, output_root: B256) -> RecoveredState {
        RecoveredState { parent_address: Address::ZERO, output_root, l2_block_number }
    }

    fn cursor() -> DispatcherCursor {
        DispatcherCursor::new(100, B256::repeat_byte(0x03))
    }

    fn dispatcher(requester: Arc<dyn ProofRequesterProvider>) -> ProofDispatcher {
        dispatcher_with_limit(requester, DriverConfig::DEFAULT_MAX_IN_FLIGHT_PROOFS)
    }

    fn dispatcher_with_limit(
        requester: Arc<dyn ProofRequesterProvider>,
        max_in_flight_proofs: NonZeroUsize,
    ) -> ProofDispatcher {
        let sync_status = test_sync_status(10_000, B256::ZERO);
        ProofDispatcher::new(
            requester,
            Arc::new(MockL1::new(sync_status.finalized_l1.number)),
            Arc::new(MockL2),
            Arc::new(MockRollupClient {
                sync_status,
                output_roots: Default::default(),
                max_safe_block: None,
            }),
            test_fixed_interval_resolver(100, 100),
            &DriverConfig {
                max_in_flight_proofs,
                proposer_address: PROPOSER,
                ..Default::default()
            },
        )
    }

    fn sync_status_with_finalized_head(finalized_l2_number: u64) -> SyncStatus {
        let mut sync_status = test_sync_status(finalized_l2_number, B256::repeat_byte(0x52));
        sync_status.finalized_l1 = test_l1_block_ref(10);
        sync_status.finalized_l1.hash = B256::repeat_byte(0xf1);
        sync_status.finalized_l2 = test_l2_block_ref(finalized_l2_number, B256::repeat_byte(0xf2));
        sync_status.finalized_l2.l1origin.number = sync_status.finalized_l1.number;
        sync_status
    }

    #[test]
    fn select_l1_head_selects_finalized_head_or_rejects_target() {
        let sync_status = sync_status_with_finalized_head(300);

        let finalized_l1 = ProofDispatcher::select_l1_head_for_target(200, &sync_status).unwrap();
        assert_eq!(finalized_l1.hash, B256::repeat_byte(0xf1));
        assert_eq!(finalized_l1.number, 10);

        let err = ProofDispatcher::select_l1_head_for_target(400, &sync_status).unwrap_err();
        assert!(err.to_string().contains("above rollup finalized head"));
    }

    #[test]
    fn select_l1_head_rejects_l2_origin_beyond_finalized_l1_head() {
        let mut sync_status = sync_status_with_finalized_head(300);
        sync_status.finalized_l2.l1origin.number = sync_status.finalized_l1.number + 1;

        let err = ProofDispatcher::select_l1_head_for_target(200, &sync_status)
            .expect_err("finalized L1 must cover finalized L2 origin");

        assert!(err.to_string().contains("below finalized L2 origin"));
    }

    #[tokio::test]
    async fn build_request_rejects_l1_rpc_header_mismatch() {
        let sync_status = sync_status_with_finalized_head(300);
        // Map the finalized L1 head hash to a header with a mismatched number to
        // force the RPC-header mismatch path.
        let headers = HashMap::from([(
            sync_status.finalized_l1.hash,
            test_l1_header(sync_status.finalized_l1.hash, sync_status.finalized_l1.number + 1),
        )]);
        let dispatcher = ProofDispatcher::new(
            Arc::new(MockProofRequester::default()),
            Arc::new(MockL1 {
                latest_block_number: sync_status.finalized_l1.number,
                headers_by_hash: headers,
            }),
            Arc::new(MockL2),
            Arc::new(MockRollupClient {
                sync_status: sync_status.clone(),
                output_roots: Default::default(),
                max_safe_block: None,
            }),
            test_fixed_interval_resolver(100, 100),
            &DriverConfig { proposer_address: Address::repeat_byte(0x04), ..Default::default() },
        );
        let current = DispatcherCursor::new(100, B256::repeat_byte(0x03));

        let err = dispatcher
            .build_request(
                200,
                &current,
                B256::repeat_byte(0xaa),
                Intervals {
                    block_interval: NonZeroU64::new(100).unwrap(),
                    intermediate_block_interval: NonZeroU64::new(100).unwrap(),
                },
                &sync_status,
            )
            .await
            .expect_err("L1 RPC header must match rollup-selected L1 head");

        assert!(err.to_string().contains("does not match L1 RPC header"));
    }

    #[tokio::test]
    async fn dispatch_request_rejects_mismatched_session_id() {
        let requester =
            Arc::new(MockProofRequester { return_wrong_session_id: true, ..Default::default() });
        let dispatcher = dispatcher(requester);

        let request = ProofRequest {
            claimed_l2_output_root: B256::repeat_byte(0xaa),
            ..test_proof_request()
        };
        let error = dispatcher.dispatch_request(request).await.expect_err("dispatch should fail");

        let ProposerError::Prover(message) = error else {
            panic!("expected mismatched session id to fail dispatch")
        };
        assert!(message.contains("mismatched session_id"));
    }

    #[tokio::test]
    async fn dispatch_request_accepts_existing_l1_head_conflict() {
        let requester =
            Arc::new(MockProofRequester { reject_l1_head_conflict: true, ..Default::default() });
        let dispatcher = dispatcher(requester);

        let request = ProofRequest {
            claimed_l2_output_root: B256::repeat_byte(0xaa),
            ..test_proof_request()
        };
        dispatcher.dispatch_request(request).await.expect("dispatch should accept");
    }

    #[tokio::test]
    async fn tick_dispatches_all_targets_up_to_finalized_head() {
        let requester = Arc::new(MockProofRequester::default());
        let dispatcher = dispatcher(Arc::<MockProofRequester>::clone(&requester));
        let mut current = cursor();
        let confirmed = confirmed_at(100, current.output_root());

        let dispatched_through = AtomicU64::new(0);
        dispatcher
            .tick(&mut current, &confirmed, &test_sync_status(400, B256::ZERO), &dispatched_through)
            .await;

        assert_eq!(requester.requests.lock().unwrap().len(), 3);
        assert_eq!(current.l2_block_number(), 400);
        assert_eq!(current.in_flight(), 3);
        assert_eq!(dispatched_through.load(Ordering::Acquire), 400);
    }

    #[tokio::test]
    async fn tick_requeues_multiple_exhausted_targets_without_waiting_for_collector() {
        let mut requester = MockRequester::new();
        let mut sequence = Sequence::new();
        let mut expected_parent = cursor().output_root;

        for target in [200, 300, 400] {
            let root = B256::repeat_byte(target as u8);
            let session_id = ProposerProofAdapter::tee_session_id(&TeeSessionKey {
                agreed_l2_output_root: expected_parent,
                claimed_l2_output_root: root,
                proposer: PROPOSER,
                intermediate_block_interval: NonZeroU64::new(100).unwrap(),
            });
            for attempt in 0..2 {
                let expected_session_id = session_id.clone();
                requester
                    .expect_prove_block_range()
                    .withf(move |request| {
                        let ProofRequestKind::Tee(tee) = &request.proof.request else {
                            return false;
                        };
                        request.proof.session_id == expected_session_id
                            && tee.proof.proposer == PROPOSER
                            && tee.proof.claimed_l2_block_number == target
                            && tee.proof.agreed_l2_output_root == expected_parent
                            && tee.proof.l1_head_number == 1000
                            && request.retry_failed
                    })
                    .times(1)
                    .in_sequence(&mut sequence)
                    .returning(move |request| {
                        if attempt == 0 {
                            Err(exhausted_error())
                        } else {
                            Ok(ProveBlockRangeResponse { session_id: request.proof.session_id })
                        }
                    });
                if attempt == 0 {
                    let expected_session_id = session_id.clone();
                    let expected_generation = 42 + target;
                    requester
                        .expect_get_proof()
                        .withf(move |request| request.session_id == expected_session_id)
                        .times(1)
                        .in_sequence(&mut sequence)
                        .returning(move |_| {
                            Ok(GetProofResponse {
                                status: ProofStatus::Failed,
                                error_message: Some(
                                    "Worker claim expired after exhausting 5 attempts".into(),
                                ),
                                result: None,
                                generation: Some(expected_generation),
                            })
                        });
                    let expected_delete = DeleteProofRequest {
                        session_id: session_id.clone(),
                        expected_status: Some(ProofStatus::Failed),
                        expected_generation: Some(expected_generation),
                    };
                    requester
                        .expect_delete_proof_request()
                        .withf(move |request| *request == expected_delete)
                        .times(1)
                        .in_sequence(&mut sequence)
                        .returning(|_| Ok(()));
                }
            }
            expected_parent = root;
        }

        let mut current = cursor();
        let confirmed = confirmed_at(100, current.output_root());
        let dispatched_through = AtomicU64::new(0);
        dispatcher(Arc::new(requester))
            .tick(&mut current, &confirmed, &test_sync_status(400, B256::ZERO), &dispatched_through)
            .await;

        assert_eq!(current.l2_block_number(), 400);
        assert_eq!(current.output_root(), expected_parent);
    }

    #[tokio::test]
    async fn tick_preserves_sessions_already_recovered_by_another_caller() {
        for status in [ProofStatus::Queued, ProofStatus::Running, ProofStatus::Succeeded] {
            let mut requester = MockRequester::new();
            requester.expect_prove_block_range().times(1).returning(|_| Err(exhausted_error()));
            requester.expect_get_proof().times(1).returning(move |_| {
                Ok(GetProofResponse { status, error_message: None, result: None, generation: None })
            });
            requester.expect_delete_proof_request().never();

            let mut current = cursor();
            let confirmed = confirmed_at(100, current.output_root());
            let dispatched_through = AtomicU64::new(0);
            dispatcher(Arc::new(requester))
                .tick(
                    &mut current,
                    &confirmed,
                    &test_sync_status(200, B256::ZERO),
                    &dispatched_through,
                )
                .await;
            assert_eq!(current.l2_block_number(), 200);
        }
    }

    #[tokio::test]
    async fn tick_does_not_reset_cancelled_sessions_or_other_rpc_failures() {
        for code in [
            ProverServiceClientError::ERROR_RESOURCE_EXHAUSTED,
            ProverServiceClientError::ERROR_FAILED_PRECONDITION,
            ProverServiceClientError::ERROR_UNAVAILABLE,
        ] {
            let mut requester = MockRequester::new();
            requester
                .expect_prove_block_range()
                .times(1)
                .returning(move |_| Err(rpc_error(code, "rejected")));
            if code == ProverServiceClientError::ERROR_RESOURCE_EXHAUSTED {
                requester.expect_get_proof().times(1).returning(|_| {
                    Ok(GetProofResponse {
                        status: ProofStatus::Failed,
                        error_message: Some(PROOF_REQUEST_CANCELLED_MESSAGE.into()),
                        result: None,
                        generation: None,
                    })
                });
            } else {
                requester.expect_get_proof().never();
            }
            requester.expect_delete_proof_request().never();

            let mut current = cursor();
            let confirmed = confirmed_at(100, current.output_root());
            let dispatched_through = AtomicU64::new(0);
            dispatcher(Arc::new(requester))
                .tick(
                    &mut current,
                    &confirmed,
                    &test_sync_status(200, B256::ZERO),
                    &dispatched_through,
                )
                .await;
            assert_eq!(current.l2_block_number(), 100);
        }
    }

    #[tokio::test]
    async fn tick_stays_at_current_cursor_when_inspection_or_deletion_fails() {
        for reject_inspection in [true, false] {
            let mut requester = MockRequester::new();
            requester.expect_prove_block_range().times(1).returning(|_| Err(exhausted_error()));
            requester.expect_get_proof().times(1).returning(move |_| {
                if reject_inspection {
                    Err(ProverServiceClientError::from(JsonRpcClientError::RequestTimeout))
                } else {
                    Ok(GetProofResponse {
                        status: ProofStatus::Failed,
                        error_message: None,
                        result: None,
                        generation: None,
                    })
                }
            });
            if reject_inspection {
                requester.expect_delete_proof_request().never();
            } else {
                requester.expect_delete_proof_request().times(1).returning(|_| {
                    Err(ProverServiceClientError::from(JsonRpcClientError::RequestTimeout))
                });
            }

            let mut current = cursor();
            let confirmed = confirmed_at(100, current.output_root());
            let dispatched_through = AtomicU64::new(0);
            dispatcher(Arc::new(requester))
                .tick(
                    &mut current,
                    &confirmed,
                    &test_sync_status(200, B256::ZERO),
                    &dispatched_through,
                )
                .await;
            assert_eq!(current.l2_block_number(), 100);
        }
    }

    #[tokio::test]
    async fn tick_retries_once_if_collector_already_deleted_exhausted_session() {
        let mut requester = MockRequester::new();
        let mut sequence = Sequence::new();
        requester
            .expect_prove_block_range()
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|_| Err(exhausted_error()));
        requester.expect_get_proof().times(1).in_sequence(&mut sequence).returning(|_| {
            Err(rpc_error(
                ProverServiceClientError::ERROR_NOT_FOUND,
                PROOF_REQUEST_NOT_FOUND_MESSAGE,
            ))
        });
        requester.expect_delete_proof_request().never();
        requester.expect_prove_block_range().times(1).in_sequence(&mut sequence).returning(
            |request| Ok(ProveBlockRangeResponse { session_id: request.proof.session_id }),
        );

        let mut current = cursor();
        let confirmed = confirmed_at(100, current.output_root());
        let dispatched_through = AtomicU64::new(0);
        dispatcher(Arc::new(requester))
            .tick(&mut current, &confirmed, &test_sync_status(200, B256::ZERO), &dispatched_through)
            .await;
        assert_eq!(current.l2_block_number(), 200);
    }

    #[tokio::test]
    async fn tick_limits_exhausted_session_recovery_to_one_reset_per_dispatch() {
        let mut requester = MockRequester::new();
        requester.expect_prove_block_range().times(2).returning(|_| Err(exhausted_error()));
        requester.expect_get_proof().times(1).returning(|_| {
            Ok(GetProofResponse {
                status: ProofStatus::Failed,
                error_message: None,
                result: None,
                generation: None,
            })
        });
        requester.expect_delete_proof_request().times(1).returning(|_| Ok(()));

        let mut current = cursor();
        let confirmed = confirmed_at(100, current.output_root());
        let dispatched_through = AtomicU64::new(0);
        dispatcher(Arc::new(requester))
            .tick(&mut current, &confirmed, &test_sync_status(200, B256::ZERO), &dispatched_through)
            .await;
        assert_eq!(current.l2_block_number(), 100);
    }

    #[tokio::test]
    async fn tick_advances_dispatched_through_monotonically_on_mid_tick_failure() {
        let mut requester = MockRequester::new();
        let mut sequence = Sequence::new();
        requester.expect_prove_block_range().times(1).in_sequence(&mut sequence).returning(
            |request| Ok(ProveBlockRangeResponse { session_id: request.proof.session_id }),
        );
        requester.expect_prove_block_range().times(1).in_sequence(&mut sequence).returning(|_| {
            Err(ProverServiceClientError::Timeout("simulated mid-tick failure".into()))
        });

        let mut current = cursor();
        let confirmed = confirmed_at(100, current.output_root());
        let dispatched_through = AtomicU64::new(0);
        dispatcher(Arc::new(requester))
            .tick(&mut current, &confirmed, &test_sync_status(400, B256::ZERO), &dispatched_through)
            .await;

        assert_eq!(current.l2_block_number(), 200);
        assert_eq!(dispatched_through.load(Ordering::Acquire), 200);

        // A pre-existing higher watermark must never be overwritten backwards.
        let mut earlier = cursor();
        let mut failing_requester = MockRequester::new();
        failing_requester
            .expect_prove_block_range()
            .times(1)
            .returning(|_| Err(ProverServiceClientError::Timeout("simulated failure".into())));
        dispatched_through.store(500, Ordering::Release);
        dispatcher(Arc::new(failing_requester))
            .tick(&mut earlier, &confirmed, &test_sync_status(400, B256::ZERO), &dispatched_through)
            .await;
        assert_eq!(dispatched_through.load(Ordering::Acquire), 500);
    }

    #[tokio::test]
    async fn tick_stops_at_max_in_flight_proofs_and_resumes_when_confirmed_advances() {
        let requester = Arc::new(MockProofRequester::default());
        let dispatcher = dispatcher_with_limit(
            Arc::<MockProofRequester>::clone(&requester),
            NonZeroUsize::new(2).unwrap(),
        );
        let mut current = cursor();
        let sync_status = test_sync_status(600, B256::ZERO);
        let dispatched_through = AtomicU64::new(0);

        // First tick dispatches at most max_in_flight_proofs (200 and 300).
        let confirmed_100 = confirmed_at(100, current.output_root());
        dispatcher.tick(&mut current, &confirmed_100, &sync_status, &dispatched_through).await;
        assert_eq!(requester.requests.lock().unwrap().len(), 2);
        assert_eq!(current.l2_block_number(), 300);
        assert_eq!(current.in_flight(), 2);
        assert_eq!(dispatched_through.load(Ordering::Acquire), 300);

        // Next tick with unchanged confirmed tip dispatches nothing.
        dispatcher.tick(&mut current, &confirmed_100, &sync_status, &dispatched_through).await;
        assert_eq!(requester.requests.lock().unwrap().len(), 2);
        assert_eq!(current.l2_block_number(), 300);
        assert_eq!(current.in_flight(), 2);

        // Confirming block 200 frees one slot and dispatches block 400.
        let confirmed_200 = confirmed_at(200, B256::repeat_byte(200));
        dispatcher.tick(&mut current, &confirmed_200, &sync_status, &dispatched_through).await;
        assert_eq!(requester.requests.lock().unwrap().len(), 3);
        assert_eq!(current.l2_block_number(), 400);
        assert_eq!(current.in_flight(), 2);
        assert_eq!(dispatched_through.load(Ordering::Acquire), 400);

        // Confirming through block 400 frees both slots and dispatches 500 and 600.
        let confirmed_400 = confirmed_at(400, B256::repeat_byte(0x04));
        dispatcher.tick(&mut current, &confirmed_400, &sync_status, &dispatched_through).await;
        assert_eq!(requester.requests.lock().unwrap().len(), 5);
        assert_eq!(current.l2_block_number(), 600);
        assert_eq!(current.in_flight(), 2);
        assert_eq!(dispatched_through.load(Ordering::Acquire), 600);
    }

    #[tokio::test]
    async fn tick_respects_max_in_flight_proofs_of_one() {
        let requester = Arc::new(MockProofRequester::default());
        let dispatcher = dispatcher_with_limit(
            Arc::<MockProofRequester>::clone(&requester),
            NonZeroUsize::new(1).unwrap(),
        );
        let mut current = cursor();
        let sync_status = test_sync_status(400, B256::ZERO);
        let dispatched_through = AtomicU64::new(0);

        let confirmed_100 = confirmed_at(100, current.output_root());
        dispatcher.tick(&mut current, &confirmed_100, &sync_status, &dispatched_through).await;
        assert_eq!(requester.requests.lock().unwrap().len(), 1);
        assert_eq!(current.l2_block_number(), 200);
        assert_eq!(current.in_flight(), 1);

        dispatcher.tick(&mut current, &confirmed_100, &sync_status, &dispatched_through).await;
        assert_eq!(requester.requests.lock().unwrap().len(), 1);
        assert_eq!(current.l2_block_number(), 200);

        let confirmed_200 = confirmed_at(200, B256::repeat_byte(200));
        dispatcher.tick(&mut current, &confirmed_200, &sync_status, &dispatched_through).await;
        assert_eq!(requester.requests.lock().unwrap().len(), 2);
        assert_eq!(current.l2_block_number(), 300);
        assert_eq!(current.in_flight(), 1);
    }

    #[tokio::test]
    async fn tick_fast_forwards_past_confirmed_tip_without_redispatching() {
        let requester = Arc::new(MockProofRequester::default());
        let dispatcher = dispatcher_with_limit(
            Arc::<MockProofRequester>::clone(&requester),
            NonZeroUsize::new(1).unwrap(),
        );
        let mut current = cursor();
        let dispatched_through = AtomicU64::new(0);

        // Collector or onchain recovery is already at block 300 while the dispatcher cursor is
        // still at 100. The dispatcher must fast-forward directly to 300 and only dispatch 400
        // (using confirmed's output root) rather than re-dispatching 200 and 300.
        let jumped_root = B256::repeat_byte(0xee);
        let confirmed_300 = confirmed_at(300, jumped_root);
        dispatcher
            .tick(
                &mut current,
                &confirmed_300,
                &test_sync_status(500, B256::ZERO),
                &dispatched_through,
            )
            .await;

        let requests = requester.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let dispatched = requests.values().next().unwrap();
        let base_prover_service_protocol::ProofRequestKind::Tee(tee) = &dispatched.proof.request
        else {
            panic!("expected TEE proof request");
        };
        assert_eq!(tee.proof.agreed_l2_output_root, jumped_root);
        assert_eq!(tee.proof.claimed_l2_block_number, 400);
        assert_eq!(current.l2_block_number(), 400);
        assert_eq!(current.in_flight(), 1);
        assert_eq!(dispatched_through.load(Ordering::Acquire), 400);
    }

    #[tokio::test]
    async fn tick_tracks_in_flight_accurately_across_interval_cadence_change() {
        let requester = Arc::new(MockProofRequester::default());
        let sync_status = test_sync_status(500, B256::ZERO);
        let mut verifier = base_proof_contracts::MockAggregateVerifierClient::new();
        // Simulate a Denim-style cadence change at block 300: 100-block intervals below 300,
        // 25-block intervals from 300 onward.
        verifier.expect_read_intervals_for_starting_block().returning(|_, start| {
            let interval = if start < 300 { 100 } else { 25 };
            Ok((interval, interval))
        });
        let factory: Arc<dyn base_proof_contracts::DisputeGameFactoryClient> =
            Arc::new(crate::test_utils::MockDisputeGameFactory::default());
        let intervals = Arc::new(IntervalResolver::new(Arc::new(verifier), factory, 0));
        let dispatcher = ProofDispatcher::new(
            Arc::<MockProofRequester>::clone(&requester),
            Arc::new(MockL1::new(sync_status.finalized_l1.number)),
            Arc::new(MockL2),
            Arc::new(MockRollupClient {
                sync_status: sync_status.clone(),
                output_roots: Default::default(),
                max_safe_block: None,
            }),
            intervals,
            &DriverConfig {
                max_in_flight_proofs: NonZeroUsize::new(3).unwrap(),
                ..Default::default()
            },
        );

        let mut current = cursor();
        let dispatched_through = AtomicU64::new(0);

        // Dispatches 200 (100), 300 (100), and 325 (25), then stops at 3 in flight.
        let confirmed_100 = confirmed_at(100, current.output_root());
        dispatcher.tick(&mut current, &confirmed_100, &sync_status, &dispatched_through).await;
        assert_eq!(requester.requests.lock().unwrap().len(), 3);
        assert_eq!(current.l2_block_number(), 325);
        assert_eq!(current.in_flight(), 3);

        // Confirming 200 frees 1 slot -> dispatches 350 (25), staying at 3 in flight.
        let confirmed_200 = confirmed_at(200, B256::repeat_byte(200));
        dispatcher.tick(&mut current, &confirmed_200, &sync_status, &dispatched_through).await;
        assert_eq!(requester.requests.lock().unwrap().len(), 4);
        assert_eq!(current.l2_block_number(), 350);
        assert_eq!(current.in_flight(), 3);

        // Confirming 325 prunes both 300 and 325 -> frees 2 slots -> dispatches 375 and 400.
        let confirmed_325 = confirmed_at(325, B256::repeat_byte(0x05));
        dispatcher.tick(&mut current, &confirmed_325, &sync_status, &dispatched_through).await;
        assert_eq!(requester.requests.lock().unwrap().len(), 6);
        assert_eq!(current.l2_block_number(), 400);
        assert_eq!(current.in_flight(), 3);
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn tick_records_in_flight_proofs_gauge() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let requester = Arc::new(MockProofRequester::default());
        let dispatcher = dispatcher_with_limit(
            Arc::<MockProofRequester>::clone(&requester),
            NonZeroUsize::new(2).unwrap(),
        );
        let mut current = cursor();
        let sync_status = test_sync_status(400, B256::ZERO);
        let dispatched_through = AtomicU64::new(0);
        let confirmed_100 = confirmed_at(100, current.output_root());
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();

        ::metrics::with_local_recorder(&recorder, || {
            rt.block_on(dispatcher.tick(
                &mut current,
                &confirmed_100,
                &sync_status,
                &dispatched_through,
            ));
        });

        let snapshot = snapshotter.snapshot().into_vec();
        assert!(snapshot.iter().any(|(ck, _, _, value)| {
            ck.kind() == MetricKind::Gauge
                && ck.key().name() == "base_proposer.in_flight_proofs"
                && matches!(value, DebugValue::Gauge(v) if (v.into_inner() - 2.0).abs() < f64::EPSILON)
        }));

        let confirmed_300 = confirmed_at(300, B256::repeat_byte(0x03));
        let settled_sync_status = test_sync_status(300, B256::ZERO);
        ::metrics::with_local_recorder(&recorder, || {
            rt.block_on(dispatcher.tick(
                &mut current,
                &confirmed_300,
                &settled_sync_status,
                &dispatched_through,
            ));
        });

        let snapshot = snapshotter.snapshot().into_vec();
        assert!(snapshot.iter().any(|(ck, _, _, value)| {
            ck.kind() == MetricKind::Gauge
                && ck.key().name() == "base_proposer.in_flight_proofs"
                && matches!(value, DebugValue::Gauge(v) if v.into_inner().abs() < f64::EPSILON)
        }));
    }

    #[tokio::test]
    async fn tick_replans_when_saturated_and_interval_grows_past_dispatched_window() {
        let requester = Arc::new(MockProofRequester::default());
        let sync_status = test_sync_status(1000, B256::ZERO);
        let impl_v1 = Address::repeat_byte(0xA1);
        let impl_v2 = Address::repeat_byte(0xA2);
        let upgraded = Arc::new(AtomicBool::new(false));
        let upgraded_reader = Arc::clone(&upgraded);
        let mut factory = MockFactory::new();
        factory.expect_game_impls().returning(move |_| {
            Ok(if upgraded_reader.load(Ordering::Acquire) { impl_v2 } else { impl_v1 })
        });
        let mut verifier = base_proof_contracts::MockAggregateVerifierClient::new();
        verifier.expect_read_intervals_for_starting_block().returning(move |addr, _| {
            let current = if addr == impl_v2 { 400 } else { 100 };
            Ok((current, current))
        });
        let intervals = Arc::new(IntervalResolver::with_impl_cache_ttl(
            Arc::new(verifier),
            Arc::new(factory),
            0,
            Duration::ZERO,
        ));
        let dispatcher = ProofDispatcher::new(
            Arc::<MockProofRequester>::clone(&requester),
            Arc::new(MockL1::new(sync_status.finalized_l1.number)),
            Arc::new(MockL2),
            Arc::new(MockRollupClient {
                sync_status: sync_status.clone(),
                output_roots: Default::default(),
                max_safe_block: None,
            }),
            intervals,
            &DriverConfig {
                max_in_flight_proofs: NonZeroUsize::new(2).unwrap(),
                ..Default::default()
            },
        );

        let mut current = cursor();
        let confirmed_100 = confirmed_at(100, current.output_root());
        let dispatched_through = AtomicU64::new(0);

        // First tick fills the 2-slot window with 200 and 300.
        dispatcher.tick(&mut current, &confirmed_100, &sync_status, &dispatched_through).await;
        assert_eq!(current.l2_block_number(), 300);
        assert_eq!(current.in_flight(), 2);
        assert_eq!(dispatched_through.load(Ordering::Acquire), 300);

        // A live gameImpls upgrade grows the interval to 400 (> 2 * 100), so the collector's next
        // target (500) lands above dispatched_through (300). The saturated dispatcher must replan
        // from confirmed (100) and dispatch 500 and 900.
        upgraded.store(true, Ordering::Release);
        dispatcher.tick(&mut current, &confirmed_100, &sync_status, &dispatched_through).await;
        assert_eq!(current.l2_block_number(), 900);
        assert_eq!(current.in_flight(), 2);
        assert_eq!(dispatched_through.load(Ordering::Acquire), 900);

        let mut claimed_blocks: Vec<(B256, u64)> = requester
            .requests
            .lock()
            .unwrap()
            .values()
            .map(|req| match &req.proof.request {
                base_prover_service_protocol::ProofRequestKind::Tee(tee) => {
                    (tee.proof.agreed_l2_output_root, tee.proof.claimed_l2_block_number)
                }
                _ => panic!("expected TEE proof request"),
            })
            .collect();
        claimed_blocks.sort_by_key(|&(_, block)| block);
        assert!(claimed_blocks.contains(&(confirmed_100.output_root, 500)));
        assert!(claimed_blocks.iter().any(|&(_, block)| block == 900));
    }

    #[tokio::test]
    async fn tick_keeps_cap_when_saturated_interval_recheck_fails() {
        let requester = Arc::new(MockProofRequester::default());
        let sync_status = test_sync_status(1000, B256::ZERO);
        let fail_intervals = Arc::new(AtomicBool::new(false));
        let fail_reader = Arc::clone(&fail_intervals);
        let failed_rechecks = Arc::new(AtomicU64::new(0));
        let failed_rechecks_writer = Arc::clone(&failed_rechecks);
        let mut factory = MockFactory::new();
        factory.expect_game_impls().returning(move |_| {
            if fail_reader.load(Ordering::Acquire) {
                failed_rechecks_writer.fetch_add(1, Ordering::Release);
                return Err(ContractError::Validation("simulated interval RPC failure".into()));
            }
            Ok(crate::test_utils::TEST_IMPL_ADDRESS)
        });
        let mut verifier = base_proof_contracts::MockAggregateVerifierClient::new();
        verifier.expect_read_intervals_for_starting_block().returning(|_, _| Ok((100, 100)));
        let intervals = Arc::new(IntervalResolver::with_impl_cache_ttl(
            Arc::new(verifier),
            Arc::new(factory),
            0,
            Duration::ZERO,
        ));
        let dispatcher = ProofDispatcher::new(
            Arc::<MockProofRequester>::clone(&requester),
            Arc::new(MockL1::new(sync_status.finalized_l1.number)),
            Arc::new(MockL2),
            Arc::new(MockRollupClient {
                sync_status: sync_status.clone(),
                output_roots: Default::default(),
                max_safe_block: None,
            }),
            intervals,
            &DriverConfig {
                max_in_flight_proofs: NonZeroUsize::new(2).unwrap(),
                ..Default::default()
            },
        );

        let mut current = cursor();
        let confirmed_100 = confirmed_at(100, current.output_root());
        let dispatched_through = AtomicU64::new(0);

        dispatcher.tick(&mut current, &confirmed_100, &sync_status, &dispatched_through).await;
        assert_eq!(requester.requests.lock().unwrap().len(), 2);

        // An interval lookup failure while saturated must keep the cursor capped instead of
        // resetting and dispatching additional proofs.
        fail_intervals.store(true, Ordering::Release);
        dispatcher.tick(&mut current, &confirmed_100, &sync_status, &dispatched_through).await;
        assert_eq!(failed_rechecks.load(Ordering::Acquire), 1);
        assert_eq!(requester.requests.lock().unwrap().len(), 2);
        assert_eq!(current.l2_block_number(), 300);
        assert_eq!(current.in_flight(), 2);
        assert_eq!(dispatched_through.load(Ordering::Acquire), 300);
    }

    #[tokio::test]
    async fn tick_treats_stale_delete_failed_precondition_as_concurrent_recovery_and_continues() {
        let mut requester = MockRequester::new();
        let mut sequence = Sequence::new();
        let first_root = B256::repeat_byte(200);
        let first_session_id = ProposerProofAdapter::tee_session_id(&TeeSessionKey {
            agreed_l2_output_root: cursor().output_root(),
            claimed_l2_output_root: first_root,
            proposer: PROPOSER,
            intermediate_block_interval: NonZeroU64::new(100).unwrap(),
        });
        let second_root = B256::repeat_byte(44); // 300 as u8 == 44
        let second_session_id = ProposerProofAdapter::tee_session_id(&TeeSessionKey {
            agreed_l2_output_root: first_root,
            claimed_l2_output_root: second_root,
            proposer: PROPOSER,
            intermediate_block_interval: NonZeroU64::new(100).unwrap(),
        });

        let first_session_for_prove = first_session_id.clone();
        requester
            .expect_prove_block_range()
            .withf(move |request| request.proof.session_id == first_session_for_prove)
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|_| Err(exhausted_error()));
        let first_session_for_get = first_session_id.clone();
        requester
            .expect_get_proof()
            .withf(move |request| request.session_id == first_session_for_get)
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|_| {
                Ok(GetProofResponse {
                    status: ProofStatus::Failed,
                    error_message: Some("worker lease expired".into()),
                    result: None,
                    generation: Some(42),
                })
            });
        let expected_delete = DeleteProofRequest {
            session_id: first_session_id,
            expected_status: Some(ProofStatus::Failed),
            expected_generation: Some(42),
        };
        requester
            .expect_delete_proof_request()
            .withf(move |request| *request == expected_delete)
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|_| {
                Err(rpc_error(
                    ProverServiceClientError::ERROR_FAILED_PRECONDITION,
                    "proof request no longer matches expected state",
                ))
            });
        requester
            .expect_prove_block_range()
            .withf(move |request| request.proof.session_id == second_session_id)
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|request| {
                Ok(ProveBlockRangeResponse { session_id: request.proof.session_id })
            });

        let mut current = cursor();
        let confirmed = confirmed_at(100, current.output_root());
        let dispatched_through = AtomicU64::new(0);
        dispatcher(Arc::new(requester))
            .tick(&mut current, &confirmed, &test_sync_status(300, B256::ZERO), &dispatched_through)
            .await;

        assert_eq!(current.l2_block_number(), 300);
        assert_eq!(current.output_root(), second_root);
    }
}
