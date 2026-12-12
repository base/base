//! Read-side archive backend traits.

use std::{fmt, sync::Arc, time::Instant};

use alloy_consensus::Header;
use alloy_primitives::{Address, B256, Bytes, U256};
use async_trait::async_trait;
use base_common_consensus::BaseReceipt;
use tracing::warn;

use crate::{
    AccountInfo, ArchiveError, ArchiveMetrics, ArchivedBlock, ArchivedLog, BlockBody, HashLookup,
    LogFilter,
};

/// Pinned historical state session for one EVM execution (such as `eth_call` or `debug_trace*`)
/// at the end of a specific archived block.
///
/// Backends hold any storage-specific request snapshot, prefetch window, and per-execution
/// memoization behind this trait so the node execution layer stays backend-agnostic.
#[async_trait]
pub trait ArchiveStateSession: Send + Sync + fmt::Debug + 'static {
    /// Reads the account state of `address` at this session's block.
    async fn account(&self, address: Address) -> Result<Option<AccountInfo>, ArchiveError>;

    /// Reads storage slot `key` of `address` at this session's block.
    async fn storage(&self, address: Address, key: B256) -> Result<U256, ArchiveError>;

    /// Concludes the session with the execution's `outcome` (checking retention prune races and
    /// recording backend metrics).
    async fn conclude(&self, outcome: Result<(), ArchiveError>) -> Result<(), ArchiveError>;

    /// Records metrics when an execution was aborted or dropped before [`Self::conclude`]
    /// finished (for example on deadline timeout or client disconnect).
    fn record_aborted(&self, first_failure: Option<&ArchiveError>) {
        if let Some(ArchiveError::Unavailable { domain, reason }) = first_failure {
            ArchiveMetrics::faults(domain.name()).increment(1);
            warn!(domain = domain.name(), reason = %reason, "archive answer rejected");
        }
    }

    /// Returns `true` if this session supports speculative read-ahead warming.
    fn supports_speculation(&self) -> bool {
        false
    }

    /// Populates any bulk prefetch window before Pass 1 of speculative execution begins so
    /// prefetched keys resolve directly via [`Self::known_account`] / [`Self::known_storage`]
    /// without spawning redundant speculative read tasks or consuming key caps.
    async fn prepare_speculation(&self) {}

    /// Returns an already-resolved account value for `address` without doing I/O, if known.
    fn known_account(&self, _address: Address) -> Option<Option<AccountInfo>> {
        None
    }

    /// Returns an already-resolved storage slot value for `(address, key)` without doing I/O, if
    /// known.
    fn known_storage(&self, _address: Address, _key: B256) -> Option<U256> {
        None
    }

    /// Warms `(address, slot)` into this session's cache ahead of the main execution, recording
    /// [`ArchiveMetrics::speculative_reads`] or [`ArchiveMetrics::speculative_reads_unneeded`].
    async fn warm_key(&self, _address: Address, _slot: Option<B256>) {}
}

/// Verified historical chain reader implemented by external archive backends (for example
/// Exoware KV/range storage or an R2/SlateDB object store).
#[async_trait]
pub trait HistoryReader: Send + Sync + fmt::Debug + 'static {
    /// Loads and cryptographically verifies archived block `number` with receipts and senders.
    async fn block(&self, number: u64) -> Result<ArchivedBlock, ArchiveError>;

    /// Loads and verifies consecutive archived blocks `from..=to` with headers, bodies, and
    /// receipts (used by `eth_feeHistory`).
    async fn blocks_with_receipts(
        &self,
        from: u64,
        to: u64,
    ) -> Result<Vec<(Header, BlockBody, Vec<BaseReceipt>)>, ArchiveError>;

    /// Locates transaction `hash` in the archive and loads its verified block and tx index.
    async fn transaction_by_hash(&self, hash: B256) -> HashLookup<(ArchivedBlock, usize)>;

    /// Locates transaction `hash` and returns `(block_number, block_hash, tx_index)`.
    ///
    /// Backends that can locate and verify a transaction without reading receipts override this
    /// to avoid receipt I/O on transaction-tracing paths.
    async fn transaction_location(&self, hash: B256) -> HashLookup<(u64, B256, u64)> {
        match self.transaction_by_hash(hash).await {
            HashLookup::Found((block, index)) => {
                HashLookup::Found((block.header.number, block.hash, index as u64))
            }
            HashLookup::Miss => HashLookup::Miss,
            HashLookup::Unresolved(err) => HashLookup::Unresolved(err),
            HashLookup::Failed(err) => HashLookup::Failed(err),
        }
    }

    /// Reads verified logs matching `filter`, failing with [`ArchiveError::TooManyLogs`] if
    /// `max_logs` is exceeded.
    async fn logs(
        &self,
        filter: &LogFilter,
        max_logs: Option<usize>,
    ) -> Result<Vec<ArchivedLog>, ArchiveError>;

    /// Reads account state of `address` at the end of archived block `block`.
    async fn account_at(
        &self,
        address: Address,
        block: u64,
    ) -> Result<Option<AccountInfo>, ArchiveError>;

    /// Reads storage slot `key` of `address` at the end of archived block `block`.
    async fn storage_at(
        &self,
        address: Address,
        key: B256,
        block: u64,
    ) -> Result<U256, ArchiveError>;

    /// Reads bytecode of `address` at the end of archived block `block`.
    async fn code_at(&self, address: Address, block: u64) -> Result<Bytes, ArchiveError>;

    /// Opens a pinned [`ArchiveStateSession`] at the end of archived block `number`, verifying
    /// its canonical header hash equals `hash` before `deadline`.
    async fn open_state(
        &self,
        number: u64,
        hash: B256,
        deadline: Instant,
    ) -> Result<Arc<dyn ArchiveStateSession>, ArchiveError>;
}
