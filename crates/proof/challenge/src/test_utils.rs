//! Test utilities: mock stubs for contract clients, ZK proof provider, and scanner tests.

use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use alloy_consensus::Header as ConsensusHeader;
use alloy_eips::BlockNumberOrTag;
use alloy_primitives::{Address, B256, Bytes, U256, keccak256};
use alloy_rlp::Encodable;
use alloy_rpc_types_eth::{EIP1186AccountProofResponse, Header as RpcHeader};
use alloy_trie::{HashBuilder, Nibbles, TrieAccount, proof::ProofRetainer};
use async_trait::async_trait;
use base_common_consensus::Predeploys;
use base_proof_contracts::{
    AggregateVerifierClient, AnchorPreflight, AnchorRoot, AnchorSnapshot,
    AnchorStateRegistryClient, ContractError, DisputeGameFactoryClient, GameAtIndex, GameInfo,
    GameStatus,
};
use base_proof_rpc::{BaseHeader, L1Provider, L2Provider, RpcError, RpcResult};
use base_prover_service_client::{ProofRequesterProvider, ProverServiceClientError};
use base_prover_service_protocol::{
    DeleteProofRequest, GetProofRequest, GetProofResponse, PROOF_REQUEST_NOT_FOUND_MESSAGE,
    ProofRequestIdCollisionMessage, ProofRequestKind, ProofResult as ApiProofResult, ProofStatus,
    ProveBlockRangeRequest, ProveBlockRangeResponse, SnarkPlonkProofResult, ZkProofResult, ZkVm,
};
use base_tx_manager::{
    SendHandle, SendResponse, TxCandidate, TxManager, TxManagerError, test_utils::MockTxManager,
};
use jsonrpsee::{core::client::Error as JsonRpcClientError, types::ErrorObjectOwned};
use tokio::sync::{Notify, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::{
    Event as TracingEvent, Level,
    field::Field,
    span::{Attributes, Id},
};
use tracing_subscriber::{Layer, Registry, layer::Context, prelude::*};

/// Discovery interval used in tests (5 minutes).
pub const TEST_DISCOVERY_INTERVAL: Duration = Duration::from_secs(300);

/// Per-game state for the mock verifier.
#[derive(Debug, Clone)]
pub struct MockGameState {
    /// Game status.
    pub status: GameStatus,
    /// Address of the ZK prover (`Address::ZERO` if unchallenged).
    pub zk_prover: Address,
    /// Address of the TEE prover (`Address::ZERO` if no TEE proof submitted).
    pub tee_prover: Address,
    /// Game type ID reported by `AggregateVerifier::gameType()`.
    pub game_type: u32,
    /// Game info (root claim, L2 block number, parent index).
    pub game_info: GameInfo,
    /// Starting block number for this game.
    pub starting_block_number: u64,
    /// L1 head block hash stored at game creation time.
    pub l1_head: B256,
    /// Intermediate output roots for this game.
    pub intermediate_output_roots: Vec<B256>,
    /// 1-based index of the challenged intermediate root (`0` = unchallenged).
    pub countered_index: u64,
    /// Whether the game's dispute period has elapsed.
    pub game_over: bool,
    /// Timestamp at which the game was resolved (`0` if unresolved).
    pub resolved_at: u64,
    /// Address that will receive the bond.
    pub bond_recipient: Address,
    /// Whether the bond has been unlocked.
    pub bond_unlocked: bool,
    /// Whether the bond has been claimed.
    pub bond_claimed: bool,
    /// Address of the `DelayedWETH` contract.
    pub delayed_weth: Address,
    /// Address of the `AnchorStateRegistry` contract.
    pub anchor_state_registry: Address,
    /// Whether the game is finalized in the `AnchorStateRegistry`.
    pub is_finalized: bool,
    /// Whether the game is blacklisted in the `AnchorStateRegistry`.
    pub blacklisted: bool,
    /// Whether the game is retired in the `AnchorStateRegistry`.
    pub retired: bool,
    /// Whether the game matches the `AnchorStateRegistry`'s respected game type.
    pub respected: bool,
    /// Whether the `AnchorStateRegistry` is paused.
    pub paused: bool,
    /// Current anchor root returned by the `AnchorStateRegistry`.
    pub anchor_root: AnchorRoot,
    /// Selector of the custom error a simulated `resolve()` reverts with (`None` succeeds).
    pub resolve_revert: Option<[u8; 4]>,
    /// Status a simulated `resolve()` returns when it does not revert.
    pub resolve_status: GameStatus,
    /// Whether reading `status` fails with an RPC error.
    pub status_read_fails: bool,
    /// Whether reading `status` fails with a transient transport error (HTTP 502).
    pub status_transient_error: bool,
}

impl Default for MockGameState {
    fn default() -> Self {
        Self {
            status: GameStatus::InProgress,
            zk_prover: Address::ZERO,
            tee_prover: Address::ZERO,
            game_type: 1,
            game_info: GameInfo {
                root_claim: B256::ZERO,
                l2_block_number: 0,
                parent_address: Address::ZERO,
            },
            starting_block_number: 0,
            l1_head: B256::ZERO,
            intermediate_output_roots: vec![],
            countered_index: 0,
            game_over: false,
            resolved_at: 0,
            bond_recipient: Address::ZERO,
            bond_unlocked: false,
            bond_claimed: false,
            delayed_weth: Address::ZERO,
            anchor_state_registry: Address::ZERO,
            is_finalized: true,
            blacklisted: false,
            retired: false,
            respected: true,
            paused: false,
            anchor_root: AnchorRoot { root: B256::ZERO, l2_block_number: 0 },
            resolve_revert: None,
            resolve_status: GameStatus::ChallengerWins,
            status_read_fails: false,
            status_transient_error: false,
        }
    }
}

/// Mock dispute game factory with configurable per-index game data.
///
/// The game list lives behind a `Mutex` so multi-step tests can extend it
/// after the scanner has been constructed (e.g. simulating new games being
/// added between scan ticks).
#[derive(Debug)]
pub struct MockDisputeGameFactory {
    /// Ordered list of games in the factory.
    pub games: Mutex<Vec<GameAtIndex>>,
    /// Games keyed by `(game_type, root_claim, extra_data)` for UUID lookups.
    pub uuid_games: Mutex<HashMap<(u32, B256, Bytes), Address>>,
    /// Optional per-game-type implementation overrides for `game_impls`.
    pub game_impls: Mutex<HashMap<u32, Address>>,
    /// Number of times `game_at_index` yields to the runtime before answering, per index, so
    /// tests can make concurrent lookups complete out of index order.
    pub index_yields: Mutex<HashMap<u64, usize>>,
    /// Number of `game_at_index` calls, used by tests that bound factory reads.
    pub game_at_index_reads: Mutex<usize>,
    /// Number of `games` UUID lookups, used by tests that assert factory lookups.
    pub games_reads: Mutex<usize>,
    /// Whether `games` should return a transient transport error (HTTP 502).
    pub fail_games_transient: Mutex<bool>,
    /// Optional gate notified and awaited indefinitely on `game_count`, for cancellation tests.
    pub block_game_count: Mutex<Option<Arc<Notify>>>,
}

impl MockDisputeGameFactory {
    /// Creates a new mock from an initial set of games.
    pub fn new(games: Vec<GameAtIndex>) -> Self {
        Self {
            games: Mutex::new(games),
            uuid_games: Mutex::new(HashMap::new()),
            game_impls: Mutex::new(HashMap::new()),
            index_yields: Mutex::new(HashMap::new()),
            game_at_index_reads: Mutex::new(0),
            games_reads: Mutex::new(0),
            fail_games_transient: Mutex::new(false),
            block_game_count: Mutex::new(None),
        }
    }

    /// Returns how many times `game_at_index` was called.
    pub fn game_at_index_read_count(&self) -> usize {
        *self.game_at_index_reads.lock().unwrap()
    }

    /// Returns how many times `games` was called.
    pub fn games_read_count(&self) -> usize {
        *self.games_reads.lock().unwrap()
    }

    /// Sets whether `games` should return a transient transport error.
    pub fn set_fail_games_transient(&self, fail: bool) {
        *self.fail_games_transient.lock().unwrap() = fail;
    }

    /// Appends a single game to the factory.
    pub fn push(&self, game: GameAtIndex) {
        self.games.lock().unwrap().push(game);
    }

    /// Inserts a UUID-addressable game.
    pub fn insert_uuid_game(
        &self,
        game_type: u32,
        root_claim: B256,
        extra_data: Bytes,
        proxy: Address,
    ) {
        self.uuid_games.lock().unwrap().insert((game_type, root_claim, extra_data), proxy);
    }

    /// Overrides the implementation address returned by `game_impls` for `game_type`.
    pub fn set_game_impl(&self, game_type: u32, implementation: Address) {
        self.game_impls.lock().unwrap().insert(game_type, implementation);
    }
}

#[async_trait]
impl DisputeGameFactoryClient for MockDisputeGameFactory {
    async fn game_count(&self) -> Result<u64, ContractError> {
        let block = self.block_game_count.lock().unwrap().clone();
        if let Some(entered) = block {
            entered.notify_one();
            return std::future::pending().await;
        }
        Ok(self.games.lock().unwrap().len() as u64)
    }

    async fn game_at_index(&self, index: u64) -> Result<GameAtIndex, ContractError> {
        let yields = self.index_yields.lock().unwrap().get(&index).copied().unwrap_or_default();
        for _ in 0..yields {
            tokio::task::yield_now().await;
        }
        *self.game_at_index_reads.lock().unwrap() += 1;
        self.games
            .lock()
            .unwrap()
            .get(index as usize)
            .copied()
            .ok_or_else(|| ContractError::Validation(format!("index {index} out of bounds")))
    }

    async fn init_bonds(&self, _game_type: u32) -> Result<U256, ContractError> {
        Ok(U256::ZERO)
    }

    async fn game_impls(&self, game_type: u32) -> Result<Address, ContractError> {
        Ok(self
            .game_impls
            .lock()
            .unwrap()
            .get(&game_type)
            .copied()
            .unwrap_or_else(|| Address::repeat_byte(0x11)))
    }

    async fn games(
        &self,
        game_type: u32,
        root_claim: B256,
        extra_data: Bytes,
    ) -> Result<Address, ContractError> {
        *self.games_reads.lock().unwrap() += 1;
        if *self.fail_games_transient.lock().unwrap() {
            return Err(ContractError::call(
                "games lookup failed",
                alloy_contract::Error::TransportError(
                    alloy_transport::TransportErrorKind::http_error(502, "Bad Gateway".into()),
                ),
            ));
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

/// Mock anchor-state registry with a mutable anchor snapshot.
#[derive(Debug)]
pub struct MockAnchorStateRegistry {
    /// Current anchor snapshot returned by the mock.
    pub snapshot: Mutex<AnchorSnapshot>,
    /// Whether `anchor_snapshot` should return a simulated error.
    pub fail_snapshot: Mutex<bool>,
    /// Number of `anchor_snapshot` calls observed by the mock.
    pub snapshot_reads: Mutex<usize>,
}

impl MockAnchorStateRegistry {
    /// Creates a new mock with the given anchor game.
    pub const fn new(anchor_game: Address) -> Self {
        Self {
            snapshot: Mutex::new(AnchorSnapshot {
                anchor_root: AnchorRoot { root: B256::ZERO, l2_block_number: 0 },
                anchor_game,
            }),
            fail_snapshot: Mutex::new(false),
            snapshot_reads: Mutex::new(0),
        }
    }

    /// Updates the current anchor game.
    pub fn set_anchor_game(&self, anchor_game: Address) {
        self.snapshot.lock().unwrap().anchor_game = anchor_game;
    }

    /// Sets whether `anchor_snapshot` should return a simulated error.
    pub fn set_fail_snapshot(&self, fail_snapshot: bool) {
        *self.fail_snapshot.lock().unwrap() = fail_snapshot;
    }
}

#[async_trait]
impl AnchorStateRegistryClient for MockAnchorStateRegistry {
    async fn anchor_snapshot(&self) -> Result<AnchorSnapshot, ContractError> {
        *self.snapshot_reads.lock().unwrap() += 1;
        if *self.fail_snapshot.lock().unwrap() {
            return Err(ContractError::Validation("simulated anchor snapshot error".to_owned()));
        }
        Ok(*self.snapshot.lock().unwrap())
    }
}

/// Helper to create a mock anchor-state registry behind an [`Arc`].
pub fn mock_anchor_registry(anchor_game: Address) -> Arc<dyn AnchorStateRegistryClient> {
    Arc::new(MockAnchorStateRegistry::new(anchor_game))
}

/// Mock aggregate verifier with configurable per-address game state.
///
/// Uses interior mutability (`Mutex`) so that multi-step driver tests can
/// update game state between steps to simulate on-chain effects (e.g.
/// setting `status = 1` after a successful challenge transaction).
#[derive(Debug)]
pub struct MockAggregateVerifier {
    /// Per-address game state lookup, wrapped in a `Mutex` for interior
    /// mutability in multi-step tests.
    pub games: Mutex<HashMap<Address, MockGameState>>,
    /// Addresses passed to `game_info`, used by tests that assert cached reads.
    pub game_info_reads: Mutex<Vec<Address>>,
    /// Addresses passed to `parent_address`, used by tests that assert read counts.
    pub parent_address_reads: Mutex<Vec<Address>>,
    /// Addresses passed to `resolved_at` and `game_over`, used by tests that assert reads.
    pub resolution_reads: Mutex<Vec<Address>>,
    /// Addresses passed to `status`, used by tests that assert cached reads.
    pub status_reads: Mutex<Vec<Address>>,
    /// Addresses passed to `delayed_weth`, used by tests that assert cached reads.
    pub delayed_weth_reads: Mutex<Vec<Address>>,
    /// Addresses passed to `simulate_resolve`, used by tests that assert simulations.
    pub resolve_simulations: Mutex<Vec<Address>>,
    /// Addresses passed to the interval reads, used by tests that assert read counts.
    pub intermediate_block_interval_reads: Mutex<Vec<Address>>,
    /// `(block_interval, intermediate_block_interval)` returned for starting blocks
    /// below `fast_activation_block`.
    pub intervals: (u64, u64),
    /// First starting block that resolves to `fast_intervals`.
    pub fast_activation_block: u64,
    /// `(block_interval, intermediate_block_interval)` returned at or after
    /// `fast_activation_block`.
    pub fast_intervals: (u64, u64),
    /// Addresses for which `read_intervals_for_starting_block` returns a simulated error.
    pub failing_interval_addresses: Mutex<Vec<Address>>,
    /// Optional token cancelled the first time [`AggregateVerifierClient::status`] is called.
    pub on_status_cancel: Mutex<Option<CancellationToken>>,
}

impl MockAggregateVerifier {
    /// Creates a new mock verifier from a pre-built game state map.
    pub const fn new(games: HashMap<Address, MockGameState>) -> Self {
        Self {
            games: Mutex::new(games),
            game_info_reads: Mutex::new(Vec::new()),
            parent_address_reads: Mutex::new(Vec::new()),
            resolution_reads: Mutex::new(Vec::new()),
            status_reads: Mutex::new(Vec::new()),
            delayed_weth_reads: Mutex::new(Vec::new()),
            resolve_simulations: Mutex::new(Vec::new()),
            intermediate_block_interval_reads: Mutex::new(Vec::new()),
            intervals: (10, 5),
            fast_activation_block: u64::MAX,
            fast_intervals: (10, 5),
            failing_interval_addresses: Mutex::new(Vec::new()),
            on_status_cancel: Mutex::new(None),
        }
    }

    /// Sets the interval pair returned for every starting block before the speedup.
    #[must_use]
    pub const fn with_intervals(
        mut self,
        block_interval: u64,
        intermediate_block_interval: u64,
    ) -> Self {
        self.intervals = (block_interval, intermediate_block_interval);
        self
    }

    /// Makes the verifier switch to `(block_interval, intermediate_block_interval)` for
    /// games whose range starts at or after `activation_block`, as the Denim-aware
    /// `AggregateVerifier` does.
    #[must_use]
    pub const fn with_fast_intervals(
        mut self,
        activation_block: u64,
        block_interval: u64,
        intermediate_block_interval: u64,
    ) -> Self {
        self.fast_activation_block = activation_block;
        self.fast_intervals = (block_interval, intermediate_block_interval);
        self
    }

    /// Updates the state for a specific game address.
    ///
    /// Multi-step driver tests call this between steps to simulate on-chain
    /// state changes (e.g. marking a game as resolved after proof submission).
    pub fn update_game(&self, address: Address, state: MockGameState) {
        self.games.lock().unwrap().insert(address, state);
    }

    /// Configures `read_intervals_for_starting_block` to fail for `verifier_address`.
    pub fn fail_intervals_for(&self, verifier_address: Address) {
        self.failing_interval_addresses.lock().unwrap().push(verifier_address);
    }

    /// Returns how many times `game_info` was read for a game.
    pub fn game_info_read_count(&self, game_address: Address) -> usize {
        self.game_info_reads
            .lock()
            .unwrap()
            .iter()
            .filter(|&&read_address| read_address == game_address)
            .count()
    }

    /// Returns how many times `status` was read for a game.
    pub fn status_read_count(&self, game_address: Address) -> usize {
        self.status_reads
            .lock()
            .unwrap()
            .iter()
            .filter(|&&read_address| read_address == game_address)
            .count()
    }

    /// Returns how many times interval resolution was read on the verifier.
    pub fn interval_read_count(&self) -> usize {
        self.intermediate_block_interval_reads.lock().unwrap().len()
    }

    fn get<T>(
        &self,
        game_address: Address,
        f: impl FnOnce(&MockGameState) -> T,
    ) -> Result<T, ContractError> {
        self.games
            .lock()
            .unwrap()
            .get(&game_address)
            .map(f)
            .ok_or_else(|| ContractError::Validation(format!("unknown game {game_address}")))
    }
}

#[async_trait]
impl AggregateVerifierClient for MockAggregateVerifier {
    async fn game_info(&self, game_address: Address) -> Result<GameInfo, ContractError> {
        self.game_info_reads.lock().unwrap().push(game_address);
        self.get(game_address, |s| s.game_info)
    }

    async fn parent_address(&self, game_address: Address) -> Result<Address, ContractError> {
        self.parent_address_reads.lock().unwrap().push(game_address);
        self.get(game_address, |s| s.game_info.parent_address)
    }

    async fn game_type(&self, game_address: Address) -> Result<u32, ContractError> {
        self.get(game_address, |s| s.game_type)
    }

    async fn status(&self, game_address: Address) -> Result<GameStatus, ContractError> {
        self.status_reads.lock().unwrap().push(game_address);
        let cancel = self.on_status_cancel.lock().unwrap().take();
        if let Some(cancel) = cancel {
            cancel.cancel();
        }
        if self.get(game_address, |s| s.status_transient_error)? {
            return Err(ContractError::call(
                "status read failed",
                alloy_contract::Error::TransportError(
                    alloy_transport::TransportErrorKind::http_error(502, "Bad Gateway".into()),
                ),
            ));
        }
        if self.get(game_address, |s| s.status_read_fails)? {
            return Err(ContractError::Validation(format!(
                "status read failed for {game_address}"
            )));
        }
        self.get(game_address, |s| s.status)
    }

    async fn zk_prover(&self, game_address: Address) -> Result<Address, ContractError> {
        self.get(game_address, |s| s.zk_prover)
    }

    async fn tee_prover(&self, game_address: Address) -> Result<Address, ContractError> {
        self.get(game_address, |s| s.tee_prover)
    }

    async fn starting_block_number(&self, game_address: Address) -> Result<u64, ContractError> {
        self.get(game_address, |s| s.starting_block_number)
    }

    async fn l1_head(&self, game_address: Address) -> Result<B256, ContractError> {
        self.get(game_address, |s| s.l1_head)
    }

    async fn read_block_interval(&self, _impl_address: Address) -> Result<u64, ContractError> {
        Ok(self.intervals.0)
    }

    async fn read_intermediate_block_interval(
        &self,
        impl_address: Address,
    ) -> Result<u64, ContractError> {
        self.intermediate_block_interval_reads.lock().unwrap().push(impl_address);
        Ok(self.intervals.1)
    }

    async fn read_intervals_for_starting_block(
        &self,
        verifier_address: Address,
        starting_block: u64,
    ) -> Result<(u64, u64), ContractError> {
        self.intermediate_block_interval_reads.lock().unwrap().push(verifier_address);
        if self.failing_interval_addresses.lock().unwrap().contains(&verifier_address) {
            return Err(ContractError::Validation(format!(
                "simulated interval read failure for {verifier_address}"
            )));
        }
        if starting_block < self.fast_activation_block {
            Ok(self.intervals)
        } else {
            Ok(self.fast_intervals)
        }
    }

    async fn intermediate_output_roots(
        &self,
        game_address: Address,
    ) -> Result<Vec<B256>, ContractError> {
        self.get(game_address, |s| s.intermediate_output_roots.clone())
    }

    async fn intermediate_output_root(
        &self,
        game_address: Address,
        index: u64,
    ) -> Result<B256, ContractError> {
        self.get(game_address, |s| {
            let idx = index as usize;
            s.intermediate_output_roots
                .get(idx)
                .copied()
                .expect("intermediate_output_root: index out of bounds")
        })
    }

    async fn countered_index(&self, game_address: Address) -> Result<u64, ContractError> {
        self.get(game_address, |s| s.countered_index)
    }

    async fn game_over(&self, game_address: Address) -> Result<bool, ContractError> {
        self.resolution_reads.lock().unwrap().push(game_address);
        self.get(game_address, |s| s.game_over)
    }

    async fn resolved_at(&self, game_address: Address) -> Result<u64, ContractError> {
        self.resolution_reads.lock().unwrap().push(game_address);
        self.get(game_address, |s| s.resolved_at)
    }

    async fn simulate_resolve(&self, game_address: Address) -> Result<GameStatus, ContractError> {
        self.resolve_simulations.lock().unwrap().push(game_address);
        let (revert, status) = self.get(game_address, |s| (s.resolve_revert, s.resolve_status))?;
        let Some(selector) = revert else {
            return Ok(status);
        };
        let data = format!(
            r#"{{"code":3,"message":"execution reverted","data":"{}"}}"#,
            Bytes::from(selector)
        );
        Err(ContractError::call(
            "resolve simulation failed",
            alloy_contract::Error::TransportError(alloy_transport::TransportError::ErrorResp(
                serde_json::from_str(&data).expect("revert payload must parse"),
            )),
        ))
    }

    async fn bond_recipient(&self, game_address: Address) -> Result<Address, ContractError> {
        self.get(game_address, |s| s.bond_recipient)
    }

    async fn bond_unlocked(&self, game_address: Address) -> Result<bool, ContractError> {
        self.get(game_address, |s| s.bond_unlocked)
    }

    async fn bond_claimed(&self, game_address: Address) -> Result<bool, ContractError> {
        self.get(game_address, |s| s.bond_claimed)
    }

    async fn expected_resolution(&self, game_address: Address) -> Result<u64, ContractError> {
        self.get(game_address, |_| u64::MAX)
    }

    async fn proof_count(&self, game_address: Address) -> Result<u8, ContractError> {
        self.get(game_address, |_| 0)
    }

    async fn created_at(&self, game_address: Address) -> Result<u64, ContractError> {
        self.get(game_address, |_| 0)
    }

    async fn delayed_weth(&self, game_address: Address) -> Result<Address, ContractError> {
        self.delayed_weth_reads.lock().unwrap().push(game_address);
        self.get(game_address, |s| s.delayed_weth)
    }

    async fn anchor_state_registry(&self, game_address: Address) -> Result<Address, ContractError> {
        self.get(game_address, |s| s.anchor_state_registry)
    }

    async fn is_game_finalized(
        &self,
        asr_address: Address,
        game_address: Address,
    ) -> Result<bool, ContractError> {
        let games = self.games.lock().unwrap();
        let state = games.get(&game_address).ok_or_else(|| {
            ContractError::Validation(format!("mock: no state for game {game_address}"))
        })?;
        if state.anchor_state_registry != asr_address {
            return Err(ContractError::Validation(format!(
                "mock: game {game_address} has ASR {} but caller passed {asr_address}",
                state.anchor_state_registry
            )));
        }
        Ok(state.is_finalized)
    }

    async fn anchor_preflight(
        &self,
        asr_address: Address,
        game_address: Address,
    ) -> Result<AnchorPreflight, ContractError> {
        let games = self.games.lock().unwrap();
        let state = games.get(&game_address).ok_or_else(|| {
            ContractError::Validation(format!("mock: no state for game {game_address}"))
        })?;
        if state.anchor_state_registry != asr_address {
            return Err(ContractError::Validation(format!(
                "mock: game {game_address} has ASR {} but caller passed {asr_address}",
                state.anchor_state_registry
            )));
        }
        Ok(AnchorPreflight {
            blacklisted: state.blacklisted,
            retired: state.retired,
            respected: state.respected,
            paused: state.paused,
            anchor_root: state.anchor_root,
        })
    }
}

/// Helper to create an address from a `u64` index.
pub fn addr(index: u64) -> Address {
    let mut bytes = [0u8; 20];
    bytes[12..20].copy_from_slice(&index.to_be_bytes());
    Address::from(bytes)
}

/// Helper to build a factory game entry.
pub fn factory_game(index: u64, game_type: u32) -> GameAtIndex {
    GameAtIndex { game_type, timestamp: 1_000_000 + index, proxy: addr(index) }
}

/// Default TEE prover address used by [`mock_state`].
///
/// Every game in the multiproof system is initialized with at least one
/// prover, so the default mock state uses a non-zero TEE prover to match
/// the production invariant.
pub const DEFAULT_TEE_PROVER: Address = Address::new([0xEE; 20]);

/// Default L1 head hash used by [`mock_state`].
pub const DEFAULT_L1_HEAD: B256 = B256::repeat_byte(0xAA);

/// Helper to build mock game state for the verifier.
///
/// Uses [`DEFAULT_TEE_PROVER`] as the TEE prover address. Use
/// [`mock_state_with_tee`] to override.
pub fn mock_state(status: GameStatus, zk_prover: Address, block_number: u64) -> MockGameState {
    mock_state_with_tee(status, zk_prover, DEFAULT_TEE_PROVER, block_number)
}

/// Helper to build mock game state with an explicit TEE prover address.
pub fn mock_state_with_tee(
    status: GameStatus,
    zk_prover: Address,
    tee_prover: Address,
    block_number: u64,
) -> MockGameState {
    MockGameState {
        status,
        zk_prover,
        tee_prover,
        game_info: GameInfo {
            root_claim: B256::repeat_byte(block_number as u8),
            l2_block_number: block_number,
            parent_address: Address::ZERO,
        },
        starting_block_number: block_number.saturating_sub(10),
        l1_head: DEFAULT_L1_HEAD,
        ..Default::default()
    }
}

/// Mock L2 provider with configurable block headers and storage proofs.
///
/// Returns pre-configured headers by block number and account proofs by
/// block hash. Block numbers in `error_blocks` will return a
/// [`RpcError::BlockNotFound`] to simulate missing blocks.
#[derive(Debug, Default)]
pub struct MockL2Provider {
    /// Headers keyed by block number.
    pub headers: Mutex<HashMap<u64, RpcHeader>>,
    /// Account proofs keyed by block hash.
    pub proofs: Mutex<HashMap<B256, EIP1186AccountProofResponse>>,
    /// Block numbers that should return an error (simulating missing blocks).
    pub error_blocks: Vec<u64>,
    /// Delay applied before returning a header.
    pub header_delay: Option<Duration>,
    /// Block number served for [`BlockNumberOrTag::Finalized`] header requests.
    pub finalized_block_number: Mutex<Option<u64>>,
    /// Blocks passed to `header_by_number`, in call order.
    pub header_requests: Mutex<Vec<BlockNumberOrTag>>,
    /// Block hashes passed to `get_proof`, in call order.
    pub proof_requests: Mutex<Vec<B256>>,
}

impl MockL2Provider {
    /// Inserts a block header and corresponding account proof.
    ///
    /// The consensus header is wrapped in an RPC header with the hash computed
    /// from [`ConsensusHeader::hash_slow`].
    pub fn insert_block(
        &self,
        block_number: u64,
        consensus_header: ConsensusHeader,
        account_result: EIP1186AccountProofResponse,
    ) {
        let block_hash = consensus_header.hash_slow();
        let rpc_header =
            RpcHeader { hash: block_hash, inner: consensus_header, ..Default::default() };
        self.headers.lock().unwrap().insert(block_number, rpc_header);
        self.proofs.lock().unwrap().insert(block_hash, account_result);
    }

    /// Updates the block number served for [`BlockNumberOrTag::Finalized`] requests.
    pub fn set_finalized_block(&self, block_number: Option<u64>) {
        *self.finalized_block_number.lock().unwrap() = block_number;
    }

    /// Returns how many times `header_by_number` was called.
    pub fn header_request_count(&self) -> usize {
        self.header_requests.lock().unwrap().len()
    }

    /// Returns how many times `get_proof` was called.
    pub fn proof_request_count(&self) -> usize {
        self.proof_requests.lock().unwrap().len()
    }
}

#[async_trait]
impl L2Provider for MockL2Provider {
    async fn get_proof(
        &self,
        _address: Address,
        block_hash: B256,
    ) -> RpcResult<EIP1186AccountProofResponse> {
        self.proof_requests.lock().unwrap().push(block_hash);
        self.proofs
            .lock()
            .unwrap()
            .get(&block_hash)
            .cloned()
            .ok_or_else(|| RpcError::ProofNotFound(format!("no proof for hash {block_hash}")))
    }

    async fn header_by_number(&self, block: BlockNumberOrTag) -> RpcResult<BaseHeader> {
        self.header_requests.lock().unwrap().push(block);
        let block_number = match block {
            BlockNumberOrTag::Number(number) => number,
            BlockNumberOrTag::Finalized => {
                self.finalized_block_number.lock().unwrap().ok_or_else(|| {
                    RpcError::HeaderNotFound("no finalized block configured".into())
                })?
            }
            other => panic!("MockL2Provider::header_by_number does not support tag {other:?}"),
        };
        if let Some(delay) = self.header_delay {
            tokio::time::sleep(delay).await;
        }
        if self.error_blocks.contains(&block_number) {
            return Err(RpcError::BlockNotFound(format!("block {block_number} not available")));
        }
        self.headers
            .lock()
            .unwrap()
            .get(&block_number)
            .cloned()
            .map(Into::into)
            .ok_or_else(|| RpcError::HeaderNotFound(format!("no header for block {block_number}")))
    }
}

/// Mock prover-service requester for testing ZK proof flows in the driver.
#[derive(Debug, Default)]
pub struct MockZkProofProvider {
    /// Mutable proof state returned by [`get_proof`](ProofRequesterProvider::get_proof).
    pub state: Mutex<MockZkProofState>,
}

/// Mutable state for [`MockZkProofProvider`].
#[derive(Debug, Clone)]
pub struct MockZkProofState {
    /// Proof status returned by [`get_proof`](ProofRequesterProvider::get_proof).
    pub proof_status: ProofStatus,
    /// Proof bytes returned when status is [`ProofStatus::Succeeded`].
    pub proof: Vec<u8>,
    /// Replacement proof bytes switched in after a successful `delete_proof_request`.
    pub proof_after_delete: Option<Vec<u8>>,
    /// Optional full prover-service result returned when status is [`ProofStatus::Succeeded`].
    pub result: Option<ApiProofResult>,
    /// When `true`, [`get_proof`](ProofRequesterProvider::get_proof) returns `None` for
    /// `result` even when `proof_status` is [`ProofStatus::Succeeded`]. Used to simulate
    /// the "succeeded without result" malformed-response path.
    pub omit_result_on_success: bool,
    /// Error message returned when status is `Failed`.
    pub error_message: Option<String>,
    /// Generation returned by `get_proof`.
    pub generation: Option<u64>,
    /// Every [`ProveBlockRangeRequest`] received by `prove_block_range`, in call order.
    pub prove_block_range_log: Vec<ProveBlockRangeRequest>,
    /// JSON-RPC error codes returned by successive `prove_block_range` calls, in order.
    /// Calls succeed once the queue is empty.
    pub prove_error_codes: VecDeque<i32>,
    /// Session id of every `delete_proof_request` call, in call order.
    pub delete_log: Vec<String>,
    /// Full [`DeleteProofRequest`] received by each `delete_proof_request` call, in call order.
    pub delete_requests: Vec<DeleteProofRequest>,
    /// JSON-RPC error codes returned by successive `delete_proof_request` calls, in order.
    /// Calls succeed once the queue is empty.
    pub delete_error_codes: VecDeque<i32>,
    /// Scripted `get_proof` outcomes per session id, consumed in order. `Ok` overrides
    /// [`proof_status`](Self::proof_status) for one call, and `Err` returns that JSON-RPC
    /// error code. Calls fall back to `proof_status` once a session's queue is empty.
    pub get_proof_results: HashMap<String, VecDeque<Result<ProofStatus, i32>>>,
    /// Requester identity stored with each session id by its first accepted
    /// `prove_block_range` call: the SNARK `prover_address` or the TEE `proposer`.
    ///
    /// Like the prover service, a later request that reuses a session id with a
    /// different identity is refused with
    /// [`ProverServiceClientError::ERROR_FAILED_PRECONDITION`].
    pub session_requesters: HashMap<String, Address>,
    /// Optional token cancelled the first time `prove_block_range` is called.
    pub on_prove_cancel: Option<CancellationToken>,
    /// Optional token cancelled the first time `get_proof` is called.
    pub on_get_proof_cancel: Option<CancellationToken>,
    /// Optional gate notified and awaited indefinitely on `get_proof`, for cancellation tests.
    pub block_get_proof: Option<Arc<Notify>>,
    /// Optional gate notified and awaited indefinitely on `prove_block_range`, for cancellation
    /// tests.
    pub block_prove_block_range: Option<Arc<Notify>>,
    /// Optional gate notified and awaited indefinitely on `delete_proof_request`, for cancellation
    /// tests.
    pub block_delete_proof: Option<Arc<Notify>>,
}

impl MockZkProofState {
    /// Builds the JSON-RPC call error the prover-service client reports for `code`.
    ///
    /// [`ProverServiceClientError::ERROR_NOT_FOUND`] carries the prover service's
    /// missing-session message, so the client classifies it as not found.
    pub fn rpc_error(code: i32) -> ProverServiceClientError {
        let message = if code == ProverServiceClientError::ERROR_NOT_FOUND {
            PROOF_REQUEST_NOT_FOUND_MESSAGE
        } else {
            "mock prover error"
        };
        JsonRpcClientError::Call(ErrorObjectOwned::owned(code, message, None::<()>)).into()
    }

    /// Records the requester identity of `request` under its session id, or returns the
    /// prover service's id-collision error if the session id is stored with another one.
    ///
    /// Compressed requests carry no requester identity and are not checked.
    pub fn check_session_requester(
        &mut self,
        request: &ProveBlockRangeRequest,
    ) -> Result<(), ProverServiceClientError> {
        let (requester, field) = match &request.proof.request {
            ProofRequestKind::SnarkPlonk(request) => (request.prover_address, "prover_address"),
            ProofRequestKind::Tee(request) => (request.proof.proposer, "request_payload"),
            ProofRequestKind::Compressed(_) => return Ok(()),
        };
        let session_id = &request.proof.session_id;
        match self.session_requesters.get(session_id) {
            Some(stored) if *stored != requester => {
                Err(JsonRpcClientError::Call(ErrorObjectOwned::owned(
                    ProverServiceClientError::ERROR_FAILED_PRECONDITION,
                    ProofRequestIdCollisionMessage::for_field(session_id, field),
                    None::<()>,
                ))
                .into())
            }
            Some(_) => Ok(()),
            None => {
                self.session_requesters.insert(session_id.clone(), requester);
                Ok(())
            }
        }
    }
}

impl Default for MockZkProofState {
    fn default() -> Self {
        Self {
            proof_status: ProofStatus::Queued,
            proof: Vec::new(),
            proof_after_delete: None,
            result: None,
            omit_result_on_success: false,
            error_message: None,
            generation: None,
            prove_block_range_log: Vec::new(),
            prove_error_codes: VecDeque::new(),
            delete_log: Vec::new(),
            delete_requests: Vec::new(),
            delete_error_codes: VecDeque::new(),
            get_proof_results: HashMap::new(),
            session_requesters: HashMap::new(),
            on_prove_cancel: None,
            on_get_proof_cancel: None,
            block_get_proof: None,
            block_prove_block_range: None,
            block_delete_proof: None,
        }
    }
}

#[async_trait]
impl ProofRequesterProvider for MockZkProofProvider {
    async fn prove_block_range(
        &self,
        request: ProveBlockRangeRequest,
    ) -> Result<ProveBlockRangeResponse, ProverServiceClientError> {
        let block = self.state.lock().unwrap().block_prove_block_range.as_ref().map(Arc::clone);
        if let Some(entered) = block {
            entered.notify_one();
            return std::future::pending().await;
        }
        let session_id = request.proof.session_id.clone();
        let mut state = self.state.lock().unwrap();
        let requester_check = state.check_session_requester(&request);
        state.prove_block_range_log.push(request);
        if let Some(cancel) = state.on_prove_cancel.take() {
            cancel.cancel();
        }
        requester_check?;
        if let Some(code) = state.prove_error_codes.pop_front() {
            return Err(MockZkProofState::rpc_error(code));
        }
        Ok(ProveBlockRangeResponse { session_id })
    }

    async fn get_proof(
        &self,
        request: GetProofRequest,
    ) -> Result<GetProofResponse, ProverServiceClientError> {
        let block = self.state.lock().unwrap().block_get_proof.clone();
        if let Some(entered) = block {
            entered.notify_one();
            return std::future::pending().await;
        }
        let mut state = self.state.lock().unwrap();
        if let Some(cancel) = state.on_get_proof_cancel.take() {
            cancel.cancel();
        }
        let scripted =
            state.get_proof_results.get_mut(&request.session_id).and_then(VecDeque::pop_front);
        let mut state = state.clone();
        match scripted {
            Some(Ok(status)) => state.proof_status = status,
            Some(Err(code)) => return Err(MockZkProofState::rpc_error(code)),
            None => {}
        }
        let result = if state.proof_status == ProofStatus::Succeeded {
            if state.omit_result_on_success {
                None
            } else {
                state.result.or_else(|| {
                    Some(ApiProofResult::SnarkPlonk(SnarkPlonkProofResult {
                        proof: ZkProofResult {
                            zk_vm: ZkVm::Sp1,
                            proof: state.proof.into(),
                            execution_stats: None,
                        },
                    }))
                })
            }
        } else {
            None
        };
        Ok(GetProofResponse {
            status: state.proof_status,
            error_message: state.error_message,
            result,
            generation: state.generation,
        })
    }

    async fn delete_proof_request(
        &self,
        request: DeleteProofRequest,
    ) -> Result<(), ProverServiceClientError> {
        let block = self.state.lock().unwrap().block_delete_proof.as_ref().map(Arc::clone);
        if let Some(entered) = block {
            entered.notify_one();
            return std::future::pending().await;
        }
        let mut state = self.state.lock().unwrap();
        state.delete_log.push(request.session_id.clone());
        state.delete_requests.push(request);
        if let Some(code) = state.delete_error_codes.pop_front() {
            return Err(MockZkProofState::rpc_error(code));
        }
        if let Some(proof) = state.proof_after_delete.take() {
            state.proof = proof;
            state.omit_result_on_success = false;
        }
        Ok(())
    }

    async fn delete_proofs_by_tee_signer(
        &self,
        _request: base_prover_service_protocol::DeleteProofsByTeeSignerRequest,
    ) -> Result<u64, ProverServiceClientError> {
        unimplemented!("tests do not delete proofs by tee signer")
    }

    async fn delete_stale_tee_proofs(
        &self,
        _request: base_prover_service_protocol::DeleteStaleTeeProofsRequest,
    ) -> Result<u64, ProverServiceClientError> {
        unimplemented!("tests do not delete stale tee proofs")
    }

    async fn list_proofs(
        &self,
        _request: base_prover_service_protocol::ListProofsRequest,
    ) -> Result<base_prover_service_protocol::ListProofsResponse, ProverServiceClientError> {
        unimplemented!("tests do not list proofs")
    }
}

/// Mock L1 provider for testing the driver.
#[derive(Debug)]
pub struct MockL1 {
    /// Headers returned by [`L1Provider::header_by_hash`].
    pub headers_by_hash: HashMap<B256, RpcHeader>,
    /// Error returned by [`L1Provider::header_by_hash`], when configured.
    pub header_error: Option<String>,
    /// Hashes requested through [`L1Provider::header_by_hash`].
    pub header_by_hash_requests: Mutex<Vec<B256>>,
    /// Optional gate notified and awaited indefinitely on `header_by_hash`, for cancellation tests.
    pub block_header_by_hash: Option<Arc<Notify>>,
}

impl MockL1 {
    /// Creates a mock that returns a header with `number` for `hash`.
    pub fn success(hash: B256, number: u64) -> Self {
        Self {
            headers_by_hash: HashMap::from([(
                hash,
                RpcHeader {
                    hash,
                    inner: ConsensusHeader { number, ..Default::default() },
                    ..Default::default()
                },
            )]),
            header_error: None,
            header_by_hash_requests: Mutex::new(Vec::new()),
            block_header_by_hash: None,
        }
    }

    /// Creates a mock that returns a single error.
    pub fn failure(msg: &str) -> Self {
        Self {
            headers_by_hash: HashMap::new(),
            header_error: Some(msg.to_owned()),
            header_by_hash_requests: Mutex::new(Vec::new()),
            block_header_by_hash: None,
        }
    }
}

#[async_trait]
impl L1Provider for MockL1 {
    async fn header_by_number(&self, _: BlockNumberOrTag) -> RpcResult<RpcHeader> {
        unimplemented!("tests only use header_by_hash")
    }

    async fn header_by_hash(&self, hash: B256) -> RpcResult<RpcHeader> {
        self.header_by_hash_requests.lock().unwrap().push(hash);
        if let Some(entered) = &self.block_header_by_hash {
            entered.notify_one();
            return std::future::pending().await;
        }
        if let Some(error) = &self.header_error {
            return Err(RpcError::HeaderNotFound(error.clone()));
        }
        self.headers_by_hash
            .get(&hash)
            .cloned()
            .ok_or_else(|| RpcError::HeaderNotFound(format!("mock: no header for hash {hash}")))
    }

    async fn get_balance(&self, _: Address) -> RpcResult<U256> {
        unimplemented!("tests only use header_by_hash")
    }
}

/// Transaction manager whose successful sends resolve the game they target, as a `resolve()`
/// transaction does onchain.
///
/// Wraps the shared [`MockTxManager`], which scripts the send results and records the
/// candidates, because resolving a game needs this crate's [`MockAggregateVerifier`].
#[derive(Debug, Clone)]
pub struct ResolvingTxManager {
    /// Scripted transaction manager that answers every send.
    pub inner: MockTxManager,
    /// Verifier whose games resolve when a successful transaction is sent to them.
    pub verifier: Arc<MockAggregateVerifier>,
}

impl TxManager for ResolvingTxManager {
    async fn send(&self, candidate: TxCandidate) -> SendResponse {
        let target = candidate.to;
        let response = self.inner.send(candidate).await;
        if let (Some(target), Ok(receipt)) = (target, &response)
            && receipt.inner.status()
            && let Some(game) = self.verifier.games.lock().unwrap().get_mut(&target)
        {
            game.resolved_at = 1;
        }
        response
    }

    async fn send_async(&self, candidate: TxCandidate) -> SendHandle {
        self.inner.send_async(candidate).await
    }

    fn sender_address(&self) -> Address {
        self.inner.sender_address()
    }
}

/// Mock transaction manager that cancels a [`CancellationToken`] and returns
/// [`TxManagerError::ChannelClosed`] on every send, simulating shutdown closing the manager
/// mid-submission.
#[derive(Debug, Clone)]
pub struct CancellingTxManager {
    /// Cancellation token triggered inside [`TxManager::send`].
    pub cancel: CancellationToken,
    /// Number of [`TxManager::send`] calls observed.
    pub calls: Arc<Mutex<usize>>,
}

impl CancellingTxManager {
    /// Creates a new [`CancellingTxManager`] tied to `cancel`.
    pub fn new(cancel: CancellationToken) -> Self {
        Self { cancel, calls: Arc::new(Mutex::new(0)) }
    }

    /// Returns the number of [`TxManager::send`] calls observed.
    pub fn call_count(&self) -> usize {
        *self.calls.lock().unwrap()
    }
}

impl TxManager for CancellingTxManager {
    async fn send(&self, _candidate: TxCandidate) -> SendResponse {
        *self.calls.lock().unwrap() += 1;
        self.cancel.cancel();
        Err(TxManagerError::ChannelClosed)
    }

    async fn send_async(&self, _candidate: TxCandidate) -> SendHandle {
        let (_tx, rx) = oneshot::channel();
        SendHandle::new(rx)
    }

    fn sender_address(&self) -> Address {
        Address::ZERO
    }
}

/// Builds a consensus header and account proof response pair with a valid
/// Merkle proof. The returned header's `state_root` is the trie root that
/// the account proof verifies against.
pub fn build_test_header_and_account(
    block_number: u64,
    storage_hash: B256,
) -> (ConsensusHeader, EIP1186AccountProofResponse) {
    build_test_header_and_account_for_address(
        block_number,
        storage_hash,
        Predeploys::L2_TO_L1_MESSAGE_PASSER,
    )
}

/// Builds a consensus header and account proof response pair for `address`.
/// The returned header's `state_root` is the trie root that the account proof
/// verifies against.
pub fn build_test_header_and_account_for_address(
    block_number: u64,
    storage_hash: B256,
    address: Address,
) -> (ConsensusHeader, EIP1186AccountProofResponse) {
    let account = TrieAccount {
        nonce: 0,
        balance: U256::ZERO,
        storage_root: storage_hash,
        code_hash: B256::ZERO,
    };
    let mut encoded = Vec::with_capacity(account.length());
    account.encode(&mut encoded);

    let account_key = Nibbles::unpack(keccak256(address));
    let mut hb = HashBuilder::default().with_proof_retainer(ProofRetainer::new(vec![account_key]));
    hb.add_leaf(account_key, &encoded);
    let state_root = hb.root();
    let proof_nodes = hb.take_proof_nodes();
    let account_proof: Vec<Bytes> =
        proof_nodes.into_nodes_sorted().into_iter().map(|(_, v)| v).collect();

    let header = ConsensusHeader { number: block_number, state_root, ..Default::default() };
    let account_result = EIP1186AccountProofResponse {
        address,
        account_proof,
        balance: U256::ZERO,
        code_hash: B256::ZERO,
        nonce: 0,
        storage_hash,
        storage_proof: vec![],
    };
    (header, account_result)
}

/// One tracing event recorded by [`CaptureEvents`].
#[derive(Debug)]
pub struct CapturedEvent {
    /// Level the event was emitted at.
    pub level: Level,
    /// Fields of the event and its enclosing spans keyed by name, formatted with `Debug`.
    /// Event fields win over span fields of the same name. The message is under `message`.
    pub fields: HashMap<String, String>,
}

thread_local! {
    /// Events sink of the capture installed on this thread, if any.
    static CAPTURE_SINK: RefCell<Option<Arc<Mutex<Vec<CapturedEvent>>>>> =
        const { RefCell::new(None) };
}

/// Tracing layer that records events into the capture installed on the emitting
/// thread, for log assertions in tests.
///
/// It runs inside the process-wide default subscriber rather than a thread-local
/// one. Tracing caches each callsite's interest globally on first use, and while a
/// single thread-local subscriber is live it computes that interest from the
/// registering thread's own default. A test thread without a capture could then
/// hit a callsite first and disable it for every thread, so a concurrently
/// capturing test would lose its events or span fields. A global subscriber
/// enables every callsite on every thread.
#[derive(Debug)]
pub struct CaptureEvents;

impl CaptureEvents {
    /// Starts capturing the events emitted on the current thread until the guard
    /// drops, and returns the events it records.
    ///
    /// Events emitted on other threads are not captured, so async tests must run on
    /// a current-thread runtime, the `#[tokio::test]` default.
    ///
    /// Tries to install the global subscriber on first use. Captures work only when
    /// that subscriber is the process-wide default, so this panics if another
    /// global subscriber was set first, rather than returning a capture that would
    /// stay empty. Processes that set their own global subscriber and never call
    /// `install` are unaffected.
    pub fn install() -> (Arc<Mutex<Vec<CapturedEvent>>>, CaptureGuard) {
        static OWNS_GLOBAL_SUBSCRIBER: OnceLock<bool> = OnceLock::new();
        let owns_global_subscriber = *OWNS_GLOBAL_SUBSCRIBER.get_or_init(|| {
            tracing::subscriber::set_global_default(Registry::default().with(Self)).is_ok()
        });
        assert!(
            owns_global_subscriber,
            "CaptureEvents cannot capture events: another global tracing subscriber \
             was set before its own"
        );
        // A callsite registered by another thread while the global subscriber was
        // being set may have stored its interest after that rebuild; recompute it.
        tracing::callsite::rebuild_interest_cache();
        let events = Arc::new(Mutex::new(Vec::new()));
        let previous = CAPTURE_SINK.with(|sink| sink.replace(Some(Arc::clone(&events))));
        (events, CaptureGuard { previous })
    }
}

/// Stops the capture started by [`CaptureEvents::install`] when dropped, restoring
/// any capture it replaced on the same thread.
#[derive(Debug)]
pub struct CaptureGuard {
    previous: Option<Arc<Mutex<Vec<CapturedEvent>>>>,
}

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        CAPTURE_SINK.with(|sink| *sink.borrow_mut() = previous);
    }
}

impl Layer<Registry> for CaptureEvents {
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, context: Context<'_, Registry>) {
        let mut fields = HashMap::<String, String>::new();
        attrs.record(&mut |field: &Field, value: &dyn std::fmt::Debug| {
            fields.insert(field.name().to_owned(), format!("{value:?}"));
        });
        if let Some(span) = context.span(id) {
            span.extensions_mut().insert(fields);
        }
    }

    fn on_event(&self, event: &TracingEvent<'_>, context: Context<'_, Registry>) {
        let Some(events) = CAPTURE_SINK.with(|sink| sink.borrow().clone()) else {
            return;
        };
        let mut fields = HashMap::new();
        for span in context.event_scope(event).into_iter().flat_map(|scope| scope.from_root()) {
            if let Some(span_fields) = span.extensions().get::<HashMap<String, String>>() {
                fields.extend(span_fields.clone());
            }
        }
        event.record(&mut |field: &Field, value: &dyn std::fmt::Debug| {
            fields.insert(field.name().to_owned(), format!("{value:?}"));
        });
        events.lock().unwrap().push(CapturedEvent { level: *event.metadata().level(), fields });
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    #[tokio::test]
    #[should_panic(expected = "MockL2Provider::header_by_number does not support tag latest")]
    async fn test_mock_l2_provider_rejects_block_tags() {
        let provider = MockL2Provider::default();

        let _ = provider.header_by_number(BlockNumberOrTag::Latest).await;
    }
}
