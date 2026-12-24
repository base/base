//! Integration tests for the challenger [`Driver`] loop.

use std::{
    collections::{HashMap, VecDeque},
    num::NonZeroU64,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use alloy_eips::BlockNumberOrTag;
use alloy_primitives::{Address, B256, Bytes};
use base_challenger::{
    AnchorUpdater, BondManager, BondManagerConfig, ChallengeSubmitter, ChallengerProofAdapter,
    DisputeProofManager, Driver, DriverComponents, GameScanner, OutputValidator, RetryBackoffKind,
    test_utils::{
        CaptureEvents, DEFAULT_L1_HEAD, DEFAULT_TEE_PROVER, MockAggregateVerifier,
        MockAnchorStateRegistry, MockDisputeGameFactory, MockGameState, MockL1, MockL2Provider,
        MockZkProofProvider, MockZkProofState, TEST_DISCOVERY_INTERVAL, addr,
        build_test_header_and_account, factory_game, mock_anchor_registry, mock_state,
    },
};
use base_proof_contracts::{
    AggregateVerifierClient, DisputeGameFactoryClient, DisputeKind, GameStatus,
    MockDelayedWETHClient, decode_dispute_calldata, invalid_proof_selector,
};
use base_proof_primitives::Proposal;
use base_proof_rpc::L1Provider;
use base_proof_submission::test_utils::SnarkReceiptFixture;
use base_protocol::OutputRoot;
use base_prover_service_client::ProverServiceClientError;
use base_prover_service_protocol::{
    DeleteProofRequest, PROOF_REQUEST_CANCELLED_MESSAGE, ProofRequestKind,
    ProofResult as ApiProofResult, ProofStatus, TeeKind, TeeProofResult, ZkBackend, ZkProofRequest,
    ZkVm,
};
use base_runtime::TokioRuntime;
use base_tx_manager::{TxManagerError, test_utils::MockTxManager};
use rstest::rstest;
use tokio_util::sync::CancellationToken;
use tracing::{Event as TracingEvent, Level, field::Field, instrument::WithSubscriber};
use tracing_subscriber::{Layer, Registry, layer::Context, prelude::*};

const STORAGE_HASH: B256 = B256::repeat_byte(0xBB);
const ZK_PROVER_ADDR: Address = Address::new([0xCC; 20]);
const DEFAULT_TX_HASH: B256 = B256::repeat_byte(0xDD);
const BOGUS_ROOT: B256 = B256::repeat_byte(0xFF);

fn game_state_with_claim(l2_block_number: u64, root_claim: B256) -> MockGameState {
    MockGameState {
        game_info: base_proof_contracts::GameInfo {
            root_claim,
            l2_block_number,
            parent_address: Address::ZERO,
        },
        starting_block_number: 10,
        l1_head: DEFAULT_L1_HEAD,
        ..Default::default()
    }
}

/// Returns a base [`MockGameState`] with standard test defaults.
/// Override individual fields with struct update syntax:
/// `MockGameState { tee_prover: DEFAULT_TEE_PROVER, ..game_state(20) }`.
fn game_state(l2_block_number: u64) -> MockGameState {
    game_state_with_claim(l2_block_number, BOGUS_ROOT)
}

/// Builds a test driver with the given mocks.
fn test_driver(
    factory: Arc<dyn DisputeGameFactoryClient>,
    verifier: Arc<MockAggregateVerifier>,
    l2_provider: Arc<MockL2Provider>,
    zk_prover: Arc<MockZkProofProvider>,
    tx_manager: MockTxManager,
) -> Driver<MockL2Provider, MockZkProofProvider, MockTxManager> {
    test_driver_with_l1_provider(
        factory,
        verifier,
        l2_provider,
        zk_prover,
        tx_manager,
        Arc::new(MockL1::failure("unused")),
    )
}

/// Builds a test driver with an L1 provider for TEE proof requests.
fn test_driver_with_l1_provider(
    factory: Arc<dyn DisputeGameFactoryClient>,
    verifier: Arc<MockAggregateVerifier>,
    l2_provider: Arc<MockL2Provider>,
    zk_prover: Arc<MockZkProofProvider>,
    tx_manager: MockTxManager,
    l1_provider: Arc<dyn L1Provider>,
) -> Driver<MockL2Provider, MockZkProofProvider, MockTxManager> {
    test_driver_with_timeout(
        factory,
        verifier,
        l2_provider,
        zk_prover,
        tx_manager,
        l1_provider,
        Duration::from_secs(4 * 60 * 60),
    )
}

fn test_driver_with_timeout(
    factory: Arc<dyn DisputeGameFactoryClient>,
    verifier: Arc<MockAggregateVerifier>,
    l2_provider: Arc<MockL2Provider>,
    zk_prover: Arc<MockZkProofProvider>,
    tx_manager: MockTxManager,
    l1_provider: Arc<dyn L1Provider>,
    max_proof_duration: Duration,
) -> Driver<MockL2Provider, MockZkProofProvider, MockTxManager> {
    let anchor_registry = mock_anchor_registry(Address::ZERO);
    let scanner = GameScanner::new(
        Arc::clone(&factory),
        Arc::clone(&verifier) as Arc<dyn AggregateVerifierClient>,
        Arc::clone(&anchor_registry),
        vec![1],
    );
    let validator = OutputValidator::new(Arc::clone(&l2_provider));
    let submitter = ChallengeSubmitter::new(tx_manager);

    Driver::new(DriverComponents {
        scanner,
        validator,
        proof_requester: zk_prover,
        submitter,
        l1_provider,
        verifier_client: verifier as Arc<dyn AggregateVerifierClient>,
        bond_manager: None,
        anchor_updater: AnchorUpdater::new(
            factory,
            anchor_registry,
            l2_provider as Arc<dyn base_proof_rpc::L2Provider>,
            Address::repeat_byte(0xAA),
            vec![1],
        ),
        poll_interval: Duration::from_millis(10),
        max_proof_duration,
        tee_submit_retry_limit: 3,
        cancel: CancellationToken::new(),
    })
}

const fn tee_proposal(output_root: B256, prev_output_root: B256) -> Proposal {
    Proposal {
        output_root,
        signature: Bytes::from_static(&[0; 65]),
        l1_origin_hash: DEFAULT_L1_HEAD,
        l1_origin_number: 1000,
        l2_block_number: 20,
        prev_output_root,
        config_hash: B256::ZERO,
        schedule_id: B256::ZERO,
    }
}

fn default_zk_prover() -> Arc<MockZkProofProvider> {
    Arc::new(MockZkProofProvider::default())
}

fn default_tx_manager() -> MockTxManager {
    MockTxManager::new(Ok(MockTxManager::receipt_with_status(true, B256::repeat_byte(0xAA))))
}

fn default_l2() -> Arc<MockL2Provider> {
    Arc::new(MockL2Provider::default())
}

fn single_game_factory() -> Arc<MockDisputeGameFactory> {
    Arc::new(MockDisputeGameFactory::new(vec![factory_game(0, 1)]))
}

fn single_game_verifier(state: MockGameState) -> Arc<MockAggregateVerifier> {
    Arc::new(MockAggregateVerifier::new(HashMap::from([(addr(0), state)])))
}

/// Bincode SNARK receipt fixture (matches prover-service download payloads).
fn snark_receipt_bytes() -> Vec<u8> {
    SnarkReceiptFixture::plonk_receipt_bytes([0x5a, 0x09, 0x3a, 0x2f], "dead")
}

fn succeeded_zk_prover() -> Arc<MockZkProofProvider> {
    Arc::new(MockZkProofProvider {
        state: Mutex::new(MockZkProofState {
            proof_status: ProofStatus::Succeeded,
            proof: snark_receipt_bytes(),
            ..Default::default()
        }),
    })
}

fn succeeded_tee_prover(aggregate_proposal: Proposal) -> Arc<MockZkProofProvider> {
    Arc::new(MockZkProofProvider {
        state: Mutex::new(MockZkProofState {
            proof_status: ProofStatus::Succeeded,
            result: Some(ApiProofResult::Tee(TeeProofResult {
                intermediate_roots: vec![aggregate_proposal.output_root],
                aggregate_proposal,
                tee_kind: TeeKind::AwsNitro,
                tee_signer: Address::repeat_byte(0x11),
            })),
            ..Default::default()
        }),
    })
}

/// Builds the common L2 provider, factory, and output roots shared by most
/// invalid-game test scenarios. Layout: starting=10, `l2_block=20`,
/// interval=5, checkpoints at blocks 15 and 20.
fn base_game_mocks() -> (Arc<MockL2Provider>, Arc<MockDisputeGameFactory>, B256, B256) {
    finalized_game_mocks(None)
}

/// Like [`base_game_mocks`], with the L2 node reporting `finalized_block_number` as finalized.
fn finalized_game_mocks(
    finalized_block_number: Option<u64>,
) -> (Arc<MockL2Provider>, Arc<MockDisputeGameFactory>, B256, B256) {
    let (header_15, account_15) = build_test_header_and_account(15, STORAGE_HASH);
    let root_15 =
        OutputRoot::from_parts(header_15.state_root, STORAGE_HASH, header_15.hash_slow()).hash();
    let (header_20, account_20) = build_test_header_and_account(20, STORAGE_HASH);
    let root_20 =
        OutputRoot::from_parts(header_20.state_root, STORAGE_HASH, header_20.hash_slow()).hash();

    let l2 = MockL2Provider::default();
    l2.set_finalized_block(finalized_block_number);
    l2.insert_block(15, header_15, account_15);
    l2.insert_block(20, header_20, account_20);
    let l2 = Arc::new(l2);

    let factory = single_game_factory();

    (l2, factory, root_15, root_20)
}

/// An unchallenged TEE proposal whose roots match the L2 checkpoints at blocks 15 and 20.
fn valid_tee_proposal(root_15: B256, root_20: B256) -> MockGameState {
    MockGameState {
        tee_prover: DEFAULT_TEE_PROVER,
        intermediate_output_roots: vec![root_15, root_20],
        ..game_state_with_claim(20, root_20)
    }
}

/// Builds the common L2, factory, and verifier mocks for an invalid-game
/// scenario: starting=10, `l2_block=20`, interval=5, checkpoints at 15 and
/// 20 with a correct root at 15 and a bogus root at 20 (invalid index 1).
fn invalid_game_mocks()
-> (Arc<MockL2Provider>, Arc<MockDisputeGameFactory>, Arc<MockAggregateVerifier>) {
    let (l2, factory, root_15, _root_20) = base_game_mocks();

    let verifier = single_game_verifier(MockGameState {
        tee_prover: DEFAULT_TEE_PROVER,
        intermediate_output_roots: vec![root_15, BOGUS_ROOT],
        ..game_state(20)
    });

    (l2, factory, verifier)
}

fn sent_disputes(tx: &MockTxManager) -> Vec<(Address, DisputeKind)> {
    tx.recorded_calls()
        .iter()
        .map(|call| {
            let dispute = decode_dispute_calldata(&call.tx_data).expect("dispute calldata");
            (call.to.expect("game destination"), dispute.kind)
        })
        .collect()
}

fn assert_zk_requests(zk: &MockZkProofProvider, count: usize) {
    let state = zk.state.lock().unwrap();
    assert_eq!(state.prove_block_range_log.len(), count);
    for request in &state.prove_block_range_log {
        assert_eq!(
            request.proof.session_id,
            ChallengerProofAdapter::snark_plonk_session_id(addr(0), 1, Address::ZERO)
        );
        assert!(request.retry_failed);
        let ProofRequestKind::SnarkPlonk(request) = &request.proof.request else {
            panic!("expected ZK request");
        };
        assert_eq!(
            request.proof,
            ZkProofRequest {
                start_block_number: 15,
                number_of_blocks_to_prove: 5,
                sequence_window: None,
                l1_head: Some(DEFAULT_L1_HEAD),
                schedule_l2_block_number: Some(20),
                intermediate_block_interval: NonZeroU64::new(5).unwrap(),
                zk_vm: ZkVm::Sp1,
                zk_backend: ZkBackend::Cluster,
            }
        );
        assert_eq!(request.prover_address, Address::ZERO);
    }
}

fn assert_tee_then_zk_requests(zk: &MockZkProofProvider) {
    let state = zk.state.lock().unwrap();
    assert_eq!(state.prove_block_range_log.len(), 2);
    assert!(matches!(state.prove_block_range_log[0].proof.request, ProofRequestKind::Tee(_)));
    assert!(matches!(
        state.prove_block_range_log[1].proof.request,
        ProofRequestKind::SnarkPlonk(_)
    ));
}

fn complete_zk_proof(zk: &MockZkProofProvider) {
    let mut state = zk.state.lock().unwrap();
    state.result = None;
    state.proof = snark_receipt_bytes();
    state.proof_status = ProofStatus::Succeeded;
    state.error_message = None;
}

#[tokio::test]
async fn test_step_valid_proposals_are_skipped() {
    let (l2, _, root_15, root_20) = base_game_mocks();
    let valid_base = MockGameState {
        intermediate_output_roots: vec![root_15, root_20],
        ..game_state_with_claim(20, root_20)
    };
    for state in [
        MockGameState { tee_prover: DEFAULT_TEE_PROVER, ..valid_base.clone() },
        MockGameState { zk_prover: ZK_PROVER_ADDR, ..valid_base.clone() },
        MockGameState { tee_prover: DEFAULT_TEE_PROVER, zk_prover: ZK_PROVER_ADDR, ..valid_base },
    ] {
        let mut driver = test_driver(
            single_game_factory(),
            single_game_verifier(state),
            Arc::clone(&l2),
            default_zk_prover(),
            default_tx_manager(),
        );

        driver.step().await.unwrap();

        assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
    }
}

#[tokio::test]
async fn test_step_validation_error_blocks_not_available() {
    // Game with intermediate roots, but checkpoint blocks are unavailable.
    // Validator returns BlockNotAvailable → process_candidate skips gracefully.
    let factory = single_game_factory();
    let verifier = single_game_verifier(MockGameState {
        tee_prover: DEFAULT_TEE_PROVER,
        intermediate_output_roots: vec![B256::repeat_byte(0xEE), BOGUS_ROOT],
        ..game_state(20)
    });

    let mut l2 = MockL2Provider::default();
    l2.error_blocks.push(15);
    l2.error_blocks.push(20);
    let l2 = Arc::new(l2);

    let mut driver = test_driver(factory, verifier, l2, default_zk_prover(), default_tx_manager());

    driver.step().await.unwrap();
}

#[derive(Debug)]
struct CapturedWarn {
    fields: HashMap<String, String>,
}

struct CaptureWarns(Arc<Mutex<Vec<CapturedWarn>>>);

impl Layer<Registry> for CaptureWarns {
    fn on_event(&self, event: &TracingEvent<'_>, _context: Context<'_, Registry>) {
        if *event.metadata().level() != Level::WARN {
            return;
        }
        let mut fields = HashMap::new();
        event.record(&mut |field: &Field, value: &dyn std::fmt::Debug| {
            fields.insert(field.name().to_owned(), format!("{value:?}"));
        });
        self.0.lock().unwrap().push(CapturedWarn { fields });
    }
}

#[tokio::test]
async fn test_step_unaligned_and_mismatched_claim_games_are_not_cached_valid() {
    let (l2, factory, root_15, root_20) = finalized_game_mocks(Some(20));
    for (state, expected_checkpoints) in [
        (
            MockGameState { tee_prover: DEFAULT_TEE_PROVER, ..game_state_with_claim(14, root_20) },
            vec![],
        ),
        (
            MockGameState {
                tee_prover: DEFAULT_TEE_PROVER,
                intermediate_output_roots: vec![root_15, root_20],
                ..game_state_with_claim(20, BOGUS_ROOT)
            },
            vec![BlockNumberOrTag::Number(15), BlockNumberOrTag::Number(20)],
        ),
    ] {
        l2.header_requests.lock().unwrap().clear();
        let warns = Arc::new(Mutex::new(Vec::new()));
        let subscriber = Registry::default().with(CaptureWarns(Arc::clone(&warns)));
        let mut driver = test_driver(
            Arc::clone(&factory) as Arc<dyn DisputeGameFactoryClient>,
            single_game_verifier(state),
            Arc::clone(&l2),
            default_zk_prover(),
            default_tx_manager(),
        );

        driver.step().with_subscriber(subscriber).await.unwrap();

        assert!(!driver.valid_games.contains(&addr(0)));
        assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
        let requests = l2.header_requests.lock().unwrap().clone();
        // The anchor updater polls first and reads the finalized head for its own lookup cache,
        // so the driver's read is the last one.
        let finalized_pos = requests
            .iter()
            .rposition(|tag| *tag == BlockNumberOrTag::Finalized)
            .expect("driver.step must read the finalized L2 head before validation");
        let validation_requests = &requests[finalized_pos + 1..];
        assert_eq!(validation_requests.len(), expected_checkpoints.len());
        for block in &expected_checkpoints {
            assert!(
                validation_requests.contains(block),
                "missing header request for {block:?} in {validation_requests:?}"
            );
        }
        let warns = warns.lock().unwrap();
        assert_eq!(warns.len(), 1, "expected one candidate failure warning, got {warns:?}");
        assert_eq!(warns[0].fields["game"], addr(0).to_string());
    }
}

/// A game whose final intermediate root is wrong is still disputed even when `root_claim` remains
/// canonical (matching how `challenger-e2e` / `Checkpoint::patch` corrupts CWIA roots on Anvil).
#[tokio::test]
async fn test_step_disputes_invalid_final_root_when_claimed_root_is_canonical() {
    let (l2, factory, root_15, root_20) = finalized_game_mocks(Some(20));
    let verifier = single_game_verifier(MockGameState {
        tee_prover: DEFAULT_TEE_PROVER,
        intermediate_output_roots: vec![root_15, BOGUS_ROOT],
        ..game_state_with_claim(20, root_20)
    });
    let zk = succeeded_zk_prover();
    let tx = default_tx_manager();
    let mut driver = test_driver(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        verifier,
        l2,
        Arc::<MockZkProofProvider>::clone(&zk),
        tx.clone(),
    );

    driver.step().await.unwrap();
    assert!(!driver.valid_games.contains(&addr(0)));
    assert_zk_requests(&zk, 1);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);

    factory.games.lock().unwrap().clear();
    driver.step().await.unwrap();
    assert_eq!(sent_disputes(&tx), vec![(addr(0), DisputeKind::Challenge)]);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
}

/// A valid game is revalidated every poll until its L2 block is finalized, then skipped.
///
/// Validation reads both checkpoint headers, so skipping it saves two header requests on the
/// second poll. The finalized head is read before any checkpoint: reading it afterwards would let
/// a fork that finalized mid-validation cache roots that were only checked on the abandoned fork.
#[rstest]
#[case::finalized(20, 2)]
#[case::not_finalized(15, 0)]
#[tokio::test]
async fn test_step_skips_revalidating_finalized_valid_games(
    #[case] finalized_block_number: u64,
    #[case] expected_saved_header_requests: usize,
) {
    let (l2, factory, root_15, root_20) = finalized_game_mocks(Some(finalized_block_number));
    let verifier = single_game_verifier(valid_tee_proposal(root_15, root_20));
    let mut driver =
        test_driver(factory, verifier, Arc::clone(&l2), default_zk_prover(), default_tx_manager());

    driver.step().await.unwrap();
    let first_step_header_requests = l2.header_requests.lock().unwrap().clone();
    driver.step().await.unwrap();
    let second_step_header_requests =
        l2.header_requests.lock().unwrap().len() - first_step_header_requests.len();

    let position = |block| first_step_header_requests.iter().position(|b| *b == block).unwrap();
    assert!(
        position(BlockNumberOrTag::Finalized) < position(BlockNumberOrTag::Number(15)),
        "finalized head must be read before validation: {first_step_header_requests:?}"
    );
    assert_eq!(
        first_step_header_requests.len() - second_step_header_requests,
        expected_saved_header_requests,
    );
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
}

/// A fraudulent ZK challenge filed against a game already cached as valid is still nullified.
#[tokio::test]
async fn test_step_nullifies_fraudulent_zk_challenge_against_cached_valid_game() {
    let (l2, factory, root_15, root_20) = finalized_game_mocks(Some(20));
    let valid_proposal = valid_tee_proposal(root_15, root_20);
    let verifier = single_game_verifier(valid_proposal.clone());
    let tx_manager = default_tx_manager();
    let mut driver =
        test_driver(factory, Arc::clone(&verifier), l2, succeeded_zk_prover(), tx_manager.clone());

    driver.step().await.unwrap();
    assert!(driver.valid_games.contains(&addr(0)), "first poll should cache the valid game");

    verifier.update_game(
        addr(0),
        MockGameState { zk_prover: ZK_PROVER_ADDR, countered_index: 2, ..valid_proposal },
    );
    driver.step().await.unwrap();
    assert!(driver.proof_manager.has_pending_proof(addr(0)), "proof should be requested");
    driver.step().await.unwrap();
    assert_eq!(sent_disputes(&tx_manager), vec![(addr(0), DisputeKind::Nullify)]);
}

#[tokio::test]
async fn test_step_invalid_game_submits_zk_challenge() {
    let (l2, factory, verifier) = invalid_game_mocks();
    let zk = succeeded_zk_prover();
    let tx = default_tx_manager();
    let mut driver = test_driver(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        verifier,
        l2,
        Arc::<MockZkProofProvider>::clone(&zk),
        tx.clone(),
    );

    driver.step().await.unwrap();
    assert_zk_requests(&zk, 1);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);
    assert!(tx.recorded_calls().is_empty());

    // Keep the game in progress for submission without rediscovering it afterward.
    factory.games.lock().unwrap().clear();
    driver.step().await.unwrap();
    assert_eq!(sent_disputes(&tx), vec![(addr(0), DisputeKind::Challenge)]);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
}

#[tokio::test]
async fn test_step_resolved_game_drops_completed_challenge() {
    let (l2, factory, verifier) = invalid_game_mocks();
    let zk = succeeded_zk_prover();
    let tx = default_tx_manager();
    let mut driver = test_driver(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        Arc::clone(&verifier),
        l2,
        Arc::clone(&zk),
        tx.clone(),
    );

    driver.step().await.unwrap();
    assert_zk_requests(&zk, 1);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);
    assert!(sent_disputes(&tx).is_empty());

    verifier.games.lock().unwrap().get_mut(&addr(0)).unwrap().status = GameStatus::ChallengerWins;
    factory.games.lock().unwrap().clear();
    driver.step().await.unwrap();

    assert!(sent_disputes(&tx).is_empty());
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
    assert_zk_requests(&zk, 1);
}

#[tokio::test]
async fn test_step_failed_submission_reuses_completed_proof() {
    let (l2, factory, verifier) = invalid_game_mocks();
    let zk = succeeded_zk_prover();
    let tx = MockTxManager::with_responses(vec![
        Err(TxManagerError::NonceTooLow),
        Ok(MockTxManager::receipt_with_status(true, DEFAULT_TX_HASH)),
    ]);
    let mut driver = test_driver(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        verifier,
        l2,
        Arc::<MockZkProofProvider>::clone(&zk),
        tx.clone(),
    );

    driver.step().await.unwrap();
    assert!(tx.recorded_calls().is_empty());
    driver.step().await.unwrap();
    assert_eq!(sent_disputes(&tx), vec![(addr(0), DisputeKind::Challenge)]);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);

    factory.games.lock().unwrap().clear();
    driver.step().await.unwrap();
    assert_eq!(sent_disputes(&tx), vec![(addr(0), DisputeKind::Challenge); 2]);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
    assert_zk_requests(&zk, 1);
}

#[tokio::test]
async fn test_run_cancellation() {
    let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
    let verifier = Arc::new(MockAggregateVerifier::new(HashMap::new()));
    let l2 = default_l2();

    let driver = test_driver(factory, verifier, l2, default_zk_prover(), default_tx_manager());
    driver.cancel.cancel();

    tokio::time::timeout(Duration::from_secs(2), driver.run())
        .await
        .expect("driver.run() should exit promptly after cancellation");
}

#[tokio::test]
async fn test_step_proof_retry_reuses_deterministic_session_id() {
    let (l2, factory, verifier) = invalid_game_mocks();
    let zk = Arc::new(MockZkProofProvider {
        state: Mutex::new(MockZkProofState {
            proof_status: ProofStatus::Failed,
            error_message: Some("transient backend error".into()),
            ..Default::default()
        }),
    });
    let tx = default_tx_manager();
    let mut driver = test_driver(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        verifier,
        l2,
        Arc::<MockZkProofProvider>::clone(&zk),
        tx.clone(),
    );

    // The prover service requeues a failed row only for the same deterministic session ID.
    driver.step().await.unwrap();
    assert_zk_requests(&zk, 1);
    driver.step().await.unwrap();
    assert_zk_requests(&zk, 2);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);
    assert!(tx.recorded_calls().is_empty());

    complete_zk_proof(&zk);
    factory.games.lock().unwrap().clear();
    driver.step().await.unwrap();
    assert_eq!(sent_disputes(&tx), vec![(addr(0), DisputeKind::Challenge)]);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
    assert_zk_requests(&zk, 2);
}

#[tokio::test]
async fn test_step_proof_exceeds_max_retries() {
    let (l2, factory, verifier) = invalid_game_mocks();
    let zk = Arc::new(MockZkProofProvider {
        state: Mutex::new(MockZkProofState {
            proof_status: ProofStatus::Failed,
            ..Default::default()
        }),
    });
    let tx = default_tx_manager();
    let mut driver = test_driver(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        verifier,
        l2,
        Arc::<MockZkProofProvider>::clone(&zk),
        tx.clone(),
    );

    driver.step().await.unwrap();
    assert_zk_requests(&zk, 1);
    let max_retries = DisputeProofManager::<MockL2Provider, MockZkProofProvider>::MAX_PROOF_RETRIES;
    for i in 0..max_retries {
        driver.step().await.unwrap();
        assert_zk_requests(&zk, i as usize + 2);
        assert_eq!(driver.proof_manager.pending_proofs_len(), 1);
        assert!(tx.recorded_calls().is_empty());
    }

    // Exhausting retries drops the attempt and puts the game into retry backoff.
    driver.step().await.unwrap();
    assert_zk_requests(&zk, 1 + max_retries as usize);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
    assert_eq!(driver.proof_manager.backed_off_games_len(), 1);
    assert!(driver.proof_manager.is_backed_off(addr(0)));
    assert!(tx.recorded_calls().is_empty());

    // Another step while in backoff stays idle without re-requesting the prover.
    driver.step().await.unwrap();
    assert_zk_requests(&zk, 1 + max_retries as usize);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
    assert_eq!(driver.proof_manager.backed_off_games_len(), 1);
}

#[tokio::test]
async fn test_step_backed_off_attempt_does_not_starve_bond_manager() {
    let (l2, factory, verifier) = invalid_game_mocks();
    let claim_addr = Address::repeat_byte(0xAA);
    let mut resolvable = mock_state(GameStatus::InProgress, claim_addr, 100);
    resolvable.bond_recipient = Address::repeat_byte(0xDD);
    resolvable.game_over = true;
    verifier.update_game(addr(1), resolvable);
    let bond_factory = Arc::new(MockDisputeGameFactory::new(vec![factory_game(1, 0)]));
    let zk = Arc::new(MockZkProofProvider {
        state: Mutex::new(MockZkProofState {
            proof_status: ProofStatus::Failed,
            ..Default::default()
        }),
    });
    let tx = MockTxManager::with_responses(vec![Ok(MockTxManager::receipt_with_status(
        true,
        DEFAULT_TX_HASH,
    ))]);
    let mut driver = test_driver(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        Arc::clone(&verifier),
        Arc::clone(&l2),
        Arc::<MockZkProofProvider>::clone(&zk),
        tx.clone(),
    );
    driver.bond_manager = Some(BondManager::new(
        BondManagerConfig {
            claim_addresses: vec![claim_addr],
            lookback_duration: Duration::MAX,
            discovery_interval: TEST_DISCOVERY_INTERVAL,
            metrics_enabled: false,
            anchor_state_registry: Address::ZERO,
        },
        bond_factory,
        Arc::new(MockDelayedWETHClient::new()),
        l2 as Arc<dyn base_proof_rpc::L2Provider>,
        TokioRuntime::new(),
    ));

    let max_retries = DisputeProofManager::<MockL2Provider, MockZkProofProvider>::MAX_PROOF_RETRIES;
    for _ in 0..=max_retries {
        driver.step().await.unwrap();
    }
    assert!(tx.recorded_calls().is_empty(), "bond manager must yield while retries are active");

    // Exhausting retries puts addr(0) into backoff, unblocking BondManager for addr(1).
    driver.step().await.unwrap();
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
    assert_eq!(driver.proof_manager.backed_off_games_len(), 1);
    let calls = tx.recorded_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].to, Some(addr(1)));
}

#[tokio::test]
async fn test_step_backoff_expiry_retries_tee_first_and_recovers() {
    let (_l2, _factory, root_15, root_20) = base_game_mocks();
    let prover = Arc::new(MockZkProofProvider {
        state: Mutex::new(MockZkProofState {
            proof_status: ProofStatus::Failed,
            ..Default::default()
        }),
    });
    let factory = single_game_factory();
    let tx = default_tx_manager();
    let mut driver = tee_driver(&prover, &factory, &tx);

    // Step 1 starts TEE; step 2 falls back to ZK; steps 3..=6 exhaust ZK retries into backoff.
    let max_retries = DisputeProofManager::<MockL2Provider, MockZkProofProvider>::MAX_PROOF_RETRIES;
    for _ in 0..(max_retries + 3) {
        driver.step().await.unwrap();
    }
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
    assert_eq!(driver.proof_manager.backed_off_games_len(), 1);
    assert!(tx.recorded_calls().is_empty());

    // Expire backoff deterministically and bring TEE back online.
    driver.proof_manager.expire_backoff(addr(0));
    {
        let mut state = prover.state.lock().unwrap();
        state.proof_status = ProofStatus::Succeeded;
        state.result = Some(ApiProofResult::Tee(TeeProofResult {
            aggregate_proposal: tee_proposal(root_20, root_15),
            intermediate_roots: vec![],
            tee_kind: TeeKind::AwsNitro,
            tee_signer: Address::ZERO,
        }));
    }

    // Step after expiry rediscovers the game, retries TEE-first, and nullifies via TEE.
    driver.step().await.unwrap();
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);
    assert!(matches!(
        prover.state.lock().unwrap().prove_block_range_log.last().unwrap().proof.request,
        ProofRequestKind::Tee(_)
    ));

    factory.games.lock().unwrap().clear();
    driver.step().await.unwrap();
    assert_eq!(sent_disputes(&tx), vec![(addr(0), DisputeKind::Nullify)]);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
    assert!(driver.proof_manager.retry_backoff(addr(0)).is_none());
}

#[tokio::test]
async fn test_step_repeated_exhaustion_runs_single_probe_and_doubles_backoff() {
    let (l2, factory, verifier) = invalid_game_mocks();
    let zk = Arc::new(MockZkProofProvider {
        state: Mutex::new(MockZkProofState {
            proof_status: ProofStatus::Failed,
            ..Default::default()
        }),
    });
    let tx = default_tx_manager();
    let mut driver = test_driver(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        verifier,
        l2,
        Arc::<MockZkProofProvider>::clone(&zk),
        tx,
    );

    let max_retries = DisputeProofManager::<MockL2Provider, MockZkProofProvider>::MAX_PROOF_RETRIES;
    for _ in 0..=(max_retries + 1) {
        driver.step().await.unwrap();
    }
    let initial_requests = 1 + max_retries as usize;
    assert_zk_requests(&zk, initial_requests);
    let first_backoff = driver.proof_manager.retry_backoff(addr(0)).unwrap();
    assert_eq!(first_backoff.backoff_count, 1);

    // Expire cooldown: the probe must run only one ZK attempt (zero retries) and double backoff.
    driver.proof_manager.expire_backoff(addr(0));
    driver.step().await.unwrap();
    assert_zk_requests(&zk, initial_requests + 1);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);

    let before_second = std::time::Instant::now();
    driver.step().await.unwrap();
    assert_zk_requests(&zk, initial_requests + 1);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
    let second_backoff = driver.proof_manager.retry_backoff(addr(0)).unwrap();
    assert_eq!(second_backoff.backoff_count, 2);
    assert!(
        second_backoff.retry_at.saturating_duration_since(before_second)
            >= DisputeProofManager::<MockL2Provider, MockZkProofProvider>::INITIAL_RETRY_BACKOFF
                * 2
    );
}

#[tokio::test]
async fn test_step_failed_initiation_after_backoff_expiry_reenters_backoff() {
    let (l2, factory, verifier) = invalid_game_mocks();
    let zk = Arc::new(MockZkProofProvider {
        state: Mutex::new(MockZkProofState {
            proof_status: ProofStatus::Failed,
            ..Default::default()
        }),
    });
    let tx = default_tx_manager();
    let mut driver = test_driver(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        verifier,
        l2,
        Arc::<MockZkProofProvider>::clone(&zk),
        tx,
    );

    let max_retries = DisputeProofManager::<MockL2Provider, MockZkProofProvider>::MAX_PROOF_RETRIES;
    for _ in 0..=(max_retries + 1) {
        driver.step().await.unwrap();
    }
    let initial_requests = 1 + max_retries as usize;
    assert_eq!(driver.proof_manager.retry_backoff(addr(0)).unwrap().backoff_count, 1);

    // Expire backoff while prover-service refuses new requests: initiation fails and advances backoff.
    driver.proof_manager.expire_backoff(addr(0));
    zk.state
        .lock()
        .unwrap()
        .prove_error_codes
        .push_back(ProverServiceClientError::ERROR_UNAVAILABLE);
    driver.step().await.unwrap();
    assert_zk_requests(&zk, initial_requests + 1);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
    assert!(driver.proof_manager.is_backed_off(addr(0)));
    assert_eq!(driver.proof_manager.retry_backoff(addr(0)).unwrap().backoff_count, 2);

    // Next step while backed off does not hammer prove_block_range.
    driver.step().await.unwrap();
    assert_zk_requests(&zk, initial_requests + 1);
}

#[tokio::test]
async fn test_step_revalidation_finding_game_valid_clears_backoff() {
    let (l2, factory, root_15, root_20) = base_game_mocks();
    let verifier = single_game_verifier(MockGameState {
        tee_prover: DEFAULT_TEE_PROVER,
        intermediate_output_roots: vec![root_15, BOGUS_ROOT],
        ..game_state(20)
    });
    let zk = Arc::new(MockZkProofProvider {
        state: Mutex::new(MockZkProofState {
            proof_status: ProofStatus::Failed,
            ..Default::default()
        }),
    });
    let tx = default_tx_manager();
    let mut driver = test_driver(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        Arc::clone(&verifier),
        l2,
        Arc::<MockZkProofProvider>::clone(&zk),
        tx,
    );

    let max_retries = DisputeProofManager::<MockL2Provider, MockZkProofProvider>::MAX_PROOF_RETRIES;
    for _ in 0..=(max_retries + 1) {
        driver.step().await.unwrap();
    }
    assert_eq!(driver.proof_manager.backed_off_games_len(), 1);

    // Expire backoff and make the game's roots match L2 (simulating L2 reorg/revalidation).
    driver.proof_manager.expire_backoff(addr(0));
    {
        let mut games = verifier.games.lock().unwrap();
        let game = games.get_mut(&addr(0)).unwrap();
        game.game_info.root_claim = root_20;
        game.intermediate_output_roots = vec![root_15, root_20];
    }
    driver.step().await.unwrap();

    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
    assert_eq!(driver.proof_manager.backed_off_games_len(), 0);
    assert!(driver.proof_manager.retry_backoff(addr(0)).is_none());
}

#[tokio::test]
async fn test_step_revalidation_finding_zk_challenge_legitimate_clears_backoff() {
    let (l2, factory, root_15, root_20) = base_game_mocks();
    let verifier = single_game_verifier(MockGameState {
        tee_prover: DEFAULT_TEE_PROVER,
        zk_prover: ZK_PROVER_ADDR,
        countered_index: 2,
        intermediate_output_roots: vec![root_15, root_20],
        ..game_state_with_claim(20, root_20)
    });
    let zk = Arc::new(MockZkProofProvider {
        state: Mutex::new(MockZkProofState {
            proof_status: ProofStatus::Failed,
            ..Default::default()
        }),
    });
    let tx = default_tx_manager();
    let mut driver = test_driver(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        Arc::clone(&verifier),
        l2,
        Arc::<MockZkProofProvider>::clone(&zk),
        tx,
    );

    let max_retries = DisputeProofManager::<MockL2Provider, MockZkProofProvider>::MAX_PROOF_RETRIES;
    for _ in 0..=(max_retries + 1) {
        driver.step().await.unwrap();
    }
    assert_eq!(driver.proof_manager.backed_off_games_len(), 1);

    // Expire backoff and make the challenged root diverge from L2 so the ZK challenge is legitimate.
    driver.proof_manager.expire_backoff(addr(0));
    {
        let mut games = verifier.games.lock().unwrap();
        let game = games.get_mut(&addr(0)).unwrap();
        game.intermediate_output_roots = vec![root_15, BOGUS_ROOT];
    }
    driver.step().await.unwrap();

    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
    assert_eq!(driver.proof_manager.backed_off_games_len(), 0);
    assert!(driver.proof_manager.retry_backoff(addr(0)).is_none());
}

#[tokio::test]
async fn test_step_scan_omission_preserves_backoff_and_prunes_after_missed_scans() {
    let (l2, factory, verifier) = invalid_game_mocks();
    let zk = Arc::new(MockZkProofProvider {
        state: Mutex::new(MockZkProofState {
            proof_status: ProofStatus::Failed,
            ..Default::default()
        }),
    });
    let tx = default_tx_manager();
    let mut driver = test_driver(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        verifier,
        l2,
        Arc::<MockZkProofProvider>::clone(&zk),
        tx,
    );

    let max_retries = DisputeProofManager::<MockL2Provider, MockZkProofProvider>::MAX_PROOF_RETRIES;
    for _ in 0..=(max_retries + 1) {
        driver.step().await.unwrap();
    }
    assert_eq!(driver.proof_manager.retry_backoff(addr(0)).unwrap().backoff_count, 1);

    // Expire backoff and start the probe.
    driver.proof_manager.expire_backoff(addr(0));
    driver.step().await.unwrap();
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);

    // Omit the game from the scan while the probe runs and fails: backoff_count must advance to 2.
    factory.games.lock().unwrap().clear();
    driver.step().await.unwrap();
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
    assert_eq!(driver.proof_manager.retry_backoff(addr(0)).unwrap().backoff_count, 2);
    assert_eq!(driver.proof_manager.retry_backoff(addr(0)).unwrap().missed_scans, 1);
    assert_eq!(driver.proof_manager.backed_off_games_len(), 1);

    // Sustained absence (resolved onchain) prunes the entry after BACKOFF_PRUNE_MISSED_SCANS scans.
    let threshold =
        DisputeProofManager::<MockL2Provider, MockZkProofProvider>::BACKOFF_PRUNE_MISSED_SCANS;
    for _ in 2..threshold {
        driver.step().await.unwrap();
        assert!(driver.proof_manager.retry_backoff(addr(0)).is_some());
    }
    driver.step().await.unwrap();
    assert!(driver.proof_manager.retry_backoff(addr(0)).is_none());
    assert_eq!(driver.proof_manager.backed_off_games_len(), 0);
}

// ── Retry-exhausted proof session recovery ────────────────────────────────

const EXHAUSTED: i32 = ProverServiceClientError::ERROR_RESOURCE_EXHAUSTED;

fn zk_session() -> String {
    ChallengerProofAdapter::snark_plonk_session_id(addr(0), 1, Address::ZERO)
}

fn tee_session() -> String {
    ChallengerProofAdapter::tee_session_id(addr(0), 1, Address::ZERO)
}

/// A ZK prover whose `prove_block_range` calls fail with `prove_error_codes` in order,
/// and whose `get_proof` calls for the ZK session return `zk_session_results` in order.
fn scripted_zk_prover(
    prove_error_codes: &[i32],
    zk_session_results: &[Result<ProofStatus, i32>],
) -> Arc<MockZkProofProvider> {
    Arc::new(MockZkProofProvider {
        state: Mutex::new(MockZkProofState {
            prove_error_codes: prove_error_codes.iter().copied().collect(),
            get_proof_results: HashMap::from([(
                zk_session(),
                zk_session_results.iter().copied().collect(),
            )]),
            ..Default::default()
        }),
    })
}

/// A driver for one invalid game with a TEE prover, so initiation tries TEE first.
fn tee_driver(
    prover: &Arc<MockZkProofProvider>,
    factory: &Arc<MockDisputeGameFactory>,
    tx: &MockTxManager,
) -> Driver<MockL2Provider, MockZkProofProvider, MockTxManager> {
    let (l2, _factory, root_15, _root_20) = base_game_mocks();
    let verifier = single_game_verifier(MockGameState {
        tee_prover: DEFAULT_TEE_PROVER,
        intermediate_output_roots: vec![root_15, BOGUS_ROOT],
        ..game_state(20)
    });
    test_driver_with_l1_provider(
        Arc::<MockDisputeGameFactory>::clone(factory),
        verifier,
        l2,
        Arc::clone(prover),
        tx.clone(),
        Arc::new(MockL1::success(DEFAULT_L1_HEAD, 100)),
    )
}

/// A TEE prover that refuses the first TEE request as retry-exhausted and reports
/// `tee_session_results` for the TEE session's next `get_proof` calls.
fn exhausted_tee_prover(
    tee_session_results: &[Result<ProofStatus, i32>],
) -> Arc<MockZkProofProvider> {
    let (_l2, _factory, root_15, root_20) = base_game_mocks();
    let prover = succeeded_tee_prover(tee_proposal(root_20, root_15));
    {
        let mut state = prover.state.lock().unwrap();
        state.prove_error_codes.push_back(EXHAUSTED);
        state
            .get_proof_results
            .insert(tee_session(), tee_session_results.iter().copied().collect());
    }
    prover
}

/// Asserts that every prove request so far targeted the TEE session, so no ZK fallback started.
fn assert_tee_requests(prover: &MockZkProofProvider, count: usize) {
    let state = prover.state.lock().unwrap();
    assert_eq!(state.prove_block_range_log.len(), count);
    for request in &state.prove_block_range_log {
        assert_eq!(request.proof.session_id, tee_session());
        assert!(matches!(request.proof.request, ProofRequestKind::Tee(_)));
    }
}

fn zk_driver(
    zk: &Arc<MockZkProofProvider>,
    factory: &Arc<MockDisputeGameFactory>,
    tx: &MockTxManager,
) -> Driver<MockL2Provider, MockZkProofProvider, MockTxManager> {
    let (l2, _factory, verifier) = invalid_game_mocks();
    test_driver(
        Arc::<MockDisputeGameFactory>::clone(factory),
        verifier,
        l2,
        Arc::clone(zk),
        tx.clone(),
    )
}

#[tokio::test]
async fn test_step_retry_exhausted_zk_session_is_reset_and_resubmitted() {
    let zk = scripted_zk_prover(&[EXHAUSTED], &[Ok(ProofStatus::Failed)]);
    zk.state.lock().unwrap().generation = Some(42);
    let factory = single_game_factory();
    let tx = default_tx_manager();
    let mut driver = zk_driver(&zk, &factory, &tx);

    driver.step().await.unwrap();
    assert_eq!(zk.state.lock().unwrap().delete_log, vec![zk_session()]);
    assert_eq!(
        zk.state.lock().unwrap().delete_requests,
        vec![DeleteProofRequest {
            session_id: zk_session(),
            expected_status: Some(ProofStatus::Failed),
            expected_generation: Some(42),
        }],
    );
    assert_zk_requests(&zk, 2);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);

    complete_zk_proof(&zk);
    factory.games.lock().unwrap().clear();
    driver.step().await.unwrap();
    assert_eq!(sent_disputes(&tx), vec![(addr(0), DisputeKind::Challenge)]);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
}

#[tokio::test]
async fn test_step_retry_exhausted_tee_session_is_reset_and_resubmitted() {
    let prover = exhausted_tee_prover(&[Ok(ProofStatus::Failed)]);
    prover.state.lock().unwrap().generation = Some(99);
    let factory = single_game_factory();
    let tx = default_tx_manager();
    let mut driver = tee_driver(&prover, &factory, &tx);

    driver.step().await.unwrap();
    assert_eq!(prover.state.lock().unwrap().delete_log, vec![tee_session()]);
    assert_eq!(
        prover.state.lock().unwrap().delete_requests,
        vec![DeleteProofRequest {
            session_id: tee_session(),
            expected_status: Some(ProofStatus::Failed),
            expected_generation: Some(99),
        }],
    );
    assert_tee_requests(&prover, 2);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);

    factory.games.lock().unwrap().clear();
    driver.step().await.unwrap();
    assert_eq!(sent_disputes(&tx), vec![(addr(0), DisputeKind::Nullify)]);
}

#[rstest]
#[case::queued(ProofStatus::Queued)]
#[case::running(ProofStatus::Running)]
#[tokio::test]
async fn test_step_retry_exhausted_tee_session_recovered_by_peer_is_adopted(
    #[case] peer_status: ProofStatus,
) {
    let prover = exhausted_tee_prover(&[Ok(peer_status)]);
    let factory = single_game_factory();
    let tx = default_tx_manager();
    let mut driver = tee_driver(&prover, &factory, &tx);

    driver.step().await.unwrap();
    assert!(prover.state.lock().unwrap().delete_log.is_empty());
    assert_tee_requests(&prover, 2);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);

    factory.games.lock().unwrap().clear();
    driver.step().await.unwrap();
    assert_tee_requests(&prover, 2);
    assert_eq!(sent_disputes(&tx), vec![(addr(0), DisputeKind::Nullify)]);
}

#[tokio::test]
async fn test_step_retry_exhausted_session_succeeded_by_peer_uses_its_result() {
    let zk = scripted_zk_prover(&[EXHAUSTED], &[Ok(ProofStatus::Succeeded)]);
    complete_zk_proof(&zk);
    let factory = single_game_factory();
    let tx = default_tx_manager();
    let mut driver = zk_driver(&zk, &factory, &tx);

    driver.step().await.unwrap();
    factory.games.lock().unwrap().clear();
    driver.step().await.unwrap();
    assert!(zk.state.lock().unwrap().delete_log.is_empty());
    assert_zk_requests(&zk, 2);
    assert_eq!(sent_disputes(&tx), vec![(addr(0), DisputeKind::Challenge)]);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
}

#[tokio::test]
async fn test_step_retry_exhausted_delete_of_requeued_session_replays_request() {
    // A peer requeued the session between this replica's get_proof and its delete.
    let prover = exhausted_tee_prover(&[Ok(ProofStatus::Failed)]);
    prover
        .state
        .lock()
        .unwrap()
        .delete_error_codes
        .push_back(ProverServiceClientError::ERROR_FAILED_PRECONDITION);
    let factory = single_game_factory();
    let tx = default_tx_manager();
    let mut driver = tee_driver(&prover, &factory, &tx);

    driver.step().await.unwrap();
    assert_eq!(prover.state.lock().unwrap().delete_log, vec![tee_session()]);
    assert_tee_requests(&prover, 2);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);

    factory.games.lock().unwrap().clear();
    driver.step().await.unwrap();
    assert_eq!(sent_disputes(&tx), vec![(addr(0), DisputeKind::Nullify)]);
}

#[tokio::test]
async fn test_step_retry_exhausted_session_deleted_by_peer_is_resubmitted() {
    let zk = scripted_zk_prover(&[EXHAUSTED], &[Err(ProverServiceClientError::ERROR_NOT_FOUND)]);
    let factory = single_game_factory();
    let tx = default_tx_manager();
    let mut driver = zk_driver(&zk, &factory, &tx);

    driver.step().await.unwrap();
    assert!(zk.state.lock().unwrap().delete_log.is_empty());
    assert_zk_requests(&zk, 2);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);
}

#[tokio::test]
async fn test_step_retry_exhausted_inspection_failure_skips_reset() {
    let zk = scripted_zk_prover(&[EXHAUSTED], &[Err(ProverServiceClientError::ERROR_UNAVAILABLE)]);
    let factory = single_game_factory();
    let tx = default_tx_manager();
    let mut driver = zk_driver(&zk, &factory, &tx);

    driver.step().await.unwrap();
    assert!(zk.state.lock().unwrap().delete_log.is_empty());
    assert_zk_requests(&zk, 1);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
}

#[tokio::test]
async fn test_step_retry_exhausted_cancelled_session_is_not_reset() {
    let zk = scripted_zk_prover(&[EXHAUSTED], &[Ok(ProofStatus::Failed)]);
    zk.state.lock().unwrap().error_message = Some(PROOF_REQUEST_CANCELLED_MESSAGE.into());
    let factory = single_game_factory();
    let tx = default_tx_manager();
    let mut driver = zk_driver(&zk, &factory, &tx);
    let (events, _subscriber) = CaptureEvents::install();

    driver.step().await.unwrap();
    assert!(zk.state.lock().unwrap().delete_log.is_empty());
    assert_zk_requests(&zk, 1);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
    assert!(tx.recorded_calls().is_empty());

    let events = events.lock().unwrap();
    let skipped: Vec<_> = events
        .iter()
        .filter(|event| {
            event.fields["message"]
                == "Retry-exhausted proof request was cancelled, not resetting it"
        })
        .collect();
    assert_eq!(skipped.len(), 1, "expected one cancelled-session log, got {events:?}");
    assert_eq!(skipped[0].level, Level::INFO);
    assert_eq!(skipped[0].fields["session_id"], zk_session());
}

#[tokio::test]
async fn test_step_retry_exhausted_reprove_resets_session() {
    let zk = Arc::new(MockZkProofProvider {
        state: Mutex::new(MockZkProofState {
            proof_status: ProofStatus::Failed,
            ..Default::default()
        }),
    });
    let factory = single_game_factory();
    let tx = default_tx_manager();
    let mut driver = zk_driver(&zk, &factory, &tx);

    driver.step().await.unwrap();
    assert_zk_requests(&zk, 1);

    zk.state.lock().unwrap().prove_error_codes.push_back(EXHAUSTED);
    let (events, _subscriber) = CaptureEvents::install();
    driver.step().await.unwrap();
    assert_eq!(zk.state.lock().unwrap().delete_log, vec![zk_session()]);
    assert_zk_requests(&zk, 3);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);

    let events = events.lock().unwrap();
    let resets: Vec<_> = events
        .iter()
        .filter(|event| {
            event.fields["message"] == "Deleted retry-exhausted proof request for resubmission"
        })
        .collect();
    assert_eq!(resets.len(), 1, "expected one reset log, got {events:?}");
    assert_eq!(resets[0].fields.get("game"), Some(&addr(0).to_string()));
}

#[tokio::test]
async fn test_step_retry_exhausted_resubmit_refusal_does_not_reset_again() {
    // Initiation refused twice: one reset, then the request fails as before.
    let zk = scripted_zk_prover(&[EXHAUSTED, EXHAUSTED], &[Ok(ProofStatus::Failed)]);
    let factory = single_game_factory();
    let tx = default_tx_manager();
    let mut driver = zk_driver(&zk, &factory, &tx);

    driver.step().await.unwrap();
    assert_eq!(zk.state.lock().unwrap().delete_log, vec![zk_session()]);
    assert_zk_requests(&zk, 2);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);

    // A reset spent at initiation also bounds the attempt's later reproves.
    let zk = scripted_zk_prover(&[EXHAUSTED], &[Ok(ProofStatus::Failed)]);
    let mut driver = zk_driver(&zk, &factory, &tx);
    driver.step().await.unwrap();
    assert_zk_requests(&zk, 2);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);

    {
        let mut state = zk.state.lock().unwrap();
        state.proof_status = ProofStatus::Failed;
        state.prove_error_codes.push_back(EXHAUSTED);
    }
    driver.step().await.unwrap();
    assert_eq!(zk.state.lock().unwrap().delete_log, vec![zk_session()]);
    assert_zk_requests(&zk, 3);
    // The refused reprove spends a retry and keeps the attempt on the retry path.
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);
    assert!(tx.recorded_calls().is_empty());
}

#[tokio::test]
async fn test_step_retry_exhausted_delete_failure_skips_resubmit() {
    let zk = scripted_zk_prover(&[EXHAUSTED], &[Ok(ProofStatus::Failed)]);
    zk.state
        .lock()
        .unwrap()
        .delete_error_codes
        .push_back(ProverServiceClientError::ERROR_UNAVAILABLE);
    let factory = single_game_factory();
    let tx = default_tx_manager();
    let mut driver = zk_driver(&zk, &factory, &tx);
    let (events, _subscriber) = CaptureEvents::install();

    driver.step().await.unwrap();
    assert_eq!(zk.state.lock().unwrap().delete_log, vec![zk_session()]);
    assert_zk_requests(&zk, 1);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);

    let events = events.lock().unwrap();
    let warnings: Vec<_> = events
        .iter()
        .filter(|event| event.fields["message"] == "Failed to delete retry-exhausted proof request")
        .collect();
    assert_eq!(warnings.len(), 1, "expected one delete-failure warning, got {events:?}");
    assert_eq!(warnings[0].level, Level::WARN);
    assert_eq!(warnings[0].fields["session_id"], zk_session());
}

#[tokio::test]
async fn test_step_other_prove_errors_do_not_reset_session() {
    for code in [
        ProverServiceClientError::ERROR_UNAVAILABLE,
        ProverServiceClientError::ERROR_FAILED_PRECONDITION,
        ProverServiceClientError::ERROR_NOT_FOUND,
    ] {
        let zk = scripted_zk_prover(&[code], &[]);
        let factory = single_game_factory();
        let tx = default_tx_manager();
        let mut driver = zk_driver(&zk, &factory, &tx);

        driver.step().await.unwrap();
        assert!(zk.state.lock().unwrap().delete_log.is_empty(), "code {code}");
        assert_zk_requests(&zk, 1);
        assert_eq!(driver.proof_manager.pending_proofs_len(), 0, "code {code}");
    }
}

#[tokio::test]
async fn test_step_recreated_attempt_resets_exhausted_session_again() {
    let zk = scripted_zk_prover(
        &[EXHAUSTED, EXHAUSTED],
        &[Ok(ProofStatus::Failed), Ok(ProofStatus::Failed)],
    );
    let factory = single_game_factory();
    let tx = default_tx_manager();
    let mut driver = zk_driver(&zk, &factory, &tx);

    driver.step().await.unwrap();
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
    assert_eq!(zk.state.lock().unwrap().delete_log.len(), 1);

    // The next scan rediscovers the game and starts a new attempt for the same session.
    zk.state.lock().unwrap().prove_error_codes.push_back(EXHAUSTED);
    driver.step().await.unwrap();
    assert_eq!(zk.state.lock().unwrap().delete_log, vec![zk_session(), zk_session()]);
    assert_zk_requests(&zk, 4);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);
}

// ── Prover key rotation ───────────────────────────────────────────────────

const PROVER_ADDR_BEFORE_ROTATION: Address = Address::new([0x1A; 20]);
const PROVER_ADDR_AFTER_ROTATION: Address = Address::new([0x1B; 20]);

/// A transaction manager whose sender, and so the challenger's prover address, is `sender`.
fn tx_manager_signing_as(sender: Address) -> MockTxManager {
    MockTxManager { sender_address: sender, ..default_tx_manager() }
}

#[tokio::test]
async fn test_step_rotated_prover_address_starts_new_zk_session() {
    let zk = default_zk_prover();
    let factory = single_game_factory();
    let mut driver = zk_driver(&zk, &factory, &tx_manager_signing_as(PROVER_ADDR_BEFORE_ROTATION));
    driver.step().await.unwrap();
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);

    // The challenger restarts with a rotated key while the prover service still
    // stores the session requested under the old key.
    let tx = tx_manager_signing_as(PROVER_ADDR_AFTER_ROTATION);
    let mut driver = zk_driver(&zk, &factory, &tx);
    driver.step().await.unwrap();
    {
        let state = zk.state.lock().unwrap();
        let [before, after] = state.prove_block_range_log.as_slice() else {
            panic!("expected two prove requests, got {:?}", state.prove_block_range_log);
        };
        assert_ne!(after.proof.session_id, before.proof.session_id);
        let ProofRequestKind::SnarkPlonk(request) = &after.proof.request else {
            panic!("expected ZK request");
        };
        assert_eq!(request.prover_address, PROVER_ADDR_AFTER_ROTATION);
    }
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);

    complete_zk_proof(&zk);
    factory.games.lock().unwrap().clear();
    driver.step().await.unwrap();
    assert_eq!(sent_disputes(&tx), vec![(addr(0), DisputeKind::Challenge)]);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
}

#[tokio::test]
async fn test_step_rotated_prover_address_starts_new_tee_session() {
    let (_l2, _factory, root_15, root_20) = base_game_mocks();
    let prover = succeeded_tee_prover(tee_proposal(root_20, root_15));
    let factory = single_game_factory();
    let mut driver =
        tee_driver(&prover, &factory, &tx_manager_signing_as(PROVER_ADDR_BEFORE_ROTATION));
    driver.step().await.unwrap();
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);

    let tx = tx_manager_signing_as(PROVER_ADDR_AFTER_ROTATION);
    let mut driver = tee_driver(&prover, &factory, &tx);
    driver.step().await.unwrap();
    {
        let state = prover.state.lock().unwrap();
        // The TEE request is accepted, so no ZK fallback starts.
        let [before, after] = state.prove_block_range_log.as_slice() else {
            panic!("expected two prove requests, got {:?}", state.prove_block_range_log);
        };
        assert_ne!(after.proof.session_id, before.proof.session_id);
        let ProofRequestKind::Tee(request) = &after.proof.request else {
            panic!("expected TEE request, got {:?}", after.proof.request);
        };
        assert_eq!(request.proof.proposer, PROVER_ADDR_AFTER_ROTATION);
    }
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);

    factory.games.lock().unwrap().clear();
    driver.step().await.unwrap();
    assert_eq!(sent_disputes(&tx), vec![(addr(0), DisputeKind::Nullify)]);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
}

// ── TEE-first proof sourcing tests ─────────────────────────────────────────

#[tokio::test]
async fn test_step_invalid_game_tee_fails_zk_succeeds() {
    let (l2, factory, verifier) = invalid_game_mocks();
    let zk = succeeded_zk_prover();
    let tx = default_tx_manager();
    let l1 = Arc::new(MockL1::failure("unavailable"));
    let mut driver = test_driver_with_l1_provider(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        verifier,
        l2,
        Arc::<MockZkProofProvider>::clone(&zk),
        tx.clone(),
        Arc::<MockL1>::clone(&l1),
    );

    driver.step().await.unwrap();
    assert_zk_requests(&zk, 1);
    assert_eq!(*l1.header_by_hash_requests.lock().unwrap(), vec![DEFAULT_L1_HEAD]);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);
    assert!(tx.recorded_calls().is_empty());

    factory.games.lock().unwrap().clear();
    driver.step().await.unwrap();
    assert_eq!(sent_disputes(&tx), vec![(addr(0), DisputeKind::Challenge)]);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
}

#[tokio::test]
async fn test_step_invalid_game_tee_proof_succeeds() {
    // TEE proof succeeds → submitted directly without ZK.
    let (l2, factory, root_15, root_20) = base_game_mocks();

    let verifier = single_game_verifier(MockGameState {
        tee_prover: DEFAULT_TEE_PROVER,
        // root_15 is correct, index 1 is bogus — invalid_index == 1
        intermediate_output_roots: vec![root_15, BOGUS_ROOT],
        ..game_state(20)
    });

    let l1_head = Arc::new(MockL1::success(DEFAULT_L1_HEAD, 100));

    let aggregate_proposal = tee_proposal(root_20, root_15);
    let proof_requester = succeeded_tee_prover(aggregate_proposal);

    let tx_manager = default_tx_manager();

    let mut driver = test_driver_with_l1_provider(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        Arc::clone(&verifier),
        l2,
        Arc::clone(&proof_requester),
        tx_manager.clone(),
        l1_head,
    );

    driver.step().await.unwrap();
    {
        let prove_block_range_log = &proof_requester.state.lock().unwrap().prove_block_range_log;
        assert_eq!(prove_block_range_log.len(), 1, "TEE proof should be requested once");
        assert!(
            matches!(
                &prove_block_range_log[0].proof.request,
                ProofRequestKind::Tee(request) if request.proof.l1_head_number == 100
            ),
            "TEE request must include the resolved L1 head number",
        );
    }
    assert!(tx_manager.recorded_calls().is_empty());
    factory.games.lock().unwrap().clear();
    driver.step().await.unwrap();
    assert_eq!(sent_disputes(&tx_manager), vec![(addr(0), DisputeKind::Nullify)]);
    assert_eq!(proof_requester.state.lock().unwrap().prove_block_range_log.len(), 1);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
}

#[tokio::test]
async fn test_step_nullified_tee_prover_drops_completed_nullification() {
    let (l2, factory, root_15, root_20) = base_game_mocks();
    let verifier = single_game_verifier(MockGameState {
        tee_prover: DEFAULT_TEE_PROVER,
        intermediate_output_roots: vec![root_15, BOGUS_ROOT],
        ..game_state(20)
    });
    let prover = succeeded_tee_prover(tee_proposal(root_20, root_15));
    let tx = default_tx_manager();
    let mut driver = test_driver_with_l1_provider(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        Arc::clone(&verifier),
        l2,
        Arc::clone(&prover),
        tx.clone(),
        Arc::new(MockL1::success(DEFAULT_L1_HEAD, 100)),
    );

    driver.step().await.unwrap();
    {
        let state = prover.state.lock().unwrap();
        assert_eq!(state.prove_block_range_log.len(), 1);
        assert!(matches!(state.prove_block_range_log[0].proof.request, ProofRequestKind::Tee(_)));
    }
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);
    assert!(sent_disputes(&tx).is_empty());

    verifier.games.lock().unwrap().get_mut(&addr(0)).unwrap().tee_prover = Address::ZERO;
    factory.games.lock().unwrap().clear();
    driver.step().await.unwrap();

    assert!(sent_disputes(&tx).is_empty());
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
    assert_eq!(prover.state.lock().unwrap().prove_block_range_log.len(), 1);
}

#[tokio::test]
async fn test_step_tee_contract_revert_falls_back_to_zk() {
    // TEE proof succeeds but the onchain nullify() call reverts.
    // Contract-level failures are proof-specific enough to fall back to ZK.
    let (l2, factory, root_15, root_20) = base_game_mocks();

    let verifier = single_game_verifier(MockGameState {
        tee_prover: DEFAULT_TEE_PROVER,
        // root_15 is correct, index 1 is bogus — invalid_index == 1
        intermediate_output_roots: vec![root_15, BOGUS_ROOT],
        ..game_state(20)
    });

    let l1_head = Arc::new(MockL1::success(DEFAULT_L1_HEAD, 100));

    let aggregate_proposal = tee_proposal(root_20, root_15);
    let zk = succeeded_tee_prover(aggregate_proposal);

    // TEE nullify() tx reverts, ZK challenge() tx succeeds.
    let tx_manager = MockTxManager::with_responses(vec![
        Err(TxManagerError::ExecutionReverted {
            reason: Some("unexpected contract revert".to_string()),
            data: None,
        }),
        Ok(MockTxManager::receipt_with_status(true, DEFAULT_TX_HASH)),
    ]);

    let mut driver = test_driver_with_l1_provider(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        Arc::clone(&verifier),
        l2,
        Arc::clone(&zk),
        tx_manager.clone(),
        l1_head,
    );

    // Step 1: TEE proof job is initiated.
    driver.step().await.unwrap();

    // Step 2: TEE proof is polled, nullify() tx fails, falls back to ZK.
    driver.step().await.unwrap();

    assert_tee_then_zk_requests(&zk);
    assert_eq!(sent_disputes(&tx_manager), vec![(addr(0), DisputeKind::Nullify)]);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);

    complete_zk_proof(&zk);

    // Keep the game in-progress so the pending fallback proof reaches
    // submit_dispute(), but remove it from the scan batch so the same tick
    // cannot re-discover it after the successful fallback submission.
    factory.games.lock().unwrap().clear();

    // Step 3: ZK proof polled → Succeeded → challenge tx submitted → entry cleaned up.
    driver.step().await.unwrap();
    assert_eq!(
        sent_disputes(&tx_manager),
        vec![(addr(0), DisputeKind::Nullify), (addr(0), DisputeKind::Challenge)]
    );
    assert_tee_then_zk_requests(&zk);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
}

#[tokio::test]
async fn test_step_invalid_tee_result_falls_back_to_zk_without_timeout() {
    let (l2, factory, root_15, _root_20) = base_game_mocks();

    let verifier = single_game_verifier(MockGameState {
        tee_prover: DEFAULT_TEE_PROVER,
        intermediate_output_roots: vec![root_15, BOGUS_ROOT],
        ..game_state(20)
    });

    let l1_head = Arc::new(MockL1::success(DEFAULT_L1_HEAD, 100));

    let bad_aggregate_proposal = tee_proposal(B256::repeat_byte(0x42), root_15);
    let proof_requester = succeeded_tee_prover(bad_aggregate_proposal);

    let tx = default_tx_manager();
    let mut driver = test_driver_with_l1_provider(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        verifier,
        l2,
        Arc::<MockZkProofProvider>::clone(&proof_requester),
        tx.clone(),
        l1_head,
    );

    // Step 1: TEE proof job is initiated.
    driver.step().await.unwrap();

    // Step 2: completed TEE proof has the wrong root, so the driver should
    // immediately transition to ZK fallback instead of waiting for timeout.
    driver.step().await.unwrap();

    assert_tee_then_zk_requests(&proof_requester);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);
    assert!(tx.recorded_calls().is_empty());

    complete_zk_proof(&proof_requester);
    factory.games.lock().unwrap().clear();
    driver.step().await.unwrap();
    assert_eq!(sent_disputes(&tx), vec![(addr(0), DisputeKind::Challenge)]);
    assert_tee_then_zk_requests(&proof_requester);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
}

// ──────────────────────────────────────────────────────────────────────────
// Path 2: Correct TEE proof challenged with wrong ZK proof → nullify ZK
// ──────────────────────────────────────────────────────────────────────────

/// Builds mocks for a Path 2 (`FraudulentZkChallenge`) scenario.
///
/// The game at `addr(0)` has both TEE and ZK provers set with
/// `countered_index = 2` (1-based), meaning the challenged intermediate
/// root is at 0-based index 1 (block 20).
///
/// Layout: starting=10, `l2_block=20`, interval=5, checkpoints at 15 and 20.
/// `correct_root_at_20` controls whether the onchain root at index 1
/// (block 20) matches the L2-computed root:
/// - `true`: onchain root is correct → ZK challenge was fraudulent → nullify.
/// - `false`: onchain root is bogus → ZK challenge was legitimate → skip.
fn fraudulent_zk_challenge_mocks(
    correct_root_at_20: bool,
) -> (Arc<MockL2Provider>, Arc<MockDisputeGameFactory>, Arc<MockAggregateVerifier>) {
    let (l2, factory, root_15, root_20) = base_game_mocks();
    let onchain_root_at_20 = if correct_root_at_20 { root_20 } else { BOGUS_ROOT };

    let verifier = single_game_verifier(MockGameState {
        zk_prover: ZK_PROVER_ADDR,
        tee_prover: DEFAULT_TEE_PROVER,
        intermediate_output_roots: vec![root_15, onchain_root_at_20],
        countered_index: 2, // 1-based → challenged_index = 1
        ..game_state(20)
    });

    (l2, factory, verifier)
}

#[tokio::test]
async fn test_step_fraudulent_zk_challenge_legitimate_skips() {
    // The onchain root at the challenged index is wrong, meaning the ZK
    // challenge was legitimate. The driver should skip without initiating
    // a proof.
    let (l2, factory, verifier) = fraudulent_zk_challenge_mocks(false);

    let mut driver = test_driver(factory, verifier, l2, default_zk_prover(), default_tx_manager());
    driver.step().await.unwrap();

    assert!(
        driver.proof_manager.pending_proofs_len() == 0,
        "no proof should be initiated when the ZK challenge is legitimate"
    );
}

#[tokio::test]
async fn test_step_fraudulent_zk_challenge_nullifies() {
    // The onchain root at the challenged index is correct, meaning the
    // ZK challenge was fraudulent. The driver should initiate a ZK proof
    // with DisputeIntent::Nullify.
    let (l2, factory, verifier) = fraudulent_zk_challenge_mocks(true);

    let zk = succeeded_zk_prover();
    let tx = default_tx_manager();
    let mut driver = test_driver(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        verifier,
        l2,
        Arc::<MockZkProofProvider>::clone(&zk),
        tx.clone(),
    );
    driver.step().await.unwrap();
    assert_zk_requests(&zk, 1);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);
    assert!(tx.recorded_calls().is_empty());

    factory.games.lock().unwrap().clear();
    driver.step().await.unwrap();
    assert_eq!(sent_disputes(&tx), vec![(addr(0), DisputeKind::Nullify)]);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
}

#[tokio::test]
async fn test_step_nullified_zk_prover_drops_completed_nullification() {
    let (l2, factory, verifier) = fraudulent_zk_challenge_mocks(true);
    let zk = succeeded_zk_prover();
    let tx = default_tx_manager();
    let mut driver = test_driver(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        Arc::clone(&verifier),
        l2,
        Arc::clone(&zk),
        tx.clone(),
    );

    driver.step().await.unwrap();
    assert_zk_requests(&zk, 1);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);
    assert!(sent_disputes(&tx).is_empty());

    verifier.games.lock().unwrap().get_mut(&addr(0)).unwrap().zk_prover = Address::ZERO;
    factory.games.lock().unwrap().clear();
    driver.step().await.unwrap();

    assert!(sent_disputes(&tx).is_empty());
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
    assert_zk_requests(&zk, 1);
}

#[tokio::test]
async fn test_step_fraudulent_zk_challenge_nullifies_despite_earlier_invalid_root() {
    // Regression: an earlier intermediate root (index 0) is invalid, but the
    // challenged root (index 1) is correct. The ZK challenge targets a valid
    // root, so it is fraudulent and must be nullified. Previously the
    // challenger incorrectly skipped because the first invalid index was
    // <= the challenged index.
    let (l2, factory, _root_15, root_20) = base_game_mocks();

    let verifier = single_game_verifier(MockGameState {
        zk_prover: ZK_PROVER_ADDR,
        tee_prover: DEFAULT_TEE_PROVER,
        // Index 0 is bogus, index 1 (challenged) is correct.
        intermediate_output_roots: vec![BOGUS_ROOT, root_20],
        countered_index: 2, // 1-based → challenged_index = 1
        ..game_state(20)
    });

    let zk = succeeded_zk_prover();
    let tx = default_tx_manager();
    let mut driver = test_driver(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        verifier,
        l2,
        Arc::<MockZkProofProvider>::clone(&zk),
        tx.clone(),
    );
    driver.step().await.unwrap();
    assert_zk_requests(&zk, 1);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);
    assert!(tx.recorded_calls().is_empty());

    factory.games.lock().unwrap().clear();
    driver.step().await.unwrap();
    assert_eq!(sent_disputes(&tx), vec![(addr(0), DisputeKind::Nullify)]);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
}

// ──────────────────────────────────────────────────────────────────────────
// Path 3: Wrong ZK proposal → nullify with ZK
// ──────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn test_step_invalid_zk_proposal_initiates_zk_nullification() {
    // A game proposed with a ZK proof (tee_prover == ZERO, zk_prover != ZERO)
    // with invalid intermediate roots should trigger a ZK proof with
    // DisputeIntent::Nullify.
    let (l2, factory, root_15, _root_20) = base_game_mocks();

    let verifier = single_game_verifier(MockGameState {
        zk_prover: ZK_PROVER_ADDR,
        intermediate_output_roots: vec![root_15, BOGUS_ROOT],
        ..game_state(20)
    });

    let zk = succeeded_zk_prover();
    let tx = default_tx_manager();
    let mut driver = test_driver(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        verifier,
        l2,
        Arc::<MockZkProofProvider>::clone(&zk),
        tx.clone(),
    );
    driver.step().await.unwrap();
    assert_zk_requests(&zk, 1);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);
    assert!(tx.recorded_calls().is_empty());

    factory.games.lock().unwrap().clear();
    driver.step().await.unwrap();
    assert_eq!(sent_disputes(&tx), vec![(addr(0), DisputeKind::Nullify)]);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
}

// ──────────────────────────────────────────────────────────────────────────
// Dual-proof games: both TEE and ZK proofs verified (no challenge)
// ──────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn test_step_dual_proof_invalid_tee_request_failure_falls_back_to_zk_nullify() {
    // A game with both TEE and ZK proofs verified (via verifyProposalProof,
    // not challenge) where the output roots are invalid and the TEE request
    // fails should fall back to a ZK proof with DisputeIntent::Nullify.
    let (l2, factory, root_15, _root_20) = base_game_mocks();

    let verifier = single_game_verifier(MockGameState {
        tee_prover: DEFAULT_TEE_PROVER,
        zk_prover: ZK_PROVER_ADDR,
        intermediate_output_roots: vec![root_15, BOGUS_ROOT],
        ..game_state(20)
    });

    let zk = succeeded_zk_prover();
    let tx = default_tx_manager();
    let mut driver = test_driver(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        verifier,
        l2,
        Arc::<MockZkProofProvider>::clone(&zk),
        tx.clone(),
    );
    driver.step().await.unwrap();
    assert_zk_requests(&zk, 1);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);
    assert!(tx.recorded_calls().is_empty());

    factory.games.lock().unwrap().clear();
    driver.step().await.unwrap();
    assert_eq!(sent_disputes(&tx), vec![(addr(0), DisputeKind::Nullify)]);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
}

#[tokio::test]
async fn test_step_dual_proof_invalid_with_tee_provider_nullifies_tee_first() {
    // A game with both TEE and ZK proofs verified where output roots are
    // invalid and a TEE provider is available should attempt TEE nullification
    // first (fast path). After TEE nullification the game will be rescanned
    // as InvalidZkProposal on the next tick.
    let (l2, factory, root_15, root_20) = base_game_mocks();

    let verifier = single_game_verifier(MockGameState {
        tee_prover: DEFAULT_TEE_PROVER,
        zk_prover: ZK_PROVER_ADDR,
        intermediate_output_roots: vec![root_15, BOGUS_ROOT],
        ..game_state(20)
    });

    let l1_head = Arc::new(MockL1::success(DEFAULT_L1_HEAD, 100));

    let aggregate_proposal = tee_proposal(root_20, root_15);
    let proof_requester = succeeded_tee_prover(aggregate_proposal);

    let tx_manager = MockTxManager::with_responses(vec![
        Ok(MockTxManager::receipt_with_status(true, DEFAULT_TX_HASH)),
        Ok(MockTxManager::receipt_with_status(true, DEFAULT_TX_HASH)),
    ]);

    let mut driver = test_driver_with_l1_provider(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        Arc::clone(&verifier),
        l2,
        Arc::<MockZkProofProvider>::clone(&proof_requester),
        tx_manager.clone(),
        l1_head,
    );

    driver.step().await.unwrap();
    assert!(tx_manager.recorded_calls().is_empty());
    factory.games.lock().unwrap().clear();
    driver.step().await.unwrap();
    assert_eq!(sent_disputes(&tx_manager), vec![(addr(0), DisputeKind::Nullify)]);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);

    verifier.update_game(
        addr(0),
        MockGameState {
            tee_prover: Address::ZERO,
            zk_prover: ZK_PROVER_ADDR,
            intermediate_output_roots: vec![root_15, BOGUS_ROOT],
            ..game_state(20)
        },
    );
    factory.games.lock().unwrap().push(factory_game(0, 1));
    driver.step().await.unwrap();
    assert_tee_then_zk_requests(&proof_requester);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);
    assert_eq!(sent_disputes(&tx_manager), vec![(addr(0), DisputeKind::Nullify)]);

    complete_zk_proof(&proof_requester);
    factory.games.lock().unwrap().clear();
    driver.step().await.unwrap();
    assert_eq!(sent_disputes(&tx_manager), vec![(addr(0), DisputeKind::Nullify); 2]);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
}

// ──────────────────────────────────────────────────────────────────────────
// Checkpoint count mismatch (stale interval) surfaces as an error
// ──────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn test_step_checkpoint_count_mismatch_surfaces_error() {
    // After a governance `setImplementation` changes `INTERMEDIATE_BLOCK_INTERVAL`,
    // the cached stale interval produces a `CheckpointCountMismatch`
    // error. This error must NOT be silently swallowed — it should
    // propagate as a per-game error so operators notice.
    //
    // Setup: starting=10, l2_block=20, span=10.
    // Onchain impl uses interval=10 → stores 1 intermediate root.
    // But we configure the mock so the scanner resolves interval=5
    // (the default mock value), which expects 2 intermediate roots.
    // This triggers CheckpointCountMismatch { expected: 2, actual: 1 }.
    let factory = single_game_factory();

    let verifier = single_game_verifier(MockGameState {
        tee_prover: DEFAULT_TEE_PROVER,
        // Onchain: only 1 intermediate root (as if interval=10).
        intermediate_output_roots: vec![BOGUS_ROOT],
        ..game_state(20)
    });

    // The mock verifier's `read_intermediate_block_interval` returns 5,
    // so the scanner caches interval=5. With span=10, the validator
    // expects 10/5 = 2 intermediate roots, but only 1 is onchain.
    let l2 = default_l2();

    let mut driver = test_driver(factory, verifier, l2, default_zk_prover(), default_tx_manager());

    // step() should succeed (per-game errors are caught at the candidate
    // level), but the game should not have a dispute attempt because the mismatch
    // error prevents silent skipping and instead logs an error.
    driver.step().await.unwrap();

    assert!(
        driver.proof_manager.pending_proofs_len() == 0,
        "no proof should be initiated when checkpoint count mismatches — \
         the error should be surfaced, not silently swallowed"
    );
}

#[tokio::test]
async fn test_step_proof_timeout_reuses_session_without_submitting() {
    let (l2, factory, verifier) = invalid_game_mocks();
    let zk = default_zk_prover();
    let tx = default_tx_manager();
    let mut driver = test_driver_with_timeout(
        factory,
        verifier,
        l2,
        Arc::<MockZkProofProvider>::clone(&zk),
        tx.clone(),
        Arc::new(MockL1::failure("TEE request build fails, falling back to ZK")),
        Duration::ZERO,
    );
    driver.step().await.unwrap();
    assert_zk_requests(&zk, 1);
    assert!(tx.recorded_calls().is_empty());

    driver.step().await.unwrap();
    assert_zk_requests(&zk, 2);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);
    assert!(tx.recorded_calls().is_empty());
}

#[tokio::test]
async fn test_step_zk_invalid_proof_ignores_game_without_reproving_or_resubmitting() {
    let (l2, factory, verifier) = invalid_game_mocks();
    let zk = succeeded_zk_prover();
    let tx = MockTxManager::new(Err(TxManagerError::ExecutionReverted {
        reason: None,
        data: Some(Bytes::from(invalid_proof_selector().to_vec())),
    }));
    let mut driver =
        test_driver(factory, verifier, l2, Arc::<MockZkProofProvider>::clone(&zk), tx.clone());

    driver.step().await.unwrap();
    assert_zk_requests(&zk, 1);
    assert!(tx.recorded_calls().is_empty());
    driver.step().await.unwrap();
    assert_eq!(driver.proof_manager.ignored_games_len(), 1);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
    assert_zk_requests(&zk, 1);
    assert_eq!(sent_disputes(&tx), vec![(addr(0), DisputeKind::Challenge)]);

    driver.step().await.unwrap();
    assert_eq!(driver.proof_manager.ignored_games_len(), 1);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
    assert_zk_requests(&zk, 1);
    assert_eq!(sent_disputes(&tx), vec![(addr(0), DisputeKind::Challenge)]);
}

#[tokio::test]
async fn test_step_skips_bond_claiming_while_proof_is_pending_and_caps_one_tx_per_step() {
    let claim_addr = Address::repeat_byte(0xAA);
    let (l2, factory, verifier) = invalid_game_mocks();
    let mut resolvable = mock_state(GameStatus::InProgress, claim_addr, 100);
    resolvable.bond_recipient = Address::repeat_byte(0xDD);
    resolvable.game_over = true;
    verifier.update_game(addr(1), resolvable.clone());
    verifier.update_game(addr(2), resolvable);
    let bond_factory =
        Arc::new(MockDisputeGameFactory::new(vec![factory_game(1, 0), factory_game(2, 0)]));
    let zk = default_zk_prover();
    let tx = MockTxManager::with_responses(vec![
        Ok(MockTxManager::receipt_with_status(true, DEFAULT_TX_HASH)),
        Ok(MockTxManager::receipt_with_status(true, B256::repeat_byte(0x01))),
        Ok(MockTxManager::receipt_with_status(true, B256::repeat_byte(0x02))),
    ]);
    let mut driver = test_driver(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        Arc::clone(&verifier),
        Arc::clone(&l2),
        Arc::<MockZkProofProvider>::clone(&zk),
        tx.clone(),
    );
    driver.bond_manager = Some(BondManager::new(
        BondManagerConfig {
            claim_addresses: vec![claim_addr],
            // Covers the fixed creation timestamps of the mock factory's games.
            lookback_duration: Duration::MAX,
            discovery_interval: TEST_DISCOVERY_INTERVAL,
            metrics_enabled: false,
            anchor_state_registry: Address::ZERO,
        },
        bond_factory,
        Arc::new(MockDelayedWETHClient::new()),
        l2 as Arc<dyn base_proof_rpc::L2Provider>,
        TokioRuntime::new(),
    ));

    // Step 1 discovers invalid game addr(0) and initiates a ZK proof; bond claiming must yield.
    driver.step().await.unwrap();
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);
    assert!(tx.recorded_calls().is_empty());

    // Step 2 still has the pending proof; bond claiming stays skipped.
    driver.step().await.unwrap();
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);
    assert!(tx.recorded_calls().is_empty());

    // Complete the dispute proof and clear the invalid game from the factory.
    complete_zk_proof(&zk);
    factory.games.lock().unwrap().clear();

    // Step 3 submits the dispute (dropping pending proofs to 0) and advances at most one bond tx.
    driver.step().await.unwrap();
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
    let calls = tx.recorded_calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].to, Some(addr(0)));
    assert_eq!(calls[1].to, Some(addr(1)));

    // Step 4 drains the second queued bond tx.
    driver.step().await.unwrap();
    let calls = tx.recorded_calls();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[2].to, Some(addr(2)));
}

fn valid_plonk_receipt() -> Vec<u8> {
    SnarkReceiptFixture::plonk_receipt_bytes([0x5a, 0x09, 0x3a, 0x2f], "cafe")
}

struct CorruptZkHarness {
    driver: Driver<MockL2Provider, MockZkProofProvider, MockTxManager>,
    factory: Arc<MockDisputeGameFactory>,
    zk: Arc<MockZkProofProvider>,
    tx: MockTxManager,
}

impl CorruptZkHarness {
    fn new(state: MockZkProofState) -> Self {
        let (l2, factory, verifier) = invalid_game_mocks();
        let zk = Arc::new(MockZkProofProvider { state: Mutex::new(state) });
        let tx = default_tx_manager();
        let driver = test_driver(
            Arc::<MockDisputeGameFactory>::clone(&factory),
            verifier,
            l2,
            Arc::clone(&zk),
            tx.clone(),
        );
        Self { driver, factory, zk, tx }
    }
}

#[tokio::test]
async fn test_step_zk_decode_error_deletes_corrupt_session_with_guards_and_reproves() {
    let mut h = CorruptZkHarness::new(MockZkProofState {
        proof_status: ProofStatus::Succeeded,
        proof: vec![0xDE, 0xAD],
        proof_after_delete: Some(valid_plonk_receipt()),
        generation: Some(12),
        delete_error_codes: VecDeque::from([ProverServiceClientError::ERROR_UNAVAILABLE]),
        ..Default::default()
    });

    // Step 1 initiates the ZK session.
    h.driver.step().await.unwrap();
    assert_zk_requests(&h.zk, 1);
    assert_eq!(h.driver.proof_manager.pending_proofs_len(), 1);

    // Step 2 polls corrupt bytes; delete hits UNAVAILABLE and must not call prove_block_range yet.
    h.driver.step().await.unwrap();
    assert_eq!(h.zk.state.lock().unwrap().delete_requests.len(), 1);
    assert_zk_requests(&h.zk, 1);
    assert_eq!(h.driver.proof_manager.pending_proofs_len(), 1);

    // Step 3 retries delete with Succeeded + generation guards, succeeds, and reproves.
    h.driver.step().await.unwrap();
    assert_zk_requests(&h.zk, 2);
    assert_eq!(h.driver.proof_manager.pending_proofs_len(), 1);
    let expected_delete = DeleteProofRequest {
        session_id: zk_session(),
        expected_status: Some(ProofStatus::Succeeded),
        expected_generation: Some(12),
    };
    assert_eq!(
        h.zk.state.lock().unwrap().delete_requests,
        vec![expected_delete.clone(), expected_delete],
    );
    assert!(h.tx.recorded_calls().is_empty());

    // Step 4 polls the freshly generated valid receipt and submits the challenge.
    h.factory.games.lock().unwrap().clear();
    h.driver.step().await.unwrap();
    assert_eq!(sent_disputes(&h.tx), vec![(addr(0), DisputeKind::Challenge)]);
    assert_eq!(h.driver.proof_manager.pending_proofs_len(), 0);
    assert!(!h.driver.proof_manager.is_ignored(addr(0)));
}

#[tokio::test]
async fn test_step_zk_corrupt_session_backs_off_on_repeat_and_recovers_after_prover_fix() {
    let mut h = CorruptZkHarness::new(MockZkProofState {
        proof_status: ProofStatus::Succeeded,
        proof: vec![0xDE, 0xAD],
        generation: Some(4),
        ..Default::default()
    });

    // Step 1 initiates; step 2 deletes corrupt session and reproves; step 3 polls corrupt bytes again.
    h.driver.step().await.unwrap();
    h.driver.step().await.unwrap();
    assert_eq!(h.zk.state.lock().unwrap().delete_requests.len(), 1);
    assert_zk_requests(&h.zk, 2);

    // Second corrupt payload backs off instead of permanently ignoring the game.
    let before_first_backoff = Instant::now();
    h.driver.step().await.unwrap();
    assert!(!h.driver.proof_manager.is_ignored(addr(0)));
    assert_eq!(h.driver.proof_manager.ignored_games_len(), 0);
    assert_eq!(h.driver.proof_manager.pending_proofs_len(), 0);
    assert_eq!(h.driver.proof_manager.backed_off_games_len(), 1);
    let first_backoff = h.driver.proof_manager.retry_backoff(addr(0)).unwrap();
    assert_eq!(first_backoff.kind, RetryBackoffKind::CorruptZk);
    assert_eq!(first_backoff.backoff_count, 1);
    assert!(
        first_backoff.retry_at
            >= before_first_backoff
                + DisputeProofManager::<MockL2Provider, MockZkProofProvider>::INITIAL_CORRUPT_ZK_BACKOFF
    );
    assert_eq!(h.zk.state.lock().unwrap().delete_requests.len(), 1);
    assert_zk_requests(&h.zk, 2);
    assert!(h.tx.recorded_calls().is_empty());

    // Subsequent steps during backoff stay idle and do not pay for another SNARK proof.
    h.driver.step().await.unwrap();
    assert_zk_requests(&h.zk, 2);
    assert_eq!(h.zk.state.lock().unwrap().delete_requests.len(), 1);

    // Expire backoff while the prover is still broken: probe resets once, hits corrupt again, doubles backoff.
    h.driver.proof_manager.expire_backoff(addr(0));
    h.driver.step().await.unwrap();
    assert_zk_requests(&h.zk, 3);
    assert_eq!(h.driver.proof_manager.pending_proofs_len(), 1);
    h.driver.step().await.unwrap();
    assert_eq!(h.zk.state.lock().unwrap().delete_requests.len(), 2);
    assert_zk_requests(&h.zk, 4);
    let before_second_backoff = Instant::now();
    h.driver.step().await.unwrap();
    assert_eq!(h.driver.proof_manager.pending_proofs_len(), 0);
    let second_backoff = h.driver.proof_manager.retry_backoff(addr(0)).unwrap();
    assert_eq!(second_backoff.kind, RetryBackoffKind::CorruptZk);
    assert_eq!(second_backoff.backoff_count, 2);
    assert!(
        second_backoff.retry_at
            >= before_second_backoff
                + DisputeProofManager::<MockL2Provider, MockZkProofProvider>::INITIAL_CORRUPT_ZK_BACKOFF
                    * 2
    );
    assert!(!h.driver.proof_manager.is_ignored(addr(0)));

    // A transient prove_block_range error on probe keeps the CorruptZk schedule and count (2)
    // while re-arming at the initial corrupt-ZK interval (15m) instead of escalating to 1h or 30s.
    h.driver.proof_manager.expire_backoff(addr(0));
    h.zk.state
        .lock()
        .unwrap()
        .prove_error_codes
        .push_back(ProverServiceClientError::ERROR_UNAVAILABLE);
    let before_probe_error_backoff = Instant::now();
    h.driver.step().await.unwrap();
    assert_eq!(h.driver.proof_manager.pending_proofs_len(), 0);
    let probe_error_backoff = h.driver.proof_manager.retry_backoff(addr(0)).unwrap();
    assert_eq!(probe_error_backoff.kind, RetryBackoffKind::CorruptZk);
    assert_eq!(probe_error_backoff.backoff_count, 2);
    assert!(
        probe_error_backoff.retry_at
            >= before_probe_error_backoff
                + DisputeProofManager::<MockL2Provider, MockZkProofProvider>::INITIAL_CORRUPT_ZK_BACKOFF
    );
    assert!(
        probe_error_backoff.retry_at
            < before_probe_error_backoff
                + DisputeProofManager::<MockL2Provider, MockZkProofProvider>::INITIAL_CORRUPT_ZK_BACKOFF
                    * 2
    );

    // A transient delete error during a zero-retry probe (DropReason::RetriesExhausted) uses the
    // same 15m CorruptZk re-arm without escalating backoff_count.
    h.driver.proof_manager.expire_backoff(addr(0));
    h.zk.state
        .lock()
        .unwrap()
        .delete_error_codes
        .push_back(ProverServiceClientError::ERROR_UNAVAILABLE);
    h.driver.step().await.unwrap();
    h.driver.step().await.unwrap();
    let before_delete_error_backoff = Instant::now();
    h.driver.step().await.unwrap();
    assert_eq!(h.driver.proof_manager.pending_proofs_len(), 0);
    let delete_error_backoff = h.driver.proof_manager.retry_backoff(addr(0)).unwrap();
    assert_eq!(delete_error_backoff.kind, RetryBackoffKind::CorruptZk);
    assert_eq!(delete_error_backoff.backoff_count, 2);
    assert!(
        delete_error_backoff.retry_at
            >= before_delete_error_backoff
                + DisputeProofManager::<MockL2Provider, MockZkProofProvider>::INITIAL_CORRUPT_ZK_BACKOFF
    );
    assert!(
        delete_error_backoff.retry_at
            < before_delete_error_backoff
                + DisputeProofManager::<MockL2Provider, MockZkProofProvider>::INITIAL_CORRUPT_ZK_BACKOFF
                    * 2
    );

    // Prover is fixed: next backoff expiry deletes the stale corrupt row, reproves, and submits.
    h.driver.proof_manager.expire_backoff(addr(0));
    h.zk.state.lock().unwrap().proof_after_delete = Some(valid_plonk_receipt());
    h.driver.step().await.unwrap();
    h.driver.step().await.unwrap();
    assert_eq!(h.zk.state.lock().unwrap().delete_requests.len(), 4);

    h.factory.games.lock().unwrap().clear();
    h.driver.step().await.unwrap();
    assert_eq!(sent_disputes(&h.tx), vec![(addr(0), DisputeKind::Challenge)]);
    assert_eq!(h.driver.proof_manager.pending_proofs_len(), 0);
    assert!(h.driver.proof_manager.retry_backoff(addr(0)).is_none());
}

#[tokio::test]
async fn test_step_zk_corrupt_delete_failed_precondition_replays_peer_session() {
    let mut h = CorruptZkHarness::new(MockZkProofState {
        proof_status: ProofStatus::Succeeded,
        proof: vec![0xDE, 0xAD],
        generation: Some(8),
        delete_error_codes: VecDeque::from([ProverServiceClientError::ERROR_FAILED_PRECONDITION]),
        ..Default::default()
    });

    h.driver.step().await.unwrap();
    // FAILED_PRECONDITION means a peer already replaced the corrupt session, so prove_block_range replays.
    h.driver.step().await.unwrap();
    assert_eq!(h.zk.state.lock().unwrap().delete_requests.len(), 1);
    assert_zk_requests(&h.zk, 2);
    assert_eq!(h.driver.proof_manager.pending_proofs_len(), 1);

    // Peer's replacement session now returns a valid proof.
    complete_zk_proof(&h.zk);
    h.factory.games.lock().unwrap().clear();
    h.driver.step().await.unwrap();
    assert_eq!(sent_disputes(&h.tx), vec![(addr(0), DisputeKind::Challenge)]);
    assert_eq!(h.driver.proof_manager.pending_proofs_len(), 0);
}

#[tokio::test]
async fn test_step_tee_fallback_to_corrupt_zk_session_deletes_and_recovers() {
    let prover = Arc::new(MockZkProofProvider {
        state: Mutex::new(MockZkProofState {
            proof_status: ProofStatus::Succeeded,
            proof: vec![0xDE, 0xAD],
            proof_after_delete: Some(valid_plonk_receipt()),
            generation: Some(21),
            ..Default::default()
        }),
    });
    let factory = single_game_factory();
    let tx = default_tx_manager();
    let mut driver = tee_driver(&prover, &factory, &tx);

    // Step 1 starts TEE; step 2 gets wrong-variant result (SnarkPlonk) and falls back to ZK.
    driver.step().await.unwrap();
    driver.step().await.unwrap();
    assert_eq!(prover.state.lock().unwrap().delete_requests.len(), 0);
    assert!(matches!(
        prover.state.lock().unwrap().prove_block_range_log.last().unwrap().proof.request,
        ProofRequestKind::SnarkPlonk(_)
    ));

    // Step 3 polls corrupt ZK bytes, deletes the ZK session with guards, and reproves.
    driver.step().await.unwrap();
    assert_eq!(
        prover.state.lock().unwrap().delete_requests,
        vec![DeleteProofRequest {
            session_id: zk_session(),
            expected_status: Some(ProofStatus::Succeeded),
            expected_generation: Some(21),
        }],
    );

    // Step 4 polls the valid replacement ZK receipt and submits the challenge.
    factory.games.lock().unwrap().clear();
    driver.step().await.unwrap();
    assert_eq!(sent_disputes(&tx), vec![(addr(0), DisputeKind::Challenge)]);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
}

#[tokio::test]
async fn test_step_exits_immediately_when_already_cancelled() {
    let (l2, factory, verifier) = invalid_game_mocks();
    let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
    let zk = default_zk_prover();
    let tx = default_tx_manager();
    let mut driver = test_driver(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        verifier,
        Arc::clone(&l2),
        Arc::clone(&zk),
        tx.clone(),
    );
    driver.anchor_updater = AnchorUpdater::new(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        Arc::clone(&anchor_registry) as Arc<dyn base_proof_contracts::AnchorStateRegistryClient>,
        l2 as Arc<dyn base_proof_rpc::L2Provider>,
        Address::repeat_byte(0xAA),
        vec![1],
    );
    driver.cancel.cancel();

    driver.step().await.unwrap();
    assert_eq!(*anchor_registry.snapshot_reads.lock().unwrap(), 0);
    assert_eq!(*factory.game_at_index_reads.lock().unwrap(), 0);
    assert_eq!(zk.state.lock().unwrap().prove_block_range_log.len(), 0);
    assert!(tx.recorded_calls().is_empty());
}

#[tokio::test]
async fn test_step_skips_submit_anchor_and_scan_when_cancelled_during_poll_pending_proofs() {
    let (l2, factory, verifier) = invalid_game_mocks();
    let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
    let zk = default_zk_prover();
    let tx = default_tx_manager();
    let mut driver = test_driver(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        verifier,
        Arc::clone(&l2),
        Arc::clone(&zk),
        tx.clone(),
    );
    driver.anchor_updater = AnchorUpdater::new(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        Arc::clone(&anchor_registry) as Arc<dyn base_proof_contracts::AnchorStateRegistryClient>,
        l2 as Arc<dyn base_proof_rpc::L2Provider>,
        Address::repeat_byte(0xAA),
        vec![1],
    );

    // Step 1 queues one pending proof for addr(0) and verifies anchor_updater reads snapshot.
    driver.step().await.unwrap();
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);
    assert!(*anchor_registry.snapshot_reads.lock().unwrap() > 0);

    // Step 2 returns a Succeeded proof and cancels during get_proof: submission, anchor_updater,
    // and scanner must all be skipped.
    complete_zk_proof(&zk);
    *anchor_registry.snapshot_reads.lock().unwrap() = 0;
    *factory.game_at_index_reads.lock().unwrap() = 0;
    zk.state.lock().unwrap().on_get_proof_cancel = Some(driver.cancel.clone());
    driver.step().await.unwrap();
    assert!(driver.cancel.is_cancelled());
    assert!(tx.recorded_calls().is_empty());
    assert_eq!(*anchor_registry.snapshot_reads.lock().unwrap(), 0);
    assert_eq!(*factory.game_at_index_reads.lock().unwrap(), 0);
}

#[tokio::test]
async fn test_step_skips_remaining_candidates_and_bonds_when_cancelled_mid_step() {
    let (l2, factory, root_15, _) = base_game_mocks();
    let invalid_game = MockGameState {
        tee_prover: DEFAULT_TEE_PROVER,
        intermediate_output_roots: vec![root_15, BOGUS_ROOT],
        ..game_state(20)
    };
    let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
        (addr(0), invalid_game.clone()),
        (addr(1), invalid_game),
    ])));
    factory.games.lock().unwrap().push(factory_game(1, 1));
    let claim_addr = Address::repeat_byte(0xAA);
    let mut resolvable = mock_state(GameStatus::InProgress, claim_addr, 100);
    resolvable.bond_recipient = Address::repeat_byte(0xDD);
    resolvable.game_over = true;
    verifier.update_game(addr(2), resolvable);
    let bond_factory = Arc::new(MockDisputeGameFactory::new(vec![factory_game(2, 0)]));

    let zk = Arc::new(MockZkProofProvider {
        state: Mutex::new(MockZkProofState {
            // Fail candidate 0's proof request so pending_proofs_len stays 0 and only the cancel
            // guard can suppress bond_manager.discover_claimable_games.
            prove_error_codes: VecDeque::from([-32000]),
            ..Default::default()
        }),
    });
    let tx = default_tx_manager();
    let mut driver = test_driver(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        Arc::clone(&verifier),
        Arc::clone(&l2),
        Arc::clone(&zk),
        tx.clone(),
    );
    driver.bond_manager = Some(BondManager::new(
        BondManagerConfig {
            claim_addresses: vec![claim_addr],
            lookback_duration: Duration::MAX,
            discovery_interval: TEST_DISCOVERY_INTERVAL,
            metrics_enabled: false,
            anchor_state_registry: Address::ZERO,
        },
        Arc::<MockDisputeGameFactory>::clone(&bond_factory),
        Arc::new(MockDelayedWETHClient::new()),
        l2 as Arc<dyn base_proof_rpc::L2Provider>,
        TokioRuntime::new(),
    ));
    zk.state.lock().unwrap().on_prove_cancel = Some(driver.cancel.clone());

    driver.step().await.unwrap();
    assert!(driver.cancel.is_cancelled());
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
    assert_eq!(zk.state.lock().unwrap().prove_block_range_log.len(), 1);
    assert_eq!(*bond_factory.game_at_index_reads.lock().unwrap(), 0);
    assert!(tx.recorded_calls().is_empty());
}

#[tokio::test(start_paused = true)]
async fn test_step_cancels_in_flight_validation_without_initiating_proof() {
    let (l2, factory, root_15, _) = base_game_mocks();
    let slow_l2 = Arc::new(MockL2Provider {
        headers: Mutex::new(l2.headers.lock().unwrap().clone()),
        proofs: Mutex::new(l2.proofs.lock().unwrap().clone()),
        header_delay: Some(Duration::from_secs(60)),
        ..Default::default()
    });
    let verifier = single_game_verifier(MockGameState {
        tee_prover: DEFAULT_TEE_PROVER,
        intermediate_output_roots: vec![root_15, BOGUS_ROOT],
        ..game_state(20)
    });
    let zk = default_zk_prover();
    let tx = default_tx_manager();
    let mut driver = test_driver(
        Arc::<MockDisputeGameFactory>::clone(&factory),
        verifier,
        Arc::clone(&slow_l2),
        Arc::<MockZkProofProvider>::clone(&zk),
        tx.clone(),
    );

    let cancel_trigger = driver.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        cancel_trigger.cancel();
    });

    let start = tokio::time::Instant::now();
    driver.step().await.unwrap();
    assert!(
        slow_l2.header_request_count() >= 1,
        "step should have entered the slow L2 validation read before cancellation"
    );
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "cancelling during in-flight validation must abort before the 60s delay, elapsed: {:?}",
        start.elapsed()
    );
    assert!(zk.state.lock().unwrap().prove_block_range_log.is_empty());
    assert!(tx.recorded_calls().is_empty());
}
