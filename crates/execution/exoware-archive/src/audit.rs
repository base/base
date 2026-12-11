//! On-demand segment audit: rebuild every row from the stored block rows and compare.
//!
//! Unconditional `Put`s cannot prevent an overwrite, so the audit detects it: it verifies
//! header linkage and roots, rebuilds the segment deterministically batch-by-batch, compares
//! every rebuilt row with the stored one (catching deleted or altered postings), reports
//! unexpected keys in enumerable block families (`0x10`–`0x15`), and recomputes the digest
//! against the marker.

use std::collections::BTreeMap;

use alloy_primitives::{B256, hex};
use bytes::Bytes;

use crate::{
    ArchiveConfig, ArchiveDomain, ArchiveError, ArchiveKey, ArchiveMetrics, ArchiveStore,
    BlockCodec, BlockData, BlockVerifier, DEFAULT_EXPORT_BATCH_BLOCKS, DEFAULT_MAX_BATCH_ROWS,
    ExowareArchive, Family, PartAssembly, SegmentBuilder, SegmentDigest, StoreSession, ValueParts,
};

/// One problem found by an audit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuditFinding {
    /// The segment has no marker.
    MarkerMissing,
    /// A block row is absent.
    BlockRowMissing {
        /// Family.
        family: Family,
        /// Block number.
        block: u64,
    },
    /// A block's rows do not decode or fail verification.
    BlockInvalid {
        /// Block number.
        block: u64,
        /// Reason.
        reason: String,
    },
    /// Headers do not link or do not end at the marker's hash.
    LinkageInvalid {
        /// Reason.
        reason: String,
    },
    /// A rebuilt row is absent from the store.
    RowMissing {
        /// Family.
        family: Family,
        /// Hex key.
        key: String,
    },
    /// A stored row differs from the rebuilt one.
    RowMismatch {
        /// Family.
        family: Family,
        /// Hex key.
        key: String,
    },
    /// A stored key in an enumerable family that the rebuild does not produce.
    UnexpectedRow {
        /// Family of the scanned range.
        family: Family,
        /// Hex key.
        key: String,
    },
    /// The rebuilt marker differs from the stored one.
    MarkerMismatch {
        /// Stored digest.
        stored: B256,
        /// Rebuilt digest.
        rebuilt: B256,
    },
    /// The digest of the stored rows differs from the marker's.
    DigestMismatch {
        /// Marker digest.
        marker: B256,
        /// Digest of the stored rows.
        stored_rows: B256,
    },
}

/// Result of auditing one segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditReport {
    /// Segment number.
    pub segment: u64,
    /// Problems found; empty when the segment is intact.
    pub findings: Vec<AuditFinding>,
}

impl AuditReport {
    /// Whether no problem was found.
    pub const fn is_clean(&self) -> bool {
        self.findings.is_empty()
    }
}

/// One block's value of one family while the audit reads its rows.
#[derive(Debug, Clone)]
pub enum AuditCell {
    /// No base row seen.
    Missing,
    /// Base row seen; continuation parts are appended as they arrive.
    Building(PartAssembly),
    /// A finding was recorded for the value.
    Failed,
}

/// State carried across the batches of one audit.
#[derive(Debug)]
pub struct AuditPass {
    /// Rebuilds the segment's rows and marker batch by batch.
    pub builder: SegmentBuilder,
    /// Digest of the rows found in the store.
    pub stored: SegmentDigest,
    /// Hash of the last block of the previous batch.
    pub parent: Option<B256>,
    /// Data problems found so far (missing, invalid, or unlinked block rows).
    pub findings: Vec<AuditFinding>,
    /// Stored keys of block families that the rebuild does not produce.
    pub unexpected: Vec<AuditFinding>,
}

/// Audits published segments.
#[derive(Debug)]
pub struct SegmentAuditor<S> {
    /// Archive handle.
    pub archive: ExowareArchive<S>,
    /// Archive config.
    pub config: ArchiveConfig,
    /// Root and sender checks.
    pub verifier: BlockVerifier,
    /// Blocks read and rebuilt at a time, as the exporter streams them.
    pub batch_blocks: u64,
}

impl<S: ArchiveStore> SegmentAuditor<S> {
    /// Creates an auditor that reads [`DEFAULT_EXPORT_BATCH_BLOCKS`] blocks at a time.
    pub const fn new(
        archive: ExowareArchive<S>,
        config: ArchiveConfig,
        verifier: BlockVerifier,
    ) -> Self {
        Self { archive, config, verifier, batch_blocks: DEFAULT_EXPORT_BATCH_BLOCKS }
    }

    /// Audits segment `segment`. Store errors are returned; data problems are findings.
    pub async fn audit_segment(&self, segment: u64) -> Result<AuditReport, ArchiveError> {
        let session = self.archive.store.session();
        let Some(marker) = ExowareArchive::<S>::marker(&session, segment).await? else {
            return Ok(Self::report(segment, vec![AuditFinding::MarkerMissing]));
        };
        let first = self.config.first_block(segment);
        let last = self.config.last_block(segment);
        let mut pass = AuditPass {
            builder: SegmentBuilder::new(&self.config, segment),
            stored: SegmentDigest::default(),
            parent: None,
            findings: Vec::new(),
            unexpected: Vec::new(),
        };
        let size = self.batch_blocks.max(1);
        for start in (first..=last).step_by(size as usize) {
            self.audit_batch(&session, &mut pass, start, last.min(start + size - 1)).await?;
        }
        let with_unexpected = |unexpected: Vec<AuditFinding>, findings: Vec<AuditFinding>| {
            let mut all = unexpected;
            all.extend(findings);
            Self::report(segment, all)
        };
        if !pass.findings.is_empty() {
            return Ok(with_unexpected(pass.unexpected, pass.findings));
        }
        if pass.parent != Some(marker.last_hash) {
            pass.findings.push(AuditFinding::LinkageInvalid {
                reason: format!(
                    "segment's last header does not hash to the marker's {}",
                    marker.last_hash
                ),
            });
            return Ok(with_unexpected(pass.unexpected, pass.findings));
        }
        let rebuilt = pass.builder.finish()?;
        if rebuilt.marker != marker {
            pass.findings.push(AuditFinding::MarkerMismatch {
                stored: marker.digest,
                rebuilt: rebuilt.marker.digest,
            });
        }
        for chunk in rebuilt.index_rows.chunks(DEFAULT_MAX_BATCH_ROWS) {
            let keys: Vec<Bytes> = chunk.iter().map(|(k, _)| k.clone()).collect();
            let found = session.get_many(&keys).await?;
            for ((key, expected), found) in chunk.iter().zip(&found) {
                let family = ArchiveKey::family(key).unwrap_or(Family::Config);
                match found {
                    None => {
                        pass.findings
                            .push(AuditFinding::RowMissing { family, key: hex::encode(key) });
                    }
                    Some(value) => {
                        if value != expected {
                            pass.findings
                                .push(AuditFinding::RowMismatch { family, key: hex::encode(key) });
                        }
                        pass.stored.update(family, key, value);
                    }
                }
            }
        }
        let stored_rows = pass.stored.finish();
        if stored_rows != marker.digest {
            pass.findings.push(AuditFinding::DigestMismatch { marker: marker.digest, stored_rows });
        }
        Ok(with_unexpected(pass.unexpected, pass.findings))
    }

    /// Reads, checks, and rebuilds blocks `from..=to` of the segment.
    async fn audit_batch(
        &self,
        session: &S::Session,
        pass: &mut AuditPass,
        from: u64,
        to: u64,
    ) -> Result<(), ArchiveError> {
        let n = (to - from + 1) as usize;
        let parts = ValueParts::default();
        let mut columns: Vec<Vec<Option<Bytes>>> = Vec::with_capacity(Family::BLOCK.len());
        let mut stored_rows: BTreeMap<Bytes, Bytes> = BTreeMap::new();
        let page = n.saturating_mul(2).saturating_add(1);
        for family in Family::BLOCK {
            let next_key = to.checked_add(1).map(|next| ArchiveKey::block(family, next));
            let end = next_key.clone().unwrap_or_else(|| {
                let mut end = ArchiveKey::block(family, to).to_vec();
                end.extend([0xff; 64]);
                Bytes::from(end)
            });
            let mut cells: Vec<AuditCell> = vec![AuditCell::Missing; n];
            let mut cursor = ArchiveKey::block(family, from);
            while cursor <= end {
                let (rows, stopped) =
                    session.range_within(&cursor, &end, page, parts.max_assembled_bytes).await?;
                if rows.is_empty() {
                    if stopped {
                        let block = ArchiveKey::number(&cursor)
                            .filter(|b| (from..=to).contains(b))
                            .unwrap_or(from);
                        pass.findings.push(AuditFinding::BlockInvalid {
                            block,
                            reason: format!(
                                "stored {family:?} row exceeds the {}-byte assembled limit",
                                parts.max_assembled_bytes
                            ),
                        });
                        cells[(block - from) as usize] = AuditCell::Failed;
                        stored_rows.clear();
                    }
                    break;
                }
                let full = rows.len() == page;
                let mut next_cursor = rows.last().map(|(last, _)| {
                    let mut next = last.to_vec();
                    next.push(0);
                    Bytes::from(next)
                });
                for (key, value) in rows {
                    if next_key.as_ref() == Some(&key) {
                        continue;
                    }
                    pass.stored.update(family, &key, &value);
                    let Some(number) = ArchiveKey::number(&key).filter(|b| {
                        (from..=to).contains(b) && ArchiveKey::family(&key) == Some(family)
                    }) else {
                        pass.unexpected
                            .push(AuditFinding::UnexpectedRow { family, key: hex::encode(&key) });
                        continue;
                    };
                    let cell = &mut cells[(number - from) as usize];
                    match (ArchiveKey::part(&key), &mut *cell) {
                        (None, _) => match parts.assemble(family, number, value.clone()) {
                            Ok(assembly) => *cell = AuditCell::Building(assembly),
                            Err(err) => {
                                pass.findings.push(AuditFinding::BlockInvalid {
                                    block: number,
                                    reason: err.to_string(),
                                });
                                *cell = AuditCell::Failed;
                            }
                        },
                        (Some(_), AuditCell::Building(assembly))
                            if assembly.next_part().is_none() =>
                        {
                            pass.unexpected.push(AuditFinding::UnexpectedRow {
                                family,
                                key: hex::encode(&key),
                            });
                            continue;
                        }
                        (Some(part), AuditCell::Building(assembly))
                            if assembly.next_part() != Some(part) =>
                        {
                            let missing = assembly.next_key().unwrap_or_default();
                            pass.findings.push(AuditFinding::RowMissing {
                                family,
                                key: hex::encode(&missing),
                            });
                            *cell = AuditCell::Failed;
                        }
                        (Some(part), AuditCell::Building(assembly)) => {
                            if let Err(err) = assembly.push(part, &value) {
                                pass.findings.push(AuditFinding::BlockInvalid {
                                    block: number,
                                    reason: err.to_string(),
                                });
                                *cell = AuditCell::Failed;
                            }
                        }
                        (Some(_), AuditCell::Missing | AuditCell::Failed) => {}
                    }
                    if matches!(cell, AuditCell::Failed) {
                        stored_rows.clear();
                        // Jump past any remaining continuation rows of this failed block.
                        if let Some(after) = number.checked_add(1) {
                            let skip = ArchiveKey::block(family, after);
                            if next_cursor.as_ref().is_none_or(|c| skip > *c) {
                                next_cursor = Some(skip);
                            }
                        }
                    } else if pass.findings.is_empty() && matches!(cell, AuditCell::Building(_)) {
                        stored_rows.insert(key, value);
                    }
                }
                if !full && !stopped {
                    break;
                }
                let Some(next) = next_cursor else { break };
                cursor = next;
            }
            let mut column = Vec::with_capacity(n);
            for (i, cell) in cells.into_iter().enumerate() {
                let block = from + i as u64;
                column.push(match cell {
                    AuditCell::Missing => {
                        pass.findings.push(AuditFinding::BlockRowMissing { family, block });
                        None
                    }
                    AuditCell::Failed => None,
                    AuditCell::Building(assembly) => match assembly.next_key() {
                        Some(missing) => {
                            pass.findings.push(AuditFinding::RowMissing {
                                family,
                                key: hex::encode(&missing),
                            });
                            None
                        }
                        None => assembly.finish().ok(),
                    },
                });
            }
            columns.push(column);
        }
        if !pass.findings.is_empty() {
            return Ok(());
        }
        let mut blocks = Vec::with_capacity(n);
        for (i, number) in (from..=to).enumerate() {
            let cell = |family: usize| columns[family][i].as_deref().unwrap_or_default();
            match self.decode_block(number, cell) {
                Ok(block) => blocks.push(block),
                Err(err) => pass
                    .findings
                    .push(AuditFinding::BlockInvalid { block: number, reason: err.to_string() }),
            }
        }
        if !pass.findings.is_empty() {
            return Ok(());
        }
        for block in &blocks {
            if pass.parent.is_some_and(|parent| block.header.parent_hash != parent) {
                pass.findings.push(AuditFinding::LinkageInvalid {
                    reason: format!(
                        "header {} does not link to header {}",
                        block.number(),
                        block.number() - 1
                    ),
                });
                return Ok(());
            }
            pass.parent = Some(block.hash());
        }
        let rebuilt = pass.builder.push_batch(&blocks)?;
        for (key, expected) in rebuilt {
            let family = ArchiveKey::family(&key).unwrap_or(Family::Config);
            match stored_rows.get(&key) {
                None => {
                    pass.findings.push(AuditFinding::RowMissing { family, key: hex::encode(&key) })
                }
                Some(value) if *value != expected => {
                    pass.findings
                        .push(AuditFinding::RowMismatch { family, key: hex::encode(&key) });
                }
                Some(_) => {}
            }
        }
        Ok(())
    }

    /// Decodes and verifies block `number` from its six block-family values.
    fn decode_block<'a>(
        &self,
        number: u64,
        cell: impl Fn(usize) -> &'a [u8],
    ) -> Result<BlockData, ArchiveError> {
        let block = BlockData {
            header: BlockCodec::decode_header(cell(0))?,
            body: BlockCodec::decode_body(cell(1))?,
            receipts: BlockCodec::decode_receipts(cell(2))?,
            senders: BlockCodec::decode_senders(cell(3))?,
            account_changes: BlockCodec::decode_account_changes(cell(4))?,
            storage_changes: BlockCodec::decode_storage_changes(cell(5))?,
        };
        if block.number() != number {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::Header,
                format!("holds header {}", block.number()),
            ));
        }
        self.verifier.verify_block(&block)?;
        Ok(block)
    }

    /// Builds a report, counting a dirty segment as a fault.
    pub fn report(segment: u64, findings: Vec<AuditFinding>) -> AuditReport {
        if !findings.is_empty() {
            ArchiveMetrics::faults(ArchiveDomain::Marker.name()).increment(1);
        }
        AuditReport { segment, findings }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use exoware_sdk::{
        prune_policy::{GroupBy, KeysScope, PrunePolicy, RetainPolicy},
        selector::Selector,
    };

    use super::*;
    use crate::test_utils::{
        ChainFixture, TEST_N, TEST_TIMEOUT, TestSimulator, fixture_config, publish_through,
    };

    /// Audit detects a deleted posting, an extra block-family key, and produces identical
    /// findings regardless of batch size.
    #[tokio::test(flavor = "multi_thread")]
    async fn audit_detects_missing_posting_and_extra_row_across_batch_sizes() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture_config(&fixture, TEST_N, 0, None);
            let archive = sim.archive("t-audit/", &config).await;
            publish_through(&archive, &fixture, config, 1).await;

            let mut auditor = SegmentAuditor::new(archive.clone(), config, fixture.verifier());
            assert!(auditor.audit_segment(1).await.unwrap().is_clean(), "clean segment");

            // Delete one log-address posting row.
            let deleted = ArchiveKey::log_address(fixture.contracts[0], 1);
            archive
                .store
                .prune(&[PrunePolicy {
                    scope: KeysScope {
                        selector: Selector { prefix: deleted.clone(), payload_regex: "^$".into() },
                        group_by: GroupBy::default(),
                        order_by: None,
                    },
                    retain: RetainPolicy::DropAll,
                }])
                .await
                .unwrap();
            let report = auditor.audit_segment(1).await.unwrap();
            assert!(report.findings.contains(&AuditFinding::RowMissing {
                family: Family::LogAddress,
                key: hex::encode(&deleted),
            }));
            assert!(
                report.findings.iter().any(|f| matches!(f, AuditFinding::DigestMismatch { .. })),
                "digest reflects deleted row"
            );

            // Add an extra malformed key inside segment 0's header range.
            let mut extra = ArchiveKey::block(Family::Header, 7).to_vec();
            extra.push(0x99);
            let extra = Bytes::from(extra);
            archive.store.put(&[(extra.clone(), Bytes::from_static(b"junk"))]).await.unwrap();
            let whole = auditor.audit_segment(0).await.unwrap();
            assert!(whole.findings.contains(&AuditFinding::UnexpectedRow {
                family: Family::Header,
                key: hex::encode(&extra),
            }));
            auditor.batch_blocks = 3;
            assert_eq!(
                auditor.audit_segment(0).await.unwrap(),
                whole,
                "audit findings are independent of batch size"
            );
        })
        .await
        .expect("test timed out");
    }
}
