//! Shared test utilities: reusable mock stubs for L1/L2 clients, contract clients, and proposer.

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use alloy_eips::BlockNumberOrTag;
use alloy_primitives::{Address, B256, Bytes, U256};
use alloy_rpc_types_eth::{EIP1186AccountProofResponse, Header};
use async_trait::async_trait;
use base_optimism_rpc::{L1BlockId, L1BlockRef, L2BlockRef, OutputAtBlock, SyncStatus};
use base_proof_contracts::{
    AnchorRoot, AnchorSnapshot, AnchorStateRegistryClient, ContractError, DisputeGameFactoryClient,
    GameAtIndex, GameLookupKey, MockAggregateVerifierClient,
};
use base_proof_primitives::{ProofRequest, Proposal};
use base_proof_rpc::{BaseHeader, L1Provider, L2Provider, RollupProvider, RpcError, RpcResult};
use base_prover_service_client::{ProofRequesterProvider, ProverServiceClientError};
use base_prover_service_protocol::{
    DeleteProofRequest, DeleteProofsByTeeSignerRequest, DeleteStaleTeeProofsRequest,
    GetProofRequest, GetProofResponse, ListProofsRequest, ListProofsResponse,
    PROOF_REQUEST_NOT_FOUND_MESSAGE, ProofRequestIdCollisionMessage,
    ProofRequestKind as ApiProofRequestKind, ProofResult as ApiProofResult, ProofStatus,
    ProveBlockRangeRequest, ProveBlockRangeResponse, TeeKind, TeeProofResult,
};
use jsonrpsee::{
    core::client::Error as JsonRpcClientError,
    types::{ErrorCode, ErrorObjectOwned},
};
#[cfg(feature = "metrics")]
use metrics_util::{
    MetricKind,
    debugging::{DebugValue, DebuggingRecorder},
};
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc, watch};

use crate::{
    error::ProposerError,
    output_proposer::{OutputProposer, ProposalOutcome},
    proof_adapter::ProposerProofAdapter,
    proposal_intervals::IntervalResolver,
};

const TEST_SIGNATURE: [u8; 65] = {
    let mut signature = [0xab; 65];
    signature[64] = 1;
    signature
};

/// Mock L1 provider for tests.
#[derive(Debug, Default)]
pub struct MockL1 {
    /// The block number returned by `block_number()`.
    pub latest_block_number: u64,
    /// Headers returned by `header_by_hash()`.
    pub headers_by_hash: HashMap<B256, Header>,
}

impl MockL1 {
    /// Creates a mock L1 provider with the default test L1 head registered.
    pub fn new(latest_block_number: u64) -> Self {
        Self {
            latest_block_number,
            headers_by_hash: [(B256::ZERO, test_l1_header(B256::ZERO, latest_block_number))].into(),
        }
    }
}

#[async_trait]
impl L1Provider for MockL1 {
    async fn header_by_number(
        &self,
        _: BlockNumberOrTag,
    ) -> RpcResult<alloy_rpc_types_eth::Header> {
        Ok(test_l1_header(B256::repeat_byte(0x11), self.latest_block_number))
    }
    async fn header_by_hash(&self, hash: B256) -> RpcResult<alloy_rpc_types_eth::Header> {
        self.headers_by_hash
            .get(&hash)
            .cloned()
            .ok_or_else(|| RpcError::HeaderNotFound(format!("mock: no header for hash {hash}")))
    }
    async fn get_balance(&self, _: Address) -> RpcResult<U256> {
        Ok(U256::ZERO)
    }
}

/// Mock L2 provider for tests.
#[derive(Debug)]
pub struct MockL2;

#[async_trait]
impl L2Provider for MockL2 {
    async fn get_proof(&self, _: Address, _: B256) -> RpcResult<EIP1186AccountProofResponse> {
        unimplemented!()
    }
    async fn header_by_number(&self, _: BlockNumberOrTag) -> RpcResult<BaseHeader> {
        Ok(Header::<alloy_consensus::Header> {
            hash: B256::repeat_byte(0x30),
            ..Default::default()
        }
        .into())
    }
}

/// Mock rollup node client for tests.
///
/// When `max_safe_block` is set, `output_at_block` returns an error for any
/// block number exceeding the limit, simulating a rollup node that hasn't
/// reached that safe head yet.
#[derive(Debug)]
pub struct MockRollupClient {
    /// The sync status returned by `sync_status()`.
    pub sync_status: SyncStatus,
    /// Map of block number to output root returned by `output_at_block()`.
    pub output_roots: HashMap<u64, B256>,
    /// When set, blocks beyond this number return an error.
    pub max_safe_block: Option<u64>,
}

#[async_trait]
impl RollupProvider for MockRollupClient {
    async fn sync_status(&self) -> RpcResult<SyncStatus> {
        Ok(self.sync_status.clone())
    }
    async fn output_at_block(&self, block_number: u64) -> RpcResult<OutputAtBlock> {
        if let Some(max) = self.max_safe_block
            && block_number > max
        {
            return Err(RpcError::BlockNotFound(format!(
                "mock: block {block_number} beyond safe head {max}"
            )));
        }
        let root = self
            .output_roots
            .get(&block_number)
            .copied()
            .unwrap_or_else(|| B256::repeat_byte(block_number as u8));
        Ok(OutputAtBlock { output_root: root, block_ref: test_l2_block_ref(block_number, root) })
    }
    async fn fresh_output_at_block(&self, block_number: u64) -> RpcResult<OutputAtBlock> {
        self.output_at_block(block_number).await
    }
}

/// Rollup provider fake whose `sync_status` panics once armed.
///
/// Hand-rolled instead of `mockall::automock` because pipeline panic tests arm the panic
/// concurrently while `ProvingPipeline` and `SimpleTxManager` hold an in-flight L1 transaction.
#[derive(Debug)]
pub struct PanicOnDemandRollup {
    inner: MockRollupClient,
    /// When `true`, the next `sync_status()` call panics with the configured message.
    pub should_panic: AtomicBool,
    panic_message: &'static str,
}

impl PanicOnDemandRollup {
    /// Creates a fake that panics immediately on every `sync_status()` call.
    pub fn always(panic_message: &'static str) -> Self {
        Self {
            inner: MockRollupClient {
                sync_status: test_sync_status(200, B256::ZERO),
                output_roots: HashMap::new(),
                max_safe_block: None,
            },
            should_panic: AtomicBool::new(true),
            panic_message,
        }
    }

    /// Creates a fake backed by `inner` that starts disarmed and panics once `should_panic` is set.
    pub const fn toggleable(inner: MockRollupClient, panic_message: &'static str) -> Self {
        Self { inner, should_panic: AtomicBool::new(false), panic_message }
    }
}

#[async_trait]
impl RollupProvider for PanicOnDemandRollup {
    async fn sync_status(&self) -> RpcResult<SyncStatus> {
        if self.should_panic.load(Ordering::SeqCst) {
            panic!("{}", self.panic_message);
        }
        self.inner.sync_status().await
    }

    async fn output_at_block(&self, block_number: u64) -> RpcResult<OutputAtBlock> {
        self.inner.output_at_block(block_number).await
    }

    async fn fresh_output_at_block(&self, block_number: u64) -> RpcResult<OutputAtBlock> {
        self.inner.fresh_output_at_block(block_number).await
    }
}

/// Rollup provider fake whose `sync_status` is stepped one tick at a time via a channel.
///
/// Hand-rolled instead of `mockall::automock` because readiness tests script per-tick
/// success/failure outcomes and inspect `/readyz` between ticks while the pipeline is
/// in flight.
#[derive(Debug)]
pub struct SteppedRollupClient {
    inner: MockRollupClient,
    entered_tx: watch::Sender<usize>,
    outcome_rx: AsyncMutex<mpsc::UnboundedReceiver<bool>>,
}

impl SteppedRollupClient {
    /// Creates a stepped rollup fake reporting `finalized_head` on healthy ticks.
    pub fn new(finalized_head: u64) -> (Self, watch::Receiver<usize>, mpsc::UnboundedSender<bool>) {
        let (entered_tx, entered_rx) = watch::channel(0);
        let (outcome_tx, outcome_rx) = mpsc::unbounded_channel();
        let client = Self {
            inner: MockRollupClient {
                sync_status: test_sync_status(finalized_head, B256::ZERO),
                output_roots: HashMap::new(),
                max_safe_block: None,
            },
            entered_tx,
            outcome_rx: AsyncMutex::new(outcome_rx),
        };
        (client, entered_rx, outcome_tx)
    }
}

#[async_trait]
impl RollupProvider for SteppedRollupClient {
    async fn sync_status(&self) -> RpcResult<SyncStatus> {
        self.entered_tx.send_modify(|n| *n += 1);
        let succeed = self.outcome_rx.lock().await.recv().await.unwrap_or(false);
        if succeed {
            self.inner.sync_status().await
        } else {
            Err(RpcError::Connection("simulated recovery failure".into()))
        }
    }

    async fn output_at_block(&self, block_number: u64) -> RpcResult<OutputAtBlock> {
        self.inner.output_at_block(block_number).await
    }

    async fn fresh_output_at_block(&self, block_number: u64) -> RpcResult<OutputAtBlock> {
        self.inner.fresh_output_at_block(block_number).await
    }
}

/// Mock anchor state registry contract client for tests.
#[derive(Debug)]
pub struct MockAnchorStateRegistry {
    /// The anchor root returned by `anchor_snapshot()`.
    pub anchor_root: AnchorRoot,
    /// The anchor game returned by `anchor_snapshot()`.
    pub anchor_game: Address,
}

#[async_trait]
impl AnchorStateRegistryClient for MockAnchorStateRegistry {
    async fn anchor_snapshot(&self) -> Result<AnchorSnapshot, ContractError> {
        Ok(AnchorSnapshot { anchor_root: self.anchor_root, anchor_game: self.anchor_game })
    }
}

/// Mock dispute game factory contract client for tests.
///
/// `uuid_games` stores games keyed by `(game_type, root_claim, extra_data)` for
/// the `games()` UUID-based lookup. When a key is not found, the lookup returns
/// `Address::ZERO` (no game exists).
///
/// When `games_should_fail` is `true`, all `games()` calls return a
/// `ContractError::Validation` to simulate RPC failures.
#[derive(Debug, Default)]
pub struct MockDisputeGameFactory {
    /// The game count returned by `game_count()`.
    pub game_count: u64,
    /// UUID-keyed game proxy lookups for `games()`.
    pub uuid_games: HashMap<(u32, B256, Bytes), Address>,
    /// Ordered responses for repeated `games()` calls.
    pub uuid_game_responses: Mutex<VecDeque<Address>>,
    /// When true, all `games()` calls return an error.
    pub games_should_fail: bool,
    /// Bond amount returned by `init_bonds()`.
    pub init_bond: Mutex<U256>,
    /// When true, all `init_bonds()` calls return an error.
    pub init_bond_should_fail: bool,
    /// Number of `games()` calls observed.
    pub games_calls: AtomicUsize,
    /// Notified each time `games()` is called.
    pub games_called: Notify,
}

impl MockDisputeGameFactory {
    /// Creates a mock whose `games()` calls pop from the given responses.
    pub fn with_uuid_game_responses(responses: impl IntoIterator<Item = Address>) -> Self {
        Self { uuid_game_responses: Mutex::new(responses.into_iter().collect()), ..Self::default() }
    }
}

#[async_trait]
impl DisputeGameFactoryClient for MockDisputeGameFactory {
    async fn game_count(&self) -> Result<u64, ContractError> {
        Ok(self.game_count)
    }
    async fn game_at_index(&self, _: u64) -> Result<GameAtIndex, ContractError> {
        unimplemented!("unused in proposer tests")
    }
    async fn init_bonds(&self, _: u32) -> Result<U256, ContractError> {
        if self.init_bond_should_fail {
            return Err(ContractError::Validation(
                "mock: simulated init_bonds() RPC failure".into(),
            ));
        }
        Ok(*self.init_bond.lock().unwrap())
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
        self.games_calls.fetch_add(1, Ordering::SeqCst);
        self.games_called.notify_one();
        if self.games_should_fail {
            return Err(ContractError::Validation("mock: simulated games() RPC failure".into()));
        }
        if let Some(response) = self.uuid_game_responses.lock().unwrap().pop_front() {
            return Ok(response);
        }
        Ok(self
            .uuid_games
            .get(&(game_type, root_claim, extra_data))
            .copied()
            .unwrap_or(Address::ZERO))
    }
}

/// Mutable `AnchorStateRegistry` client for simulating anchor updates and L1 reorgs across ticks.
///
/// Hand-rolled rather than `mockall::automock` because tests mutate L1 state
/// between recovery calls while `ProofRecovery` holds `Arc<dyn AnchorStateRegistryClient>`.
#[derive(Debug)]
pub struct StatefulAnchorStateRegistry {
    /// Current anchor snapshot returned by `anchor_snapshot()`.
    pub snapshot: Mutex<AnchorSnapshot>,
}

impl StatefulAnchorStateRegistry {
    /// Creates a stateful anchor registry initialized with `snapshot`.
    pub const fn new(snapshot: AnchorSnapshot) -> Self {
        Self { snapshot: Mutex::new(snapshot) }
    }

    /// Replaces the current anchor snapshot.
    pub fn set_snapshot(&self, snapshot: AnchorSnapshot) {
        *self.snapshot.lock().unwrap() = snapshot;
    }
}

#[async_trait]
impl AnchorStateRegistryClient for StatefulAnchorStateRegistry {
    async fn anchor_snapshot(&self) -> Result<AnchorSnapshot, ContractError> {
        Ok(*self.snapshot.lock().unwrap())
    }
}

/// Mutable `DisputeGameFactory` client for simulating game creations and L1 reorgs across ticks.
///
/// Hand-rolled rather than `mockall::automock` because tests mutate L1 state
/// between concurrent pipeline ticks and share it across the factory and
/// `OutputProposer` test doubles.
#[derive(Debug, Default)]
pub struct StatefulDisputeGameFactory {
    /// Current `game_count()` value.
    pub game_count: Mutex<u64>,
    /// Current canonical games keyed by `(game_type, root_claim, extra_data)`.
    pub uuid_games: Mutex<HashMap<(u32, B256, Bytes), Address>>,
    /// When true, all `games()` calls return a contract error.
    pub games_should_fail: AtomicBool,
    /// Number of `games()` calls observed.
    pub games_calls: AtomicUsize,
    /// When set to `Some(n)`, fails `games()` once `games_calls >= n`.
    pub fail_games_after: Mutex<Option<usize>>,
}

impl StatefulDisputeGameFactory {
    /// Inserts a game into the factory and increments `game_count`.
    pub fn insert_game(&self, game_type: u32, key: &GameLookupKey, proxy: Address) {
        self.uuid_games
            .lock()
            .unwrap()
            .insert((game_type, key.root_claim, key.extra_data.clone()), proxy);
        *self.game_count.lock().unwrap() += 1;
    }

    /// Simulates an L1 reorg by clearing all games and setting `game_count`.
    pub fn reorg_clear(&self, new_game_count: u64) {
        self.uuid_games.lock().unwrap().clear();
        *self.game_count.lock().unwrap() = new_game_count;
    }

    /// Simulates an L1 reorg replacing `key` with `replacement` (or removing it when `None`)
    /// and setting `game_count`.
    pub fn reorg_replace(
        &self,
        game_type: u32,
        key: &GameLookupKey,
        replacement: Option<Address>,
        new_game_count: u64,
    ) {
        let mut games = self.uuid_games.lock().unwrap();
        let map_key = (game_type, key.root_claim, key.extra_data.clone());
        match replacement {
            Some(addr) => {
                games.insert(map_key, addr);
            }
            None => {
                games.remove(&map_key);
            }
        }
        *self.game_count.lock().unwrap() = new_game_count;
    }

    /// Returns the number of `games()` calls made so far.
    pub fn games_calls(&self) -> usize {
        self.games_calls.load(Ordering::SeqCst)
    }

    /// Resets the observed `games()` call counter to zero.
    pub fn reset_games_calls(&self) {
        self.games_calls.store(0, Ordering::SeqCst);
    }

    /// Configures `games()` to fail once the observed call count reaches `call_limit`.
    pub fn set_fail_games_after(&self, call_limit: Option<usize>) {
        *self.fail_games_after.lock().unwrap() = call_limit;
    }
}

#[async_trait]
impl DisputeGameFactoryClient for StatefulDisputeGameFactory {
    async fn game_count(&self) -> Result<u64, ContractError> {
        Ok(*self.game_count.lock().unwrap())
    }
    async fn game_at_index(&self, _: u64) -> Result<GameAtIndex, ContractError> {
        unimplemented!("unused in proposer tests")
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
        let call_index = self.games_calls.fetch_add(1, Ordering::SeqCst);
        let exceeded_limit =
            self.fail_games_after.lock().unwrap().is_some_and(|limit| call_index >= limit);
        if self.games_should_fail.load(Ordering::SeqCst) || exceeded_limit {
            return Err(ContractError::Validation("mock: simulated games() RPC failure".into()));
        }
        Ok(self
            .uuid_games
            .lock()
            .unwrap()
            .get(&(game_type, root_claim, extra_data))
            .copied()
            .unwrap_or(Address::ZERO))
    }
}

/// Address returned by `MockDisputeGameFactory::game_impls`.
pub const TEST_IMPL_ADDRESS: Address = Address::repeat_byte(0xA1);

/// Mock aggregate verifier contract client for tests.
///
/// `read_intervals_for_starting_block` mirrors the onchain
/// `intervalsForStartingBlock`: games whose range starts at or after
/// `fast_activation_block` are created with the fast-cadence interval pair.
/// The default is a chain on which the speedup is unscheduled.
#[derive(Debug)]
pub struct MockAggregateVerifier {
    /// L1 head returned by `l1_head()`.
    pub l1_head: B256,
    /// Slow-cadence `BLOCK_INTERVAL`.
    pub block_interval: u64,
    /// Slow-cadence `INTERMEDIATE_BLOCK_INTERVAL`.
    pub intermediate_block_interval: u64,
    /// First starting block that uses the fast-cadence interval pair.
    pub fast_activation_block: u64,
    /// Fast-cadence `BLOCK_INTERVAL`.
    pub fast_block_interval: u64,
    /// Fast-cadence `INTERMEDIATE_BLOCK_INTERVAL`.
    pub fast_intermediate_block_interval: u64,
}

impl Default for MockAggregateVerifier {
    fn default() -> Self {
        Self {
            l1_head: B256::ZERO,
            block_interval: 100,
            intermediate_block_interval: 100,
            fast_activation_block: u64::MAX,
            fast_block_interval: 100,
            fast_intermediate_block_interval: 100,
        }
    }
}

/// Builds an [`IntervalResolver`] backed by `verifier` and a default factory.
pub fn test_interval_resolver(verifier: MockAggregateVerifier) -> Arc<IntervalResolver> {
    Arc::new(IntervalResolver::new(
        Arc::new(verifier.client()),
        Arc::new(MockDisputeGameFactory::default()),
        0,
    ))
}

/// Builds an [`IntervalResolver`] that reports a single interval pair everywhere.
pub fn test_fixed_interval_resolver(
    block_interval: u64,
    intermediate_block_interval: u64,
) -> Arc<IntervalResolver> {
    test_interval_resolver(MockAggregateVerifier {
        block_interval,
        intermediate_block_interval,
        fast_block_interval: block_interval,
        fast_intermediate_block_interval: intermediate_block_interval,
        ..Default::default()
    })
}

impl MockAggregateVerifier {
    /// Set only the calls used by the proposer; any other contract read fails the test.
    pub fn client(self) -> MockAggregateVerifierClient {
        let mut client = MockAggregateVerifierClient::new();
        client.expect_l1_head().returning(move |_| Ok(self.l1_head));
        client.expect_read_intervals_for_starting_block().returning(move |_, starting_block| {
            if starting_block < self.fast_activation_block {
                Ok((self.block_interval, self.intermediate_block_interval))
            } else {
                Ok((self.fast_block_interval, self.fast_intermediate_block_interval))
            }
        });
        client
    }
}

/// Creates a test L1 RPC header with the given block hash and number.
pub fn test_l1_header(hash: B256, number: u64) -> Header {
    Header {
        hash,
        inner: alloy_consensus::Header { number, ..Default::default() },
        ..Default::default()
    }
}

/// Creates a test [`L1BlockRef`] with the given block number.
pub fn test_l1_block_ref(number: u64) -> L1BlockRef {
    L1BlockRef { hash: B256::ZERO, number, parent_hash: B256::ZERO, timestamp: 1_000_000 + number }
}

/// Creates a test [`L2BlockRef`] with the given block number and hash.
pub fn test_l2_block_ref(number: u64, hash: B256) -> L2BlockRef {
    L2BlockRef {
        hash,
        number,
        parent_hash: B256::ZERO,
        timestamp: 1_000_000 + number,
        l1origin: L1BlockId { hash: B256::ZERO, number: 100 + number },
        sequence_number: 0,
    }
}

/// Creates a test [`SyncStatus`] with the given safe block number and hash.
pub fn test_sync_status(safe_number: u64, safe_hash: B256) -> SyncStatus {
    let l1 = test_l1_block_ref(1000);
    let mut l2 = test_l2_block_ref(safe_number, safe_hash);
    l2.l1origin.hash = l1.hash;
    l2.l1origin.number = l1.number;
    SyncStatus {
        current_l1: l1,
        current_l1_finalized: None,
        head_l1: l1,
        safe_l1: l1,
        finalized_l1: l1,
        unsafe_l2: l2,
        safe_l2: l2,
        finalized_l2: l2,
        pending_safe_l2: None,
    }
}

/// Creates a test [`AnchorRoot`] with the given L2 block number.
pub fn test_anchor_root(block_number: u64) -> AnchorRoot {
    AnchorRoot { root: B256::ZERO, l2_block_number: block_number }
}

/// Creates a test [`Proposal`] with the given L2 block number.
pub fn test_proposal(block_number: u64) -> Proposal {
    Proposal {
        output_root: B256::repeat_byte(block_number as u8),
        signature: Bytes::from_static(&TEST_SIGNATURE),
        l1_origin_hash: B256::repeat_byte(0x02),
        l1_origin_number: 100 + block_number,
        l2_block_number: block_number,
        prev_output_root: B256::repeat_byte(0x03),
        config_hash: B256::repeat_byte(0x04),
        schedule_id: B256::repeat_byte(0x05),
    }
}

/// Creates a zeroed TEE [`ProofRequest`] for a game with one intermediate root
/// at the mock verifier's default block interval.
pub fn test_proof_request() -> ProofRequest {
    ProofRequest::for_tests(0, MockAggregateVerifier::default().block_interval)
}

/// Mock prover-service requester for pipeline tests.
#[derive(Debug, Default)]
pub struct MockProofRequester {
    /// Requests accepted through `prove_block_range`.
    pub requests: Mutex<HashMap<String, ProveBlockRangeRequest>>,
    /// Sessions that should return a terminal failed status from `get_proof`.
    pub failed_sessions: Mutex<HashMap<String, String>>,
    /// TEE signers passed to batch deletion.
    pub deleted_tee_signers: Mutex<Vec<Address>>,
    /// Stale TEE proof deletion requests recorded by `delete_stale_tee_proofs`.
    pub deleted_stale_tee_proofs: Mutex<Vec<DeleteStaleTeeProofsRequest>>,
    /// `(claimed_l2_block_number, l1_head_number)` pairs recorded when new TEE requests are inserted.
    pub dispatched_l1_heads: Mutex<Vec<(u64, u64)>>,
    /// Reject every `prove_block_range` call with an L1 head conflict.
    pub reject_l1_head_conflict: bool,
    /// Reject `prove_block_range` with an L1 head conflict when an existing session has a different `l1_head`.
    pub enforce_l1_head_conflict: bool,
    /// Return a mismatched session id from `prove_block_range`.
    pub return_wrong_session_id: bool,
    /// Reject every `delete_proof_request` call with a timeout.
    pub reject_delete: bool,
    /// Reject `delete_stale_tee_proofs` with JSON-RPC `MethodNotFound` to simulate an older server.
    pub reject_stale_delete_method_not_found: bool,
}

impl MockProofRequester {
    /// Inserts a pre-existing TEE request without recording it in `dispatched_l1_heads`.
    pub fn seed_tee_request(&self, block: u64, l1_head_number: u64, proposer: Address) {
        let root = B256::repeat_byte(block as u8);
        let req = ProposerProofAdapter::tee_prove_block_range_request(ProofRequest {
            claimed_l2_output_root: root,
            claimed_l2_block_number: block,
            l1_head: B256::repeat_byte((l1_head_number & 0xff) as u8),
            l1_head_number,
            proposer,
            ..test_proof_request()
        });
        self.requests.lock().unwrap().insert(req.proof.session_id.clone(), req);
    }
}

#[async_trait]
impl ProofRequesterProvider for MockProofRequester {
    async fn prove_block_range(
        &self,
        request: ProveBlockRangeRequest,
    ) -> Result<ProveBlockRangeResponse, ProverServiceClientError> {
        let session_id = request.proof.session_id.clone();
        if self.reject_l1_head_conflict {
            return Err(ProverServiceClientError::from(JsonRpcClientError::Call(
                ErrorObjectOwned::owned(
                    ProverServiceClientError::ERROR_FAILED_PRECONDITION,
                    ProofRequestIdCollisionMessage::for_field(session_id, "l1_head"),
                    None::<()>,
                ),
            )));
        }

        let mut requests = self.requests.lock().unwrap();
        if self.enforce_l1_head_conflict
            && let Some(existing) = requests.get(&session_id)
            && let (ApiProofRequestKind::Tee(stored), ApiProofRequestKind::Tee(incoming)) =
                (&existing.proof.request, &request.proof.request)
        {
            if stored.proof.l1_head != incoming.proof.l1_head {
                return Err(ProverServiceClientError::from(JsonRpcClientError::Call(
                    ErrorObjectOwned::owned(
                        ProverServiceClientError::ERROR_FAILED_PRECONDITION,
                        ProofRequestIdCollisionMessage::for_field(&session_id, "l1_head"),
                        None::<()>,
                    ),
                )));
            }
            return Ok(ProveBlockRangeResponse { session_id });
        }
        if let ApiProofRequestKind::Tee(incoming) = &request.proof.request {
            self.dispatched_l1_heads
                .lock()
                .unwrap()
                .push((incoming.proof.claimed_l2_block_number, incoming.proof.l1_head_number));
        }
        requests.insert(session_id.clone(), request);
        if self.return_wrong_session_id {
            return Ok(ProveBlockRangeResponse { session_id: "wrong-session".to_owned() });
        }

        Ok(ProveBlockRangeResponse { session_id })
    }

    async fn get_proof(
        &self,
        request: GetProofRequest,
    ) -> Result<GetProofResponse, ProverServiceClientError> {
        if let Some(message) = self.failed_sessions.lock().unwrap().get(&request.session_id) {
            return Ok(GetProofResponse {
                status: ProofStatus::Failed,
                error_message: Some(message.clone()),
                result: None,
                generation: None,
            });
        }

        let requests = self.requests.lock().unwrap();
        let request = requests.get(&request.session_id).ok_or_else(|| {
            // Mirror the production prover-service: an unknown session_id surfaces
            // as a JSON-RPC NotFound error. The proposer pipeline relies
            // on this to distinguish "no session yet, dispatch needed" from other
            // transient or terminal errors.
            ProverServiceClientError::RpcTransport(JsonRpcClientError::Call(
                ErrorObjectOwned::owned(
                    ProverServiceClientError::ERROR_NOT_FOUND,
                    PROOF_REQUEST_NOT_FOUND_MESSAGE,
                    None::<()>,
                ),
            ))
        })?;
        let ApiProofRequestKind::Tee(tee_request) = &request.proof.request else {
            return Err(ProverServiceClientError::UnexpectedResultPayload(
                "expected TEE request".to_owned(),
            ));
        };
        let target = tee_request.proof.claimed_l2_block_number;
        // Sample like the enclave over one game at the mock verifier's default block interval,
        // which is what proposer tests use.
        let span = MockAggregateVerifier::default().block_interval;
        let interval = tee_request.proof.intermediate_block_interval.get();
        let start = target.saturating_sub(span);
        let intermediate_roots = (1..=span / interval)
            .map(|i| start + i * interval)
            .map(|block| {
                if block == target {
                    tee_request.proof.claimed_l2_output_root
                } else {
                    test_proposal(block).output_root
                }
            })
            .collect();
        let aggregate_proposal = Proposal {
            output_root: tee_request.proof.claimed_l2_output_root,
            l1_origin_hash: tee_request.proof.l1_head,
            l1_origin_number: tee_request.proof.l1_head_number,
            l2_block_number: target,
            prev_output_root: tee_request.proof.agreed_l2_output_root,
            ..test_proposal(target)
        };
        Ok(GetProofResponse {
            status: ProofStatus::Succeeded,
            error_message: None,
            result: Some(ApiProofResult::Tee(TeeProofResult {
                aggregate_proposal,
                intermediate_roots,
                tee_kind: TeeKind::AwsNitro,
                tee_signer: Address::repeat_byte(0x11),
            })),
            generation: None,
        })
    }

    async fn delete_proof_request(
        &self,
        request: DeleteProofRequest,
    ) -> Result<(), ProverServiceClientError> {
        if self.reject_delete {
            return Err(ProverServiceClientError::Timeout("simulated delete failure".into()));
        }

        self.requests.lock().unwrap().remove(&request.session_id);
        self.failed_sessions.lock().unwrap().remove(&request.session_id);
        Ok(())
    }

    async fn delete_proofs_by_tee_signer(
        &self,
        request: DeleteProofsByTeeSignerRequest,
    ) -> Result<u64, ProverServiceClientError> {
        if self.reject_delete {
            return Err(ProverServiceClientError::Timeout("simulated delete failure".into()));
        }

        self.deleted_tee_signers.lock().unwrap().push(request.tee_signer);
        let deleted_count = self.requests.lock().unwrap().drain().count() as u64;
        Ok(deleted_count)
    }

    async fn delete_stale_tee_proofs(
        &self,
        request: DeleteStaleTeeProofsRequest,
    ) -> Result<u64, ProverServiceClientError> {
        if self.reject_stale_delete_method_not_found {
            return Err(ProverServiceClientError::from(JsonRpcClientError::Call(
                ErrorObjectOwned::owned(
                    ErrorCode::MethodNotFound.code(),
                    "Method not found",
                    None::<()>,
                ),
            )));
        }
        if self.reject_delete {
            return Err(ProverServiceClientError::Timeout("simulated delete failure".into()));
        }

        self.deleted_stale_tee_proofs.lock().unwrap().push(request);
        let mut requests = self.requests.lock().unwrap();
        let before = requests.len();
        requests.retain(|_, stored| {
            let ApiProofRequestKind::Tee(tee) = &stored.proof.request else {
                return true;
            };
            let matches = tee.proof.proposer == request.proposer
                && tee.proof.claimed_l2_block_number >= request.min_l2_block_number
                && tee.proof.l1_head_number <= request.max_l1_origin_number;
            !matches
        });
        Ok((before - requests.len()) as u64)
    }

    async fn list_proofs(
        &self,
        _request: ListProofsRequest,
    ) -> Result<ListProofsResponse, ProverServiceClientError> {
        unimplemented!("tests do not list proofs")
    }
}

/// Mock output proposer that succeeds unless configured with a create error.
#[derive(Debug, Default)]
pub struct MockOutputProposer {
    /// Number of `propose_output()` calls.
    pub created: Mutex<u32>,
    /// Init bond values passed to `propose_output()`.
    pub init_bonds: Mutex<Vec<U256>>,
    /// Game addresses passed to `verify_proposal_proof()`.
    pub verified: Mutex<Vec<Address>>,
    /// Error returned by the next `propose_output` call.
    pub create_error: Mutex<Option<ProposerError>>,
    /// Error returned by the next `verify_proposal_proof` call.
    pub verify_error: Mutex<Option<ProposerError>>,
}

impl MockOutputProposer {
    /// Creates a mock that fails the next output proposal.
    pub fn with_create_error(error: ProposerError) -> Self {
        Self { create_error: Mutex::new(Some(error)), ..Default::default() }
    }
}

#[async_trait]
impl OutputProposer for MockOutputProposer {
    async fn propose_output(
        &self,
        _proposal: &Proposal,
        _parent_address: Address,
        _intermediate_roots: &[B256],
        init_bond: U256,
    ) -> Result<ProposalOutcome, ProposerError> {
        *self.created.lock().unwrap() += 1;
        self.init_bonds.lock().unwrap().push(init_bond);
        if let Some(error) = self.create_error.lock().unwrap().take() {
            return Err(error);
        }
        Ok(ProposalOutcome::Submitted)
    }

    async fn verify_proposal_proof(
        &self,
        game_address: Address,
        _proposal: &Proposal,
    ) -> Result<ProposalOutcome, ProposerError> {
        self.verified.lock().unwrap().push(game_address);
        if let Some(error) = self.verify_error.lock().unwrap().take() {
            return Err(error);
        }
        Ok(ProposalOutcome::Submitted)
    }
}

/// Output proposer fake that signals entry and waits on a release gate before completing.
///
/// Hand-rolled instead of `mockall::automock` because cancel-safety tests pause inside
/// `propose_output` or `verify_proposal_proof` while cancelling the pipeline/collector
/// concurrently and then release the gate to verify the in-flight send finishes cleanly
/// without being dropped.
#[derive(Debug, Default)]
pub struct BlockingOutputProposer {
    /// Notified once `propose_output()` or `verify_proposal_proof()` begins executing.
    pub entered: Notify,
    /// Released by the test to let the in-flight submission complete.
    pub release: Notify,
    /// Number of submission calls started.
    pub started: AtomicUsize,
    /// Number of submission calls that ran to completion.
    pub completed: AtomicUsize,
    /// Optional error returned when the in-flight submission completes.
    pub result_error: Mutex<Option<ProposerError>>,
}

impl BlockingOutputProposer {
    async fn wait_gate(&self) -> Result<ProposalOutcome, ProposerError> {
        self.started.fetch_add(1, Ordering::SeqCst);
        self.entered.notify_one();
        self.release.notified().await;
        self.completed.fetch_add(1, Ordering::SeqCst);
        if let Some(error) = self.result_error.lock().unwrap().take() {
            return Err(error);
        }
        Ok(ProposalOutcome::Submitted)
    }
}

#[async_trait]
impl OutputProposer for BlockingOutputProposer {
    async fn propose_output(
        &self,
        _proposal: &Proposal,
        _parent_address: Address,
        _intermediate_roots: &[B256],
        _init_bond: U256,
    ) -> Result<ProposalOutcome, ProposerError> {
        self.wait_gate().await
    }

    async fn verify_proposal_proof(
        &self,
        _game_address: Address,
        _proposal: &Proposal,
    ) -> Result<ProposalOutcome, ProposerError> {
        self.wait_gate().await
    }
}

/// Returns recorded `base_proposer.errors_total` counter values keyed by `error_type`.
#[cfg(feature = "metrics")]
pub fn recorded_error_counts(recorder: &DebuggingRecorder) -> HashMap<String, u64> {
    recorder
        .snapshotter()
        .snapshot()
        .into_vec()
        .into_iter()
        .filter_map(|(ck, _, _, value)| {
            if ck.kind() != MetricKind::Counter || ck.key().name() != "base_proposer.errors_total" {
                return None;
            }
            let DebugValue::Counter(count) = value else {
                return None;
            };
            let error_type =
                ck.key().labels().find(|l| l.key() == "error_type")?.value().to_owned();
            Some((error_type, count))
        })
        .collect()
}
