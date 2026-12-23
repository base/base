//! `AggregateVerifier` contract bindings.
//!
//! Used to query individual dispute game instances (status, ZK/TEE prover
//! addresses, output roots), read configuration such as `BLOCK_INTERVAL`
//! and `INTERMEDIATE_BLOCK_INTERVAL` from the implementation contract, and
//! construct state-changing calls like `nullify` via
//! [`encode_nullify_calldata`] or `challenge` via
//! [`encode_challenge_calldata`].

use std::{
    collections::BTreeMap,
    sync::{PoisonError, RwLock},
};

use alloy_eips::BlockId;
use alloy_primitives::{Address, B256, Bytes, U256, hex};
use alloy_provider::{Provider, RootProvider};
use alloy_sol_types::{SolCall, SolError, SolInterface, sol};
use async_trait::async_trait;

use crate::{
    ContractError,
    anchor_state_registry::{AnchorPreflight, AnchorRoot, IAnchorStateRegistry},
    dispute_game_factory::DisputeGameFactoryClient,
};

/// Error context for a failed `anchor_preflight()` read through Multicall3.
const ANCHOR_PREFLIGHT_MULTICALL_FAILED: &str = "anchor_preflight multicall failed";

/// The first `AggregateVerifier` version that exposes `intervalsForStartingBlock`.
///
/// Compared as `(major, minor)`; the patch level is not part of the ABI contract.
const FORK_AWARE_INTERVALS_VERSION: (u64, u64) = (0, 3);

/// Maximum number of verifier addresses retained in [`AggregateVerifierContractClient`]'s
/// fork-awareness cache.
const MAX_FORK_AWARE_CACHE_ENTRIES: usize = 1024;

/// Returns whether an `AggregateVerifier` reporting `version` speaks the fork-aware
/// interval ABI.
///
/// The two ABIs are disjoint, not additive: 0.3.0 added `intervalsForStartingBlock` and
/// *removed* `BLOCK_INTERVAL()` / `INTERMEDIATE_BLOCK_INTERVAL()`, which it split into
/// `SLOW_*` and `FAST_*` pairs. Exactly one of the two call shapes is valid for any given
/// address, and the version is what decides which.
///
/// Anything that is not exactly three numeric components is treated as fork-aware. Every
/// deployed verifier reports `MAJOR.MINOR.PATCH`, so an unreadable one means these bindings
/// are behind the chain; failing on the new path produces a better error than quietly
/// calling getters that no longer exist. The patch component is required but not compared —
/// a string like `0.1.x` is malformed, not a 0.1 release, and must not buy its way onto the
/// legacy path by having two parseable components in front.
fn supports_fork_aware_intervals(version: &str) -> bool {
    let core = version.split(['-', '+']).next().unwrap_or_default();
    let mut parts = core.split('.');
    let (Some(major), Some(minor), Some(patch), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return true;
    };
    let (Ok(major), Ok(minor), Ok(_)) =
        (major.trim().parse::<u64>(), minor.trim().parse::<u64>(), patch.trim().parse::<u64>())
    else {
        return true;
    };
    (major, minor) >= FORK_AWARE_INTERVALS_VERSION
}

/// Resolves the `(block_interval, intermediate_block_interval)` pair that applies to a
/// game of `game_type` whose range starts at `starting_block`.
///
/// Denim switches the verifier to a shorter cadence at a fixed L2 block, so the pair is
/// a function of the starting block and must be resolved per game rather than read once
/// at startup.
///
/// The implementation address is read from the factory on every call so a governance
/// `setImplementation` is picked up without a restart. The implementation — not a game
/// proxy — is queried because callers resolve intervals for games that do not exist yet
/// (the anchor's successor, the proposer's next proposal). For an existing game, call
/// `read_intervals_for_starting_block` on its proxy instead so the pair it was created
/// with is used even after an implementation upgrade; proxies older than
/// `AggregateVerifier` 0.3.0 fall back to their fixed interval getters.
pub async fn resolve_intervals(
    factory_client: &dyn DisputeGameFactoryClient,
    verifier_client: &dyn AggregateVerifierClient,
    game_type: u32,
    starting_block: u64,
) -> Result<(u64, u64), ContractError> {
    let impl_address = factory_client.game_impls(game_type).await?;
    if impl_address.is_zero() {
        return Err(ContractError::validation(format!(
            "no AggregateVerifier implementation registered for game type {game_type}"
        )));
    }

    verifier_client.read_intervals_for_starting_block(impl_address, starting_block).await
}

sol! {
    /// `AggregateVerifier` (dispute game) contract interface.
    ///
    /// Each game instance is a clone created by `DisputeGameFactory.create()`.
    ///
    /// `all_derives` is load-bearing: it gives the generated error enum a
    /// `Debug`, which is what lets [`describe_revert`] name a revert instead of
    /// printing a bare selector.
    #[sol(rpc, all_derives)]
    interface IAggregateVerifier {
        /// Error returned when the proof's L1 origin is older than the EIP-2935 history window.
        error L1OriginTooOld(uint256 l1OriginNumber, uint256 currentBlock);

        /// Error returned by `initialize` when the parent game is unregistered,
        /// unrespected, blacklisted, retired, or resolved as `CHALLENGER_WINS`.
        error InvalidParentGame();

        /// Error bubbled from `TEEVerifier` when a proof signer is not registered.
        error InvalidSigner(address signer);

        /// Error returned when a proof type has already been verified.
        error AlreadyProven(uint8 proofType);

        /// Error bubbled from a verifier when the submitted proof does not
        /// verify against the journal the game reconstructed.
        error InvalidProof();

        /// Error returned when the verifier has been nullified and refuses to
        /// verify any further proof.
        error Nullified();

        /// Error returned when the proved root equals the one already stored at
        /// that index, so there is nothing to refute.
        error IntermediateRootSameAsProposed();

        /// Error returned when the proved root does not match the challenged
        /// one on a game that has already been countered.
        error IntermediateRootMismatch(bytes32 intermediateRoot, bytes32 claim);

        /// Error returned when the intermediate root index is out of range, or
        /// is not the challenged index on a countered game.
        error InvalidIntermediateRootIndex();

        /// Error returned when the proof type byte is not valid for the call.
        error InvalidProofType();

        /// Error returned when the game has no proof of the given type to
        /// refute.
        error MissingProof(uint8 proofType);

        /// Error bubbled from `TEEVerifier` when the proposer is not registered.
        error InvalidProposer(address proposer);

        /// Error returned when the game has already resolved.
        error ClaimAlreadyResolved();

        /// Error returned by `resolve` while the parent game is unresolved and
        /// neither blacklisted nor retired.
        error ParentGameNotResolved();

        /// Error returned by a verifier's `nullify` when the caller is not a
        /// registered, respected, unblacklisted, unretired dispute game.
        error NotProperGame();

        /// Returns the root claim (output root) of this game.
        function rootClaim() external pure returns (bytes32);

        /// Returns the L2 block number this game proposes.
        function l2SequenceNumber() external pure returns (uint256);

        /// Returns the current game status. See [`GameStatus`] for values.
        function status() external view returns (uint8);

        /// Returns the address that provided a TEE proof.
        function teeProver() external view returns (address);

        /// Returns the address that provided a ZK proof.
        function zkProver() external view returns (address);

        /// Returns the parent game's address.
        function parentAddress() external pure returns (address);

        /// Returns the contract's semantic version, e.g. `"0.3.0"`.
        function version() external pure returns (string memory);

        /// Returns the block interval between proposals (immutable on the implementation).
        /// Removed in `AggregateVerifier` 0.3.0 in favour of `intervalsForStartingBlock`.
        function BLOCK_INTERVAL() external view returns (uint256);

        /// Returns the intermediate block interval for intermediate output root checkpoints.
        function INTERMEDIATE_BLOCK_INTERVAL() external view returns (uint256);

        /// Returns the `(blockInterval, intermediateBlockInterval)` pair the verifier
        /// applies to a game whose range starts at `startingBlock`.
        function intervalsForStartingBlock(uint256 startingBlock)
            external
            view
            returns (uint256, uint256);

        /// Returns the game type.
        function gameType() external view returns (uint32);

        /// Returns the starting block number.
        function startingBlockNumber() external view returns (uint256);

        /// Returns the L1 head block hash stored in CWIA at game creation time.
        function l1Head() external pure returns (bytes32);

        /// Returns the intermediate output roots submitted with this game.
        function intermediateOutputRoots() external view returns (bytes memory);

        /// Returns the intermediate output root at the given index.
        function intermediateOutputRoot(uint256 index) external view returns (bytes32);

        /// Returns the 1-based index of the challenged intermediate root.
        ///
        /// `0` means the game has not been challenged. When non-zero the
        /// actual 0-based index is `counteredByIntermediateRootIndexPlusOne - 1`.
        function counteredByIntermediateRootIndexPlusOne() external view returns (uint256);

        /// Nullifies an intermediate root checkpoint for the given game.
        ///
        /// The first byte of `proofBytes` is the proof type discriminator:
        /// `0` for TEE, `1` for ZK. Use [`encode_nullify_calldata`] to
        /// construct ABI-encoded calldata for this function.
        function nullify(
            bytes calldata proofBytes,
            uint256 intermediateRootIndex,
            bytes32 intermediateRootToProve
        ) external;

        /// Verifies an additional proof for the current game.
        function verifyProposalProof(bytes calldata proofBytes) external;

        /// Challenges the TEE proof with a ZK proof.
        ///
        /// The first byte of `proofBytes` must be `1` (ZK). Use
        /// [`encode_challenge_calldata`] to construct ABI-encoded calldata
        /// for this function.
        function challenge(
            bytes calldata proofBytes,
            uint256 intermediateRootIndex,
            bytes32 intermediateRootToProve
        ) external;

        /// Resolves the game after a proof has been provided and enough time
        /// has passed. Returns the resulting `GameStatus`.
        ///
        /// Use [`encode_resolve_calldata`] to construct ABI-encoded calldata
        /// for this function.
        function resolve() external returns (uint8);

        /// Claims the bond credit for the bond recipient. Must be called
        /// twice: the first call triggers `DelayedWETH.unlock()`, and the
        /// second call (after `DELAY_SECONDS`) triggers the actual withdrawal.
        ///
        /// Use [`encode_claim_credit_calldata`] to construct ABI-encoded
        /// calldata for this function.
        function claimCredit() external;

        /// Returns whether the game's finalization delay has passed
        /// (`expectedResolution <= block.timestamp`).
        function gameOver() external view returns (bool);

        /// Returns the timestamp at which the game was resolved (`0` if unresolved).
        function resolvedAt() external view returns (uint64);

        /// Returns the address that will receive the bond.
        ///
        /// Defaults to the game creator; set to the ZK challenger if the
        /// game resolves as `CHALLENGER_WINS`.
        function bondRecipient() external view returns (address);

        /// Returns whether the bond has been unlocked via `DelayedWETH.unlock()`.
        function bondUnlocked() external view returns (bool);

        /// Returns whether the bond has been fully claimed (withdrawn).
        function bondClaimed() external view returns (bool);

        /// Returns the timestamp at which the game can be resolved.
        ///
        /// Initialized to `type(uint64).max` (never), decreased when proofs
        /// are verified, and increased when proofs are nullified.
        function expectedResolution() external view returns (uint64);

        /// Returns the number of verified proofs for this game.
        function proofCount() external view returns (uint8);

        /// Returns the timestamp at which the game was created.
        function createdAt() external view returns (uint64);

        /// Returns the address of the `DelayedWETH` contract used by this game.
        function DELAYED_WETH() external view returns (address);

        /// Returns the address of the `AnchorStateRegistry` contract.
        function anchorStateRegistry() external view returns (address);

        /// Returns the TEE verifier used by this game.
        function TEE_VERIFIER() external view returns (address);

        /// Returns the ZK verifier used by this game.
        function ZK_VERIFIER() external view returns (address);

        /// Returns the SP1 aggregation program hash this game verifies ZK
        /// proofs against.
        ///
        /// `immutable`, so it is fixed when the implementation is deployed: a
        /// verification-key rotation registers a *new* implementation, and every
        /// clone created before it stays pinned to the old hash.
        function ZK_AGGREGATE_HASH() external view returns (bytes32);

        /// Returns the SP1 range program hash the aggregation program must
        /// commit in a ZK proof's journal. `immutable`, like `ZK_AGGREGATE_HASH`.
        function ZK_RANGE_HASH() external view returns (bytes32);
    }
}

sol! {
    /// Shared `Verifier` base of `TEEVerifier` and `ZKVerifier`.
    #[sol(rpc)]
    interface IVerifier {
        /// Returns whether this verifier has been nullified, after which it
        /// refuses to verify any further proof.
        function nullified() external view returns (bool);
    }
}

/// Information about a dispute game instance.
#[derive(Debug, Clone, Copy)]
pub struct GameInfo {
    /// The output root claimed by this game.
    pub root_claim: B256,
    /// The L2 block number of this game.
    pub l2_block_number: u64,
    /// The parent game's proxy address.
    pub parent_address: Address,
}

/// Status values returned by `AggregateVerifier.status()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum GameStatus {
    /// The game is still in progress.
    InProgress = 0,
    /// The challenger won the dispute.
    ChallengerWins = 1,
    /// The defender won the dispute.
    DefenderWins = 2,
}

impl std::fmt::Display for GameStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InProgress => write!(f, "InProgress (0)"),
            Self::ChallengerWins => write!(f, "ChallengerWins (1)"),
            Self::DefenderWins => write!(f, "DefenderWins (2)"),
        }
    }
}

impl TryFrom<u8> for GameStatus {
    type Error = u8;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::InProgress),
            1 => Ok(Self::ChallengerWins),
            2 => Ok(Self::DefenderWins),
            other => Err(other),
        }
    }
}

/// Async trait for querying `AggregateVerifier` game instances.
#[cfg_attr(feature = "test-utils", mockall::automock)]
#[async_trait]
pub trait AggregateVerifierClient: Send + Sync {
    /// Queries game details from a game proxy address.
    async fn game_info(&self, game_address: Address) -> Result<GameInfo, ContractError>;

    /// Returns the parent game's proxy address (the `AnchorStateRegistry` address when the game
    /// starts from the anchor state).
    async fn parent_address(&self, game_address: Address) -> Result<Address, ContractError>;

    /// Returns the game type ID of a game proxy.
    async fn game_type(&self, game_address: Address) -> Result<u32, ContractError>;

    /// Returns the current game status.
    async fn status(&self, game_address: Address) -> Result<GameStatus, ContractError>;

    /// Returns the address that provided a ZK proof for the given game.
    async fn zk_prover(&self, game_address: Address) -> Result<Address, ContractError>;

    /// Returns the address that provided a TEE proof for the given game.
    async fn tee_prover(&self, game_address: Address) -> Result<Address, ContractError>;

    /// Returns the starting block number for the given game.
    async fn starting_block_number(&self, game_address: Address) -> Result<u64, ContractError>;

    /// Returns the L1 head block hash stored at game creation time.
    async fn l1_head(&self, game_address: Address) -> Result<B256, ContractError>;

    /// Reads `BLOCK_INTERVAL` from the `AggregateVerifier` implementation contract.
    async fn read_block_interval(&self, impl_address: Address) -> Result<u64, ContractError>;

    /// Reads `INTERMEDIATE_BLOCK_INTERVAL` from the `AggregateVerifier` implementation contract.
    async fn read_intermediate_block_interval(
        &self,
        impl_address: Address,
    ) -> Result<u64, ContractError>;

    /// Reads the `(block_interval, intermediate_block_interval)` pair that
    /// `verifier_address` applies to a game whose range starts at `starting_block`.
    ///
    /// Denim switches the verifier to a shorter cadence at a fixed L2 block, so
    /// the pair is a function of the game's starting block. Callers must resolve
    /// it per game rather than reading `BLOCK_INTERVAL` once at startup.
    ///
    /// `verifier_address` is either the factory's current implementation (for a game
    /// that does not exist yet) or an existing game's proxy. A game proxy is a CWIA
    /// clone, not an upgradeable proxy: it delegates to the implementation baked into
    /// its bytecode at creation, so reading through it returns the pair the game was
    /// created with regardless of any later `setImplementation`. Verifiers older than
    /// 0.3.0 fall back to `BLOCK_INTERVAL()` / `INTERMEDIATE_BLOCK_INTERVAL()`; the two
    /// ABIs are disjoint, so which one applies is decided by reading `version()`, not by
    /// treating an empty revert as a missing selector.
    async fn read_intervals_for_starting_block(
        &self,
        verifier_address: Address,
        starting_block: u64,
    ) -> Result<(u64, u64), ContractError>;

    /// Returns the intermediate output roots for the given game.
    ///
    /// The raw bytes are expected to be a concatenation of 32-byte hashes.
    async fn intermediate_output_roots(
        &self,
        game_address: Address,
    ) -> Result<Vec<B256>, ContractError>;

    /// Returns a single intermediate output root at the given 0-based index.
    async fn intermediate_output_root(
        &self,
        game_address: Address,
        index: u64,
    ) -> Result<B256, ContractError>;

    /// Returns the 1-based index of the challenged intermediate root.
    ///
    /// `0` means the game has not been challenged. When non-zero the
    /// actual 0-based index is `value - 1`.
    async fn countered_index(&self, game_address: Address) -> Result<u64, ContractError>;

    /// Returns whether the game's finalization delay has elapsed.
    async fn game_over(&self, game_address: Address) -> Result<bool, ContractError>;

    /// Returns the timestamp at which the game was resolved (`0` if unresolved).
    async fn resolved_at(&self, game_address: Address) -> Result<u64, ContractError>;

    /// Simulates `resolve()` on the game with an `eth_call`, without sending a transaction.
    ///
    /// Returns the status `resolve()` would return, or an error when it would revert;
    /// [`ContractError::is_revert_with`] tells which custom error it reverted with. A simulated
    /// [`GameStatus::InProgress`] means `resolve()` would return without resolving the game, as
    /// it does after clearing a nullified proof.
    async fn simulate_resolve(&self, game_address: Address) -> Result<GameStatus, ContractError>;

    /// Returns the address that will receive the bond.
    async fn bond_recipient(&self, game_address: Address) -> Result<Address, ContractError>;

    /// Returns whether the bond has been unlocked via `DelayedWETH.unlock()`.
    async fn bond_unlocked(&self, game_address: Address) -> Result<bool, ContractError>;

    /// Returns whether the bond has been fully claimed (withdrawn).
    async fn bond_claimed(&self, game_address: Address) -> Result<bool, ContractError>;

    /// Returns the timestamp at which the game can be resolved.
    async fn expected_resolution(&self, game_address: Address) -> Result<u64, ContractError>;

    /// Returns the number of verified proofs for this game.
    async fn proof_count(&self, game_address: Address) -> Result<u8, ContractError>;

    /// Returns the timestamp at which the game was created.
    async fn created_at(&self, game_address: Address) -> Result<u64, ContractError>;

    /// Returns the address of the `DelayedWETH` contract used by this game.
    async fn delayed_weth(&self, game_address: Address) -> Result<Address, ContractError>;

    /// Returns the address of the `AnchorStateRegistry` contract for this game.
    async fn anchor_state_registry(&self, game_address: Address) -> Result<Address, ContractError>;

    /// Returns whether the game is finalized in its `AnchorStateRegistry`.
    /// Cheap single call that gates the heavier [`anchor_preflight`] read.
    async fn is_game_finalized(
        &self,
        asr_address: Address,
        game_address: Address,
    ) -> Result<bool, ContractError>;

    /// Reads the eligibility flags and current anchor root for a game from
    /// the `AnchorStateRegistry` in a single batched call. Should only be
    /// called after [`is_game_finalized`] returns true.
    async fn anchor_preflight(
        &self,
        asr_address: Address,
        game_address: Address,
    ) -> Result<AnchorPreflight, ContractError>;
}

/// The 4-byte selector for `L1OriginTooOld()`.
pub const fn l1_origin_too_old_selector() -> [u8; 4] {
    IAggregateVerifier::L1OriginTooOld::SELECTOR
}

/// The 4-byte selector for `InvalidParentGame()`.
pub const fn invalid_parent_game_selector() -> [u8; 4] {
    IAggregateVerifier::InvalidParentGame::SELECTOR
}

/// The 4-byte selector for `TEEVerifier.InvalidSigner(address)`.
pub const fn invalid_signer_selector() -> [u8; 4] {
    IAggregateVerifier::InvalidSigner::SELECTOR
}

/// The 4-byte selector for `InvalidProof()`.
pub const fn invalid_proof_selector() -> [u8; 4] {
    IAggregateVerifier::InvalidProof::SELECTOR
}

/// The 4-byte selector for `AlreadyProven(uint8)`.
pub const fn already_proven_selector() -> [u8; 4] {
    IAggregateVerifier::AlreadyProven::SELECTOR
}

/// The 4-byte selector for `ParentGameNotResolved()`.
pub const fn parent_game_not_resolved_selector() -> [u8; 4] {
    IAggregateVerifier::ParentGameNotResolved::SELECTOR
}

/// The 4-byte selector for `ClaimAlreadyResolved()`.
pub const fn claim_already_resolved_selector() -> [u8; 4] {
    IAggregateVerifier::ClaimAlreadyResolved::SELECTOR
}

/// Encodes the calldata for `IAggregateVerifier.verifyProposalProof()`.
pub fn encode_verify_proposal_proof_calldata(proof_bytes: Bytes) -> Bytes {
    let call = IAggregateVerifier::verifyProposalProofCall { proofBytes: proof_bytes };
    Bytes::from(call.abi_encode())
}

/// Concrete implementation backed by Alloy's sol-generated contract bindings.
#[derive(Debug)]
pub struct AggregateVerifierContractClient {
    provider: RootProvider,
    fork_aware_cache: RwLock<BTreeMap<Address, bool>>,
}

impl AggregateVerifierContractClient {
    /// Creates a new client backed by the given L1 provider.
    pub const fn new(provider: RootProvider) -> Self {
        Self { provider, fork_aware_cache: RwLock::new(BTreeMap::new()) }
    }

    const fn contract(
        &self,
        address: Address,
    ) -> IAggregateVerifier::IAggregateVerifierInstance<&RootProvider> {
        IAggregateVerifier::new(address, &self.provider)
    }

    /// Returns the TEE verifier used by a game.
    pub async fn tee_verifier_address(
        &self,
        game_address: Address,
    ) -> Result<Address, ContractError> {
        contract_call!(self.contract(game_address).TEE_VERIFIER().call(), "TEE_VERIFIER failed")
    }

    /// Returns the ZK verifier used by a game.
    pub async fn zk_verifier_address(
        &self,
        game_address: Address,
    ) -> Result<Address, ContractError> {
        contract_call!(self.contract(game_address).ZK_VERIFIER().call(), "ZK_VERIFIER failed")
    }

    /// Returns the SP1 aggregation program hash a game or implementation
    /// verifies ZK proofs against.
    ///
    /// Reads through a CWIA clone as well as an implementation, since the getter
    /// is `immutable` and therefore lives in the implementation's code.
    pub async fn zk_aggregate_hash(&self, address: Address) -> Result<B256, ContractError> {
        contract_call!(
            self.contract(address).ZK_AGGREGATE_HASH().call(),
            "ZK_AGGREGATE_HASH failed"
        )
    }

    /// Returns the SP1 range program hash a game or implementation expects the
    /// aggregation program to commit. Reads through a CWIA clone, as
    /// [`Self::zk_aggregate_hash`] does.
    pub async fn zk_range_hash(&self, address: Address) -> Result<B256, ContractError> {
        contract_call!(self.contract(address).ZK_RANGE_HASH().call(), "ZK_RANGE_HASH failed")
    }

    /// Returns whether a verifier has been nullified.
    ///
    /// A nullified verifier rejects every later proof, so this is the global
    /// side effect a `nullify` carries beyond the game it was called on.
    pub async fn verifier_nullified(
        &self,
        verifier_address: Address,
    ) -> Result<bool, ContractError> {
        let contract = IVerifier::IVerifierInstance::new(verifier_address, &self.provider);

        contract_call!(contract.nullified().call(), "nullified failed")
    }

    /// Reads `version()` from a verifier and reports which interval ABI that address speaks.
    ///
    /// Works through a game proxy too: `version()` is `pure`, so a CWIA clone reports the
    /// string of the implementation that governs it, not one of its own.
    async fn is_fork_aware(&self, verifier_address: Address) -> Result<bool, ContractError> {
        if let Some(&fork_aware) = self
            .fork_aware_cache
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&verifier_address)
        {
            return Ok(fork_aware);
        }

        let version: String =
            contract_call!(self.contract(verifier_address).version().call(), "version failed")?;
        let fork_aware = supports_fork_aware_intervals(&version);

        let mut cache = self.fork_aware_cache.write().unwrap_or_else(PoisonError::into_inner);
        if !cache.contains_key(&verifier_address) && cache.len() >= MAX_FORK_AWARE_CACHE_ENTRIES {
            cache.clear();
        }
        cache.insert(verifier_address, fork_aware);

        Ok(fork_aware)
    }

    fn decode_preflight_subcall<T, E: std::fmt::Display>(
        result: Result<T, E>,
        method: &str,
    ) -> Result<T, ContractError> {
        result.map_err(|failure| {
            ContractError::validation(format!(
                "{ANCHOR_PREFLIGHT_MULTICALL_FAILED}: {method}: {failure}"
            ))
        })
    }
}

#[async_trait]
impl AggregateVerifierClient for AggregateVerifierContractClient {
    async fn game_info(&self, game_address: Address) -> Result<GameInfo, ContractError> {
        let contract = self.contract(game_address);

        let (root_claim, l2_seq, parent_address) = futures::try_join!(
            async { contract_call!(contract.rootClaim().call(), "rootClaim failed") },
            async { contract_call!(contract.l2SequenceNumber().call(), "l2SequenceNumber failed") },
            async { contract_call!(contract.parentAddress().call(), "parentAddress failed") },
        )?;

        let l2_block_number: u64 = l2_seq
            .try_into()
            .map_err(|_| ContractError::validation("l2SequenceNumber overflows u64"))?;

        Ok(GameInfo { root_claim, l2_block_number, parent_address })
    }

    async fn parent_address(&self, game_address: Address) -> Result<Address, ContractError> {
        let contract =
            IAggregateVerifier::IAggregateVerifierInstance::new(game_address, &self.provider);

        contract_call!(contract.parentAddress().call(), "parentAddress failed")
    }

    async fn game_type(&self, game_address: Address) -> Result<u32, ContractError> {
        contract_call!(self.contract(game_address).gameType().call(), "gameType failed")
    }

    async fn status(&self, game_address: Address) -> Result<GameStatus, ContractError> {
        let raw: u8 = contract_call!(self.contract(game_address).status().call(), "status failed")?;

        GameStatus::try_from(raw).map_err(|unknown| {
            ContractError::validation(format!(
                "game {game_address} returned unrecognized status {unknown}"
            ))
        })
    }

    async fn zk_prover(&self, game_address: Address) -> Result<Address, ContractError> {
        contract_call!(self.contract(game_address).zkProver().call(), "zkProver failed")
    }

    async fn tee_prover(&self, game_address: Address) -> Result<Address, ContractError> {
        contract_call!(self.contract(game_address).teeProver().call(), "teeProver failed")
    }

    async fn starting_block_number(&self, game_address: Address) -> Result<u64, ContractError> {
        let block_u256: U256 = contract_call!(
            self.contract(game_address).startingBlockNumber().call(),
            "startingBlockNumber failed"
        )?;

        block_u256
            .try_into()
            .map_err(|_| ContractError::validation("startingBlockNumber overflows u64"))
    }

    async fn l1_head(&self, game_address: Address) -> Result<B256, ContractError> {
        contract_call!(self.contract(game_address).l1Head().call(), "l1Head failed")
    }

    async fn read_block_interval(&self, impl_address: Address) -> Result<u64, ContractError> {
        let interval_u256: U256 = contract_call!(
            self.contract(impl_address).BLOCK_INTERVAL().call(),
            "BLOCK_INTERVAL failed"
        )?;

        let interval: u64 = interval_u256
            .try_into()
            .map_err(|_| ContractError::validation("BLOCK_INTERVAL overflows u64"))?;

        // Also validated at startup in main.rs; duplicated here for defense-in-depth.
        if interval < 2 {
            return Err(ContractError::validation(
                "BLOCK_INTERVAL must be at least 2 (single-block proposals are not supported)",
            ));
        }

        Ok(interval)
    }

    async fn read_intermediate_block_interval(
        &self,
        impl_address: Address,
    ) -> Result<u64, ContractError> {
        let interval_u256: U256 = contract_call!(
            self.contract(impl_address).INTERMEDIATE_BLOCK_INTERVAL().call(),
            "INTERMEDIATE_BLOCK_INTERVAL failed"
        )?;

        let interval: u64 = interval_u256
            .try_into()
            .map_err(|_| ContractError::validation("INTERMEDIATE_BLOCK_INTERVAL overflows u64"))?;

        if interval == 0 {
            return Err(ContractError::validation("INTERMEDIATE_BLOCK_INTERVAL cannot be 0"));
        }

        Ok(interval)
    }

    async fn read_intervals_for_starting_block(
        &self,
        verifier_address: Address,
        starting_block: u64,
    ) -> Result<(u64, u64), ContractError> {
        if !self.is_fork_aware(verifier_address).await? {
            let (block_interval, intermediate_block_interval) = futures::try_join!(
                self.read_block_interval(verifier_address),
                self.read_intermediate_block_interval(verifier_address),
            )?;
            if !block_interval.is_multiple_of(intermediate_block_interval) {
                return Err(ContractError::validation(format!(
                    "BLOCK_INTERVAL ({block_interval}) is not divisible by INTERMEDIATE_BLOCK_INTERVAL ({intermediate_block_interval})"
                )));
            }
            return Ok((block_interval, intermediate_block_interval));
        }

        let result = contract_call!(
            self.contract(verifier_address)
                .intervalsForStartingBlock(U256::from(starting_block))
                .call(),
            "intervalsForStartingBlock failed"
        )?;

        let block_interval: u64 = result
            ._0
            .try_into()
            .map_err(|_| ContractError::validation("BLOCK_INTERVAL overflows u64"))?;
        let intermediate_block_interval: u64 = result
            ._1
            .try_into()
            .map_err(|_| ContractError::validation("INTERMEDIATE_BLOCK_INTERVAL overflows u64"))?;

        if block_interval < 2 {
            return Err(ContractError::validation(
                "BLOCK_INTERVAL must be at least 2 (single-block proposals are not supported)",
            ));
        }
        if intermediate_block_interval == 0 {
            return Err(ContractError::validation("INTERMEDIATE_BLOCK_INTERVAL cannot be 0"));
        }
        if !block_interval.is_multiple_of(intermediate_block_interval) {
            return Err(ContractError::validation(format!(
                "BLOCK_INTERVAL ({block_interval}) is not divisible by INTERMEDIATE_BLOCK_INTERVAL ({intermediate_block_interval})"
            )));
        }

        Ok((block_interval, intermediate_block_interval))
    }

    async fn intermediate_output_roots(
        &self,
        game_address: Address,
    ) -> Result<Vec<B256>, ContractError> {
        let raw: Bytes = contract_call!(
            self.contract(game_address).intermediateOutputRoots().call(),
            "intermediateOutputRoots failed"
        )?;

        if !raw.len().is_multiple_of(32) {
            return Err(ContractError::validation(format!(
                "intermediateOutputRoots length {} is not a multiple of 32",
                raw.len()
            )));
        }

        let roots = raw.as_chunks::<32>().0.iter().map(|chunk| B256::from(*chunk)).collect();

        Ok(roots)
    }

    async fn intermediate_output_root(
        &self,
        game_address: Address,
        index: u64,
    ) -> Result<B256, ContractError> {
        let root = contract_call!(
            self.contract(game_address).intermediateOutputRoot(U256::from(index)).call(),
            "intermediateOutputRoot failed"
        )?;

        Ok(root)
    }

    async fn countered_index(&self, game_address: Address) -> Result<u64, ContractError> {
        let value: U256 = contract_call!(
            self.contract(game_address).counteredByIntermediateRootIndexPlusOne().call(),
            "counteredByIntermediateRootIndexPlusOne failed"
        )?;

        value.try_into().map_err(|_| {
            ContractError::validation("counteredByIntermediateRootIndexPlusOne overflows u64")
        })
    }

    async fn game_over(&self, game_address: Address) -> Result<bool, ContractError> {
        contract_call!(self.contract(game_address).gameOver().call(), "gameOver failed")
    }

    async fn resolved_at(&self, game_address: Address) -> Result<u64, ContractError> {
        contract_call!(self.contract(game_address).resolvedAt().call(), "resolvedAt failed")
    }

    async fn simulate_resolve(&self, game_address: Address) -> Result<GameStatus, ContractError> {
        let contract =
            IAggregateVerifier::IAggregateVerifierInstance::new(game_address, &self.provider);

        let raw: u8 = contract_call!(contract.resolve().call(), "resolve simulation failed")?;

        GameStatus::try_from(raw).map_err(|unknown| {
            ContractError::validation(format!(
                "game {game_address} simulated resolve returned unrecognized status {unknown}"
            ))
        })
    }

    async fn bond_recipient(&self, game_address: Address) -> Result<Address, ContractError> {
        contract_call!(self.contract(game_address).bondRecipient().call(), "bondRecipient failed")
    }

    async fn bond_unlocked(&self, game_address: Address) -> Result<bool, ContractError> {
        contract_call!(self.contract(game_address).bondUnlocked().call(), "bondUnlocked failed")
    }

    async fn bond_claimed(&self, game_address: Address) -> Result<bool, ContractError> {
        contract_call!(self.contract(game_address).bondClaimed().call(), "bondClaimed failed")
    }

    async fn expected_resolution(&self, game_address: Address) -> Result<u64, ContractError> {
        contract_call!(
            self.contract(game_address).expectedResolution().call(),
            "expectedResolution failed"
        )
    }

    async fn proof_count(&self, game_address: Address) -> Result<u8, ContractError> {
        contract_call!(self.contract(game_address).proofCount().call(), "proofCount failed")
    }

    async fn created_at(&self, game_address: Address) -> Result<u64, ContractError> {
        contract_call!(self.contract(game_address).createdAt().call(), "createdAt failed")
    }

    async fn delayed_weth(&self, game_address: Address) -> Result<Address, ContractError> {
        contract_call!(self.contract(game_address).DELAYED_WETH().call(), "DELAYED_WETH failed")
    }

    async fn anchor_state_registry(&self, game_address: Address) -> Result<Address, ContractError> {
        contract_call!(
            self.contract(game_address).anchorStateRegistry().call(),
            "anchorStateRegistry failed"
        )
    }

    async fn is_game_finalized(
        &self,
        asr_address: Address,
        game_address: Address,
    ) -> Result<bool, ContractError> {
        let contract =
            IAnchorStateRegistry::IAnchorStateRegistryInstance::new(asr_address, &self.provider);

        contract_call!(contract.isGameFinalized(game_address).call(), "isGameFinalized failed")
    }

    async fn anchor_preflight(
        &self,
        asr_address: Address,
        game_address: Address,
    ) -> Result<AnchorPreflight, ContractError> {
        let contract =
            IAnchorStateRegistry::IAnchorStateRegistryInstance::new(asr_address, &self.provider);

        // All five reads run inside one Multicall3 `eth_call`, so a single node
        // evaluates them against one state. Every sub-call must succeed or
        // Multicall3 reverts the whole batch.
        let (blacklisted, retired, respected, paused, anchor) = self
            .provider
            .multicall()
            .add(contract.isGameBlacklisted(game_address))
            .add(contract.isGameRetired(game_address))
            .add(contract.isGameRespected(game_address))
            .add(contract.paused())
            .add(contract.getAnchorRoot())
            .block(BlockId::latest())
            .aggregate3()
            .await
            .map_err(|error| {
                ContractError::call(ANCHOR_PREFLIGHT_MULTICALL_FAILED, error.into())
            })?;

        let blacklisted = Self::decode_preflight_subcall(blacklisted, "isGameBlacklisted")?;
        let retired = Self::decode_preflight_subcall(retired, "isGameRetired")?;
        let respected = Self::decode_preflight_subcall(respected, "isGameRespected")?;
        let paused = Self::decode_preflight_subcall(paused, "paused")?;
        let anchor = Self::decode_preflight_subcall(anchor, "getAnchorRoot")?;

        let l2_block_number: u64 = anchor
            .l2SequenceNumber
            .try_into()
            .map_err(|_| ContractError::validation("anchor l2SequenceNumber overflows u64"))?;

        Ok(AnchorPreflight {
            blacklisted,
            retired,
            respected,
            paused,
            anchor_root: AnchorRoot { root: anchor.root, l2_block_number },
        })
    }
}

/// Renders a revert from an `AggregateVerifier` or its verifiers as a named
/// Solidity error.
///
/// Reverts from these contracts reach the logs as a bare 4-byte selector, which
/// says nothing without the ABI to hand — `0x09bde339` is `InvalidProof()`, and
/// working that out after the fact costs a run. Falls back to the hex selector
/// for anything not in [`IAggregateVerifier`], so an unrecognised revert is
/// still reported rather than swallowed.
pub fn describe_revert(data: &[u8]) -> String {
    if data.is_empty() {
        return "reverted without data (out of gas, or a require with no reason)".to_string();
    }
    IAggregateVerifier::IAggregateVerifierErrors::abi_decode(data).map_or_else(
        |_| format!("unrecognised revert {}", hex::encode_prefixed(data)),
        |error| format!("{error:?}"),
    )
}

/// Encodes the calldata for `IAggregateVerifier.nullify()`.
///
/// The first byte of `proof_bytes` is the proof type discriminator:
/// `0` for TEE, `1` for ZK.
pub fn encode_nullify_calldata(
    proof_bytes: Bytes,
    intermediate_root_index: u64,
    intermediate_root_to_prove: B256,
) -> Bytes {
    let call = IAggregateVerifier::nullifyCall {
        proofBytes: proof_bytes,
        intermediateRootIndex: U256::from(intermediate_root_index),
        intermediateRootToProve: intermediate_root_to_prove,
    };
    Bytes::from(call.abi_encode())
}

/// Encodes the calldata for `IAggregateVerifier.challenge()`.
///
/// Used when challenging a TEE-proven game with a ZK proof. The first
/// byte of `proof_bytes` must be `1` (ZK).
pub fn encode_challenge_calldata(
    proof_bytes: Bytes,
    intermediate_root_index: u64,
    intermediate_root_to_prove: B256,
) -> Bytes {
    let call = IAggregateVerifier::challengeCall {
        proofBytes: proof_bytes,
        intermediateRootIndex: U256::from(intermediate_root_index),
        intermediateRootToProve: intermediate_root_to_prove,
    };
    Bytes::from(call.abi_encode())
}

/// Which dispute a decoded [`DisputeCall`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisputeKind {
    /// `nullify(bytes,uint256,bytes32)`.
    Nullify,
    /// `challenge(bytes,uint256,bytes32)`.
    Challenge,
}

/// The arguments of a `nullify` or `challenge` call, which share a layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisputeCall {
    /// Which of the two functions was called.
    pub kind: DisputeKind,
    /// Proof bytes, proof-type discriminator first.
    pub proof_bytes: Bytes,
    /// Index of the intermediate root being disputed.
    pub intermediate_root_index: U256,
    /// Root the proof claims is correct at that index.
    pub intermediate_root_to_prove: B256,
}

/// Decodes calldata built by [`encode_nullify_calldata`] or
/// [`encode_challenge_calldata`]. Returns `None` for any other call.
pub fn decode_dispute_calldata(calldata: &[u8]) -> Option<DisputeCall> {
    if let Ok(call) = IAggregateVerifier::nullifyCall::abi_decode(calldata) {
        return Some(DisputeCall {
            kind: DisputeKind::Nullify,
            proof_bytes: call.proofBytes,
            intermediate_root_index: call.intermediateRootIndex,
            intermediate_root_to_prove: call.intermediateRootToProve,
        });
    }
    IAggregateVerifier::challengeCall::abi_decode(calldata).ok().map(|call| DisputeCall {
        kind: DisputeKind::Challenge,
        proof_bytes: call.proofBytes,
        intermediate_root_index: call.intermediateRootIndex,
        intermediate_root_to_prove: call.intermediateRootToProve,
    })
}

/// Encodes the calldata for `IAggregateVerifier.resolve()`.
///
/// Resolves the game after its dispute period has elapsed. Returns the
/// resulting `GameStatus` on-chain.
pub fn encode_resolve_calldata() -> Bytes {
    let call = IAggregateVerifier::resolveCall {};
    Bytes::from(call.abi_encode())
}

/// Encodes the calldata for `IAggregateVerifier.claimCredit()`.
///
/// Must be called twice: the first call unlocks the bond via
/// `DelayedWETH.unlock()`, and the second call (after `DELAY_SECONDS`)
/// withdraws and transfers ETH to the `bondRecipient`.
pub fn encode_claim_credit_calldata() -> Bytes {
    let call = IAggregateVerifier::claimCreditCall {};
    Bytes::from(call.abi_encode())
}

#[cfg(test)]
mod tests {

    use alloy_primitives::{address, b256};
    use alloy_provider::bindings::IMulticall3::Result as Call3Result;
    use httpmock::MockServer;
    use serde_json::json;

    use super::*;
    use crate::test_utils::{
        call_input, decode_aggregate3_call, encode_aggregate3_results, mock_rpc_sequence,
    };

    const ASR: Address = address!("0x4444444444444444444444444444444444444444");
    const GAME: Address = address!("0x5555555555555555555555555555555555555555");
    const ANCHOR_ROOT: B256 =
        b256!("0x2222222222222222222222222222222222222222222222222222222222222222");

    #[test]
    fn test_supports_fork_aware_intervals_gates_on_0_3_0() {
        assert!(!supports_fork_aware_intervals("0.1.0"));
        assert!(!supports_fork_aware_intervals("0.1.99"));

        assert!(!supports_fork_aware_intervals("0.2.0"));
        assert!(!supports_fork_aware_intervals("0.2.99"));

        // 0.3.0 is the ABI break (contracts#431 and contracts#438).
        assert!(supports_fork_aware_intervals("0.3.0"));
        assert!(supports_fork_aware_intervals("0.10.0"));
        assert!(supports_fork_aware_intervals("1.0.0"));

        assert!(!supports_fork_aware_intervals("0.2.0-beta.1"));
        assert!(!supports_fork_aware_intervals("0.1.0-rc.1"));
        assert!(supports_fork_aware_intervals("0.3.0+deadbeef"));

        assert!(supports_fork_aware_intervals(""));
        assert!(supports_fork_aware_intervals("unversioned"));
        assert!(supports_fork_aware_intervals("3"));

        // Malformed strings whose first two components happen to parse below the boundary
        // must not reach the legacy getters.
        assert!(supports_fork_aware_intervals("0.1"));
        assert!(supports_fork_aware_intervals("0.1.x"));
        assert!(supports_fork_aware_intervals("0.1.0.1"));
        assert!(supports_fork_aware_intervals("0.1."));
    }

    #[test]
    fn describe_revert_names_the_errors_seen_in_practice() {
        // 0x09bde339 failed a zeronet Path 3 run on 2026-09-29 as a bare
        // selector, which is what motivated this helper.
        assert!(describe_revert(&hex!("09bde339")).contains("InvalidProof"));
        assert!(describe_revert(&hex!("bcf3e864")).contains("Nullified"));
        assert!(
            describe_revert(&hex!("bbcafae6")).contains("IntermediateRootSameAsProposed"),
            "the guard that forces Path 3's staging order"
        );
    }

    #[test]
    fn describe_revert_falls_back_rather_than_swallowing() {
        assert!(describe_revert(&[]).contains("without data"));
        assert_eq!(
            describe_revert(&hex!("deadbeef")),
            "unrecognised revert 0xdeadbeef",
            "an unknown selector must still reach the log"
        );
    }

    #[test]
    fn test_encode_nullify_calldata_has_selector() {
        let calldata = encode_nullify_calldata(
            Bytes::from(vec![0x00, 0xAA, 0xBB]),
            42,
            B256::repeat_byte(0xFF),
        );
        assert_eq!(&calldata[..4], &IAggregateVerifier::nullifyCall::SELECTOR);
    }

    #[test]
    fn test_encode_nullify_calldata_roundtrip() {
        let proof_bytes = Bytes::from(vec![0x01, 0xDE, 0xAD]);
        let index = 7u64;
        let root = B256::repeat_byte(0xAB);

        let calldata = encode_nullify_calldata(proof_bytes.clone(), index, root);

        let decoded = IAggregateVerifier::nullifyCall::abi_decode(&calldata)
            .expect("round-trip decode should succeed");

        assert_eq!(decoded.proofBytes, proof_bytes);
        assert_eq!(decoded.intermediateRootIndex, U256::from(index));
        assert_eq!(decoded.intermediateRootToProve, root);
    }

    #[test]
    fn test_encode_nullify_calldata_empty_proof_bytes() {
        let calldata = encode_nullify_calldata(Bytes::new(), 0, B256::ZERO);

        assert_eq!(&calldata[..4], &IAggregateVerifier::nullifyCall::SELECTOR);

        let decoded = IAggregateVerifier::nullifyCall::abi_decode(&calldata)
            .expect("decode with empty proof bytes should succeed");

        assert!(decoded.proofBytes.is_empty());
        assert_eq!(decoded.intermediateRootIndex, U256::ZERO);
        assert_eq!(decoded.intermediateRootToProve, B256::ZERO);
    }

    #[test]
    fn test_encode_challenge_calldata_has_selector() {
        let calldata = encode_challenge_calldata(
            Bytes::from(vec![0x01, 0xAA, 0xBB]),
            42,
            B256::repeat_byte(0xFF),
        );
        assert_eq!(&calldata[..4], &IAggregateVerifier::challengeCall::SELECTOR);
    }

    #[test]
    fn test_encode_challenge_calldata_roundtrip() {
        let proof_bytes = Bytes::from(vec![0x01, 0xDE, 0xAD]);
        let index = 7u64;
        let root = B256::repeat_byte(0xAB);

        let calldata = encode_challenge_calldata(proof_bytes.clone(), index, root);

        let decoded = IAggregateVerifier::challengeCall::abi_decode(&calldata)
            .expect("round-trip decode should succeed");

        assert_eq!(decoded.proofBytes, proof_bytes);
        assert_eq!(decoded.intermediateRootIndex, U256::from(index));
        assert_eq!(decoded.intermediateRootToProve, root);
    }

    #[test]
    fn test_challenge_and_nullify_selectors_differ() {
        let calldata_nullify = encode_nullify_calldata(Bytes::from(vec![0x00]), 0, B256::ZERO);
        let calldata_challenge = encode_challenge_calldata(Bytes::from(vec![0x01]), 0, B256::ZERO);
        assert_ne!(
            &calldata_nullify[..4],
            &calldata_challenge[..4],
            "nullify and challenge must have different selectors"
        );
    }

    #[test]
    fn test_encode_resolve_calldata_has_selector() {
        let calldata = encode_resolve_calldata();
        assert_eq!(&calldata[..4], &IAggregateVerifier::resolveCall::SELECTOR);
    }

    #[test]
    fn test_encode_claim_credit_calldata_has_selector() {
        let calldata = encode_claim_credit_calldata();
        assert_eq!(&calldata[..4], &IAggregateVerifier::claimCreditCall::SELECTOR);
    }

    #[test]
    fn test_l1_origin_too_old_selector() {
        let selector = l1_origin_too_old_selector();
        assert_eq!(selector.len(), 4);
        assert_ne!(selector, [0u8; 4]);
    }

    #[test]
    fn test_invalid_parent_game_selector() {
        let selector = invalid_parent_game_selector();
        assert_eq!(selector.len(), 4);
        assert_ne!(selector, [0u8; 4]);
        assert_ne!(selector, l1_origin_too_old_selector());
    }

    #[test]
    fn test_invalid_signer_selector() {
        let selector = invalid_signer_selector();
        assert_eq!(selector.len(), 4);
        assert_ne!(selector, [0u8; 4]);
        assert_ne!(selector, l1_origin_too_old_selector());
        assert_ne!(selector, invalid_parent_game_selector());
    }

    #[test]
    fn test_resolve_and_claim_credit_selectors_differ() {
        let resolve = encode_resolve_calldata();
        let claim = encode_claim_credit_calldata();
        assert_ne!(
            &resolve[..4],
            &claim[..4],
            "resolve and claimCredit must have different selectors"
        );
    }

    #[test]
    fn decode_dispute_calldata_round_trips_both_disputes() {
        let root = B256::repeat_byte(0x7a);
        let proof = Bytes::from_static(&[1, 2, 3]);

        let nullify = decode_dispute_calldata(&encode_nullify_calldata(proof.clone(), 19, root))
            .expect("nullify decodes");
        assert_eq!(nullify.kind, DisputeKind::Nullify);
        assert_eq!(nullify.intermediate_root_index, U256::from(19));
        assert_eq!(nullify.intermediate_root_to_prove, root);
        assert_eq!(nullify.proof_bytes, proof);

        let challenge = decode_dispute_calldata(&encode_challenge_calldata(proof, 4, root))
            .expect("challenge decodes");
        assert_eq!(challenge.kind, DisputeKind::Challenge);
        assert_eq!(challenge.intermediate_root_index, U256::from(4));

        assert!(decode_dispute_calldata(&encode_resolve_calldata()).is_none());
    }

    #[tokio::test]
    async fn anchor_preflight_reads_all_five_values_in_one_multicall() {
        let server = MockServer::start_async().await;
        let payload = encode_aggregate3_results(vec![
            Call3Result {
                success: true,
                returnData: IAnchorStateRegistry::isGameBlacklistedCall::abi_encode_returns(&false)
                    .into(),
            },
            Call3Result {
                success: true,
                returnData: IAnchorStateRegistry::isGameRetiredCall::abi_encode_returns(&false)
                    .into(),
            },
            Call3Result {
                success: true,
                returnData: IAnchorStateRegistry::isGameRespectedCall::abi_encode_returns(&true)
                    .into(),
            },
            Call3Result {
                success: true,
                returnData: IAnchorStateRegistry::pausedCall::abi_encode_returns(&false).into(),
            },
            Call3Result {
                success: true,
                returnData: IAnchorStateRegistry::getAnchorRootCall::abi_encode_returns(
                    &IAnchorStateRegistry::getAnchorRootReturn {
                        root: ANCHOR_ROOT,
                        l2SequenceNumber: U256::from(1234u64),
                    },
                )
                .into(),
            },
        ]);
        let (eth_calls, other_requests) =
            mock_rpc_sequence(&server, vec![json!({ "result": payload })]).await;
        let client = AggregateVerifierContractClient::new(RootProvider::new_http(
            server.url("/").parse().unwrap(),
        ));

        let preflight = client.anchor_preflight(ASR, GAME).await.unwrap();

        other_requests.assert_calls_async(0).await;
        assert_eq!(
            preflight,
            AnchorPreflight {
                blacklisted: false,
                retired: false,
                respected: true,
                paused: false,
                anchor_root: AnchorRoot { root: ANCHOR_ROOT, l2_block_number: 1234 },
            }
        );

        let eth_calls = eth_calls.lock().unwrap();
        assert_eq!(eth_calls.len(), 1);
        let aggregate3 = decode_aggregate3_call(&eth_calls[0]);
        assert_eq!(aggregate3.calls.len(), 5);
        let expected_calldata = [
            IAnchorStateRegistry::isGameBlacklistedCall { game: GAME }.abi_encode(),
            IAnchorStateRegistry::isGameRetiredCall { game: GAME }.abi_encode(),
            IAnchorStateRegistry::isGameRespectedCall { game: GAME }.abi_encode(),
            IAnchorStateRegistry::pausedCall {}.abi_encode(),
            IAnchorStateRegistry::getAnchorRootCall {}.abi_encode(),
        ];
        for (sub_call, calldata) in aggregate3.calls.iter().zip(expected_calldata) {
            assert_eq!(sub_call.target, ASR);
            assert!(!sub_call.allowFailure, "anchor_preflight sub-calls must not allow failure");
            assert_eq!(sub_call.callData.as_ref(), calldata.as_slice());
        }
    }

    #[tokio::test]
    async fn anchor_preflight_fails_when_multicall3_is_not_deployed() {
        let server = MockServer::start_async().await;
        let (eth_calls, other_requests) =
            mock_rpc_sequence(&server, vec![json!({ "result": "0x" })]).await;
        let client = AggregateVerifierContractClient::new(RootProvider::new_http(
            server.url("/").parse().unwrap(),
        ));

        let error = client.anchor_preflight(ASR, GAME).await.unwrap_err();

        other_requests.assert_calls_async(0).await;
        assert_eq!(eth_calls.lock().unwrap().len(), 1);
        assert!(matches!(error, ContractError::Call { .. }), "{error:?}");
        assert!(error.to_string().starts_with(ANCHOR_PREFLIGHT_MULTICALL_FAILED), "{error}");
    }

    #[tokio::test]
    async fn anchor_preflight_fails_when_multicall3_reverts() {
        let server = MockServer::start_async().await;
        let (eth_calls, other_requests) = mock_rpc_sequence(
            &server,
            vec![json!({ "error": { "code": 3, "message": "execution reverted", "data": "0x" } })],
        )
        .await;
        let client = AggregateVerifierContractClient::new(RootProvider::new_http(
            server.url("/").parse().unwrap(),
        ));

        let error = client.anchor_preflight(ASR, GAME).await.unwrap_err();

        other_requests.assert_calls_async(0).await;
        assert_eq!(eth_calls.lock().unwrap().len(), 1);
        assert!(matches!(error, ContractError::Call { .. }), "{error:?}");
        assert!(error.to_string().starts_with(ANCHOR_PREFLIGHT_MULTICALL_FAILED), "{error}");
    }

    #[tokio::test]
    async fn anchor_preflight_rejects_malformed_subcall_return_and_u64_overflow() {
        let server = MockServer::start_async().await;
        let malformed = encode_aggregate3_results(vec![
            Call3Result { success: true, returnData: Bytes::new() },
            Call3Result {
                success: true,
                returnData: IAnchorStateRegistry::isGameRetiredCall::abi_encode_returns(&false)
                    .into(),
            },
            Call3Result {
                success: true,
                returnData: IAnchorStateRegistry::isGameRespectedCall::abi_encode_returns(&true)
                    .into(),
            },
            Call3Result {
                success: true,
                returnData: IAnchorStateRegistry::pausedCall::abi_encode_returns(&false).into(),
            },
            Call3Result {
                success: true,
                returnData: IAnchorStateRegistry::getAnchorRootCall::abi_encode_returns(
                    &IAnchorStateRegistry::getAnchorRootReturn {
                        root: ANCHOR_ROOT,
                        l2SequenceNumber: U256::from(1234u64),
                    },
                )
                .into(),
            },
        ]);
        let overflow = encode_aggregate3_results(vec![
            Call3Result {
                success: true,
                returnData: IAnchorStateRegistry::isGameBlacklistedCall::abi_encode_returns(&false)
                    .into(),
            },
            Call3Result {
                success: true,
                returnData: IAnchorStateRegistry::isGameRetiredCall::abi_encode_returns(&false)
                    .into(),
            },
            Call3Result {
                success: true,
                returnData: IAnchorStateRegistry::isGameRespectedCall::abi_encode_returns(&true)
                    .into(),
            },
            Call3Result {
                success: true,
                returnData: IAnchorStateRegistry::pausedCall::abi_encode_returns(&false).into(),
            },
            Call3Result {
                success: true,
                returnData: IAnchorStateRegistry::getAnchorRootCall::abi_encode_returns(
                    &IAnchorStateRegistry::getAnchorRootReturn {
                        root: ANCHOR_ROOT,
                        l2SequenceNumber: U256::MAX,
                    },
                )
                .into(),
            },
        ]);
        let (eth_calls, other_requests) = mock_rpc_sequence(
            &server,
            vec![json!({ "result": malformed }), json!({ "result": overflow })],
        )
        .await;
        let client = AggregateVerifierContractClient::new(RootProvider::new_http(
            server.url("/").parse().unwrap(),
        ));

        let decode_err = client.anchor_preflight(ASR, GAME).await.unwrap_err();
        assert!(matches!(decode_err, ContractError::Validation(_)), "{decode_err:?}");
        assert!(decode_err.to_string().contains("isGameBlacklisted"), "{decode_err}");

        let overflow_err = client.anchor_preflight(ASR, GAME).await.unwrap_err();
        assert!(matches!(overflow_err, ContractError::Validation(_)), "{overflow_err:?}");
        assert!(
            overflow_err.to_string().contains("anchor l2SequenceNumber overflows u64"),
            "{overflow_err}"
        );
        assert_eq!(eth_calls.lock().unwrap().len(), 2);
        other_requests.assert_calls_async(0).await;
    }

    #[tokio::test]
    async fn read_intervals_caches_version_per_verifier_address() {
        let fork_aware_impl = address!("0x1111111111111111111111111111111111111111");
        let legacy_impl = address!("0x2222222222222222222222222222222222222222");
        let server = MockServer::start_async().await;
        let encode_version = |v: &str| {
            hex::encode_prefixed(IAggregateVerifier::versionCall::abi_encode_returns(
                &v.to_string(),
            ))
        };
        let encode_intervals = |block: u64, intermediate: u64| {
            hex::encode_prefixed(
                IAggregateVerifier::intervalsForStartingBlockCall::abi_encode_returns(
                    &IAggregateVerifier::intervalsForStartingBlockReturn {
                        _0: U256::from(block),
                        _1: U256::from(intermediate),
                    },
                ),
            )
        };
        let encode_u256 = |value: u64| {
            hex::encode_prefixed(IAggregateVerifier::BLOCK_INTERVALCall::abi_encode_returns(
                &U256::from(value),
            ))
        };

        let (eth_calls, other_requests) = mock_rpc_sequence(
            &server,
            vec![
                // First call on fork_aware_impl: version() + intervalsForStartingBlock(100)
                json!({ "result": encode_version("0.3.0") }),
                json!({ "result": encode_intervals(3600, 600) }),
                // Second call on fork_aware_impl: cached version, only intervalsForStartingBlock(200)
                json!({ "result": encode_intervals(300, 100) }),
                // First call on legacy_impl: version() + BLOCK_INTERVAL() + INTERMEDIATE_BLOCK_INTERVAL()
                json!({ "result": encode_version("0.2.0") }),
                json!({ "result": encode_u256(300) }),
                json!({ "result": encode_u256(300) }),
                // Second call on legacy_impl: cached version, only legacy getters
                json!({ "result": encode_u256(300) }),
                json!({ "result": encode_u256(300) }),
            ],
        )
        .await;
        let client = AggregateVerifierContractClient::new(RootProvider::new_http(
            server.url("/").parse().unwrap(),
        ));

        assert_eq!(
            client.read_intervals_for_starting_block(fork_aware_impl, 100).await.unwrap(),
            (3600, 600)
        );
        assert_eq!(
            client.read_intervals_for_starting_block(fork_aware_impl, 200).await.unwrap(),
            (300, 100)
        );
        assert_eq!(
            client.read_intervals_for_starting_block(legacy_impl, 100).await.unwrap(),
            (300, 300)
        );
        assert_eq!(
            client.read_intervals_for_starting_block(legacy_impl, 200).await.unwrap(),
            (300, 300)
        );

        other_requests.assert_calls_async(0).await;
        let recorded = eth_calls.lock().unwrap();
        let version_calls = recorded
            .iter()
            .filter(|call| call_input(call).starts_with(&IAggregateVerifier::versionCall::SELECTOR))
            .count();
        assert_eq!(version_calls, 2, "expected exactly one version() call per verifier address");
        assert_eq!(recorded.len(), 8);
    }

    #[tokio::test]
    async fn read_intervals_does_not_cache_failed_version_calls() {
        let verifier = address!("0x3333333333333333333333333333333333333333");
        let server = MockServer::start_async().await;
        let version_payload = hex::encode_prefixed(
            IAggregateVerifier::versionCall::abi_encode_returns(&"0.3.0".to_string()),
        );
        let intervals_payload = hex::encode_prefixed(
            IAggregateVerifier::intervalsForStartingBlockCall::abi_encode_returns(
                &IAggregateVerifier::intervalsForStartingBlockReturn {
                    _0: U256::from(600u64),
                    _1: U256::from(100u64),
                },
            ),
        );
        let (eth_calls, other_requests) = mock_rpc_sequence(
            &server,
            vec![
                json!({ "error": { "code": -32000, "message": "temporary failure" } }),
                json!({ "result": version_payload }),
                json!({ "result": intervals_payload }),
                json!({ "result": intervals_payload }),
            ],
        )
        .await;
        let client = AggregateVerifierContractClient::new(RootProvider::new_http(
            server.url("/").parse().unwrap(),
        ));

        let _ = client.read_intervals_for_starting_block(verifier, 10).await.unwrap_err();
        assert_eq!(
            client.read_intervals_for_starting_block(verifier, 10).await.unwrap(),
            (600, 100)
        );
        assert_eq!(
            client.read_intervals_for_starting_block(verifier, 20).await.unwrap(),
            (600, 100)
        );

        other_requests.assert_calls_async(0).await;
        let recorded = eth_calls.lock().unwrap();
        let version_calls = recorded
            .iter()
            .filter(|call| call_input(call).starts_with(&IAggregateVerifier::versionCall::SELECTOR))
            .count();
        assert_eq!(version_calls, 2, "failed version() call must be retried, then cached");
        assert_eq!(recorded.len(), 4);
    }
}
