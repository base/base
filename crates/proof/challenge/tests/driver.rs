//! Integration tests for the challenger [`Driver`] loop.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    num::NonZeroU64,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use alloy_consensus::{Transaction as _, TxEnvelope};
use alloy_eips::{BlockNumberOrTag, Decodable2718};
use alloy_primitives::{Address, B256, Bytes, U256};
use alloy_provider::RootProvider;
use alloy_rpc_types_eth::Block as RpcBlock;
use alloy_signer_local::PrivateKeySigner;
use async_trait::async_trait;
use base_challenger::{
    AnchorUpdater, BondManager, BondManagerConfig, ChallengeSubmitter, ChallengerProofAdapter,
    DisputeProofManager, Driver, DriverComponents, GameScanner, OutputValidator,
    test_utils::{
        DEFAULT_L1_HEAD, DEFAULT_TEE_PROVER, MockAggregateVerifier, MockAnchorStateRegistry,
        MockDisputeGameFactory, MockGameState, MockL1, MockL2Provider, MockTxManager,
        MockZkProofProvider, MockZkProofState, addr, build_test_header_and_account, factory_game,
        mock_anchor_registry, receipt_with_status,
    },
};
use base_proof_contracts::{
    AggregateVerifierClient, AnchorRoot, AnchorSnapshot, ContractError, DisputeGameFactoryClient,
    DisputeKind, GameAtIndex, GameStatus, decode_dispute_calldata,
    encode_set_anchor_state_calldata, game_lookup_key, invalid_proof_selector,
};
use base_proof_primitives::Proposal;
use base_proof_rpc::L1Provider;
use base_proof_submission::test_utils::SnarkReceiptFixture;
use base_protocol::OutputRoot;
use base_prover_service_client::{ProofRequesterProvider, ProverServiceClientError};
use base_prover_service_protocol::{
    DeleteProofRequest, DeleteProofsByTeeSignerRequest, GetProofRequest, GetProofResponse,
    ListProofsRequest, ListProofsResponse, ProofRequestKind, ProofResult as ApiProofResult,
    ProofStatus, ProveBlockRangeRequest, ProveBlockRangeResponse, TeeKind, TeeProofResult,
    ZkBackend, ZkProofRequest, ZkVm,
};
use base_runtime::{Clock, TokioRuntime};
use base_tx_manager::{
    NoopTxMetrics, SendHandle, SendResponse, SignerConfig, SimpleTxManager, TxCandidate, TxManager,
    TxManagerConfig, TxManagerError,
};
use futures::stream::BoxStream;
use rstest::rstest;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use tokio_util::sync::CancellationToken;

const STORAGE_HASH: B256 = B256::repeat_byte(0xBB);
const ZK_PROVER_ADDR: Address = Address::new([0xCC; 20]);
const DEFAULT_TX_HASH: B256 = B256::repeat_byte(0xDD);
const BOGUS_ROOT: B256 = B256::repeat_byte(0xFF);
const BOGUS_CLAIM: B256 = B256::repeat_byte(0x01);

/// Returns a base [`MockGameState`] with standard test defaults.
/// Override individual fields with struct update syntax:
/// `MockGameState { tee_prover: DEFAULT_TEE_PROVER, ..game_state(20) }`.
fn game_state(l2_block_number: u64) -> MockGameState {
    MockGameState {
        game_info: base_proof_contracts::GameInfo {
            root_claim: BOGUS_CLAIM,
            l2_block_number,
            parent_address: Address::ZERO,
        },
        starting_block_number: 10,
        l1_head: DEFAULT_L1_HEAD,
        ..Default::default()
    }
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
        anchor_updater: AnchorUpdater::new(
            factory,
            anchor_registry,
            l2_provider as Arc<dyn base_proof_rpc::L2Provider>,
            Address::repeat_byte(0xAA),
            1,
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
    MockTxManager::new(Ok(receipt_with_status(true, B256::repeat_byte(0xAA))))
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

    let mut l2 = MockL2Provider { finalized_block_number, ..Default::default() };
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
        ..game_state(20)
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
            ChallengerProofAdapter::snark_plonk_session_id(addr(0), 1)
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
    for game_state in [
        MockGameState { tee_prover: DEFAULT_TEE_PROVER, ..game_state(14) },
        MockGameState { zk_prover: ZK_PROVER_ADDR, ..game_state(14) },
        MockGameState {
            tee_prover: DEFAULT_TEE_PROVER,
            zk_prover: ZK_PROVER_ADDR,
            ..game_state(14)
        },
    ] {
        let mut driver = test_driver(
            single_game_factory(),
            single_game_verifier(game_state),
            default_l2(),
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
        intermediate_output_roots: vec![BOGUS_ROOT, B256::repeat_byte(0xEE)],
        ..game_state(20)
    });

    let mut l2 = MockL2Provider::default();
    l2.error_blocks.push(15);
    l2.error_blocks.push(20);
    let l2 = Arc::new(l2);

    let mut driver = test_driver(factory, verifier, l2, default_zk_prover(), default_tx_manager());

    driver.step().await.unwrap();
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
        Ok(receipt_with_status(true, DEFAULT_TX_HASH)),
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

    // Prevent rediscovery so the exhausted attempt's removal is observable.
    factory.games.lock().unwrap().clear();
    driver.step().await.unwrap();
    assert_zk_requests(&zk, 1 + max_retries as usize);
    assert_eq!(driver.proof_manager.pending_proofs_len(), 0);
    assert!(tx.recorded_calls().is_empty());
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
        Ok(receipt_with_status(true, DEFAULT_TX_HASH)),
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
        Ok(receipt_with_status(true, DEFAULT_TX_HASH)),
        Ok(receipt_with_status(true, DEFAULT_TX_HASH)),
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

#[derive(Debug, Clone)]
struct BondBlockingTxManager {
    blocked_target: Address,
    bond_started: Arc<tokio::sync::Notify>,
    bond_release: Arc<tokio::sync::Notify>,
    calls: Arc<Mutex<Vec<TxCandidate>>>,
    in_flight: Arc<AtomicUsize>,
    max_in_flight: Arc<AtomicUsize>,
}

impl TxManager for BondBlockingTxManager {
    async fn send(&self, candidate: TxCandidate) -> SendResponse {
        let active = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(active, Ordering::SeqCst);
        let target = candidate.to;
        self.calls.lock().unwrap().push(candidate);
        if target == Some(self.blocked_target) {
            self.bond_started.notify_one();
            self.bond_release.notified().await;
        }
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        Ok(receipt_with_status(true, DEFAULT_TX_HASH))
    }

    async fn send_async(&self, _candidate: TxCandidate) -> SendHandle {
        unimplemented!("not needed for these tests")
    }

    fn sender_address(&self) -> Address {
        Address::ZERO
    }
}

/// Wraps [`MockZkProofProvider`] and notifies when [`ProofRequesterProvider::get_proof`] is polled,
/// allowing tests to synchronize until `Driver::step()` enters `ChallengeSubmitter::submit_dispute()`.
#[derive(Debug)]
struct NotifyingProofRequester {
    inner: Arc<MockZkProofProvider>,
    proof_polled: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl ProofRequesterProvider for NotifyingProofRequester {
    async fn prove_block_range(
        &self,
        request: ProveBlockRangeRequest,
    ) -> Result<ProveBlockRangeResponse, ProverServiceClientError> {
        self.inner.prove_block_range(request).await
    }

    async fn get_proof(
        &self,
        request: GetProofRequest,
    ) -> Result<GetProofResponse, ProverServiceClientError> {
        self.proof_polled.notify_one();
        self.inner.get_proof(request).await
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

#[tokio::test]
async fn test_driver_scans_and_disputes_while_bond_claiming_is_blocked() {
    let claim_addr = Address::repeat_byte(0xEE);
    let bond_game = addr(0);
    let invalid_game = addr(1);

    let (l2, _, root_15, _root_20) = base_game_mocks();

    let bond_state = MockGameState {
        status: GameStatus::DefenderWins,
        bond_recipient: claim_addr,
        resolved_at: 2_000_000_000,
        bond_unlocked: false,
        ..game_state(10)
    };
    let invalid_state = MockGameState {
        tee_prover: DEFAULT_TEE_PROVER,
        intermediate_output_roots: vec![root_15, BOGUS_ROOT],
        ..game_state(20)
    };

    let factory: Arc<dyn DisputeGameFactoryClient> =
        Arc::new(MockDisputeGameFactory::new(vec![factory_game(0, 0), factory_game(1, 0)]));
    let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
        (bond_game, bond_state),
        (invalid_game, invalid_state),
    ])));
    let anchor_registry = mock_anchor_registry(Address::ZERO);

    let bond_started = Arc::new(tokio::sync::Notify::new());
    let bond_release = Arc::new(tokio::sync::Notify::new());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let in_flight = Arc::new(AtomicUsize::new(0));
    let max_in_flight = Arc::new(AtomicUsize::new(0));
    let tx_manager = BondBlockingTxManager {
        blocked_target: bond_game,
        bond_started: Arc::clone(&bond_started),
        bond_release: Arc::clone(&bond_release),
        calls: Arc::clone(&calls),
        in_flight: Arc::clone(&in_flight),
        max_in_flight: Arc::clone(&max_in_flight),
    };
    let submitter = ChallengeSubmitter::new(tx_manager);
    let cancel = CancellationToken::new();

    let bond_manager = BondManager::new(
        BondManagerConfig {
            claim_addresses: vec![claim_addr],
            l1_rpc_url: "http://localhost:8545".parse().unwrap(),
            lookback: 1000,
            discovery_interval: Duration::from_secs(300),
            metrics_enabled: false,
        },
        Arc::clone(&factory),
        Arc::clone(&l2) as Arc<dyn base_proof_rpc::L2Provider>,
        TokioRuntime::new(),
    );

    let bond_handle = tokio::spawn(bond_manager.run(
        Arc::clone(&verifier) as Arc<dyn AggregateVerifierClient>,
        submitter.clone(),
        cancel.child_token(),
    ));

    // Wait until the bond loop is actively blocked inside its in-flight claimCredit transaction.
    bond_started.notified().await;

    let proof_polled = Arc::new(tokio::sync::Notify::new());
    let zk = Arc::new(NotifyingProofRequester {
        inner: succeeded_zk_prover(),
        proof_polled: Arc::clone(&proof_polled),
    });
    let mut driver = Driver::new(DriverComponents {
        scanner: GameScanner::new(
            Arc::clone(&factory),
            Arc::clone(&verifier) as Arc<dyn AggregateVerifierClient>,
            Arc::clone(&anchor_registry),
        ),
        validator: OutputValidator::new(Arc::clone(&l2)),
        proof_requester: Arc::clone(&zk),
        submitter,
        l1_provider: Arc::new(MockL1::failure("unused")),
        verifier_client: Arc::clone(&verifier) as Arc<dyn AggregateVerifierClient>,
        anchor_updater: AnchorUpdater::new(
            factory,
            anchor_registry,
            l2 as Arc<dyn base_proof_rpc::L2Provider>,
            Address::repeat_byte(0xAA),
            1,
        ),
        poll_interval: Duration::from_millis(10),
        max_proof_duration: Duration::from_secs(4 * 60 * 60),
        tee_submit_retry_limit: 3,
        cancel: cancel.child_token(),
    });

    // While the bond transaction remains blocked, the driver still scans, validates, and queues
    // proofs without waiting on BondManager.
    driver.step().await.unwrap();
    assert_eq!(driver.proof_manager.pending_proofs_len(), 1);

    // Submitting the dispute must contend on ChallengeSubmitter's send_lock behind the single
    // in-flight bond tx rather than overlapping inside TxManager::send().
    let step2 = tokio::spawn(async move {
        driver.step().await.unwrap();
    });
    proof_polled.notified().await;
    assert_eq!(in_flight.load(Ordering::SeqCst), 1);
    assert_eq!(max_in_flight.load(Ordering::SeqCst), 1);
    assert_eq!(
        calls.lock().unwrap().len(),
        1,
        "dispute must stay queued behind the in-flight bond tx before release",
    );

    bond_release.notify_one();
    step2.await.unwrap();

    assert_eq!(
        max_in_flight.load(Ordering::SeqCst),
        1,
        "ChallengeSubmitter must keep TxManager::send() single-flight across Driver and BondManager",
    );

    let dispute_targets: Vec<(Address, DisputeKind)> = calls
        .lock()
        .unwrap()
        .iter()
        .filter_map(|c| {
            let to = c.to?;
            let decoded = decode_dispute_calldata(&c.tx_data)?;
            Some((to, decoded.kind))
        })
        .collect();
    assert_eq!(dispute_targets, vec![(invalid_game, DisputeKind::Challenge)]);

    cancel.cancel();
    bond_handle.await.unwrap();
}

/// Wraps [`MockDisputeGameFactory`] so `game_count()` fails while keyed game lookups still work.
#[derive(Debug)]
struct GameCountFailingFactory(MockDisputeGameFactory);

#[async_trait]
impl DisputeGameFactoryClient for GameCountFailingFactory {
    async fn game_count(&self) -> Result<u64, ContractError> {
        Err(ContractError::Validation("simulated game_count RPC failure".to_string()))
    }

    async fn game_at_index(&self, index: u64) -> Result<GameAtIndex, ContractError> {
        self.0.game_at_index(index).await
    }

    async fn init_bonds(&self, game_type: u32) -> Result<U256, ContractError> {
        self.0.init_bonds(game_type).await
    }

    async fn game_impls(&self, game_type: u32) -> Result<Address, ContractError> {
        self.0.game_impls(game_type).await
    }

    async fn games(
        &self,
        game_type: u32,
        root_claim: B256,
        extra_data: Bytes,
    ) -> Result<Address, ContractError> {
        self.0.games(game_type, root_claim, extra_data).await
    }
}

#[tokio::test]
async fn test_step_polls_anchor_updater_even_when_scan_fails() {
    let asr_address = Address::repeat_byte(0xAA);
    let next_game = addr(1);
    let (l2, _, root_15, root_20) = base_game_mocks();

    let inner_factory = MockDisputeGameFactory::new(vec![]);
    let key = game_lookup_key(10, asr_address, 10, 5, &[root_15, root_20]).unwrap();
    inner_factory.insert_uuid_game(1, key.root_claim, key.extra_data, next_game);
    let factory: Arc<dyn DisputeGameFactoryClient> =
        Arc::new(GameCountFailingFactory(inner_factory));

    let next_state = MockGameState {
        status: GameStatus::DefenderWins,
        anchor_state_registry: asr_address,
        is_finalized: true,
        anchor_root: AnchorRoot { root: B256::ZERO, l2_block_number: 10 },
        ..game_state(20)
    };
    let verifier = Arc::new(
        MockAggregateVerifier::new(HashMap::from([(next_game, next_state)])).with_intervals(10, 5),
    );
    let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
    *anchor_registry.snapshot.lock().unwrap() = AnchorSnapshot {
        anchor_root: AnchorRoot { root: B256::ZERO, l2_block_number: 10 },
        anchor_game: Address::ZERO,
    };

    let tx_manager = MockTxManager::new(Ok(receipt_with_status(true, DEFAULT_TX_HASH)));
    let mut driver = Driver::new(DriverComponents {
        scanner: GameScanner::new(
            Arc::clone(&factory),
            Arc::clone(&verifier) as Arc<dyn AggregateVerifierClient>,
            Arc::clone(&anchor_registry)
                as Arc<dyn base_proof_contracts::AnchorStateRegistryClient>,
        ),
        validator: OutputValidator::new(Arc::clone(&l2)),
        proof_requester: succeeded_zk_prover(),
        submitter: ChallengeSubmitter::new(tx_manager.clone()),
        l1_provider: Arc::new(MockL1::failure("unused")),
        verifier_client: Arc::clone(&verifier) as Arc<dyn AggregateVerifierClient>,
        anchor_updater: AnchorUpdater::new(
            factory,
            anchor_registry,
            l2 as Arc<dyn base_proof_rpc::L2Provider>,
            asr_address,
            1,
        ),
        poll_interval: Duration::from_millis(10),
        max_proof_duration: Duration::from_secs(4 * 60 * 60),
        tee_submit_retry_limit: 3,
        cancel: CancellationToken::new(),
    });

    let err = driver.step().await.unwrap_err();
    assert!(err.to_string().contains("simulated game_count RPC failure"));

    let calls = tx_manager.recorded_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].to, Some(asr_address));
    assert_eq!(calls[0].tx_data, encode_set_anchor_state_calldata(next_game));
}

#[tokio::test]
async fn test_step_skips_anchor_updater_when_cancelled() {
    let asr_address = Address::repeat_byte(0xAA);
    let next_game = addr(1);
    let (l2, _, root_15, root_20) = base_game_mocks();

    let inner_factory = MockDisputeGameFactory::new(vec![]);
    let key = game_lookup_key(10, asr_address, 10, 5, &[root_15, root_20]).unwrap();
    inner_factory.insert_uuid_game(1, key.root_claim, key.extra_data, next_game);
    let factory: Arc<dyn DisputeGameFactoryClient> = Arc::new(inner_factory);

    let next_state = MockGameState {
        status: GameStatus::DefenderWins,
        anchor_state_registry: asr_address,
        is_finalized: true,
        anchor_root: AnchorRoot { root: B256::ZERO, l2_block_number: 10 },
        ..game_state(20)
    };
    let verifier = Arc::new(
        MockAggregateVerifier::new(HashMap::from([(next_game, next_state)])).with_intervals(10, 5),
    );
    let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
    *anchor_registry.snapshot.lock().unwrap() = AnchorSnapshot {
        anchor_root: AnchorRoot { root: B256::ZERO, l2_block_number: 10 },
        anchor_game: Address::ZERO,
    };

    let cancel = CancellationToken::new();
    cancel.cancel();

    let tx_manager = MockTxManager::new(Ok(receipt_with_status(true, DEFAULT_TX_HASH)));
    let mut driver = Driver::new(DriverComponents {
        scanner: GameScanner::new(
            Arc::clone(&factory),
            Arc::clone(&verifier) as Arc<dyn AggregateVerifierClient>,
            Arc::clone(&anchor_registry)
                as Arc<dyn base_proof_contracts::AnchorStateRegistryClient>,
        ),
        validator: OutputValidator::new(Arc::clone(&l2)),
        proof_requester: succeeded_zk_prover(),
        submitter: ChallengeSubmitter::new(tx_manager.clone()),
        l1_provider: Arc::new(MockL1::failure("unused")),
        verifier_client: Arc::clone(&verifier) as Arc<dyn AggregateVerifierClient>,
        anchor_updater: AnchorUpdater::new(
            factory,
            anchor_registry,
            l2 as Arc<dyn base_proof_rpc::L2Provider>,
            asr_address,
            1,
        ),
        poll_interval: Duration::from_millis(10),
        max_proof_duration: Duration::from_secs(4 * 60 * 60),
        tee_submit_retry_limit: 3,
        cancel,
    });

    driver.step().await.unwrap();
    assert!(
        tx_manager.recorded_calls().is_empty(),
        "AnchorUpdater::poll() must not send transactions once shutdown is cancelled",
    );
}

/// Test clock for [`BondManager`] that marks the pass finished and signals when the loop enters
/// its sleep after a pass.
#[derive(Clone)]
struct SleepNotifyingClock {
    bond_pass_finished: Arc<AtomicBool>,
    sleep_started: Arc<tokio::sync::Notify>,
}

impl Clock for SleepNotifyingClock {
    fn now(&self) -> Duration {
        Duration::ZERO
    }

    fn sleep(&self, _duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let finished = Arc::clone(&self.bond_pass_finished);
        let started = Arc::clone(&self.sleep_started);
        Box::pin(async move {
            finished.store(true, Ordering::SeqCst);
            started.notify_one();
            std::future::pending::<()>().await;
        })
    }

    fn interval(&self, _period: Duration) -> BoxStream<'static, ()> {
        Box::pin(futures::stream::pending())
    }

    fn wall_clock_unix_secs(&self) -> u64 {
        2_000_000_000
    }
}

#[derive(Debug, Clone)]
struct PublishedTx {
    to: Option<Address>,
    nonce: u64,
    tx_hash: B256,
}

/// Minimal in-process JSON-RPC state driving a real [`SimpleTxManager`] over HTTP.
#[derive(Debug)]
struct MockL1RpcState {
    sender: Address,
    bond_game: Address,
    block_hash: B256,
    chain_nonce: AtomicUsize,
    nonce_queries: AtomicUsize,
    bond_receipt_polls: AtomicUsize,
    revert_bond_estimate_gas: bool,
    release_disputes: AtomicBool,
    bond_pass_finished: Arc<AtomicBool>,
    dispute_published_during_bond: AtomicBool,
    bond_estimate_started: tokio::sync::Notify,
    bond_estimate_release: tokio::sync::Notify,
    bond_polled: tokio::sync::Notify,
    dispute_published: tokio::sync::Notify,
    published: Mutex<Vec<PublishedTx>>,
    confirmed_disputes: Mutex<HashSet<B256>>,
}

impl MockL1RpcState {
    async fn handle_rpc_request(&self, req: &serde_json::Value) -> serde_json::Value {
        let id = req.get("id").cloned().unwrap_or(serde_json::Value::Null);
        let method = req.get("method").and_then(serde_json::Value::as_str).unwrap_or("");
        let params = req.get("params").and_then(serde_json::Value::as_array);

        if method == "eth_estimateGas" && self.revert_bond_estimate_gas {
            let to = params
                .and_then(|p| p.first())
                .and_then(|tx| tx.get("to"))
                .and_then(serde_json::Value::as_str)
                .and_then(|addr| addr.parse::<Address>().ok());
            if to == Some(self.bond_game) {
                self.bond_estimate_started.notify_one();
                self.bond_estimate_release.notified().await;
                return serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32000,
                        "message": "execution reverted",
                    },
                });
            }
        }

        let result = match method {
            "eth_chainId" => serde_json::json!("0x1"),
            "eth_getTransactionCount" => {
                self.nonce_queries.fetch_add(1, Ordering::SeqCst);
                serde_json::json!(format!("0x{:x}", self.chain_nonce.load(Ordering::SeqCst)))
            }
            "eth_maxPriorityFeePerGas" => serde_json::json!("0x3b9aca00"),
            "eth_estimateGas" => serde_json::json!("0x5208"),
            "eth_blockNumber" => serde_json::json!("0x10"),
            "eth_getBlockByNumber" => {
                let mut block: RpcBlock = RpcBlock::default();
                block.header.hash = self.block_hash;
                block.header.inner.number = 16;
                block.header.inner.timestamp = 1_700_000_000;
                block.header.inner.base_fee_per_gas = Some(1_000_000_000);
                serde_json::to_value(block).unwrap()
            }
            "eth_sendRawTransaction" => {
                let raw_hex = params
                    .and_then(|p| p.first())
                    .and_then(serde_json::Value::as_str)
                    .expect("eth_sendRawTransaction missing raw tx");
                let raw: Bytes = raw_hex.parse().expect("valid hex raw tx");
                let envelope = TxEnvelope::decode_2718(&mut raw.as_ref()).expect("valid signed tx");
                let tx_hash = *envelope.tx_hash();
                let to = envelope.to();
                let nonce = envelope.nonce();
                self.published.lock().unwrap().push(PublishedTx { to, nonce, tx_hash });
                if to != Some(self.bond_game) {
                    if !self.bond_pass_finished.load(Ordering::SeqCst) {
                        self.dispute_published_during_bond.store(true, Ordering::SeqCst);
                    }
                    self.dispute_published.notify_one();
                }
                serde_json::to_value(tx_hash).unwrap()
            }
            "eth_getTransactionReceipt" => {
                let hash_hex = params
                    .and_then(|p| p.first())
                    .and_then(serde_json::Value::as_str)
                    .expect("eth_getTransactionReceipt missing hash");
                let requested: B256 = hash_hex.parse().expect("valid tx hash");
                let found = self
                    .published
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|tx| tx.tx_hash == requested)
                    .cloned();
                match found {
                    Some(tx) if tx.to == Some(self.bond_game) => {
                        if self.bond_receipt_polls.fetch_add(1, Ordering::SeqCst) + 1 == 3 {
                            self.bond_polled.notify_one();
                        }
                        serde_json::Value::Null
                    }
                    Some(tx) if self.release_disputes.load(Ordering::SeqCst) => {
                        self.confirmed_disputes.lock().unwrap().insert(tx.tx_hash);
                        let mut receipt = receipt_with_status(true, tx.tx_hash);
                        receipt.block_number = Some(16);
                        receipt.block_hash = Some(self.block_hash);
                        receipt.from = self.sender;
                        receipt.to = tx.to;
                        serde_json::to_value(receipt).unwrap()
                    }
                    _ => serde_json::Value::Null,
                }
            }
            other => panic!("unexpected JSON-RPC method in test server: {other}"),
        };

        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        })
    }
}

async fn spawn_mock_l1_rpc(state: Arc<MockL1RpcState>) -> (url::Url, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let header_end = loop {
                    let n = match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let headers = String::from_utf8_lossy(&buf[..header_end]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, val) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| val.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while buf.len() < header_end + content_length {
                    let n = match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&chunk[..n]);
                }

                let body: serde_json::Value =
                    serde_json::from_slice(&buf[header_end..header_end + content_length]).unwrap();
                let response = match &body {
                    serde_json::Value::Array(reqs) => {
                        let mut results = Vec::with_capacity(reqs.len());
                        for req in reqs {
                            results.push(state.handle_rpc_request(req).await);
                        }
                        serde_json::Value::Array(results)
                    }
                    req => state.handle_rpc_request(req).await,
                };
                let payload = serde_json::to_vec(&response).unwrap();
                let http_response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(http_response.as_bytes()).await;
                let _ = stream.write_all(&payload).await;
            });
        }
    });
    (format!("http://{addr}").parse().unwrap(), handle)
}

#[tokio::test]
async fn test_driver_and_bond_manager_no_nonce_gap_on_pre_publish_revert() {
    let claim_addr = Address::repeat_byte(0xEE);
    let bond_game = addr(0);
    let invalid_game_1 = addr(1);
    let invalid_game_2 = addr(2);

    let signer = PrivateKeySigner::random();
    let bond_pass_finished = Arc::new(AtomicBool::new(false));
    let rpc_state = Arc::new(MockL1RpcState {
        sender: signer.address(),
        bond_game,
        block_hash: B256::repeat_byte(0x11),
        chain_nonce: AtomicUsize::new(0),
        nonce_queries: AtomicUsize::new(0),
        bond_receipt_polls: AtomicUsize::new(0),
        revert_bond_estimate_gas: true,
        release_disputes: AtomicBool::new(true),
        bond_pass_finished: Arc::clone(&bond_pass_finished),
        dispute_published_during_bond: AtomicBool::new(false),
        bond_estimate_started: tokio::sync::Notify::new(),
        bond_estimate_release: tokio::sync::Notify::new(),
        bond_polled: tokio::sync::Notify::new(),
        dispute_published: tokio::sync::Notify::new(),
        published: Mutex::new(Vec::new()),
        confirmed_disputes: Mutex::new(HashSet::new()),
    });
    let (rpc_url, rpc_handle) = spawn_mock_l1_rpc(Arc::clone(&rpc_state)).await;

    // Default tx_send_timeout = Duration::ZERO (matching Challenger CLI default).
    let tx_manager = SimpleTxManager::new(
        RootProvider::new_http(rpc_url.clone()),
        SignerConfig::local(signer),
        TxManagerConfig {
            num_confirmations: 1,
            receipt_query_interval: Duration::from_millis(15),
            resubmission_timeout: Duration::from_secs(60),
            tx_send_timeout: Duration::ZERO,
            tx_not_in_mempool_timeout: Duration::ZERO,
            network_timeout: Duration::from_secs(5),
            ..TxManagerConfig::default()
        },
        1,
        Arc::new(NoopTxMetrics),
    )
    .await
    .unwrap();
    let submitter = ChallengeSubmitter::new(tx_manager.clone());

    let (l2, _, root_15, _root_20) = base_game_mocks();
    let bond_state = MockGameState {
        status: GameStatus::DefenderWins,
        bond_recipient: claim_addr,
        resolved_at: 2_000_000_000,
        bond_unlocked: false,
        ..game_state(10)
    };
    let invalid_state = MockGameState {
        tee_prover: DEFAULT_TEE_PROVER,
        intermediate_output_roots: vec![root_15, BOGUS_ROOT],
        ..game_state(20)
    };
    let factory: Arc<dyn DisputeGameFactoryClient> = Arc::new(MockDisputeGameFactory::new(vec![
        factory_game(0, 0),
        factory_game(1, 0),
        factory_game(2, 0),
    ]));
    let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
        (bond_game, bond_state),
        (invalid_game_1, invalid_state.clone()),
        (invalid_game_2, invalid_state),
    ])));
    let anchor_registry = mock_anchor_registry(Address::ZERO);
    let cancel = CancellationToken::new();

    let bond_pass_done = Arc::new(tokio::sync::Notify::new());
    let bond_manager = BondManager::new(
        BondManagerConfig {
            claim_addresses: vec![claim_addr],
            l1_rpc_url: rpc_url,
            lookback: 1000,
            discovery_interval: Duration::from_secs(300),
            metrics_enabled: false,
        },
        Arc::clone(&factory),
        Arc::clone(&l2) as Arc<dyn base_proof_rpc::L2Provider>,
        SleepNotifyingClock { bond_pass_finished, sleep_started: Arc::clone(&bond_pass_done) },
    );
    let proof_polled = Arc::new(tokio::sync::Notify::new());

    let mut driver = Driver::new(DriverComponents {
        scanner: GameScanner::new(
            Arc::clone(&factory),
            Arc::clone(&verifier) as Arc<dyn AggregateVerifierClient>,
            Arc::clone(&anchor_registry),
        ),
        validator: OutputValidator::new(Arc::clone(&l2)),
        proof_requester: Arc::new(NotifyingProofRequester {
            inner: succeeded_zk_prover(),
            proof_polled: Arc::clone(&proof_polled),
        }),
        submitter: submitter.clone(),
        l1_provider: Arc::new(MockL1::failure("unused")),
        verifier_client: Arc::clone(&verifier) as Arc<dyn AggregateVerifierClient>,
        anchor_updater: AnchorUpdater::new(
            factory,
            anchor_registry,
            l2 as Arc<dyn base_proof_rpc::L2Provider>,
            Address::repeat_byte(0xAA),
            1,
        ),
        poll_interval: Duration::from_millis(10),
        max_proof_duration: Duration::from_secs(4 * 60 * 60),
        tee_submit_retry_limit: 3,
        cancel: cancel.child_token(),
    });

    // Queue ZK proofs for both invalid games before starting BondManager.
    driver.step().await.unwrap();
    assert_eq!(driver.proof_manager.pending_proofs_len(), 2);

    let bond_handle = tokio::spawn(bond_manager.run(
        Arc::clone(&verifier) as Arc<dyn AggregateVerifierClient>,
        submitter,
        cancel.child_token(),
    ));

    // Pause BondManager inside eth_estimateGas so Driver attempts to submit concurrently.
    rpc_state.bond_estimate_started.notified().await;

    let step2 = tokio::spawn(async move {
        driver.step().await.unwrap();
    });
    proof_polled.notified().await;

    // While BondManager is paused inside eth_estimateGas, Driver must stay queued on
    // ChallengeSubmitter::send_lock and neither query nonces nor publish a dispute.
    assert!(
        tokio::time::timeout(Duration::from_millis(50), rpc_state.dispute_published.notified())
            .await
            .is_err(),
        "dispute must stay queued behind in-flight bond eth_estimateGas",
    );
    assert_eq!(rpc_state.nonce_queries.load(Ordering::SeqCst), 0);
    assert!(rpc_state.published.lock().unwrap().is_empty());

    // Release BondManager's eth_estimateGas with ExecutionReverted (simulating another actor
    // winning permissionless claimCredit). With serialized send(), no nonce was allocated before
    // estimate_gas failed, so Driver publishes both disputes starting at nonce 0 with no gap.
    rpc_state.bond_estimate_release.notify_one();
    bond_pass_done.notified().await;
    step2.await.unwrap();

    cancel.cancel();
    tx_manager.close();
    bond_handle.await.unwrap();
    rpc_handle.abort();

    let published = rpc_state.published.lock().unwrap().clone();
    assert_eq!(published.len(), 2, "only the two dispute txs should publish, got {published:?}");
    let nonces: Vec<u64> = published.iter().map(|tx| tx.nonce).collect();
    assert_eq!(nonces, vec![0, 1], "pre-publish bond revert must not leave a nonce gap at 0");
    assert_eq!(rpc_state.confirmed_disputes.lock().unwrap().len(), 2);
    assert_eq!(rpc_state.nonce_queries.load(Ordering::SeqCst), 1);
    assert!(!rpc_state.dispute_published_during_bond.load(Ordering::SeqCst));
}

#[tokio::test]
async fn test_driver_and_bond_manager_preserve_distinct_nonces_across_send_timeout() {
    let claim_addr = Address::repeat_byte(0xEE);
    let bond_game = addr(0);
    let invalid_game_1 = addr(1);
    let invalid_game_2 = addr(2);

    let signer = PrivateKeySigner::random();
    let bond_pass_finished = Arc::new(AtomicBool::new(false));
    let rpc_state = Arc::new(MockL1RpcState {
        sender: signer.address(),
        bond_game,
        block_hash: B256::repeat_byte(0x11),
        chain_nonce: AtomicUsize::new(0),
        nonce_queries: AtomicUsize::new(0),
        bond_receipt_polls: AtomicUsize::new(0),
        revert_bond_estimate_gas: false,
        release_disputes: AtomicBool::new(false),
        bond_pass_finished: Arc::clone(&bond_pass_finished),
        dispute_published_during_bond: AtomicBool::new(false),
        bond_estimate_started: tokio::sync::Notify::new(),
        bond_estimate_release: tokio::sync::Notify::new(),
        bond_polled: tokio::sync::Notify::new(),
        dispute_published: tokio::sync::Notify::new(),
        published: Mutex::new(Vec::new()),
        confirmed_disputes: Mutex::new(HashSet::new()),
    });
    let (rpc_url, rpc_handle) = spawn_mock_l1_rpc(Arc::clone(&rpc_state)).await;

    let tx_manager = SimpleTxManager::new(
        RootProvider::new_http(rpc_url.clone()),
        SignerConfig::local(signer),
        TxManagerConfig {
            num_confirmations: 1,
            receipt_query_interval: Duration::from_millis(15),
            resubmission_timeout: Duration::from_secs(60),
            tx_send_timeout: Duration::from_millis(250),
            tx_not_in_mempool_timeout: Duration::ZERO,
            network_timeout: Duration::from_secs(5),
            ..TxManagerConfig::default()
        },
        1,
        Arc::new(NoopTxMetrics),
    )
    .await
    .unwrap();
    let submitter = ChallengeSubmitter::new(tx_manager.clone());

    let (l2, _, root_15, _root_20) = base_game_mocks();
    let bond_state = MockGameState {
        status: GameStatus::DefenderWins,
        bond_recipient: claim_addr,
        resolved_at: 2_000_000_000,
        bond_unlocked: false,
        ..game_state(10)
    };
    let invalid_state = MockGameState {
        tee_prover: DEFAULT_TEE_PROVER,
        intermediate_output_roots: vec![root_15, BOGUS_ROOT],
        ..game_state(20)
    };
    let factory: Arc<dyn DisputeGameFactoryClient> = Arc::new(MockDisputeGameFactory::new(vec![
        factory_game(0, 0),
        factory_game(1, 0),
        factory_game(2, 0),
    ]));
    let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
        (bond_game, bond_state),
        (invalid_game_1, invalid_state.clone()),
        (invalid_game_2, invalid_state),
    ])));
    let anchor_registry = mock_anchor_registry(Address::ZERO);
    let cancel = CancellationToken::new();

    let bond_timed_out = Arc::new(tokio::sync::Notify::new());
    let bond_manager = BondManager::new(
        BondManagerConfig {
            claim_addresses: vec![claim_addr],
            l1_rpc_url: rpc_url,
            lookback: 1000,
            discovery_interval: Duration::from_secs(300),
            metrics_enabled: false,
        },
        Arc::clone(&factory),
        Arc::clone(&l2) as Arc<dyn base_proof_rpc::L2Provider>,
        SleepNotifyingClock { bond_pass_finished, sleep_started: Arc::clone(&bond_timed_out) },
    );
    let proof_polled = Arc::new(tokio::sync::Notify::new());

    let mut driver = Driver::new(DriverComponents {
        scanner: GameScanner::new(
            Arc::clone(&factory),
            Arc::clone(&verifier) as Arc<dyn AggregateVerifierClient>,
            Arc::clone(&anchor_registry),
        ),
        validator: OutputValidator::new(Arc::clone(&l2)),
        proof_requester: Arc::new(NotifyingProofRequester {
            inner: succeeded_zk_prover(),
            proof_polled: Arc::clone(&proof_polled),
        }),
        submitter: submitter.clone(),
        l1_provider: Arc::new(MockL1::failure("unused")),
        verifier_client: Arc::clone(&verifier) as Arc<dyn AggregateVerifierClient>,
        anchor_updater: AnchorUpdater::new(
            factory,
            anchor_registry,
            l2 as Arc<dyn base_proof_rpc::L2Provider>,
            Address::repeat_byte(0xAA),
            1,
        ),
        poll_interval: Duration::from_millis(10),
        max_proof_duration: Duration::from_secs(4 * 60 * 60),
        tee_submit_retry_limit: 3,
        cancel: cancel.child_token(),
    });

    // Step 1 queues ZK proofs for both invalid games before starting BondManager.
    driver.step().await.unwrap();
    assert_eq!(driver.proof_manager.pending_proofs_len(), 2);

    let bond_handle = tokio::spawn(bond_manager.run(
        Arc::clone(&verifier) as Arc<dyn AggregateVerifierClient>,
        submitter,
        cancel.child_token(),
    ));

    // Wait until BondManager has published nonce 0 and is actively polling receipts.
    rpc_state.bond_polled.notified().await;

    // Simulate the bond tx landing onchain right as it times out so latest nonce advances to 1.
    // Hold dispute receipts back until after BondManager's SendTimeout completes: without
    // ChallengeSubmitter::send_lock, Driver would publish nonce 1 while BondManager is still live,
    // then BondManager's SendTimeout nonce reset would collide with the live dispute on nonce 1.
    rpc_state.chain_nonce.store(1, Ordering::SeqCst);
    let step2 = tokio::spawn(async move {
        driver.step().await.unwrap();
    });
    proof_polled.notified().await;

    bond_timed_out.notified().await;
    assert!(
        !rpc_state.dispute_published_during_bond.load(Ordering::SeqCst),
        "dispute must not publish while the bond tx is still in flight",
    );
    assert_eq!(rpc_state.published.lock().unwrap().len(), 1);

    rpc_state.release_disputes.store(true, Ordering::SeqCst);
    step2.await.unwrap();

    cancel.cancel();
    tx_manager.close();
    bond_handle.await.unwrap();
    rpc_handle.abort();

    let published = rpc_state.published.lock().unwrap().clone();
    assert_eq!(published.len(), 3, "expected 1 bond tx and 2 dispute txs, got {published:?}");
    assert_eq!(published[0].to, Some(bond_game));
    assert_eq!(published[0].nonce, 0);
    assert_eq!(
        rpc_state.confirmed_disputes.lock().unwrap().len(),
        2,
        "both dispute txs must confirm",
    );

    let nonces: Vec<u64> = published.iter().map(|tx| tx.nonce).collect();
    assert_eq!(nonces, vec![0, 1, 2], "serialized sends must keep distinct nonces across timeout");
    assert_eq!(
        rpc_state.nonce_queries.load(Ordering::SeqCst),
        2,
        "expected initial nonce fetch plus one post-timeout chain resync",
    );
}
