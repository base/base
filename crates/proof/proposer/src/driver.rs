//! Proposer driver configuration and recovered state types.
//!
//! Contains configuration types ([`DriverConfig`], [`RecoveredState`]) shared
//! by the [`crate::ProvingPipeline`].

use std::{num::NonZeroUsize, time::Duration};

use alloy_primitives::{Address, B256};

/// Driver configuration.
#[derive(Debug, Clone)]
pub struct DriverConfig {
    /// Polling interval for new blocks.
    pub poll_interval: Duration,
    /// Maximum number of concurrent RPC calls during the recovery scan.
    pub recovery_scan_concurrency: NonZeroUsize,
    /// Maximum number of proof ranges dispatched ahead of the confirmed tip.
    pub max_in_flight_proofs: NonZeroUsize,
    /// Game type ID for `AggregateVerifier` dispute games.
    ///
    /// The proposal intervals are deliberately absent: they change at the Denim
    /// activation block and are resolved per game by
    /// [`crate::IntervalResolver`].
    pub game_type: u32,
    /// Address of the proposer that submits proof transactions onchain.
    /// Included in the proof journal so the enclave signs over the correct `msg.sender`.
    pub proposer_address: Address,
    /// Address of the `AnchorStateRegistry` contract on L1.
    /// Used as the "no parent" sentinel when creating the first game from anchor state.
    pub anchor_state_registry_address: Address,
}

impl DriverConfig {
    /// Default maximum number of concurrent RPC calls during the recovery scan.
    pub const DEFAULT_RECOVERY_SCAN_CONCURRENCY: NonZeroUsize = NonZeroUsize::new(8).unwrap();
    /// Default maximum number of proof ranges dispatched ahead of the confirmed tip.
    ///
    /// Keeps enough work queued to saturate prover workers during normal operation and
    /// brief catchup without flooding `prover-service` or pinning stale `l1_head` values
    /// far ahead of submission during an L1 stall or deep backlog.
    pub const DEFAULT_MAX_IN_FLIGHT_PROOFS: NonZeroUsize = NonZeroUsize::new(8).unwrap();
}

impl Default for DriverConfig {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_secs(12),
            recovery_scan_concurrency: Self::DEFAULT_RECOVERY_SCAN_CONCURRENCY,
            max_in_flight_proofs: Self::DEFAULT_MAX_IN_FLIGHT_PROOFS,
            game_type: 0,
            proposer_address: Address::ZERO,
            anchor_state_registry_address: Address::ZERO,
        }
    }
}

/// Onchain state recovered by the pipeline.
///
/// This is either a game found in the `DisputeGameFactory` or the
/// anchor root from the `AnchorStateRegistry` when no games exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveredState {
    /// Proxy address of the parent game, or the `AnchorStateRegistry` address
    /// when creating the first game from anchor state (no parent game exists).
    pub parent_address: Address,
    /// Output root claimed by the game or anchor state.
    pub output_root: B256,
    /// L2 block number of the claim.
    pub l2_block_number: u64,
}
