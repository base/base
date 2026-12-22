//! The redb-backed safe head database.
//!
//! # Persistence and crash safety
//!
//! [redb] provides ACID guarantees for single-process access: each write
//! transaction is fully atomic on [`commit`]. An unclean shutdown (crash, kill
//! signal) in the middle of a write transaction leaves the database in its
//! pre-transaction state — no corruption, no partial writes. No manual recovery
//! is required after a restart.
//!
//! **Multi-process safety**: redb does not provide cross-process file locking.
//! Only one node instance must open a given database file at a time. Running two
//! node processes against the same `safedb` path results in undefined behaviour
//! and likely data corruption.
//!
//! # Encoding
//!
//! The table key is the **L1 block number** (`u64`). The value is a 72-byte
//! packed record:
//!
//! ```text
//! [ L1 hash (32) | L2 hash (32) | L2 number BE (8) ]
//! ```
//!
//! L1 hash is stored alongside the L1 number (its natural key) to avoid a
//! secondary L1 lookup in the RPC read path.
//!
//! [`commit`]: redb::WriteTransaction::commit

use std::{error::Error, path::Path, sync::Arc};

use alloy_eips::BlockNumHash;
use alloy_primitives::B256;
use async_trait::async_trait;
use base_protocol::{BlockInfo, L2BlockInfo};
use redb::{Database, ReadableTable, TableDefinition};

use crate::{SafeDBError, SafeDBReader, SafeHeadListener, SafeHeadResponse};

/// Table mapping L1 block number to (L1 hash || L2 hash || L2 number).
const SAFE_HEADS: TableDefinition<'_, u64, &[u8; 72]> = TableDefinition::new("safe_heads");

/// A persistent safe head database backed by [redb].
#[derive(Debug, Clone)]
pub struct SafeDB {
    /// The underlying redb database.
    db: Arc<Database>,
}

impl SafeDB {
    /// Opens (or creates) the safe head database at the given path.
    ///
    /// If the parent directory does not exist it is created automatically.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, SafeDBError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                SafeDBError::Database(format!("failed to create database directory: {e}"))
            })?;
        }
        let db = Database::create(path).map_err(|e| SafeDBError::Database(e.to_string()))?;

        // Ensure the table exists.
        let txn = db.begin_write().map_err(|e| SafeDBError::Database(e.to_string()))?;
        txn.open_table(SAFE_HEADS).map_err(|e| SafeDBError::Database(e.to_string()))?;
        txn.commit().map_err(|e| SafeDBError::Database(e.to_string()))?;

        Ok(Self { db: Arc::new(db) })
    }

    /// Encodes an L1 hash, L2 hash, and L2 number into a 72-byte value.
    ///
    /// Layout: `[L1 hash: 0-31 | L2 hash: 32-63 | L2 number BE: 64-71]`
    ///
    /// Invariant: `l1_hash` must be the hash of the L1 block whose number is
    /// used as the table key. Callers are responsible for maintaining this.
    fn encode_value(l1_hash: B256, l2_hash: B256, l2_number: u64) -> [u8; 72] {
        let mut buf = [0u8; 72];
        buf[..32].copy_from_slice(l1_hash.as_ref());
        buf[32..64].copy_from_slice(l2_hash.as_ref());
        buf[64..72].copy_from_slice(&l2_number.to_be_bytes());
        buf
    }

    /// Decodes a 72-byte value into (L1 hash, L2 hash, L2 number).
    fn decode_value(bytes: &[u8; 72]) -> (B256, B256, u64) {
        let l1_hash = B256::from_slice(&bytes[..32]);
        let l2_hash = B256::from_slice(&bytes[32..64]);
        let l2_number = u64::from_be_bytes(bytes[64..72].try_into().expect("8 bytes"));
        (l1_hash, l2_hash, l2_number)
    }
}

#[async_trait]
impl SafeHeadListener for SafeDB {
    async fn safe_head_updated(
        &self,
        safe_head: L2BlockInfo,
        l1_block: BlockInfo,
    ) -> Result<(), SafeDBError> {
        let db = Arc::clone(&self.db);
        let value = Self::encode_value(
            l1_block.hash,
            safe_head.block_info.hash,
            safe_head.block_info.number,
        );
        let l1_number = l1_block.number;
        let l1_hash = l1_block.hash;
        let l2_number = safe_head.block_info.number;
        let l2_hash = safe_head.block_info.hash;

        tokio::task::spawn_blocking(move || -> Result<(), Box<dyn Error + Send + Sync>> {
            let txn = db.begin_write()?;
            {
                let mut table = txn.open_table(SAFE_HEADS)?;
                table.insert(l1_number, &value)?;
            }
            txn.commit()?;

            tracing::debug!(
                l1_number,
                l1_hash = %l1_hash,
                l2_number,
                l2_hash = %l2_hash,
                "recorded safe head",
            );

            Ok(())
        })
        .await
        .map_err(|e| SafeDBError::Database(format!("blocking task panicked: {e}")))?
        .map_err(|e| SafeDBError::Database(e.to_string()))
    }

    async fn safe_head_reset(&self, reset_safe_head: L2BlockInfo) -> Result<(), SafeDBError> {
        let db = Arc::clone(&self.db);

        tokio::task::spawn_blocking(move || -> Result<(), Box<dyn Error + Send + Sync>> {
            let txn = db.begin_write()?;
            let entries_deleted: usize = {
                let mut table = txn.open_table(SAFE_HEADS)?;

                // Forward-scan from reset_origin to find the first entry whose L2 number
                // is >= the reset target. Stops at the boundary without materialising the
                // whole tail — important on long-running nodes where the range can be large.
                //
                // Monotonicity assumption: L2 block numbers increase monotonically with L1
                // block numbers in the DB. The scan stops at the first entry that meets the
                // threshold; everything from that key onward is at-or-above the target.
                let mut boundary: Option<(u64, B256)> = None;
                for entry in table.range(reset_safe_head.l1_origin.number..)? {
                    let entry = entry?;
                    let (l1_hash, _, l2_number) = Self::decode_value(entry.1.value());
                    if l2_number >= reset_safe_head.block_info.number {
                        boundary = Some((entry.0.value(), l1_hash));
                        break;
                    }
                }

                match boundary {
                    Some((boundary_l1_num, boundary_l1_hash)) => {
                        let has_prev_entry =
                            table.range(..boundary_l1_num)?.next_back().transpose()?.is_some();

                        // Collect only the u64 keys to delete (8 bytes each, not the full
                        // 72-byte values) from boundary_l1_num onward.
                        let keys_to_delete: Vec<u64> = table
                            .range(boundary_l1_num..)?
                            .map(|e| e.map(|e| e.0.value()))
                            .collect::<Result<_, _>>()?;
                        let deleted = keys_to_delete.len();
                        for key in keys_to_delete {
                            table.remove(key)?;
                        }

                        // Re-anchor at the boundary entry's real L1 inclusion block only when an
                        // earlier entry exists. If resetting at or before the first recorded entry,
                        // we cannot know which L1 block made the reset head safe, so leave it
                        // unrecorded rather than fabricating an entry (matches op-node and kona).
                        if has_prev_entry {
                            let value = Self::encode_value(
                                boundary_l1_hash,
                                reset_safe_head.block_info.hash,
                                reset_safe_head.block_info.number,
                            );
                            table.insert(boundary_l1_num, &value)?;
                        }
                        deleted
                    }
                    None => {
                        // Every entry in the range `[reset_origin..]` has an L2 number
                        // *below* the reset target, meaning there is nothing to truncate.
                        // Note: entries before `reset_origin` are unaffected regardless.
                        0
                    }
                }
            };
            txn.commit()?;

            tracing::debug!(
                l1_origin = reset_safe_head.l1_origin.number,
                l2_number = reset_safe_head.block_info.number,
                l2_hash = %reset_safe_head.block_info.hash,
                entries_deleted,
                was_noop = entries_deleted == 0,
                "reset safe head",
            );

            Ok(())
        })
        .await
        .map_err(|e| SafeDBError::Database(format!("blocking task panicked: {e}")))?
        .map_err(|e| SafeDBError::Database(e.to_string()))
    }

    async fn last_entry(&self) -> Result<SafeHeadResponse, SafeDBError> {
        let db = Arc::clone(&self.db);

        tokio::task::spawn_blocking(
            move || -> Result<Option<SafeHeadResponse>, Box<dyn Error + Send + Sync>> {
                let txn = db.begin_read()?;
                let table = txn.open_table(SAFE_HEADS)?;
                let entry = table.range::<u64>(..)?.next_back().transpose()?;
                match entry {
                    Some(guard) => {
                        let l1_number = guard.0.value();
                        let (l1_hash, l2_hash, l2_number) = Self::decode_value(guard.1.value());
                        Ok(Some(SafeHeadResponse {
                            l1_block: BlockNumHash { number: l1_number, hash: l1_hash },
                            safe_head: BlockNumHash { number: l2_number, hash: l2_hash },
                        }))
                    }
                    None => Ok(None),
                }
            },
        )
        .await
        .map_err(|e| SafeDBError::Database(format!("blocking task panicked: {e}")))?
        .map_err(|e| SafeDBError::Database(e.to_string()))?
        .ok_or(SafeDBError::NotFound)
    }

    async fn clear(&self) -> Result<(), SafeDBError> {
        let db = Arc::clone(&self.db);

        tokio::task::spawn_blocking(move || -> Result<(), Box<dyn Error + Send + Sync>> {
            let txn = db.begin_write()?;
            let entries_deleted: usize = {
                let mut table = txn.open_table(SAFE_HEADS)?;
                let keys_to_delete: Vec<u64> = table
                    .range::<u64>(..)?
                    .map(|e| e.map(|e| e.0.value()))
                    .collect::<Result<_, _>>()?;
                let deleted = keys_to_delete.len();
                for key in keys_to_delete {
                    table.remove(key)?;
                }
                deleted
            };
            txn.commit()?;
            tracing::debug!(entries_deleted, "cleared safe head db");
            Ok(())
        })
        .await
        .map_err(|e| SafeDBError::Database(format!("blocking task panicked: {e}")))?
        .map_err(|e| SafeDBError::Database(e.to_string()))
    }
}

#[async_trait]
impl SafeDBReader for SafeDB {
    async fn safe_head_at_l1(&self, l1_block_num: u64) -> Result<SafeHeadResponse, SafeDBError> {
        let db = Arc::clone(&self.db);

        tokio::task::spawn_blocking(
            move || -> Result<Option<SafeHeadResponse>, Box<dyn Error + Send + Sync>> {
                let txn = db.begin_read()?;
                let table = txn.open_table(SAFE_HEADS)?;

                // Find the highest entry at or before l1_block_num.
                let entry = table.range(..=l1_block_num)?.next_back().transpose()?;

                match entry {
                    Some(guard) => {
                        let l1_number = guard.0.value();
                        let (l1_hash, l2_hash, l2_number) = Self::decode_value(guard.1.value());
                        Ok(Some(SafeHeadResponse {
                            l1_block: BlockNumHash { number: l1_number, hash: l1_hash },
                            safe_head: BlockNumHash { number: l2_number, hash: l2_hash },
                        }))
                    }
                    None => Ok(None),
                }
            },
        )
        .await
        .map_err(|e| SafeDBError::Database(format!("blocking task panicked: {e}")))?
        .map_err(|e| SafeDBError::Database(e.to_string()))?
        .ok_or(SafeDBError::NotFound)
    }
}

#[cfg(test)]
mod tests {
    use alloy_eips::BlockNumHash;
    use alloy_primitives::B256;
    use base_protocol::{BlockInfo, L2BlockInfo};

    use super::*;
    use crate::DisabledSafeDB;

    /// Helper to create a [`BlockInfo`] for testing.
    fn block_info(hash: u8, number: u64) -> BlockInfo {
        BlockInfo {
            hash: B256::from([hash; 32]),
            number,
            parent_hash: B256::ZERO,
            timestamp: number * 12,
        }
    }

    /// Helper to create an [`L2BlockInfo`] for testing.
    fn l2_block_info(
        hash: u8,
        number: u64,
        l1_origin_hash: u8,
        l1_origin_number: u64,
    ) -> L2BlockInfo {
        L2BlockInfo {
            block_info: BlockInfo {
                hash: B256::from([hash; 32]),
                number,
                parent_hash: B256::ZERO,
                timestamp: number * 2,
            },
            l1_origin: BlockNumHash {
                number: l1_origin_number,
                hash: B256::from([l1_origin_hash; 32]),
            },
            seq_num: 0,
        }
    }

    #[tokio::test]
    async fn test_safe_head_at_l1_returns_highest_at_or_before() {
        let dir = tempfile::tempdir().unwrap();
        let db = SafeDB::open(dir.path().join("test.redb")).unwrap();

        // Insert entries at L1 blocks 100, 200, 300.
        db.safe_head_updated(l2_block_info(0xAA, 1000, 0x01, 100), block_info(0x01, 100))
            .await
            .unwrap();
        db.safe_head_updated(l2_block_info(0xBB, 2000, 0x02, 200), block_info(0x02, 200))
            .await
            .unwrap();
        db.safe_head_updated(l2_block_info(0xCC, 3000, 0x03, 300), block_info(0x03, 300))
            .await
            .unwrap();

        // Query at 150 — should return the entry at 100.
        let resp = db.safe_head_at_l1(150).await.unwrap();
        assert_eq!(resp.l1_block.number, 100);
        assert_eq!(resp.safe_head.number, 1000);

        // Query at 200 — should return the entry at 200 exactly.
        let resp = db.safe_head_at_l1(200).await.unwrap();
        assert_eq!(resp.l1_block.number, 200);
        assert_eq!(resp.safe_head.number, 2000);

        // Query at 999 — should return the entry at 300.
        let resp = db.safe_head_at_l1(999).await.unwrap();
        assert_eq!(resp.l1_block.number, 300);
        assert_eq!(resp.safe_head.number, 3000);
    }

    #[tokio::test]
    async fn test_safe_head_at_l1_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let db = SafeDB::open(dir.path().join("test.redb")).unwrap();

        // Empty DB should return NotFound.
        let err = db.safe_head_at_l1(100).await.unwrap_err();
        assert!(matches!(err, SafeDBError::NotFound));

        // Insert at L1=200, query at L1=100 should still be NotFound.
        db.safe_head_updated(l2_block_info(0xAA, 1000, 0x01, 200), block_info(0x01, 200))
            .await
            .unwrap();
        let err = db.safe_head_at_l1(100).await.unwrap_err();
        assert!(matches!(err, SafeDBError::NotFound));
    }

    #[tokio::test]
    async fn test_truncate_on_reset() {
        let dir = tempfile::tempdir().unwrap();
        let db = SafeDB::open(dir.path().join("test.redb")).unwrap();

        // Insert entries at L1=100 (L2=1000), L1=200 (L2=2000), L1=300 (L2=3000).
        db.safe_head_updated(l2_block_info(0xAA, 1000, 0x01, 100), block_info(0x01, 100))
            .await
            .unwrap();
        db.safe_head_updated(l2_block_info(0xBB, 2000, 0x02, 200), block_info(0x02, 200))
            .await
            .unwrap();
        db.safe_head_updated(l2_block_info(0xCC, 3000, 0x03, 300), block_info(0x03, 300))
            .await
            .unwrap();

        // Reset to L2=1500 with L1 origin at 200.
        // This should find the entry at L1=200 (L2=2000 >= 1500), delete entries at 200 and 300,
        // and re-write L1=200 with the reset values.
        let reset = l2_block_info(0xDD, 1500, 0x02, 200);
        db.safe_head_reset(reset).await.unwrap();

        // Entry at L1=100 should still exist.
        let resp = db.safe_head_at_l1(100).await.unwrap();
        assert_eq!(resp.safe_head.number, 1000);

        // Entry at L1=200 should now point to the reset safe head.
        let resp = db.safe_head_at_l1(200).await.unwrap();
        assert_eq!(resp.safe_head.number, 1500);
        assert_eq!(resp.safe_head.hash, B256::from([0xDD; 32]));

        // Entry at L1=300 should be gone; querying 300 returns the reset entry at 200.
        let resp = db.safe_head_at_l1(300).await.unwrap();
        assert_eq!(resp.l1_block.number, 200);
        assert_eq!(resp.safe_head.number, 1500);
    }

    #[tokio::test]
    async fn test_truncate_on_reset_before_first_entry() {
        let dir = tempfile::tempdir().unwrap();
        let db = SafeDB::open(dir.path().join("test.redb")).unwrap();

        // Insert at L1=100 (L2=1000).
        db.safe_head_updated(l2_block_info(0xAA, 1000, 0x01, 100), block_info(0x01, 100))
            .await
            .unwrap();

        // Reset to L2=500 with L1 origin at 50 — before any recorded entry.
        // The entry at L1=100 has L2=1000 >= 500 and has no preceding entry, so it is deleted
        // without fabricating a synthetic anchor (matching op-node and kona).
        let reset = l2_block_info(0xDD, 500, 0x05, 50);
        db.safe_head_reset(reset).await.unwrap();

        assert!(matches!(db.safe_head_at_l1(50).await, Err(SafeDBError::NotFound)));
        assert!(matches!(db.safe_head_at_l1(100).await, Err(SafeDBError::NotFound)));
    }

    #[tokio::test]
    async fn test_truncate_on_reset_after_last_entry() {
        let dir = tempfile::tempdir().unwrap();
        let db = SafeDB::open(dir.path().join("test.redb")).unwrap();

        // Insert at L1=100 (L2=1000).
        db.safe_head_updated(l2_block_info(0xAA, 1000, 0x01, 100), block_info(0x01, 100))
            .await
            .unwrap();

        // Reset to L2=2000 with L1 origin at 200 — after all entries.
        // No entries have L2 >= 2000 in the range [200..], so this is a no-op.
        let reset = l2_block_info(0xDD, 2000, 0x02, 200);
        db.safe_head_reset(reset).await.unwrap();

        // Original entry should still exist.
        let resp = db.safe_head_at_l1(100).await.unwrap();
        assert_eq!(resp.safe_head.number, 1000);
        assert_eq!(resp.safe_head.hash, B256::from([0xAA; 32]));
    }

    /// Verify that a reset whose L1 origin falls in a **gap** between two stored
    /// entries re-anchors at the boundary entry's real L1 inclusion block rather than
    /// inserting a synthetic entry at `l1_origin`.
    ///
    /// Setup: entries at L1=100 (L2=1000) and L1=300 (L2=3000).
    /// Reset:  L1 origin=150, L2 target=1500.
    ///
    /// Expected: entry at L1=100 is unchanged (so queries at 150 and 200 resolve to 100);
    /// entry at L1=300 is updated in place to L2=1500 while preserving L1=300's hash.
    #[tokio::test]
    async fn test_reset_reanchors_at_boundary_inclusion_block() {
        let dir = tempfile::tempdir().unwrap();
        let db = SafeDB::open(dir.path().join("test.redb")).unwrap();

        db.safe_head_updated(l2_block_info(0xAA, 1000, 0x01, 100), block_info(0x01, 100))
            .await
            .unwrap();
        db.safe_head_updated(l2_block_info(0xCC, 3000, 0x03, 300), block_info(0x03, 300))
            .await
            .unwrap();

        // Reset with L1 origin in the gap (150) and L2 target between entries (1500).
        let reset = l2_block_info(0xDD, 1500, 0x02, 150);
        db.safe_head_reset(reset).await.unwrap();

        // Entry at L1=100 is untouched.
        let resp = db.safe_head_at_l1(100).await.unwrap();
        assert_eq!(resp.l1_block.number, 100);
        assert_eq!(resp.safe_head.number, 1000);

        // Querying L1=150 or L1=200 still resolves to L1=100 (no synthetic entry at 150).
        let resp = db.safe_head_at_l1(150).await.unwrap();
        assert_eq!(resp.l1_block.number, 100);
        assert_eq!(resp.safe_head.number, 1000);

        let resp = db.safe_head_at_l1(200).await.unwrap();
        assert_eq!(resp.l1_block.number, 100);
        assert_eq!(resp.safe_head.number, 1000);

        // Boundary entry at L1=300 keeps its inclusion block hash and records L2=1500.
        let resp = db.safe_head_at_l1(300).await.unwrap();
        assert_eq!(resp.l1_block.number, 300);
        assert_eq!(resp.l1_block.hash, B256::from([0x03; 32]));
        assert_eq!(resp.safe_head.number, 1500);
        assert_eq!(resp.safe_head.hash, B256::from([0xDD; 32]));
    }

    /// Regression test for IMMF-1462: under normal batcher lag (`inclusion > l1_origin`),
    /// resetting to an existing safe head must re-anchor at its inclusion block rather than its
    /// earlier `l1_origin`, keeping `SAFE_HEADS` monotonic.
    #[tokio::test]
    async fn test_reset_preserves_monotonicity_under_batcher_lag() {
        let dir = tempfile::tempdir().unwrap();
        let db = SafeDB::open(dir.path().join("test.redb")).unwrap();

        // L2 950 (origin 98) included at L1 102
        // L2 1000 (origin 100) included at L1 105
        // L2 1010 (origin 101) included at L1 106
        db.safe_head_updated(l2_block_info(0xAA, 950, 0x98, 98), block_info(0x66, 102))
            .await
            .unwrap();
        db.safe_head_updated(l2_block_info(0xBB, 1000, 0x64, 100), block_info(0x69, 105))
            .await
            .unwrap();
        db.safe_head_updated(l2_block_info(0xCC, 1010, 0x65, 101), block_info(0x6A, 106))
            .await
            .unwrap();

        // Reset to L2 1000 whose l1_origin (100) is strictly below surviving entry L1 102.
        db.safe_head_reset(l2_block_info(0xBB, 1000, 0x64, 100)).await.unwrap();

        // L1 100 must NOT claim L2 1000 (its batch was not included until L1 105).
        assert!(matches!(db.safe_head_at_l1(100).await, Err(SafeDBError::NotFound)));

        // L1 102..104 remain at L2 950.
        let at_103 = db.safe_head_at_l1(103).await.unwrap();
        assert_eq!(at_103.l1_block.number, 102);
        assert_eq!(at_103.safe_head.number, 950);

        // L1 105 retains its real inclusion-block hash and L2 1000; L1 106 was truncated.
        let at_105 = db.safe_head_at_l1(105).await.unwrap();
        assert_eq!(at_105.l1_block.number, 105);
        assert_eq!(at_105.l1_block.hash, B256::from([0x69; 32]));
        assert_eq!(at_105.safe_head.number, 1000);

        let at_106 = db.safe_head_at_l1(106).await.unwrap();
        assert_eq!(at_106.l1_block.number, 105);
        assert_eq!(at_106.safe_head.number, 1000);
    }

    #[tokio::test]
    async fn test_reset_with_zero_default_leaves_db_empty() {
        let dir = tempfile::tempdir().unwrap();
        let db = SafeDB::open(dir.path().join("test.redb")).unwrap();

        db.safe_head_updated(l2_block_info(0xAA, 100, 0x01, 10), block_info(0x01, 10))
            .await
            .unwrap();
        db.safe_head_reset(L2BlockInfo::default()).await.unwrap();

        assert!(matches!(db.safe_head_at_l1(0).await, Err(SafeDBError::NotFound)));
        assert!(matches!(db.safe_head_at_l1(10).await, Err(SafeDBError::NotFound)));
        assert!(matches!(db.last_entry().await, Err(SafeDBError::NotFound)));
    }

    #[tokio::test]
    async fn test_last_entry_and_clear() {
        let dir = tempfile::tempdir().unwrap();
        let db = SafeDB::open(dir.path().join("test.redb")).unwrap();

        assert!(matches!(db.last_entry().await, Err(SafeDBError::NotFound)));

        db.safe_head_updated(l2_block_info(0xAA, 100, 0x01, 10), block_info(0x01, 10))
            .await
            .unwrap();
        db.safe_head_updated(l2_block_info(0xBB, 200, 0x02, 20), block_info(0x02, 20))
            .await
            .unwrap();

        let tip = db.last_entry().await.unwrap();
        assert_eq!(tip.l1_block.number, 20);
        assert_eq!(tip.l1_block.hash, B256::from([0x02; 32]));
        assert_eq!(tip.safe_head.number, 200);
        assert_eq!(tip.safe_head.hash, B256::from([0xBB; 32]));

        db.clear().await.unwrap();
        assert!(matches!(db.last_entry().await, Err(SafeDBError::NotFound)));
        assert!(matches!(db.safe_head_at_l1(20).await, Err(SafeDBError::NotFound)));
    }

    /// Verify that data written to a [`SafeDB`] survives closing and reopening
    /// the underlying redb file.
    #[tokio::test]
    async fn test_persistence_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.redb");

        {
            let db = SafeDB::open(&path).unwrap();
            db.safe_head_updated(l2_block_info(0xBB, 200, 0x11, 100), block_info(0x11, 100))
                .await
                .unwrap();
        } // db and its redb Database are dropped here

        // Reopen and verify the entry is still present.
        let db = SafeDB::open(&path).unwrap();
        let resp = db.safe_head_at_l1(100).await.unwrap();
        assert_eq!(resp.l1_block.number, 100);
        assert_eq!(resp.l1_block.hash, B256::from([0x11; 32]));
        assert_eq!(resp.safe_head.number, 200);
        assert_eq!(resp.safe_head.hash, B256::from([0xBB; 32]));
    }

    #[tokio::test]
    async fn test_disabled_db_is_noop() {
        let disabled = DisabledSafeDB;

        let l1 = block_info(0x11, 100);
        let l2 = l2_block_info(0x22, 200, 0x11, 100);

        disabled.safe_head_updated(l2, l1).await.unwrap();
        disabled.safe_head_reset(l2).await.unwrap();

        let err = disabled.safe_head_at_l1(100).await.unwrap_err();
        assert!(matches!(err, SafeDBError::Disabled));
        assert!(matches!(disabled.last_entry().await, Err(SafeDBError::Disabled)));
        disabled.clear().await.unwrap();
    }
}
