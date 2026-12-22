//! Database-backed implementations of [`BaseProofsStore`](crate::BaseProofsStore).
//!
//! This module defines the schema models and storage backends used for storing trie branches,
//! accounts, and storage leaves.

mod models;
pub use models::*;

mod rocksdb;
pub use rocksdb::{
    ProofWindowValue, RocksDbHistoryTable, RocksDbLatestVersionResult, RocksdbAccountCursor,
    RocksdbBatchSession, RocksdbHistoryDeleteBatch, RocksdbHistoryIterator,
    RocksdbPreparedHistoryDeletes, RocksdbPreparedPrune, RocksdbProofsStorage,
    RocksdbProofsStorageOptions, RocksdbPrunePlan, RocksdbReadSnapshot, RocksdbStorageCursor,
    RocksdbTrieCursor, RocksdbVersionedCursor,
};
