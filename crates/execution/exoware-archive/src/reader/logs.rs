//! Log index algebra (`0x04`/`0x05`), verified wildcard bloom scans (`0x10`), and bounded
//! concurrent chunked log filtering.
//!
//! Wildcard queries verify every scanned header against its local canonical hash before trusting
//! `logs_bloom == 0` (T1). Indexed queries pipeline posting reads (`LOG_POSTINGS_IN_FLIGHT`) and
//! block chunks (`LOG_CHUNKS_IN_FLIGHT`) while enforcing alternative, candidate, and max-log
//! limits (T6).

use std::collections::BTreeMap;

use alloy_primitives::Bloom;
use base_common_consensus::BaseTimeUpdateTx;
use bytes::Bytes;
use exoware_sdk::RangeMode;
use futures::StreamExt;
use roaring::RoaringBitmap;

use super::{
    ArchiveReader, ArchiveRequest, HEADER_PAGE, LOG_BLOCKS_PER_READ, LOG_CHUNKS_IN_FLIGHT,
    LOG_POSTINGS_IN_FLIGHT,
};
use crate::{
    ArchiveDomain, ArchiveError, ArchiveKey, ArchiveStore, ArchivedLog, BlockCodec, Family,
    LogFilter, NodeState, OffsetSet, StoreSession,
};

impl<S: ArchiveStore, N: NodeState + ?Sized> ArchiveReader<S, N> {
    /// Candidate blocks for `filter` clamped to `[from, to]`.
    pub async fn log_candidates_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        filter: &LogFilter,
    ) -> Result<Vec<u64>, ArchiveError> {
        if filter.from > filter.to {
            return Err(ArchiveError::LimitExceeded { reason: "from is above to".to_string() });
        }
        self.check_range(request, filter.to)?;
        self.check_range(request, filter.from)?;
        if filter.alternatives() > self.limits.max_log_alternatives {
            return Err(ArchiveError::LimitExceeded {
                reason: format!(
                    "{} address and topic alternatives, limit {}",
                    filter.alternatives(),
                    self.limits.max_log_alternatives
                ),
            });
        }
        let candidates = if filter.is_wildcard() {
            self.bloom_candidates(request, filter).await?
        } else {
            self.posting_candidates(request, filter).await?
        };
        if candidates.len() > self.limits.max_log_candidates {
            return Err(ArchiveError::LimitExceeded {
                reason: format!(
                    "{} candidate blocks, limit {}",
                    candidates.len(),
                    self.limits.max_log_candidates
                ),
            });
        }
        Ok(candidates)
    }

    /// Wildcard candidates: blocks whose verified header carries a non-empty `logs_bloom`.
    /// Each header is verified against its node-supplied canonical hash before trusting a zero
    /// bloom so a tampered header cannot silently drop matching logs.
    pub async fn bloom_candidates(
        &self,
        request: &ArchiveRequest<S::Session>,
        filter: &LogFilter,
    ) -> Result<Vec<u64>, ArchiveError> {
        let mut out = Vec::new();
        let mut start = filter.from;
        while start <= filter.to {
            let end = filter.to.min(start.saturating_add(HEADER_PAGE - 1));
            let span = end - start + 1;
            let rows = self.block_range_in(request, Family::Header, start, end).await?;
            if rows.len() as u64 != span {
                return Err(ArchiveError::unavailable(
                    ArchiveDomain::Header,
                    format!("{} of {span} headers present", rows.len()),
                ));
            }
            for (number, value) in rows {
                let header = BlockCodec::decode_header(&value).map_err(Self::integrity)?;
                self.verify_header(number, &header).await?;
                if header.logs_bloom != Bloom::ZERO {
                    out.push(header.number);
                    if out.len() > self.limits.max_log_candidates {
                        return Err(ArchiveError::LimitExceeded {
                            reason: format!(
                                "more than {} candidate blocks",
                                self.limits.max_log_candidates
                            ),
                        });
                    }
                }
            }
            let Some(next) = end.checked_add(1) else { break };
            start = next;
        }
        Ok(out)
    }

    /// Reads every posting of one lookup field across segments `[segments.0, segments.1]`.
    pub async fn postings(
        &self,
        request: &ArchiveRequest<S::Session>,
        family: Family,
        fields: &[u8],
        segments: (u64, u64),
    ) -> Result<BTreeMap<u64, RoaringBitmap>, ArchiveError> {
        let rows = request
            .session
            .range(
                &ArchiveKey::build(family, fields, segments.0),
                &ArchiveKey::build(family, fields, segments.1),
                (segments.1 - segments.0 + 1) as usize,
                RangeMode::Forward,
            )
            .await?;
        let mut out = BTreeMap::new();
        for (key, value) in rows {
            let segment = ArchiveKey::number(&key)
                .filter(|s| (segments.0..=segments.1).contains(s))
                .filter(|_| ArchiveKey::fields(&key) == Some(fields))
                .ok_or_else(|| {
                    ArchiveError::unavailable(
                        family.domain(),
                        "posting range returned a foreign key",
                    )
                })?;
            let set = OffsetSet::decode(family, &value).map_err(Self::integrity)?;
            if set.is_empty() || set.iter().any(|o| u64::from(o) >= self.config.blocks_per_segment)
            {
                return Err(ArchiveError::unavailable(
                    family.domain(),
                    format!("invalid posting in segment {segment}"),
                ));
            }
            out.insert(segment, set.bits);
        }
        Ok(out)
    }

    /// Candidates from postings: `OR(addresses) AND OR(topics at p)` for each constrained `p`,
    /// reading alternative postings concurrently.
    pub async fn posting_candidates(
        &self,
        request: &ArchiveRequest<S::Session>,
        filter: &LogFilter,
    ) -> Result<Vec<u64>, ArchiveError> {
        let segments = (self.config.segment_of(filter.from), self.config.segment_of(filter.to));
        let mut queries: Vec<(usize, Family, Vec<u8>)> = Vec::with_capacity(filter.alternatives());
        let mut group_count = 0usize;
        if !filter.addresses.is_empty() {
            let group = group_count;
            group_count += 1;
            for address in &filter.addresses {
                queries.push((group, Family::LogAddress, address.as_slice().to_vec()));
            }
        }
        for (position, alternatives) in filter.topics.iter().enumerate() {
            if alternatives.is_empty() {
                continue;
            }
            let group = group_count;
            group_count += 1;
            for topic in alternatives {
                let mut fields = Vec::with_capacity(33);
                fields.push(position as u8);
                fields.extend_from_slice(topic.as_slice());
                queries.push((group, Family::LogTopic, fields));
            }
        }
        let mut groups: Vec<BTreeMap<u64, RoaringBitmap>> = vec![BTreeMap::new(); group_count];
        let mut fetches =
            futures::stream::iter(queries.into_iter().map(|(group, family, fields)| async move {
                let postings = self.postings(request, family, &fields, segments).await?;
                Ok::<_, ArchiveError>((group, postings))
            }))
            .buffered(LOG_POSTINGS_IN_FLIGHT);
        while let Some(res) = fetches.next().await {
            let (group, postings) = res?;
            for (segment, bits) in postings {
                *groups[group].entry(segment).or_default() |= bits;
            }
        }
        let mut out = Vec::new();
        let Some((first, rest)) = groups.split_first() else { return Ok(out) };
        for (segment, bits) in first {
            let mut bits = bits.clone();
            for group in rest {
                match group.get(segment) {
                    Some(other) => bits &= other,
                    None => bits.clear(),
                }
            }
            let base = self.config.first_block(*segment);
            for offset in &bits {
                let number = base + u64::from(offset);
                if (filter.from..=filter.to).contains(&number) {
                    if out.len() >= self.limits.max_log_candidates {
                        return Err(ArchiveError::LimitExceeded {
                            reason: format!(
                                "more than {} candidate blocks",
                                self.limits.max_log_candidates
                            ),
                        });
                    }
                    out.push(number);
                }
            }
        }
        Ok(out)
    }

    /// Logs matching `filter`, verified against receipts and headers.
    pub async fn logs_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        filter: &LogFilter,
        max_logs: Option<usize>,
    ) -> Result<Vec<ArchivedLog>, ArchiveError> {
        self.logs_in_chunks(request, filter, max_logs, LOG_BLOCKS_PER_READ).await
    }

    /// [`Self::logs_in`] with `chunk_blocks` candidate blocks per `get_many`.
    pub async fn logs_in_chunks(
        &self,
        request: &ArchiveRequest<S::Session>,
        filter: &LogFilter,
        max_logs: Option<usize>,
        chunk_blocks: usize,
    ) -> Result<Vec<ArchivedLog>, ArchiveError> {
        let candidates = self.log_candidates_in(request, filter).await?;
        let reads: Vec<_> = candidates
            .chunks(chunk_blocks.max(1))
            .map(|chunk| self.chunk_logs(request, filter, chunk))
            .collect();
        let mut chunks = futures::stream::iter(reads).buffered(LOG_CHUNKS_IN_FLIGHT);
        let mut out = Vec::new();
        while let Some(logs) = chunks.next().await {
            out.extend(logs?);
            if let Some(max) = max_logs
                && out.len() > max
            {
                return Err(ArchiveError::TooManyLogs { max, crossing: out[max].block_number });
            }
        }
        Ok(out)
    }

    /// Reads, verifies, and filters candidate blocks `chunk` in one `get_many`.
    pub async fn chunk_logs(
        &self,
        request: &ArchiveRequest<S::Session>,
        filter: &LogFilter,
        chunk: &[u64],
    ) -> Result<Vec<ArchivedLog>, ArchiveError> {
        let mut out = Vec::new();
        let families = [Family::Header, Family::Body, Family::Receipts];
        let keys: Vec<Bytes> = chunk
            .iter()
            .flat_map(|n| families.iter().map(move |f| ArchiveKey::block(*f, *n)))
            .collect();
        let values = request.session.get_many(&keys).await?;
        let session = &request.session;
        for (number, rows) in chunk.iter().zip(values.chunks_exact(families.len())) {
            let number = *number;
            let (raw_header, raw_body, raw_receipts) = tokio::try_join!(
                Self::require_block_row(session, rows[0].clone(), Family::Header, number),
                Self::require_block_row(session, rows[1].clone(), Family::Body, number),
                Self::require_block_row(session, rows[2].clone(), Family::Receipts, number),
            )?;
            let (header, block_hash, body, receipts) = self
                .decode_and_verify_header_body_receipts(
                    number,
                    &raw_header,
                    &raw_body,
                    &raw_receipts,
                )
                .await?;
            let block_timestamp_ms = BaseTimeUpdateTx::extract_timestamp_ms(
                &body.transactions,
                number,
                header.timestamp,
            )
            .ok();
            let mut log_index = 0;
            for (tx_index, (tx, receipt)) in body.transactions.iter().zip(&receipts).enumerate() {
                for log in &receipt.as_receipt().logs {
                    if filter.matches(log) {
                        out.push(ArchivedLog {
                            block_number: number,
                            block_hash,
                            block_timestamp: header.timestamp,
                            block_timestamp_ms,
                            transaction_hash: tx.tx_hash(),
                            transaction_index: tx_index as u64,
                            log_index,
                            log: log.clone(),
                        });
                    }
                    log_index += 1;
                }
            }
        }
        Ok(out)
    }

    /// Logs matching `filter`, in their own request.
    pub async fn logs(&self, filter: &LogFilter) -> Result<Vec<ArchivedLog>, ArchiveError> {
        self.with_request(async |request| self.logs_in(request, filter, None).await).await
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use alloy_primitives::Address;

    use super::*;
    use crate::{
        ExowareArchive, ReaderLimits,
        test_utils::{
            ChainFixture, FaultyStore, FixtureNode, TestSimulator, bounded, published, reader,
            reader_with,
        },
    };

    fn fixture_logs(fixture: &ChainFixture, filter: &LogFilter) -> Vec<(u64, u64, u64)> {
        let mut out = Vec::new();
        for n in filter.from..=filter.to {
            let block = &fixture.blocks[n as usize];
            let mut log_index = 0u64;
            for (tx_index, receipt) in block.receipts.iter().enumerate() {
                for log in &receipt.as_receipt().logs {
                    if filter.matches(log) {
                        out.push((n, tx_index as u64, log_index));
                    }
                    log_index += 1;
                }
            }
        }
        out
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn log_queries_algebra_chunks_and_caps() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t-logs/").await;
            let faulty = Arc::new(FaultyStore::new(Arc::clone(&archive.store), vec![]));
            let r = reader(
                ExowareArchive::new(Arc::clone(&faulty)),
                FixtureNode::new(Arc::clone(&fixture)),
            )
            .await;

            let sample_log = fixture
                .blocks
                .iter()
                .flat_map(|b| b.receipts.iter())
                .flat_map(|rcpt| rcpt.as_receipt().logs.iter())
                .find(|l| !l.topics().is_empty())
                .expect("fixture emits logs with topics")
                .clone();

            // Multi-address + topic filter matches fixture oracle exactly.
            let filter = LogFilter {
                from: 0,
                to: 31,
                addresses: vec![sample_log.address, Address::repeat_byte(0xab)],
                topics: [vec![sample_log.topics()[0]], vec![], vec![], vec![]],
            };
            let expected = fixture_logs(&fixture, &filter);
            assert!(!expected.is_empty());
            for chunk_blocks in [1usize, 3, LOG_BLOCKS_PER_READ] {
                faulty.take_get_manys();
                let req = r.begin().await.unwrap();
                let logs = r.logs_in_chunks(&req, &filter, None, chunk_blocks).await.unwrap();
                r.conclude(&req, Ok(())).await.unwrap();
                let got: Vec<(u64, u64, u64)> = logs
                    .iter()
                    .map(|l| (l.block_number, l.transaction_index, l.log_index))
                    .collect();
                assert_eq!(got, expected, "chunk_blocks={chunk_blocks}");
                assert!(faulty.take_get_manys().into_iter().all(|n| n <= chunk_blocks * 3));
            }

            // max_logs stops early and reports the crossing block.
            if expected.len() > 2 {
                let req = r.begin().await.unwrap();
                let err = r.logs_in_chunks(&req, &filter, Some(2), 1).await.unwrap_err();
                assert_eq!(err, ArchiveError::TooManyLogs { max: 2, crossing: expected[2].0 });
            }

            // Wildcard bloom scan matches oracle; alternative cap enforced.
            let wildcard = LogFilter { from: 0, to: 15, ..Default::default() };
            let got: Vec<(u64, u64, u64)> = r
                .logs(&wildcard)
                .await
                .unwrap()
                .iter()
                .map(|l| (l.block_number, l.transaction_index, l.log_index))
                .collect();
            assert_eq!(got, fixture_logs(&fixture, &wildcard));

            let tight_reader = reader_with(
                archive,
                FixtureNode::new(Arc::clone(&fixture)),
                ReaderLimits {
                    max_log_alternatives: 1,
                    max_log_candidates: 1,
                    head_ttl: Duration::ZERO,
                    ..Default::default()
                },
            )
            .await;
            assert!(matches!(
                tight_reader.logs(&filter).await,
                Err(ArchiveError::LimitExceeded { .. })
            ));
            assert!(matches!(
                tight_reader.logs(&wildcard).await,
                Err(ArchiveError::LimitExceeded { .. })
            ));
        })
        .await;
    }
}
