//! Traits for the safe head database.

use alloy_primitives::B256;
use async_trait::async_trait;
use base_protocol::{BlockInfo, L2BlockInfo};

use crate::{SafeDBError, SafeHeadResponse};

/// Write interface called by the derivation actor on safe head changes.
#[async_trait]
pub trait SafeHeadListener: Send + Sync + std::fmt::Debug {
    /// Records that `safe_head` became safe as a result of processing `l1_block`.
    ///
    /// `l1_block` is the **L1 inclusion block** — the L1 block whose data (calldata or blobs)
    /// contained the batch that produced `safe_head`. This is distinct from
    /// `safe_head.l1_origin`, which is the L1 epoch the L2 block references. The inclusion
    /// block is equal to or later than the epoch origin, and is the correct key for answering
    /// "after L1 block N was processed, what was the safe L2 head?"
    ///
    /// Entries at later L1 blocks come from a reorged branch and are removed.
    /// When the inclusion block is unknown, call [`Self::safe_head_reset`] instead.
    async fn safe_head_updated(
        &self,
        safe_head: L2BlockInfo,
        l1_block: BlockInfo,
    ) -> Result<(), SafeDBError>;

    /// Records a safe head whose inclusion block is unknown, such as after an engine reset.
    ///
    /// Removes entries for later or orphaned L2 blocks but keeps an existing entry for this
    /// exact block. Anchors the head at its epoch origin only when no later entry remains, so
    /// a known inclusion is never backdated. When the store can see canonical L1, it also
    /// removes kept entries whose L1 block was reorged out, and returns
    /// [`SafeDBError::L1Unavailable`] without changes when it cannot check them.
    async fn safe_head_reset(&self, reset_safe_head: L2BlockInfo) -> Result<(), SafeDBError>;
}

/// Read interface called by the RPC layer to query historical safe heads.
#[async_trait]
pub trait SafeDBReader: Send + Sync + std::fmt::Debug {
    /// Returns the safe head at or before the given L1 block number.
    async fn safe_head_at_l1(&self, l1_block_num: u64) -> Result<SafeHeadResponse, SafeDBError>;
}

/// Canonical L1 block hashes by number, so a reset can drop entries from a reorged L1 branch.
#[async_trait]
pub trait L1CanonicalHashes: Send + Sync + std::fmt::Debug {
    /// Returns the canonical L1 block hash at `number`, or `None` when the chain has no block
    /// there.
    async fn canonical_l1_hash(
        &self,
        number: u64,
    ) -> Result<Option<B256>, Box<dyn std::error::Error + Send + Sync>>;
}
