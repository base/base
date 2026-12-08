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
/// On each tick the collector recovers canonical onchain state and chains ready
/// proofs from it, restarting both tasks only when a submission outcome requires
/// dropping caches and reloading immediately.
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
    /// recovers canonical onchain state on every tick and chains ready proofs
    /// from it. Outcomes that require dropping caches and reloading immediately
    /// restart both tasks from a fresh recovery walk.
    pub async fn run(&self, cancel: CancellationToken) {
        info!(
            poll_interval_secs = self.config.poll_interval.as_secs(),
            submit_timeout_secs = ?self.config.submit_timeout.map(|timeout| timeout.as_secs()),
            "Starting proving pipeline"
        );

        loop {
            let dispatched_through = Arc::new(AtomicU64::new(0));

            // dispatcher_loop intentionally does not return; this branch keeps it
            // polled while collector_loop drives session restart and cooperative
            // shutdown. collector_loop handles `cancel` cooperatively so an
            // in-flight L1 submission is never hard-dropped mid-flight (preserving
            // SimpleTxManager nonce state across admin_stopProposer / restart).
            // Consequently, `admin_stopProposer` waits for an active L1 send to
            // drain (bounded by `tx_send_timeout`, or unbounded when `0s`), while
            // process shutdown (`SIGTERM`/`SIGINT`) unblocks it via `tx_manager.close()`.
            let session = async {
                tokio::select! {
                    biased;
                    restart = self.collector_loop(&cancel, Arc::clone(&dispatched_through)) => restart,
                    () = self.dispatcher_loop(&cancel, Arc::clone(&dispatched_through)) => true,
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

            if !restart || cancel.is_cancelled() {
                break;
            }

            info!("Restarting proving pipeline session");
        }

        info!("Proving pipeline stopped");
    }

    async fn dispatcher_loop(
        &self,
        cancel: &CancellationToken,
        dispatched_through: Arc<AtomicU64>,
    ) {
        let mut cache: Option<ProofRecoveryCache> = None;
        let mut cursor_source: Option<RecoveredState> = None;
        let mut cursor: Option<RecoveredState> = None;

        loop {
            if cancel
                .run_until_cancelled(async {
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
                })
                .await
                .is_none()
            {
                // Stop dispatching on cancel, and stay pending so `select!` waits
                // for `collector_loop` to finish any in-flight L1 submission.
                std::future::pending::<()>().await;
            }

            if cancel
                .run_until_cancelled(tokio::time::sleep(self.config.poll_interval))
                .await
                .is_none()
            {
                std::future::pending::<()>().await;
            }
        }
    }

    async fn collector_loop(
        &self,
        cancel: &CancellationToken,
        dispatched_through: Arc<AtomicU64>,
    ) -> bool {
        let mut cache: Option<ProofRecoveryCache> = None;

        loop {
            if cancel.is_cancelled() {
                return false;
            }

            let restart = {
                let _tick_timer = base_metrics::timed!(Metrics::collector_tick_duration_seconds());

                let Some(recovered_and_head) = cancel
                    .run_until_cancelled(self.proof_recovery.try_recover_and_plan(&mut cache))
                    .await
                else {
                    return false;
                };

                if let Some((current, finalized_head)) = recovered_and_head {
                    Metrics::safe_head().set(finalized_head as f64);
                    Metrics::finalized_head().set(finalized_head as f64);
                    Metrics::last_proposed_block().set(current.l2_block_number as f64);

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

            if cancel.is_cancelled() {
                return false;
            }
            if restart {
                return true;
            }

            if cancel
                .run_until_cancelled(tokio::time::sleep(self.config.poll_interval))
                .await
                .is_none()
            {
                return false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{HashMap, VecDeque},
        future::Future,
        pin::Pin,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use alloy_primitives::{Address, B256, Bytes, U256};
    use async_trait::async_trait;
    use base_proof_contracts::{
        AnchorStateRegistryClient, ContractError, DisputeGameFactoryClient, GameAtIndex,
        game_lookup_key,
    };
    use base_proof_primitives::{ProofRequest, Proposal};
    use base_proof_submission::ProofSubmissionError;
    use base_prover_service_client::{ProofRequesterProvider, ProverServiceClientError};
    use base_prover_service_protocol::{
        DeleteProofRequest, DeleteProofsByTeeSignerRequest, DeleteStaleTeeProofsRequest,
        GetProofRequest, GetProofResponse, ListProofsRequest, ListProofsResponse,
        ProveBlockRangeRequest, ProveBlockRangeResponse,
    };
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{
        OutputProposer, ProofRecoveryConfig, ProofSubmitter, ProposerError, ProposerProofAdapter,
        test_utils::{
            MockAggregateVerifier, MockAnchorStateRegistry, MockDisputeGameFactory, MockL1, MockL2,
            MockOutputProposer, MockProofRequester, MockRollupClient, StatefulDisputeGameFactory,
            test_anchor_root, test_fixed_interval_resolver, test_l1_block_ref, test_proof_request,
            test_sync_status,
        },
    };

    #[derive(Debug, Default)]
    struct RejectingProofRequester {
        prove_count: AtomicUsize,
        panic_on_first_prove: bool,
        cancel_before_panic: Option<CancellationToken>,
    }

    #[async_trait]
    impl ProofRequesterProvider for RejectingProofRequester {
        async fn prove_block_range(
            &self,
            _request: ProveBlockRangeRequest,
        ) -> Result<ProveBlockRangeResponse, ProverServiceClientError> {
            let prove_count = self.prove_count.fetch_add(1, Ordering::SeqCst);
            if self.panic_on_first_prove && prove_count == 0 {
                if let Some(cancel) = &self.cancel_before_panic {
                    cancel.cancel();
                }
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
                pipeline.dispatcher_loop(&CancellationToken::new(), Arc::new(AtomicU64::new(0)))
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

    #[tokio::test]
    async fn panic_after_cancel_exits_without_restarting() {
        let cancel = CancellationToken::new();
        let requester = Arc::new(RejectingProofRequester {
            panic_on_first_prove: true,
            cancel_before_panic: Some(cancel.clone()),
            ..Default::default()
        });
        let pipeline = test_pipeline(Arc::clone(&requester));

        tokio::time::timeout(Duration::from_millis(200), pipeline.run(cancel))
            .await
            .expect("pipeline should exit immediately after panic on cancelled token");
        assert_eq!(requester.prove_count.load(Ordering::SeqCst), 1);
    }

    #[derive(Debug)]
    struct GatedOutputProposer {
        started: Arc<Notify>,
        release: Arc<Notify>,
        completed: Arc<AtomicBool>,
        dropped_early: Arc<AtomicBool>,
    }

    #[derive(Debug)]
    struct CompletionGuard {
        completed: Arc<AtomicBool>,
        dropped_early: Arc<AtomicBool>,
        finished: bool,
    }

    impl Drop for CompletionGuard {
        fn drop(&mut self) {
            if !self.finished {
                self.dropped_early.store(true, Ordering::SeqCst);
            }
        }
    }

    #[async_trait]
    impl OutputProposer for GatedOutputProposer {
        async fn propose_output(
            &self,
            _proposal: &Proposal,
            _parent_address: Address,
            _intermediate_roots: &[B256],
            _init_bond: U256,
        ) -> Result<(), ProposerError> {
            let mut guard = CompletionGuard {
                completed: Arc::clone(&self.completed),
                dropped_early: Arc::clone(&self.dropped_early),
                finished: false,
            };
            self.started.notify_one();
            self.release.notified().await;
            guard.finished = true;
            guard.completed.store(true, Ordering::SeqCst);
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
    async fn cancel_does_not_drop_in_flight_l1_submission_mid_flight() {
        let target_block = 100u64;
        let claimed_root = B256::repeat_byte(target_block as u8);
        let game_address = Address::repeat_byte(0x42);

        let requester = Arc::new(MockProofRequester::default());
        let proof_request = ProofRequest {
            claimed_l2_output_root: claimed_root,
            claimed_l2_block_number: target_block,
            l1_head_number: 1000,
            ..test_proof_request()
        };
        requester
            .prove_block_range(ProposerProofAdapter::tee_prove_block_range_request(proof_request))
            .await
            .expect("setup dispatch should succeed");

        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let completed = Arc::new(AtomicBool::new(false));
        let dropped_early = Arc::new(AtomicBool::new(false));
        let proposer = Arc::new(GatedOutputProposer {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            completed: Arc::clone(&completed),
            dropped_early: Arc::clone(&dropped_early),
        });

        let l1 = Arc::new(MockL1::new(1000));
        let l2 = Arc::new(MockL2);
        let rollup = Arc::new(MockRollupClient {
            sync_status: test_sync_status(target_block, B256::ZERO),
            output_roots: HashMap::from([(target_block, claimed_root)]),
            max_safe_block: None,
        });
        let anchor_registry: Arc<dyn AnchorStateRegistryClient> =
            Arc::new(MockAnchorStateRegistry {
                anchor_root: test_anchor_root(0),
                anchor_game: Address::ZERO,
            });
        let recovery_factory: Arc<dyn DisputeGameFactoryClient> =
            Arc::new(MockDisputeGameFactory::default());
        let submit_factory: Arc<dyn DisputeGameFactoryClient> =
            Arc::new(MockDisputeGameFactory::with_uuid_game_responses([
                Address::ZERO,
                game_address,
            ]));
        let verifier = Arc::new(MockAggregateVerifier::default());
        let config =
            DriverConfig { poll_interval: Duration::from_millis(10), ..Default::default() };
        let intervals = test_fixed_interval_resolver(100, 100);
        let proof_requester: Arc<dyn ProofRequesterProvider> = requester;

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
            recovery_factory,
            Arc::clone(&intervals),
        ));
        let proof_submitter = ProofSubmitter::new(
            proposer,
            Arc::<MockRollupClient>::clone(&rollup),
            submit_factory,
            verifier,
            Arc::clone(&intervals),
            &config,
        );
        let proof_collector = ProofCollector::new(
            proof_requester,
            Arc::clone(&rollup),
            proof_submitter,
            intervals,
            config.proposer_address,
        );
        let pipeline =
            ProvingPipeline::new(config, proof_dispatcher, proof_recovery, proof_collector);

        let cancel = CancellationToken::new();
        let run_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            pipeline.run(run_cancel).await;
        });

        // Wait until the L1 submission is in flight.
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .expect("pipeline should reach propose_output");

        // Trigger cancellation (simulating admin_stopProposer) while L1 tx is in flight.
        cancel.cancel();
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert!(
            !dropped_early.load(Ordering::SeqCst),
            "cancellation must not drop an in-flight L1 submission mid-flight"
        );
        assert!(
            !handle.is_finished(),
            "pipeline must wait for the in-flight L1 submission to finish before exiting"
        );

        // Let the in-flight L1 submission finish and verify the pipeline exits cleanly.
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("pipeline should exit promptly once the in-flight send completes")
            .expect("pipeline task should not panic");
        assert!(completed.load(Ordering::SeqCst), "in-flight L1 submission must complete");
    }

    /// Stateful [`OutputProposer`] backed by a shared [`StatefulDisputeGameFactory`].
    ///
    /// Models L1 `DisputeGameFactory.createWithInitData` by recording created games in the
    /// shared factory so recovery, pre-submit checks, and post-submit lookups observe the
    /// same canonical L1 state across ticks and simulated reorgs.
    #[derive(Debug)]
    struct StatefulFactoryProposer {
        factory: Arc<StatefulDisputeGameFactory>,
        game_type: u32,
        block_interval: u64,
        intermediate_block_interval: u64,
        next_proxies: Mutex<VecDeque<Address>>,
        submissions: Mutex<Vec<(u64, Address, Address)>>,
    }

    impl StatefulFactoryProposer {
        fn new(
            factory: Arc<StatefulDisputeGameFactory>,
            game_type: u32,
            block_interval: u64,
            intermediate_block_interval: u64,
            proxies: impl IntoIterator<Item = Address>,
        ) -> Self {
            Self {
                factory,
                game_type,
                block_interval,
                intermediate_block_interval,
                next_proxies: Mutex::new(proxies.into_iter().collect()),
                submissions: Mutex::new(Vec::new()),
            }
        }

        fn submissions(&self) -> Vec<(u64, Address, Address)> {
            self.submissions.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl OutputProposer for StatefulFactoryProposer {
        async fn propose_output(
            &self,
            proposal: &Proposal,
            parent_address: Address,
            intermediate_roots: &[B256],
            _init_bond: U256,
        ) -> Result<(), ProposerError> {
            let starting_block = proposal.l2_block_number - self.block_interval;
            let key = game_lookup_key(
                starting_block,
                parent_address,
                self.block_interval,
                self.intermediate_block_interval,
                intermediate_roots,
            )
            .expect("test proposal should build a valid game lookup key");
            let map_key = (self.game_type, key.root_claim, key.extra_data.clone());
            if self.factory.uuid_games.lock().unwrap().contains_key(&map_key) {
                return Err(ProposerError::Submission(ProofSubmissionError::GameAlreadyExists));
            }
            let proxy = self
                .next_proxies
                .lock()
                .unwrap()
                .pop_front()
                .expect("test should provide enough proxy addresses");
            self.factory.insert_game(self.game_type, &key, proxy);
            self.submissions.lock().unwrap().push((
                proposal.l2_block_number,
                parent_address,
                proxy,
            ));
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

    async fn build_quiet_head_reorg_fixture(
        target_block: u64,
        proxies: impl IntoIterator<Item = Address>,
    ) -> (
        ProvingPipeline<MockRollupClient>,
        Arc<StatefulDisputeGameFactory>,
        Arc<StatefulFactoryProposer>,
    ) {
        let claimed_root = B256::repeat_byte(target_block as u8);
        let config = DriverConfig { poll_interval: Duration::from_secs(12), ..Default::default() };
        let requester = Arc::new(MockProofRequester::default());
        let proof_request = ProofRequest {
            claimed_l2_output_root: claimed_root,
            claimed_l2_block_number: target_block,
            l1_head_number: 1000,
            proposer: config.proposer_address,
            ..test_proof_request()
        };
        requester
            .prove_block_range(ProposerProofAdapter::tee_prove_block_range_request(proof_request))
            .await
            .expect("test setup should seed proof session");

        let factory = Arc::new(StatefulDisputeGameFactory::default());
        let factory_client: Arc<dyn DisputeGameFactoryClient> =
            Arc::<StatefulDisputeGameFactory>::clone(&factory);
        let output_proposer = Arc::new(StatefulFactoryProposer::new(
            Arc::clone(&factory),
            config.game_type,
            target_block,
            target_block,
            proxies,
        ));
        let l1 = Arc::new(MockL1::new(1000));
        let l2 = Arc::new(MockL2);
        let rollup = Arc::new(MockRollupClient {
            sync_status: test_sync_status(target_block, B256::ZERO),
            output_roots: HashMap::from([(target_block, claimed_root)]),
            max_safe_block: None,
        });
        let anchor_registry: Arc<dyn AnchorStateRegistryClient> =
            Arc::new(MockAnchorStateRegistry {
                anchor_root: test_anchor_root(0),
                anchor_game: Address::ZERO,
            });
        let verifier = Arc::new(MockAggregateVerifier::default());
        let intervals = test_fixed_interval_resolver(target_block, target_block);
        let proof_requester: Arc<dyn ProofRequesterProvider> = requester;
        let proof_dispatcher = ProofDispatcher::new(
            Arc::clone(&proof_requester),
            l1,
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
            Arc::clone(&factory_client),
            Arc::clone(&intervals),
        ));
        let proof_submitter = ProofSubmitter::new(
            Arc::<StatefulFactoryProposer>::clone(&output_proposer),
            Arc::<MockRollupClient>::clone(&rollup),
            factory_client,
            verifier,
            Arc::clone(&intervals),
            &config,
        );
        let proof_collector = ProofCollector::new(
            proof_requester,
            rollup,
            proof_submitter,
            intervals,
            config.proposer_address,
        );
        let pipeline =
            ProvingPipeline::new(config, proof_dispatcher, proof_recovery, proof_collector);
        (pipeline, factory, output_proposer)
    }

    async fn advance_collector(collector: &mut Pin<&mut impl Future<Output = bool>>, by: Duration) {
        tokio::select! {
            _ = collector => panic!("collector loop should not restart during reorg recovery"),
            () = tokio::time::sleep(by) => {}
        }
    }

    #[tokio::test(start_paused = true)]
    async fn collector_resubmits_orphaned_proposal_after_immediate_l1_reorg_and_stabilizes() {
        let target_block = 100;
        let orphaned_game = Address::repeat_byte(0xAA);
        let canonical_game = Address::repeat_byte(0xBB);
        let (pipeline, factory, output_proposer) =
            build_quiet_head_reorg_fixture(target_block, [orphaned_game, canonical_game]).await;

        let cancel = CancellationToken::new();
        let collector = pipeline.collector_loop(&cancel, Arc::new(AtomicU64::new(target_block)));
        tokio::pin!(collector);

        // Tick 1 (t = 0s): submits orphaned_game.
        advance_collector(&mut collector, Duration::from_secs(1)).await;
        assert_eq!(
            output_proposer.submissions(),
            vec![(target_block, Address::ZERO, orphaned_game)]
        );

        // Immediate L1 reorg before Tick 2 orphans the proposal.
        factory.reorg_clear(0);

        // Tick 2 (t = 12s): observes missing game on L1 and resubmits canonical_game.
        advance_collector(&mut collector, Duration::from_secs(12)).await;
        assert_eq!(
            output_proposer.submissions(),
            vec![
                (target_block, Address::ZERO, orphaned_game),
                (target_block, Address::ZERO, canonical_game),
            ],
        );

        // Ticks 3-5 (t = 24s, 36s, 48s): canonical_game stays onchain, no duplicate submissions.
        advance_collector(&mut collector, Duration::from_secs(36)).await;
        assert_eq!(output_proposer.submissions().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn collector_resubmits_orphaned_proposal_after_cached_tip_l1_reorg_at_quiet_head() {
        let target_block = 100;
        let orphaned_game = Address::repeat_byte(0xAA);
        let canonical_game = Address::repeat_byte(0xBB);

        // Cover L1 reorgs where game_count decreases (0), stays equal (1), or increases (5).
        for reorg_game_count in [0, 1, 5] {
            let (pipeline, factory, output_proposer) =
                build_quiet_head_reorg_fixture(target_block, [orphaned_game, canonical_game]).await;

            let cancel = CancellationToken::new();
            let collector =
                pipeline.collector_loop(&cancel, Arc::new(AtomicU64::new(target_block)));
            tokio::pin!(collector);

            // Tick 1 (t = 0s): submits orphaned_game.
            advance_collector(&mut collector, Duration::from_secs(1)).await;
            assert_eq!(
                output_proposer.submissions(),
                vec![(target_block, Address::ZERO, orphaned_game)],
                "reorg_game_count={reorg_game_count}: tick 1 should submit orphaned_game",
            );

            // Tick 2 (t = 12s): recovery observes orphaned_game and caches it; collector idles.
            advance_collector(&mut collector, Duration::from_secs(12)).await;
            assert_eq!(
                output_proposer.submissions().len(),
                1,
                "reorg_game_count={reorg_game_count}: tick 2 should cache orphaned_game without resubmitting",
            );

            // Pre-finality L1 reorg after Tick 2 orphans the cached game at a quiet head.
            factory.reorg_clear(reorg_game_count);

            // Tick 3 (t = 24s): recovery must detect missing cached tip and collector must resubmit.
            advance_collector(&mut collector, Duration::from_secs(12)).await;
            assert_eq!(
                output_proposer.submissions(),
                vec![
                    (target_block, Address::ZERO, orphaned_game),
                    (target_block, Address::ZERO, canonical_game),
                ],
                "reorg_game_count={reorg_game_count}: tick 3 should resubmit canonical_game after cached-tip reorg",
            );

            // Ticks 4-6 (t = 36s, 48s, 60s): canonical_game stays onchain, no duplicate submissions.
            advance_collector(&mut collector, Duration::from_secs(36)).await;
            assert_eq!(
                output_proposer.submissions().len(),
                2,
                "reorg_game_count={reorg_game_count}: subsequent ticks must stabilize without duplicate submissions",
            );
        }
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
            _init_bond: U256,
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
