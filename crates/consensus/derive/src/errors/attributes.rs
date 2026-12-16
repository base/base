//! Error types for the attributes builder.

use alloc::{boxed::Box, string::String};

use alloy_eips::BlockNumHash;
use alloy_primitives::B256;
use base_protocol::BaseTimeUpdateError;
use thiserror::Error;

/// An [`AttributesBuilder`] Error.
///
/// [`AttributesBuilder`]: crate::traits::AttributesBuilder
#[derive(Error, Clone, Debug, PartialEq, Eq)]
pub enum BuilderError {
    /// Mismatched blocks.
    #[error("Block mismatch. Expected {0:?}, got {1:?}")]
    BlockMismatch(BlockNumHash, BlockNumHash),
    /// Mismatched blocks for the start of an Epoch.
    #[error("Block mismatch on epoch reset. Expected {:?}, got {:?}", .0.0, .0.1)]
    BlockMismatchEpochReset(Box<(BlockNumHash, BlockNumHash, B256)>),
    /// [`SystemConfig`] update failed.
    ///
    /// [`SystemConfig`]: base_common_genesis::SystemConfig
    #[error("System config update failed")]
    SystemConfigUpdate,
    /// Broken time invariant between L2 and L1.
    #[error(
        "Time invariant broken. L1 origin: {:?} | Next L2 time: {} | L1 block: {:?} | L1 timestamp {:?}",
        .0.0,
        .0.1,
        .0.2,
        .0.3
    )]
    BrokenTimeInvariant(Box<(BlockNumHash, u64, BlockNumHash, u64)>),
    /// Attributes unavailable.
    #[error("Attributes unavailable")]
    AttributesUnavailable,
    /// The `BaseTime` metadata deposit could not be built.
    #[error(transparent)]
    BaseTimeUpdate(#[from] BaseTimeUpdateError),
    /// A custom error.
    #[error("Error in attributes builder: {0}")]
    Custom(String),
}
