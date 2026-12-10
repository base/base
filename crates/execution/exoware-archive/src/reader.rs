//! Verified reads from the archive.
//!
//! Every request runs at one highest marker (read in it, or shared from a request begun shortly
//! before; see [`ArchiveHead`]) in one store session floored at the sequence where that marker
//! was first seen, so its reads observe every row sequenced before the marker. When retention is
//! enabled, [`ArchiveReader::conclude`] rereads the highest marker in the same session and fails
//! with [`ArchiveError::Pruned`] if a concurrent prune moved the retention window past any block
//! the request touched.
//!
//! Block, hash, receipt, Regolith deposit nonce, and wildcard bloom header answers are
//! cryptographically verified per request. State and indexed-log completeness relies on a
//! non-corrupt store, checked on demand by [`crate::SegmentAuditor`].

use std::{
    collections::{BTreeMap, HashMap},
    ops::ControlFlow,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use alloy_consensus::{Header, constants::KECCAK_EMPTY};
use alloy_primitives::{Address, B256, Bloom, Bytes as AlloyBytes, U256};
use async_trait::async_trait;
use base_common_consensus::{BaseReceipt, BaseTimeUpdateTx};
use bytes::Bytes;
use exoware_sdk::RangeMode;
use futures::StreamExt;
use roaring::RoaringBitmap;
use tracing::{debug, error, warn};

use crate::{
    AccountChange, AccountInfo, ArchiveConfig, ArchiveDomain, ArchiveError, ArchiveKey,
    ArchiveMetrics, ArchiveStore, ArchivedBlock, ArchivedLog, ArchivedTransaction, BlockBody,
    BlockCodec, BlockVerifier, CACHE_ENTRY_OVERHEAD, CacheEntry, CacheKey, ChangeRow,
    ChangesetWindow, ExecutionState, ExowareArchive, ExowareMetrics, Family, HighestMarker,
    KeyPostings, LogFilter, NodeState, OffsetSet, PartAssembly, ReadCache, SegmentMarker, StateKey,
    StorageChange, StoreSession, VALUE_PART_LEN, ValueParts,
};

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

/// Result of resolving a historical state key purely from archive rows, without consulting a
/// local node's state at the archive head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateChangeLookup<V> {
    /// The key changed in `(base, head_block]`; the enclosed value is the before-value at the
    /// earliest change block after `base`.
    Changed(V),
    /// The key did not change in `(base, head_block]`; callers with a local node must verify
    /// `canonical_hash(head_block) == head_hash` and read the key at `head_block`.
    UnchangedAt {
        /// Highest archived block covered by the pinned snapshot.
        head_block: u64,
        /// Marker `last_hash` of `head_block`.
        head_hash: B256,
    },
}

/// [`NodeState`] implementation for standalone readers colocated with the store without a local
/// execution node.
///
/// Canonical hashes are left to remote callers (returning `Ok(None)`), and node-state/bytecode
/// fallbacks return [`ArchiveError::Local`].
#[derive(Debug, Clone, Copy, Default)]
pub struct NoNodeState;

#[async_trait]
impl NodeState for NoNodeState {
    async fn canonical_hash(&self, _number: u64) -> Result<Option<B256>, ArchiveError> {
        Ok(None)
    }

    async fn account_at(
        &self,
        _block: u64,
        _address: Address,
    ) -> Result<Option<AccountInfo>, ArchiveError> {
        Err(ArchiveError::Local { reason: "standalone reader has no local node state".to_string() })
    }

    async fn storage_at(
        &self,
        _block: u64,
        _address: Address,
        _slot: B256,
    ) -> Result<U256, ArchiveError> {
        Err(ArchiveError::Local { reason: "standalone reader has no local node state".to_string() })
    }

    async fn bytecode(&self, _code_hash: B256) -> Result<Option<AlloyBytes>, ArchiveError> {
        Err(ArchiveError::Local {
            reason: "standalone reader has no local bytecode store".to_string(),
        })
    }
}

/// Raw canonical block rows served by a standalone reader for local verification on a remote node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawBlockRows {
    /// RLP-encoded header (`0x10`).
    pub header: Bytes,
    /// Canonical body bytes (`0x11`).
    pub body: Bytes,
    /// Canonical receipt bytes (`0x12`).
    pub receipts: Bytes,
    /// Concatenated 20-byte sender addresses (`0x13`).
    pub senders: Bytes,
    /// Canonical account changeset (`0x14`), populated for Regolith-window blocks with deposit
    /// receipts so the remote node can locally verify deposit nonces.
    pub regolith_account_changes: Option<Bytes>,
}

/// Raw canonical header, body, and receipt rows for one block in a `blocks_with_receipts` range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawBlockWithReceiptsRows {
    /// Block number.
    pub number: u64,
    /// RLP-encoded header (`0x10`).
    pub header: Bytes,
    /// Canonical body bytes (`0x11`).
    pub body: Bytes,
    /// Canonical receipt bytes (`0x12`).
    pub receipts: Bytes,
    /// `(senders, account_changes)` populated for Regolith-window blocks with deposit receipts.
    pub regolith_proof: Option<(Bytes, Bytes)>,
}

/// Raw canonical rows for one block returned by a standalone log query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawLogBlockRows {
    /// Block number.
    pub number: u64,
    /// RLP-encoded header (`0x10`).
    pub header: Bytes,
    /// Canonical body bytes (`0x11`), `None` only for zero-bloom blocks in a wildcard scan.
    pub body: Option<Bytes>,
    /// Canonical receipt bytes (`0x12`), `None` only for zero-bloom blocks in a wildcard scan.
    pub receipts: Option<Bytes>,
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
#[derive(Debug)]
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

    /// Verifies a client-supplied remote state snapshot against the server's published head
    /// (using the cached head fast path and refreshing once if `highest_segment` is newer) and
    /// builds a pinned [`ArchiveRequest`] whose session floor is at least the server's observed
    /// head floor.
    ///
    /// Rejects future `highest_segment`, mismatched head hashes at the live tip, pruned snapshots,
    /// and downgraded floors so remote callers cannot poison the shared [`ReadCache`].
    pub async fn verified_snapshot_request(
        &self,
        highest_segment: u64,
        earliest_segment: u64,
        head_block: u64,
        head_hash: B256,
        base: u64,
        floor: Option<u64>,
    ) -> Result<ArchiveRequest<S::Session>, ArchiveError> {
        let valid_layout = highest_segment
            .checked_add(1)
            .and_then(|next| next.checked_mul(self.config.blocks_per_segment))
            .is_some();
        if !valid_layout
            || head_block != self.config.last_block(highest_segment)
            || earliest_segment > highest_segment
            || earliest_segment != self.config.earliest_segment(Some(highest_segment))
        {
            return Err(ArchiveError::InvalidConfig {
                reason: "state snapshot does not match archive segment bounds".to_string(),
            });
        }
        let mut current = self.begin().await?;
        let needs_refresh =
            current.snapshot.is_none_or(|head| head.highest_segment < highest_segment);
        if needs_refresh && current.cached_head {
            current = self.begin_fresh().await?;
        }
        let Some(head) = current.snapshot else {
            return Err(ArchiveError::InvalidConfig {
                reason: "state snapshot highest_segment exceeds empty archive".to_string(),
            });
        };
        if highest_segment > head.highest_segment {
            return Err(ArchiveError::InvalidConfig {
                reason: format!(
                    "state snapshot highest_segment {highest_segment} exceeds published archive head {}",
                    head.highest_segment
                ),
            });
        }
        if highest_segment == head.highest_segment && head_hash != head.marker.last_hash {
            return Err(ArchiveError::InvalidConfig {
                reason: "state snapshot head_hash does not match published archive head"
                    .to_string(),
            });
        }
        let earliest_block = self.config.first_block(head.earliest_segment);
        if highest_segment < head.earliest_segment {
            return Err(ArchiveError::Pruned { block: head_block, earliest: earliest_block });
        }
        if base < earliest_block {
            return Err(ArchiveError::Pruned { block: base, earliest: earliest_block });
        }
        let server_floor = current.session.observed().max(self.head_floor());
        let effective_floor = floor.max(server_floor);
        let snapshot = ArchiveSnapshot {
            highest_segment,
            marker: SegmentMarker { last_hash: head_hash, row_count: 0, digest: B256::ZERO },
            earliest_segment,
        };
        self.snapshot_request(snapshot, effective_floor)
    }

    /// Reconstructs a pinned request from a previously returned [`ArchiveSnapshot`] and optional
    /// store floor (used by stateless remote state sessions). Validates that the snapshot matches
    /// this archive's config layout and does not overflow block arithmetic.
    pub fn snapshot_request(
        &self,
        snapshot: ArchiveSnapshot,
        floor: Option<u64>,
    ) -> Result<ArchiveRequest<S::Session>, ArchiveError> {
        if snapshot.highest_segment.checked_mul(self.config.blocks_per_segment).is_none()
            || snapshot.earliest_segment > snapshot.highest_segment
            || snapshot.earliest_segment
                != self.config.earliest_segment(Some(snapshot.highest_segment))
        {
            return Err(ArchiveError::InvalidConfig {
                reason: "state snapshot does not match archive segment bounds".to_string(),
            });
        }
        Ok(ArchiveRequest {
            session: self.archive.store.fixed_session(floor),
            snapshot: Some(snapshot),
            lowest_block: AtomicU64::new(u64::MAX),
            cached_head: false,
        })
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
        let lowest = request.lowest_block.load(Ordering::Relaxed);
        if lowest != u64::MAX && self.config.retain_segments.is_some() {
            let highest = ExowareArchive::<S>::highest_marker(&request.session).await?;
            let earliest =
                self.config.first_block(self.config.earliest_segment(highest.map(|h| h.segment)));
            if lowest < earliest {
                return Err(ArchiveError::Pruned { block: lowest, earliest });
            }
        }
        if let Err(ArchiveError::Unavailable { domain, reason }) = &result {
            ArchiveMetrics::faults(domain.name()).increment(1);
            warn!(domain = domain.name(), reason = %reason, "archive answer rejected");
        }
        result
    }

    /// Highest archived block of `request`, if any segment is published.
    pub fn highest_block(&self, request: &ArchiveRequest<S::Session>) -> Option<u64> {
        request.snapshot.map(|s| self.config.last_block(s.highest_segment))
    }

    /// Sequence floor recorded on the reader's last observed [`ArchiveHead`], if any.
    pub fn head_floor(&self) -> Option<u64> {
        self.head.lock().unwrap_or_else(PoisonError::into_inner).and_then(|head| head.floor)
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
        let end = ArchiveKey::block(family, last);
        let page = ((last - first + 1) as usize).max(1);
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
    async fn decode_and_verify_header_body_receipts(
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
        let changes = self.changes_cached::<AccountChange>(request, header.number).await?;
        self.verifier.verify_deposit_nonces(header, senders, receipts, &changes)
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
        self.check_range(request, first)?;
        self.check_range(request, last)?;
        let (headers, bodies, receipts) = tokio::try_join!(
            self.block_range_in(request, Family::Header, first, last),
            self.block_range_in(request, Family::Body, first, last),
            self.block_range_in(request, Family::Receipts, first, last),
        )?;
        let mut out = Vec::with_capacity((last - first + 1) as usize);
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
                let raw = request.session.get(&ArchiveKey::block(Family::Senders, number)).await?;
                let senders_raw =
                    Self::require_block_row(&request.session, raw, Family::Senders, number).await?;
                let senders = BlockCodec::decode_senders(&senders_raw).map_err(Self::integrity)?;
                self.verifier.verify_senders(number, &body.transactions, &senders)?;
                self.verify_deposit_nonces_in(request, &header, &senders, &receipts).await?;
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
        Ok(out)
    }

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
        let bytes = CACHE_ENTRY_OVERHEAD + value.len();
        self.cache.insert(
            CacheKey::Locator(family, hash),
            CacheEntry::Locator(segment, value.clone()),
            bytes,
        );
        Ok(Some((segment, value)))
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

    /// Verifies that block `number` hashes to `hash`.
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

    /// First block `c` with `block < c ≤ H` where `key` changed, using [`Self::cache`] when its
    /// byte budget is non-zero. Cached postings covering `seg(block)..=seg(H)` avoid store
    /// calls; postings cached up to an older head scan only the newly published segments.
    pub async fn first_change_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        key: &StateKey,
        block: u64,
    ) -> Result<Option<u64>, ArchiveError> {
        let snapshot = self.check_range(request, block)?;
        let highest = snapshot.highest_segment;
        let first_segment = self.config.segment_of(block);
        let cache_key = CacheKey::Postings(*key);
        let cached = match self.cache.get(&cache_key) {
            Some(CacheEntry::Postings(known)) => Some(known),
            _ => None,
        };
        let scan_from = match &cached {
            Some(known) if known.from <= first_segment && first_segment <= known.to => {
                if let Some(change) = known.first_change_after(&self.config, block, highest) {
                    ExowareMetrics::posting_cache_hits().increment(1);
                    return Ok(Some(change));
                }
                if known.to >= highest {
                    ExowareMetrics::posting_cache_hits().increment(1);
                    return Ok(None);
                }
                known.to + 1
            }
            _ => first_segment,
        };
        let rows = request
            .session
            .range(
                &ArchiveKey::state(key, scan_from),
                &ArchiveKey::state(key, highest),
                2,
                RangeMode::Forward,
            )
            .await?;
        let family = Family::StateHistory;
        let mut postings = Vec::with_capacity(rows.len());
        for (row_key, value) in &rows {
            let segment = ArchiveKey::number(row_key)
                .filter(|s| (scan_from..=highest).contains(s))
                .filter(|_| ArchiveKey::fields(row_key) == Some(&key.fields()[..]))
                .filter(|s| postings.last().is_none_or(|(prev, _)| prev < s))
                .ok_or_else(|| {
                    ArchiveError::unavailable(family.domain(), "state range returned a foreign key")
                })?;
            let set = OffsetSet::decode(family, value).map_err(Self::integrity)?;
            if set.is_empty() || set.iter().any(|o| u64::from(o) >= self.config.blocks_per_segment)
            {
                return Err(ArchiveError::unavailable(
                    family.domain(),
                    format!("invalid posting in segment {segment}"),
                ));
            }
            postings.push((segment, set));
        }
        let to = if rows.len() < 2 { highest } else { postings[1].0 };
        let fresh = KeyPostings { from: scan_from, to, postings };
        let merged = match &cached {
            Some(old) => old.merge(fresh),
            None => fresh,
        };
        let change = merged.first_change_after(&self.config, block, highest);
        let bytes = merged.bytes();
        self.cache.insert(cache_key, CacheEntry::Postings(Arc::new(merged)), bytes);
        Ok(change)
    }

    /// Requires the node's canonical hash of block `H` to equal the highest marker's
    /// `last_hash`, proving that the node's state at `H` continues the archive's history.
    pub async fn require_node_at_highest(
        &self,
        request: &ArchiveRequest<S::Session>,
    ) -> Result<u64, ArchiveError> {
        let snapshot =
            request.snapshot.ok_or(ArchiveError::NotArchived { block: 0, highest: None })?;
        let highest = self.config.last_block(snapshot.highest_segment);
        ArchiveMetrics::node_head_checks().increment(1);
        let node_hash = self.node.canonical_hash(highest).await?;
        if node_hash != Some(snapshot.marker.last_hash) {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::Marker,
                format!(
                    "node hash of block {highest} is {node_hash:?}, marker says {}",
                    snapshot.marker.last_hash
                ),
            ));
        }
        Ok(highest)
    }

    /// The archive head, verified against the node's canonical hash once per execution.
    pub async fn node_head(
        &self,
        request: &ArchiveRequest<S::Session>,
        state: &ExecutionState,
    ) -> Result<u64, ArchiveError> {
        if let Some(highest) = state.node_head.get() {
            return Ok(*highest);
        }
        let highest = self.require_node_at_highest(request).await?;
        Ok(*state.node_head.get_or_init(|| highest))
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

    /// Unified state lookup for account and storage keys, with optional execution prefetch
    /// window and memoization.
    async fn resolve_state_in<T: ChangeRow>(
        &self,
        request: &ArchiveRequest<S::Session>,
        state: Option<&ExecutionState>,
        base: u64,
        key: T::Key,
    ) -> Result<T::Value, ArchiveError> {
        self.check_range(request, base)?;
        let Some(state) = state else {
            return self.lookup_state_in::<T>(request, None, base, base, key).await;
        };
        let window = T::window(state);
        if let Some(change) = window.find(|c| c.cmp_key(&key)) {
            return Ok(change.before());
        }
        let cell = Arc::clone(
            T::memo(state).lock().unwrap_or_else(PoisonError::into_inner).entry(key).or_default(),
        );
        cell.get_or_try_init(|| {
            self.lookup_state_in::<T>(request, Some(state), base, window.frontier, key)
        })
        .await
        .copied()
    }

    /// Resolves `key` purely from archive rows given no change occurred in `base + 1..=frontier`,
    /// without consulting [`Self::node`].
    ///
    /// Returns [`StateChangeLookup::Changed`] when `key` changed in `frontier + 1..=H`, or
    /// [`StateChangeLookup::UnchangedAt`] naming the pinned archive head `(H, marker.last_hash)`
    /// when unchanged through `H`.
    pub async fn resolve_state_change_in<T: ChangeRow>(
        &self,
        request: &ArchiveRequest<S::Session>,
        frontier: u64,
        key: T::Key,
    ) -> Result<StateChangeLookup<T::Value>, ArchiveError> {
        let state_key = T::state_key(key);
        let Some(change) = self.first_change_in(request, &state_key, frontier).await? else {
            let snapshot = request
                .snapshot
                .ok_or(ArchiveError::NotArchived { block: frontier, highest: None })?;
            return Ok(StateChangeLookup::UnchangedAt {
                head_block: self.config.last_block(snapshot.highest_segment),
                head_hash: snapshot.marker.last_hash,
            });
        };
        let changes = self.changes_cached::<T>(request, change).await?;
        let index = changes.binary_search_by(|c| c.cmp_key(&key)).map_err(|_| {
            ArchiveError::unavailable(
                T::FAMILY.domain(),
                format!(
                    "block {change} is indexed as changing {} but its changeset lacks it",
                    T::describe_key(&key)
                ),
            )
        })?;
        Ok(StateChangeLookup::Changed(changes[index].before()))
    }

    /// Resolves `address` at `base` purely from archive rows (assuming no change in
    /// `base + 1..=frontier`). Touches `base` for retention checking.
    pub async fn account_change_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        address: Address,
        base: u64,
        frontier: u64,
    ) -> Result<StateChangeLookup<Option<AccountInfo>>, ArchiveError> {
        if frontier < base {
            return Err(ArchiveError::InvalidConfig {
                reason: format!("state frontier {frontier} is below base {base}"),
            });
        }
        self.check_range(request, base)?;
        self.resolve_state_change_in::<AccountChange>(request, frontier, address).await
    }

    /// Resolves `(address, slot)` at `base` purely from archive rows (assuming no change in
    /// `base + 1..=frontier`). Touches `base` for retention checking.
    pub async fn storage_change_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        address: Address,
        slot: B256,
        base: u64,
        frontier: u64,
    ) -> Result<StateChangeLookup<U256>, ArchiveError> {
        if frontier < base {
            return Err(ArchiveError::InvalidConfig {
                reason: format!("state frontier {frontier} is below base {base}"),
            });
        }
        self.check_range(request, base)?;
        self.resolve_state_change_in::<StorageChange>(request, frontier, (address, slot)).await
    }

    /// Resolves `key` at `base` given no change occurred in `base + 1..=frontier`.
    async fn lookup_state_in<T: ChangeRow>(
        &self,
        request: &ArchiveRequest<S::Session>,
        state: Option<&ExecutionState>,
        base: u64,
        frontier: u64,
        key: T::Key,
    ) -> Result<T::Value, ArchiveError> {
        match self.resolve_state_change_in::<T>(request, frontier, key).await? {
            StateChangeLookup::Changed(value) => Ok(value),
            StateChangeLookup::UnchangedAt { .. } => {
                let highest = match state {
                    Some(state) => self.node_head(request, state).await?,
                    None => self.require_node_at_highest(request).await?,
                };
                ArchiveMetrics::node_state_reads().increment(1);
                match T::read_node(self.node.as_ref(), highest, key).await {
                    Err(ArchiveError::Local { .. }) if request.cached_head => {
                        let fresh = self.begin_fresh().await?;
                        let res =
                            Box::pin(self.lookup_state_in::<T>(&fresh, None, base, base, key))
                                .await;
                        self.conclude(&fresh, res).await
                    }
                    result => result,
                }
            }
        }
    }

    /// Account at the end of block `block`.
    pub async fn account_at_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        address: Address,
        block: u64,
    ) -> Result<Option<AccountInfo>, ArchiveError> {
        self.resolve_state_in::<AccountChange>(request, None, block, address).await
    }

    /// Storage slot at the end of block `block`.
    pub async fn storage_at_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        address: Address,
        slot: B256,
        block: u64,
    ) -> Result<U256, ArchiveError> {
        self.resolve_state_in::<StorageChange>(request, None, block, (address, slot)).await
    }

    /// Account at the end of `state.base`, using its prefetched window and per-execution memo.
    pub async fn account_at_cached(
        &self,
        request: &ArchiveRequest<S::Session>,
        state: &ExecutionState,
        address: Address,
    ) -> Result<Option<AccountInfo>, ArchiveError> {
        self.resolve_state_in::<AccountChange>(request, Some(state), state.base, address).await
    }

    /// Storage slot at the end of `state.base`, using its prefetched window and memo.
    pub async fn storage_at_cached(
        &self,
        request: &ArchiveRequest<S::Session>,
        state: &ExecutionState,
        address: Address,
        slot: B256,
    ) -> Result<U256, ArchiveError> {
        self.resolve_state_in::<StorageChange>(request, Some(state), state.base, (address, slot))
            .await
    }

    /// Code of `address` at the end of block `block`. Missing non-empty bytecode is an error.
    pub async fn code_at_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        address: Address,
        block: u64,
    ) -> Result<AlloyBytes, ArchiveError> {
        let Some(account) = self.account_at_in(request, address, block).await? else {
            return Ok(AlloyBytes::new());
        };
        if account.code_hash == KECCAK_EMPTY || account.code_hash == B256::ZERO {
            return Ok(AlloyBytes::new());
        }
        self.node.bytecode(account.code_hash).await?.ok_or_else(|| ArchiveError::Local {
            reason: format!("bytecode {} of {address} is missing", account.code_hash),
        })
    }

    /// Verified hash of block `number`'s archived header, through [`Self::cache`].
    pub async fn header_hash_cached(
        &self,
        request: &ArchiveRequest<S::Session>,
        number: u64,
    ) -> Result<B256, ArchiveError> {
        self.check_range(request, number)?;
        let key = CacheKey::HeaderHash(number);
        if let Some(CacheEntry::HeaderHash(hash)) = self.cache.get(&key) {
            return Ok(hash);
        }
        let (_, hash) = self.header_in(request, number).await?;
        Ok(hash)
    }

    /// Prefetches account and storage changesets of blocks `base + 1..=min(base + prefetch_blocks, H)`
    /// within `budget` bytes. Missing, continued, corrupt, or over-budget rows stop the window
    /// cleanly without failing execution.
    pub async fn prefetch_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        base: u64,
        budget: usize,
    ) -> ExecutionState {
        self.prefetch_capped_in(request, base, self.limits.prefetch_blocks, budget).await
    }

    /// Prefetches up to `max_blocks` blocks after `base` within `budget` bytes.
    pub async fn prefetch_capped_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        base: u64,
        max_blocks: u64,
        budget: usize,
    ) -> ExecutionState {
        let mut state = ExecutionState::unprefetched(base);
        let Some(highest) = self.highest_block(request) else { return state };
        let last = base.saturating_add(max_blocks).min(highest);
        if budget == 0 || last <= base || self.check_range(request, base).is_err() {
            return state;
        }
        let mut used = 0usize;
        let mut accounts = self.cached_window::<AccountChange>(base, last, &mut used, budget);
        let mut storage = self.cached_window::<StorageChange>(base, last, &mut used, budget);
        let remaining = budget.saturating_sub(used);
        let (account_rows, storage_rows) = tokio::join!(
            self.window_rest(request, &accounts, last, remaining),
            self.window_rest(request, &storage, last, remaining),
        );
        self.admit_rows(&mut accounts, account_rows, &mut used, budget);
        self.admit_rows(&mut storage, storage_rows, &mut used, budget);
        state.accounts = accounts;
        state.storage = storage;
        state
    }

    /// Prefetches changesets for blocks `base + 1..=min(base + max_blocks, H)` within `budget`
    /// bytes and returns their canonical encoded rows (for standalone servers sending prefetched
    /// windows to remote execution nodes).
    pub async fn prefetch_raw_window_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        base: u64,
        max_blocks: u64,
        budget: usize,
    ) -> (Vec<Bytes>, Vec<Bytes>) {
        let state = self.prefetch_capped_in(request, base, max_blocks, budget).await;
        let accounts = state
            .accounts
            .rows
            .iter()
            .map(|row| Bytes::from(BlockCodec::encode_sorted_account_changes(row)))
            .collect();
        let storage = state
            .storage
            .rows
            .iter()
            .map(|row| Bytes::from(BlockCodec::encode_sorted_storage_changes(row)))
            .collect();
        (accounts, storage)
    }

    /// Longest contiguous prefix of cached `T` rows in `base + 1..=last` fitting in `budget`.
    pub fn cached_window<T: ChangeRow>(
        &self,
        base: u64,
        last: u64,
        used: &mut usize,
        budget: usize,
    ) -> ChangesetWindow<T> {
        let mut window = ChangesetWindow::empty(base);
        for block in base + 1..=last {
            let Some(row) = self.cache.get(&T::cache_key(block)).and_then(T::from_entry) else {
                break;
            };
            let cost = T::bytes(&row);
            if used.saturating_add(cost) > budget {
                break;
            }
            *used += cost;
            window.rows.push(row);
            window.frontier = block;
        }
        window
    }

    /// Reads base `T` rows for `(window.frontier + 1)..=last` bounded by `budget` bytes.
    pub async fn window_rest<T: ChangeRow>(
        &self,
        request: &ArchiveRequest<S::Session>,
        window: &ChangesetWindow<T>,
        last: u64,
        budget: usize,
    ) -> Vec<(Bytes, Bytes)> {
        if window.frontier >= last || budget == 0 {
            return Vec::new();
        }
        let family = T::FAMILY;
        let start = ArchiveKey::block(family, window.frontier + 1);
        let end = ArchiveKey::block(family, last);
        let limit = (last - window.frontier) as usize;
        match request.session.range_within(&start, &end, limit, budget).await {
            Ok((rows, _)) => rows,
            Err(err) => {
                debug!(family = family.name(), error = %err, "changeset prefetch failed");
                Vec::new()
            }
        }
    }

    /// Extends `window` with the longest contiguous decodable prefix of `rows` within `budget`.
    pub fn admit_rows<T: ChangeRow>(
        &self,
        window: &mut ChangesetWindow<T>,
        rows: Vec<(Bytes, Bytes)>,
        used: &mut usize,
        budget: usize,
    ) {
        for (key, value) in rows {
            let expected = window.frontier + 1;
            if ArchiveKey::family(&key) != Some(T::FAMILY)
                || ArchiveKey::part(&key).is_some()
                || ArchiveKey::number(&key) != Some(expected)
                || value.len() >= VALUE_PART_LEN
            {
                break;
            }
            let Ok(row) = T::decode(&value) else { break };
            let cost = T::bytes(&row);
            if used.saturating_add(cost) > budget {
                break;
            }
            *used += cost;
            let row = Arc::new(row);
            self.cache.insert(T::cache_key(expected), T::entry(Arc::clone(&row)), cost);
            window.rows.push(row);
            window.frontier = expected;
        }
    }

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

    /// Reads raw canonical header row of block `number` without consulting [`Self::node`].
    pub async fn raw_header_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        number: u64,
    ) -> Result<Bytes, ArchiveError> {
        self.check_range(request, number)?;
        let raw = request.session.get(&ArchiveKey::block(Family::Header, number)).await?;
        Self::require_block_row(&request.session, raw, Family::Header, number).await
    }

    /// Reads raw canonical header and body rows of block `number` without consulting
    /// [`Self::node`].
    pub async fn raw_header_body_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        number: u64,
    ) -> Result<(Bytes, Bytes), ArchiveError> {
        self.check_range(request, number)?;
        let mut values = request
            .session
            .get_many(&[
                ArchiveKey::block(Family::Header, number),
                ArchiveKey::block(Family::Body, number),
            ])
            .await?
            .into_iter();
        let session = &request.session;
        tokio::try_join!(
            Self::require_block_row(session, values.next().flatten(), Family::Header, number),
            Self::require_block_row(session, values.next().flatten(), Family::Body, number),
        )
    }

    /// Reads raw canonical header, body, receipt, and sender rows of block `number` without
    /// consulting [`Self::node`], attaching `AccountChanges` for Regolith-window blocks that
    /// contain deposit receipts so remote callers can locally verify deposit nonces.
    pub async fn raw_block_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        number: u64,
    ) -> Result<RawBlockRows, ArchiveError> {
        self.check_range(request, number)?;
        let families = [Family::Header, Family::Body, Family::Receipts, Family::Senders];
        let keys: Vec<Bytes> = families.iter().map(|f| ArchiveKey::block(*f, number)).collect();
        let values = request.session.get_many(&keys).await?;
        let mut rows =
            futures::future::try_join_all(families.iter().zip(values).map(|(family, value)| {
                Self::require_block_row(&request.session, value, *family, number)
            }))
            .await?
            .into_iter();
        let raw_header = rows.next().expect("header row");
        let raw_body = rows.next().expect("body row");
        let raw_receipts = rows.next().expect("receipts row");
        let raw_senders = rows.next().expect("senders row");
        let header = BlockCodec::decode_header(&raw_header).map_err(Self::integrity)?;
        let regolith_account_changes = if self.verifier.deposit_nonce_uncovered(header.timestamp) {
            let receipts = BlockCodec::decode_receipts(&raw_receipts).map_err(Self::integrity)?;
            if receipts.iter().any(|r| matches!(r, BaseReceipt::Deposit(_))) {
                let raw =
                    request.session.get(&ArchiveKey::block(Family::AccountChanges, number)).await?;
                Some(
                    Self::require_block_row(&request.session, raw, Family::AccountChanges, number)
                        .await?,
                )
            } else {
                None
            }
        } else {
            None
        };
        Ok(RawBlockRows {
            header: raw_header,
            body: raw_body,
            receipts: raw_receipts,
            senders: raw_senders,
            regolith_account_changes,
        })
    }

    /// Reads raw canonical header, body, and receipt rows for blocks `first..=last` without
    /// consulting [`Self::node`], attaching `(senders, account_changes)` on Regolith-window blocks
    /// with deposit receipts so remote callers can verify them locally.
    ///
    /// Fetches blocks in bounded chunks and fails early with [`ArchiveError::LimitExceeded`] once
    /// accumulated encoded response bytes exceed `max_response_bytes`.
    pub async fn raw_blocks_with_receipts_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        first: u64,
        last: u64,
        max_response_bytes: usize,
    ) -> Result<Vec<RawBlockWithReceiptsRows>, ArchiveError> {
        if first > last {
            return Err(ArchiveError::LimitExceeded { reason: "from is above to".to_string() });
        }
        self.check_range(request, first)?;
        self.check_range(request, last)?;
        let total = last - first + 1;
        let mut out = Vec::with_capacity(total.min(LOG_BLOCKS_PER_READ as u64) as usize);
        let mut encoded_bytes = 5usize; // version (1) + vec len (4)
        let mut chunk_start = first;
        while chunk_start <= last {
            let chunk_end = last.min(chunk_start.saturating_add(LOG_BLOCKS_PER_READ as u64 - 1));
            let chunk_len = chunk_end - chunk_start + 1;
            let (headers, bodies, receipts) = tokio::try_join!(
                self.block_range_in(request, Family::Header, chunk_start, chunk_end),
                self.block_range_in(request, Family::Body, chunk_start, chunk_end),
                self.block_range_in(request, Family::Receipts, chunk_start, chunk_end),
            )?;
            let mut count = 0u64;
            for (number, ((header_row, body_row), receipts_row)) in
                (chunk_start..=chunk_end).zip(headers.into_iter().zip(bodies).zip(receipts))
            {
                for (family, found) in [
                    (Family::Header, header_row.0),
                    (Family::Body, body_row.0),
                    (Family::Receipts, receipts_row.0),
                ] {
                    if found != number {
                        return Err(ArchiveError::unavailable(
                            family.domain(),
                            format!("row for block {number} is missing"),
                        ));
                    }
                }
                let header = BlockCodec::decode_header(&header_row.1).map_err(Self::integrity)?;
                let regolith_proof = if self.verifier.deposit_nonce_uncovered(header.timestamp) {
                    let decoded_receipts =
                        BlockCodec::decode_receipts(&receipts_row.1).map_err(Self::integrity)?;
                    if decoded_receipts.iter().any(|r| matches!(r, BaseReceipt::Deposit(_))) {
                        let mut values = request
                            .session
                            .get_many(&[
                                ArchiveKey::block(Family::Senders, number),
                                ArchiveKey::block(Family::AccountChanges, number),
                            ])
                            .await?
                            .into_iter();
                        let session = &request.session;
                        let (senders, changes) = tokio::try_join!(
                            Self::require_block_row(
                                session,
                                values.next().flatten(),
                                Family::Senders,
                                number
                            ),
                            Self::require_block_row(
                                session,
                                values.next().flatten(),
                                Family::AccountChanges,
                                number
                            ),
                        )?;
                        Some((senders, changes))
                    } else {
                        None
                    }
                } else {
                    None
                };
                // Wire size: number (8) + 3 length-prefixed blobs (12) + regolith flag (1) +
                // optional 2 length-prefixed blobs (8).
                let regolith_len =
                    regolith_proof.as_ref().map_or(0, |(s, c)| 8 + s.len() + c.len());
                let item_bytes = 21usize
                    .saturating_add(header_row.1.len())
                    .saturating_add(body_row.1.len())
                    .saturating_add(receipts_row.1.len())
                    .saturating_add(regolith_len);
                encoded_bytes = encoded_bytes.saturating_add(item_bytes);
                if encoded_bytes > max_response_bytes {
                    return Err(ArchiveError::LimitExceeded {
                        reason: format!(
                            "blocks-with-receipts response exceeds {max_response_bytes}-byte limit"
                        ),
                    });
                }
                out.push(RawBlockWithReceiptsRows {
                    number,
                    header: header_row.1,
                    body: body_row.1,
                    receipts: receipts_row.1,
                    regolith_proof,
                });
                count += 1;
            }
            if count != chunk_len {
                let missing = chunk_start + count;
                return Err(ArchiveError::unavailable(
                    ArchiveDomain::Header,
                    format!("rows for block {missing} are missing"),
                ));
            }
            let Some(next) = chunk_end.checked_add(1) else { break };
            chunk_start = next;
        }
        Ok(out)
    }

    /// Reads raw canonical rows for log queries without consulting [`Self::node`].
    ///
    /// For wildcard filters, returns every block in `filter.from..=filter.to` (header-only when
    /// `logs_bloom == 0`, full `(header, body, receipts)` otherwise) up to `max_wildcard_blocks`,
    /// so remote callers verify every header's bloom locally. For indexed filters, resolves
    /// postings locally and returns only blocks with at least one matching log. Fails early with
    /// [`ArchiveError::LimitExceeded`] once accumulated response bytes exceed `max_response_bytes`.
    pub async fn raw_logs_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        filter: &LogFilter,
        max_logs: Option<usize>,
        max_wildcard_blocks: u64,
        max_response_bytes: usize,
    ) -> Result<Vec<RawLogBlockRows>, ArchiveError> {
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
        if filter.is_wildcard() {
            return self
                .raw_wildcard_logs_in(
                    request,
                    filter,
                    max_logs,
                    max_wildcard_blocks,
                    max_response_bytes,
                )
                .await;
        }
        let candidates = self.posting_candidates(request, filter).await?;
        if candidates.len() > self.limits.max_log_candidates {
            return Err(ArchiveError::LimitExceeded {
                reason: format!(
                    "{} candidate blocks, limit {}",
                    candidates.len(),
                    self.limits.max_log_candidates
                ),
            });
        }
        let reads: Vec<_> = candidates
            .chunks(LOG_BLOCKS_PER_READ)
            .map(|chunk| self.raw_indexed_log_chunk(request, filter, chunk))
            .collect();
        let mut chunks = futures::stream::iter(reads).buffered(LOG_CHUNKS_IN_FLIGHT);
        let mut out = Vec::new();
        let mut matched = 0usize;
        let mut encoded_bytes = 5usize; // version (1) + vec len (4)
        while let Some(chunk) = chunks.next().await {
            for (block, count) in chunk? {
                matched = matched.saturating_add(count);
                if let Some(max) = max_logs
                    && matched > max
                {
                    return Err(ArchiveError::TooManyLogs { max, crossing: block.number });
                }
                let item_bytes = 13usize
                    .saturating_add(block.header.len())
                    .saturating_add(block.body.as_ref().map_or(0, |b| 4 + b.len()))
                    .saturating_add(block.receipts.as_ref().map_or(0, |r| 4 + r.len()));
                encoded_bytes = encoded_bytes.saturating_add(item_bytes);
                if encoded_bytes > max_response_bytes {
                    return Err(ArchiveError::LimitExceeded {
                        reason: format!("logs response exceeds {max_response_bytes}-byte limit"),
                    });
                }
                out.push(block);
            }
        }
        Ok(out)
    }

    /// Reads raw rows for a wildcard log query over `filter.from..=filter.to`.
    async fn raw_wildcard_logs_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        filter: &LogFilter,
        max_logs: Option<usize>,
        max_wildcard_blocks: u64,
        max_response_bytes: usize,
    ) -> Result<Vec<RawLogBlockRows>, ArchiveError> {
        let total_span = filter.to.saturating_sub(filter.from).saturating_add(1);
        if total_span > max_wildcard_blocks {
            return Err(ArchiveError::LimitExceeded {
                reason: format!("{total_span} wildcard log blocks, limit {max_wildcard_blocks}"),
            });
        }
        let mut out = Vec::new();
        let mut non_empty_candidates = 0usize;
        let mut matched = 0usize;
        let mut encoded_bytes = 5usize; // version (1) + vec len (4)
        let mut start = filter.from;
        while start <= filter.to {
            let end = filter.to.min(start.saturating_add(HEADER_PAGE - 1));
            let span = end - start + 1;
            let header_rows = self.block_range_in(request, Family::Header, start, end).await?;
            if header_rows.len() as u64 != span {
                return Err(ArchiveError::unavailable(
                    ArchiveDomain::Header,
                    format!("{} of {span} headers present", header_rows.len()),
                ));
            }
            let mut page_headers = Vec::with_capacity(header_rows.len());
            let mut non_empty_blocks = Vec::new();
            for (expected, (number, raw_header)) in (start..=end).zip(header_rows) {
                if number != expected {
                    return Err(ArchiveError::unavailable(
                        ArchiveDomain::Header,
                        format!("row for block {expected} is missing"),
                    ));
                }
                let header = BlockCodec::decode_header(&raw_header).map_err(Self::integrity)?;
                if header.number != number {
                    return Err(ArchiveError::unavailable(
                        ArchiveDomain::Header,
                        format!("row for block {number} holds header {}", header.number),
                    ));
                }
                encoded_bytes = encoded_bytes.saturating_add(13 + raw_header.len());
                if encoded_bytes > max_response_bytes {
                    return Err(ArchiveError::LimitExceeded {
                        reason: format!("logs response exceeds {max_response_bytes}-byte limit"),
                    });
                }
                let has_logs = header.logs_bloom != Bloom::ZERO;
                if has_logs {
                    non_empty_candidates += 1;
                    if non_empty_candidates > self.limits.max_log_candidates {
                        return Err(ArchiveError::LimitExceeded {
                            reason: format!(
                                "more than {} candidate blocks",
                                self.limits.max_log_candidates
                            ),
                        });
                    }
                    non_empty_blocks.push(number);
                }
                page_headers.push((number, raw_header, has_logs));
            }
            let body_reads: Vec<_> = non_empty_blocks
                .chunks(LOG_BLOCKS_PER_READ)
                .map(|chunk| self.raw_body_receipts_chunk(request, chunk))
                .collect();
            let mut fetched = HashMap::with_capacity(non_empty_blocks.len());
            let mut body_stream = futures::stream::iter(body_reads).buffered(LOG_CHUNKS_IN_FLIGHT);
            while let Some(chunk) = body_stream.next().await {
                for (number, body, receipts) in chunk? {
                    encoded_bytes = encoded_bytes
                        .saturating_add(8)
                        .saturating_add(body.len())
                        .saturating_add(receipts.len());
                    if encoded_bytes > max_response_bytes {
                        return Err(ArchiveError::LimitExceeded {
                            reason: format!(
                                "logs response exceeds {max_response_bytes}-byte limit"
                            ),
                        });
                    }
                    fetched.insert(number, (body, receipts));
                }
            }
            for (number, raw_header, has_logs) in page_headers {
                if !has_logs {
                    out.push(RawLogBlockRows {
                        number,
                        header: raw_header,
                        body: None,
                        receipts: None,
                    });
                    continue;
                }
                let (raw_body, raw_receipts) = fetched.remove(&number).ok_or_else(|| {
                    ArchiveError::unavailable(
                        ArchiveDomain::Receipts,
                        format!("row for block {number} is missing"),
                    )
                })?;
                let receipts =
                    BlockCodec::decode_receipts(&raw_receipts).map_err(Self::integrity)?;
                let count: usize = receipts.iter().map(|r| r.as_receipt().logs.len()).sum();
                matched = matched.saturating_add(count);
                if let Some(max) = max_logs
                    && matched > max
                {
                    return Err(ArchiveError::TooManyLogs { max, crossing: number });
                }
                out.push(RawLogBlockRows {
                    number,
                    header: raw_header,
                    body: Some(raw_body),
                    receipts: Some(raw_receipts),
                });
            }
            let Some(next) = end.checked_add(1) else { break };
            start = next;
        }
        Ok(out)
    }

    /// Reads raw `(body, receipts)` rows for `chunk` in one `get_many`.
    async fn raw_body_receipts_chunk(
        &self,
        request: &ArchiveRequest<S::Session>,
        chunk: &[u64],
    ) -> Result<Vec<(u64, Bytes, Bytes)>, ArchiveError> {
        let families = [Family::Body, Family::Receipts];
        let keys: Vec<Bytes> = chunk
            .iter()
            .flat_map(|n| families.iter().map(move |f| ArchiveKey::block(*f, *n)))
            .collect();
        let values = request.session.get_many(&keys).await?;
        let session = &request.session;
        let mut out = Vec::with_capacity(chunk.len());
        for (number, rows) in chunk.iter().zip(values.chunks_exact(families.len())) {
            let number = *number;
            let (raw_body, raw_receipts) = tokio::try_join!(
                Self::require_block_row(session, rows[0].clone(), Family::Body, number),
                Self::require_block_row(session, rows[1].clone(), Family::Receipts, number),
            )?;
            out.push((number, raw_body, raw_receipts));
        }
        Ok(out)
    }

    /// Reads raw `(header, body, receipts)` rows for indexed log candidates `chunk`, keeping only
    /// blocks with at least one matching log.
    async fn raw_indexed_log_chunk(
        &self,
        request: &ArchiveRequest<S::Session>,
        filter: &LogFilter,
        chunk: &[u64],
    ) -> Result<Vec<(RawLogBlockRows, usize)>, ArchiveError> {
        let families = [Family::Header, Family::Body, Family::Receipts];
        let keys: Vec<Bytes> = chunk
            .iter()
            .flat_map(|n| families.iter().map(move |f| ArchiveKey::block(*f, *n)))
            .collect();
        let values = request.session.get_many(&keys).await?;
        let session = &request.session;
        let mut out = Vec::new();
        for (number, rows) in chunk.iter().zip(values.chunks_exact(families.len())) {
            let number = *number;
            let (raw_header, raw_body, raw_receipts) = tokio::try_join!(
                Self::require_block_row(session, rows[0].clone(), Family::Header, number),
                Self::require_block_row(session, rows[1].clone(), Family::Body, number),
                Self::require_block_row(session, rows[2].clone(), Family::Receipts, number),
            )?;
            let receipts = BlockCodec::decode_receipts(&raw_receipts).map_err(Self::integrity)?;
            let count = receipts
                .iter()
                .flat_map(|r| &r.as_receipt().logs)
                .filter(|log| filter.matches(log))
                .count();
            if count > 0 {
                out.push((
                    RawLogBlockRows {
                        number,
                        header: raw_header,
                        body: Some(raw_body),
                        receipts: Some(raw_receipts),
                    },
                    count,
                ));
            }
        }
        Ok(out)
    }

    /// Runs `op` inside a `begin` + `conclude` lifecycle, retrying once from a fresh head if a
    /// cached-head request hits [`ArchiveError::NotArchived`].
    async fn with_request<T>(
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

    /// Account at the end of block `block`, in its own request.
    pub async fn account_at(
        &self,
        address: Address,
        block: u64,
    ) -> Result<Option<AccountInfo>, ArchiveError> {
        self.with_request(async |request| self.account_at_in(request, address, block).await).await
    }

    /// Storage slot at the end of block `block`, in its own request.
    pub async fn storage_at(
        &self,
        address: Address,
        slot: B256,
        block: u64,
    ) -> Result<U256, ArchiveError> {
        self.with_request(async |request| self.storage_at_in(request, address, slot, block).await)
            .await
    }

    /// Code at the end of block `block`, in its own request.
    pub async fn code_at(&self, address: Address, block: u64) -> Result<AlloyBytes, ArchiveError> {
        self.with_request(async |request| self.code_at_in(request, address, block).await).await
    }

    /// Logs matching `filter`, in their own request.
    pub async fn logs(&self, filter: &LogFilter) -> Result<Vec<ArchivedLog>, ArchiveError> {
        self.with_request(async |request| self.logs_in(request, filter, None).await).await
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::Future,
        sync::atomic::{AtomicBool, AtomicUsize},
    };

    use alloy_consensus::Transaction;
    use async_trait::async_trait;
    use base_common_consensus::DepositReceiptExt;
    use exoware_sdk::prune_policy::PrunePolicy;
    use tokio::sync::Notify;

    use super::*;
    use crate::{
        AuditFinding, ExowareStore, SegmentAuditor,
        test_utils::{
            CONTRACT_CODE, ChainFixture, FaultyStore, FixtureNode, SPARSE_BLOCKS, SPARSE_SLOT,
            TEST_N, TEST_TIMEOUT, TestSimulator, fixture_config, publish_through, reader,
            reader_with,
        },
    };

    async fn bounded<F: Future>(fut: F) -> F::Output {
        tokio::time::timeout(TEST_TIMEOUT, fut).await.expect("test timed out")
    }

    async fn published(
        sim: &TestSimulator,
        namespace: &str,
    ) -> (Arc<ChainFixture>, ExowareArchive<ExowareStore>) {
        let fixture = Arc::new(ChainFixture::standard());
        let config = fixture_config(&fixture, TEST_N, 0, None);
        let archive = sim.archive(namespace, &config).await;
        publish_through(&archive, &fixture, config, 3).await;
        (fixture, archive)
    }

    fn every_key(fixture: &ChainFixture) -> (Vec<Address>, Vec<(Address, B256)>) {
        let final_state = fixture.states.last().expect("non-empty fixture");
        let mut accounts: Vec<Address> = final_state.accounts.keys().copied().collect();
        accounts.push(Address::repeat_byte(0xfe));
        let mut slots: Vec<(Address, B256)> = final_state.storage.keys().copied().collect();
        slots.push((Address::repeat_byte(0xfe), SPARSE_SLOT));
        (accounts, slots)
    }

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

            // 3. Regolith deposit-nonce corruption passes receipt root but is rejected on read.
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
            assert!(matches!(
                r.block(1).await,
                Err(ArchiveError::Unavailable { domain: ArchiveDomain::Receipts, .. })
            ));
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn state_reads_prefetch_and_cache_coherence() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t-state/").await;
            let faulty = Arc::new(FaultyStore::new(Arc::clone(&archive.store), vec![]));
            let cached_reader = reader(
                ExowareArchive::new(Arc::clone(&faulty)),
                FixtureNode::new(Arc::clone(&fixture)),
            )
            .await;
            let uncached_reader = reader_with(
                archive.clone(),
                FixtureNode::new(Arc::clone(&fixture)),
                ReaderLimits { cache_bytes: 0, head_ttl: Duration::ZERO, ..Default::default() },
            )
            .await;

            // Every account, storage slot, and bytecode at representative historical blocks
            // (segment start, mid-segment, boundary before H, and H) matches the fixture oracle.
            let (accounts, slots) = every_key(&fixture);
            for base in [0u64, 7, 8, 12, 22, 30, 31] {
                let req = cached_reader.begin().await.unwrap();
                let ureq = uncached_reader.begin().await.unwrap();
                let state = cached_reader.prefetch_in(&req, base, DEFAULT_PREFETCH_BYTES).await;
                let expected_state = &fixture.states[base as usize];
                for &addr in &accounts {
                    let via_cached =
                        cached_reader.account_at_cached(&req, &state, addr).await.unwrap();
                    let via_uncached =
                        uncached_reader.account_at_in(&ureq, addr, base).await.unwrap();
                    assert_eq!(via_cached, expected_state.accounts.get(&addr).copied());
                    assert_eq!(via_cached, via_uncached);
                }
                for &(addr, slot) in &slots {
                    let via_cached =
                        cached_reader.storage_at_cached(&req, &state, addr, slot).await.unwrap();
                    let via_uncached =
                        uncached_reader.storage_at_in(&ureq, addr, slot, base).await.unwrap();
                    let expected =
                        expected_state.storage.get(&(addr, slot)).copied().unwrap_or(U256::ZERO);
                    assert_eq!(via_cached, expected);
                    assert_eq!(via_cached, via_uncached);
                }
                cached_reader.conclude(&req, Ok(())).await.unwrap();
                uncached_reader.conclude(&ureq, Ok(())).await.unwrap();
            }

            // Contract bytecode reads back from node; EOA returns empty.
            assert_eq!(
                cached_reader.code_at(fixture.contracts[1], 10).await.unwrap().as_ref(),
                &CONTRACT_CODE
            );
            assert!(
                cached_reader.code_at(Address::repeat_byte(0xfe), 10).await.unwrap().is_empty()
            );

            // Repeated execution over the same base hits cache: only the marker range runs.
            let req1 = cached_reader.begin().await.unwrap();
            let state1 = cached_reader.prefetch_in(&req1, 5, DEFAULT_PREFETCH_BYTES).await;
            let _ = cached_reader
                .account_at_cached(&req1, &state1, fixture.contracts[1])
                .await
                .unwrap();
            let _ = cached_reader
                .storage_at_cached(&req1, &state1, fixture.contracts[1], SPARSE_SLOT)
                .await
                .unwrap();
            cached_reader.conclude(&req1, Ok(())).await.unwrap();

            faulty.take_gets();
            faulty.take_ranges();
            let req2 = cached_reader.begin().await.unwrap();
            let state2 = cached_reader.prefetch_in(&req2, 5, DEFAULT_PREFETCH_BYTES).await;
            let _ = cached_reader
                .account_at_cached(&req2, &state2, fixture.contracts[1])
                .await
                .unwrap();
            let _ = cached_reader
                .storage_at_cached(&req2, &state2, fixture.contracts[1], SPARSE_SLOT)
                .await
                .unwrap();
            cached_reader.conclude(&req2, Ok(())).await.unwrap();
            assert!(faulty.take_gets().is_empty(), "repeated execution makes zero get calls");
            assert_eq!(faulty.take_ranges().len(), 1, "only highest_marker range runs");

            // Publishing segment 4 extends cached postings by reading only segment 4, then zero.
            let config = fixture_config(&fixture, TEST_N, 0, None);
            publish_through(&archive, &fixture, config, 4).await;
            faulty.take_ranges();
            let req3 = cached_reader.begin().await.unwrap();
            let change = cached_reader
                .first_change_in(&req3, &StateKey::storage(fixture.contracts[1], SPARSE_SLOT), 31)
                .await
                .unwrap();
            assert_eq!(change, Some(SPARSE_BLOCKS[3]));
            let ranges = faulty.take_ranges();
            assert_eq!(ranges.len(), 2, "highest_marker + incremental segment-4 scan");
            assert_eq!(ArchiveKey::number(&ranges[1].0), Some(4));

            // A lagging snapshot head (segment 2) ignores cached postings from segment 4.
            let marker2 = ExowareArchive::<ExowareStore>::marker(&archive.store.session(), 2)
                .await
                .unwrap()
                .unwrap();
            let lagging_req = cached_reader.request_at(
                faulty.session(),
                ArchiveHead {
                    read_at: Instant::now(),
                    highest: Some(HighestMarker { segment: 2, marker: marker2 }),
                    floor: None,
                },
                false,
            );
            assert_eq!(
                cached_reader
                    .storage_at_in(&lagging_req, fixture.contracts[1], SPARSE_SLOT, 12)
                    .await
                    .unwrap(),
                fixture.states[12]
                    .storage
                    .get(&(fixture.contracts[1], SPARSE_SLOT))
                    .copied()
                    .unwrap_or(U256::ZERO)
            );

            // Corrupt prefetched changeset truncates the window without failing unrelated keys.
            let archive_bad = sim.archive("t-bad-prefetch/", &config).await;
            publish_through(&archive_bad, &fixture, config, 1).await;
            archive_bad
                .store
                .put(&[(
                    ArchiveKey::block(Family::AccountChanges, 3),
                    Bytes::from_static(&[0xff, 0xff]),
                )])
                .await
                .unwrap();
            let r_bad = reader(archive_bad, FixtureNode::new(Arc::clone(&fixture))).await;
            let req = r_bad.begin().await.unwrap();
            let state = r_bad.prefetch_in(&req, 1, DEFAULT_PREFETCH_BYTES).await;
            assert_eq!(state.accounts.frontier, 2, "corrupt block 3 ends window at 2");
            // Unrelated key that changes at block 8 (not block 3) still succeeds via fallback.
            assert_eq!(
                r_bad
                    .storage_at_cached(&req, &state, fixture.contracts[1], SPARSE_SLOT)
                    .await
                    .unwrap(),
                fixture.states[1]
                    .storage
                    .get(&(fixture.contracts[1], SPARSE_SLOT))
                    .copied()
                    .unwrap_or(U256::ZERO)
            );
        })
        .await;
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

            // blocks_with_receipts_in spans a segment boundary in 3 range reads.
            faulty.take_ranges();
            let span = r.blocks_with_receipts_in(&req, 6, 10).await.unwrap();
            assert_eq!(span.len(), 5);
            assert_eq!(faulty.take_ranges().len(), 3, "one range per family");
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

    /// Pure store-only state resolution works without a local reth `NodeState`, returning
    /// `Changed(before_value)` for keys modified in `(base, H]` and `UnchangedAt { head_block,
    /// head_hash }` for keys unchanged through `H`.
    #[tokio::test(flavor = "multi_thread")]
    async fn store_only_state_resolver_works_without_node_state() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture_config(&fixture, TEST_N, 0, None);
            let archive = sim.archive("standalone-state/", &config).await;
            publish_through(&archive, &fixture, config, 4).await;

            let standalone = ArchiveReader::open(
                archive,
                fixture.verifier(),
                Arc::new(NoNodeState),
                fixture.chain_spec.chain.id(),
                fixture.blocks[0].hash(),
                ReaderLimits { head_ttl: Duration::ZERO, ..Default::default() },
            )
            .await
            .expect("standalone reader opens without a node");
            let req = standalone.begin().await.expect("begin");
            let head_block = config.last_block(4);
            let head_hash = fixture.blocks[head_block as usize].hash();

            // `depositor` changes in every block, so block 5 resolves purely from Exoware rows.
            let changed = standalone
                .account_change_in(&req, fixture.depositor, 5, 5)
                .await
                .expect("changed account");
            assert_eq!(
                changed,
                StateChangeLookup::Changed(
                    fixture.states[5].accounts.get(&fixture.depositor).copied()
                )
            );

            // `contracts[1]`'s `SPARSE_SLOT` changes only at `SPARSE_BLOCKS` ([8, 12, 31, 32]);
            // past its last change it is unchanged through archive head `H`, returning
            // `UnchangedAt` with `H`'s canonical hash.
            let after_last_sparse = *SPARSE_BLOCKS.last().expect("sparse blocks");
            let unchanged_slot = standalone
                .storage_change_in(
                    &req,
                    fixture.contracts[1],
                    SPARSE_SLOT,
                    after_last_sparse,
                    after_last_sparse,
                )
                .await
                .expect("unchanged slot");
            assert_eq!(unchanged_slot, StateChangeLookup::UnchangedAt { head_block, head_hash });

            // Between sparse changes (at block 10, before change at 12), storage resolves purely
            // from Exoware rows without NodeState to the non-zero value written at block 8.
            let changed_slot = standalone
                .storage_change_in(&req, fixture.contracts[1], SPARSE_SLOT, 10, 10)
                .await
                .expect("changed slot");
            assert_eq!(changed_slot, StateChangeLookup::Changed(U256::from(8)));
            assert_eq!(
                changed_slot,
                StateChangeLookup::Changed(
                    fixture.states[10]
                        .storage
                        .get(&(fixture.contracts[1], SPARSE_SLOT))
                        .copied()
                        .unwrap_or_default()
                )
            );

            // An untouched address never appears in any changeset and resolves as `UnchangedAt`.
            let untouched = standalone
                .account_change_in(&req, Address::repeat_byte(0xFE), 5, 5)
                .await
                .expect("untouched account");
            assert_eq!(untouched, StateChangeLookup::UnchangedAt { head_block, head_hash });

            // Raw block in the Regolith window includes account changes for local nonce checks;
            // post-Canyon block omits them.
            let regolith_raw = standalone.raw_block_in(&req, 5).await.expect("regolith raw block");
            assert!(regolith_raw.regolith_account_changes.is_some());
            let canyon_raw = standalone.raw_block_in(&req, 20).await.expect("canyon raw block");
            assert!(canyon_raw.regolith_account_changes.is_none());

            // Frontier below base is rejected.
            assert!(matches!(
                standalone.account_change_in(&req, fixture.depositor, 5, 4).await,
                Err(ArchiveError::InvalidConfig { .. })
            ));
        })
        .await
        .expect("test timed out");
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
