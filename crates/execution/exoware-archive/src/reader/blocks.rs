//! Verified block, header, body, receipt, sender, and continuation-part reads.
//!
//! Enforces T1 (cryptographic verification against local canonical headers; missing canonical
//! hashes fail closed without polluting [`ReadCache`]) and T6 (streaming continuation assembly
//! bounded by [`crate::MAX_ASSEMBLED_VALUE_BYTES`] before buffering).

use std::{ops::ControlFlow, sync::Arc};

use alloy_consensus::Header;
use alloy_primitives::{Address, B256};
use base_common_consensus::BaseReceipt;
use bytes::Bytes;

use super::{ArchiveReader, ArchiveRequest};
use crate::{
    AccountChange, ArchiveDomain, ArchiveError, ArchiveKey, ArchiveStore, ArchivedBlock, BlockBody,
    BlockCodec, CACHE_ENTRY_OVERHEAD, CacheEntry, CacheKey, ChangeRow, Family, NodeState,
    PartAssembly, StoreSession, ValueParts,
};

impl<S: ArchiveStore, N: NodeState + ?Sized> ArchiveReader<S, N> {
    /// Fails with [`ArchiveError::Unavailable`] for a missing row inside `[E, H]`.
    pub fn require_row(
        value: Option<Bytes>,
        family: Family,
        number: u64,
    ) -> Result<Bytes, ArchiveError> {
        value.ok_or_else(|| {
            ArchiveError::unavailable(family.domain(), format!("row for block {number} is missing"))
        })
    }

    /// Requires block `number`'s `family` base row and reassembles any continuation parts.
    pub async fn require_block_row(
        session: &S::Session,
        value: Option<Bytes>,
        family: Family,
        number: u64,
    ) -> Result<Bytes, ArchiveError> {
        let base = Self::require_row(value, family, number)?;
        Self::read_parts(session, ValueParts::default().assemble(family, number, base)?).await
    }

    /// Completes `assembly` by streaming at most [`PartAssembly::max_remaining_parts`]
    /// continuation rows directly into `assembly`, stopping as soon as the value terminates or
    /// exceeds the assembled byte cap.
    pub async fn read_parts(
        session: &S::Session,
        mut assembly: PartAssembly,
    ) -> Result<Bytes, ArchiveError> {
        let Some(next) = assembly.next_part() else { return assembly.finish() };
        let (family, number) = (assembly.family, assembly.number);
        let max_parts = assembly.max_remaining_parts();
        let end_part =
            next.saturating_add(max_parts.saturating_sub(1).min(usize::from(u16::MAX)) as u16);
        session
            .range_visit(
                &ArchiveKey::block_part(family, number, next),
                &ArchiveKey::block_part(family, number, end_part),
                max_parts,
                &mut |key, value| {
                    if assembly.next_part().is_none() {
                        return Ok(ControlFlow::Break(()));
                    }
                    let part = ArchiveKey::part(&key)
                        .filter(|_| {
                            ArchiveKey::family(&key) == Some(family)
                                && ArchiveKey::number(&key) == Some(number)
                        })
                        .ok_or_else(|| {
                            ArchiveError::unavailable(
                                family.domain(),
                                "part range returned a foreign key",
                            )
                        })?;
                    assembly.push(part, &value)?;
                    if assembly.next_part().is_none() {
                        Ok(ControlFlow::Break(()))
                    } else {
                        Ok(ControlFlow::Continue(()))
                    }
                },
            )
            .await?;
        assembly.finish()
    }

    /// Reads the `family` values of blocks `first..=last` one range page at a time, streaming
    /// each row directly into [`PartAssembly`] (and completing any tail continuation for block
    /// `last`).
    pub async fn block_range_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        family: Family,
        first: u64,
        last: u64,
    ) -> Result<Vec<(u64, Bytes)>, ArchiveError> {
        if first > last {
            return Err(ArchiveError::LimitExceeded { reason: "from is above to".to_string() });
        }
        let Some(span) = last.checked_sub(first).and_then(|d| d.checked_add(1)) else {
            return Err(ArchiveError::LimitExceeded {
                reason: "block range overflows u64".to_string(),
            });
        };
        let max_span = self.limits.max_log_candidates.max(1) as u64;
        if span > max_span {
            return Err(ArchiveError::LimitExceeded {
                reason: format!("block range of {span} exceeds the {max_span}-block limit"),
            });
        }
        let end = ArchiveKey::block(family, last);
        let page = span as usize;
        let parts = ValueParts::default();
        let mut out = Vec::with_capacity(page);
        let mut current: Option<PartAssembly> = None;
        let mut from = ArchiveKey::block(family, first);
        loop {
            let mut seen = 0usize;
            let mut last_key: Option<Bytes> = None;
            request
                .session
                .range_visit(&from, &end, page, &mut |key, value| {
                    seen += 1;
                    last_key = Some(key.clone());
                    let number = ArchiveKey::number(&key)
                        .filter(|n| {
                            (first..=last).contains(n) && ArchiveKey::family(&key) == Some(family)
                        })
                        .ok_or_else(|| {
                            ArchiveError::unavailable(
                                family.domain(),
                                "block range returned a foreign key",
                            )
                        })?;
                    match ArchiveKey::part(&key) {
                        None => {
                            if let Some(done) = current.take() {
                                out.push((done.number, done.finish()?));
                            }
                            current = Some(parts.assemble(family, number, value)?);
                        }
                        Some(part) => match current.as_mut().filter(|a| a.number == number) {
                            Some(assembly) => assembly.push(part, &value)?,
                            None => {
                                return Err(ArchiveError::unavailable(
                                    family.domain(),
                                    format!(
                                        "continuation part {part} of block {number} has no base row"
                                    ),
                                ));
                            }
                        },
                    }
                    Ok(ControlFlow::Continue(()))
                })
                .await?;
            if seen < page {
                break;
            }
            let Some(last_seen) = last_key else { break };
            let mut next = last_seen.to_vec();
            next.push(0);
            from = next.into();
            if from > end {
                break;
            }
        }
        if let Some(assembly) = current {
            let number = assembly.number;
            out.push((number, Self::read_parts(&request.session, assembly).await?));
        }
        Ok(out)
    }

    /// Verifies a fetched header for block `number` against the cached canonical hash or the
    /// node's own canonical hash. Never falls back to an unverified store marker and never
    /// caches a hash that did not come from the node.
    pub async fn verify_header(&self, number: u64, header: &Header) -> Result<B256, ArchiveError> {
        let hash = header.hash_slow();
        if header.number != number {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::Header,
                format!("row for block {number} holds header {}", header.number),
            ));
        }
        let cache_key = CacheKey::HeaderHash(number);
        let (expected, was_cached) = match self.cache.get(&cache_key) {
            Some(CacheEntry::HeaderHash(cached)) => (cached, true),
            _ => match self.node.canonical_hash(number).await? {
                Some(canonical) => (canonical, false),
                None => {
                    return Err(ArchiveError::unavailable(
                        ArchiveDomain::Header,
                        format!("canonical hash for block {number} is unavailable on the node"),
                    ));
                }
            },
        };
        if hash != expected {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::Header,
                format!("header {number} hashes to {hash}, expected {expected}"),
            ));
        }
        if !was_cached {
            self.cache.insert(cache_key, CacheEntry::HeaderHash(hash), CACHE_ENTRY_OVERHEAD);
        }
        Ok(hash)
    }

    /// Decodes and verifies header and body rows for `number`.
    async fn decode_and_verify_header_body(
        &self,
        number: u64,
        raw_header: &[u8],
        raw_body: &[u8],
    ) -> Result<(Header, B256, BlockBody), ArchiveError> {
        let header = BlockCodec::decode_header(raw_header).map_err(Self::integrity)?;
        let body = BlockCodec::decode_body(raw_body).map_err(Self::integrity)?;
        let hash = self.verify_header(number, &header).await?;
        self.verifier.verify_body(&header, &body)?;
        Ok((header, hash, body))
    }

    /// Decodes and verifies header, body, and receipt rows for `number`.
    pub(super) async fn decode_and_verify_header_body_receipts(
        &self,
        number: u64,
        raw_header: &[u8],
        raw_body: &[u8],
        raw_receipts: &[u8],
    ) -> Result<(Header, B256, BlockBody, Vec<BaseReceipt>), ArchiveError> {
        let (header, hash, body) =
            self.decode_and_verify_header_body(number, raw_header, raw_body).await?;
        let receipts = BlockCodec::decode_receipts(raw_receipts).map_err(Self::integrity)?;
        self.verifier.verify_receipts(&header, body.transactions.len(), &receipts)?;
        Ok((header, hash, body, receipts))
    }

    /// Reads and verifies the header of block `number`.
    pub async fn header_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        number: u64,
    ) -> Result<(Header, B256), ArchiveError> {
        self.check_range(request, number)?;
        let raw = request.session.get(&ArchiveKey::block(Family::Header, number)).await?;
        let header = BlockCodec::decode_header(
            &Self::require_block_row(&request.session, raw, Family::Header, number).await?,
        )
        .map_err(Self::integrity)?;
        let hash = self.verify_header(number, &header).await?;
        Ok((header, hash))
    }

    /// Reads and verifies header and body of block `number`, reusing a cached [`ArchivedBlock`].
    pub async fn body_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        number: u64,
    ) -> Result<(Header, B256, BlockBody), ArchiveError> {
        self.check_range(request, number)?;
        if let Some(CacheEntry::Block(block)) = self.cache.get(&CacheKey::Block(number)) {
            return Ok((block.header.clone(), block.hash, block.body.clone()));
        }
        let mut values = request
            .session
            .get_many(&[
                ArchiveKey::block(Family::Header, number),
                ArchiveKey::block(Family::Body, number),
            ])
            .await?
            .into_iter();
        let session = &request.session;
        let (raw_header, raw_body) = tokio::try_join!(
            Self::require_block_row(session, values.next().flatten(), Family::Header, number),
            Self::require_block_row(session, values.next().flatten(), Family::Body, number),
        )?;
        self.decode_and_verify_header_body(number, &raw_header, &raw_body).await
    }

    /// In the Regolith window, checks every deposit receipt's `deposit_nonce` against the
    /// block's account changeset (`receipts_root` does not cover that field).
    pub async fn verify_deposit_nonces_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        header: &Header,
        senders: &[Address],
        receipts: &[BaseReceipt],
    ) -> Result<(), ArchiveError> {
        if !self.verifier.deposit_nonce_uncovered(header.timestamp)
            || !receipts.iter().any(|r| matches!(r, BaseReceipt::Deposit(_)))
        {
            return Ok(());
        }
        // Verify deposit nonces before populating `ReadCache` so a tampered changeset row cannot
        // poison cached reads after the store is repaired (T1).
        if let Some(changes) = self
            .cache
            .get(&AccountChange::cache_key(header.number))
            .and_then(AccountChange::from_entry)
        {
            return self.verifier.verify_deposit_nonces(header, senders, receipts, &changes);
        }
        let raw =
            request.session.get(&ArchiveKey::block(Family::AccountChanges, header.number)).await?;
        let raw =
            Self::require_block_row(&request.session, raw, Family::AccountChanges, header.number)
                .await?;
        let changes = Arc::new(AccountChange::decode(&raw).map_err(Self::integrity)?);
        self.verifier.verify_deposit_nonces(header, senders, receipts, &changes)?;
        self.cache.insert(
            AccountChange::cache_key(header.number),
            AccountChange::entry(Arc::clone(&changes)),
            AccountChange::bytes(&changes),
        );
        Ok(())
    }

    /// Reads and verifies header, body, receipts, and senders of block `number`, caching the
    /// verified [`ArchivedBlock`] across requests.
    pub async fn block_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        number: u64,
    ) -> Result<ArchivedBlock, ArchiveError> {
        self.check_range(request, number)?;
        let cache_key = CacheKey::Block(number);
        if let Some(CacheEntry::Block(block)) = self.cache.get(&cache_key) {
            return Ok(ArchivedBlock::clone(&block));
        }
        let families = [Family::Header, Family::Body, Family::Receipts, Family::Senders];
        let keys: Vec<Bytes> = families.iter().map(|f| ArchiveKey::block(*f, number)).collect();
        let values = request.session.get_many(&keys).await?;
        let rows =
            futures::future::try_join_all(families.iter().zip(values).map(|(family, value)| {
                Self::require_block_row(&request.session, value, *family, number)
            }))
            .await?;
        let (header, hash, body, receipts) = self
            .decode_and_verify_header_body_receipts(number, &rows[0], &rows[1], &rows[2])
            .await?;
        let senders = BlockCodec::decode_senders(&rows[3]).map_err(Self::integrity)?;
        self.verifier.verify_senders(number, &body.transactions, &senders)?;
        self.verify_deposit_nonces_in(request, &header, &senders, &receipts).await?;
        let block = ArchivedBlock { hash, header, body, receipts, senders };
        let bytes = CACHE_ENTRY_OVERHEAD + 2 * rows.iter().map(Bytes::len).sum::<usize>();
        self.cache.insert(cache_key, CacheEntry::Block(Arc::new(block.clone())), bytes);
        Ok(block)
    }

    /// Reads and verifies headers, bodies, and receipts of blocks `first..=last` with one range
    /// read per family sent concurrently. Senders are read only for pre-Canyon Regolith blocks
    /// containing deposit receipts, where `receipts_root` does not cover `deposit_nonce`.
    pub async fn blocks_with_receipts_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        first: u64,
        last: u64,
    ) -> Result<Vec<(Header, BlockBody, Vec<BaseReceipt>)>, ArchiveError> {
        if first > last {
            return Err(ArchiveError::LimitExceeded { reason: "from is above to".to_string() });
        }
        let Some(span) = last.checked_sub(first).and_then(|d| d.checked_add(1)) else {
            return Err(ArchiveError::LimitExceeded {
                reason: "block range overflows u64".to_string(),
            });
        };
        let max_span = self.limits.max_log_candidates.max(1) as u64;
        if span > max_span {
            return Err(ArchiveError::LimitExceeded {
                reason: format!("block range of {span} exceeds the {max_span}-block limit"),
            });
        }
        self.check_range(request, first)?;
        self.check_range(request, last)?;
        let (headers, bodies, receipts) = tokio::try_join!(
            self.block_range_in(request, Family::Header, first, last),
            self.block_range_in(request, Family::Body, first, last),
            self.block_range_in(request, Family::Receipts, first, last),
        )?;
        let mut out = Vec::with_capacity(span as usize);
        let mut deposit_check_indices = Vec::new();
        for (number, ((header, body), receipts)) in
            (first..=last).zip(headers.into_iter().zip(bodies).zip(receipts))
        {
            for (family, found) in
                [(Family::Header, header.0), (Family::Body, body.0), (Family::Receipts, receipts.0)]
            {
                if found != number {
                    return Err(ArchiveError::unavailable(
                        family.domain(),
                        format!("row for block {number} is missing"),
                    ));
                }
            }
            let (header, _, body, receipts) = self
                .decode_and_verify_header_body_receipts(number, &header.1, &body.1, &receipts.1)
                .await?;
            if self.verifier.deposit_nonce_uncovered(header.timestamp)
                && receipts.iter().any(|r| matches!(r, BaseReceipt::Deposit(_)))
            {
                deposit_check_indices.push(out.len());
            }
            out.push((header, body, receipts));
        }
        if out.len() as u64 != last - first + 1 {
            let missing = first + out.len() as u64;
            return Err(ArchiveError::unavailable(
                ArchiveDomain::Header,
                format!("rows for block {missing} are missing"),
            ));
        }
        if !deposit_check_indices.is_empty() {
            // Pre-Canyon Regolith blocks all carry the L1-info deposit receipt; fetch Senders and
            // AccountChanges for the uncovered sub-range in one concurrent range read per family
            // instead of 2 serial gets per block.
            let dep_first = out[deposit_check_indices[0]].0.number;
            let dep_last = out[*deposit_check_indices.last().expect("non-empty")].0.number;
            let (sender_rows, change_rows) = tokio::try_join!(
                self.block_range_in(request, Family::Senders, dep_first, dep_last),
                self.block_range_in(request, Family::AccountChanges, dep_first, dep_last),
            )?;
            let mut sender_iter = sender_rows.into_iter().peekable();
            let mut change_iter = change_rows.into_iter().peekable();
            for idx in deposit_check_indices {
                let (header, body, receipts) = &out[idx];
                let number = header.number;
                while sender_iter.peek().is_some_and(|(n, _)| *n < number) {
                    sender_iter.next();
                }
                let senders_raw = match sender_iter.next() {
                    Some((n, raw)) if n == number => raw,
                    _ => {
                        return Err(ArchiveError::unavailable(
                            ArchiveDomain::Senders,
                            format!("row for block {number} is missing"),
                        ));
                    }
                };
                while change_iter.peek().is_some_and(|(n, _)| *n < number) {
                    change_iter.next();
                }
                let changes_raw = match change_iter.next() {
                    Some((n, raw)) if n == number => raw,
                    _ => {
                        return Err(ArchiveError::unavailable(
                            ArchiveDomain::AccountChanges,
                            format!("row for block {number} is missing"),
                        ));
                    }
                };
                let senders = BlockCodec::decode_senders(&senders_raw).map_err(Self::integrity)?;
                self.verifier.verify_senders(number, &body.transactions, &senders)?;
                let changes =
                    Arc::new(AccountChange::decode(&changes_raw).map_err(Self::integrity)?);
                self.verifier.verify_deposit_nonces(header, &senders, receipts, &changes)?;
                self.cache.insert(
                    AccountChange::cache_key(number),
                    AccountChange::entry(Arc::clone(&changes)),
                    AccountChange::bytes(&changes),
                );
            }
        }
        Ok(out)
    }

    /// Block `block`'s `T` changes, served from [`Self::cache`] or fetched and cached.
    pub async fn changes_cached<T: ChangeRow>(
        &self,
        request: &ArchiveRequest<S::Session>,
        block: u64,
    ) -> Result<Arc<Vec<T>>, ArchiveError> {
        if let Some(row) = self.cache.get(&T::cache_key(block)).and_then(T::from_entry) {
            return Ok(row);
        }
        let family = T::FAMILY;
        let raw = request.session.get(&ArchiveKey::block(family, block)).await?;
        let raw = Self::require_block_row(&request.session, raw, family, block).await?;
        let row = Arc::new(T::decode(&raw).map_err(Self::integrity)?);
        self.cache.insert(T::cache_key(block), T::entry(Arc::clone(&row)), T::bytes(&row));
        Ok(row)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        ops::ControlFlow,
        sync::{
            Mutex,
            atomic::{AtomicU64, AtomicUsize, Ordering},
        },
    };

    use alloy_primitives::{Address, B256, Bloom, Bytes as AlloyBytes, U256};
    use async_trait::async_trait;
    use base_common_consensus::DepositReceiptExt;
    use exoware_sdk::{RangeMode, prune_policy::PrunePolicy};

    use super::*;
    use crate::{
        AccountInfo, AuditFinding, ExowareArchive, LogFilter, ReadCache, ReaderLimits,
        SegmentAuditor, VALUE_PART_LEN,
        test_utils::{
            ChainFixture, FaultyStore, FixtureNode, TEST_N, TestSimulator, bounded, fixture_config,
            publish_through, published, reader,
        },
    };

    #[tokio::test(flavor = "multi_thread")]
    async fn block_range_reassembles_parts() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture_config(&fixture, TEST_N, 0, None);
            let archive = sim.archive("t-range-parts/", &config).await;
            let full = Bytes::from(vec![7u8; VALUE_PART_LEN]);
            let values: [(u64, Vec<Bytes>); 3] = [
                (10, vec![full.clone(), Bytes::from_static(b"ten")]),
                (11, vec![Bytes::from_static(b"eleven")]),
                (12, vec![full.clone(), full.clone(), Bytes::new()]),
            ];
            for (number, parts) in &values {
                for (part, value) in parts.iter().enumerate() {
                    let key = if part == 0 {
                        ArchiveKey::block(Family::Body, *number)
                    } else {
                        ArchiveKey::block_part(Family::Body, *number, part as u16)
                    };
                    archive.store.put(&[(key, value.clone())]).await.unwrap();
                }
            }
            let faulty = Arc::new(FaultyStore::new(Arc::clone(&archive.store), vec![]));
            let r = reader(
                ExowareArchive::new(Arc::clone(&faulty)),
                FixtureNode::new(Arc::clone(&fixture)),
            )
            .await;
            assert_eq!(faulty.take_gets(), vec![ArchiveKey::config()]);
            let request = r.begin().await.unwrap();
            let found = r.block_range_in(&request, Family::Body, 10, 12).await.unwrap();
            let expected: Vec<(u64, Bytes)> =
                values.iter().map(|(n, parts)| (*n, Bytes::from(parts.concat()))).collect();
            assert_eq!(found, expected);
            assert!(faulty.take_gets().is_empty(), "continuation parts read via range, not get");
            let short = r.block_range_in(&request, Family::Body, 11, 11).await.unwrap();
            assert_eq!(short, vec![(11, Bytes::from_static(b"eleven"))]);
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tampered_rows_bloom_and_regolith_nonces_rejected() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t-tamper/").await;

            // 1. Overwritten receipts row rejected on block and log reads and caught by audit.
            let foreign = BlockCodec::encode_receipts(&fixture.blocks[11].receipts);
            archive
                .store
                .put(&[(ArchiveKey::block(Family::Receipts, 10), Bytes::from(foreign))])
                .await
                .unwrap();
            let r = reader(archive.clone(), FixtureNode::new(Arc::clone(&fixture))).await;
            assert!(matches!(
                r.block(10).await,
                Err(ArchiveError::Unavailable { domain: ArchiveDomain::Receipts, .. })
            ));
            let filter10 = LogFilter { from: 10, to: 10, ..Default::default() };
            assert!(matches!(
                r.logs(&filter10).await,
                Err(ArchiveError::Unavailable { domain: ArchiveDomain::Receipts, .. })
            ));
            let auditor = SegmentAuditor::new(archive.clone(), r.config, fixture.verifier());
            let report = auditor.audit_segment(1).await.unwrap();
            assert!(matches!(
                report.findings.as_slice(),
                [AuditFinding::BlockInvalid { block: 10, .. }]
            ));

            // 2. Tampered header with zeroed logs_bloom rejected on wildcard bloom scan.
            let mut zeroed_bloom = fixture.blocks[3].header.clone();
            assert_ne!(zeroed_bloom.logs_bloom, Bloom::ZERO, "block 3 emits logs");
            zeroed_bloom.logs_bloom = Bloom::ZERO;
            archive
                .store
                .put(&[(
                    ArchiveKey::block(Family::Header, 3),
                    Bytes::from(BlockCodec::encode_header(&zeroed_bloom)),
                )])
                .await
                .unwrap();
            let wildcard = LogFilter { from: 1, to: 5, ..Default::default() };
            assert!(
                matches!(
                    r.logs(&wildcard).await,
                    Err(ArchiveError::Unavailable { domain: ArchiveDomain::Header, .. })
                ),
                "wildcard bloom scan must reject tampered header with zeroed bloom"
            );

            // 3. Regolith deposit-nonce corruption passes receipt root but is rejected on read,
            // and a tampered changeset row must not poison ReadCache once repaired.
            let orig_changes =
                BlockCodec::encode_account_changes(1, &fixture.blocks[1].account_changes).unwrap();
            let mut tampered_changes = fixture.blocks[1].account_changes.clone();
            for change in &mut tampered_changes {
                if let Some(info) = &mut change.before {
                    info.nonce = info.nonce.wrapping_add(77);
                }
            }
            archive
                .store
                .put(&[(
                    ArchiveKey::block(Family::AccountChanges, 1),
                    Bytes::from(BlockCodec::encode_account_changes(1, &tampered_changes).unwrap()),
                )])
                .await
                .unwrap();
            assert!(matches!(
                r.block(1).await,
                Err(ArchiveError::Unavailable { domain: ArchiveDomain::Receipts, .. })
            ));
            archive
                .store
                .put(&[(ArchiveKey::block(Family::AccountChanges, 1), Bytes::from(orig_changes))])
                .await
                .unwrap();
            assert_eq!(
                r.block(1).await.expect("repaired changeset succeeds without cache poisoning").hash,
                fixture.blocks[1].hash(),
            );

            // Range-span overflow and cap are rejected before allocating.
            let req = r.begin().await.unwrap();
            assert!(matches!(
                r.block_range_in(&req, Family::Header, 0, u64::MAX).await,
                Err(ArchiveError::LimitExceeded { .. })
            ));
            assert!(matches!(
                r.blocks_with_receipts_in(&req, 0, u64::MAX).await,
                Err(ArchiveError::LimitExceeded { .. })
            ));
            let over = r.limits.max_log_candidates as u64;
            assert!(matches!(
                r.block_range_in(&req, Family::Header, 0, over).await,
                Err(ArchiveError::LimitExceeded { .. })
            ));

            let mut corrupt_receipts = fixture.blocks[1].receipts.clone();
            corrupt_receipts[0].as_deposit_receipt_mut().expect("deposit").deposit_nonce =
                Some(999);
            archive
                .store
                .put(&[(
                    ArchiveKey::block(Family::Receipts, 1),
                    Bytes::from(BlockCodec::encode_receipts(&corrupt_receipts)),
                )])
                .await
                .unwrap();
            let r_fresh = reader(archive.clone(), FixtureNode::new(Arc::clone(&fixture))).await;
            assert!(matches!(
                r_fresh.block(1).await,
                Err(ArchiveError::Unavailable { domain: ArchiveDomain::Receipts, .. })
            ));
        })
        .await;
    }

    /// Hand-rolled [`NodeState`] wrapper so tests can flip `canonical_hash(target)` dynamically
    /// across requests on the same reader while delegating all other blocks and state to
    /// [`FixtureNode`].
    struct OverrideHashNode {
        inner: FixtureNode,
        target: u64,
        override_hash: Mutex<Option<Option<B256>>>,
    }

    #[async_trait]
    impl NodeState for OverrideHashNode {
        async fn canonical_hash(&self, number: u64) -> Result<Option<B256>, ArchiveError> {
            if number == self.target
                && let Some(override_hash) = *self.override_hash.lock().unwrap()
            {
                return Ok(override_hash);
            }
            self.inner.canonical_hash(number).await
        }

        async fn account_at(
            &self,
            block: u64,
            address: Address,
        ) -> Result<Option<AccountInfo>, ArchiveError> {
            self.inner.account_at(block, address).await
        }

        async fn storage_at(
            &self,
            block: u64,
            address: Address,
            slot: B256,
        ) -> Result<U256, ArchiveError> {
            self.inner.storage_at(block, address, slot).await
        }

        async fn bytecode(&self, code_hash: B256) -> Result<Option<AlloyBytes>, ArchiveError> {
            self.inner.bytecode(code_hash).await
        }
    }

    /// When the node has no canonical hash for a block, `verify_header` must return `Unavailable`
    /// and never cache the store's marker hash or dependent block, so a later different canonical
    /// hash from the node is still enforced.
    #[tokio::test(flavor = "multi_thread")]
    async fn missing_canonical_hash_is_refused_and_not_cached() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture_config(&fixture, TEST_N, 0, None);
            let archive = sim.archive("no-canonical/", &config).await;
            publish_through(&archive, &fixture, config, 0).await;

            let node = Arc::new(OverrideHashNode {
                inner: FixtureNode::new(Arc::clone(&fixture)),
                target: 3,
                override_hash: Mutex::new(Some(None)),
            });
            let r = ArchiveReader::open(
                archive,
                fixture.verifier(),
                Arc::clone(&node),
                fixture.chain_spec.chain().id(),
                fixture.blocks[0].hash(),
                ReaderLimits::default(),
            )
            .await
            .unwrap();

            // 1. Node returns None: header and block reads fail and neither cache entry is filled.
            assert!(
                matches!(
                    r.block(3).await,
                    Err(ArchiveError::Unavailable { domain: ArchiveDomain::Header, .. })
                ),
                "block read must fail when node has no canonical hash"
            );
            assert!(
                r.cache.get(&CacheKey::HeaderHash(3)).is_none(),
                "unverified store hash must not populate canonical header cache"
            );
            assert!(
                r.cache.get(&CacheKey::Block(3)).is_none(),
                "unverified block must not populate verified block cache"
            );

            // 2. Node later returns a different canonical hash: must still reject the stored block.
            *node.override_hash.lock().unwrap() = Some(Some(B256::repeat_byte(0xee)));
            assert!(
                matches!(
                    r.block(3).await,
                    Err(ArchiveError::Unavailable { domain: ArchiveDomain::Header, .. })
                ),
                "different canonical hash from node must reject stored header"
            );

            // 3. Once the node serves the matching canonical hash, the read succeeds and caches.
            *node.override_hash.lock().unwrap() = None;
            let block = r.block(3).await.expect("matching canonical hash verifies block");
            assert_eq!(block.hash, fixture.blocks[3].header.hash_slow());
        })
        .await;
    }

    /// Hand-rolled streaming session yielding an oversized chain of continuation parts so tests
    /// can assert `read_parts` and `block_range_in` abort at the byte/part cap without draining
    /// the entire stream.
    #[derive(Debug)]
    struct OversizedStreamSession {
        rows: Vec<(Bytes, Bytes)>,
        streamed: Arc<AtomicUsize>,
        last_limit: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl StoreSession for OversizedStreamSession {
        async fn get(&self, _key: &Bytes) -> Result<Option<Bytes>, ArchiveError> {
            Ok(None)
        }

        async fn get_many(&self, _keys: &[Bytes]) -> Result<Vec<Option<Bytes>>, ArchiveError> {
            Ok(Vec::new())
        }

        async fn range(
            &self,
            _start: &Bytes,
            _end: &Bytes,
            _limit: usize,
            _mode: RangeMode,
        ) -> Result<Vec<(Bytes, Bytes)>, ArchiveError> {
            panic!("oversized continuation test must stream via range_visit, not buffer range()");
        }

        async fn range_visit(
            &self,
            start: &Bytes,
            end: &Bytes,
            limit: usize,
            visit: &mut (dyn FnMut(Bytes, Bytes) -> Result<ControlFlow<()>, ArchiveError> + Send),
        ) -> Result<(), ArchiveError> {
            self.last_limit.store(limit, Ordering::Relaxed);
            let mut emitted = 0usize;
            for (k, v) in &self.rows {
                if k < start || k > end {
                    continue;
                }
                if emitted >= limit {
                    break;
                }
                emitted += 1;
                self.streamed.fetch_add(1, Ordering::Relaxed);
                if visit(k.clone(), v.clone())?.is_break() {
                    break;
                }
            }
            Ok(())
        }

        async fn range_within(
            &self,
            _start: &Bytes,
            _end: &Bytes,
            _limit: usize,
            _max_bytes: usize,
        ) -> Result<(Vec<(Bytes, Bytes)>, bool), ArchiveError> {
            Ok((Vec::new(), false))
        }

        fn calls(&self) -> u64 {
            0
        }

        fn observed(&self) -> Option<u64> {
            None
        }
    }

    /// Oversized continuation streams must fail at the assembled byte cap without reading the
    /// remainder of the stream in both `read_parts` and `block_range_in`.
    #[tokio::test(flavor = "multi_thread")]
    async fn oversized_continuation_stream_stops_at_cap() {
        bounded(async {
            let full_part = Bytes::from(vec![0xab; VALUE_PART_LEN]);
            let total_parts = 40u16;

            // 1. Direct `read_parts` with 40 continuation parts after a full base row.
            let mut part_rows = Vec::with_capacity(usize::from(total_parts));
            for part in 1..=total_parts {
                part_rows.push((ArchiveKey::block_part(Family::Body, 0, part), full_part.clone()));
            }
            let streamed = Arc::new(AtomicUsize::new(0));
            let last_limit = Arc::new(AtomicUsize::new(0));
            let session = OversizedStreamSession {
                rows: part_rows,
                streamed: Arc::clone(&streamed),
                last_limit: Arc::clone(&last_limit),
            };
            let assembly = ValueParts::default().assemble(Family::Body, 0, full_part.clone()).unwrap();
            let max_legal = assembly.max_remaining_parts();
            let err = ArchiveReader::<DummyStore, FixtureNode>::read_parts(&session, assembly)
                .await
                .expect_err("oversized continuation chain must fail");
            assert!(
                matches!(err, ArchiveError::Unavailable { domain: ArchiveDomain::Body, .. }),
                "expected Unavailable for Body, got {err:?}"
            );
            assert_eq!(
                last_limit.load(Ordering::Relaxed),
                max_legal,
                "read_parts must cap store range limit from remaining byte budget"
            );
            let read_count = streamed.load(Ordering::Relaxed);
            assert!(
                read_count <= max_legal && read_count < usize::from(total_parts),
                "read_parts must stop at the byte/part cap ({max_legal}), read {read_count} of {total_parts}"
            );

            // 2. `block_range_in` over blocks 0..=2 where block 0 has 40 full continuation parts.
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture_config(&fixture, TEST_N, 0, None);
            let archive = sim.archive("range-cap/", &config).await;
            let r = reader(archive, FixtureNode::new(Arc::clone(&fixture))).await;

            let mut range_rows = Vec::with_capacity(usize::from(total_parts) + 3);
            range_rows.push((ArchiveKey::block(Family::Body, 0), full_part.clone()));
            for part in 1..=total_parts {
                range_rows.push((ArchiveKey::block_part(Family::Body, 0, part), full_part.clone()));
            }
            range_rows.push((ArchiveKey::block(Family::Body, 1), Bytes::from_static(b"ok1")));
            range_rows.push((ArchiveKey::block(Family::Body, 2), Bytes::from_static(b"ok2")));

            let range_streamed = Arc::new(AtomicUsize::new(0));
            let range_session = OversizedStreamSession {
                rows: range_rows,
                streamed: Arc::clone(&range_streamed),
                last_limit: Arc::new(AtomicUsize::new(0)),
            };
            #[derive(Debug)]
            struct DummyStore;
            #[async_trait]
            impl ArchiveStore for DummyStore {
                type Session = OversizedStreamSession;
                fn session(&self) -> Self::Session {
                    unreachable!()
                }
                fn fixed_session(&self, _floor: Option<u64>) -> Self::Session {
                    unreachable!()
                }
                async fn put(&self, _rows: &[(Bytes, Bytes)]) -> Result<u64, ArchiveError> {
                    unreachable!()
                }
                async fn prune(&self, _policies: &[PrunePolicy]) -> Result<(), ArchiveError> {
                    unreachable!()
                }
                fn key_prefix_len(&self) -> usize {
                    0
                }
            }
            let streaming_reader = ArchiveReader {
                archive: ExowareArchive::new(Arc::new(DummyStore)),
                config: r.config,
                verifier: r.verifier.clone(),
                node: Arc::clone(&r.node),
                limits: r.limits,
                cache: ReadCache::new(0),
                head: Mutex::default(),
            };
            let req = ArchiveRequest {
                session: range_session,
                snapshot: None,
                lowest_block: AtomicU64::new(u64::MAX),
                cached_head: false,
            };
            let err = streaming_reader
                .block_range_in(&req, Family::Body, 0, 2)
                .await
                .expect_err("oversized block_range_in must fail at assembled byte cap");
            assert!(
                matches!(err, ArchiveError::Unavailable { domain: ArchiveDomain::Body, .. }),
                "expected Unavailable for Body, got {err:?}"
            );
            let range_count = range_streamed.load(Ordering::Relaxed);
            assert!(
                range_count <= max_legal + 1 && range_count < usize::from(total_parts),
                "block_range_in must stop at the cap without reading all {total_parts} parts, read {range_count}"
            );
        })
        .await;
    }
}
