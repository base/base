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

use std::{
    error::Error,
    ops::Bound::{Excluded, Included, Unbounded},
    path::Path,
    sync::Arc,
};

use alloy_eips::BlockNumHash;
use alloy_primitives::B256;
use async_trait::async_trait;
use base_protocol::{BlockInfo, L2BlockInfo};
use redb::{Database, ReadableTable, TableDefinition};

use crate::{L1CanonicalHashes, SafeDBError, SafeDBReader, SafeHeadListener, SafeHeadResponse};

/// Table mapping L1 block number to (L1 hash || L2 hash || L2 number).
const SAFE_HEADS: TableDefinition<'_, u64, &[u8; 72]> = TableDefinition::new("safe_heads");

/// A persistent safe head database backed by [redb].
///
/// Expects a single writer: resets read and then write in separate transactions.
#[derive(Debug, Clone)]
pub struct SafeDB {
    /// The underlying redb database.
    db: Arc<Database>,
    /// Canonical L1 source for dropping reorged entries on reset.
    l1: Option<Arc<dyn L1CanonicalHashes>>,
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

        Ok(Self { db: Arc::new(db), l1: None })
    }

    /// Checks entries kept by a reset against canonical L1 and drops those from a reorged
    /// branch. Without it, a reset can keep an entry whose L1 inclusion block was reorged out
    /// while the epoch origin stayed canonical.
    pub fn with_l1(mut self, l1: Arc<dyn L1CanonicalHashes>) -> Self {
        self.l1 = Some(l1);
        self
    }

    /// Returns the first key a reset must drop because its L1 block is no longer canonical,
    /// and whether the reset may still anchor at the epoch origin.
    ///
    /// Only entries the reset would keep are checked, from the reset origin up to the reset
    /// head. The reset origin itself is canonical, so its entry is compared without a lookup;
    /// if it is orphaned, everything from the origin up is dropped. An L1 reorg replaces a
    /// suffix of the chain, so canonical entries above the origin form a prefix: the highest
    /// entry is checked first, which costs one lookup without a reorg, and a mismatch is
    /// followed by a binary search for the fork point. Once an entry above the origin is
    /// dropped, the origin anchor is skipped so the head is not backdated.
    ///
    /// Only a confirmed hash mismatch counts as a reorg. A lookup that fails or finds no block
    /// returns [`SafeDBError::L1Unavailable`] and changes nothing, so the caller can retry.
    async fn first_reorged_entry(
        &self,
        l1: &dyn L1CanonicalHashes,
        reset: L2BlockInfo,
    ) -> Result<(Option<u64>, bool), SafeDBError> {
        let db = Arc::clone(&self.db);
        let origin = reset.l1_origin;
        let head = reset.block_info;
        let kept = tokio::task::spawn_blocking(
            move || -> Result<Vec<(u64, B256)>, Box<dyn Error + Send + Sync>> {
                let txn = db.begin_read()?;
                let table = txn.open_table(SAFE_HEADS)?;
                let mut kept = Vec::new();
                for entry in table.range(origin.number..)? {
                    let entry = entry?;
                    let (l1_hash, l2_hash, l2_number) = Self::decode_value(entry.1.value());
                    if l2_number > head.number || (l2_number == head.number && l2_hash != head.hash)
                    {
                        break;
                    }
                    kept.push((entry.0.value(), l1_hash));
                    if l2_number == head.number {
                        break;
                    }
                }
                Ok(kept)
            },
        )
        .await
        .map_err(|e| SafeDBError::Database(format!("blocking task panicked: {e}")))?
        .map_err(|e| SafeDBError::Database(e.to_string()))?;

        let mut above_origin = kept.as_slice();
        if let Some(&(number, hash)) = kept.first()
            && number == origin.number
        {
            if hash != origin.hash {
                // Entries above an orphaned origin entry are dropped with it, and the head's
                // inclusion among them is unknown, so anchor only when there were none.
                return Ok((Some(origin.number), kept.len() == 1));
            }
            above_origin = &kept[1..];
        }

        let Some(&(number, hash)) = above_origin.last() else {
            return Ok((None, true));
        };
        if Self::is_canonical(l1, number, hash).await? {
            return Ok((None, true));
        }
        let (mut low, mut high) = (0, above_origin.len() - 1);
        while low < high {
            let mid = low + (high - low) / 2;
            let (number, hash) = above_origin[mid];
            if Self::is_canonical(l1, number, hash).await? {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        // A dropped entry above the origin may be the head's own inclusion, which is now
        // unknown, so an origin anchor could backdate it.
        Ok((Some(above_origin[high].0), false))
    }

    /// Returns whether `hash` is the canonical L1 block at `number`.
    async fn is_canonical(
        l1: &dyn L1CanonicalHashes,
        number: u64,
        hash: B256,
    ) -> Result<bool, SafeDBError> {
        match l1.canonical_l1_hash(number).await {
            Ok(Some(canonical)) => Ok(canonical == hash),
            Ok(None) => Err(SafeDBError::L1Unavailable(format!("no L1 block at {number}"))),
            Err(error) => Err(SafeDBError::L1Unavailable(error.to_string())),
        }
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
                // A later key can only come from a reorged L1 branch.
                table.retain_in((Excluded(l1_number), Unbounded), |_, _| false)?;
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
        // The derivation actor is the only writer, so nothing changes between this read and
        // the write below.
        let (reorged_from, can_anchor) = match &self.l1 {
            Some(l1) => self.first_reorged_entry(l1.as_ref(), reset_safe_head).await?,
            None => (None, true),
        };
        let db = Arc::clone(&self.db);

        tokio::task::spawn_blocking(move || -> Result<(), Box<dyn Error + Send + Sync>> {
            let txn = db.begin_write()?;
            let (entries_deleted, anchored) = {
                let mut table = txn.open_table(SAFE_HEADS)?;
                let mut reorged_deleted = 0;
                if let Some(key) = reorged_from {
                    table.retain_in((Included(key), Unbounded), |_, _| {
                        reorged_deleted += 1;
                        false
                    })?;
                }

                // Forward-scan from reset_origin to find the first entry whose L2 number
                // is >= the reset target. Stops at the boundary without materialising the
                // whole tail — important on long-running nodes where the range can be large.
                //
                // Monotonicity assumption: L2 block numbers increase monotonically with L1
                // block numbers in the DB. The scan stops at the first entry that meets the
                // threshold; everything from that key onward is at-or-above the target.
                let mut first = None;
                for entry in table.range(reset_safe_head.l1_origin.number..)? {
                    let entry = entry?;
                    let (_, l2_hash, l2_number) = Self::decode_value(entry.1.value());
                    if l2_number >= reset_safe_head.block_info.number {
                        let known = l2_number == reset_safe_head.block_info.number
                            && l2_hash == reset_safe_head.block_info.hash;
                        first = Some((entry.0.value(), known));
                        break;
                    }
                }

                // Keep a recorded inclusion of the reset head itself and drop everything after.
                let deleted = match first {
                    Some((key, known)) => {
                        let start = if known { Excluded(key) } else { Included(key) };
                        let keys: Vec<u64> = table
                            .range::<u64>((start, Unbounded))?
                            .map(|e| e.map(|e| e.0.value()))
                            .collect::<Result<_, _>>()?;
                        for key in &keys {
                            table.remove(key)?;
                        }
                        keys.len()
                    }
                    None => 0,
                };

                // Every retained later entry holds a lower or the same head, so anchoring at
                // the epoch origin would backdate when it became safe.
                let later = table
                    .range((Excluded(reset_safe_head.l1_origin.number), Unbounded))?
                    .next()
                    .transpose()?
                    .map(|(key, _)| key.value());
                let anchored = later.is_none() && can_anchor;
                if let Some(later_l1) = later {
                    tracing::debug!(later_l1, "keeping later inclusion instead of origin anchor");
                } else if anchored {
                    let value = Self::encode_value(
                        reset_safe_head.l1_origin.hash,
                        reset_safe_head.block_info.hash,
                        reset_safe_head.block_info.number,
                    );
                    table.insert(reset_safe_head.l1_origin.number, &value)?;
                }
                (reorged_deleted + deleted, anchored)
            };
            txn.commit()?;

            tracing::debug!(
                l1_origin = reset_safe_head.l1_origin.number,
                l2_number = reset_safe_head.block_info.number,
                l2_hash = %reset_safe_head.block_info.hash,
                entries_deleted,
                reorged_from,
                was_noop = entries_deleted == 0 && !anchored,
                "reset safe head",
            );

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
    use std::{
        collections::HashMap,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use alloy_eips::BlockNumHash;
    use alloy_primitives::B256;
    use base_protocol::{BlockInfo, L2BlockInfo};

    use super::*;
    use crate::DisabledSafeDB;

    /// Canonical L1 hashes by number. Without hashes, every lookup fails.
    #[derive(Debug, Default)]
    struct FakeL1 {
        hashes: Option<HashMap<u64, B256>>,
        lookups: AtomicUsize,
    }

    impl FakeL1 {
        fn canonical(blocks: &[BlockInfo]) -> Arc<Self> {
            let hashes = blocks.iter().map(|block| (block.number, block.hash)).collect();
            Arc::new(Self { hashes: Some(hashes), ..Default::default() })
        }
    }

    #[async_trait]
    impl L1CanonicalHashes for FakeL1 {
        async fn canonical_l1_hash(
            &self,
            number: u64,
        ) -> Result<Option<B256>, Box<dyn Error + Send + Sync>> {
            self.lookups.fetch_add(1, Ordering::Relaxed);
            let hashes = self.hashes.as_ref().ok_or("L1 unavailable")?;
            Ok(hashes.get(&number).copied())
        }
    }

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
    async fn reset_keeps_recorded_inclusion_of_the_reset_head() {
        let dir = tempfile::tempdir().unwrap();
        let db = SafeDB::open(dir.path().join("test.redb")).unwrap();
        let head = l2_block_info(0xAA, 42, 1, 100);
        db.safe_head_updated(l2_block_info(0x99, 41, 1, 100), block_info(2, 105)).await.unwrap();
        db.safe_head_updated(head, block_info(3, 106)).await.unwrap();
        db.safe_head_updated(l2_block_info(0xCC, 50, 1, 100), block_info(4, 120)).await.unwrap();
        db.safe_head_reset(head).await.unwrap();
        // A head without a known inclusion cannot be backdated before 106.
        db.safe_head_reset(l2_block_info(0xBB, 43, 1, 100)).await.unwrap();

        assert!(matches!(db.safe_head_at_l1(100).await, Err(SafeDBError::NotFound)));
        let latest = db.safe_head_at_l1(120).await.unwrap();
        assert_eq!(latest.l1_block, block_info(3, 106).id());
        assert_eq!(latest.safe_head, head.block_info.id());
    }

    #[tokio::test]
    async fn lower_canonical_inclusion_replaces_reorged_history() {
        let dir = tempfile::tempdir().unwrap();
        let db = SafeDB::open(dir.path().join("test.redb")).unwrap();
        let head = l2_block_info(0xAA, 42, 1, 100);
        db.safe_head_updated(l2_block_info(0x99, 41, 1, 100), block_info(2, 103)).await.unwrap();
        // An L1 reorg later orphans 106 but keeps the epoch origin canonical.
        db.safe_head_updated(head, block_info(3, 106)).await.unwrap();
        db.safe_head_reset(head).await.unwrap();
        // The canonical branch includes the next block at a lower L1 height.
        let next = l2_block_info(0xBB, 43, 1, 100);
        db.safe_head_updated(next, block_info(4, 104)).await.unwrap();

        for l1 in [104, 106, 120] {
            let entry = db.safe_head_at_l1(l1).await.unwrap();
            assert_eq!(
                (entry.l1_block, entry.safe_head),
                (block_info(4, 104).id(), next.block_info.id())
            );
        }
    }

    #[tokio::test]
    async fn reset_truncates_orphans_without_backdating_past_a_retained_inclusion() {
        let dir = tempfile::tempdir().unwrap();
        let db = SafeDB::open(dir.path().join("test.redb")).unwrap();
        let included = l2_block_info(0xAA, 42, 1, 100);
        db.safe_head_updated(included, block_info(2, 110)).await.unwrap();
        db.safe_head_updated(l2_block_info(0xCC, 50, 1, 100), block_info(3, 120)).await.unwrap();
        db.safe_head_reset(l2_block_info(0xBB, 43, 1, 100)).await.unwrap();

        assert!(matches!(db.safe_head_at_l1(100).await, Err(SafeDBError::NotFound)));
        let latest = db.safe_head_at_l1(120).await.unwrap();
        assert_eq!(latest.l1_block, block_info(2, 110).id());
        assert_eq!(latest.safe_head, included.block_info.id());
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

        // Reset to L2=500 with L1 origin at 50 — before any entry.
        // The entry at L1=100 has L2=1000 >= 500, so it is deleted.
        // The reset anchor is written at the reset's l1_origin (50), not at 100.
        let reset = l2_block_info(0xDD, 500, 0x05, 50);
        db.safe_head_reset(reset).await.unwrap();

        // The reset should be anchored at L1=50.
        let resp = db.safe_head_at_l1(50).await.unwrap();
        assert_eq!(resp.l1_block.number, 50);
        assert_eq!(resp.safe_head.number, 500);
        assert_eq!(resp.safe_head.hash, B256::from([0xDD; 32]));

        // L1=100 was deleted; querying it returns the anchor at L1=50.
        let resp = db.safe_head_at_l1(100).await.unwrap();
        assert_eq!(resp.l1_block.number, 50);
        assert_eq!(resp.safe_head.number, 500);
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
        // No entries reach L2 2000, so nothing is deleted and the reset anchors at L1 200.
        let reset = l2_block_info(0xDD, 2000, 0x02, 200);
        db.safe_head_reset(reset).await.unwrap();

        // Original entry should still exist.
        let resp = db.safe_head_at_l1(100).await.unwrap();
        assert_eq!(resp.safe_head.number, 1000);
        assert_eq!(resp.safe_head.hash, B256::from([0xAA; 32]));

        let resp = db.safe_head_at_l1(200).await.unwrap();
        assert_eq!(resp.l1_block, reset.l1_origin);
        assert_eq!(resp.safe_head, reset.block_info.id());
    }

    /// Verify that a reset whose L1 origin falls in a **gap** between two stored
    /// entries creates a synthetic anchor at the reset origin, not at the first
    /// matching entry.
    ///
    /// Setup: entries at L1=100 (L2=1000) and L1=300 (L2=3000).
    /// Reset:  L1 origin=150, L2 target=1500.
    ///
    /// Expected: entry at L1=300 (L2=3000 >= 1500) is deleted; a new anchor is
    /// written at L1=150 (not at L1=300).  Entry at L1=100 is unchanged.
    #[tokio::test]
    async fn test_reset_creates_synthetic_anchor_in_gap() {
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
        assert_eq!(resp.safe_head.number, 1000);

        // Synthetic anchor at L1=150 (the reset's stated origin).
        let resp = db.safe_head_at_l1(150).await.unwrap();
        assert_eq!(resp.l1_block.number, 150);
        assert_eq!(resp.safe_head.number, 1500);
        assert_eq!(resp.safe_head.hash, B256::from([0xDD; 32]));

        // Querying L1=200 (between anchor and deleted entry) resolves to L1=150.
        let resp = db.safe_head_at_l1(200).await.unwrap();
        assert_eq!(resp.l1_block.number, 150);
        assert_eq!(resp.safe_head.number, 1500);

        // L1=300 was deleted; queries resolve to the L1=150 anchor.
        let resp = db.safe_head_at_l1(300).await.unwrap();
        assert_eq!(resp.l1_block.number, 150);
        assert_eq!(resp.safe_head.number, 1500);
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
    }

    /// An L1 reorg orphans inclusion block 106 of L2 block 42 but keeps epoch origin 100, so
    /// the engine resets to the same head. Live and after a restart, 106 must not keep
    /// reporting the orphaned inclusion, even once the next safe block lands at L1 107.
    #[tokio::test]
    async fn same_head_reset_drops_reorged_inclusion() {
        for restart in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("test.redb");
            let db = SafeDB::open(&path).unwrap();
            let head = l2_block_info(0x42, 42, 0x10, 100);
            db.safe_head_updated(l2_block_info(0x41, 41, 0x10, 100), block_info(0x03, 103))
                .await
                .unwrap();
            db.safe_head_updated(head, block_info(0x06, 106)).await.unwrap();

            let l1 = FakeL1::canonical(&[block_info(0x03, 103), block_info(0x66, 106)]);
            let db = if restart {
                drop(db);
                SafeDB::open(&path).unwrap().with_l1(l1)
            } else {
                db.with_l1(l1)
            };
            db.safe_head_reset(head).await.unwrap();

            let previous = BlockNumHash { number: 41, hash: B256::from([0x41; 32]) };
            assert_eq!(db.safe_head_at_l1(106).await.unwrap().safe_head, previous);
            db.safe_head_updated(l2_block_info(0x43, 43, 0x10, 100), block_info(0x07, 107))
                .await
                .unwrap();
            let at_106 = db.safe_head_at_l1(106).await.unwrap();
            assert_eq!(at_106.l1_block, block_info(0x03, 103).id());
            assert_eq!(at_106.safe_head, previous);
        }
    }

    /// A routine restart resets to the same head with a canonical inclusion. The record stays,
    /// and checking it costs one lookup.
    #[tokio::test]
    async fn canonical_inclusion_survives_reset_with_one_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let inclusions = [block_info(0x05, 105), block_info(0x06, 106)];
        let l1 = FakeL1::canonical(&inclusions);
        let db = SafeDB::open(dir.path().join("test.redb")).unwrap().with_l1(Arc::clone(&l1) as _);
        let head = l2_block_info(0x42, 42, 0x10, 100);
        db.safe_head_updated(l2_block_info(0x41, 41, 0x10, 100), inclusions[0]).await.unwrap();
        db.safe_head_updated(head, inclusions[1]).await.unwrap();

        db.safe_head_reset(head).await.unwrap();

        let at_106 = db.safe_head_at_l1(106).await.unwrap();
        assert_eq!(at_106.l1_block, inclusions[1].id());
        assert_eq!(at_106.safe_head, head.block_info.id());
        assert!(matches!(db.safe_head_at_l1(100).await, Err(SafeDBError::NotFound)));
        assert_eq!(l1.lookups.load(Ordering::Relaxed), 1);
    }

    /// A failed lookup or a missing L1 block, such as from a lagging node, is not a reorg. The
    /// reset fails without changing anything, so canonical history is never deleted.
    #[tokio::test]
    async fn unavailable_l1_fails_reset_without_deleting_history() {
        for l1 in [Arc::new(FakeL1::default()), FakeL1::canonical(&[block_info(0x03, 103)])] {
            let dir = tempfile::tempdir().unwrap();
            let db = SafeDB::open(dir.path().join("test.redb")).unwrap().with_l1(l1);
            let head = l2_block_info(0x42, 42, 0x10, 100);
            db.safe_head_updated(l2_block_info(0x41, 41, 0x10, 100), block_info(0x03, 103))
                .await
                .unwrap();
            db.safe_head_updated(head, block_info(0x06, 106)).await.unwrap();

            let error = db.safe_head_reset(head).await.unwrap_err();
            assert!(matches!(error, SafeDBError::L1Unavailable(_)), "{error:?}");

            let at_106 = db.safe_head_at_l1(106).await.unwrap();
            assert_eq!(at_106.l1_block, block_info(0x06, 106).id());
            assert_eq!(at_106.safe_head, head.block_info.id());
        }
    }

    /// A deep reorg is located by binary search instead of one lookup per entry.
    #[tokio::test]
    async fn deep_reorg_finds_fork_point_in_logarithmic_lookups() {
        let dir = tempfile::tempdir().unwrap();
        // L2 blocks 41..=60 were included at L1 101..=120; L1 111 onward was reorged out.
        let stored = |n: u64| block_info(n as u8, n);
        let canonical: Vec<_> =
            (101..=120).map(|n| if n < 111 { stored(n) } else { block_info(0xEE, n) }).collect();
        let l1 = FakeL1::canonical(&canonical);
        let db = SafeDB::open(dir.path().join("test.redb")).unwrap().with_l1(Arc::clone(&l1) as _);
        for n in 101..=120u64 {
            db.safe_head_updated(l2_block_info(n as u8, n - 60, 0x10, 100), stored(n))
                .await
                .unwrap();
        }
        let head = l2_block_info(120, 60, 0x10, 100);

        db.safe_head_reset(head).await.unwrap();

        let at_120 = db.safe_head_at_l1(120).await.unwrap();
        assert_eq!(at_120.l1_block, stored(110).id());
        assert_eq!(at_120.safe_head.number, 50);
        // One check of the highest entry, then at most ceil(log2(20)) = 5 probes.
        assert!(l1.lookups.load(Ordering::Relaxed) <= 6);
    }

    /// When the reorged inclusion of the reset head is dropped, its new inclusion is unknown,
    /// so anchoring at the epoch origin would backdate it, or overwrite the canonical record
    /// at the origin itself.
    #[tokio::test]
    async fn dropped_reorged_inclusion_is_not_backdated_to_origin() {
        for previous in [block_info(0x10, 100), block_info(0x09, 99)] {
            let dir = tempfile::tempdir().unwrap();
            let l1 = FakeL1::canonical(&[block_info(0x66, 106)]);
            let db = SafeDB::open(dir.path().join("test.redb")).unwrap().with_l1(l1);
            let earlier = l2_block_info(0x41, 41, 0x09, 99);
            let head = l2_block_info(0x42, 42, 0x10, 100);
            db.safe_head_updated(earlier, previous).await.unwrap();
            db.safe_head_updated(head, block_info(0x06, 106)).await.unwrap();

            db.safe_head_reset(head).await.unwrap();

            for l1_number in [100, 106] {
                let resp = db.safe_head_at_l1(l1_number).await.unwrap();
                assert_eq!(resp.l1_block, previous.id(), "previous inclusion {}", previous.number);
                assert_eq!(resp.safe_head, earlier.block_info.id());
            }
        }
    }

    /// The reset origin is canonical, so an orphaned record at its height is dropped without
    /// any L1 lookup, together with the entries above it. The head re-anchors at the origin
    /// only when none of those entries could have been its inclusion.
    #[tokio::test]
    async fn orphaned_origin_entry_is_dropped_without_l1() {
        for above in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let db = SafeDB::open(dir.path().join("test.redb"))
                .unwrap()
                .with_l1(Arc::new(FakeL1::default()));
            let head = l2_block_info(0x42, 42, 0x10, 100);
            let at_origin = if above { l2_block_info(0x41, 41, 0x10, 100) } else { head };
            db.safe_head_updated(at_origin, block_info(0xAA, 100)).await.unwrap();
            if above {
                db.safe_head_updated(head, block_info(0x06, 106)).await.unwrap();
            }

            db.safe_head_reset(head).await.unwrap();

            let at_106 = db.safe_head_at_l1(106).await;
            if above {
                assert!(matches!(at_106, Err(SafeDBError::NotFound)), "{at_106:?}");
            } else {
                let at_106 = at_106.unwrap();
                assert_eq!(at_106.l1_block, head.l1_origin);
                assert_eq!(at_106.safe_head, head.block_info.id());
            }
        }
    }
}
