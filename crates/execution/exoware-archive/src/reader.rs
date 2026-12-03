//! Verified reads from the archive.
//!
//! Every request opens one monotonic store session and first reads the highest marker in
//! it, so later reads see every row sequenced before that marker. After the request's reads,
//! the marker is read again in the same session; if a prune moved the retention window past
//! a block the request touched, the request fails with [`ArchiveError::Pruned`] instead of
//! returning a partial answer.
//!
//! Block, hash and receipt answers are verified per request. State and log answers detect
//! false positives only; their completeness relies on a non-corrupt store, checked on demand
//! by [`crate::SegmentAuditor`].

use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use alloy_consensus::{Header, constants::KECCAK_EMPTY};
use alloy_primitives::{Address, B256, Bloom, Bytes as AlloyBytes, Log, U256};
use base_common_consensus::{BaseReceipt, BaseTimeUpdateTx, BaseTxEnvelope};
use bytes::Bytes;
use exoware_sdk::RangeMode;
use roaring::RoaringBitmap;
use tracing::{debug, error, warn};

use crate::{
    AccountChange, AccountInfo, ArchiveConfig, ArchiveError, ArchiveKey, ArchiveMetrics,
    ArchiveStore, BlockBody, BlockCodec, BlockVerifier, ExowareArchive, Family, NodeState,
    OffsetSet, PartAssembly, SegmentMarker, StateKey, StorageChange, StoreSession, ValueParts,
};

/// Default maximum address plus topic alternatives in one log query.
pub const DEFAULT_MAX_LOG_ALTERNATIVES: usize = 100;

/// Default maximum candidate blocks in one log query.
pub const DEFAULT_MAX_LOG_CANDIDATES: usize = 10_000;

/// Headers read per range page of a wildcard log scan.
pub const HEADER_PAGE: u64 = 1_024;

/// Blocks after the base block whose changesets one execution prefetches (see
/// [`ExecutionState`]).
pub const PREFETCH_BLOCKS: u64 = 8;

/// Default byte budget of one execution's prefetched changesets, and separately of its
/// changeset row cache (see [`ExecutionState`]).
pub const DEFAULT_PREFETCH_BYTES: usize = 4 * 1024 * 1024;

/// Candidate blocks whose header, body and receipts a log query reads per `get_many`. Each
/// chunk is decoded, verified and filtered, then dropped, so a query holds at most this many
/// blocks of rows at once whatever its candidate count, and a `max_logs` cap stops reading
/// after the chunk that crossed it.
pub const LOG_BLOCKS_PER_READ: usize = 32;

/// Reader limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReaderLimits {
    /// Maximum address plus topic alternatives in one log query.
    pub max_log_alternatives: usize,
    /// Maximum candidate blocks in one log query.
    pub max_log_candidates: usize,
}

impl Default for ReaderLimits {
    fn default() -> Self {
        Self {
            max_log_alternatives: DEFAULT_MAX_LOG_ALTERNATIVES,
            max_log_candidates: DEFAULT_MAX_LOG_CANDIDATES,
        }
    }
}

/// The archive's extent as resolved at the start of a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveSnapshot {
    /// Highest published segment.
    pub highest_segment: u64,
    /// Its marker.
    pub marker: SegmentMarker,
    /// Earliest served segment.
    pub earliest_segment: u64,
}

/// One read request: a monotonic session, the snapshot resolved in it, and the lowest block
/// the request touched.
#[derive(Debug)]
pub struct ArchiveRequest<Sess> {
    /// Store session shared by every read of the request.
    pub session: Sess,
    /// Archive extent, `None` when no segment is published.
    pub snapshot: Option<ArchiveSnapshot>,
    /// Lowest block read, `u64::MAX` before any read.
    pub lowest_block: AtomicU64,
    /// Header hashes of segments verified by linkage in this request.
    pub segment_hashes: Mutex<HashMap<u64, Arc<Vec<B256>>>>,
}

impl<Sess> ArchiveRequest<Sess> {
    /// Records that the request read block `number`.
    pub fn touch(&self, number: u64) {
        self.lowest_block.fetch_min(number, Ordering::Relaxed);
    }
}

/// One family's changesets of blocks `base + 1..=frontier`, prefetched for an execution over
/// the state at the end of `base`: each key they change, with its before-value in the
/// earliest of those blocks that changes it. That block is the key's first change after
/// `base`, so its before-value is the key's value at the end of `base`. A key absent from the
/// map did not change in `base + 1..=frontier`, so its first change after `base` is its first
/// change after `frontier`.
#[derive(Debug, Clone)]
pub struct ChangesetWindow<K, V> {
    /// Last block of the contiguous, fully decoded prefix; `base` when none was admitted.
    pub frontier: u64,
    /// Before-value of each changed key in its earliest block of the window.
    pub values: HashMap<K, V>,
}

impl<K: std::hash::Hash + Eq, V> ChangesetWindow<K, V> {
    /// A window that proves nothing past `base`.
    pub fn empty(base: u64) -> Self {
        Self { frontier: base, values: HashMap::new() }
    }

    /// Builds the window from the decoded rows of blocks `base + 1..=frontier`, in block order:
    /// the earliest row holding a key gives its value; later rows never overwrite it.
    pub fn from_rows(base: u64, rows: Vec<Vec<(K, V)>>) -> Self {
        let entries = rows.iter().map(Vec::len).sum();
        let mut values = HashMap::with_capacity(entries);
        let frontier = base + rows.len() as u64;
        for row in rows {
            for (key, value) in row {
                values.entry(key).or_insert(value);
            }
        }
        Self { frontier, values }
    }

    /// Estimated resident bytes of a map of `entries` entries of this window, including the
    /// table's spare capacity and its control bytes.
    pub const fn map_bytes(entries: usize) -> usize {
        let buckets = if entries == 0 {
            0
        } else if entries < 4 {
            4
        } else if entries < 8 {
            8
        } else {
            (entries.saturating_mul(8) / 7).next_power_of_two()
        };
        buckets.saturating_mul(size_of::<(K, V)>() + 1)
    }
}

/// Decoded changeset rows an execution read, by family and block, within a byte budget.
/// Only fully assembled rows below [`crate::VALUE_PART_LEN`] are admitted.
#[derive(Debug, Default)]
pub struct RowCache {
    /// Account changeset rows by block.
    pub accounts: HashMap<u64, Arc<Vec<AccountChange>>>,
    /// Storage changeset rows by block.
    pub storage: HashMap<u64, Arc<Vec<StorageChange>>>,
    /// Estimated resident bytes of the admitted rows.
    pub bytes: usize,
}

impl RowCache {
    /// Estimated resident bytes of a decoded row of `capacity` entries of `T`, plus its map
    /// entry.
    pub const fn row_bytes<T>(capacity: usize) -> usize {
        capacity
            .saturating_mul(size_of::<T>())
            .saturating_add(size_of::<Vec<T>>() + size_of::<(u64, Arc<Vec<T>>)>() * 2)
    }

    /// Admits `row` of block `block` into `rows` when it fits in `budget`; returns whether it
    /// was admitted.
    pub fn admit<T>(
        rows: &mut HashMap<u64, Arc<Vec<T>>>,
        bytes: &mut usize,
        budget: usize,
        block: u64,
        row: &Arc<Vec<T>>,
    ) -> bool {
        let cost = Self::row_bytes::<T>(row.capacity());
        if bytes.saturating_add(cost) > budget {
            return false;
        }
        *bytes += cost;
        rows.insert(block, Arc::clone(row));
        true
    }
}

/// Request-local state of one execution over the state at the end of `base`: the
/// changesets of the blocks right after `base`, prefetched once, the changeset rows its
/// later reads decode, and the node's verified archive head. Built by
/// [`ArchiveReader::prefetch_in`]; read through [`ArchiveReader::account_at_cached`] and
/// [`ArchiveReader::storage_at_cached`], which answer exactly what
/// [`ArchiveReader::account_at_in`] and [`ArchiveReader::storage_at_in`] answer.
#[derive(Debug)]
pub struct ExecutionState {
    /// Block whose post-state the execution reads.
    pub base: u64,
    /// Byte budget of the prefetched windows, and separately of the row cache.
    pub budget: usize,
    /// Prefetched account changes.
    pub accounts: ChangesetWindow<Address, Option<AccountInfo>>,
    /// Prefetched storage changes.
    pub storage: ChangesetWindow<(Address, B256), U256>,
    /// Changeset rows read past the windows.
    pub rows: Mutex<RowCache>,
    /// The archive head once the node's hash at it matched the marker.
    pub node_head: std::sync::OnceLock<u64>,
}

impl ExecutionState {
    /// State with no prefetched window: every read takes the point path.
    pub fn unprefetched(base: u64, budget: usize) -> Self {
        Self {
            base,
            budget,
            accounts: ChangesetWindow::empty(base),
            storage: ChangesetWindow::empty(base),
            rows: Mutex::default(),
            node_head: std::sync::OnceLock::new(),
        }
    }

    /// Estimated resident bytes of both windows.
    pub fn window_bytes(&self) -> usize {
        let accounts = self.accounts.values.capacity();
        let storage = self.storage.values.capacity();
        let account_entry = size_of::<(Address, Option<AccountInfo>)>() + 1;
        let storage_entry = size_of::<((Address, B256), U256)>() + 1;
        accounts.saturating_mul(account_entry).saturating_add(storage.saturating_mul(storage_entry))
    }
}

/// A verified block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivedBlock {
    /// Block hash.
    pub hash: B256,
    /// Header.
    pub header: Header,
    /// Body.
    pub body: BlockBody,
    /// Receipts.
    pub receipts: Vec<BaseReceipt>,
    /// Senders.
    pub senders: Vec<Address>,
}

/// A verified transaction and its position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivedTransaction {
    /// Block number.
    pub block_number: u64,
    /// Block hash.
    pub block_hash: B256,
    /// Index in the block.
    pub index: u32,
    /// Header of the block.
    pub header: Header,
    /// Transaction.
    pub transaction: BaseTxEnvelope,
}

/// A log query over `[from, to]`. An empty address list or topic position is a wildcard.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogFilter {
    /// First block.
    pub from: u64,
    /// Last block.
    pub to: u64,
    /// Addresses, any of which matches.
    pub addresses: Vec<Address>,
    /// Topic alternatives per position.
    pub topics: [Vec<B256>; 4],
}

impl LogFilter {
    /// Whether `log` matches the filter exactly.
    pub fn matches(&self, log: &Log) -> bool {
        if !self.addresses.is_empty() && !self.addresses.contains(&log.address) {
            return false;
        }
        self.topics.iter().enumerate().all(|(position, alternatives)| {
            alternatives.is_empty()
                || log.topics().get(position).is_some_and(|topic| alternatives.contains(topic))
        })
    }

    /// Whether the filter has no address or topic constraint.
    pub fn is_wildcard(&self) -> bool {
        self.addresses.is_empty() && self.topics.iter().all(Vec::is_empty)
    }

    /// Address plus topic alternatives.
    pub fn alternatives(&self) -> usize {
        self.addresses.len() + self.topics.iter().map(Vec::len).sum::<usize>()
    }
}

/// A matching log with its position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivedLog {
    /// Block number.
    pub block_number: u64,
    /// Block hash.
    pub block_hash: B256,
    /// Block timestamp.
    pub block_timestamp: u64,
    /// `BaseTime` millisecond timestamp, when the block carries one.
    pub block_timestamp_ms: Option<u64>,
    /// Transaction hash.
    pub transaction_hash: B256,
    /// Transaction index.
    pub transaction_index: u64,
    /// Log index within the block.
    pub log_index: u64,
    /// The log.
    pub log: Log,
}

/// Verified reader over an archive.
#[derive(Debug)]
pub struct ArchiveReader<S, N: ?Sized> {
    /// Archive handle.
    pub archive: ExowareArchive<S>,
    /// Stored config, checked against the node's identity.
    pub config: ArchiveConfig,
    /// Root and sender checks.
    pub verifier: BlockVerifier,
    /// Node state and canonical hashes.
    pub node: Arc<N>,
    /// Limits.
    pub limits: ReaderLimits,
}

impl<S: ArchiveStore, N: NodeState + ?Sized> ArchiveReader<S, N> {
    /// Opens a reader. The stored config must name the node's chain id and genesis hash;
    /// otherwise the archive link is disabled.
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
        Ok(Self { archive, config, verifier, node, limits })
    }

    /// Starts a request: opens a session and resolves the highest marker in it.
    pub async fn begin(&self) -> Result<ArchiveRequest<S::Session>, ArchiveError> {
        ArchiveMetrics::requests().increment(1);
        let session = self.archive.store.session();
        let snapshot =
            ExowareArchive::<S>::highest_marker(&session).await?.map(|highest| ArchiveSnapshot {
                highest_segment: highest.segment,
                marker: highest.marker,
                earliest_segment: self.config.earliest_segment(Some(highest.segment)),
            });
        Ok(ArchiveRequest {
            session,
            snapshot,
            lowest_block: AtomicU64::new(u64::MAX),
            segment_hashes: Mutex::default(),
        })
    }

    /// Ends a request: with retention configured, rereads the highest marker in the request's
    /// session and fails with [`ArchiveError::Pruned`] if the retention window moved past a
    /// block the request read.
    /// Records verification faults.
    pub async fn conclude<T>(
        &self,
        request: &ArchiveRequest<S::Session>,
        result: Result<T, ArchiveError>,
    ) -> Result<T, ArchiveError> {
        let lowest = request.lowest_block.load(Ordering::Relaxed);
        // Without retention the earliest block never moves, and `check_range` already held
        // every touched block to it: the reread could not refuse anything.
        if lowest != u64::MAX && self.config.retain_segments.is_some() {
            let highest = ExowareArchive::<S>::highest_marker(&request.session).await?;
            let earliest =
                self.config.first_block(self.config.earliest_segment(highest.map(|h| h.segment)));
            if lowest < earliest {
                return Err(ArchiveError::Pruned { block: lowest, earliest });
            }
        }
        if let Err(ArchiveError::Unavailable { family, reason }) = &result {
            ArchiveMetrics::faults(family.name()).increment(1);
            warn!(family = family.name(), reason = %reason, "archive answer rejected");
        }
        result
    }

    /// Highest archived block of a request, if any.
    pub fn highest_block(&self, request: &ArchiveRequest<S::Session>) -> Option<u64> {
        request.snapshot.map(|s| self.config.last_block(s.highest_segment))
    }

    /// Checks that `number` is inside `[E·N, H]` and records it as touched.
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
            ArchiveError::Decode { family, reason } => ArchiveError::Unavailable { family, reason },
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
            ArchiveError::unavailable(family, format!("row for block {number} is missing"))
        })
    }

    /// Requires block `number`'s `family` base row, read at `ArchiveKey::block(family, number)`,
    /// and completes it from its continuation parts. A base value shorter than
    /// [`crate::VALUE_PART_LEN`] is returned without another read; a missing or over-long part
    /// is [`ArchiveError::Unavailable`].
    pub async fn require_block_row(
        session: &S::Session,
        value: Option<Bytes>,
        family: Family,
        number: u64,
    ) -> Result<Bytes, ArchiveError> {
        let base = Self::require_row(value, family, number)?;
        ValueParts::default()
            .read(family, number, base, |part| {
                let key = ArchiveKey::block_part(family, number, part);
                async move { session.get(&key).await }
            })
            .await
    }

    /// Reads the `family` values of blocks `first..=last` with a range scan, reassembling
    /// continuation parts from the scan (and, for block `last`, by point reads past the scan's
    /// end). Returns `(block, value)` in block order; the caller checks for absent blocks. When
    /// no value continues, this is one range request of `last − first + 1` rows.
    pub async fn block_range_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        family: Family,
        first: u64,
        last: u64,
    ) -> Result<Vec<(u64, Bytes)>, ArchiveError> {
        let start = ArchiveKey::block(family, first);
        let end = ArchiveKey::block(family, last);
        let page = (last - first + 1) as usize;
        let mut rows = request.session.range(&start, &end, page, RangeMode::Forward).await?;
        // Continuation parts take room in the page: read on while a full page stops short of
        // block `last`'s key.
        while rows.len() >= page && rows.last().is_some_and(|(key, _)| *key != end) {
            let mut from = rows.last().map(|(key, _)| key.to_vec()).unwrap_or_default();
            from.push(0);
            let more = request.session.range(&from.into(), &end, page, RangeMode::Forward).await?;
            if more.is_empty() {
                break;
            }
            rows.extend(more);
        }
        let parts = ValueParts::default();
        let mut out = Vec::with_capacity(page);
        let mut current: Option<PartAssembly> = None;
        for (key, value) in rows {
            let number = ArchiveKey::number(&key)
                .filter(|n| (first..=last).contains(n) && ArchiveKey::family(&key) == Some(family))
                .ok_or_else(|| {
                    ArchiveError::unavailable(family, "block range returned a foreign key")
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
                            family,
                            format!("continuation part {part} of block {number} has no base row"),
                        ));
                    }
                },
            }
        }
        if let Some(assembly) = current {
            let number = assembly.number;
            let session = &request.session;
            let value = assembly
                .read_rest(|part| {
                    let key = ArchiveKey::block_part(family, number, part);
                    async move { session.get(&key).await }
                })
                .await?;
            out.push((number, value));
        }
        Ok(out)
    }

    /// Verifies a fetched header for block `number` and returns its hash: against the node's
    /// canonical hash when the node has it, else by linkage within the segment to the marker.
    pub async fn verify_header(
        &self,
        request: &ArchiveRequest<S::Session>,
        number: u64,
        header: &Header,
    ) -> Result<B256, ArchiveError> {
        let hash = header.hash_slow();
        if header.number != number {
            return Err(ArchiveError::unavailable(
                Family::Header,
                format!("row for block {number} holds header {}", header.number),
            ));
        }
        let expected = match self.node.canonical_hash(number).await? {
            Some(canonical) => canonical,
            None => {
                let segment = self.config.segment_of(number);
                let hashes = self.segment_hashes(request, segment).await?;
                hashes[(number - self.config.first_block(segment)) as usize]
            }
        };
        if hash != expected {
            return Err(ArchiveError::unavailable(
                Family::Header,
                format!("header {number} hashes to {hash}, expected {expected}"),
            ));
        }
        Ok(hash)
    }

    /// Header hashes of `segment`, verified by parent linkage up to the segment's marker.
    pub async fn segment_hashes(
        &self,
        request: &ArchiveRequest<S::Session>,
        segment: u64,
    ) -> Result<Arc<Vec<B256>>, ArchiveError> {
        if let Some(hashes) =
            request.segment_hashes.lock().unwrap_or_else(PoisonError::into_inner).get(&segment)
        {
            return Ok(Arc::clone(hashes));
        }
        let marker = match request.snapshot {
            Some(s) if s.highest_segment == segment => s.marker,
            _ => {
                ExowareArchive::<S>::marker(&request.session, segment).await?.ok_or_else(|| {
                    ArchiveError::unavailable(
                        Family::Marker,
                        format!("marker {segment} is missing"),
                    )
                })?
            }
        };
        let first = self.config.first_block(segment);
        let last = self.config.last_block(segment);
        let rows = self.block_range_in(request, Family::Header, first, last).await?;
        if rows.len() as u64 != self.config.blocks_per_segment {
            return Err(ArchiveError::unavailable(
                Family::Header,
                format!(
                    "segment {segment} has {} of {} headers",
                    rows.len(),
                    self.config.blocks_per_segment
                ),
            ));
        }
        let headers = rows
            .iter()
            .map(|(_, value)| BlockCodec::decode_header(value))
            .collect::<Result<Vec<_>, _>>()
            .map_err(Self::integrity)?;
        if headers.first().map(|h| h.number) != Some(first) {
            return Err(ArchiveError::unavailable(
                Family::Header,
                format!("segment {segment} starts at the wrong block"),
            ));
        }
        let hashes = Arc::new(BlockVerifier::verify_linkage(&headers, marker.last_hash)?);
        request
            .segment_hashes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(segment, Arc::clone(&hashes));
        Ok(hashes)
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
        let hash = self.verify_header(request, number, &header).await?;
        Ok((header, hash))
    }

    /// Reads and verifies header and body of block `number`.
    pub async fn body_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        number: u64,
    ) -> Result<(Header, B256, BlockBody), ArchiveError> {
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
        let header = BlockCodec::decode_header(
            &Self::require_block_row(session, values.next().flatten(), Family::Header, number)
                .await?,
        )
        .map_err(Self::integrity)?;
        let body = BlockCodec::decode_body(
            &Self::require_block_row(session, values.next().flatten(), Family::Body, number)
                .await?,
        )
        .map_err(Self::integrity)?;
        let hash = self.verify_header(request, number, &header).await?;
        self.verifier.verify_body(&header, &body)?;
        Ok((header, hash, body))
    }

    /// In the Regolith window, reads block `number`'s account changeset and checks every
    /// deposit nonce against it ([`BlockVerifier::verify_deposit_nonces`]); the receipt root
    /// does not cover that field.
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
        let number = header.number;
        let raw = request.session.get(&ArchiveKey::block(Family::AccountChanges, number)).await?;
        let changes = BlockCodec::decode_account_changes(
            &Self::require_block_row(&request.session, raw, Family::AccountChanges, number).await?,
        )
        .map_err(Self::integrity)?;
        self.verifier.verify_deposit_nonces(header, senders, receipts, &changes)
    }

    /// Reads and verifies every block family of block `number` except the changesets.
    pub async fn block_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        number: u64,
    ) -> Result<ArchivedBlock, ArchiveError> {
        self.check_range(request, number)?;
        let families = [Family::Header, Family::Body, Family::Receipts, Family::Senders];
        let keys: Vec<Bytes> = families.iter().map(|f| ArchiveKey::block(*f, number)).collect();
        let values = request.session.get_many(&keys).await?;
        let mut rows = Vec::with_capacity(families.len());
        for (family, value) in families.iter().zip(values) {
            rows.push(Self::require_block_row(&request.session, value, *family, number).await?);
        }
        let header = BlockCodec::decode_header(&rows[0]).map_err(Self::integrity)?;
        let body = BlockCodec::decode_body(&rows[1]).map_err(Self::integrity)?;
        let receipts = BlockCodec::decode_receipts(&rows[2]).map_err(Self::integrity)?;
        let senders = BlockCodec::decode_senders(&rows[3]).map_err(Self::integrity)?;
        let hash = self.verify_header(request, number, &header).await?;
        self.verifier.verify_body(&header, &body)?;
        self.verifier.verify_receipts(&header, body.transactions.len(), &receipts)?;
        self.verifier.verify_senders(number, &body.transactions, &senders)?;
        self.verify_deposit_nonces_in(request, &header, &senders, &receipts).await?;
        Ok(ArchivedBlock { hash, header, body, receipts, senders })
    }

    /// Finds the locator row for `hash` in `family` within the snapshot's segment window.
    pub async fn locate(
        &self,
        request: &ArchiveRequest<S::Session>,
        family: Family,
        hash: B256,
    ) -> Result<Option<(u64, Bytes)>, ArchiveError> {
        let Some(snapshot) = request.snapshot else { return Ok(None) };
        let rows = request
            .session
            .range(
                &ArchiveKey::build(family, hash.as_slice(), snapshot.earliest_segment),
                &ArchiveKey::build(family, hash.as_slice(), snapshot.highest_segment),
                1,
                RangeMode::Forward,
            )
            .await?;
        let Some((key, value)) = rows.into_iter().next() else {
            // A prune after `begin` can delete the locator, turning a hit into a miss. Record
            // the whole searched window as touched so `conclude` rejects the miss if retention
            // advanced over it.
            request.touch(self.config.first_block(snapshot.earliest_segment));
            return Ok(None);
        };
        let segment = ArchiveKey::number(&key)
            .filter(|_| ArchiveKey::fields(&key) == Some(hash.as_slice()))
            .ok_or_else(|| {
                ArchiveError::unavailable(family, "locator range returned a foreign key")
            })?;
        Ok(Some((segment, value)))
    }

    /// Decodes the block-hash locator for `hash` without reading the block: the block number
    /// the archive claims, before any header check. A caller that must tell "the archive knows
    /// this hash" from "the store failed first" treats `Some` as resolved.
    pub async fn locate_block_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        hash: B256,
    ) -> Result<Option<u64>, ArchiveError> {
        let Some((segment, value)) = self.locate(request, Family::BlockHash, hash).await? else {
            return Ok(None);
        };
        let number = <[u8; 8]>::try_from(value.as_ref())
            .map(u64::from_be_bytes)
            .map_err(|_| ArchiveError::unavailable(Family::BlockHash, "bad locator value"))?;
        if self.config.segment_of(number) != segment {
            return Err(ArchiveError::unavailable(
                Family::BlockHash,
                "locator segment does not hold its block",
            ));
        }
        Ok(Some(number))
    }

    /// Verifies that block `number` hashes to `hash`, as a located block hash must.
    pub async fn verify_located_block_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        hash: B256,
        number: u64,
    ) -> Result<(), ArchiveError> {
        let (_, found) = self.header_in(request, number).await?;
        if found != hash {
            return Err(ArchiveError::unavailable(
                Family::BlockHash,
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

    /// Resolves a transaction hash, verifying the transaction at the located position hashes
    /// to `hash`.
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

    /// Decodes the transaction-hash locator for `hash` without reading the block: the
    /// `(block, index)` the archive claims. `Some` means the archive knows the hash.
    pub async fn locate_transaction_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        hash: B256,
    ) -> Result<Option<(u64, u32)>, ArchiveError> {
        let Some((segment, value)) = self.locate(request, Family::TxHash, hash).await? else {
            return Ok(None);
        };
        if value.len() != 12 {
            return Err(ArchiveError::unavailable(Family::TxHash, "bad locator value"));
        }
        let number = u64::from_be_bytes(value[..8].try_into().expect("8 bytes"));
        let index = u32::from_be_bytes(value[8..].try_into().expect("4 bytes"));
        if self.config.segment_of(number) != segment {
            return Err(ArchiveError::unavailable(
                Family::TxHash,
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
                ArchiveError::unavailable(Family::TxHash, format!("locator for {hash} points at block {number} index {index}, which holds another transaction"))
            })?;
        Ok(ArchivedTransaction { block_number: number, block_hash, index, header, transaction })
    }

    /// First block `c` with `block < c ≤ H` where `key` changed. Scans `seg(block)..=seg(H)`;
    /// only `seg(block)` may hold no qualifying offset.
    pub async fn first_change_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        key: &StateKey,
        block: u64,
    ) -> Result<Option<u64>, ArchiveError> {
        let snapshot = self.check_range(request, block)?;
        let highest = self.config.last_block(snapshot.highest_segment);
        let first_segment = self.config.segment_of(block);
        let rows = request
            .session
            .range(
                &ArchiveKey::state(key, first_segment),
                &ArchiveKey::state(key, snapshot.highest_segment),
                2,
                RangeMode::Forward,
            )
            .await?;
        let family = Family::StateHistory;
        for (row_key, value) in rows {
            let segment = ArchiveKey::number(&row_key)
                .filter(|s| (first_segment..=snapshot.highest_segment).contains(s))
                .filter(|_| ArchiveKey::fields(&row_key) == Some(&key.fields()[..]))
                .ok_or_else(|| {
                    ArchiveError::unavailable(family, "state range returned a foreign key")
                })?;
            let set = OffsetSet::decode(family, &value).map_err(Self::integrity)?;
            if set.is_empty() || set.iter().any(|o| u64::from(o) >= self.config.blocks_per_segment)
            {
                return Err(ArchiveError::unavailable(
                    family,
                    format!("invalid posting in segment {segment}"),
                ));
            }
            let first = self.config.first_block(segment);
            if let Some(change) =
                set.iter().map(|o| first + u64::from(o)).find(|c| *c > block && *c <= highest)
            {
                return Ok(Some(change));
            }
            if segment != first_segment {
                return Err(ArchiveError::unavailable(
                    family,
                    format!("posting in segment {segment} has no change after block {block}"),
                ));
            }
        }
        Ok(None)
    }

    /// Requires the node's hash of block `H` to equal the highest marker's `last_hash`, so
    /// that the node's state at `H` continues the archive's history.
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
                Family::Marker,
                format!(
                    "node hash of block {highest} is {node_hash:?}, marker says {}",
                    snapshot.marker.last_hash
                ),
            ));
        }
        Ok(highest)
    }

    /// Account at the end of block `block`.
    pub async fn account_at_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        address: Address,
        block: u64,
    ) -> Result<Option<AccountInfo>, ArchiveError> {
        let Some(change) =
            self.first_change_in(request, &StateKey::account(address), block).await?
        else {
            let highest = self.require_node_at_highest(request).await?;
            ArchiveMetrics::node_state_reads().increment(1);
            return self.node.account_at(highest, address).await;
        };
        let raw = request.session.get(&ArchiveKey::block(Family::AccountChanges, change)).await?;
        let changes = BlockCodec::decode_account_changes(
            &Self::require_block_row(&request.session, raw, Family::AccountChanges, change).await?,
        )
        .map_err(Self::integrity)?;
        let index = changes.binary_search_by_key(&address, |c| c.address).map_err(|_| {
            ArchiveError::unavailable(
                Family::AccountChanges,
                format!(
                    "block {change} is indexed as changing {address} but its changeset lacks it"
                ),
            )
        })?;
        Ok(changes[index].before)
    }

    /// Storage slot at the end of block `block`.
    pub async fn storage_at_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        address: Address,
        slot: B256,
        block: u64,
    ) -> Result<U256, ArchiveError> {
        let key = StateKey::storage(address, slot);
        let Some(change) = self.first_change_in(request, &key, block).await? else {
            let highest = self.require_node_at_highest(request).await?;
            ArchiveMetrics::node_state_reads().increment(1);
            return self.node.storage_at(highest, address, slot).await;
        };
        let raw = request.session.get(&ArchiveKey::block(Family::StorageChanges, change)).await?;
        let changes = BlockCodec::decode_storage_changes(
            &Self::require_block_row(&request.session, raw, Family::StorageChanges, change).await?,
        )
        .map_err(Self::integrity)?;
        let index = changes.binary_search_by_key(&(address, slot), |c| (c.address, c.slot)).map_err(|_| {
            ArchiveError::unavailable(
                Family::StorageChanges,
                format!("block {change} is indexed as changing {address} {slot} but its changeset lacks it"),
            )
        })?;
        Ok(changes[index].before)
    }

    /// Prefetches, for an execution over the state at the end of `base`, the account and
    /// storage changesets of blocks `base + 1..=min(base + PREFETCH_BLOCKS, H)`: one bounded
    /// range read per family, issued together. Each family's window is the contiguous prefix
    /// of rows that are present, complete in their base row, decodable and within `budget`
    /// (decoded rows plus the window's map, both families together); the first row that is
    /// not ends it. A failed read, a missing, continued, corrupt or over-budget row never fails
    /// the execution: it only ends the window, and later reads of the keys it might hold take
    /// the point path. `budget` 0 prefetches nothing.
    pub async fn prefetch_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        base: u64,
        budget: usize,
    ) -> ExecutionState {
        let mut state = ExecutionState::unprefetched(base, budget);
        let Some(highest) = self.highest_block(request) else { return state };
        let last = base.saturating_add(PREFETCH_BLOCKS).min(highest);
        if budget == 0 || last <= base || self.check_range(request, base).is_err() {
            return state;
        }
        let (accounts, storage) = tokio::join!(
            self.speculative_rows(request, Family::AccountChanges, base, last, budget),
            self.speculative_rows(request, Family::StorageChanges, base, last, budget),
        );
        let mut used = 0usize;
        let accounts =
            Self::admit_rows(Family::AccountChanges, base, accounts, &mut used, budget, |raw| {
                BlockCodec::decode_account_changes(raw)
                    .map(|row| row.into_iter().map(|c| (c.address, c.before)).collect::<Vec<_>>())
            });
        let storage =
            Self::admit_rows(Family::StorageChanges, base, storage, &mut used, budget, |raw| {
                BlockCodec::decode_storage_changes(raw).map(|row| {
                    row.into_iter().map(|c| ((c.address, c.slot), c.before)).collect::<Vec<_>>()
                })
            });
        state.accounts = ChangesetWindow::from_rows(base, accounts);
        state.storage = ChangesetWindow::from_rows(base, storage);
        state
    }

    /// The base rows of `family` for blocks `base + 1..=last` from one range read that stops
    /// once its values pass `budget` bytes, in key order; empty when the read fails. Callers
    /// check contiguity and completeness.
    pub async fn speculative_rows(
        &self,
        request: &ArchiveRequest<S::Session>,
        family: Family,
        base: u64,
        last: u64,
        budget: usize,
    ) -> Vec<(Bytes, Bytes)> {
        let start = ArchiveKey::block(family, base + 1);
        let end = ArchiveKey::block(family, last);
        let limit = (last - base) as usize;
        match request.session.range_within(&start, &end, limit, budget).await {
            Ok((rows, _)) => rows,
            Err(err) => {
                debug!(family = family.name(), error = %err, "changeset prefetch failed");
                Vec::new()
            }
        }
    }

    /// Admits the longest prefix of `rows` that holds the `family` base rows of blocks
    /// `base + 1, base + 2, …` in turn, each complete in its base row, decoding with `decode`,
    /// and keeping `used` (the decoded entries plus the map they need) within `budget`.
    pub fn admit_rows<K: std::hash::Hash + Eq, V>(
        family: Family,
        base: u64,
        rows: Vec<(Bytes, Bytes)>,
        used: &mut usize,
        budget: usize,
        decode: impl Fn(&[u8]) -> Result<Vec<(K, V)>, ArchiveError>,
    ) -> Vec<Vec<(K, V)>> {
        let mut out = Vec::new();
        let mut entries = 0usize;
        for (expected, (key, value)) in (base + 1..).zip(rows) {
            if ArchiveKey::family(&key) != Some(family)
                || ArchiveKey::part(&key).is_some()
                || ArchiveKey::number(&key) != Some(expected)
                || value.len() >= crate::VALUE_PART_LEN
            {
                break;
            }
            let Ok(row) = decode(&value) else { break };
            let row_bytes = row.capacity().saturating_mul(size_of::<(K, V)>());
            let map = ChangesetWindow::<K, V>::map_bytes(entries + row.len())
                .saturating_sub(ChangesetWindow::<K, V>::map_bytes(entries));
            let cost = row_bytes.saturating_add(map);
            if used.saturating_add(cost) > budget {
                break;
            }
            *used += cost;
            entries += row.len();
            out.push(row);
        }
        out
    }

    /// [`Self::account_at_in`] for an execution with prefetched `state` at `state.base`: a
    /// key in the account window is answered from it; any other takes the two-step lookup from
    /// the window's frontier, reading changeset rows through the execution's row cache.
    pub async fn account_at_cached(
        &self,
        request: &ArchiveRequest<S::Session>,
        state: &ExecutionState,
        address: Address,
    ) -> Result<Option<AccountInfo>, ArchiveError> {
        self.check_range(request, state.base)?;
        if let Some(before) = state.accounts.values.get(&address) {
            return Ok(*before);
        }
        let key = StateKey::account(address);
        let Some(change) = self.first_change_in(request, &key, state.accounts.frontier).await?
        else {
            let highest = self.node_head(request, state).await?;
            ArchiveMetrics::node_state_reads().increment(1);
            return self.node.account_at(highest, address).await;
        };
        let changes = self.account_changes_cached(request, state, change).await?;
        let index = changes.binary_search_by_key(&address, |c| c.address).map_err(|_| {
            ArchiveError::unavailable(
                Family::AccountChanges,
                format!(
                    "block {change} is indexed as changing {address} but its changeset lacks it"
                ),
            )
        })?;
        Ok(changes[index].before)
    }

    /// [`Self::storage_at_in`] for an execution with prefetched `state`, as
    /// [`Self::account_at_cached`].
    pub async fn storage_at_cached(
        &self,
        request: &ArchiveRequest<S::Session>,
        state: &ExecutionState,
        address: Address,
        slot: B256,
    ) -> Result<U256, ArchiveError> {
        self.check_range(request, state.base)?;
        if let Some(before) = state.storage.values.get(&(address, slot)) {
            return Ok(*before);
        }
        let key = StateKey::storage(address, slot);
        let Some(change) = self.first_change_in(request, &key, state.storage.frontier).await?
        else {
            let highest = self.node_head(request, state).await?;
            ArchiveMetrics::node_state_reads().increment(1);
            return self.node.storage_at(highest, address, slot).await;
        };
        let changes = self.storage_changes_cached(request, state, change).await?;
        let index = changes
            .binary_search_by_key(&(address, slot), |c| (c.address, c.slot))
            .map_err(|_| {
                ArchiveError::unavailable(
                    Family::StorageChanges,
                    format!(
                        "block {change} is indexed as changing {address} {slot} but its \
                         changeset lacks it"
                    ),
                )
            })?;
        Ok(changes[index].before)
    }

    /// The archive head, checked against the node's hash once per execution.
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

    /// Block `block`'s account changes, from the execution's row cache or read and admitted.
    pub async fn account_changes_cached(
        &self,
        request: &ArchiveRequest<S::Session>,
        state: &ExecutionState,
        block: u64,
    ) -> Result<Arc<Vec<AccountChange>>, ArchiveError> {
        let cached =
            state.rows.lock().unwrap_or_else(PoisonError::into_inner).accounts.get(&block).cloned();
        if let Some(row) = cached {
            return Ok(row);
        }
        let family = Family::AccountChanges;
        let raw = request.session.get(&ArchiveKey::block(family, block)).await?;
        let raw = Self::require_block_row(&request.session, raw, family, block).await?;
        let row = Arc::new(BlockCodec::decode_account_changes(&raw).map_err(Self::integrity)?);
        if raw.len() < crate::VALUE_PART_LEN {
            let mut rows = state.rows.lock().unwrap_or_else(PoisonError::into_inner);
            let RowCache { accounts, bytes, .. } = &mut *rows;
            RowCache::admit(accounts, bytes, state.budget, block, &row);
        }
        Ok(row)
    }

    /// Block `block`'s storage changes, as [`Self::account_changes_cached`].
    pub async fn storage_changes_cached(
        &self,
        request: &ArchiveRequest<S::Session>,
        state: &ExecutionState,
        block: u64,
    ) -> Result<Arc<Vec<StorageChange>>, ArchiveError> {
        let cached =
            state.rows.lock().unwrap_or_else(PoisonError::into_inner).storage.get(&block).cloned();
        if let Some(row) = cached {
            return Ok(row);
        }
        let family = Family::StorageChanges;
        let raw = request.session.get(&ArchiveKey::block(family, block)).await?;
        let raw = Self::require_block_row(&request.session, raw, family, block).await?;
        let row = Arc::new(BlockCodec::decode_storage_changes(&raw).map_err(Self::integrity)?);
        if raw.len() < crate::VALUE_PART_LEN {
            let mut rows = state.rows.lock().unwrap_or_else(PoisonError::into_inner);
            let RowCache { storage, bytes, .. } = &mut *rows;
            RowCache::admit(storage, bytes, state.budget, block, &row);
        }
        Ok(row)
    }

    /// Code of `address` at the end of block `block`. A missing non-empty bytecode is an
    /// error, never empty code.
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

    /// Candidate blocks for `filter`: posting algebra per segment, or header blooms for a
    /// wildcard filter, clamped to `[from, to]`.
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

    /// Wildcard candidates: blocks whose header bloom is non-empty. Headers are scanned in
    /// pages of [`HEADER_PAGE`] and the candidate cap is enforced as candidates accumulate, so a
    /// sparse range is not refused for its length alone.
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
                    Family::Header,
                    format!("{} of {span} headers present", rows.len()),
                ));
            }
            for (number, value) in rows {
                let header = BlockCodec::decode_header(&value).map_err(Self::integrity)?;
                if number != header.number {
                    return Err(ArchiveError::unavailable(
                        Family::Header,
                        "header row holds another block",
                    ));
                }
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

    /// Reads every posting of one lookup field across segments `[from, to]`.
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
                    ArchiveError::unavailable(family, "posting range returned a foreign key")
                })?;
            let set = OffsetSet::decode(family, &value).map_err(Self::integrity)?;
            if set.is_empty() || set.iter().any(|o| u64::from(o) >= self.config.blocks_per_segment)
            {
                return Err(ArchiveError::unavailable(
                    family,
                    format!("invalid posting in segment {segment}"),
                ));
            }
            out.insert(segment, set.bits);
        }
        Ok(out)
    }

    /// Candidates from postings: `OR(addresses) AND OR(topics at p)` for each constrained `p`.
    pub async fn posting_candidates(
        &self,
        request: &ArchiveRequest<S::Session>,
        filter: &LogFilter,
    ) -> Result<Vec<u64>, ArchiveError> {
        let segments = (self.config.segment_of(filter.from), self.config.segment_of(filter.to));
        let mut groups: Vec<BTreeMap<u64, RoaringBitmap>> = Vec::new();
        if !filter.addresses.is_empty() {
            let mut union: BTreeMap<u64, RoaringBitmap> = BTreeMap::new();
            for address in &filter.addresses {
                for (segment, bits) in
                    self.postings(request, Family::LogAddress, address.as_slice(), segments).await?
                {
                    *union.entry(segment).or_default() |= bits;
                }
            }
            groups.push(union);
        }
        for (position, alternatives) in filter.topics.iter().enumerate() {
            if alternatives.is_empty() {
                continue;
            }
            let mut union: BTreeMap<u64, RoaringBitmap> = BTreeMap::new();
            for topic in alternatives {
                let mut fields = [0u8; 33];
                fields[0] = position as u8;
                fields[1..].copy_from_slice(topic.as_slice());
                for (segment, bits) in
                    self.postings(request, Family::LogTopic, &fields, segments).await?
                {
                    *union.entry(segment).or_default() |= bits;
                }
            }
            groups.push(union);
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
            out.extend(
                bits.iter()
                    .map(|o| base + u64::from(o))
                    .filter(|n| (filter.from..=filter.to).contains(n)),
            );
        }
        Ok(out)
    }

    /// Logs matching `filter`, exactly filtered on verified receipts. Candidates are read in
    /// chunks of [`LOG_BLOCKS_PER_READ`] blocks; with `max_logs`, a query whose matches exceed
    /// it fails with [`ArchiveError::TooManyLogs`] after the chunk that crossed it, without
    /// reading the rest.
    pub async fn logs_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        filter: &LogFilter,
        max_logs: Option<usize>,
    ) -> Result<Vec<ArchivedLog>, ArchiveError> {
        self.logs_in_chunks(request, filter, max_logs, LOG_BLOCKS_PER_READ).await
    }

    /// [`Self::logs_in`] with `chunk_blocks` candidate blocks per `get_many` (at least one).
    pub async fn logs_in_chunks(
        &self,
        request: &ArchiveRequest<S::Session>,
        filter: &LogFilter,
        max_logs: Option<usize>,
        chunk_blocks: usize,
    ) -> Result<Vec<ArchivedLog>, ArchiveError> {
        let candidates = self.log_candidates_in(request, filter).await?;
        let mut out = Vec::new();
        for chunk in candidates.chunks(chunk_blocks.max(1)) {
            self.chunk_logs(request, filter, chunk, &mut out).await?;
            if let Some(max) = max_logs
                && out.len() > max
            {
                return Err(ArchiveError::TooManyLogs { max, crossing: out[max].block_number });
            }
        }
        Ok(out)
    }

    /// Reads, verifies and filters the candidate blocks `chunk` in one `get_many`, appending
    /// their matching logs to `out`.
    pub async fn chunk_logs(
        &self,
        request: &ArchiveRequest<S::Session>,
        filter: &LogFilter,
        chunk: &[u64],
        out: &mut Vec<ArchivedLog>,
    ) -> Result<(), ArchiveError> {
        let families = [Family::Header, Family::Body, Family::Receipts];
        let keys: Vec<Bytes> = chunk
            .iter()
            .flat_map(|n| families.iter().map(move |f| ArchiveKey::block(*f, *n)))
            .collect();
        let values = request.session.get_many(&keys).await?;
        for (number, rows) in chunk.iter().zip(values.chunks_exact(families.len())) {
            let number = *number;
            let session = &request.session;
            let header = BlockCodec::decode_header(
                &Self::require_block_row(session, rows[0].clone(), Family::Header, number).await?,
            )
            .map_err(Self::integrity)?;
            let body = BlockCodec::decode_body(
                &Self::require_block_row(session, rows[1].clone(), Family::Body, number).await?,
            )
            .map_err(Self::integrity)?;
            let receipts = BlockCodec::decode_receipts(
                &Self::require_block_row(session, rows[2].clone(), Family::Receipts, number)
                    .await?,
            )
            .map_err(Self::integrity)?;
            let block_hash = self.verify_header(request, number, &header).await?;
            self.verifier.verify_body(&header, &body)?;
            self.verifier.verify_receipts(&header, body.transactions.len(), &receipts)?;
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
        Ok(())
    }

    /// Reads and verifies block `number` in its own request.
    pub async fn block(&self, number: u64) -> Result<ArchivedBlock, ArchiveError> {
        let request = self.begin().await?;
        let result = self.block_in(&request, number).await;
        self.conclude(&request, result).await
    }

    /// Reads and verifies the header of block `number` in its own request.
    pub async fn header(&self, number: u64) -> Result<(Header, B256), ArchiveError> {
        let request = self.begin().await?;
        let result = self.header_in(&request, number).await;
        self.conclude(&request, result).await
    }

    /// Resolves a block hash in its own request.
    pub async fn block_number_by_hash(&self, hash: B256) -> Result<Option<u64>, ArchiveError> {
        let request = self.begin().await?;
        let result = self.block_number_by_hash_in(&request, hash).await;
        self.conclude(&request, result).await
    }

    /// Resolves a transaction hash in its own request.
    pub async fn transaction_by_hash(
        &self,
        hash: B256,
    ) -> Result<Option<ArchivedTransaction>, ArchiveError> {
        let request = self.begin().await?;
        let result = self.transaction_by_hash_in(&request, hash).await;
        self.conclude(&request, result).await
    }

    /// Account at the end of block `block`, in its own request.
    pub async fn account_at(
        &self,
        address: Address,
        block: u64,
    ) -> Result<Option<AccountInfo>, ArchiveError> {
        let request = self.begin().await?;
        let result = self.account_at_in(&request, address, block).await;
        self.conclude(&request, result).await
    }

    /// Storage slot at the end of block `block`, in its own request.
    pub async fn storage_at(
        &self,
        address: Address,
        slot: B256,
        block: u64,
    ) -> Result<U256, ArchiveError> {
        let request = self.begin().await?;
        let result = self.storage_at_in(&request, address, slot, block).await;
        self.conclude(&request, result).await
    }

    /// Code at the end of block `block`, in its own request.
    pub async fn code_at(&self, address: Address, block: u64) -> Result<AlloyBytes, ArchiveError> {
        let request = self.begin().await?;
        let result = self.code_at_in(&request, address, block).await;
        self.conclude(&request, result).await
    }

    /// Logs matching `filter`, in their own request.
    pub async fn logs(&self, filter: &LogFilter) -> Result<Vec<ArchivedLog>, ArchiveError> {
        let request = self.begin().await?;
        let result = self.logs_in(&request, filter, None).await;
        self.conclude(&request, result).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AuditFinding, BlockCodec, BlockData, ExowareStore, SegmentAuditor,
        test_utils::{
            CONTRACT_CODE, ChainFixture, FaultyStore, FixtureNode, SPARSE_BLOCKS, SPARSE_SLOT,
            TEST_N, TEST_TIMEOUT, TestSimulator, dump, publish_through, publisher, reader,
        },
    };

    /// Runs `fut` under the per-test network budget.
    async fn bounded<F: std::future::Future>(fut: F) -> F::Output {
        tokio::time::timeout(TEST_TIMEOUT, fut).await.expect("test timed out")
    }

    /// A block range scan reassembles values from continuation parts in the scan, pages on
    /// when parts fill the page, and reads the parts of the last block past the scan's end.
    #[tokio::test(flavor = "multi_thread")]
    async fn block_range_reassembles_parts() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, None);
            let archive = sim.archive("t-range-parts/", &config).await;
            let full = Bytes::from(vec![7u8; crate::VALUE_PART_LEN]);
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
            assert_eq!(faulty.take_gets(), vec![ArchiveKey::config()], "open reads the config");
            let request = r.begin().await.unwrap();
            let found = r.block_range_in(&request, Family::Body, 10, 12).await.unwrap();
            let expected: Vec<(u64, Bytes)> =
                values.iter().map(|(n, parts)| (*n, Bytes::from(parts.concat()))).collect();
            assert_eq!(found.len(), 3, "three blocks");
            assert!(found == expected, "every value reassembled byte for byte");
            assert_eq!(
                faulty.take_gets(),
                vec![
                    ArchiveKey::block_part(Family::Body, 12, 1),
                    ArchiveKey::block_part(Family::Body, 12, 2),
                ],
                "only the last block's parts are point reads"
            );
            let short = r.block_range_in(&request, Family::Body, 11, 11).await.unwrap();
            assert_eq!(short, vec![(11, Bytes::from_static(b"eleven"))], "a single short value");
            assert!(faulty.take_gets().is_empty(), "a short value needs no part read");
        })
        .await;
    }

    /// Publishes segments 0..=3 (H = 31) of the standard fixture into `namespace`.
    async fn published(
        sim: &TestSimulator,
        namespace: &str,
    ) -> (Arc<ChainFixture>, ExowareArchive<ExowareStore>) {
        let fixture = Arc::new(ChainFixture::standard());
        let config = fixture.config(TEST_N, 0, None);
        let archive = sim.archive(namespace, &config).await;
        publish_through(&archive, &fixture, config, 3).await;
        (fixture, archive)
    }

    /// Test 8: an overwritten receipts row fails the root check and the audit flags its
    /// segment; a tampered header fails linkage when the node no longer has the hash.
    #[tokio::test(flavor = "multi_thread")]
    async fn overwritten_rows_are_detected() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t8/").await;
            let foreign = BlockCodec::encode_receipts(&fixture.blocks[11].receipts);
            archive
                .store
                .put(&[(ArchiveKey::block(Family::Receipts, 10), Bytes::from(foreign))])
                .await
                .unwrap();
            let r = reader(archive.clone(), FixtureNode::new(Arc::clone(&fixture))).await;
            assert!(
                matches!(
                    r.block(10).await,
                    Err(ArchiveError::Unavailable { family: Family::Receipts, .. })
                ),
                "overwritten receipts rejected"
            );
            let filter =
                LogFilter { from: 10, to: 10, addresses: vec![], topics: Default::default() };
            assert!(
                matches!(
                    r.logs(&filter).await,
                    Err(ArchiveError::Unavailable { family: Family::Receipts, .. })
                ),
                "logs too"
            );
            let auditor = SegmentAuditor::new(archive.clone(), r.config, fixture.verifier());
            let report = auditor.audit_segment(1).await.unwrap();
            assert_eq!(report.findings.len(), 1, "one finding: {:?}", report.findings);
            assert!(
                matches!(&report.findings[0], AuditFinding::BlockInvalid { block: 10, .. }),
                "block 10 flagged"
            );
            assert!(auditor.audit_segment(0).await.unwrap().is_clean(), "segment 0 is clean");
            assert_eq!(
                auditor.audit_segment(9).await.unwrap().findings,
                vec![AuditFinding::MarkerMissing],
                "unpublished"
            );

            let mut node = FixtureNode::new(Arc::clone(&fixture));
            node.headers_from = 100;
            let r = reader(archive.clone(), node).await;
            assert_eq!(
                r.header(20).await.unwrap().1,
                fixture.blocks[20].hash(),
                "linkage verifies without node hashes"
            );
            let mut header = fixture.blocks[19].header.clone();
            header.extra_data = AlloyBytes::from_static(b"forged");
            archive
                .store
                .put(&[(
                    ArchiveKey::block(Family::Header, 19),
                    Bytes::from(BlockCodec::encode_header(&header)),
                )])
                .await
                .unwrap();
            assert!(
                matches!(
                    r.header(20).await,
                    Err(ArchiveError::Unavailable { family: Family::Header, .. })
                ),
                "forged parent breaks linkage"
            );
        })
        .await;
    }

    /// Test 10 / A6: state reads at a change, before a change at the next segment's offset 0,
    /// before a change at H, and with the next change at H + 1 (delegated to the node).
    #[tokio::test(flavor = "multi_thread")]
    async fn state_reads_follow_first_change() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t10/").await;
            assert_eq!(SPARSE_BLOCKS, [8, 12, 31, 32], "cases below assume these change blocks");
            // The node serves state only at H = 31, so a read delegated at the requested
            // block fails instead of returning the oracle's value.
            let node =
                FixtureNode { state_only_at: Some(31), ..FixtureNode::new(Arc::clone(&fixture)) };
            let state_reads = Arc::clone(&node.state_reads);
            let r = reader(archive.clone(), node).await;
            let sparse = fixture.sparse;
            let slot_owner = fixture.contracts[1];
            for (block, case, node_reads) in [
                (7, "change at next segment offset 0", vec![]),
                (8, "change at B", vec![]),
                (12, "next change at H", vec![]),
                (20, "no posting in seg(B), change at H", vec![]),
                (31, "B = H, next change at H + 1: node at H", vec![31, 31]),
            ] {
                let state = &fixture.states[block as usize];
                assert_eq!(
                    r.account_at(sparse, block).await.unwrap(),
                    state.accounts.get(&sparse).copied(),
                    "account: {case}"
                );
                assert_eq!(
                    r.storage_at(slot_owner, SPARSE_SLOT, block).await.unwrap(),
                    state.storage.get(&(slot_owner, SPARSE_SLOT)).copied().unwrap_or_default(),
                    "storage: {case}"
                );
                assert_eq!(
                    std::mem::take(&mut *state_reads.lock().unwrap()),
                    node_reads,
                    "node state reads: {case}"
                );
            }
            assert_ne!(
                fixture.states[20].accounts.get(&sparse),
                fixture.states[31].accounts.get(&sparse),
                "B = 20 must come from the archive, not the node's state at H"
            );
            let request = r.begin().await.unwrap();
            assert_eq!(
                r.first_change_in(&request, &StateKey::account(sparse), 8).await.unwrap(),
                Some(12),
                "first change after 8"
            );
            assert_eq!(
                r.first_change_in(&request, &StateKey::account(sparse), 7).await.unwrap(),
                Some(8),
                "offset 0 of segment 1"
            );
            assert_eq!(
                r.first_change_in(&request, &StateKey::account(sparse), 31).await.unwrap(),
                None,
                "32 is beyond H"
            );
            assert_eq!(
                r.code_at(fixture.contracts[0], 10).await.unwrap(),
                AlloyBytes::from_static(&CONTRACT_CODE),
                "code"
            );
            assert_eq!(
                r.code_at(fixture.recipient, 10).await.unwrap(),
                AlloyBytes::new(),
                "no code"
            );
            assert_eq!(
                r.account_at(sparse, 33).await.unwrap_err(),
                ArchiveError::NotArchived { block: 33, highest: Some(31) },
                "B > H"
            );

            let mut node = FixtureNode::new(Arc::clone(&fixture));
            node.headers_from = 32;
            let r = reader(archive.clone(), node).await;
            assert!(
                matches!(
                    r.account_at(sparse, 31).await,
                    Err(ArchiveError::Unavailable { family: Family::Marker, .. })
                ),
                "node fallback requires the node's hash at H to match the marker"
            );

            let config = fixture.config(TEST_N, 0, Some(2));
            let retained = sim.archive("t10-retain/", &config).await;
            publish_through(&retained, &fixture, config, 3).await;
            let r = reader(retained, FixtureNode::new(Arc::clone(&fixture))).await;
            assert_eq!(
                r.account_at(sparse, 3).await.unwrap_err(),
                ArchiveError::Pruned { block: 3, earliest: 16 },
                "B < E"
            );
        })
        .await;
    }

    /// Test 11: address and topic algebra, a cross-log false positive excluded by the exact
    /// filter, wildcard filters via header blooms, and limits.
    #[tokio::test(flavor = "multi_thread")]
    async fn log_queries() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t11/").await;
            let r = reader(archive.clone(), FixtureNode::new(Arc::clone(&fixture))).await;
            let [c0, c1, c2] = fixture.contracts;
            let [e0, _] = fixture.events;
            let filters = [
                LogFilter {
                    from: 1,
                    to: 31,
                    addresses: vec![c0],
                    topics: [vec![e0], vec![], vec![], vec![]],
                },
                LogFilter { from: 3, to: 29, addresses: vec![c1, c2], topics: Default::default() },
                LogFilter {
                    from: 0,
                    to: 31,
                    addresses: vec![],
                    topics: [vec![], vec![B256::from(U256::from(10))], vec![], vec![]],
                },
                LogFilter { from: 0, to: 31, addresses: vec![], topics: Default::default() },
                LogFilter {
                    from: 9,
                    to: 9,
                    addresses: vec![c2],
                    topics: [vec![], vec![B256::from(U256::from(10))], vec![], vec![]],
                },
            ];
            for filter in &filters {
                let got: Vec<_> = r
                    .logs(filter)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|l| (l.block_number, l.log_index, l.log))
                    .collect();
                let expected = fixture.expected_logs(filter);
                assert_eq!(got, expected, "filter {filter:?}");
            }
            assert_eq!(
                fixture.expected_logs(&filters[2]).len(),
                2,
                "topic 1 = 10 matches both logs of block 10"
            );
            assert!(
                fixture.expected_logs(&filters[4]).is_empty(),
                "disjoint filter matches nothing"
            );

            let request = r.begin().await.unwrap();
            let candidates = r.log_candidates_in(&request, &filters[0]).await.unwrap();
            // Posting algebra per block: some log from c0 and some log with topic0 e0, not
            // necessarily the same log.
            let oracle: Vec<u64> = fixture.blocks[1..32]
                .iter()
                .filter(|b| {
                    let logs = || b.receipts.iter().flat_map(|r| r.as_receipt().logs.iter());
                    logs().any(|l| l.address == c0)
                        && logs().any(|l| l.topics().first() == Some(&e0))
                })
                .map(BlockData::number)
                .collect();
            assert_eq!(candidates, oracle, "exact candidates from the fixture's logs");
            for false_positive in [5, 12, 19, 26] {
                assert!(
                    candidates.contains(&false_positive),
                    "block {false_positive} is an index candidate"
                );
                assert!(
                    !fixture
                        .expected_logs(&filters[0])
                        .iter()
                        .any(|(n, _, _)| *n == false_positive),
                    "block {false_positive} has no matching log"
                );
            }
            assert_eq!(
                r.log_candidates_in(&request, &filters[3]).await.unwrap(),
                (1..=31).collect::<Vec<_>>(),
                "wildcard candidates are blocks with a non-empty bloom"
            );
            let logs = r.logs(&filters[2]).await.unwrap();
            assert_eq!(
                logs[0].transaction_hash,
                fixture.blocks[10].body.transactions[1].tx_hash(),
                "tx hash"
            );
            assert_eq!(
                (logs[0].transaction_index, logs[1].transaction_index),
                (1, 2),
                "tx indexes"
            );
            assert_eq!(logs[0].block_hash, fixture.blocks[10].hash(), "block hash");

            let wide = LogFilter {
                addresses: (0..101u8).map(Address::with_last_byte).collect(),
                ..filters[1].clone()
            };
            assert!(
                matches!(r.logs(&wide).await, Err(ArchiveError::LimitExceeded { .. })),
                "101 alternatives"
            );
            let tight = ArchiveReader {
                limits: ReaderLimits { max_log_candidates: 5, ..ReaderLimits::default() },
                ..reader(archive.clone(), FixtureNode::new(Arc::clone(&fixture))).await
            };
            assert!(
                matches!(tight.logs(&filters[3]).await, Err(ArchiveError::LimitExceeded { .. })),
                "candidate limit"
            );
            assert!(
                matches!(tight.logs(&filters[0]).await, Err(ArchiveError::LimitExceeded { .. })),
                "index candidate limit"
            );
            let above = LogFilter { to: 32, ..filters[0].clone() };
            assert_eq!(
                r.logs(&above).await.unwrap_err(),
                ArchiveError::NotArchived { block: 32, highest: Some(31) },
                "to above H"
            );
        })
        .await;
    }

    /// A2 / B9: a request that resolved its snapshot and *successfully* read a block before a
    /// prune has its answer discarded at `conclude`; a request that read after the prune fails
    /// with `Pruned` too; a fresh request is refused up front.
    #[tokio::test(flavor = "multi_thread")]
    async fn paused_reader_across_prune() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, Some(1));
            let archive = sim.archive("t-paused/", &config).await;
            let mut p =
                publisher(archive.clone(), FixtureNode::new(Arc::clone(&fixture)), config).await;
            p.options.prune_grace_segments = 1;
            for segment in 0..2 {
                p.publish_segment(segment).await.unwrap();
            }
            let r = reader(archive.clone(), FixtureNode::new(Arc::clone(&fixture))).await;
            let request = r.begin().await.unwrap();
            assert_eq!(request.snapshot.map(|s| s.earliest_segment), Some(1), "E = 1 at start");
            let answer = r.block_in(&request, 9).await;
            assert_eq!(
                answer.as_ref().map(|b| b.hash),
                Ok(fixture.blocks[9].hash()),
                "read succeeds before the prune"
            );
            let late = r.begin().await.unwrap();
            for segment in 2..4 {
                p.publish_segment(segment).await.unwrap();
            }
            assert_eq!(
                archive.prune(&config, Some(3), 1).await.unwrap(),
                Some(2),
                "segments below 2 pruned"
            );
            assert_eq!(
                r.conclude(&request, answer).await.unwrap_err(),
                ArchiveError::Pruned { block: 9, earliest: 24 },
                "successful answer discarded"
            );
            let result = r.block_in(&late, 9).await;
            assert!(result.is_err(), "rows are gone");
            assert_eq!(
                r.conclude(&late, result).await.unwrap_err(),
                ArchiveError::Pruned { block: 9, earliest: 24 },
                "paused request"
            );
            assert_eq!(
                r.block(9).await.unwrap_err(),
                ArchiveError::Pruned { block: 9, earliest: 24 },
                "fresh request"
            );
            assert_eq!(
                r.block(24).await.unwrap().hash,
                fixture.blocks[24].hash(),
                "retained block"
            );
        })
        .await;
    }

    /// B3: a block or transaction hash whose locator a prune deleted after `begin` is a
    /// `Pruned` error, not a successful miss; an unknown hash in an unpruned window is `None`.
    #[tokio::test(flavor = "multi_thread")]
    async fn locator_miss_after_prune_is_rejected() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, Some(1));
            let archive = sim.archive("t-locator/", &config).await;
            let mut p =
                publisher(archive.clone(), FixtureNode::new(Arc::clone(&fixture)), config).await;
            p.options.prune_grace_segments = 1;
            for segment in 0..2 {
                p.publish_segment(segment).await.unwrap();
            }
            let r = reader(archive.clone(), FixtureNode::new(Arc::clone(&fixture))).await;
            let block_hash = fixture.blocks[9].hash();
            let tx_hash = fixture.blocks[9].body.transactions[1].tx_hash();
            assert_eq!(
                r.block_number_by_hash(block_hash).await,
                Ok(Some(9)),
                "the block hash resolves before the prune"
            );
            assert!(
                r.transaction_by_hash(tx_hash).await.is_ok_and(|tx| tx.is_some()),
                "the transaction hash resolves before the prune"
            );
            let block_request = r.begin().await.unwrap();
            let tx_request = r.begin().await.unwrap();
            let unknown = r.begin().await.unwrap();
            assert_eq!(
                r.conclude(
                    &unknown,
                    r.block_number_by_hash_in(&unknown, B256::repeat_byte(9)).await
                )
                .await,
                Ok(None),
                "unknown hash before any prune is a miss"
            );
            for segment in 2..4 {
                p.publish_segment(segment).await.unwrap();
            }
            assert_eq!(
                archive.prune(&config, Some(3), 1).await.unwrap(),
                Some(2),
                "segments below 2 pruned"
            );
            let rows = dump(archive.store.as_ref()).await;
            for (key, what) in [
                (ArchiveKey::block_hash(block_hash, 1), "block"),
                (ArchiveKey::tx_hash(tx_hash, 1), "transaction"),
            ] {
                assert!(!rows.iter().any(|(k, _)| *k == key), "the {what} locator row is deleted");
            }
            let block = r.block_number_by_hash_in(&block_request, block_hash).await;
            assert_eq!(block, Ok(None), "the locator range finds nothing");
            assert_eq!(
                r.conclude(&block_request, block).await,
                Err(ArchiveError::Pruned { block: 8, earliest: 24 }),
                "block hash miss after prune rejected"
            );
            let tx = r.transaction_by_hash_in(&tx_request, tx_hash).await;
            assert_eq!(tx, Ok(None), "the tx locator range finds nothing");
            assert_eq!(
                r.conclude(&tx_request, tx).await,
                Err(ArchiveError::Pruned { block: 8, earliest: 24 }),
                "tx hash miss after prune rejected"
            );
        })
        .await;
    }

    /// B8: the wildcard candidate cap counts candidates, not scanned headers, so a sparse
    /// range longer than the cap is served while a dense one is refused.
    #[tokio::test(flavor = "multi_thread")]
    async fn wildcard_cap_counts_candidates() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t-wild/").await;
            let tight = ArchiveReader {
                limits: ReaderLimits { max_log_candidates: 1, ..ReaderLimits::default() },
                ..reader(archive.clone(), FixtureNode::new(Arc::clone(&fixture))).await
            };
            let sparse =
                LogFilter { from: 0, to: 1, addresses: vec![], topics: Default::default() };
            assert_eq!(fixture.blocks[0].header.logs_bloom, Bloom::ZERO, "genesis has no logs");
            let logs = tight.logs(&sparse).await.unwrap();
            assert_eq!(
                logs.len(),
                2,
                "two logs of block 1 over a two-block range with one candidate"
            );
            assert!(logs.iter().all(|l| l.block_number == 1), "both from block 1");
            let dense = LogFilter { from: 1, to: 2, ..sparse };
            assert!(
                matches!(tight.logs(&dense).await, Err(ArchiveError::LimitExceeded { .. })),
                "two candidates exceed one"
            );
        })
        .await;
    }

    /// M2: reading log candidates in chunks of 1, 3 or [`LOG_BLOCKS_PER_READ`] blocks gives
    /// the same logs as the fixture oracle, and each `get_many` holds at most one chunk.
    #[tokio::test(flavor = "multi_thread")]
    async fn chunked_logs_match_the_whole_read() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t-chunk/").await;
            let faulty = Arc::new(FaultyStore::new(Arc::clone(&archive.store), vec![]));
            let r = reader(
                ExowareArchive::new(Arc::clone(&faulty)),
                FixtureNode::new(Arc::clone(&fixture)),
            )
            .await;
            let filter =
                LogFilter { from: 0, to: 31, addresses: vec![], topics: Default::default() };
            let expected = fixture.expected_logs(&filter);
            assert!(expected.len() > 3, "the wildcard filter matches logs in many blocks");
            let request = r.begin().await.unwrap();
            let candidates = r.log_candidates_in(&request, &filter).await.unwrap();
            assert_eq!(
                candidates,
                fixture.blocks[1..32]
                    .iter()
                    .filter(|b| b.header.logs_bloom != Bloom::ZERO)
                    .map(BlockData::number)
                    .collect::<Vec<_>>(),
                "wildcard candidates are the fixture's blocks with logs"
            );
            for chunk in [1, 3, LOG_BLOCKS_PER_READ] {
                faulty.take_get_many();
                let logs = r.logs_in_chunks(&request, &filter, None, chunk).await.unwrap();
                let got: Vec<_> =
                    logs.iter().map(|l| (l.block_number, l.log_index, l.log.clone())).collect();
                assert_eq!(got, expected, "chunks of {chunk} blocks give the oracle's logs");
                // Three rows (header, body, receipts) per candidate, one get_many per chunk.
                let sizes: Vec<usize> =
                    candidates.chunks(chunk).map(|blocks| 3 * blocks.len()).collect();
                assert_eq!(
                    faulty.take_get_many(),
                    sizes,
                    "get_many sizes, in order, for chunks of {chunk}"
                );
            }
            let full = r.logs_in(&request, &filter, None).await.unwrap();
            let one = r.logs_in_chunks(&request, &filter, None, 1).await.unwrap();
            assert_eq!(full, one, "default chunking equals block-by-block reads, field for field");
            assert_eq!(r.conclude(&request, Ok(())).await, Ok(()), "request concludes");
        })
        .await;
    }

    /// M2: with `max_logs`, reading stops after the chunk whose logs crossed the cap and
    /// reports the block of the first log past it; a cap the query fits in changes nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn log_cap_stops_after_the_crossing_chunk() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t-cap/").await;
            let faulty = Arc::new(FaultyStore::new(Arc::clone(&archive.store), vec![]));
            let r = reader(
                ExowareArchive::new(Arc::clone(&faulty)),
                FixtureNode::new(Arc::clone(&fixture)),
            )
            .await;
            let filter =
                LogFilter { from: 0, to: 31, addresses: vec![], topics: Default::default() };
            let expected = fixture.expected_logs(&filter);
            let request = r.begin().await.unwrap();
            let candidates = r.log_candidates_in(&request, &filter).await.unwrap();
            let chunk = 4;
            let max = 3;
            let crossing = expected[max].0;
            let crossing_chunk =
                candidates.iter().position(|n| *n == crossing).expect("crossing is a candidate")
                    / chunk;
            assert!(
                crossing_chunk + 1 < candidates.len().div_ceil(chunk),
                "chunks remain after the crossing one"
            );
            faulty.take_get_many();
            assert_eq!(
                r.logs_in_chunks(&request, &filter, Some(max), chunk).await,
                Err(ArchiveError::TooManyLogs { max, crossing }),
                "the cap error names the block of log {max}"
            );
            assert_eq!(
                faulty.take_get_many().len(),
                crossing_chunk + 1,
                "no get_many after the crossing chunk"
            );
            let fits =
                r.logs_in_chunks(&request, &filter, Some(expected.len()), chunk).await.unwrap();
            assert_eq!(
                fits.into_iter().map(|l| (l.block_number, l.log_index, l.log)).collect::<Vec<_>>(),
                expected,
                "a cap equal to the match count returns every log"
            );
            assert_eq!(
                faulty.take_get_many().len(),
                candidates.len().div_ceil(chunk),
                "every chunk read under a fitting cap"
            );
            assert_eq!(
                r.logs_in_chunks(&request, &filter, Some(0), chunk).await,
                Err(ArchiveError::TooManyLogs { max: 0, crossing: expected[0].0 }),
                "a zero cap fails at the first matching block"
            );
        })
        .await;
    }

    /// B2: a Regolith-window receipts row whose only change is a deposit nonce passes the
    /// receipt root but is rejected by the reader's changeset check.
    #[tokio::test(flavor = "multi_thread")]
    async fn regolith_nonce_corruption_is_rejected_on_read() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t-nonce/").await;
            let r = reader(archive.clone(), FixtureNode::new(Arc::clone(&fixture))).await;
            assert_eq!(
                r.block(5).await.unwrap().receipts,
                fixture.blocks[5].receipts,
                "intact block reads"
            );
            let mut receipts = fixture.blocks[5].receipts.clone();
            match &mut receipts[0] {
                BaseReceipt::Deposit(deposit) => deposit.deposit_nonce = Some(99),
                other => panic!("receipt 0 is a deposit, got {other:?}"),
            }
            archive
                .store
                .put(&[(
                    ArchiveKey::block(Family::Receipts, 5),
                    Bytes::from(BlockCodec::encode_receipts(&receipts)),
                )])
                .await
                .unwrap();
            assert!(
                matches!(
                    r.block(5).await,
                    Err(ArchiveError::Unavailable { family: Family::Receipts, .. })
                ),
                "nonce-only corruption rejected"
            );
        })
        .await;
    }

    /// Every account and slot the fixture ever holds, plus one absent account.
    fn every_key(fixture: &ChainFixture) -> (Vec<Address>, Vec<(Address, B256)>) {
        let mut accounts = std::collections::BTreeSet::new();
        let mut slots = std::collections::BTreeSet::new();
        for state in &fixture.states {
            accounts.extend(state.accounts.keys().copied());
            slots.extend(state.storage.keys().copied());
        }
        accounts.insert(Address::with_last_byte(0x99));
        (accounts.into_iter().collect(), slots.into_iter().collect())
    }

    /// E1: at every base block of a published archive (H = 31), every account and slot the
    /// fixture holds reads the same through the prefetched window as through the point path,
    /// and both equal the fixture's state. This covers keys changed twice in the window (the
    /// earliest change wins), accounts created in the window (a `None` before-value is a
    /// hit), zero slots, keys first changed right after the window (block 31 for base 22,
    /// whose window ends at 30), and keys unchanged up to H (the node at H).
    #[tokio::test(flavor = "multi_thread")]
    async fn prefetched_reads_match_the_point_path() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t-prefetch/").await;
            let r = reader(archive.clone(), FixtureNode::new(Arc::clone(&fixture))).await;
            let (accounts, slots) = every_key(&fixture);
            for base in 0..=31u64 {
                let request = r.begin().await.unwrap();
                let state = r.prefetch_in(&request, base, DEFAULT_PREFETCH_BYTES).await;
                let frontier = (base + PREFETCH_BLOCKS).min(31);
                assert_eq!(state.accounts.frontier, frontier, "base {base}: account frontier");
                assert_eq!(state.storage.frontier, frontier, "base {base}: storage frontier");
                let expected = &fixture.states[base as usize];
                for address in &accounts {
                    let cached = r.account_at_cached(&request, &state, *address).await.unwrap();
                    let point = r.account_at_in(&request, *address, base).await.unwrap();
                    assert_eq!(
                        cached, point,
                        "base {base}: account {address} matches the point path"
                    );
                    assert_eq!(
                        cached,
                        expected.accounts.get(address).copied(),
                        "base {base}: account {address}"
                    );
                }
                for (address, slot) in &slots {
                    let cached =
                        r.storage_at_cached(&request, &state, *address, *slot).await.unwrap();
                    let point = r.storage_at_in(&request, *address, *slot, base).await.unwrap();
                    assert_eq!(
                        cached, point,
                        "base {base}: slot {address} {slot} matches the point path"
                    );
                    assert_eq!(
                        cached,
                        expected.storage.get(&(*address, *slot)).copied().unwrap_or_default(),
                        "base {base}: slot {address} {slot}"
                    );
                }
                r.conclude(&request, Ok(())).await.unwrap();
            }
            let request = r.begin().await.unwrap();
            let state = r.prefetch_in(&request, 22, DEFAULT_PREFETCH_BYTES).await;
            assert!(
                !state.accounts.values.contains_key(&fixture.sparse),
                "the sparse account first changes after base 22 at 31, past the window 23..=30"
            );
            let state = r.prefetch_in(&request, 7, DEFAULT_PREFETCH_BYTES).await;
            assert_eq!(
                state.accounts.values.get(&fixture.sparse),
                Some(&None),
                "the sparse account is created at 8: a present entry with no before-value"
            );
            assert_eq!(
                state.accounts.values.get(&fixture.recipient),
                Some(&fixture.states[7].accounts.get(&fixture.recipient).copied()),
                "the recipient changes in every block: the earliest row of the window wins"
            );
        })
        .await;
    }

    /// E1: a cached read holds its base block to the archived range exactly as the point path
    /// does: past the archive head both refuse with the same error, even for a key the
    /// window would answer.
    #[tokio::test(flavor = "multi_thread")]
    async fn cached_reads_check_the_base_block() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t-prefetch-range/").await;
            let r = reader(archive, FixtureNode::new(Arc::clone(&fixture))).await;
            let request = r.begin().await.unwrap();
            let mut state = ExecutionState::unprefetched(32, DEFAULT_PREFETCH_BYTES);
            state.accounts.values.insert(fixture.recipient, None);
            state.storage.values.insert((fixture.contracts[0], SPARSE_SLOT), U256::ZERO);
            let expected = Err(ArchiveError::NotArchived { block: 32, highest: Some(31) });
            assert_eq!(
                r.account_at_in(&request, fixture.recipient, 32).await,
                expected,
                "the point path refuses a base past H"
            );
            assert_eq!(
                r.account_at_cached(&request, &state, fixture.recipient).await,
                expected,
                "the cached account read refuses it too, before the window"
            );
            assert_eq!(
                r.storage_at_cached(&request, &state, fixture.contracts[0], SPARSE_SLOT).await,
                expected.map(|_: Option<AccountInfo>| U256::ZERO),
                "the cached storage read refuses it too, before the window"
            );
        })
        .await;
    }

    /// E6: exact store calls of one execution. Prefetching is two bounded ranges; a window
    /// hit is free; a miss is the posting range plus one row read, and a second key of the
    /// same row reuses it; a key unchanged up to H is one posting range and the node, whose
    /// hash at H is checked once. The point path pays a posting range and a row read per
    /// changed key, and a hash check per node read.
    #[tokio::test(flavor = "multi_thread")]
    async fn prefetched_reads_make_exact_store_calls() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t-prefetch-calls/").await;
            let faulty = Arc::new(FaultyStore::new(Arc::clone(&archive.store), vec![]));
            let r = reader(
                ExowareArchive::new(Arc::clone(&faulty)),
                FixtureNode::new(Arc::clone(&fixture)),
            )
            .await;
            let take = |faulty: &FaultyStore<ExowareStore>| {
                (faulty.take_gets().len(), faulty.take_ranges().len(), faulty.take_get_many().len())
            };
            take(&faulty);
            let base = 2;
            let request = r.begin().await.unwrap();
            assert_eq!(take(&faulty), (0, 1, 0), "begin reads the highest marker");
            let state = r.prefetch_in(&request, base, DEFAULT_PREFETCH_BYTES).await;
            assert_eq!(take(&faulty), (0, 2, 0), "one bounded range per family");
            // Changes in 3..=10: hits.
            let hit = r.account_at_cached(&request, &state, fixture.recipient).await.unwrap();
            assert_eq!(hit, fixture.states[2].accounts.get(&fixture.recipient).copied(), "hit");
            assert_eq!(take(&faulty), (0, 0, 0), "a window hit makes no store call");
            // The sparse slot first changes at 8, inside the window 3..=10: a hit too.
            let slot = r
                .storage_at_cached(&request, &state, fixture.contracts[1], SPARSE_SLOT)
                .await
                .unwrap();
            assert_eq!(slot, U256::ZERO, "sparse slot before its first write");
            assert_eq!(take(&faulty), (0, 0, 0), "a storage window hit makes no store call");
            let state = ExecutionState::unprefetched(11, DEFAULT_PREFETCH_BYTES);
            let a = r
                .storage_at_cached(&request, &state, fixture.contracts[1], SPARSE_SLOT)
                .await
                .unwrap();
            assert_eq!(a, U256::from(8), "point path through the cache");
            assert_eq!(take(&faulty), (1, 1, 0), "a miss is a posting range and one row read");
            let b = r.account_at_cached(&request, &state, fixture.sparse).await.unwrap();
            assert_eq!(
                b,
                fixture.states[11].accounts.get(&fixture.sparse).copied(),
                "account miss"
            );
            assert_eq!(take(&faulty), (1, 1, 0), "the account row is another family's row");
            let again = r.account_at_cached(&request, &state, fixture.depositor).await.unwrap();
            assert_eq!(
                again,
                fixture.states[11].accounts.get(&fixture.depositor).copied(),
                "same row"
            );
            assert_eq!(
                take(&faulty),
                (0, 1, 0),
                "the depositor's first change (12) reuses the cached row"
            );
            let absent = Address::with_last_byte(0x99);
            for _ in 0..2 {
                assert_eq!(
                    r.account_at_cached(&request, &state, absent).await.unwrap(),
                    None,
                    "absent"
                );
            }
            assert_eq!(take(&faulty), (0, 2, 0), "a key unchanged up to H is one posting range");
            for _ in 0..2 {
                assert_eq!(r.account_at_in(&request, absent, 11).await.unwrap(), None, "absent");
            }
            assert_eq!(take(&faulty), (0, 2, 0), "the point path reads one posting range too");
            let point = r.account_at_in(&request, fixture.depositor, 11).await.unwrap();
            assert_eq!(point, again, "point path");
            assert_eq!(take(&faulty), (1, 1, 0), "the point path reads the row again");
            r.conclude(&request, Ok(())).await.unwrap();
            assert_eq!(take(&faulty), (0, 0, 0), "without retention, conclude rereads nothing");
        })
        .await;
    }

    /// E1 / E4: a corrupt, missing or over-budget row ends the window without failing the
    /// execution. Keys it might hold take the point path and see exactly the point path's
    /// answer or error; unrelated keys are still answered.
    #[tokio::test(flavor = "multi_thread")]
    async fn bad_speculative_rows_end_the_window() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t-prefetch-bad/").await;
            // Copy every row but block 5's account changes into a second namespace, and corrupt
            // block 4's storage changes there.
            let missing = sim.store("t-prefetch-missing/");
            let rows: Vec<(Bytes, Bytes)> = dump(archive.store.as_ref())
                .await
                .into_iter()
                .filter(|(key, _)| *key != ArchiveKey::block(Family::AccountChanges, 5))
                .map(|(key, value)| {
                    if key == ArchiveKey::block(Family::StorageChanges, 4) {
                        (key, Bytes::from_static(b"corrupt"))
                    } else {
                        (key, value)
                    }
                })
                .collect();
            for chunk in rows.chunks(64) {
                missing.put(chunk).await.unwrap();
            }
            let r =
                reader(ExowareArchive::new(missing), FixtureNode::new(Arc::clone(&fixture))).await;
            let request = r.begin().await.unwrap();
            let state = r.prefetch_in(&request, 2, DEFAULT_PREFETCH_BYTES).await;
            assert_eq!(
                state.accounts.frontier, 4,
                "the missing row of block 5 ends the account window"
            );
            assert_eq!(
                state.storage.frontier, 3,
                "the corrupt row of block 4 ends the storage window"
            );
            // The recipient changes at 3, inside the window; the depositor too.
            assert_eq!(
                r.account_at_cached(&request, &state, fixture.recipient).await.unwrap(),
                fixture.states[2].accounts.get(&fixture.recipient).copied(),
                "a key in the admitted prefix is answered"
            );
            // Base 4: the depositor's first change is block 5, whose row is missing.
            let state = r.prefetch_in(&request, 4, DEFAULT_PREFETCH_BYTES).await;
            assert_eq!(state.accounts.frontier, 4, "nothing past the missing row is admitted");
            let cached = r.account_at_cached(&request, &state, fixture.depositor).await;
            let point = r.account_at_in(&request, fixture.depositor, 4).await;
            assert_eq!(
                cached,
                Err(ArchiveError::unavailable(
                    Family::AccountChanges,
                    "row for block 5 is missing"
                )),
                "a key whose change row is missing fails as on the point path"
            );
            assert_eq!(cached, point, "identical to the point path");
            let slot = (fixture.contracts[0], B256::from(U256::from(4u64 % 3)));
            let state = r.prefetch_in(&request, 3, DEFAULT_PREFETCH_BYTES).await;
            assert_eq!(
                state.storage.frontier, 3,
                "the corrupt row ends the storage window at once"
            );
            let cached = r.storage_at_cached(&request, &state, slot.0, slot.1).await;
            assert!(
                matches!(
                    &cached,
                    Err(ArchiveError::Unavailable { family: Family::StorageChanges, .. })
                ),
                "a key whose change row is corrupt fails, got {cached:?}"
            );
            assert_eq!(
                cached,
                r.storage_at_in(&request, slot.0, slot.1, 3).await,
                "identical to the point path"
            );

            let (fixture, archive) = published(&sim, "t-prefetch-budget/").await;
            let r = reader(archive, FixtureNode::new(Arc::clone(&fixture))).await;
            let request = r.begin().await.unwrap();
            let none = r.prefetch_in(&request, 2, 0).await;
            assert_eq!(
                (none.accounts.frontier, none.storage.frontier),
                (2, 2),
                "budget 0 prefetches nothing"
            );
            let full = r.prefetch_in(&request, 2, DEFAULT_PREFETCH_BYTES).await;
            let budget = full.window_bytes() / 2;
            let small = r.prefetch_in(&request, 2, budget).await;
            assert!(
                small.accounts.frontier + small.storage.frontier < 2 * 10,
                "half the bytes of the full window admit fewer blocks"
            );
            assert!(
                small.window_bytes() <= budget,
                "the window stays within its budget ({} > {budget})",
                small.window_bytes()
            );
            let (accounts, slots) = every_key(&fixture);
            for address in &accounts {
                assert_eq!(
                    r.account_at_cached(&request, &small, *address).await.unwrap(),
                    fixture.states[2].accounts.get(address).copied(),
                    "small window: account {address}"
                );
            }
            for (address, slot) in &slots {
                assert_eq!(
                    r.storage_at_cached(&request, &small, *address, *slot).await.unwrap(),
                    fixture.states[2].storage.get(&(*address, *slot)).copied().unwrap_or_default(),
                    "small window: slot {address} {slot}"
                );
            }
        })
        .await;
    }

    /// E5: with retention, a row the execution cached is still refused once the window moved
    /// past it, while the row still exists physically: the read is served from the cache, and
    /// `conclude` rereads the marker and fails with `Pruned`.
    #[tokio::test(flavor = "multi_thread")]
    async fn cached_rows_are_refused_once_logically_pruned() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture.config(TEST_N, 0, Some(2));
            let archive = sim.archive("t-prefetch-pruned/", &config).await;
            let p =
                publisher(archive.clone(), FixtureNode::new(Arc::clone(&fixture)), config).await;
            for segment in 0..2 {
                p.publish_segment(segment).await.unwrap();
            }
            let faulty = Arc::new(FaultyStore::new(Arc::clone(&archive.store), vec![]));
            let r = reader(
                ExowareArchive::new(Arc::clone(&faulty)),
                FixtureNode::new(Arc::clone(&fixture)),
            )
            .await;
            let request = r.begin().await.unwrap();
            let state = ExecutionState::unprefetched(9, DEFAULT_PREFETCH_BYTES);
            let first = r.account_at_cached(&request, &state, fixture.depositor).await.unwrap();
            assert_eq!(
                first,
                fixture.states[9].accounts.get(&fixture.depositor).copied(),
                "read before the move"
            );
            for segment in 2..4 {
                p.publish_segment(segment).await.unwrap();
            }
            let row = ArchiveKey::block(Family::AccountChanges, 10);
            assert!(
                archive.store.session().get(&row).await.unwrap().is_some(),
                "the row still exists physically"
            );
            faulty.take_gets();
            let again = r.account_at_cached(&request, &state, fixture.depositor).await.unwrap();
            assert_eq!(again, first, "the cached row still answers");
            assert_eq!(faulty.take_gets(), Vec::<Bytes>::new(), "served from the row cache");
            assert_eq!(
                r.conclude(&request, Ok(again)).await,
                Err(ArchiveError::Pruned { block: 9, earliest: 16 }),
                "the logically pruned answer is refused at conclude"
            );
        })
        .await;
    }
}
