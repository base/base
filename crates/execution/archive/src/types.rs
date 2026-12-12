//! Canonical chain-history domain types shared across archive backends and RPC handlers.

use alloy_consensus::Header;
use alloy_eips::eip4895::Withdrawals;
use alloy_primitives::{Address, B256, Log, U256};
use base_common_consensus::{BaseReceipt, BaseTxEnvelope};
use tracing::warn;

use crate::{ArchiveError, ArchiveMetrics};

/// Account fields stored in and served from historical archives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccountInfo {
    /// Account nonce.
    pub nonce: u64,
    /// Account balance.
    pub balance: U256,
    /// Bytecode hash, `KECCAK_EMPTY` for accounts without code.
    pub code_hash: B256,
}

/// An account's state before a block modified it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccountChange {
    /// Account address.
    pub address: Address,
    /// Value before the block, or `None` if the account did not exist.
    pub before: Option<AccountInfo>,
}

/// A storage slot's state before a block modified it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageChange {
    /// Contract address.
    pub address: Address,
    /// Storage slot key.
    pub slot: B256,
    /// Value before the block.
    pub before: U256,
}

/// Canonical block body (transactions and optional post-Canyon withdrawals).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlockBody {
    /// Transactions in block order.
    pub transactions: Vec<BaseTxEnvelope>,
    /// Withdrawals, as stored by the node (`None` before Canyon, empty list after).
    pub withdrawals: Option<Withdrawals>,
}

/// Full canonical data for one block, produced by a [`crate::BlockSource`] for archival export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockData {
    /// Block header.
    pub header: Header,
    /// Block body.
    pub body: BlockBody,
    /// Recovered sender of each transaction.
    pub senders: Vec<Address>,
    /// Receipt of each transaction.
    pub receipts: Vec<BaseReceipt>,
    /// Account before-values, in any order.
    pub account_changes: Vec<AccountChange>,
    /// Storage before-values, in any order.
    pub storage_changes: Vec<StorageChange>,
}

impl BlockData {
    /// Block number.
    pub const fn number(&self) -> u64 {
        self.header.number
    }

    /// Canonical block hash computed from the header.
    pub fn hash(&self) -> B256 {
        self.header.hash_slow()
    }
}

/// A cryptographically verified block served by a [`crate::HistoryReader`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivedBlock {
    /// Canonical block hash.
    pub hash: B256,
    /// Verified header.
    pub header: Header,
    /// Verified body.
    pub body: BlockBody,
    /// Verified receipts.
    pub receipts: Vec<BaseReceipt>,
    /// Verified senders.
    pub senders: Vec<Address>,
}

/// A cryptographically verified transaction and its block position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivedTransaction {
    /// Block number.
    pub block_number: u64,
    /// Canonical block hash.
    pub block_hash: B256,
    /// Transaction index within the block.
    pub index: u32,
    /// Verified block header.
    pub header: Header,
    /// Verified transaction envelope.
    pub transaction: BaseTxEnvelope,
}

/// A log query over `[from, to]`. An empty address list or topic position acts as a wildcard.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogFilter {
    /// First block (inclusive).
    pub from: u64,
    /// Last block (inclusive).
    pub to: u64,
    /// Addresses, any of which matches.
    pub addresses: Vec<Address>,
    /// Topic alternatives per position.
    pub topics: [Vec<B256>; 4],
}

impl LogFilter {
    /// Whether `log` matches the filter exactly.
    pub fn matches(&self, log: &Log) -> bool {
        if !self.addresses.is_empty() && !self.addresses.contains(&log.address) {
            return false;
        }
        self.topics.iter().enumerate().all(|(position, alternatives)| {
            alternatives.is_empty()
                || log.topics().get(position).is_some_and(|topic| alternatives.contains(topic))
        })
    }

    /// Whether the filter has no address or topic constraint.
    pub fn is_wildcard(&self) -> bool {
        self.addresses.is_empty() && self.topics.iter().all(Vec::is_empty)
    }

    /// Total address plus topic alternatives.
    pub fn alternatives(&self) -> usize {
        self.addresses.len() + self.topics.iter().map(Vec::len).sum::<usize>()
    }
}

/// A verified log with its block and transaction coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivedLog {
    /// Block number.
    pub block_number: u64,
    /// Canonical block hash.
    pub block_hash: B256,
    /// Block timestamp in seconds.
    pub block_timestamp: u64,
    /// `BaseTime` millisecond timestamp, when the block carries one.
    pub block_timestamp_ms: Option<u64>,
    /// Transaction hash.
    pub transaction_hash: B256,
    /// Transaction index within the block.
    pub transaction_index: u64,
    /// Log index within the block.
    pub log_index: u64,
    /// Matching log payload.
    pub log: Log,
}

/// Outcome of an archive lookup addressed by a hash the node could not resolve locally.
#[derive(Debug)]
pub enum HashLookup<T> {
    /// The archive holds the verified answer.
    Found(T),
    /// The archive verifiably does not contain the hash.
    Miss,
    /// The backend failed transiently before the hash resolved: keep the node's answer (`null`).
    Unresolved(ArchiveError),
    /// The hash resolved (or the backend returned invalid data) and serving failed: EIP-4444.
    Failed(ArchiveError),
}

impl<T> HashLookup<T> {
    /// Classifies a hash-addressed lookup; `resolved` indicates whether a valid locator decoded
    /// before an error occurred.
    pub fn classify(outcome: Result<Option<T>, ArchiveError>, resolved: bool) -> Self {
        match outcome {
            Ok(Some(found)) => Self::Found(found),
            Ok(None) => Self::Miss,
            Err(err) if !resolved && err.is_transient() => {
                ArchiveMetrics::hash_fallbacks().increment(1);
                warn!(error = %err, "archive unavailable for hash lookup; keeping local null");
                Self::Unresolved(err)
            }
            Err(err) => Self::Failed(err),
        }
    }
}
