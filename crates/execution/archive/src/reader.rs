//! Read-side archive backend trait.

use std::fmt;

use alloy_consensus::Header;
use alloy_primitives::{Address, B256, Bytes, U256};
use async_trait::async_trait;
use base_common_consensus::BaseReceipt;

use crate::{
    AccountInfo, ArchiveError, ArchivedBlock, ArchivedLog, BlockBody, HashLookup, LogFilter,
};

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
}
