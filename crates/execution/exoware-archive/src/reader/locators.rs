//! Block-hash (`0x01`) and transaction-hash (`0x02`) locator scans.
//!
//! Positive locator hits are cryptographically verified against the target canonical header or
//! transaction hash before returning (T1). When a cached head is empty or stale below newly
//! published segments, [`ArchiveReader::locate`] refreshes to a fresh head and scans newly
//! published segments under the new marker's sequence floor (T4).

use std::sync::PoisonError;

use alloy_primitives::B256;
use bytes::Bytes;
use exoware_sdk::RangeMode;

use super::{ArchiveReader, ArchiveRequest};
use crate::{
    ArchiveDomain, ArchiveError, ArchiveKey, ArchiveStore, ArchivedTransaction,
    CACHE_ENTRY_OVERHEAD, CacheEntry, CacheKey, ExowareArchive, Family, NodeState, StoreSession,
};

impl<S: ArchiveStore, N: NodeState + ?Sized> ArchiveReader<S, N> {
    /// Finds the locator row for `hash` in `family` within the snapshot's segment window.
    pub async fn locate(
        &self,
        request: &ArchiveRequest<S::Session>,
        family: Family,
        hash: B256,
    ) -> Result<Option<(u64, Bytes)>, ArchiveError> {
        let found = match request.snapshot {
            Some(snapshot) => {
                let cache_key = CacheKey::Locator(family, hash);
                if let Some(CacheEntry::Locator(segment, value)) = self.cache.get(&cache_key)
                    && segment >= snapshot.earliest_segment
                {
                    request.touch(self.config.first_block(segment));
                    return Ok(Some((segment, value)));
                }
                let rows = request
                    .session
                    .range(
                        &ArchiveKey::build(family, hash.as_slice(), snapshot.earliest_segment),
                        &ArchiveKey::build(family, hash.as_slice(), snapshot.highest_segment),
                        1,
                        RangeMode::Forward,
                    )
                    .await?;
                match rows.into_iter().next() {
                    Some(row) => Some(row),
                    None if request.cached_head => self.locate_past(request, family, hash).await?,
                    None => None,
                }
            }
            None if request.cached_head => self.locate_past(request, family, hash).await?,
            None => None,
        };
        let Some((key, value)) = found else {
            // A concurrent prune can delete a locator, turning a hit into a miss. Touch the
            // earliest searched block so `conclude` rejects the miss if retention moved past it.
            let earliest = request.snapshot.map(|s| s.earliest_segment).or_else(|| {
                self.head
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .and_then(|h| h.highest)
                    .map(|h| self.config.earliest_segment(Some(h.segment)))
            });
            if let Some(earliest) = earliest {
                request.touch(self.config.first_block(earliest));
            }
            return Ok(None);
        };
        let segment = ArchiveKey::number(&key)
            .filter(|_| ArchiveKey::fields(&key) == Some(hash.as_slice()))
            .ok_or_else(|| {
                ArchiveError::unavailable(family.domain(), "locator range returned a foreign key")
            })?;
        // Do not insert into `self.cache` yet: callers verify the locator against the canonical
        // header or transaction hash and call `cache_block_locator` / `cache_tx_locator` on success
        // so a tampered or corrupt locator row never poisons `ReadCache` (T1).
        Ok(Some((segment, value)))
    }

    /// Inserts a verified block-hash locator into [`Self::cache`].
    pub fn cache_block_locator(&self, hash: B256, number: u64) {
        let segment = self.config.segment_of(number);
        let value = Bytes::copy_from_slice(&number.to_be_bytes());
        let bytes = CACHE_ENTRY_OVERHEAD + value.len();
        self.cache.insert(
            CacheKey::Locator(Family::BlockHash, hash),
            CacheEntry::Locator(segment, value),
            bytes,
        );
    }

    /// Inserts a verified transaction-hash locator into [`Self::cache`].
    pub fn cache_tx_locator(&self, hash: B256, number: u64, index: u32) {
        let segment = self.config.segment_of(number);
        let mut raw = [0u8; 12];
        raw[..8].copy_from_slice(&number.to_be_bytes());
        raw[8..].copy_from_slice(&index.to_be_bytes());
        let value = Bytes::copy_from_slice(&raw);
        let bytes = CACHE_ENTRY_OVERHEAD + value.len();
        self.cache.insert(
            CacheKey::Locator(Family::TxHash, hash),
            CacheEntry::Locator(segment, value),
            bytes,
        );
    }

    /// For a request started from a cached head (including a cached empty head): refreshes the
    /// highest marker monotonically and searches newly published segments in a dependent session
    /// floored at the newly observed marker sequence.
    pub async fn locate_past(
        &self,
        request: &ArchiveRequest<S::Session>,
        family: Family,
        hash: B256,
    ) -> Result<Option<(Bytes, Bytes)>, ArchiveError> {
        let search_from = request.snapshot.map_or(self.config.start_segment, |snapshot| {
            snapshot.highest_segment.saturating_add(1)
        });
        let probe_floor = self
            .head
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .and_then(|h| h.floor)
            .max(request.session.observed());
        let probe = self.archive.store.fixed_session(probe_floor);
        let highest = ExowareArchive::<S>::highest_marker(&probe).await?;
        let head = self.record_head(highest, probe.observed());
        let Some(head_highest) = head.highest else { return Ok(None) };
        if head_highest.segment < search_from {
            return Ok(None);
        }
        let dependent = self.archive.store.fixed_session(head.floor);
        let rows = dependent
            .range(
                &ArchiveKey::build(family, hash.as_slice(), search_from),
                &ArchiveKey::build(family, hash.as_slice(), head_highest.segment),
                1,
                RangeMode::Forward,
            )
            .await?;
        Ok(rows.into_iter().next())
    }

    /// Decodes the block-hash locator for `hash` without reading the block.
    pub async fn locate_block_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        hash: B256,
    ) -> Result<Option<u64>, ArchiveError> {
        let Some((segment, value)) = self.locate(request, Family::BlockHash, hash).await? else {
            return Ok(None);
        };
        let number = <[u8; 8]>::try_from(value.as_ref()).map(u64::from_be_bytes).map_err(|_| {
            ArchiveError::unavailable(ArchiveDomain::BlockHash, "bad locator value")
        })?;
        if self.config.segment_of(number) != segment {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::BlockHash,
                "locator segment does not hold its block",
            ));
        }
        Ok(Some(number))
    }

    /// Verifies that block `number` hashes to `hash`, caching the verified locator on success.
    pub async fn verify_located_block_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        hash: B256,
        number: u64,
    ) -> Result<(), ArchiveError> {
        let (_, found) = self.header_in(request, number).await?;
        if found != hash {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::BlockHash,
                format!("locator for {hash} points at block {number} with hash {found}"),
            ));
        }
        self.cache_block_locator(hash, number);
        Ok(())
    }

    /// Resolves a block hash to its number, verifying the header hashes to `hash`.
    pub async fn block_number_by_hash_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        hash: B256,
    ) -> Result<Option<u64>, ArchiveError> {
        let Some(number) = self.locate_block_in(request, hash).await? else {
            return Ok(None);
        };
        self.verify_located_block_in(request, hash, number).await?;
        Ok(Some(number))
    }

    /// Decodes the transaction-hash locator for `hash` without reading the block.
    pub async fn locate_transaction_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        hash: B256,
    ) -> Result<Option<(u64, u32)>, ArchiveError> {
        let Some((segment, value)) = self.locate(request, Family::TxHash, hash).await? else {
            return Ok(None);
        };
        if value.len() != 12 {
            return Err(ArchiveError::unavailable(ArchiveDomain::TxHash, "bad locator value"));
        }
        let number = u64::from_be_bytes(value[..8].try_into().expect("8 bytes"));
        let index = u32::from_be_bytes(value[8..].try_into().expect("4 bytes"));
        if self.config.segment_of(number) != segment {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::TxHash,
                "locator segment does not hold its block",
            ));
        }
        Ok(Some((number, index)))
    }

    /// Reads the transaction a locator points at, verifying it hashes to `hash`.
    pub async fn transaction_at_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        hash: B256,
        number: u64,
        index: u32,
    ) -> Result<ArchivedTransaction, ArchiveError> {
        let (header, block_hash, body) = self.body_in(request, number).await?;
        let transaction = body
            .transactions
            .into_iter()
            .nth(index as usize)
            .filter(|tx| tx.tx_hash() == hash)
            .ok_or_else(|| {
                ArchiveError::unavailable(
                    ArchiveDomain::TxHash,
                    format!(
                        "locator for {hash} points at block {number} index {index}, which holds another transaction"
                    ),
                )
            })?;
        self.cache_tx_locator(hash, number, index);
        Ok(ArchivedTransaction { block_number: number, block_hash, index, header, transaction })
    }

    /// Resolves a transaction hash, verifying the transaction at the located position hashes to
    /// `hash`.
    pub async fn transaction_by_hash_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        hash: B256,
    ) -> Result<Option<ArchivedTransaction>, ArchiveError> {
        let Some((number, index)) = self.locate_transaction_in(request, hash).await? else {
            return Ok(None);
        };
        self.transaction_at_in(request, hash, number, index).await.map(Some)
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use alloy_consensus::Transaction;
    use base_common_consensus::BaseReceipt;

    use super::*;
    use crate::{
        BlockCodec, ReaderLimits,
        test_utils::{
            ChainFixture, FaultyStore, FixtureNode, TEST_N, TestSimulator, bounded, fixture_config,
            publish_through, published, reader, reader_with,
        },
    };

    #[tokio::test(flavor = "multi_thread")]
    async fn verified_blocks_locators_and_identity_guards() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t-blocks/").await;

            // Chain id and genesis hash mismatches disable the reader link.
            assert!(matches!(
                ArchiveReader::open(
                    archive.clone(),
                    fixture.verifier(),
                    Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                    fixture.chain_spec.chain.id() + 1,
                    fixture.blocks[0].hash(),
                    ReaderLimits::default(),
                )
                .await,
                Err(ArchiveError::LinkDisabled { .. })
            ));
            assert!(matches!(
                ArchiveReader::open(
                    archive.clone(),
                    fixture.verifier(),
                    Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                    fixture.chain_spec.chain.id(),
                    B256::repeat_byte(0x42),
                    ReaderLimits::default(),
                )
                .await,
                Err(ArchiveError::LinkDisabled { .. })
            ));

            let faulty = Arc::new(FaultyStore::new(Arc::clone(&archive.store), vec![]));
            let r = reader(
                ExowareArchive::new(Arc::clone(&faulty)),
                FixtureNode::new(Arc::clone(&fixture)),
            )
            .await;

            // block_in populates the cache; subsequent block_in and body_in make zero get_many calls.
            let req = r.begin().await.unwrap();
            let blk = r.block_in(&req, 10).await.unwrap();
            assert_eq!(blk.hash, fixture.blocks[10].hash());
            faulty.take_get_manys();
            assert_eq!(r.block_in(&req, 10).await.unwrap(), blk);
            let (_, hash, body) = r.body_in(&req, 10).await.unwrap();
            assert_eq!(hash, blk.hash);
            assert_eq!(body, blk.body);
            assert!(faulty.take_get_manys().is_empty(), "block cache serves block_in and body_in");

            // blocks_with_receipts_in spans a segment boundary with batched range reads and no
            // per-block gets: 5 families (Header, Body, Receipts, Senders, AccountChanges) for
            // pre-Canyon Regolith blocks (6..=10 < Canyon block 13), and 3 families post-Canyon
            // (14..=18 across segment boundary 15/16).
            faulty.take_ranges();
            faulty.take_gets();
            let span = r.blocks_with_receipts_in(&req, 6, 10).await.unwrap();
            assert_eq!(span.len(), 5);
            assert_eq!(
                faulty.take_ranges().len(),
                5,
                "pre-Canyon Regolith range reads Header/Body/Receipts plus batched Senders/AccountChanges"
            );
            assert!(
                faulty.take_gets().is_empty(),
                "pre-Canyon deposit verification must not issue serial per-block gets"
            );

            faulty.take_ranges();
            faulty.take_gets();
            let post_canyon = r.blocks_with_receipts_in(&req, 14, 18).await.unwrap();
            assert_eq!(post_canyon.len(), 5);
            assert_eq!(faulty.take_ranges().len(), 3, "post-Canyon reads one range per family");
            assert!(faulty.take_gets().is_empty(), "post-Canyon reads make no point gets");
            assert!(matches!(
                r.blocks_with_receipts_in(&req, 30, 32).await,
                Err(ArchiveError::NotArchived { block: 32, highest: Some(31) })
            ));
            assert!(matches!(
                r.blocks_with_receipts_in(&req, 10, 6).await,
                Err(ArchiveError::LimitExceeded { .. })
            ));
            assert!(matches!(
                r.block_range_in(&req, Family::Header, 10, 6).await,
                Err(ArchiveError::LimitExceeded { .. })
            ));

            // Tampering with a pre-Canyon Regolith deposit nonce is rejected by
            // blocks_with_receipts_in too, not only block_in.
            let regolith_block = fixture
                .blocks
                .iter()
                .find(|b| {
                    fixture.verifier().deposit_nonce_uncovered(b.header.timestamp)
                        && b.receipts.iter().any(|r| matches!(r, BaseReceipt::Deposit(_)))
                })
                .expect("fixture has a pre-Canyon Regolith deposit block");
            let regolith_num = regolith_block.number();
            let orig_receipts = BlockCodec::encode_receipts(&regolith_block.receipts);
            let mut forged_receipts = regolith_block.receipts.clone();
            for receipt in &mut forged_receipts {
                if let BaseReceipt::Deposit(deposit) = receipt {
                    deposit.deposit_nonce = Some(deposit.deposit_nonce.unwrap_or(0) + 99);
                    break;
                }
            }
            archive
                .store
                .put(&[(
                    ArchiveKey::block(Family::Receipts, regolith_num),
                    Bytes::from(BlockCodec::encode_receipts(&forged_receipts)),
                )])
                .await
                .unwrap();
            assert!(matches!(
                r.blocks_with_receipts_in(&req, regolith_num, regolith_num).await,
                Err(ArchiveError::Unavailable { domain: ArchiveDomain::Receipts, .. })
            ));
            archive
                .store
                .put(&[(
                    ArchiveKey::block(Family::Receipts, regolith_num),
                    Bytes::from(orig_receipts),
                )])
                .await
                .unwrap();

            // Transaction locator round-trip and mismatch rejection.
            let tx_hash = fixture.blocks[10].body.transactions[0].tx_hash();
            let found = r.transaction_by_hash(tx_hash).await.unwrap().expect("tx found");
            assert_eq!(found.block_number, 10);
            assert_eq!(found.index, 0);
            assert_eq!(found.transaction.nonce(), fixture.blocks[10].body.transactions[0].nonce());

            // Corrupt block-hash locator rejected when verified against header.
            let fake_hash = B256::repeat_byte(0x77);
            archive
                .store
                .put(&[(
                    ArchiveKey::block_hash(fake_hash, 1),
                    Bytes::copy_from_slice(&10u64.to_be_bytes()),
                )])
                .await
                .unwrap();
            assert!(matches!(
                r.block_number_by_hash(fake_hash).await,
                Err(ArchiveError::Unavailable { domain: ArchiveDomain::BlockHash, .. })
            ));
        })
        .await;
    }

    /// A cached empty head must not cause false hash misses after the first segment is published.
    #[tokio::test(flavor = "multi_thread")]
    async fn cached_empty_head_refreshes_across_first_marker() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture_config(&fixture, TEST_N, 0, None);
            let archive = sim.archive("empty-head/", &config).await;

            let r = reader_with(
                archive.clone(),
                FixtureNode::new(Arc::clone(&fixture)),
                ReaderLimits { head_ttl: Duration::from_secs(60), ..Default::default() },
            )
            .await;

            let tx_hash = fixture.blocks[1].body.transactions[0].tx_hash();
            let block_hash = fixture.blocks[1].header.hash_slow();

            // Prime the cached empty head while no segments are published yet.
            assert_eq!(r.transaction_by_hash(tx_hash).await.unwrap(), None);
            assert_eq!(r.head.lock().unwrap().unwrap().highest, None);

            // Publish segment 0 while the empty head is still well within head_ttl.
            publish_through(&archive, &fixture, config, 0).await;

            let found_tx = r
                .transaction_by_hash(tx_hash)
                .await
                .expect("lookup succeeds")
                .expect("cached empty head must refresh and find tx in first segment");
            assert_eq!(found_tx.block_number, 1);

            // Reset to a fresh reader with cached empty head and also verify block_number_by_hash.
            let r2 = reader_with(
                sim.archive("empty-head-2/", &config).await,
                FixtureNode::new(Arc::clone(&fixture)),
                ReaderLimits { head_ttl: Duration::from_secs(60), ..Default::default() },
            )
            .await;
            assert_eq!(r2.block_number_by_hash(block_hash).await.unwrap(), None);
            publish_through(&r2.archive, &fixture, config, 0).await;
            assert_eq!(
                r2.block_number_by_hash(block_hash).await.unwrap(),
                Some(1),
                "cached empty head must refresh and find block hash in first segment"
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn corrupt_locator_does_not_poison_read_cache() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t-locator-poison/").await;
            let r = reader(archive.clone(), FixtureNode::new(Arc::clone(&fixture))).await;

            let block_hash = fixture.blocks[3].header.hash_slow();
            let block_key = ArchiveKey::block_hash(block_hash, 0);
            let tx_hash = fixture.blocks[3].body.transactions[0].tx_hash();
            let tx_key = ArchiveKey::tx_hash(tx_hash, 0);

            // Corrupt both locator rows so they point to block 2 (wrong hash).
            let mut bad_tx = [0u8; 12];
            bad_tx[..8].copy_from_slice(&2u64.to_be_bytes());
            archive
                .store
                .put(&[
                    (block_key.clone(), Bytes::copy_from_slice(&2u64.to_be_bytes())),
                    (tx_key.clone(), Bytes::copy_from_slice(&bad_tx)),
                ])
                .await
                .unwrap();

            assert!(matches!(
                r.block_number_by_hash(block_hash).await,
                Err(ArchiveError::Unavailable { domain: ArchiveDomain::BlockHash, .. })
            ));
            assert!(matches!(
                r.transaction_by_hash(tx_hash).await,
                Err(ArchiveError::Unavailable { domain: ArchiveDomain::TxHash, .. })
            ));
            assert!(
                r.cache.get(&CacheKey::Locator(Family::BlockHash, block_hash)).is_none(),
                "unverified block locator must not be cached"
            );
            assert!(
                r.cache.get(&CacheKey::Locator(Family::TxHash, tx_hash)).is_none(),
                "unverified tx locator must not be cached"
            );

            // Repair the rows; the same reader with its existing ReadCache must immediately succeed.
            let mut good_tx = [0u8; 12];
            good_tx[..8].copy_from_slice(&3u64.to_be_bytes());
            archive
                .store
                .put(&[
                    (block_key, Bytes::copy_from_slice(&3u64.to_be_bytes())),
                    (tx_key, Bytes::copy_from_slice(&good_tx)),
                ])
                .await
                .unwrap();

            assert_eq!(r.block_number_by_hash(block_hash).await.unwrap(), Some(3));
            let found = r.transaction_by_hash(tx_hash).await.unwrap().expect("repaired tx");
            assert_eq!(found.block_number, 3);
            assert!(
                r.cache.get(&CacheKey::Locator(Family::BlockHash, block_hash)).is_some(),
                "verified block locator is cached"
            );
            assert!(
                r.cache.get(&CacheKey::Locator(Family::TxHash, tx_hash)).is_some(),
                "verified tx locator is cached"
            );
        })
        .await;
    }
}
