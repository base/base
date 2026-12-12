//! Verified reads from the Exoware archive.
//!
//! Every request runs at one highest marker (read in it, or shared from a request begun shortly
//! before; see [`ArchiveHead`]) in one store session floored at the sequence where that marker
//! was first seen, so its reads observe every row sequenced before the marker (T4 in
//! `EXOWARE_ARCHIVE_THREAT_MODEL.md`). When retention is enabled, [`ArchiveReader::conclude`]
//! rereads the highest marker in the same session and fails with [`ArchiveError::Pruned`] if a
//! concurrent prune moved the retention window past any block the request touched.
//!
//! - [`mod@blocks`]: continuation part streaming (T6), canonical header verification (T1),
//!   bodies, receipts, Regolith deposit nonce checks, and cached changeset rows.
//! - [`mod@locators`]: verified block-hash and tx-hash locator scans (`0x01`/`0x02`) with fresh
//!   head floor and cached-empty-head refresh (T1/T4).
//! - [`mod@state`]: historical account/storage/code resolution (`0x03`, `0x14`/`0x15`) and
//!   changeset prefetch windows (T2/T4).
//! - [`mod@logs`]: verified wildcard bloom scans (`0x10`) and concurrent chunked posting-list
//!   log queries (`0x04`/`0x05`) (T1/T6).

use std::{
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use alloy_consensus::Header;
use alloy_primitives::B256;
use tracing::{error, warn};

use crate::{
    ArchiveConfig, ArchiveError, ArchiveMetrics, ArchiveStore, ArchivedBlock, ArchivedTransaction,
    BlockVerifier, ExowareArchive, ExowareMetrics, HighestMarker, NodeState, ReadCache,
    SegmentMarker, StoreSession,
};

mod blocks;
mod locators;
mod logs;
mod state;

/// Default maximum address plus topic alternatives in one log query.
pub const DEFAULT_MAX_LOG_ALTERNATIVES: usize = 100;

/// Default maximum candidate blocks in one log query.
pub const DEFAULT_MAX_LOG_CANDIDATES: usize = 10_000;

/// Headers read per range page of a wildcard log scan.
pub const HEADER_PAGE: u64 = 1_024;

/// Default of [`ReaderLimits::prefetch_blocks`].
pub const DEFAULT_PREFETCH_BLOCKS: u64 = 8;

/// Default byte budget of one execution's prefetched changesets (see [`ExecutionState`]).
pub const DEFAULT_PREFETCH_BYTES: usize = 4 * 1024 * 1024;

/// Default byte budget of the reader's cross-request cache (see [`ReadCache`]).
pub const DEFAULT_CACHE_BYTES: usize = 256 * 1024 * 1024;

/// Candidate blocks whose header, body, and receipts a log query reads per `get_many`.
pub const LOG_BLOCKS_PER_READ: usize = 32;

/// Chunks of [`LOG_BLOCKS_PER_READ`] candidate blocks a log query reads concurrently while
/// still emitting logs in ascending block order.
pub const LOG_CHUNKS_IN_FLIGHT: usize = 4;

/// Maximum concurrent posting range queries issued by one [`ArchiveReader::posting_candidates`]
/// call.
pub const LOG_POSTINGS_IN_FLIGHT: usize = 8;

/// Default time a request may start from the highest marker an earlier request read (see
/// [`ReaderLimits::head_ttl`]).
pub const DEFAULT_HEAD_TTL: Duration = Duration::from_secs(1);

/// Reader limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReaderLimits {
    /// Maximum address plus topic alternatives in one log query.
    pub max_log_alternatives: usize,
    /// Maximum candidate blocks in one log query.
    pub max_log_candidates: usize,
    /// Byte budget of the cross-request cache ([`ReadCache`]); `0` caches nothing.
    pub cache_bytes: usize,
    /// How long after one request read the highest marker later requests start from it instead
    /// of reading it again (see [`ArchiveHead`]); zero reads it in every request.
    pub head_ttl: Duration,
    /// Blocks after the base block whose changesets one execution prefetches within its budget.
    pub prefetch_blocks: u64,
}

impl Default for ReaderLimits {
    fn default() -> Self {
        Self {
            max_log_alternatives: DEFAULT_MAX_LOG_ALTERNATIVES,
            max_log_candidates: DEFAULT_MAX_LOG_CANDIDATES,
            cache_bytes: DEFAULT_CACHE_BYTES,
            head_ttl: DEFAULT_HEAD_TTL,
            prefetch_blocks: DEFAULT_PREFETCH_BLOCKS,
        }
    }
}

/// The highest marker as a request last read it, which requests begun within
/// [`ReaderLimits::head_ttl`] reuse without an extra marker read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveHead {
    /// When the head was observed.
    pub read_at: Instant,
    /// Highest published marker, or `None` when nothing is published yet.
    pub highest: Option<HighestMarker>,
    /// Store sequence where this segment was first seen: fixed floor for sessions using it.
    pub floor: Option<u64>,
}

/// The archive's extent resolved at the start of a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveSnapshot {
    /// Highest published segment.
    pub highest_segment: u64,
    /// Marker of [`Self::highest_segment`].
    pub marker: SegmentMarker,
    /// Earliest served segment under retention.
    pub earliest_segment: u64,
}

/// One read request: a store session, the snapshot it runs at, and the lowest block touched.
#[derive(Debug)]
pub struct ArchiveRequest<Sess> {
    /// Store session shared by every read of the request.
    pub session: Sess,
    /// Archive extent, or `None` when no segment is published.
    pub snapshot: Option<ArchiveSnapshot>,
    /// Lowest block read (`u64::MAX` before any read).
    pub lowest_block: AtomicU64,
    /// Whether [`Self::snapshot`] came from an earlier request's [`ArchiveHead`].
    pub cached_head: bool,
}

impl<Sess> ArchiveRequest<Sess> {
    /// Records that the request depended on block `number`.
    pub fn touch(&self, number: u64) {
        self.lowest_block.fetch_min(number, Ordering::Relaxed);
    }
}

/// Verified reader over an Exoware archive.
pub struct ArchiveReader<S, N: ?Sized> {
    /// Archive handle.
    pub archive: ExowareArchive<S>,
    /// Stored config verified against the node's chain identity.
    pub config: ArchiveConfig,
    /// Root, sender, and deposit-nonce verifier.
    pub verifier: BlockVerifier,
    /// Local node state and canonical hashes.
    pub node: Arc<N>,
    /// Configured reader limits.
    pub limits: ReaderLimits,
    /// Cross-request cache of decoded changesets, postings, hashes, locators, and blocks.
    pub cache: ReadCache,
    /// Last fresh head observed.
    pub head: Mutex<Option<ArchiveHead>>,
}

impl<S: std::fmt::Debug, N: ?Sized> std::fmt::Debug for ArchiveReader<S, N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArchiveReader")
            .field("archive", &self.archive)
            .field("config", &self.config)
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

impl<S: ArchiveStore, N: NodeState + ?Sized> ArchiveReader<S, N> {
    /// Opens a reader, verifying that the stored archive config matches `chain_id` and
    /// `genesis_hash`. Mismatches disable the archive link and set `link_disabled = 1`.
    pub async fn open(
        archive: ExowareArchive<S>,
        verifier: BlockVerifier,
        node: Arc<N>,
        chain_id: u64,
        genesis_hash: B256,
        limits: ReaderLimits,
    ) -> Result<Self, ArchiveError> {
        let session = archive.store.session();
        let config =
            ExowareArchive::<S>::read_config(&session).await?.ok_or(ArchiveError::ConfigMissing)?;
        let mismatch = if config.chain_id != chain_id {
            Some(format!(
                "archive chain id {} differs from node chain id {chain_id}",
                config.chain_id
            ))
        } else if config.genesis_hash != genesis_hash {
            Some(format!(
                "archive genesis {} differs from node genesis {genesis_hash}",
                config.genesis_hash
            ))
        } else {
            None
        };
        if let Some(reason) = mismatch {
            ArchiveMetrics::link_disabled().set(1.0);
            error!(reason = %reason, "archive link disabled");
            return Err(ArchiveError::LinkDisabled { reason });
        }
        ArchiveMetrics::link_disabled().set(0.0);
        Ok(Self {
            archive,
            config,
            verifier,
            node,
            limits,
            cache: ReadCache::new(limits.cache_bytes),
            head: Mutex::default(),
        })
    }

    /// Starts a request from the last head if younger than [`ReaderLimits::head_ttl`], else
    /// calls [`Self::begin_fresh`].
    pub async fn begin(&self) -> Result<ArchiveRequest<S::Session>, ArchiveError> {
        let head = *self.head.lock().unwrap_or_else(PoisonError::into_inner);
        match head.filter(|head| head.read_at.elapsed() < self.limits.head_ttl) {
            Some(head) => {
                ArchiveMetrics::requests().increment(1);
                Ok(self.request_at(self.archive.store.fixed_session(head.floor), head, true))
            }
            None => self.begin_fresh().await,
        }
    }

    /// Updates [`Self::head`] monotonically from an observed `(highest, observed_floor)` pair so
    /// out-of-order refreshes never overwrite a newer marker or sequence floor, and returns the
    /// resulting head.
    pub fn record_head(
        &self,
        highest: Option<HighestMarker>,
        observed: Option<u64>,
    ) -> ArchiveHead {
        let mut guard = self.head.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        let next = guard.map_or_else(
            || ArchiveHead { read_at: now, highest, floor: highest.and(observed) },
            |current| match (current.highest, highest) {
                (Some(cur), Some(new)) if new.segment < cur.segment => current,
                (Some(_), None) => current,
                (Some(cur), Some(new)) if new.segment == cur.segment => ArchiveHead {
                    read_at: now,
                    highest: Some(cur),
                    floor: current.floor.or(observed),
                },
                (None, None) => ArchiveHead { read_at: now, highest: None, floor: current.floor },
                (_, Some(new)) => ArchiveHead {
                    read_at: now,
                    highest: Some(new),
                    floor: observed.max(current.floor),
                },
            },
        );
        *guard = Some(next);
        next
    }

    /// Starts a request from the highest marker read now, opens its dependent session at the
    /// newly observed marker floor, and records the head monotonically.
    pub async fn begin_fresh(&self) -> Result<ArchiveRequest<S::Session>, ArchiveError> {
        ArchiveMetrics::requests().increment(1);
        let last_floor =
            self.head.lock().unwrap_or_else(PoisonError::into_inner).and_then(|h| h.floor);
        let probe = self.archive.store.fixed_session(last_floor);
        let highest = ExowareArchive::<S>::highest_marker(&probe).await?;
        let head = self.record_head(highest, probe.observed());
        let session = if head.floor == last_floor {
            probe
        } else {
            self.archive.store.fixed_session(head.floor)
        };
        Ok(self.request_at(session, head, false))
    }

    /// Constructs a request over `session` anchored at `head`.
    pub fn request_at(
        &self,
        session: S::Session,
        head: ArchiveHead,
        cached_head: bool,
    ) -> ArchiveRequest<S::Session> {
        ArchiveRequest {
            session,
            snapshot: head.highest.map(|highest| ArchiveSnapshot {
                highest_segment: highest.segment,
                marker: highest.marker,
                earliest_segment: self.config.earliest_segment(Some(highest.segment)),
            }),
            lowest_block: AtomicU64::new(u64::MAX),
            cached_head,
        }
    }

    /// Ends a request: with retention configured, rereads the highest marker in the request's
    /// session and fails with [`ArchiveError::Pruned`] if retention moved past any touched block.
    /// Records verification faults and store read counts.
    pub async fn conclude<T>(
        &self,
        request: &ArchiveRequest<S::Session>,
        result: Result<T, ArchiveError>,
    ) -> Result<T, ArchiveError> {
        let concluded = self.conclude_inner(request, result).await;
        ExowareMetrics::request_store_reads().record(request.session.calls() as f64);
        concluded
    }

    /// [`Self::conclude`] without recording the store-call histogram.
    pub async fn conclude_inner<T>(
        &self,
        request: &ArchiveRequest<S::Session>,
        result: Result<T, ArchiveError>,
    ) -> Result<T, ArchiveError> {
        // Record verification faults before the retention reread so a store failure or concurrent
        // prune during the reread never drops tampered-store accounting.
        if let Err(ArchiveError::Unavailable { domain, reason }) = &result {
            ArchiveMetrics::faults(domain.name()).increment(1);
            warn!(domain = domain.name(), reason = %reason, "archive answer rejected");
        }
        let lowest = request.lowest_block.load(Ordering::Relaxed);
        if lowest != u64::MAX && self.config.retain_segments.is_some() {
            let highest = ExowareArchive::<S>::highest_marker(&request.session).await?;
            let earliest =
                self.config.first_block(self.config.earliest_segment(highest.map(|h| h.segment)));
            if lowest < earliest {
                return Err(ArchiveError::Pruned { block: lowest, earliest });
            }
        }
        result
    }

    /// Highest archived block of `request`, if any segment is published.
    pub fn highest_block(&self, request: &ArchiveRequest<S::Session>) -> Option<u64> {
        request.snapshot.map(|s| self.config.last_block(s.highest_segment))
    }

    /// Checks that `number` lies inside `[E·N, H]` and records it as touched.
    pub fn check_range(
        &self,
        request: &ArchiveRequest<S::Session>,
        number: u64,
    ) -> Result<ArchiveSnapshot, ArchiveError> {
        let snapshot =
            request.snapshot.ok_or(ArchiveError::NotArchived { block: number, highest: None })?;
        let highest = self.config.last_block(snapshot.highest_segment);
        if number > highest {
            return Err(ArchiveError::NotArchived { block: number, highest: Some(highest) });
        }
        let earliest = self.config.first_block(snapshot.earliest_segment);
        if number < earliest {
            return Err(ArchiveError::Pruned { block: number, earliest });
        }
        request.touch(number);
        Ok(snapshot)
    }

    /// Maps a decode failure of stored data to an integrity fault.
    pub fn integrity(err: ArchiveError) -> ArchiveError {
        match err {
            ArchiveError::Decode { domain, reason } => ArchiveError::Unavailable { domain, reason },
            other => other,
        }
    }

    /// Runs `op` inside a `begin` + `conclude` lifecycle, retrying once from a fresh head if a
    /// cached-head request hits [`ArchiveError::NotArchived`].
    pub(super) async fn with_request<T>(
        &self,
        op: impl Clone + AsyncFnOnce(&ArchiveRequest<S::Session>) -> Result<T, ArchiveError>,
    ) -> Result<T, ArchiveError> {
        let mut request = self.begin().await?;
        let mut result = op.clone()(&request).await;
        if request.cached_head && matches!(result, Err(ArchiveError::NotArchived { .. })) {
            request = self.begin_fresh().await?;
            result = op(&request).await;
        }
        self.conclude(&request, result).await
    }

    /// Reads and verifies block `number` in its own request.
    pub async fn block(&self, number: u64) -> Result<ArchivedBlock, ArchiveError> {
        self.with_request(async |request| self.block_in(request, number).await).await
    }

    /// Reads and verifies the header of block `number` in its own request.
    pub async fn header(&self, number: u64) -> Result<(Header, B256), ArchiveError> {
        self.with_request(async |request| self.header_in(request, number).await).await
    }

    /// Resolves a block hash in its own request.
    pub async fn block_number_by_hash(&self, hash: B256) -> Result<Option<u64>, ArchiveError> {
        self.with_request(async |request| self.block_number_by_hash_in(request, hash).await).await
    }

    /// Resolves a transaction hash in its own request.
    pub async fn transaction_by_hash(
        &self,
        hash: B256,
    ) -> Result<Option<ArchivedTransaction>, ArchiveError> {
        self.with_request(async |request| self.transaction_by_hash_in(request, hash).await).await
    }
}

#[cfg(test)]
mod tests {
    use std::{
        ops::ControlFlow,
        sync::atomic::{AtomicBool, AtomicUsize},
    };

    use async_trait::async_trait;
    use bytes::Bytes;
    use exoware_sdk::{RangeMode, prune_policy::PrunePolicy};
    use tokio::sync::Notify;

    use super::*;
    use crate::{
        ArchiveKey, ExowareStore, Family,
        test_utils::{
            ChainFixture, FaultyStore, FixtureNode, TEST_N, TestSimulator, bounded, fixture_config,
            publish_through, reader, reader_with,
        },
    };

    #[tokio::test(flavor = "multi_thread")]
    async fn prune_race_and_cached_head_safety() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture_config(&fixture, TEST_N, 0, Some(2));
            let archive = sim.archive("t-prune-race/", &config).await;
            publish_through(&archive, &fixture, config, 1).await;

            let r = reader(archive.clone(), FixtureNode::new(Arc::clone(&fixture))).await;
            // Warm cache for block 1 before pruning segment 0.
            let _ = r.block(1).await.unwrap();

            // Paused request reads block 1 (even from cache!) and an unknown hash before segment 2
            // is published; conclude rejects both with Pruned once retention advances past seg 0.
            let req_block = r.begin().await.unwrap();
            let block_res = r.block_in(&req_block, 1).await;
            assert!(block_res.is_ok());

            let req_miss = r.begin().await.unwrap();
            let miss_res = r.block_number_by_hash_in(&req_miss, B256::repeat_byte(0x99)).await;
            assert_eq!(miss_res.unwrap(), None);

            // Publishing segment 2 advances retention window to earliest_segment = 1 (block 8).
            publish_through(&archive, &fixture, config, 2).await;
            assert!(matches!(
                r.conclude(&req_block, block_res).await,
                Err(ArchiveError::Pruned { block: 1, earliest: 8 })
            ));
            assert!(matches!(
                r.conclude(&req_miss, Ok(None::<u64>)).await,
                Err(ArchiveError::Pruned { block: 0, earliest: 8 })
            ));

            // Cached-head TTL skips marker reads and locates hashes published since the cached head.
            let config_ttl = fixture_config(&fixture, TEST_N, 0, None);
            let archive_ttl = sim.archive("t-ttl/", &config_ttl).await;
            publish_through(&archive_ttl, &fixture, config_ttl, 1).await;
            let faulty = Arc::new(FaultyStore::new(Arc::clone(&archive_ttl.store), vec![]));
            let r_ttl = reader_with(
                ExowareArchive::new(Arc::clone(&faulty)),
                FixtureNode::new(Arc::clone(&fixture)),
                ReaderLimits { head_ttl: Duration::from_secs(60), ..Default::default() },
            )
            .await;
            let _ = r_ttl.header(5).await.unwrap();
            faulty.take_ranges();
            let req_cached = r_ttl.begin().await.unwrap();
            assert!(req_cached.cached_head);
            assert!(faulty.take_ranges().is_empty(), "cached head skips marker scan");

            // Publish segment 2; locator in segment 2 is still found via locate_past.
            publish_through(&archive_ttl, &fixture, config_ttl, 2).await;
            let seg2_hash = fixture.blocks[18].hash();
            assert_eq!(r_ttl.locate_block_in(&req_cached, seg2_hash).await.unwrap(), Some(18));
            assert!(matches!(
                r_ttl.block_in(&req_cached, 18).await,
                Err(ArchiveError::NotArchived { block: 18, highest: Some(15) })
            ));
            let fresh = r_ttl.begin_fresh().await.unwrap();
            assert_eq!(r_ttl.block_in(&fresh, 18).await.unwrap().hash, seg2_hash);
        })
        .await;
    }

    /// Shared state for [`LaggingReplicaStore`].
    #[derive(Debug)]
    struct LaggingReplicaState {
        inner: Arc<ExowareStore>,
        /// Minimum floor required to observe rows belonging to segments `>= lagging_from_seg`.
        required_floor: Mutex<Option<u64>>,
        /// First segment hidden from sessions with `floor < required_floor`.
        lagging_from_seg: AtomicU64,
        /// Sequence number reported by marker reads once `required_floor` is set.
        marker_observed: AtomicU64,
    }

    /// Hand-rolled lagging-replica store wrapper that simulates a query replica lagging behind
    /// marker publication unless the session passes the observed marker floor. Needed because
    /// the test controls per-session floor visibility across trait methods.
    #[derive(Debug, Clone)]
    struct LaggingReplicaStore(Arc<LaggingReplicaState>);

    impl LaggingReplicaState {
        fn is_lagging(&self, floor: Option<u64>) -> bool {
            let Some(req) = *self.required_floor.lock().unwrap() else { return false };
            floor.is_none_or(|f| f < req)
        }

        fn key_in_lagging_segment(&self, key: &Bytes) -> bool {
            let from_seg = self.lagging_from_seg.load(Ordering::Acquire);
            let Some(family) = ArchiveKey::family(key) else { return false };
            if matches!(family, Family::Config | Family::Marker) {
                return false;
            }
            let Some(num) = ArchiveKey::number(key) else { return false };
            let seg = if family.keyed_by_block() { num / TEST_N } else { num };
            seg >= from_seg
        }
    }

    #[derive(Debug)]
    struct LaggingReplicaSession {
        store: Arc<LaggingReplicaState>,
        inner: crate::ExowareSession,
        floor: Option<u64>,
        observed: AtomicU64,
        has_observed: AtomicBool,
    }

    #[async_trait]
    impl StoreSession for LaggingReplicaSession {
        async fn get(&self, key: &Bytes) -> Result<Option<Bytes>, ArchiveError> {
            if self.store.is_lagging(self.floor) && self.store.key_in_lagging_segment(key) {
                return Ok(None);
            }
            self.inner.get(key).await
        }

        async fn get_many(&self, keys: &[Bytes]) -> Result<Vec<Option<Bytes>>, ArchiveError> {
            let mut out = self.inner.get_many(keys).await?;
            if self.store.is_lagging(self.floor) {
                for (key, slot) in keys.iter().zip(out.iter_mut()) {
                    if self.store.key_in_lagging_segment(key) {
                        *slot = None;
                    }
                }
            }
            Ok(out)
        }

        async fn range(
            &self,
            start: &Bytes,
            end: &Bytes,
            limit: usize,
            mode: RangeMode,
        ) -> Result<Vec<(Bytes, Bytes)>, ArchiveError> {
            let rows = self.inner.range(start, end, limit, mode).await?;
            if ArchiveKey::family(start) == Some(Family::Marker) {
                let obs = self.store.marker_observed.load(Ordering::Acquire);
                self.observed.store(obs, Ordering::Release);
                self.has_observed.store(true, Ordering::Release);
                return Ok(rows);
            }
            if self.store.is_lagging(self.floor) {
                return Ok(rows
                    .into_iter()
                    .filter(|(k, _)| !self.store.key_in_lagging_segment(k))
                    .collect());
            }
            Ok(rows)
        }

        async fn range_visit(
            &self,
            start: &Bytes,
            end: &Bytes,
            limit: usize,
            visit: &mut (dyn FnMut(Bytes, Bytes) -> Result<ControlFlow<()>, ArchiveError> + Send),
        ) -> Result<(), ArchiveError> {
            let lagging = self.store.is_lagging(self.floor);
            let store = Arc::clone(&self.store);
            self.inner
                .range_visit(start, end, limit, &mut |key, value| {
                    if lagging && store.key_in_lagging_segment(&key) {
                        return Ok(ControlFlow::Continue(()));
                    }
                    visit(key, value)
                })
                .await
        }

        async fn range_within(
            &self,
            start: &Bytes,
            end: &Bytes,
            limit: usize,
            max_bytes: usize,
        ) -> Result<(Vec<(Bytes, Bytes)>, bool), ArchiveError> {
            let (rows, stopped) = self.inner.range_within(start, end, limit, max_bytes).await?;
            if self.store.is_lagging(self.floor) {
                let filtered = rows
                    .into_iter()
                    .filter(|(k, _)| !self.store.key_in_lagging_segment(k))
                    .collect();
                return Ok((filtered, stopped));
            }
            Ok((rows, stopped))
        }

        fn calls(&self) -> u64 {
            self.inner.calls()
        }

        fn observed(&self) -> Option<u64> {
            if self.has_observed.load(Ordering::Acquire) {
                Some(self.observed.load(Ordering::Acquire))
            } else {
                self.inner.observed()
            }
        }
    }

    #[async_trait]
    impl ArchiveStore for LaggingReplicaStore {
        type Session = LaggingReplicaSession;

        fn session(&self) -> Self::Session {
            LaggingReplicaSession {
                store: Arc::clone(&self.0),
                inner: self.0.inner.session(),
                floor: None,
                observed: AtomicU64::new(0),
                has_observed: AtomicBool::new(false),
            }
        }

        fn fixed_session(&self, floor: Option<u64>) -> Self::Session {
            LaggingReplicaSession {
                store: Arc::clone(&self.0),
                inner: self.0.inner.fixed_session(None),
                floor,
                observed: AtomicU64::new(0),
                has_observed: AtomicBool::new(false),
            }
        }

        async fn put(&self, rows: &[(Bytes, Bytes)]) -> Result<u64, ArchiveError> {
            self.0.inner.put(rows).await
        }

        async fn prune(&self, policies: &[PrunePolicy]) -> Result<(), ArchiveError> {
            self.0.inner.prune(policies).await
        }

        fn key_prefix_len(&self) -> usize {
            self.0.inner.key_prefix_len()
        }
    }

    /// Shared state for [`OutOfOrderHeadStore`].
    #[derive(Debug)]
    struct OutOfOrderHeadState {
        inner: Arc<ExowareStore>,
        seg0_marker: Bytes,
        seg1_marker: Bytes,
        marker_calls: AtomicUsize,
        first_started: Arc<Notify>,
        release_first: Arc<Notify>,
    }

    /// Hand-rolled store wrapper that scripts two concurrent `highest_marker` calls to finish out
    /// of order, proving `begin_fresh` updates `ArchiveReader::head` monotonically.
    #[derive(Debug, Clone)]
    struct OutOfOrderHeadStore(Arc<OutOfOrderHeadState>);

    #[derive(Debug)]
    struct OutOfOrderHeadSession {
        store: Arc<OutOfOrderHeadState>,
        inner: crate::ExowareSession,
        observed: Mutex<Option<u64>>,
    }

    #[async_trait]
    impl StoreSession for OutOfOrderHeadSession {
        async fn get(&self, key: &Bytes) -> Result<Option<Bytes>, ArchiveError> {
            self.inner.get(key).await
        }

        async fn get_many(&self, keys: &[Bytes]) -> Result<Vec<Option<Bytes>>, ArchiveError> {
            self.inner.get_many(keys).await
        }

        async fn range(
            &self,
            start: &Bytes,
            end: &Bytes,
            limit: usize,
            mode: RangeMode,
        ) -> Result<Vec<(Bytes, Bytes)>, ArchiveError> {
            if ArchiveKey::family(start) == Some(Family::Marker) {
                let idx = self.store.marker_calls.fetch_add(1, Ordering::AcqRel);
                if idx == 0 {
                    // Older refresh sees segment 0 at floor 10, then stalls until the newer refresh
                    // completes with segment 1 at floor 20.
                    self.store.first_started.notify_one();
                    self.store.release_first.notified().await;
                    *self.observed.lock().unwrap() = Some(10);
                    return Ok(vec![(ArchiveKey::marker(0), self.store.seg0_marker.clone())]);
                }
                *self.observed.lock().unwrap() = Some(20);
                return Ok(vec![(ArchiveKey::marker(1), self.store.seg1_marker.clone())]);
            }
            self.inner.range(start, end, limit, mode).await
        }

        async fn range_visit(
            &self,
            start: &Bytes,
            end: &Bytes,
            limit: usize,
            visit: &mut (dyn FnMut(Bytes, Bytes) -> Result<ControlFlow<()>, ArchiveError> + Send),
        ) -> Result<(), ArchiveError> {
            self.inner.range_visit(start, end, limit, visit).await
        }

        async fn range_within(
            &self,
            start: &Bytes,
            end: &Bytes,
            limit: usize,
            max_bytes: usize,
        ) -> Result<(Vec<(Bytes, Bytes)>, bool), ArchiveError> {
            self.inner.range_within(start, end, limit, max_bytes).await
        }

        fn calls(&self) -> u64 {
            self.inner.calls()
        }

        fn observed(&self) -> Option<u64> {
            *self.observed.lock().unwrap()
        }
    }

    #[async_trait]
    impl ArchiveStore for OutOfOrderHeadStore {
        type Session = OutOfOrderHeadSession;

        fn session(&self) -> Self::Session {
            OutOfOrderHeadSession {
                store: Arc::clone(&self.0),
                inner: self.0.inner.session(),
                observed: Mutex::default(),
            }
        }

        fn fixed_session(&self, _floor: Option<u64>) -> Self::Session {
            OutOfOrderHeadSession {
                store: Arc::clone(&self.0),
                inner: self.0.inner.fixed_session(None),
                observed: Mutex::default(),
            }
        }

        async fn put(&self, rows: &[(Bytes, Bytes)]) -> Result<u64, ArchiveError> {
            self.0.inner.put(rows).await
        }

        async fn prune(&self, policies: &[PrunePolicy]) -> Result<(), ArchiveError> {
            self.0.inner.prune(policies).await
        }

        fn key_prefix_len(&self) -> usize {
            self.0.inner.key_prefix_len()
        }
    }

    /// `begin_fresh` and `locate_past` must open their dependent session at the newly observed
    /// marker floor so the first read after publication does not hit a lagging replica, and
    /// out-of-order refreshes must never regress `ArchiveReader::head`.
    #[tokio::test(flavor = "multi_thread")]
    async fn begin_fresh_and_locate_past_use_new_floor_and_monotonic_head() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture_config(&fixture, TEST_N, 0, None);
            let archive = sim.archive("floor-lag/", &config).await;
            publish_through(&archive, &fixture, config, 0).await;

            // 1. Lagging replica on first read after segment 1 publication (begin_fresh & locate_past).
            let replica_state = Arc::new(LaggingReplicaState {
                inner: Arc::clone(&archive.store),
                required_floor: Mutex::new(None),
                lagging_from_seg: AtomicU64::new(1),
                marker_observed: AtomicU64::new(10),
            });
            let r = ArchiveReader::open(
                ExowareArchive::new(Arc::new(LaggingReplicaStore(Arc::clone(&replica_state)))),
                fixture.verifier(),
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                fixture.chain_spec.chain().id(),
                fixture.blocks[0].hash(),
                ReaderLimits {
                    head_ttl: Duration::from_secs(60),
                    cache_bytes: 0,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

            // Prime cached head at segment 0 (floor 10).
            let _ = r.block(0).await.expect("segment 0 readable");
            assert_eq!(r.head.lock().unwrap().unwrap().floor, Some(10));

            // Publish segment 1; replica now hides segment 1 rows unless floor >= 200.
            publish_through(&archive, &fixture, config, 1).await;
            replica_state.marker_observed.store(200, Ordering::Release);
            *replica_state.required_floor.lock().unwrap() = Some(200);

            // `locate_past` from the cached segment-0 request must find seg 1's tx via floor 200.
            let tx_in_seg1 = fixture.blocks[8].body.transactions[0].tx_hash();
            let cached_req = r.begin().await.unwrap();
            assert!(cached_req.cached_head);
            assert_eq!(cached_req.snapshot.unwrap().highest_segment, 0);
            let located = r
                .locate_transaction_in(&cached_req, tx_in_seg1)
                .await
                .expect("locate_past succeeds against lagging replica");
            assert_eq!(
                located,
                Some((8, 0)),
                "locate_past must open dependent session at newly observed floor 200"
            );

            // Reset a fresh reader primed at seg 0 (floor 10) and test `begin_fresh` directly.
            let replica2_state = Arc::new(LaggingReplicaState {
                inner: Arc::clone(&archive.store),
                required_floor: Mutex::new(Some(200)),
                lagging_from_seg: AtomicU64::new(1),
                marker_observed: AtomicU64::new(200),
            });
            let r2 = ArchiveReader::open(
                ExowareArchive::new(Arc::new(LaggingReplicaStore(Arc::clone(&replica2_state)))),
                fixture.verifier(),
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                fixture.chain_spec.chain().id(),
                fixture.blocks[0].hash(),
                ReaderLimits { cache_bytes: 0, ..Default::default() },
            )
            .await
            .unwrap();
            // Seed head at seg 0 / floor 10 before calling begin_fresh.
            let seg0_marker = ExowareArchive::<ExowareStore>::marker(&archive.store.session(), 0)
                .await
                .unwrap()
                .unwrap();
            r2.record_head(Some(HighestMarker { segment: 0, marker: seg0_marker }), Some(10));
            let fresh = r2.begin_fresh().await.expect("begin_fresh reads new marker");
            let block8 = r2
                .block_in(&fresh, 8)
                .await
                .expect("first read after begin_fresh must use newly observed floor 200");
            assert_eq!(block8.header.number, 8);

            // 2. Out-of-order refreshes must never overwrite a newer head with an older one.
            let seg1_marker = ExowareArchive::<ExowareStore>::marker(&archive.store.session(), 1)
                .await
                .unwrap()
                .unwrap();
            let ooo = Arc::new(OutOfOrderHeadState {
                inner: Arc::clone(&archive.store),
                seg0_marker: Bytes::from(seg0_marker.encode()),
                seg1_marker: Bytes::from(seg1_marker.encode()),
                marker_calls: AtomicUsize::new(0),
                first_started: Arc::new(Notify::new()),
                release_first: Arc::new(Notify::new()),
            });
            let r_ooo = Arc::new(
                ArchiveReader::open(
                    ExowareArchive::new(Arc::new(OutOfOrderHeadStore(Arc::clone(&ooo)))),
                    fixture.verifier(),
                    Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                    fixture.chain_spec.chain().id(),
                    fixture.blocks[0].hash(),
                    ReaderLimits::default(),
                )
                .await
                .unwrap(),
            );
            let r_first = Arc::clone(&r_ooo);
            let first_task = tokio::spawn(async move { r_first.begin_fresh().await.unwrap() });
            ooo.first_started.notified().await;

            // Second refresh completes first with segment 1 / floor 20.
            let second = r_ooo.begin_fresh().await.unwrap();
            assert_eq!(second.snapshot.unwrap().highest_segment, 1);
            assert_eq!(r_ooo.head.lock().unwrap().unwrap().floor, Some(20));

            // Release the older refresh (segment 0 / floor 10) and verify head does not regress.
            ooo.release_first.notify_one();
            let _ = first_task.await.unwrap();
            let final_head = r_ooo.head.lock().unwrap().unwrap();
            assert_eq!(
                final_head.highest.map(|h| h.segment),
                Some(1),
                "stale refresh must not overwrite newer segment 1 with segment 0"
            );
            assert_eq!(
                final_head.floor,
                Some(20),
                "stale refresh must not regress floor from 20 back to 10"
            );
        })
        .await;
    }
}
