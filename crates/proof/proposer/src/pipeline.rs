//! Proving pipeline for the proposer.

use std::{
    panic::AssertUnwindSafe,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use base_proof_rpc::RollupProvider;
use futures::FutureExt;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::{
    Metrics,
    driver::{DriverConfig, RecoveredState},
    proof_collector::ProofCollector,
    proof_dispatcher::ProofDispatcher,
    proof_recovery::{ProofRecovery, ProofRecoveryCache},
};

/// The proving pipeline.
///
/// Runs concurrent dispatcher and collector tasks per [`Self::run`] session.
/// The collector chains ready proofs internally and restarts both tasks only
/// when it needs fresh onchain state.
pub struct ProvingPipeline<R>
where
    R: RollupProvider + 'static,
{
    config: DriverConfig,
    proof_dispatcher: ProofDispatcher,
    proof_recovery: Arc<ProofRecovery>,
    proof_collector: ProofCollector<R>,
}

impl<R> std::fmt::Debug for ProvingPipeline<R>
where
    R: RollupProvider + 'static,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProvingPipeline").field("config", &self.config).finish_non_exhaustive()
    }
}

impl<R> ProvingPipeline<R>
where
    R: RollupProvider + 'static,
{
    /// Creates a new proving pipeline.
    pub const fn new(
        config: DriverConfig,
        proof_dispatcher: ProofDispatcher,
        proof_recovery: Arc<ProofRecovery>,
        proof_collector: ProofCollector<R>,
    ) -> Self {
        Self { config, proof_dispatcher, proof_recovery, proof_collector }
    }

    /// Runs the proving pipeline until cancelled.
    ///
    /// Each session starts a dispatcher task and a collector task. The
    /// dispatcher can run ahead up to the finalized head, while the collector
    /// submits ready proofs in order from an internal cursor. Outcomes that
    /// cannot safely advance that cursor restart both tasks from a fresh
    /// recovery walk.
    pub async fn run(&self, cancel: CancellationToken) {
        info!(
            poll_interval_secs = self.config.poll_interval.as_secs(),
            submit_timeout_secs = ?self.config.submit_timeout.map(|timeout| timeout.as_secs()),
            "Starting proving pipeline"
        );

        loop {
            let dispatched_through = Arc::new(AtomicU64::new(0));

            // dispatcher_loop intentionally does not return; this branch keeps it
            // polled while collector_loop remains the session restart signal.
            // Dropping either loop mid-tick is safe: the next recovery walk
            // rediscovers any already-broadcast L1 transaction from onchain state.
            let session = async {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => false,
                    () = self.dispatcher_loop(Arc::clone(&dispatched_through)) => true,
                    () = self.collector_loop(&cancel, Arc::clone(&dispatched_through)) => true,
                }
            };
            // Unwind safety: this assertion is scoped to one pipeline session. Session progress
            // lives in the loop-local caches/cursors above and is discarded on panic; `self` only
            // carries shared clients and static config that are reused after a fresh recovery walk.
            let restart = AssertUnwindSafe(session).catch_unwind().await.unwrap_or_else(|panic| {
                let panic = panic
                    .downcast_ref::<&'static str>()
                    .copied()
                    .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
                    .unwrap_or("unknown panic payload");
                warn!(panic = %panic, "Pipeline loop panicked, restarting session");
                true
            });

            if !restart {
                break;
            }

            info!("Restarting proving pipeline session");
        }

        info!("Proving pipeline stopped");
    }

    async fn dispatcher_loop(&self, dispatched_through: Arc<AtomicU64>) {
        let mut cache: Option<ProofRecoveryCache> = None;
        let mut cursor_source: Option<RecoveredState> = None;
        let mut cursor: Option<RecoveredState> = None;

        loop {
            {
                let _tick_timer = base_metrics::timed!(Metrics::tick_duration_seconds());

                if let Some((recovered, finalized_head)) =
                    self.proof_recovery.try_recover_and_plan(&mut cache).await
                {
                    Metrics::safe_head().set(finalized_head as f64);
                    Metrics::finalized_head().set(finalized_head as f64);
                    Metrics::last_proposed_block().set(recovered.l2_block_number as f64);

                    // Dispatch failures retry from the in-memory cursor. A fresh recovery walk is
                    // only needed when onchain state changes; try_recover_and_plan returns that as
                    // a different recovered state, which resets the cursor here.
                    if cursor_source != Some(recovered) || cursor.is_none() {
                        cursor_source = Some(recovered);
                        cursor = Some(recovered);
                    }

                    let current = cursor
                        .as_mut()
                        .expect("dispatcher cursor initialized from recovered state");
                    self.proof_dispatcher.tick(current, finalized_head).await;

                    dispatched_through.store(current.l2_block_number, Ordering::Relaxed);
                }
            }

            tokio::time::sleep(self.config.poll_interval).await;
        }
    }

    async fn collector_loop(&self, cancel: &CancellationToken, dispatched_through: Arc<AtomicU64>) {
        let mut cache: Option<ProofRecoveryCache> = None;
        let mut cursor_source: Option<RecoveredState> = None;
        let mut cursor: Option<RecoveredState> = None;

        loop {
            let restart = {
                let _tick_timer = base_metrics::timed!(Metrics::collector_tick_duration_seconds());

                if let Some((recovered, finalized_head)) =
                    self.proof_recovery.try_recover_and_plan(&mut cache).await
                {
                    Metrics::safe_head().set(finalized_head as f64);
                    Metrics::finalized_head().set(finalized_head as f64);
                    Metrics::last_proposed_block().set(recovered.l2_block_number as f64);

                    if cursor_source != Some(recovered) || cursor.is_none() {
                        cursor_source = Some(recovered);
                        cursor = Some(recovered);
                    }

                    let current =
                        cursor.as_mut().expect("collector cursor initialized from recovered state");
                    self.proof_collector
                        .tick(
                            current,
                            finalized_head,
                            dispatched_through.load(Ordering::Relaxed),
                            cancel,
                        )
                        .await
                } else {
                    false
                }
            };

            if restart {
                break;
            }

            tokio::time::sleep(self.config.poll_interval).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use alloy_primitives::{Address, B256, Bytes, U256};
    use async_trait::async_trait;
    use base_proof_contracts::{
        AnchorStateRegistryClient, ContractError, DisputeGameFactoryClient, GameAtIndex,
        game_lookup_key,
    };
    use base_proof_primitives::Proposal;
    use base_proof_submission::ProofSubmissionError;
    use base_prover_service_client::{ProofRequesterProvider, ProverServiceClientError};
    use base_prover_service_protocol::{
        DeleteProofRequest, DeleteProofsByTeeSignerRequest, DeleteStaleTeeProofsRequest,
        GetProofRequest, GetProofResponse, ListProofsRequest, ListProofsResponse,
        ProveBlockRangeRequest, ProveBlockRangeResponse,
    };
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{
        OutputProposer, ProofRecoveryConfig, ProofSubmitter, ProposerError,
        test_utils::{
            MockAggregateVerifier, MockAnchorStateRegistry, MockDisputeGameFactory, MockL1, MockL2,
            MockOutputProposer, MockProofRequester, MockRollupClient, test_anchor_root,
            test_fixed_interval_resolver, test_l1_block_ref, test_sync_status,
        },
    };

    #[derive(Debug, Default)]
    struct RejectingProofRequester {
        prove_count: AtomicUsize,
        panic_on_first_prove: bool,
    }

    #[async_trait]
    impl ProofRequesterProvider for RejectingProofRequester {
        async fn prove_block_range(
            &self,
            _request: ProveBlockRangeRequest,
        ) -> Result<ProveBlockRangeResponse, ProverServiceClientError> {
            let prove_count = self.prove_count.fetch_add(1, Ordering::SeqCst);
            if self.panic_on_first_prove && prove_count == 0 {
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

        async fn delete_stale_tee_proofs(
            &self,
            _request: DeleteStaleTeeProofsRequest,
        ) -> Result<u64, ProverServiceClientError> {
            unimplemented!("pipeline tests do not delete stale proofs")
        }

        async fn list_proofs(
            &self,
            _request: ListProofsRequest,
        ) -> Result<ListProofsResponse, ProverServiceClientError> {
            unimplemented!("pipeline tests do not list proofs")
        }
    }

    fn test_pipeline(requester: Arc<RejectingProofRequester>) -> ProvingPipeline<MockRollupClient> {
        let proof_requester: Arc<dyn ProofRequesterProvider> =
            Arc::<RejectingProofRequester>::clone(&requester);
        let l1 = Arc::new(MockL1::new(1000));
        let l2 = Arc::new(MockL2);
        let rollup = Arc::new(MockRollupClient {
            sync_status: test_sync_status(200, B256::ZERO),
            output_roots: HashMap::new(),
            max_safe_block: None,
        });
        let anchor_registry: Arc<dyn AnchorStateRegistryClient> =
            Arc::new(MockAnchorStateRegistry {
                anchor_root: test_anchor_root(0),
                anchor_game: Address::ZERO,
            });
        let factory: Arc<dyn DisputeGameFactoryClient> =
            Arc::new(MockDisputeGameFactory::default());
        let verifier = Arc::new(MockAggregateVerifier::default());
        let output_proposer: Arc<dyn OutputProposer> = Arc::new(MockOutputProposer::default());
        let config =
            DriverConfig { poll_interval: Duration::from_millis(10), ..Default::default() };
        let intervals = test_fixed_interval_resolver(100, 100);
        let proof_dispatcher = ProofDispatcher::new(
            Arc::clone(&proof_requester),
            Arc::<MockL1>::clone(&l1),
            l2,
            Arc::<MockRollupClient>::clone(&rollup),
            Arc::clone(&intervals),
            config.proposer_address,
        );
        let proof_recovery = Arc::new(ProofRecovery::new(
            ProofRecoveryConfig {
                game_type: config.game_type,
                anchor_state_registry_address: config.anchor_state_registry_address,
                scan_concurrency: config.recovery_scan_concurrency,
            },
            Arc::<MockRollupClient>::clone(&rollup),
            anchor_registry,
            factory,
            Arc::clone(&intervals),
        ));
        let proof_submitter = ProofSubmitter::new(
            output_proposer,
            Arc::<MockRollupClient>::clone(&rollup),
            Arc::new(MockDisputeGameFactory::default()),
            verifier,
            Arc::clone(&intervals),
            &config,
        );
        let proof_collector = ProofCollector::new(
            Arc::clone(&proof_requester),
            Arc::clone(&rollup),
            proof_submitter,
            intervals,
            config.submit_timeout,
            config.proposer_address,
        );
        ProvingPipeline::new(config, proof_dispatcher, proof_recovery, proof_collector)
    }

    #[tokio::test]
    async fn dispatcher_failure_keeps_dispatcher_loop_running() {
        let requester = Arc::new(RejectingProofRequester::default());
        let pipeline = test_pipeline(Arc::clone(&requester));

        assert!(
            tokio::time::timeout(
                Duration::from_millis(100),
                pipeline.dispatcher_loop(Arc::new(AtomicU64::new(0)))
            )
            .await
            .is_err(),
            "dispatcher failures should not end the dispatcher loop"
        );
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

    /// Shared in-memory L1 state linking game creation (`OutputProposer`) with game lookups
    /// (`DisputeGameFactoryClient`) while enforcing EIP-2935's 8,191-block L1 origin window.
    #[derive(Debug)]
    struct SimL1Chain {
        head_l1: u64,
        game_type: u32,
        games: Mutex<HashMap<(u32, B256, Bytes), Address>>,
        landed_blocks: Mutex<Vec<u64>>,
        l1_origin_reverts: AtomicUsize,
    }

    #[async_trait]
    impl DisputeGameFactoryClient for SimL1Chain {
        async fn game_count(&self) -> Result<u64, ContractError> {
            Ok(self.games.lock().unwrap().len() as u64)
        }
        async fn game_at_index(&self, _: u64) -> Result<GameAtIndex, ContractError> {
            unimplemented!("unused in pipeline test")
        }
        async fn init_bonds(&self, _: u32) -> Result<U256, ContractError> {
            Ok(U256::ZERO)
        }
        async fn game_impls(&self, _: u32) -> Result<Address, ContractError> {
            Ok(Address::repeat_byte(0xA1))
        }
        async fn games(
            &self,
            game_type: u32,
            root_claim: B256,
            extra_data: Bytes,
        ) -> Result<Address, ContractError> {
            Ok(self
                .games
                .lock()
                .unwrap()
                .get(&(game_type, root_claim, extra_data))
                .copied()
                .unwrap_or(Address::ZERO))
        }
    }

    #[async_trait]
    impl OutputProposer for SimL1Chain {
        async fn propose_output(
            &self,
            proposal: &Proposal,
            parent_address: Address,
            intermediate_roots: &[B256],
        ) -> Result<(), ProposerError> {
            if self.head_l1.saturating_sub(proposal.l1_origin_number) > 8_191 {
                self.l1_origin_reverts.fetch_add(1, Ordering::SeqCst);
                return Err(ProposerError::Submission(ProofSubmissionError::L1OriginTooOld));
            }
            let start = proposal.l2_block_number - 100;
            let key = game_lookup_key(start, parent_address, 100, 100, intermediate_roots)
                .expect("valid game lookup key");
            let game_addr = Address::repeat_byte(proposal.l2_block_number as u8);
            self.games
                .lock()
                .unwrap()
                .insert((self.game_type, key.root_claim, key.extra_data), game_addr);
            self.landed_blocks.lock().unwrap().push(proposal.l2_block_number);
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

    #[tokio::test]
    async fn pipeline_recovers_stale_backlog_in_one_wave_after_l1_origin_too_old() {
        let proposer = Address::repeat_byte(0x17);
        let head_l1 = 28_500;
        let finalized_l1 = 28_436;
        let prover =
            Arc::new(MockProofRequester { enforce_l1_head_conflict: true, ..Default::default() });
        // Three aged run-ahead proofs (100, 200, 300) and one fresh proof (400).
        prover.seed_tee_request(100, 19_936, proposer);
        prover.seed_tee_request(200, 20_036, proposer);
        prover.seed_tee_request(300, 20_136, proposer);
        prover.seed_tee_request(400, 27_500, proposer);

        let mut sync_status = test_sync_status(400, B256::ZERO);
        sync_status.head_l1 = test_l1_block_ref(head_l1);
        sync_status.finalized_l1 = test_l1_block_ref(finalized_l1);
        let rollup = Arc::new(MockRollupClient {
            sync_status,
            output_roots: HashMap::new(),
            max_safe_block: None,
        });
        let chain = Arc::new(SimL1Chain {
            head_l1,
            game_type: 0,
            games: Mutex::new(HashMap::new()),
            landed_blocks: Mutex::new(Vec::new()),
            l1_origin_reverts: AtomicUsize::new(0),
        });
        let config = DriverConfig {
            poll_interval: Duration::from_millis(10),
            proposer_address: proposer,
            ..Default::default()
        };
        let intervals = test_fixed_interval_resolver(100, 100);
        let proof_requester: Arc<dyn ProofRequesterProvider> =
            Arc::<MockProofRequester>::clone(&prover);
        let proof_dispatcher = ProofDispatcher::new(
            Arc::clone(&proof_requester),
            Arc::new(MockL1::new(finalized_l1)),
            Arc::new(MockL2),
            Arc::<MockRollupClient>::clone(&rollup),
            Arc::clone(&intervals),
            proposer,
        );
        let proof_recovery = Arc::new(ProofRecovery::new(
            ProofRecoveryConfig {
                game_type: config.game_type,
                anchor_state_registry_address: config.anchor_state_registry_address,
                scan_concurrency: config.recovery_scan_concurrency,
            },
            Arc::<MockRollupClient>::clone(&rollup),
            Arc::new(MockAnchorStateRegistry {
                anchor_root: test_anchor_root(0),
                anchor_game: Address::ZERO,
            }),
            Arc::<SimL1Chain>::clone(&chain) as Arc<dyn DisputeGameFactoryClient>,
            Arc::clone(&intervals),
        ));
        let proof_submitter = ProofSubmitter::new(
            Arc::<SimL1Chain>::clone(&chain) as Arc<dyn OutputProposer>,
            Arc::<MockRollupClient>::clone(&rollup),
            Arc::<SimL1Chain>::clone(&chain) as Arc<dyn DisputeGameFactoryClient>,
            Arc::new(MockAggregateVerifier::default()),
            Arc::clone(&intervals),
            &config,
        );
        let proof_collector = ProofCollector::new(
            proof_requester,
            Arc::clone(&rollup),
            proof_submitter,
            intervals,
            config.submit_timeout,
            proposer,
        );
        let pipeline =
            ProvingPipeline::new(config, proof_dispatcher, proof_recovery, proof_collector);
        let cancel = CancellationToken::new();
        let run = pipeline.run(cancel.clone());
        tokio::pin!(run);

        tokio::select! {
            () = &mut run => panic!("pipeline should stay running until cancelled"),
            result = tokio::time::timeout(Duration::from_secs(2), async {
                while chain.landed_blocks.lock().unwrap().len() < 4 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }) => result.expect("all four backlog targets should land onchain"),
        }

        cancel.cancel();
        tokio::time::timeout(Duration::from_millis(200), &mut run)
            .await
            .expect("pipeline should stop after cancellation");

        assert_eq!(*chain.landed_blocks.lock().unwrap(), vec![100, 200, 300, 400]);
        assert_eq!(
            chain.l1_origin_reverts.load(Ordering::SeqCst),
            1,
            "only the head aged proof should revert; the stale cohort is purged together"
        );
        assert_eq!(
            *prover.dispatched_l1_heads.lock().unwrap(),
            vec![(100, finalized_l1), (200, finalized_l1), (300, finalized_l1)],
            "aged targets are re-dispatched once with fresh finalized_l1 while fresh target 400 is reused"
        );
    }
}
