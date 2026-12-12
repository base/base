//! Contains the error types used for finding the starting forkchoice state.

use std::fmt;

use alloy_eips::BlockId;
use alloy_primitives::B256;
use alloy_transport::{RpcError, TransportErrorKind};
use base_protocol::FromBlockError;
use thiserror::Error;

use super::{ForkchoiceCheckpointLabel, checkpoint::ForkchoiceCheckpointError};

/// Backward walk phase during sync start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncWalkPhase {
    /// Walking back from the unsafe head to find a canonical L1 origin.
    Unsafe,
    /// Walking back from the safe head across the sequencing window.
    Safe,
}

impl fmt::Display for SyncWalkPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsafe => f.write_str("unsafe"),
            Self::Safe => f.write_str("safe"),
        }
    }
}

/// An error that can occur during the sync start process.
#[derive(Error, Debug)]
pub enum SyncStartError {
    /// An rpc error occurred
    #[error("An RPC error occurred: {0}")]
    RpcError(#[from] RpcError<TransportErrorKind>),
    /// An error occurred while converting a block to [`L2BlockInfo`].
    ///
    /// [`L2BlockInfo`]: base_protocol::L2BlockInfo
    #[error(transparent)]
    FromBlock(#[from] FromBlockError),
    /// A block could not be found.
    #[error("Block not found: {0}")]
    BlockNotFound(BlockId),
    /// An error occurred while reading a forkchoice checkpoint.
    #[error(transparent)]
    ForkchoiceCheckpoint(#[from] ForkchoiceCheckpointError),
    /// Invalid L1 genesis hash.
    #[error("Invalid L1 genesis hash. Expected {0}, Got {1}")]
    InvalidL1GenesisHash(B256, B256),
    /// Invalid L2 genesis hash.
    #[error("Invalid L2 genesis hash. Expected {0}, Got {1}")]
    InvalidL2GenesisHash(B256, B256),
    /// Finalized block mismatch
    #[error("Finalized block mismatch. Expected {0}, Got {1}")]
    MismatchedFinalizedBlock(B256, B256),
    /// A reset would have to reorg the finalized L2 block because its L1 origin is noncanonical.
    #[error("Cannot reorg finalized L2 block {0} with a noncanonical L1 origin")]
    FinalizedL1OriginNotCanonical(B256),
    /// The recovered unsafe head would exceed the maximum supported L1 reorg depth.
    #[error(
        "L1 reorg is too deep: previous unsafe origin {previous_unsafe_origin}, walked origin {walked_origin}"
    )]
    TooDeepReorg {
        /// L1 origin number of the previous unsafe L2 head.
        previous_unsafe_origin: u64,
        /// L1 origin number reached by the backward walk.
        walked_origin: u64,
    },
    /// L1 origin mismatch.
    #[error("L1 origin mismatch")]
    L1OriginMismatch,
    /// Non-zero sequence number.
    #[error("Non-zero sequence number for block with different L1 origin")]
    NonZeroSequenceNumber,
    /// Inconsistent sequence number.
    #[error("Inconsistent sequence number; Must monotonically increase.")]
    InconsistentSequenceNumber,
    /// The on-disk forkchoice checkpoint did not match the reth-labeled head block.
    ///
    /// Surfaced instead of [`SyncStartError::FromBlock`] when the underlying
    /// [`FromBlockError::MissingL1InfoDeposit`] was caused by a stale or otherwise
    /// inconsistent checkpoint, so operators see "checkpoint mismatch" in logs rather
    /// than the misleading "missing L1 info deposit".
    #[error(
        "forkchoice checkpoint mismatch for {label}: reth labeled block {reth_number} ({reth_hash}), checkpoint {checkpoint_number} ({checkpoint_hash})"
    )]
    CheckpointMismatch {
        /// Which labeled head (safe / finalized) the mismatch was observed on.
        label: ForkchoiceCheckpointLabel,
        /// Block number reth returned for the label.
        reth_number: u64,
        /// Block hash reth returned for the label.
        reth_hash: B256,
        /// Block number recorded in the on-disk checkpoint.
        checkpoint_number: u64,
        /// Block hash recorded in the on-disk checkpoint.
        checkpoint_hash: B256,
    },
    /// The walk needs an L2 parent that the execution client does not serve: it answered with
    /// a pruned-history error (EIP-4444 code 4444).
    #[error(
        "L2 history unavailable: the {phase} walk needs block {expected_number} ({parent_hash}), \
         which the execution client does not serve (unsafe L1 origin {unsafe_origin}, safe label \
         present: {safe_label}, finalized label present: {finalized_label})"
    )]
    HistoryUnavailable {
        /// Backward walk phase (`unsafe` or `safe`).
        phase: SyncWalkPhase,
        /// Hash of the parent the walk needs.
        parent_hash: B256,
        /// Number of that parent.
        expected_number: u64,
        /// L1 origin number of the unsafe head the walk measures the window from.
        unsafe_origin: u64,
        /// Whether the execution client reported a safe block other than the genesis fallback.
        safe_label: bool,
        /// Whether the execution client reported a finalized block other than genesis.
        finalized_label: bool,
    },
    /// The pruned-tip binary search could not establish an unpruned upper bound.
    #[error(
        "no unpruned L2 block available for recovery: pruned_block_number={pruned_block_number}, latest_block_number={latest_block_number}"
    )]
    NoUnprunedBlockAvailable {
        /// The labeled block whose body was pruned, triggering the recovery search.
        pruned_block_number: u64,
        /// The reth-reported latest L2 block number at the time of the search.
        latest_block_number: u64,
    },
}
