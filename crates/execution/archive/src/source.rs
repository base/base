//! Local block data read for export and local node state consulted by archive readers.

use std::sync::Arc;

use alloy_consensus::Header;
use alloy_primitives::{Address, B256, Bytes, U256};
use async_trait::async_trait;
use base_common_consensus::BaseReceipt;

use crate::{
    AccountChange, AccountInfo, ArchiveError, BlockBody, BlockData, BlockVerifier, StorageChange,
};

/// Lowest block each local table still holds (`0` when nothing is pruned).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LocalAvailability {
    /// Headers.
    pub headers: u64,
    /// Bodies (transactions).
    pub bodies: u64,
    /// Receipts.
    pub receipts: u64,
    /// Senders. When pruned, senders are recovered from signatures instead.
    pub senders: u64,
    /// Account changesets.
    pub account_changes: u64,
    /// Storage changesets.
    pub storage_changes: u64,
}

impl LocalAvailability {
    /// Returns the first table, other than senders, that no longer holds `block`.
    pub const fn first_missing(&self, block: u64) -> Option<(&'static str, u64)> {
        if self.headers > block {
            return Some(("headers", self.headers));
        }
        if self.bodies > block {
            return Some(("bodies", self.bodies));
        }
        if self.receipts > block {
            return Some(("receipts", self.receipts));
        }
        if self.account_changes > block {
            return Some(("account changesets", self.account_changes));
        }
        if self.storage_changes > block {
            return Some(("storage changesets", self.storage_changes));
        }
        None
    }
}

/// The node's local block data, read synchronously on the blocking pool for archive export and
/// backfill.
#[cfg_attr(test, mockall::automock)]
pub trait BlockSource: Send + Sync + 'static {
    /// Finalized block number, if any.
    fn finalized_block_number(&self) -> Result<Option<u64>, ArchiveError>;

    /// Lowest block each table still holds.
    fn availability(&self) -> Result<LocalAvailability, ArchiveError>;

    /// Header of block `number`.
    fn header(&self, number: u64) -> Result<Option<Header>, ArchiveError>;

    /// Body of block `number`.
    fn body(&self, number: u64) -> Result<Option<BlockBody>, ArchiveError>;

    /// Receipts of block `number`.
    fn receipts(&self, number: u64) -> Result<Option<Vec<BaseReceipt>>, ArchiveError>;

    /// Senders of block `number`, or `None` when the sender table does not hold them.
    fn senders(&self, number: u64) -> Result<Option<Vec<Address>>, ArchiveError>;

    /// Account before-values of block `number`.
    fn account_changes(&self, number: u64) -> Result<Vec<AccountChange>, ArchiveError>;

    /// Storage before-values of block `number`.
    fn storage_changes(&self, number: u64) -> Result<Vec<StorageChange>, ArchiveError>;

    /// Whether [`Self::load_range`] already verifies every returned block with [`BlockVerifier`].
    ///
    /// Defaults to `false` so local sources are verified by callers such as `SegmentPublisher`.
    /// Pooled remote sources that verify batches before accepting an upstream return `true` to
    /// avoid running ECDSA sender recovery and root hashing twice per block.
    fn verifies_blocks_on_load(&self) -> bool {
        false
    }

    /// Reads consecutive blocks `first..=last`, checking availability before and after the read.
    ///
    /// When `expected_parent` is `Some(hash)`, pooled remote block sources verify that
    /// `blocks[0].header.parent_hash == hash` and fail over to another upstream on mismatch.
    /// Defaults to [`SegmentLoader::load_range`].
    fn load_range(
        &self,
        first: u64,
        last: u64,
        expected_parent: Option<B256>,
    ) -> Result<Vec<BlockData>, ArchiveError> {
        let _ = expected_parent;
        SegmentLoader::load_range(self, first, last)
    }
}

impl BlockSource for Arc<dyn BlockSource> {
    fn finalized_block_number(&self) -> Result<Option<u64>, ArchiveError> {
        (**self).finalized_block_number()
    }

    fn availability(&self) -> Result<LocalAvailability, ArchiveError> {
        (**self).availability()
    }

    fn header(&self, number: u64) -> Result<Option<Header>, ArchiveError> {
        (**self).header(number)
    }

    fn body(&self, number: u64) -> Result<Option<BlockBody>, ArchiveError> {
        (**self).body(number)
    }

    fn receipts(&self, number: u64) -> Result<Option<Vec<BaseReceipt>>, ArchiveError> {
        (**self).receipts(number)
    }

    fn senders(&self, number: u64) -> Result<Option<Vec<Address>>, ArchiveError> {
        (**self).senders(number)
    }

    fn account_changes(&self, number: u64) -> Result<Vec<AccountChange>, ArchiveError> {
        (**self).account_changes(number)
    }

    fn storage_changes(&self, number: u64) -> Result<Vec<StorageChange>, ArchiveError> {
        (**self).storage_changes(number)
    }

    fn verifies_blocks_on_load(&self) -> bool {
        (**self).verifies_blocks_on_load()
    }

    fn load_range(
        &self,
        first: u64,
        last: u64,
        expected_parent: Option<B256>,
    ) -> Result<Vec<BlockData>, ArchiveError> {
        (**self).load_range(first, last, expected_parent)
    }
}

/// Reads bounded block ranges from a [`BlockSource`] while guarding against concurrent pruning.
#[derive(Debug, Clone, Copy, Default)]
pub struct SegmentLoader;

impl SegmentLoader {
    /// Reads blocks `first..=last` with before/after availability checks and signature-recovery
    /// sender fallback, passing each assembled [`BlockData`] to `on_block`.
    ///
    /// Returning an error from `on_block` aborts loading immediately so callers can enforce
    /// cancellation or incremental wire-size caps without buffering the full range.
    ///
    /// **Commit contract:** changesets have no header commitment, so concurrent pruning during the
    /// read is detected only by the post-read availability check after the loop completes. Callers
    /// must keep `on_block` output buffered or uncommitted until `for_each_block` returns `Ok(())`.
    pub fn for_each_block<B, F>(
        source: &B,
        first: u64,
        last: u64,
        mut on_block: F,
    ) -> Result<(), ArchiveError>
    where
        B: BlockSource + ?Sized,
        F: FnMut(BlockData) -> Result<(), ArchiveError>,
    {
        Self::check_available(&source.availability()?, first)?;
        let missing = |table: &'static str, block: u64| -> ArchiveError {
            match source.availability().and_then(|avail| Self::check_available(&avail, block)) {
                Err(err) => err,
                Ok(()) => {
                    ArchiveError::Local { reason: format!("{table} for block {block} is missing") }
                }
            }
        };
        for number in first..=last {
            let header = source.header(number)?.ok_or_else(|| missing("headers", number))?;
            let body = source.body(number)?.ok_or_else(|| missing("bodies", number))?;
            let receipts = source.receipts(number)?.ok_or_else(|| missing("receipts", number))?;
            let senders = match source.senders(number)? {
                Some(senders) if senders.len() == body.transactions.len() => senders,
                _ => BlockVerifier::recover_senders(number, &body.transactions)?,
            };
            on_block(BlockData {
                header,
                body,
                senders,
                receipts,
                account_changes: source.account_changes(number)?,
                storage_changes: source.storage_changes(number)?,
            })?;
        }
        Self::check_available(&source.availability()?, first)?;
        Ok(())
    }

    /// Reads blocks `first..=last`, checking availability before and after the read. Senders
    /// are recovered from signatures when absent from the sender table.
    pub fn load_range<B: BlockSource + ?Sized>(
        source: &B,
        first: u64,
        last: u64,
    ) -> Result<Vec<BlockData>, ArchiveError> {
        let mut blocks = Vec::with_capacity(last.saturating_sub(first).saturating_add(1) as usize);
        Self::for_each_block(source, first, last, |block| {
            blocks.push(block);
            Ok(())
        })?;
        Ok(blocks)
    }

    /// Fails with [`ArchiveError::LocalDataPruned`] when any required table no longer holds
    /// `block`.
    pub const fn check_available(
        availability: &LocalAvailability,
        block: u64,
    ) -> Result<(), ArchiveError> {
        match availability.first_missing(block) {
            Some((table, earliest)) => {
                Err(ArchiveError::LocalDataPruned { table, block, earliest })
            }
            None => Ok(()),
        }
    }
}

/// The node's state and canonical chain, consulted by archive readers for answers delegated to
/// the node (state at the archive head, bytecode, canonical hashes).
#[cfg_attr(test, mockall::automock)]
#[async_trait]
pub trait NodeState: Send + Sync + 'static {
    /// Canonical hash of block `number`, if the node still holds its header.
    async fn canonical_hash(&self, number: u64) -> Result<Option<B256>, ArchiveError>;

    /// Account state at the end of block `block`.
    async fn account_at(
        &self,
        block: u64,
        address: Address,
    ) -> Result<Option<AccountInfo>, ArchiveError>;

    /// Storage slot at the end of block `block`.
    async fn storage_at(
        &self,
        block: u64,
        address: Address,
        slot: B256,
    ) -> Result<U256, ArchiveError>;

    /// Bytecode with hash `code_hash`; bytecodes are never pruned.
    async fn bytecode(&self, code_hash: B256) -> Result<Option<Bytes>, ArchiveError>;
}

#[async_trait]
impl NodeState for Arc<dyn NodeState> {
    async fn canonical_hash(&self, number: u64) -> Result<Option<B256>, ArchiveError> {
        (**self).canonical_hash(number).await
    }

    async fn account_at(
        &self,
        block: u64,
        address: Address,
    ) -> Result<Option<AccountInfo>, ArchiveError> {
        (**self).account_at(block, address).await
    }

    async fn storage_at(
        &self,
        block: u64,
        address: Address,
        slot: B256,
    ) -> Result<U256, ArchiveError> {
        (**self).storage_at(block, address, slot).await
    }

    async fn bytecode(&self, code_hash: B256) -> Result<Option<Bytes>, ArchiveError> {
        (**self).bytecode(code_hash).await
    }
}
