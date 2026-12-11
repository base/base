//! Verified block-batch fetching, peer-first failover, automatic bisection, and [`BlockSource`].
//!
//! Every fetched batch is cryptographically verified locally via [`crate::BlockVerifier`],
//! anchored to the predecessor marker or prior chunk hash, and checked against any `--quorum` tip
//! hash before returning (T10 in `EXOWARE_ARCHIVE_THREAT_MODEL.md`). Multi-block `LimitExceeded`
//! responses try remaining upstreams before bisecting, and intra-batch parent mismatches discard
//! the partial batch and penalize the earlier-chunk upstream rather than blaming the stored marker.

use std::{
    collections::VecDeque,
    future::Future,
    sync::{PoisonError, atomic::Ordering},
    time::Instant,
};

use alloy_consensus::Header;
use alloy_primitives::{Address, B256};
use base_archive::{
    AccountChange, ArchiveDomain, ArchiveError, BlockBody, BlockData, BlockSource,
    LocalAvailability, StorageChange,
};
use base_common_consensus::BaseReceipt;
use http::Method;
use tracing::warn;

use super::RemoteBlockSource;
use crate::{
    BlockRangeRequest, ExportBlocksResponse, MAX_EXPORT_BLOCKS_PER_REQUEST, ROUTE_EXPORT_BLOCKS,
};

/// Aggregated failure outcomes observed while trying each upstream peer for one chunk `first..=last`.
#[derive(Debug, Default)]
pub struct ChunkAttempts {
    /// Count of peers reporting `410 Gone` (`Pruned`) for this range.
    pub pruned: usize,
    /// Earliest available block reported across pruned peers.
    pub earliest_pruned: Option<u64>,
    /// Count of peers that have not finalized `last` yet (`NotArchived`).
    pub not_archived: usize,
    /// Highest finalized block reported across lagging peers.
    pub highest_seen: Option<u64>,
    /// Count of peers whose verified batch disagreed with `expected_parent`.
    pub parent_mismatches: usize,
    /// First `(expected_parent, actual_parent)` mismatch observed.
    pub parent_mismatch: Option<(B256, B256)>,
    /// Count of peers returning typed `LimitExceeded` (response byte cap or assembly budget).
    pub limit_exceeded: usize,
    /// First `LimitExceeded` diagnostic reason observed.
    pub limit_exceeded_reason: Option<String>,
    /// Most recent transport, auth, identity, or verification error.
    pub last_err: Option<ArchiveError>,
}

impl ChunkAttempts {
    /// Records an upstream transport or protocol error, returning `true` if the upstream should
    /// be marked unhealthy (pruned, lagging, and `LimitExceeded` responses do not penalize a peer).
    pub fn record_call_error(&mut self, err: ArchiveError) -> bool {
        match err {
            ArchiveError::LimitExceeded { reason } => {
                self.limit_exceeded += 1;
                self.limit_exceeded_reason.get_or_insert(reason);
                false
            }
            ArchiveError::Pruned { earliest, .. } => {
                self.pruned += 1;
                self.earliest_pruned =
                    Some(self.earliest_pruned.map_or(earliest, |cur| cur.min(earliest)));
                false
            }
            ArchiveError::NotArchived { highest, .. } => {
                self.not_archived += 1;
                if let Some(h) = highest {
                    self.highest_seen = Some(self.highest_seen.map_or(h, |cur| cur.max(h)));
                }
                false
            }
            other => {
                self.last_err = Some(other);
                true
            }
        }
    }

    /// Records a parent-hash mismatch against `expected_parent`.
    pub fn record_parent_mismatch(&mut self, expected: B256, actual: B256) {
        self.parent_mismatches += 1;
        self.parent_mismatch.get_or_insert((expected, actual));
    }

    /// Translates the aggregated failure counts across `total_upstreams` into either a bisection
    /// signal (`Ok(None)`) or the most specific terminal/retryable [`ArchiveError`].
    pub fn into_outcome(
        self,
        first: u64,
        last: u64,
        total_upstreams: usize,
    ) -> Result<Option<(usize, Vec<BlockData>)>, ArchiveError> {
        if self.pruned == total_upstreams {
            return Err(ArchiveError::LocalDataPruned {
                table: "upstream",
                block: first,
                earliest: self.earliest_pruned.unwrap_or_else(|| first.saturating_add(1)),
            });
        }
        if first < last && self.limit_exceeded > 0 {
            return Ok(None);
        }
        if let Some(reason) = self.limit_exceeded_reason
            && self.limit_exceeded > 0
            && self.last_err.is_none()
            && self.not_archived == 0
            && self.parent_mismatches == 0
        {
            return Err(ArchiveError::LimitExceeded {
                reason: format!(
                    "single block {first} exceeds export response byte limit ({reason}); raise \
                     --max-source-response-bytes and --archive.export-server.max-response-bytes"
                ),
            });
        }
        if let Some((predecessor_hash, parent_hash)) = self.parent_mismatch
            && self.parent_mismatches > 0
            && self.last_err.is_none()
            && self.not_archived == 0
            && self.pruned == 0
        {
            return Err(ArchiveError::LinkageQuarantined {
                segment: 0,
                predecessor_hash,
                parent_hash,
            });
        }
        if self.not_archived > 0 && self.last_err.is_none() && self.pruned == 0 {
            return Err(ArchiveError::NotArchived { block: last, highest: self.highest_seen });
        }
        Err(ArchiveError::store(
            "upstream",
            format!(
                "no upstream node served verified blocks {first}..={last} (pruned={}, lagging={}, parent_mismatch={}, last error: {})",
                self.pruned,
                self.not_archived,
                self.parent_mismatches,
                self.last_err.map_or_else(|| "none".to_string(), |e| e.to_string())
            ),
        ))
    }
}

impl RemoteBlockSource {
    /// Decodes and cryptographically verifies every block in `resp` for `first..=last`, enforcing
    /// finality, genesis identity, parent-hash chaining, [`crate::BlockVerifier`] checks, and any
    /// terminal hash anchors (`resp.finalized` and optional `quorum_last_hash`).
    pub fn verify_chunk(
        &self,
        first: u64,
        last: u64,
        expected_parent: Option<B256>,
        quorum_last_hash: Option<B256>,
        resp: ExportBlocksResponse,
    ) -> Result<Vec<BlockData>, ArchiveError> {
        if resp.finalized.number < last {
            return Err(ArchiveError::NotFinalized {
                segment: 0,
                last_block: last,
                finalized: Some(resp.finalized.number),
            });
        }
        let expected_len =
            usize::try_from(last.saturating_sub(first).saturating_add(1)).map_err(|_| {
                ArchiveError::LimitExceeded { reason: "block range overflow".to_string() }
            })?;
        if resp.blocks.len() != expected_len {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::Body,
                format!(
                    "upstream returned {} blocks for {first}..={last} (expected {expected_len})",
                    resp.blocks.len()
                ),
            ));
        }
        let mut blocks = Vec::with_capacity(expected_len);
        let mut prev_hash: Option<B256> = None;
        for (offset, raw) in resp.blocks.into_iter().enumerate() {
            let (block, hash) = self.verify_chunk_block(first + offset as u64, prev_hash, raw)?;
            prev_hash = Some(hash);
            blocks.push(block);
        }
        let last_hash = prev_hash.ok_or_else(|| {
            ArchiveError::unavailable(ArchiveDomain::Body, "empty block batch returned")
        })?;
        if last == resp.finalized.number && last_hash != resp.finalized.hash {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::Header,
                format!(
                    "upstream block {last} hash {last_hash} does not match reported finalized hash {}",
                    resp.finalized.hash
                ),
            ));
        }
        if let Some(quorum_hash) = quorum_last_hash
            && last_hash != quorum_hash
        {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::Header,
                format!(
                    "upstream block {last} hash {last_hash} disagrees with quorum hash {quorum_hash}"
                ),
            ));
        }
        if let Some(expected) = expected_parent
            && let Some(first_block) = blocks.first()
            && first_block.header.parent_hash != expected
        {
            return Err(ArchiveError::LinkageQuarantined {
                segment: 0,
                predecessor_hash: expected,
                parent_hash: first_block.header.parent_hash,
            });
        }
        Ok(blocks)
    }

    /// Decodes and cryptographically verifies one block within a chunk, enforcing block number,
    /// genesis hash (for block 0), and intra-chunk parent-hash linkage.
    fn verify_chunk_block(
        &self,
        expected_number: u64,
        prev_hash: Option<B256>,
        raw: crate::RawExportBlock,
    ) -> Result<(BlockData, B256), ArchiveError> {
        let block = raw.decode_block()?;
        if block.number() != expected_number {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::Header,
                format!(
                    "upstream returned block {} where {expected_number} was expected",
                    block.number()
                ),
            ));
        }
        let hash = block.hash();
        if expected_number == 0 && hash != self.genesis_hash {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::Header,
                format!(
                    "upstream block 0 hash {hash} does not match genesis {}",
                    self.genesis_hash
                ),
            ));
        }
        if let Some(expected) = prev_hash
            && block.header.parent_hash != expected
        {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::Header,
                format!(
                    "upstream block {expected_number} parent {} does not match previous block hash {expected}",
                    block.header.parent_hash
                ),
            ));
        }
        self.verifier.verify_block(&block)?;
        Ok((block, hash))
    }

    /// Attempts to fetch and verify one chunk `first..=last` from the upstream pool.
    ///
    /// Returns `Ok(Some((upstream_idx, blocks)))` on success, or `Ok(None)` when the chunk should
    /// be bisected after a typed `LimitExceeded` response (wire byte cap or server multi-block
    /// assembly budget) on a multi-block request (`first < last`).
    ///
    /// `penalize_parent_mismatch` is `true` only when `expected_parent` comes from a trusted
    /// external anchor (such as a stored predecessor marker or already-verified prior batch); for
    /// intra-batch chunks anchored to an earlier chunk from the same call, disagreeing peers are
    /// not penalized before the caller discards and retries the batch.
    async fn try_fetch_chunk(
        &self,
        first: u64,
        last: u64,
        expected_parent: Option<B256>,
        penalize_parent_mismatch: bool,
    ) -> Result<Option<(usize, Vec<BlockData>)>, ArchiveError> {
        let quorum_last_hash = if self.options.quorum >= 2 {
            Some(self.resolve_quorum_header(last).await?.1)
        } else {
            None
        };
        let mut attempts = ChunkAttempts::default();
        let mut parent_mismatch_peers = Vec::new();
        for idx in self.candidate_order() {
            let deadline = Instant::now() + self.options.timeout;
            if let Err(err) = self.ensure_identity(idx, deadline).await {
                warn!(
                    upstream = %self.upstreams[idx].label,
                    error = %err,
                    "upstream identity verification failed; failing over"
                );
                self.mark_unhealthy(idx);
                attempts.last_err = Some(err);
                continue;
            }
            let raw = match self.upstreams[idx]
                .client
                .call(
                    Method::POST,
                    ROUTE_EXPORT_BLOCKS,
                    Some(BlockRangeRequest { from: first, to: last }.encode()),
                    deadline,
                )
                .await
            {
                Ok(raw) => raw,
                Err(err) => {
                    if attempts.record_call_error(err) {
                        warn!(
                            upstream = %self.upstreams[idx].label,
                            first,
                            last,
                            error = %attempts.last_err.as_ref().expect("recorded"),
                            "upstream block batch request failed; failing over"
                        );
                        self.mark_unhealthy(idx);
                    }
                    continue;
                }
            };
            let verified = ExportBlocksResponse::decode(&raw).and_then(|resp| {
                self.verify_chunk(first, last, expected_parent, quorum_last_hash, resp)
            });
            match verified {
                Ok(blocks) => {
                    // Only penalize peers that disagreed with `expected_parent` once a sibling
                    // peer matches it; if every peer disagrees, `expected_parent` may have come
                    // from an untrusted prior batch and honest peers must not be cooled down.
                    if penalize_parent_mismatch {
                        for bad in parent_mismatch_peers {
                            self.mark_unhealthy(bad);
                        }
                    }
                    self.clear_unhealthy(idx);
                    self.preferred.store((idx + 1) % self.upstreams.len(), Ordering::Relaxed);
                    return Ok(Some((idx, blocks)));
                }
                Err(ArchiveError::LinkageQuarantined { predecessor_hash, parent_hash, .. }) => {
                    warn!(
                        upstream = %self.upstreams[idx].label,
                        first,
                        last,
                        expected_parent = %predecessor_hash,
                        actual_parent = %parent_hash,
                        "upstream verified batch disagrees with expected parent hash; failing over"
                    );
                    parent_mismatch_peers.push(idx);
                    attempts.record_parent_mismatch(predecessor_hash, parent_hash);
                }
                Err(err) => {
                    warn!(
                        upstream = %self.upstreams[idx].label,
                        first,
                        last,
                        error = %err,
                        "upstream returned invalid or divergent blocks; penalizing and failing over"
                    );
                    self.mark_unhealthy(idx);
                    attempts.last_err = Some(err);
                }
            }
        }
        attempts.into_outcome(first, last, self.upstreams.len())
    }

    /// Fetches and verifies consecutive finalized blocks `first..=last`, chunking to
    /// [`RemoteBlockSourceOptions::max_blocks_per_request`] and automatically bisecting any batch
    /// that exceeds response byte limits.
    ///
    /// If a later chunk within the same batch disagrees with the tail hash of an earlier chunk
    /// served during this call, the partial batch is discarded, the upstream that served the
    /// earlier chunk is penalized, and the batch is retried from the original `expected_parent`
    /// (falling back to a retryable [`ArchiveError::Store`] rather than a terminal
    /// `LinkageQuarantined` if upstreams still disagree).
    pub async fn fetch_blocks(
        &self,
        first: u64,
        last: u64,
        expected_parent: Option<B256>,
    ) -> Result<Vec<BlockData>, ArchiveError> {
        if first > last {
            return Err(ArchiveError::InvalidConfig {
                reason: format!("invalid block range {first}..={last}"),
            });
        }
        let step = self.options.max_blocks_per_request.clamp(1, MAX_EXPORT_BLOCKS_PER_REQUEST);
        let max_batch_attempts = self.upstreams.len().max(1);
        for attempt in 0..max_batch_attempts {
            let mut queue = VecDeque::new();
            let mut cursor = first;
            while cursor <= last {
                let end = last.min(cursor.saturating_add(step - 1));
                queue.push_back((cursor, end));
                let Some(next) = end.checked_add(1) else { break };
                cursor = next;
            }

            let mut out = Vec::with_capacity(last.saturating_sub(first).saturating_add(1) as usize);
            let mut current_parent = expected_parent;
            let mut last_chunk_upstream: Option<usize> = None;
            let mut retry_batch = false;

            while let Some((chunk_first, chunk_last)) = queue.pop_front() {
                let is_first_chunk = out.is_empty();
                match self
                    .try_fetch_chunk(chunk_first, chunk_last, current_parent, is_first_chunk)
                    .await
                {
                    Ok(Some((upstream_idx, blocks))) => {
                        if let Some(last_block) = blocks.last() {
                            current_parent = Some(last_block.hash());
                        }
                        last_chunk_upstream = Some(upstream_idx);
                        out.extend(blocks);
                    }
                    Ok(None) => {
                        let mid = chunk_first + (chunk_last - chunk_first) / 2;
                        queue.push_front((mid + 1, chunk_last));
                        queue.push_front((chunk_first, mid));
                    }
                    Err(ArchiveError::LinkageQuarantined {
                        predecessor_hash, parent_hash, ..
                    }) if !is_first_chunk => {
                        if let Some(prev_idx) = last_chunk_upstream {
                            warn!(
                                upstream = %self.upstreams[prev_idx].label,
                                first,
                                last,
                                chunk_first,
                                expected_parent = %predecessor_hash,
                                actual_parent = %parent_hash,
                                "intra-batch parent mismatch after chunk from upstream; penalizing and discarding partial batch"
                            );
                            self.mark_unhealthy(prev_idx);
                        }
                        if attempt + 1 < max_batch_attempts {
                            retry_batch = true;
                            break;
                        }
                        return Err(ArchiveError::store(
                            "upstream",
                            format!(
                                "intra-batch parent mismatch at block {chunk_first} (expected \
                                 {predecessor_hash}, got {parent_hash}); discarding partial batch \
                                 {first}..={last}"
                            ),
                        ));
                    }
                    Err(err) => return Err(err),
                }
            }
            if !retry_batch {
                return Ok(out);
            }
        }
        Err(ArchiveError::store(
            "upstream",
            format!("no consistent upstream batch available for blocks {first}..={last}"),
        ))
    }

    /// Fetches one verified finalized block, reusing the single-block cache when consecutive
    /// per-field [`BlockSource`] calls read the same block number.
    ///
    /// Propagates [`ArchiveError::NotArchived`] when no upstream has finalized `number` yet so
    /// callers never mistake an unfinalized block for an empty changeset.
    async fn fetch_single_block(&self, number: u64) -> Result<BlockData, ArchiveError> {
        {
            let guard = self.single_block_cache.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(cached) = guard.as_ref()
                && cached.number() == number
            {
                return Ok(cached.clone());
            }
        }
        let mut blocks = self.fetch_blocks(number, number, None).await?;
        let block = blocks.pop().ok_or_else(|| {
            ArchiveError::unavailable(ArchiveDomain::Body, format!("missing block {number}"))
        })?;
        *self.single_block_cache.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(block.clone());
        Ok(block)
    }

    /// Bridges an async upstream operation onto the active Tokio runtime (called from
    /// [`crate::SegmentPublisher`]'s `spawn_blocking` tasks).
    fn block_on<T>(&self, fut: impl Future<Output = T>) -> Result<T, ArchiveError> {
        let handle = tokio::runtime::Handle::try_current().map_err(|err| ArchiveError::Local {
            reason: format!("remote block source requires a tokio runtime: {err}"),
        })?;
        Ok(handle.block_on(fut))
    }
}

impl BlockSource for RemoteBlockSource {
    fn finalized_block_number(&self) -> Result<Option<u64>, ArchiveError> {
        self.block_on(self.fetch_finalized())?
    }

    fn availability(&self) -> Result<LocalAvailability, ArchiveError> {
        self.block_on(self.fetch_availability())?
    }

    fn header(&self, number: u64) -> Result<Option<Header>, ArchiveError> {
        {
            let guard = self.single_block_cache.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(cached) = guard.as_ref()
                && cached.number() == number
            {
                return Ok(Some(cached.header.clone()));
            }
        }
        self.block_on(self.fetch_header(number))?
    }

    fn body(&self, number: u64) -> Result<Option<BlockBody>, ArchiveError> {
        match self.block_on(self.fetch_single_block(number))? {
            Ok(block) => Ok(Some(block.body)),
            Err(ArchiveError::NotArchived { .. }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn receipts(&self, number: u64) -> Result<Option<Vec<BaseReceipt>>, ArchiveError> {
        match self.block_on(self.fetch_single_block(number))? {
            Ok(block) => Ok(Some(block.receipts)),
            Err(ArchiveError::NotArchived { .. }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn senders(&self, number: u64) -> Result<Option<Vec<Address>>, ArchiveError> {
        match self.block_on(self.fetch_single_block(number))? {
            Ok(block) => Ok(Some(block.senders)),
            Err(ArchiveError::NotArchived { .. }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn account_changes(&self, number: u64) -> Result<Vec<AccountChange>, ArchiveError> {
        Ok(self.block_on(self.fetch_single_block(number))??.account_changes)
    }

    fn storage_changes(&self, number: u64) -> Result<Vec<StorageChange>, ArchiveError> {
        Ok(self.block_on(self.fetch_single_block(number))??.storage_changes)
    }

    fn verifies_blocks_on_load(&self) -> bool {
        true
    }

    fn load_range(
        &self,
        first: u64,
        last: u64,
        expected_parent: Option<B256>,
    ) -> Result<Vec<BlockData>, ArchiveError> {
        self.block_on(self.fetch_blocks(first, last, expected_parent))?
    }
}

#[cfg(all(test, feature = "export-server"))]
mod tests {
    use std::{
        sync::{Arc, Mutex, atomic::AtomicUsize},
        time::Duration,
    };

    use alloy_eips::BlockNumHash;
    use axum::{
        Router,
        body::Bytes,
        extract::State,
        http::StatusCode,
        routing::{get, post},
    };
    use base_common_consensus::DepositReceiptExt;
    use tokio::{net::TcpListener, sync::oneshot};

    use super::*;
    use crate::{
        ArchiveConfig, ArchiveStore, BlockCodec, BlockRequest, ExowareArchive, ExowareStore,
        ExportHeaderResponse, ExportServer, ExportServerConfig, ExportStatusResponse,
        ROUTE_EXPORT_HEADER, ROUTE_EXPORT_STATUS, RawExportBlock, SegmentAuditor, StepOutcome,
        test_utils::{
            ChainFixture, FixtureNode, TEST_N, TEST_TIMEOUT, TestSimulator, fast_options,
            fixture_config, publisher, spawn_export_server, spawn_router,
        },
        writer::RemoteBlockSourceOptions,
    };

    #[tokio::test(flavor = "multi_thread")]
    async fn multi_node_failover_handles_dead_wrong_chain_lagging_pruned_and_bisection() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture_config(&fixture, TEST_N, 0, None);
            let chain_id = fixture.chain_spec.chain.id();
            let genesis_hash = fixture.blocks[0].hash();
            let archive = sim.archive("failover/", &config).await;

            // 0: dead port (bind and immediately drop).
            let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let dead_url = format!("http://{}", dead_listener.local_addr().unwrap());
            drop(dead_listener);

            // 1: wrong chain_id.
            let (wrong_chain_url, _, stop_wrong, _) = spawn_export_server(
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                chain_id + 1,
                genesis_hash,
                ExportServerConfig::default(),
            )
            .await;

            // 2: lagging finality (only finalized through block 3).
            let lagging_node = Arc::new(FixtureNode::new(Arc::clone(&fixture)));
            *lagging_node.finalized.lock().unwrap() = Some(3);
            let (lagging_url, _, stop_lag, _) = spawn_export_server(
                lagging_node,
                chain_id,
                genesis_hash,
                ExportServerConfig::default(),
            )
            .await;

            // 3: pruned node (only holds blocks >= 16, so cannot serve segments 0 or 1,
            //    but CAN serve segment 2 once node 4 stops).
            let pruned_node = Arc::new(FixtureNode::new(Arc::clone(&fixture)));
            pruned_node.availability.lock().unwrap().storage_changes = 16;
            let (pruned_url, pruned_hits, stop_pruned, _) = spawn_export_server(
                pruned_node,
                chain_id,
                genesis_hash,
                ExportServerConfig::default(),
            )
            .await;

            // 4: healthy node with tight max_response_bytes forcing automatic bisection.
            let single_max = fixture
                .blocks
                .iter()
                .map(|b| RawExportBlock::encode_block(b).unwrap().encoded_len())
                .max()
                .unwrap();
            let tight_cfg = ExportServerConfig {
                max_response_bytes: ExportBlocksResponse::HEADER_OVERHEAD + single_max + 256,
                ..ExportServerConfig::default()
            };
            let (tight_url, tight_hits, stop_tight, _) = spawn_export_server(
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                chain_id,
                genesis_hash,
                tight_cfg,
            )
            .await;

            let source = Arc::new(
                RemoteBlockSource::connect(
                    &[dead_url, wrong_chain_url, lagging_url, pruned_url, tight_url.clone()],
                    fixture.verifier(),
                    chain_id,
                    genesis_hash,
                    RemoteBlockSourceOptions {
                        cooldown: Duration::from_secs(30),
                        ..RemoteBlockSourceOptions::default()
                    },
                )
                .unwrap(),
            );
            let p = publisher(archive.clone(), source, fixture.verifier(), config, fast_options())
                .await;

            // Segments 0 and 1 succeed by failing over to node 4 and bisecting its tight cap.
            assert!(matches!(p.step().await.unwrap(), StepOutcome::Advanced { segment: 0, .. }));
            assert!(matches!(p.step().await.unwrap(), StepOutcome::Advanced { segment: 1, .. }));
            assert!(
                tight_hits.load(Ordering::Relaxed) > 2,
                "tight response cap must trigger automatic batch bisection"
            );

            // Multi-node LimitExceeded failover: a tightly capped first upstream must fail
            // over to a normal peer before bisecting, serving the full range in one call.
            let (full_url, full_hits, stop_full, _) = spawn_export_server(
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                chain_id,
                genesis_hash,
                ExportServerConfig::default(),
            )
            .await;
            let tight_before = tight_hits.load(Ordering::Relaxed);
            let mixed_cap_src = RemoteBlockSource::connect(
                &[tight_url.clone(), full_url],
                fixture.verifier(),
                chain_id,
                genesis_hash,
                RemoteBlockSourceOptions::default(),
            )
            .unwrap();
            let unbisected = mixed_cap_src
                .fetch_blocks(0, TEST_N - 1, None)
                .await
                .expect("full-cap peer must serve the whole range without bisecting");
            assert_eq!(unbisected.len(), TEST_N as usize);
            assert_eq!(
                tight_hits.load(Ordering::Relaxed) - tight_before,
                1,
                "tight upstream should be tried once before failing over to full-cap peer"
            );
            assert_eq!(
                full_hits.load(Ordering::Relaxed),
                1,
                "full-cap peer must serve the full range in one request without bisecting"
            );
            let _ = stop_full.send(());

            // Kill node 4; segment 2 (blocks 16..=23) fails over to pruned node 3!
            let _ = stop_tight.send(());
            assert!(matches!(p.step().await.unwrap(), StepOutcome::Advanced { segment: 2, .. }));
            assert!(pruned_hits.load(Ordering::Relaxed) > 0, "segment 2 must fail over to node 3");

            let auditor = SegmentAuditor::new(archive, config, fixture.verifier());
            for seg in 0..3 {
                assert!(auditor.audit_segment(seg).await.unwrap().is_clean());
            }

            // Server assembly-budget bisection: a real ExportServer whose per-block read cost
            // exceeds its multi-block assembly budget returns typed WireError::LimitExceeded,
            // so RemoteBlockSource bisects down to smaller chunks and finishes without string
            // matching or stalling.
            struct SlowBlockNode {
                inner: Arc<FixtureNode>,
                per_block_delay: Duration,
            }
            impl BlockSource for SlowBlockNode {
                fn finalized_block_number(&self) -> Result<Option<u64>, ArchiveError> {
                    self.inner.finalized_block_number()
                }
                fn availability(&self) -> Result<LocalAvailability, ArchiveError> {
                    self.inner.availability()
                }
                fn header(&self, number: u64) -> Result<Option<Header>, ArchiveError> {
                    self.inner.header(number)
                }
                fn body(&self, number: u64) -> Result<Option<BlockBody>, ArchiveError> {
                    std::thread::sleep(self.per_block_delay);
                    self.inner.body(number)
                }
                fn receipts(&self, number: u64) -> Result<Option<Vec<BaseReceipt>>, ArchiveError> {
                    self.inner.receipts(number)
                }
                fn senders(&self, number: u64) -> Result<Option<Vec<Address>>, ArchiveError> {
                    self.inner.senders(number)
                }
                fn account_changes(&self, number: u64) -> Result<Vec<AccountChange>, ArchiveError> {
                    self.inner.account_changes(number)
                }
                fn storage_changes(&self, number: u64) -> Result<Vec<StorageChange>, ArchiveError> {
                    self.inner.storage_changes(number)
                }
            }
            let slow_node = Arc::new(SlowBlockNode {
                inner: Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                per_block_delay: Duration::from_millis(35),
            });
            let slow_cfg = ExportServerConfig {
                request_timeout: Duration::from_millis(120),
                ..ExportServerConfig::default()
            };
            let timeout_hits = Arc::new(AtomicUsize::new(0));
            let slow_server =
                ExportServer::new(slow_node, chain_id, genesis_hash, slow_cfg.clone());
            let slow_router = slow_server.router().layer(axum::middleware::from_fn({
                let hits = Arc::clone(&timeout_hits);
                move |req: axum::http::Request<axum::body::Body>, next: axum::middleware::Next| {
                    let hits = Arc::clone(&hits);
                    async move {
                        if req.uri().path() == ROUTE_EXPORT_BLOCKS {
                            hits.fetch_add(1, Ordering::Relaxed);
                        }
                        next.run(req).await
                    }
                }
            }));
            let slow_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let timeout_url = format!("http://{}", slow_listener.local_addr().expect("addr"));
            let (stop_slow, stop_slow_rx) = oneshot::channel::<()>();
            let slow_transport = slow_cfg.clone();
            tokio::spawn(async move {
                let _ = slow_transport
                    .serve_router(slow_router, slow_listener, async move {
                        let _ = stop_slow_rx.await;
                    })
                    .await;
            });
            let timeout_src = RemoteBlockSource::connect(
                &[timeout_url],
                fixture.verifier(),
                chain_id,
                genesis_hash,
                RemoteBlockSourceOptions::default(),
            )
            .unwrap();
            let bisected = timeout_src
                .fetch_blocks(0, TEST_N - 1, None)
                .await
                .expect("assembly budget expiry on multi-block batch must bisect and succeed");
            assert_eq!(bisected.len(), TEST_N as usize);
            assert_eq!(
                bisected.last().unwrap().hash(),
                fixture.blocks[(TEST_N - 1) as usize].hash()
            );
            assert!(
                timeout_hits.load(Ordering::Relaxed) > 2,
                "multi-block assembly budget must trigger typed LimitExceeded bisection"
            );
            let _ = stop_slow.send(());

            // Mixed [blackholed client timeout, pruned] pool must NOT bisect on the
            // client-side timeout (otherwise it would wait N*timeout across 511 sub-chunks).
            let blackhole_hits = Arc::new(AtomicUsize::new(0));
            let blackhole_router = Router::new().route(
                ROUTE_EXPORT_STATUS,
                get({
                    let hits = Arc::clone(&blackhole_hits);
                    move || {
                        let hits = Arc::clone(&hits);
                        async move {
                            hits.fetch_add(1, Ordering::Relaxed);
                            tokio::time::sleep(Duration::from_secs(5)).await;
                            (StatusCode::OK, Bytes::new())
                        }
                    }
                }),
            );
            let (blackhole_url, blackhole_task) = spawn_router(blackhole_router).await;
            let mixed_pruned_node = Arc::new(FixtureNode::new(Arc::clone(&fixture)));
            mixed_pruned_node.availability.lock().unwrap().storage_changes = 16;
            let (mixed_pruned_url, _, stop_mixed_pruned, _) = spawn_export_server(
                mixed_pruned_node,
                chain_id,
                genesis_hash,
                ExportServerConfig::default(),
            )
            .await;
            let mixed_src = RemoteBlockSource::connect(
                &[blackhole_url, mixed_pruned_url],
                fixture.verifier(),
                chain_id,
                genesis_hash,
                RemoteBlockSourceOptions {
                    timeout: Duration::from_millis(80),
                    ..RemoteBlockSourceOptions::default()
                },
            )
            .unwrap();
            assert!(mixed_src.fetch_blocks(0, TEST_N - 1, None).await.is_err());
            assert_eq!(
                blackhole_hits.load(Ordering::Relaxed),
                1,
                "blackholed upstream mixed with pruned upstream must fail fast without bisecting"
            );
            blackhole_task.abort();
            let _ = stop_mixed_pruned.send(());

            // Single-block LimitExceeded cannot be bisected: it must NOT penalize healthy
            // upstreams and must halt SegmentPublisher::run_until with a terminal
            // LimitExceeded error rather than retrying forever.
            let block0_wire = ExportBlocksResponse::HEADER_OVERHEAD
                + RawExportBlock::encode_block(&fixture.blocks[0]).unwrap().encoded_len();
            let tiny_cfg = ExportServerConfig {
                max_response_bytes: block0_wire - 1,
                ..ExportServerConfig::default()
            };
            let (tiny_url, _, stop_tiny, _) = spawn_export_server(
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                chain_id,
                genesis_hash,
                tiny_cfg,
            )
            .await;
            let tiny_src = Arc::new(
                RemoteBlockSource::connect(
                    &[tiny_url],
                    fixture.verifier(),
                    chain_id,
                    genesis_hash,
                    RemoteBlockSourceOptions {
                        cooldown: Duration::from_secs(30),
                        ..RemoteBlockSourceOptions::default()
                    },
                )
                .unwrap(),
            );
            let single_err = tiny_src
                .fetch_blocks(0, 0, None)
                .await
                .expect_err("oversized single block must return terminal LimitExceeded");
            assert!(
                matches!(single_err, ArchiveError::LimitExceeded { .. }),
                "expected LimitExceeded, got {single_err:?}"
            );
            assert!(
                !tiny_src.is_in_cooldown(0),
                "single-block LimitExceeded must not penalize a healthy upstream"
            );
            let tiny_archive = sim.archive("tiny-limit/", &config).await;
            let tiny_pub =
                publisher(tiny_archive, tiny_src, fixture.verifier(), config, fast_options()).await;
            let halt_err = tiny_pub
                .run_until(std::future::pending())
                .await
                .expect_err("run_until must halt on unbisectable single-block LimitExceeded");
            assert!(
                matches!(halt_err, ArchiveError::LimitExceeded { .. }),
                "expected terminal LimitExceeded from run_until, got {halt_err:?}"
            );
            let _ = stop_tiny.send(());

            let _ = stop_wrong.send(());
            let _ = stop_lag.send(());
            let _ = stop_pruned.send(());
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn forged_and_divergent_upstreams_are_rejected_with_failover_and_quorum() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture_config(&fixture, TEST_N, 0, None);
            let chain_id = fixture.chain_spec.chain.id();
            let genesis_hash = fixture.blocks[0].hash();

            // Build forged block variants for testing every verification guard:
            // - mode 1: forged body (swapped txs in block 9)
            // - mode 2: forged Regolith deposit nonce in block 5 (passes receipt root!)
            // - mode 3: forged sender in block 6
            // - mode 4: divergent fork at block 8 (bad parent_hash != marker(0).last_hash,
            //   otherwise syntactically valid header/body/receipts/senders!)
            // - mode 5: valid-parent forged fork of segment 1 (block 8 links to marker 0,
            //   but changes extra_data -> different hash, only caught by quorum >= 2!)
            #[derive(Clone)]
            struct RogueExport {
                mode: Arc<AtomicUsize>,
                blocks_hits: Arc<AtomicUsize>,
                chain_id: u64,
                genesis_hash: B256,
                blocks: Vec<BlockData>,
                forged_seg1_bad_parent: Vec<BlockData>,
                forged_seg1_quorum_fork: Vec<BlockData>,
            }

            let make_fork = |parent_hash: B256, tag: &[u8]| -> Vec<BlockData> {
                let mut fork = Vec::with_capacity(TEST_N as usize);
                let mut parent = parent_hash;
                for offset in 0..TEST_N {
                    let mut b = fixture.blocks[(TEST_N + offset) as usize].clone();
                    b.header.parent_hash = parent;
                    b.header.extra_data = alloy_primitives::Bytes::copy_from_slice(tag);
                    parent = b.hash();
                    fork.push(b);
                }
                fork
            };

            let mode = Arc::new(AtomicUsize::new(1));
            let rogue_blocks_hits = Arc::new(AtomicUsize::new(0));
            let rogue = Arc::new(RogueExport {
                mode: Arc::clone(&mode),
                blocks_hits: Arc::clone(&rogue_blocks_hits),
                chain_id,
                genesis_hash,
                blocks: fixture.blocks.clone(),
                forged_seg1_bad_parent: make_fork(B256::repeat_byte(0xAA), b"bad-parent"),
                forged_seg1_quorum_fork: make_fork(
                    fixture.blocks[(TEST_N - 1) as usize].hash(),
                    b"byzantine-fork",
                ),
            });

            let rogue_router = Router::new()
                .route(
                    ROUTE_EXPORT_STATUS,
                    get(|State(s): State<Arc<RogueExport>>| async move {
                        let last = s.blocks.last().unwrap();
                        let resp = ExportStatusResponse {
                            chain_id: s.chain_id,
                            genesis_hash: s.genesis_hash,
                            finalized: Some(BlockNumHash::new(last.number(), last.hash())),
                            availability: LocalAvailability::default(),
                        };
                        (StatusCode::OK, resp.encode())
                    }),
                )
                .route(
                    ROUTE_EXPORT_HEADER,
                    post(|State(s): State<Arc<RogueExport>>, body: Bytes| async move {
                        let req = BlockRequest::decode(&body).unwrap();
                        let header = if s.mode.load(Ordering::SeqCst) == 5
                            && (TEST_N..2 * TEST_N).contains(&req.number)
                        {
                            &s.forged_seg1_quorum_fork[(req.number - TEST_N) as usize].header
                        } else {
                            &s.blocks[req.number as usize].header
                        };
                        (
                            StatusCode::OK,
                            ExportHeaderResponse {
                                header: Bytes::from(BlockCodec::encode_header(header)),
                            }
                            .encode(),
                        )
                    }),
                )
                .route(
                    ROUTE_EXPORT_BLOCKS,
                    post(|State(s): State<Arc<RogueExport>>, body: Bytes| async move {
                        s.blocks_hits.fetch_add(1, Ordering::Relaxed);
                        let req = BlockRangeRequest::decode(&body).unwrap();
                        let m = s.mode.load(Ordering::SeqCst);
                        let mut out = Vec::new();
                        for n in req.from..=req.to {
                            let mut b = if m == 4 && (TEST_N..2 * TEST_N).contains(&n) {
                                s.forged_seg1_bad_parent[(n - TEST_N) as usize].clone()
                            } else if m == 5 && (TEST_N..2 * TEST_N).contains(&n) {
                                s.forged_seg1_quorum_fork[(n - TEST_N) as usize].clone()
                            } else {
                                s.blocks[n as usize].clone()
                            };
                            match m {
                                1 if n == 5 => {
                                    b.body.transactions.swap(0, 1);
                                }
                                2 if n == 5 => {
                                    b.receipts[0]
                                        .as_deposit_receipt_mut()
                                        .expect("deposit")
                                        .deposit_nonce = Some(999);
                                }
                                3 if n == 6 => {
                                    b.senders[0] = Address::repeat_byte(0xEE);
                                }
                                _ => {}
                            }
                            out.push(RawExportBlock::encode_block(&b).unwrap());
                        }
                        let last_block = s.blocks.last().unwrap();
                        let resp = ExportBlocksResponse {
                            finalized: BlockNumHash::new(
                                last_block.number(),
                                last_block.hash(),
                            ),
                            blocks: out,
                        };
                        (StatusCode::OK, resp.encode())
                    }),
                )
                .with_state(rogue);

            let (rogue_url, _rogue_task) = spawn_router(rogue_router).await;
            let (honest1_url, _, stop_h1, _) = spawn_export_server(
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                chain_id,
                genesis_hash,
                ExportServerConfig::default(),
            )
            .await;
            let (honest2_url, _, stop_h2, _) = spawn_export_server(
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                chain_id,
                genesis_hash,
                ExportServerConfig::default(),
            )
            .await;

            // Modes 1 (forged body), 2 (forged Regolith nonce), 3 (forged sender):
            // Rogue-only source rejects every attack; [rogue, honest1] fails over cleanly!
            for attack_mode in [1usize, 2, 3] {
                mode.store(attack_mode, Ordering::SeqCst);
                let rogue_only = RemoteBlockSource::connect(
                    std::slice::from_ref(&rogue_url),
                    fixture.verifier(),
                    chain_id,
                    genesis_hash,
                    RemoteBlockSourceOptions {
                        cooldown: Duration::ZERO,
                        ..RemoteBlockSourceOptions::default()
                    },
                )
                .unwrap();
                assert!(
                    rogue_only.fetch_blocks(0, TEST_N - 1, None).await.is_err(),
                    "rogue mode {attack_mode} must be rejected"
                );

                let failover = RemoteBlockSource::connect(
                    &[rogue_url.clone(), honest1_url.clone()],
                    fixture.verifier(),
                    chain_id,
                    genesis_hash,
                    RemoteBlockSourceOptions {
                        cooldown: Duration::ZERO,
                        ..RemoteBlockSourceOptions::default()
                    },
                )
                .unwrap();
                let blocks = failover
                    .fetch_blocks(0, TEST_N - 1, None)
                    .await
                    .expect("failover to honest1 succeeds");
                assert_eq!(blocks.last().unwrap().hash(), fixture.blocks[7].hash());
            }

            // Cooldown persistence across /v1/export/status polls: once a rogue node is
            // penalized for forged blocks, subsequent fetch_finalized / fetch_availability
            // polls must NOT clear its cooldown, so the next round skips it even though
            // round-robin preferred rotated back to index 0.
            mode.store(1, Ordering::SeqCst);
            rogue_blocks_hits.store(0, Ordering::Relaxed);
            let cooled = RemoteBlockSource::connect(
                &[rogue_url.clone(), honest1_url.clone()],
                fixture.verifier(),
                chain_id,
                genesis_hash,
                RemoteBlockSourceOptions {
                    cooldown: Duration::from_secs(30),
                    ..RemoteBlockSourceOptions::default()
                },
            )
            .unwrap();
            let first_round = cooled
                .fetch_blocks(0, TEST_N - 1, None)
                .await
                .expect("first round fails over to honest1");
            assert_eq!(first_round.last().unwrap().hash(), fixture.blocks[7].hash());
            assert_eq!(rogue_blocks_hits.load(Ordering::Relaxed), 1);
            assert!(cooled.is_in_cooldown(0), "rogue node must be in cooldown");

            let _ = cooled.fetch_finalized().await.expect("status finalized succeeds");
            let _ = cooled.fetch_availability().await.expect("status availability succeeds");
            assert!(
                cooled.is_in_cooldown(0),
                "/v1/export/status must not clear cooldown of a penalized upstream"
            );
            assert_eq!(cooled.candidate_order()[0], 1, "honest node stays prioritized");

            let second_round = cooled
                .fetch_blocks(0, TEST_N - 1, None)
                .await
                .expect("second round succeeds directly from honest1");
            assert_eq!(second_round.last().unwrap().hash(), fixture.blocks[7].hash());
            assert_eq!(
                rogue_blocks_hits.load(Ordering::Relaxed),
                1,
                "penalized rogue node must not be re-queried for blocks during cooldown"
            );

            // Mode 4 (divergent fork not extending marker 0): rejected inside RemoteBlockSource
            // and fails over to honest1 without quarantining SegmentPublisher!
            let archive = sim.archive("divergent/", &config).await;
            let honest_only = Arc::new(
                RemoteBlockSource::connect(
                    std::slice::from_ref(&honest1_url),
                    fixture.verifier(),
                    chain_id,
                    genesis_hash,
                    RemoteBlockSourceOptions::default(),
                )
                .unwrap(),
            );
            let p0 = publisher(
                archive.clone(),
                honest_only,
                fixture.verifier(),
                config,
                fast_options(),
            )
            .await;
            p0.publish_segment(0).await.unwrap();

            mode.store(4, Ordering::SeqCst);
            let pool_div = Arc::new(
                RemoteBlockSource::connect(
                    &[rogue_url.clone(), honest1_url.clone()],
                    fixture.verifier(),
                    chain_id,
                    genesis_hash,
                    RemoteBlockSourceOptions::default(),
                )
                .unwrap(),
            );
            let p1 = publisher(
                archive.clone(),
                pool_div,
                fixture.verifier(),
                config,
                fast_options(),
            )
            .await;
            assert!(matches!(
                p1.step().await.unwrap(),
                StepOutcome::Advanced { segment: 1, .. }
            ));
            let auditor = SegmentAuditor::new(archive, config, fixture.verifier());
            assert!(auditor.audit_segment(1).await.unwrap().is_clean());

            // Mode 5 (Byzantine fork extending marker 0):
            // - 2-node split [rogue, honest1] with quorum=2 refuses to publish (0 rows written).
            // - 3-node pool [rogue, honest1, honest2] with quorum=2 rejects rogue and publishes
            //   the 2-of-3 honest segment 1!
            mode.store(5, Ordering::SeqCst);
            let split_archive = sim.archive("quorum-split/", &config).await;
            let split_setup = publisher(
                split_archive.clone(),
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                fixture.verifier(),
                config,
                fast_options(),
            )
            .await;
            split_setup.publish_segment(0).await.unwrap();

            let split_src = Arc::new(
                RemoteBlockSource::connect(
                    &[rogue_url.clone(), honest1_url.clone()],
                    fixture.verifier(),
                    chain_id,
                    genesis_hash,
                    RemoteBlockSourceOptions {
                        quorum: 2,
                        ..RemoteBlockSourceOptions::default()
                    },
                )
                .unwrap(),
            );
            let p_split = publisher(
                split_archive.clone(),
                split_src,
                fixture.verifier(),
                config,
                fast_options(),
            )
            .await;
            assert!(p_split.step().await.is_err(), "1-vs-1 split must fail quorum=2");
            assert_eq!(
                ExowareArchive::<ExowareStore>::highest_marker(&split_archive.store.session())
                    .await
                    .unwrap()
                    .map(|h| h.segment),
                Some(0),
                "split quorum must not write segment 1"
            );

            let quorum_src = Arc::new(
                RemoteBlockSource::connect(
                    &[rogue_url, honest1_url.clone(), honest2_url.clone()],
                    fixture.verifier(),
                    chain_id,
                    genesis_hash,
                    RemoteBlockSourceOptions {
                        quorum: 2,
                        ..RemoteBlockSourceOptions::default()
                    },
                )
                .unwrap(),
            );
            let p_quorum = publisher(
                split_archive.clone(),
                quorum_src,
                fixture.verifier(),
                config,
                fast_options(),
            )
            .await;
            assert!(matches!(
                p_quorum.step().await.unwrap(),
                StepOutcome::Advanced { segment: 1, .. }
            ));
            let auditor = SegmentAuditor::new(split_archive, config, fixture.verifier());
            assert!(auditor.audit_segment(1).await.unwrap().is_clean());

            // Blackholed third upstream with quorum=2: FuturesUnordered returns as soon as
            // two healthy nodes agree without waiting the 5s source timeout, and cooled-down
            // upstreams are skipped completely when enough healthy nodes remain.
            let bh_hits = Arc::new(AtomicUsize::new(0));
            let bh_router = Router::new()
                .route(
                    ROUTE_EXPORT_STATUS,
                    get({
                        let hits = Arc::clone(&bh_hits);
                        move || {
                            let hits = Arc::clone(&hits);
                            async move {
                                hits.fetch_add(1, Ordering::Relaxed);
                                std::future::pending::<StatusCode>().await
                            }
                        }
                    }),
                )
                .route(
                    ROUTE_EXPORT_HEADER,
                    post({
                        let hits = Arc::clone(&bh_hits);
                        move || {
                            let hits = Arc::clone(&hits);
                            async move {
                                hits.fetch_add(1, Ordering::Relaxed);
                                std::future::pending::<StatusCode>().await
                            }
                        }
                    }),
                )
                .route(
                    ROUTE_EXPORT_BLOCKS,
                    post({
                        let hits = Arc::clone(&bh_hits);
                        move || {
                            let hits = Arc::clone(&hits);
                            async move {
                                hits.fetch_add(1, Ordering::Relaxed);
                                std::future::pending::<StatusCode>().await
                            }
                        }
                    }),
                );
            let (bh_url, _bh_task) = spawn_router(bh_router).await;
            let bh_opts = RemoteBlockSourceOptions {
                quorum: 2,
                timeout: Duration::from_secs(5),
                cooldown: Duration::from_secs(30),
                ..RemoteBlockSourceOptions::default()
            };

            // When the blackholed node is already in cooldown and 2 healthy nodes remain,
            // status and quorum header probes skip it completely (zero requests sent).
            let bh_cooled = RemoteBlockSource::connect(
                &[honest1_url.clone(), honest2_url.clone(), bh_url.clone()],
                fixture.verifier(),
                chain_id,
                genesis_hash,
                bh_opts.clone(),
            )
            .unwrap();
            bh_cooled.mark_unhealthy(2);
            let _ = bh_cooled.fetch_finalized().await.expect("cooled skip finalized");
            let _ = bh_cooled.fetch_availability().await.expect("cooled skip availability");
            let _ = bh_cooled.fetch_header(TEST_N - 1).await.expect("cooled skip header");
            assert_eq!(
                bh_hits.load(Ordering::Relaxed),
                0,
                "cooled-down upstream must not be probed when enough healthy nodes exist"
            );

            // Even before cooldown, FuturesUnordered completes without waiting the 5s timeout.
            let bh_pool = RemoteBlockSource::connect(
                &[honest1_url, honest2_url, bh_url],
                fixture.verifier(),
                chain_id,
                genesis_hash,
                bh_opts,
            )
            .unwrap();

            let started = Instant::now();
            let finalized = bh_pool.fetch_finalized().await.expect("quorum finalized");
            assert_eq!(finalized, Some(fixture.blocks.last().unwrap().number()));
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "fetch_finalized must not wait full 5s timeout for blackholed straggler (took {:?})",
                started.elapsed()
            );

            let started = Instant::now();
            let _ = bh_pool.fetch_availability().await.expect("availability");
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "fetch_availability must not wait full 5s timeout for blackholed straggler (took {:?})",
                started.elapsed()
            );

            let started = Instant::now();
            let blocks = bh_pool.fetch_blocks(0, TEST_N - 1, None).await.expect("quorum blocks");
            assert_eq!(blocks.len(), TEST_N as usize);
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "quorum fetch_blocks must not wait full 5s timeout for blackholed straggler (took {:?})",
                started.elapsed()
            );

            let _ = stop_h1.send(());
            let _ = stop_h2.send(());
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn linkage_quarantine_prefetch_parent_anchor_and_unfinalized_changesets() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let fixture = Arc::new(ChainFixture::standard());
            let chain_id = fixture.chain_spec.chain().id();
            let genesis_hash = fixture.blocks[0].hash();
            let config = ArchiveConfig::new(chain_id, genesis_hash, TEST_N, 0, None).unwrap();
            let sim = TestSimulator::start().await;

            // Two honest upstreams on the canonical chain.
            let node1 = Arc::new(FixtureNode::new(Arc::clone(&fixture)));
            let node2 = Arc::new(FixtureNode::new(Arc::clone(&fixture)));
            let (h1_url, h1_hits, stop_h1, _) =
                spawn_export_server(node1, chain_id, genesis_hash, ExportServerConfig::default())
                    .await;
            let (h2_url, _, stop_h2, _) =
                spawn_export_server(node2, chain_id, genesis_hash, ExportServerConfig::default())
                    .await;

            // 1. Forged/reorged predecessor marker 0: when ALL identity-verified upstreams
            //    return valid blocks whose parent disagrees with stored marker 0, the writer
            //    halts loudly with LinkageQuarantined { segment: 1, .. } instead of looping.
            let archive_q = sim.archive("quarantine/", &config).await;
            let local_p = publisher(
                archive_q.clone(),
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                fixture.verifier(),
                config,
                fast_options(),
            )
            .await;
            assert!(matches!(
                local_p.step().await.unwrap(),
                StepOutcome::Advanced { segment: 0, .. }
            ));
            let mut marker0 = ExowareArchive::<ExowareStore>::marker(&archive_q.store.session(), 0)
                .await
                .unwrap()
                .unwrap();
            let forged_hash = B256::repeat_byte(0xee);
            marker0.last_hash = forged_hash;
            archive_q
                .store
                .put(&[(crate::ArchiveKey::marker(0), marker0.encode().into())])
                .await
                .unwrap();

            let both_honest = Arc::new(
                RemoteBlockSource::connect(
                    &[h1_url.clone(), h2_url.clone()],
                    fixture.verifier(),
                    chain_id,
                    genesis_hash,
                    RemoteBlockSourceOptions::default(),
                )
                .unwrap(),
            );
            let p_q = publisher(
                archive_q.clone(),
                both_honest,
                fixture.verifier(),
                config,
                fast_options(),
            )
            .await;
            let err = p_q
                .step()
                .await
                .expect_err("all upstreams disagreeing with marker 0 must quarantine");
            assert!(
                matches!(
                    err,
                    ArchiveError::LinkageQuarantined {
                        segment: 1,
                        predecessor_hash,
                        parent_hash,
                    } if predecessor_hash == forged_hash
                        && parent_hash == fixture.blocks[TEST_N as usize].header.parent_hash
                ),
                "expected LinkageQuarantined {{ segment: 1 }}, got {err:?}"
            );

            // If one upstream is dead while another disagrees with the marker, stay retryable
            // (Store error) so the writer waits for the dead node instead of halting falsely.
            let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let dead_url = format!("http://{}", dead_listener.local_addr().unwrap());
            drop(dead_listener);
            let dead_and_mismatch = Arc::new(
                RemoteBlockSource::connect(
                    &[dead_url, h1_url.clone()],
                    fixture.verifier(),
                    chain_id,
                    genesis_hash,
                    RemoteBlockSourceOptions::default(),
                )
                .unwrap(),
            );
            let p_retry =
                publisher(archive_q, dead_and_mismatch, fixture.verifier(), config, fast_options())
                    .await;
            assert!(
                matches!(p_retry.step().await, Err(ArchiveError::Store { .. })),
                "partial outage with mismatch must stay retryable"
            );

            // 2. Prefetched multi-batch segment (`export_batch_blocks = 2`, 4 batches per
            //    segment): a divergent upstream serving a valid fork starting at block 2
            //    must be rejected via `expected_parent` on prefetched batch 1 before encoding,
            //    failing over cleanly to the canonical node.
            let fork_batch_blocks: Vec<RawExportBlock> = {
                let mut out = Vec::new();
                let mut parent = B256::repeat_byte(0xcc);
                for n in 2..=3usize {
                    let mut b = fixture.blocks[n].clone();
                    b.header.parent_hash = parent;
                    parent = b.hash();
                    out.push(RawExportBlock::encode_block(&b).unwrap());
                }
                out
            };
            let tip = fixture.blocks.last().unwrap();
            let fork_state = Arc::new(Mutex::new((
                ExportStatusResponse {
                    chain_id,
                    genesis_hash,
                    finalized: Some(BlockNumHash::new(tip.number(), tip.hash())),
                    availability: LocalAvailability::default(),
                },
                fork_batch_blocks,
            )));
            let fork_router = Router::new()
                .route(
                    ROUTE_EXPORT_STATUS,
                    get({
                        let s = Arc::clone(&fork_state);
                        move || async move { s.lock().unwrap().0.encode() }
                    }),
                )
                .route(
                    ROUTE_EXPORT_BLOCKS,
                    post({
                        let s = Arc::clone(&fork_state);
                        let fixture = Arc::clone(&fixture);
                        move |body: Bytes| async move {
                            let req = BlockRangeRequest::decode(&body).unwrap();
                            let status = s.lock().unwrap().0;
                            let blocks = if req.from == 2 && req.to == 3 {
                                s.lock().unwrap().1.clone()
                            } else {
                                (req.from..=req.to)
                                    .map(|n| {
                                        RawExportBlock::encode_block(&fixture.blocks[n as usize])
                                            .unwrap()
                                    })
                                    .collect()
                            };
                            ExportBlocksResponse { finalized: status.finalized.unwrap(), blocks }
                                .encode()
                        }
                    }),
                );
            let fork_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let fork_url = format!("http://{}", fork_listener.local_addr().unwrap());
            let (stop_fork, stop_fork_rx) = oneshot::channel::<()>();
            tokio::spawn(async move {
                let _ = axum::serve(fork_listener, fork_router)
                    .with_graceful_shutdown(async move {
                        let _ = stop_fork_rx.await;
                    })
                    .await;
            });

            let archive_pf = sim.archive("prefetch/", &config).await;
            let pf_source = Arc::new(
                RemoteBlockSource::connect(
                    &[h1_url.clone(), fork_url],
                    fixture.verifier(),
                    chain_id,
                    genesis_hash,
                    RemoteBlockSourceOptions::default(),
                )
                .unwrap(),
            );
            let mut pf_opts = fast_options();
            pf_opts.export_batch_blocks = 2;
            let p_pf =
                publisher(archive_pf.clone(), pf_source, fixture.verifier(), config, pf_opts).await;
            assert!(matches!(p_pf.step().await.unwrap(), StepOutcome::Advanced { segment: 0, .. }));
            let auditor = SegmentAuditor::new(archive_pf, config, fixture.verifier());
            assert!(auditor.audit_segment(0).await.unwrap().is_clean());
            let _ = stop_fork.send(());

            // 3. Per-field BlockSource methods: account_changes/storage_changes propagate
            //    NotArchived for unfinalized blocks (never fabricating Ok(vec![])), and
            //    reading all fields of one finalized block hits the server only once.
            let partial_node = Arc::new(FixtureNode::new(Arc::clone(&fixture)));
            *partial_node.finalized.lock().unwrap() = Some(5);
            let (partial_url, partial_hits, stop_partial, _) = spawn_export_server(
                partial_node,
                chain_id,
                genesis_hash,
                ExportServerConfig::default(),
            )
            .await;
            let single_src = Arc::new(
                RemoteBlockSource::connect(
                    &[partial_url],
                    fixture.verifier(),
                    chain_id,
                    genesis_hash,
                    RemoteBlockSourceOptions::default(),
                )
                .unwrap(),
            );
            let unfinalized = tokio::task::spawn_blocking({
                let s = Arc::clone(&single_src);
                move || (s.account_changes(6), s.storage_changes(6), s.body(6))
            })
            .await
            .unwrap();
            assert!(
                matches!(unfinalized.0, Err(ArchiveError::NotArchived { block: 6, .. })),
                "unfinalized account_changes must return NotArchived, got {:?}",
                unfinalized.0
            );
            assert!(
                matches!(unfinalized.1, Err(ArchiveError::NotArchived { block: 6, .. })),
                "unfinalized storage_changes must return NotArchived, got {:?}",
                unfinalized.1
            );
            assert!(matches!(unfinalized.2, Ok(None)), "unfinalized body returns Ok(None)");

            partial_hits.store(0, Ordering::Relaxed);
            let fetched = tokio::task::spawn_blocking({
                let s = Arc::clone(&single_src);
                move || {
                    let body = s.body(3).unwrap().unwrap();
                    let receipts = s.receipts(3).unwrap().unwrap();
                    let senders = s.senders(3).unwrap().unwrap();
                    let accounts = s.account_changes(3).unwrap();
                    let storage = s.storage_changes(3).unwrap();
                    let header = s.header(3).unwrap().unwrap();
                    (header, body, receipts, senders, accounts, storage)
                }
            })
            .await
            .unwrap();
            assert_eq!(fetched.0.hash_slow(), fixture.blocks[3].hash());
            assert_eq!(fetched.4, fixture.blocks[3].account_changes);
            assert_eq!(fetched.5, fixture.blocks[3].storage_changes);
            assert_eq!(
                partial_hits.load(Ordering::Relaxed),
                1,
                "per-field reads for one block must share one /v1/export/blocks fetch"
            );

            assert!(h1_hits.load(Ordering::Relaxed) > 0);
            let _ = stop_partial.send(());
            let _ = stop_h1.send(());
            let _ = stop_h2.send(());
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn intra_batch_parent_mismatch_discards_and_recovers_without_blaming_marker() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let seg_n = 4u64;
            let config = fixture_config(&fixture, seg_n, 0, None);
            let chain_id = fixture.chain_spec.chain.id();
            let genesis_hash = fixture.blocks[0].hash();

            // Build a split-brain node: blocks 4..=5 form a valid fork extending marker 0
            // (block 3), while blocks 6..=7 remain on the canonical chain so chunk 2's
            // parent disagrees with chunk 1's tail hash.
            struct SplitBrainNode {
                fixture: Arc<ChainFixture>,
                fork_4_5: Vec<BlockData>,
            }

            impl SplitBrainNode {
                fn block_for(&self, number: u64) -> Option<&BlockData> {
                    match number {
                        4 => Some(&self.fork_4_5[0]),
                        5 => Some(&self.fork_4_5[1]),
                        n => self.fixture.blocks.get(n as usize),
                    }
                }
            }

            impl BlockSource for SplitBrainNode {
                fn availability(&self) -> Result<LocalAvailability, ArchiveError> {
                    Ok(LocalAvailability::default())
                }

                fn finalized_block_number(&self) -> Result<Option<u64>, ArchiveError> {
                    Ok(Some((self.fixture.blocks.len() - 1) as u64))
                }

                fn header(&self, number: u64) -> Result<Option<Header>, ArchiveError> {
                    Ok(self.block_for(number).map(|b| b.header.clone()))
                }

                fn body(&self, number: u64) -> Result<Option<BlockBody>, ArchiveError> {
                    Ok(self.block_for(number).map(|b| b.body.clone()))
                }

                fn receipts(
                    &self,
                    number: u64,
                ) -> Result<Option<Vec<BaseReceipt>>, ArchiveError> {
                    Ok(self.block_for(number).map(|b| b.receipts.clone()))
                }

                fn senders(&self, number: u64) -> Result<Option<Vec<Address>>, ArchiveError> {
                    Ok(self.block_for(number).map(|b| b.senders.clone()))
                }

                fn account_changes(
                    &self,
                    number: u64,
                ) -> Result<Vec<AccountChange>, ArchiveError> {
                    Ok(self
                        .block_for(number)
                        .map(|b| b.account_changes.clone())
                        .unwrap_or_default())
                }

                fn storage_changes(
                    &self,
                    number: u64,
                ) -> Result<Vec<StorageChange>, ArchiveError> {
                    Ok(self
                        .block_for(number)
                        .map(|b| b.storage_changes.clone())
                        .unwrap_or_default())
                }
            }

            let mut fork_4_5 = Vec::with_capacity(2);
            let mut parent = fixture.blocks[3].hash();
            for num in 4..=5 {
                let mut b = fixture.blocks[num].clone();
                b.header.parent_hash = parent;
                b.header.extra_data = alloy_primitives::Bytes::from_static(b"intra-batch-fork");
                parent = b.hash();
                fork_4_5.push(b);
            }

            let bad_node =
                Arc::new(SplitBrainNode { fixture: Arc::clone(&fixture), fork_4_5 });
            let good_node = Arc::new(FixtureNode::new(Arc::clone(&fixture)));

            let (bad_url, _bad_hits, stop_bad, _t_bad) = spawn_export_server(
                bad_node,
                chain_id,
                genesis_hash,
                ExportServerConfig::default(),
            )
            .await;
            let (good_url, _good_hits, stop_good, _t_good) = spawn_export_server(
                good_node,
                chain_id,
                genesis_hash,
                ExportServerConfig::default(),
            )
            .await;

            // 1. With [bad, good] and max_blocks_per_request = 2 < export_batch_blocks = 4,
            //    bad serves chunk 1 (4..=5) on a fork extending marker 0, then chunk 2 (6..=7)
            //    hits an intra-batch parent mismatch. The writer must penalize bad, discard
            //    chunk 1, re-fetch 4..=7 from marker 0 via good, and publish canonical seg 1.
            let archive = sim.archive("intra-batch-recover/", &config).await;
            let source = Arc::new(
                RemoteBlockSource::connect(
                    &[bad_url.clone(), good_url],
                    fixture.verifier(),
                    chain_id,
                    genesis_hash,
                    RemoteBlockSourceOptions {
                        max_blocks_per_request: 2,
                        ..RemoteBlockSourceOptions::default()
                    },
                )
                .expect("connect source"),
            );
            let mut opts = fast_options();
            opts.export_batch_blocks = seg_n;
            let pub_recover =
                publisher(archive.clone(), source, fixture.verifier(), config, opts).await;
            pub_recover.publish_segment(0).await.expect("segment 0 publishes");
            pub_recover
                .publish_segment(1)
                .await
                .expect("intra-batch mismatch must recover via healthy peer");
            let marker1 = ExowareArchive::<ExowareStore>::marker(&archive.store.session(), 1)
                .await
                .unwrap()
                .expect("segment 1 marker written");
            assert_eq!(
                marker1.last_hash,
                fixture.blocks[7].hash(),
                "recovered segment 1 must match canonical block 7"
            );

            // 2. With only the split-brain upstream, the intra-batch mismatch must return a
            //    retryable Store error rather than blaming marker 0 with LinkageQuarantined.
            let archive_solo = sim.archive("intra-batch-solo/", &config).await;
            let solo_source = Arc::new(
                RemoteBlockSource::connect(
                    std::slice::from_ref(&bad_url),
                    fixture.verifier(),
                    chain_id,
                    genesis_hash,
                    RemoteBlockSourceOptions {
                        max_blocks_per_request: 2,
                        ..RemoteBlockSourceOptions::default()
                    },
                )
                .expect("connect solo source"),
            );
            let pub_solo =
                publisher(archive_solo, solo_source, fixture.verifier(), config, opts).await;
            pub_solo.publish_segment(0).await.expect("segment 0 publishes");
            let solo_err = pub_solo
                .publish_segment(1)
                .await
                .expect_err("split-brain solo upstream must fail segment 1");
            assert!(
                matches!(solo_err, ArchiveError::Store { .. }),
                "intra-batch mismatch must be retryable Store (not terminal LinkageQuarantined), got {solo_err:?}"
            );

            let _ = stop_bad.send(());
            let _ = stop_good.send(());
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn batch_boundary_forged_upstream_retries_cleanly_without_cooling_honest_peers() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let chain_id = fixture.chain_spec.chain().id();
            let genesis_hash = fixture.blocks[0].hash();
            let seg_n = 4u64;
            let config = fixture_config(&fixture, seg_n, 0, None);

            // Build a self-consistent forged batch 1 for segment 1 (blocks 4..=5): valid parent
            // linkage to block 3 and valid roots/senders, but altered extra_data so block 5's hash
            // diverges from canonical block 6's parent_hash.
            let mut forged_b4 = fixture.blocks[4].clone();
            forged_b4.header.extra_data = alloy_primitives::Bytes::from_static(b"forged-batch-1");
            let mut forged_b5 = fixture.blocks[5].clone();
            forged_b5.header.parent_hash = forged_b4.hash();
            let forged_blocks = vec![forged_b4, forged_b5];

            struct ForgedBatch1Node {
                inner: FixtureNode,
                forged: Vec<BlockData>,
            }
            impl BlockSource for ForgedBatch1Node {
                fn finalized_block_number(&self) -> Result<Option<u64>, ArchiveError> {
                    self.inner.finalized_block_number()
                }
                fn availability(&self) -> Result<LocalAvailability, ArchiveError> {
                    self.inner.availability()
                }
                fn header(&self, number: u64) -> Result<Option<Header>, ArchiveError> {
                    match number {
                        4 => Ok(Some(self.forged[0].header.clone())),
                        5 => Ok(Some(self.forged[1].header.clone())),
                        _ => self.inner.header(number),
                    }
                }
                fn body(&self, number: u64) -> Result<Option<BlockBody>, ArchiveError> {
                    match number {
                        4 => Ok(Some(self.forged[0].body.clone())),
                        5 => Ok(Some(self.forged[1].body.clone())),
                        _ => self.inner.body(number),
                    }
                }
                fn receipts(&self, number: u64) -> Result<Option<Vec<BaseReceipt>>, ArchiveError> {
                    match number {
                        4 => Ok(Some(self.forged[0].receipts.clone())),
                        5 => Ok(Some(self.forged[1].receipts.clone())),
                        _ => self.inner.receipts(number),
                    }
                }
                fn senders(&self, number: u64) -> Result<Option<Vec<Address>>, ArchiveError> {
                    match number {
                        4 => Ok(Some(self.forged[0].senders.clone())),
                        5 => Ok(Some(self.forged[1].senders.clone())),
                        _ => self.inner.senders(number),
                    }
                }
                fn account_changes(&self, number: u64) -> Result<Vec<AccountChange>, ArchiveError> {
                    match number {
                        4 => Ok(self.forged[0].account_changes.clone()),
                        5 => Ok(self.forged[1].account_changes.clone()),
                        _ => self.inner.account_changes(number),
                    }
                }
                fn storage_changes(&self, number: u64) -> Result<Vec<StorageChange>, ArchiveError> {
                    match number {
                        4 => Ok(self.forged[0].storage_changes.clone()),
                        5 => Ok(self.forged[1].storage_changes.clone()),
                        _ => self.inner.storage_changes(number),
                    }
                }
            }

            let bad_node = Arc::new(ForgedBatch1Node {
                inner: FixtureNode::new(Arc::clone(&fixture)),
                forged: forged_blocks,
            });
            let good_node = Arc::new(FixtureNode::new(Arc::clone(&fixture)));
            let (bad_url, _, stop_bad, _) = spawn_export_server(
                bad_node,
                chain_id,
                genesis_hash,
                ExportServerConfig::default(),
            )
            .await;
            let (good_url, _, stop_good, _) = spawn_export_server(
                good_node,
                chain_id,
                genesis_hash,
                ExportServerConfig::default(),
            )
            .await;

            let archive = sim.archive("batch-boundary-forged/", &config).await;
            let source = Arc::new(
                RemoteBlockSource::connect(
                    &[bad_url, good_url],
                    fixture.verifier(),
                    chain_id,
                    genesis_hash,
                    RemoteBlockSourceOptions {
                        cooldown: Duration::from_secs(30),
                        ..RemoteBlockSourceOptions::default()
                    },
                )
                .expect("connect pool"),
            );
            let mut opts = fast_options();
            opts.export_batch_blocks = 2; // 2 batches per 4-block segment
            let pub_seg =
                publisher(archive.clone(), Arc::clone(&source), fixture.verifier(), config, opts)
                    .await;
            pub_seg.publish_segment(0).await.expect("segment 0 publishes");

            // Preferred index starts at 0 (after 2 batches of seg 0: 0 -> 1 -> 0). Batch 1 of seg 1
            // fetches forged blocks 4..=5 from upstream 0; batch 2 (6..=7) disagrees on both peers.
            // Must return a retryable Store error (NOT terminal InvalidBlock) and NOT cool down the
            // honest peer at index 1.
            let first_try = pub_seg.publish_segment(1).await;
            assert!(
                matches!(first_try, Err(ArchiveError::Store { .. })),
                "forged prior batch must retry as transient Store, got {first_try:?}"
            );
            assert!(
                !source.is_in_cooldown(1),
                "honest peer must not be penalized when disagreeing with an untrusted prior batch"
            );

            // Retrying starts from preferred index 1 (honest peer), publishing canonical segment 1.
            pub_seg
                .publish_segment(1)
                .await
                .expect("retry after forged batch 1 must publish canonical segment 1");
            let marker1 = ExowareArchive::<ExowareStore>::marker(&archive.store.session(), 1)
                .await
                .unwrap()
                .expect("segment 1 marker written");
            assert_eq!(marker1.last_hash, fixture.blocks[7].hash());

            let _ = stop_bad.send(());
            let _ = stop_good.send(());
        })
        .await
        .expect("test timed out");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn quorum_not_archived_and_pruned_header_parity() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let fixture = Arc::new(ChainFixture::standard());
            let chain_id = fixture.chain_spec.chain().id();
            let genesis_hash = fixture.blocks[0].hash();

            // 1. With quorum == 2, when all upstreams report NotArchived, fetch_header returns
            //    Ok(None) and resolve_quorum_header returns Err(NotArchived), matching quorum == 1.
            let n1 = Arc::new(FixtureNode::new(Arc::clone(&fixture)));
            let n2 = Arc::new(FixtureNode::new(Arc::clone(&fixture)));
            *n1.finalized.lock().unwrap() = Some(5);
            *n2.finalized.lock().unwrap() = Some(5);
            let (u1, _, s1, _) =
                spawn_export_server(n1, chain_id, genesis_hash, ExportServerConfig::default())
                    .await;
            let (u2, _, s2, _) =
                spawn_export_server(n2, chain_id, genesis_hash, ExportServerConfig::default())
                    .await;
            let quorum_src = RemoteBlockSource::connect(
                &[u1, u2],
                fixture.verifier(),
                chain_id,
                genesis_hash,
                RemoteBlockSourceOptions { quorum: 2, ..RemoteBlockSourceOptions::default() },
            )
            .unwrap();
            assert_eq!(
                quorum_src.fetch_header(10).await.unwrap(),
                None,
                "all-NotArchived quorum fetch_header must return Ok(None)"
            );
            assert!(
                matches!(
                    quorum_src.resolve_quorum_header(10).await,
                    Err(ArchiveError::NotArchived { block: 10, highest: Some(5) })
                ),
                "all-NotArchived resolve_quorum_header must return NotArchived"
            );
            let _ = s1.send(());
            let _ = s2.send(());

            // 2. With quorum == 1, a Pruned header response fails over without cooling down the
            //    pruned upstream, matching the quorum path.
            let pruned_node = Arc::new(FixtureNode::new(Arc::clone(&fixture)));
            pruned_node.availability.lock().unwrap().headers = 5;
            let full_node = Arc::new(FixtureNode::new(Arc::clone(&fixture)));
            let (pruned_url, _, sp, _) = spawn_export_server(
                pruned_node,
                chain_id,
                genesis_hash,
                ExportServerConfig::default(),
            )
            .await;
            let (full_url, _, sf, _) = spawn_export_server(
                full_node,
                chain_id,
                genesis_hash,
                ExportServerConfig::default(),
            )
            .await;
            let single_src = RemoteBlockSource::connect(
                &[pruned_url, full_url],
                fixture.verifier(),
                chain_id,
                genesis_hash,
                RemoteBlockSourceOptions {
                    cooldown: Duration::from_secs(30),
                    ..RemoteBlockSourceOptions::default()
                },
            )
            .unwrap();
            let header =
                single_src.fetch_header(2).await.unwrap().expect("fails over to full peer");
            assert_eq!(header.number, 2);
            assert!(
                !single_src.is_in_cooldown(0),
                "Pruned response must not mark a healthy peer unhealthy in quorum == 1"
            );

            // 3. ChunkAttempts with mixed pruned + parent_mismatch must return transient Store,
            //    not LinkageQuarantined.
            let mut mixed = ChunkAttempts::default();
            mixed.record_call_error(ArchiveError::Pruned { block: 4, earliest: 8 });
            mixed.record_parent_mismatch(B256::repeat_byte(1), B256::repeat_byte(2));
            assert!(
                matches!(mixed.into_outcome(4, 5, 2), Err(ArchiveError::Store { .. })),
                "mixed pruned + parent_mismatch must not quarantine linkage"
            );

            let _ = sp.send(());
            let _ = sf.send(());
        })
        .await
        .expect("test timed out");
    }
}
