//! Upstream full-node pool management, non-blocking status probes, and multi-node `--quorum`.
//!
//! Manages deduplicated upstream endpoints, round-robin preference, failure cooldowns (a passing
//! `/v1/export/status` never clears cooldown), `FuturesUnordered` status/finality/availability
//! probing with straggler grace, pre-provision chain-identity verification, and `N`-way tip
//! header-hash quorum (T10 in `EXOWARE_ARCHIVE_THREAT_MODEL.md`).

use std::{
    collections::{HashMap, HashSet},
    fmt,
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use alloy_consensus::Header;
use alloy_primitives::B256;
use base_archive::{ArchiveDomain, ArchiveError, BlockData, BlockVerifier, LocalAvailability};
use futures::stream::{FuturesUnordered, StreamExt};
use http::Method;
use reqwest::Url;
use tracing::warn;

use super::{
    DEFAULT_EXPORT_CONNECTIONS_PER_NODE, DEFAULT_EXPORT_REQUEST_TIMEOUT, DEFAULT_UPSTREAM_COOLDOWN,
    ExportHttpClient,
};
use crate::{
    BearerToken, BlockCodec, BlockRequest, DEFAULT_MAX_EXPORT_BLOCKS_PER_REQUEST,
    DEFAULT_MAX_RESPONSE_BYTES, ExowareStore, ExportHeaderResponse, ExportStatusResponse,
    MAX_EXPORT_BLOCKS_PER_REQUEST, ROUTE_EXPORT_HEADER, ROUTE_EXPORT_STATUS,
};

/// Runtime options for [`RemoteBlockSource`].
#[derive(Clone)]
pub struct RemoteBlockSourceOptions {
    /// Per-request timeout when talking to an upstream full node.
    pub timeout: Duration,
    /// Hard client-side cap on any single upstream HTTP response body in bytes.
    pub max_response_bytes: usize,
    /// Maximum consecutive blocks requested per [`ROUTE_EXPORT_BLOCKS`] call.
    pub max_blocks_per_request: u64,
    /// Balanced HTTP/2 connections opened per upstream full node (`1..=16`).
    pub connections_per_node: usize,
    /// Minimum number of distinct upstream full nodes that must agree on each batch's terminal
    /// canonical block hash (`1..=upstreams.len()`).
    pub quorum: usize,
    /// Duration an upstream node is deprioritized after transport, auth, identity, or
    /// verification failure.
    pub cooldown: Duration,
    /// Allow plaintext `http://` to non-loopback hosts (only safe over an encrypted tunnel).
    pub allow_insecure_http: bool,
    /// Optional shared Bearer token sent as `Authorization: Bearer <token>`.
    pub auth_token: Option<BearerToken>,
    /// Optional PEM root CA certificate bundle for verifying private TLS upstream full nodes.
    pub ca_cert_pem: Option<Vec<u8>>,
}

impl fmt::Debug for RemoteBlockSourceOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteBlockSourceOptions")
            .field("timeout", &self.timeout)
            .field("max_response_bytes", &self.max_response_bytes)
            .field("max_blocks_per_request", &self.max_blocks_per_request)
            .field("connections_per_node", &self.connections_per_node)
            .field("quorum", &self.quorum)
            .field("cooldown", &self.cooldown)
            .field("allow_insecure_http", &self.allow_insecure_http)
            .field("auth_token", &self.auth_token)
            .field("ca_cert_pem", &self.ca_cert_pem.as_ref().map(|_| "<pem>"))
            .finish()
    }
}

impl Default for RemoteBlockSourceOptions {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_EXPORT_REQUEST_TIMEOUT,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            max_blocks_per_request: DEFAULT_MAX_EXPORT_BLOCKS_PER_REQUEST,
            connections_per_node: DEFAULT_EXPORT_CONNECTIONS_PER_NODE,
            quorum: 1,
            cooldown: DEFAULT_UPSTREAM_COOLDOWN,
            allow_insecure_http: false,
            auth_token: None,
            ca_cert_pem: None,
        }
    }
}

/// One upstream full node in a [`RemoteBlockSource`] pool.
#[derive(Debug)]
pub struct UpstreamNode {
    /// Normalized redacted endpoint label for diagnostics (never carries credentials).
    pub label: String,
    /// Hardened HTTP/2 client pool targeting this node's export server.
    pub client: ExportHttpClient,
    /// Whether `/v1/export/status` has confirmed matching `(chain_id, genesis_hash)`.
    pub verified_identity: AtomicBool,
    /// Timestamp until which this node is deprioritized behind healthy peers.
    pub cooldown_until: Mutex<Option<Instant>>,
}

/// Pooled HTTP/2 [`BlockSource`] reading verified finalized blocks and changesets from one or more
/// upstream full nodes with automatic failover, round-robin rotation, and optional hash quorum.
pub struct RemoteBlockSource {
    /// Configured upstream full nodes (at least one, deduplicated by normalized endpoint).
    pub upstreams: Vec<UpstreamNode>,
    /// Rotating starting index across healthy upstreams.
    pub preferred: AtomicUsize,
    /// Canonical body, receipt, sender, and Regolith deposit-nonce verifier.
    pub verifier: BlockVerifier,
    /// Expected chain ID checked against every upstream's `/v1/export/status`.
    pub chain_id: u64,
    /// Expected genesis hash checked against every upstream's `/v1/export/status` and block 0.
    pub genesis_hash: B256,
    /// Transport, batching, quorum, and failover options.
    pub options: RemoteBlockSourceOptions,
    /// Single-entry cache of the most recently fetched verified single block so sequential
    /// per-field [`BlockSource`] calls (`header`, `body`, `receipts`, `senders`, changesets) for
    /// the same block share one upstream fetch and snapshot.
    pub single_block_cache: Mutex<Option<BlockData>>,
}

impl fmt::Debug for RemoteBlockSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteBlockSource")
            .field("upstreams", &self.upstreams.len())
            .field("chain_id", &self.chain_id)
            .field("genesis_hash", &self.genesis_hash)
            .field("options", &self.options)
            .finish()
    }
}

/// Mutable accumulator for concurrent `/v1/export/header` quorum probes.
#[derive(Debug, Default)]
pub struct QuorumHeaderProbe {
    /// Agreement counts and first seen header per block hash.
    pub counts: HashMap<B256, (usize, Header)>,
    /// Number of upstream probes that reported `NotArchived`.
    pub not_archived: usize,
    /// Highest archived/finalized block reported across `NotArchived` responses.
    pub highest_seen: Option<u64>,
    /// Most recent error returned by a non-matching upstream probe.
    pub last_err: Option<ArchiveError>,
}

impl RemoteBlockSource {
    /// Connects to a pool of one or more upstream full-node export endpoints.
    pub fn connect(
        urls: &[String],
        verifier: BlockVerifier,
        chain_id: u64,
        genesis_hash: B256,
        options: RemoteBlockSourceOptions,
    ) -> Result<Self, ArchiveError> {
        if urls.is_empty() {
            return Err(ArchiveError::InvalidConfig {
                reason: "at least one --source-url is required".to_string(),
            });
        }
        if options.quorum == 0 || options.quorum > urls.len() {
            return Err(ArchiveError::InvalidConfig {
                reason: format!(
                    "quorum {} must be between 1 and the number of unique source URLs ({})",
                    options.quorum,
                    urls.len()
                ),
            });
        }
        if options.max_blocks_per_request == 0
            || options.max_blocks_per_request > MAX_EXPORT_BLOCKS_PER_REQUEST
        {
            return Err(ArchiveError::InvalidConfig {
                reason: format!(
                    "max_blocks_per_request {} must be in 1..={MAX_EXPORT_BLOCKS_PER_REQUEST}",
                    options.max_blocks_per_request
                ),
            });
        }
        if options.max_response_bytes == 0 {
            return Err(ArchiveError::InvalidConfig {
                reason: "max_response_bytes must be greater than 0".to_string(),
            });
        }

        let mut seen = HashSet::with_capacity(urls.len());
        let mut upstreams = Vec::with_capacity(urls.len());
        for raw_url in urls {
            let normalized = Self::normalize_endpoint(raw_url)?;
            if !seen.insert(normalized.clone()) {
                return Err(ArchiveError::InvalidConfig {
                    reason: format!(
                        "duplicate upstream source URL {normalized}; each --source-url must be distinct"
                    ),
                });
            }
            let client = ExportHttpClient::connect(raw_url, &options)?;
            upstreams.push(UpstreamNode {
                label: normalized,
                client,
                verified_identity: AtomicBool::new(false),
                cooldown_until: Mutex::default(),
            });
        }

        Ok(Self {
            upstreams,
            preferred: AtomicUsize::new(0),
            verifier,
            chain_id,
            genesis_hash,
            options,
            single_block_cache: Mutex::default(),
        })
    }

    /// Normalizes a URL into a canonical credential-free endpoint key (`scheme://host:port/path`)
    /// for duplicate rejection and safe diagnostics.
    pub fn normalize_endpoint(raw: &str) -> Result<String, ArchiveError> {
        let parsed = Url::parse(raw).map_err(|err| ArchiveError::InvalidConfig {
            reason: format!(
                "invalid upstream source URL: {}",
                ExowareStore::redact_userinfo(&err.to_string())
            ),
        })?;
        let scheme = parsed.scheme().to_ascii_lowercase();
        let host = parsed
            .host_str()
            .ok_or_else(|| ArchiveError::InvalidConfig {
                reason: "upstream source URL is missing a host".to_string(),
            })?
            .to_ascii_lowercase();
        let port = parsed.port_or_known_default().unwrap_or(0);
        let path = parsed.path().trim_end_matches('/');
        Ok(format!("{scheme}://{host}:{port}{path}"))
    }

    /// Whether upstream `idx` is currently deprioritized in cooldown.
    pub fn is_in_cooldown(&self, idx: usize) -> bool {
        let now = Instant::now();
        self.upstreams[idx]
            .cooldown_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some_and(|until| until > now)
    }

    /// Returns upstream indices ordered with healthy nodes first (starting at [`Self::preferred`])
    /// and cooled-down nodes last as a fallback.
    pub fn candidate_order(&self) -> Vec<usize> {
        let len = self.upstreams.len();
        let start = self.preferred.load(Ordering::Relaxed) % len;
        let mut healthy = Vec::with_capacity(len);
        let mut cooled = Vec::new();
        for offset in 0..len {
            let idx = (start + offset) % len;
            if self.is_in_cooldown(idx) {
                cooled.push(idx);
            } else {
                healthy.push(idx);
            }
        }
        healthy.extend(cooled);
        healthy
    }

    /// Deprioritizes upstream `idx` for [`RemoteBlockSourceOptions::cooldown`].
    pub fn mark_unhealthy(&self, idx: usize) {
        if !self.options.cooldown.is_zero() {
            *self.upstreams[idx].cooldown_until.lock().unwrap_or_else(PoisonError::into_inner) =
                Some(Instant::now() + self.options.cooldown);
        }
    }

    /// Clears any cooldown on upstream `idx`.
    pub fn clear_unhealthy(&self, idx: usize) {
        *self.upstreams[idx].cooldown_until.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Queries `/v1/export/status` on upstream `idx` and verifies its `(chain_id, genesis_hash)`.
    pub async fn fetch_status_from(
        &self,
        idx: usize,
        deadline: Instant,
    ) -> Result<ExportStatusResponse, ArchiveError> {
        let node = &self.upstreams[idx];
        let raw = node.client.call(Method::GET, ROUTE_EXPORT_STATUS, None, deadline).await?;
        let status = ExportStatusResponse::decode(&raw)?;
        if status.chain_id != self.chain_id || status.genesis_hash != self.genesis_hash {
            node.verified_identity.store(false, Ordering::Relaxed);
            return Err(ArchiveError::LinkDisabled {
                reason: format!(
                    "upstream {} chain ({}, {}) does not match expected ({}, {})",
                    node.label,
                    status.chain_id,
                    status.genesis_hash,
                    self.chain_id,
                    self.genesis_hash
                ),
            });
        }
        node.verified_identity.store(true, Ordering::Relaxed);
        Ok(status)
    }

    /// Ensures upstream `idx` has passed chain-identity verification at least once.
    pub(super) async fn ensure_identity(
        &self,
        idx: usize,
        deadline: Instant,
    ) -> Result<(), ArchiveError> {
        if self.upstreams[idx].verified_identity.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.fetch_status_from(idx, deadline).await.map(|_| ())
    }

    /// Maximum extra time waited for remaining slower peers during `/v1/export/status` probes
    /// once enough healthy upstreams have responded.
    pub const STATUS_STRAGGLER_GRACE: Duration = Duration::from_millis(250);

    /// Partitions upstream indices into `(healthy, cooled_down)` according to active cooldowns.
    fn partition_upstreams(&self) -> (Vec<usize>, Vec<usize>) {
        let mut healthy = Vec::with_capacity(self.upstreams.len());
        let mut cooled = Vec::new();
        for idx in 0..self.upstreams.len() {
            if self.is_in_cooldown(idx) {
                cooled.push(idx);
            } else {
                healthy.push(idx);
            }
        }
        (healthy, cooled)
    }

    /// Probes `/v1/export/status` concurrently across `indices` via [`FuturesUnordered`], waiting
    /// up to [`Self::STATUS_STRAGGLER_GRACE`] for slower peers once `min_responses` succeed so
    /// blackholed nodes do not stall healthy pools while slower healthy peers still contribute.
    ///
    /// Returns `(matching_responses, mismatched_count, last_mismatch, last_err)`.
    async fn probe_statuses(
        &self,
        indices: &[usize],
        min_responses: usize,
    ) -> (Vec<(usize, ExportStatusResponse)>, usize, Option<ArchiveError>, Option<ArchiveError>)
    {
        let deadline = Instant::now() + self.options.timeout;
        let grace = Self::STATUS_STRAGGLER_GRACE.min(self.options.timeout);
        let mut probes: FuturesUnordered<_> = indices
            .iter()
            .copied()
            .map(|idx| async move { (idx, self.fetch_status_from(idx, deadline).await) })
            .collect();
        let mut ok = Vec::with_capacity(indices.len());
        let mut mismatched = 0usize;
        let mut last_mismatch = None;
        let mut last_err = None;
        let mut grace_deadline: Option<tokio::time::Instant> = None;
        loop {
            let next = match grace_deadline {
                Some(until) => match tokio::time::timeout_at(until, probes.next()).await {
                    Ok(item) => item,
                    Err(_) => break,
                },
                None => probes.next().await,
            };
            let Some((idx, res)) = next else {
                break;
            };
            match res {
                Ok(status) => {
                    ok.push((idx, status));
                    if ok.len() >= min_responses && grace_deadline.is_none() {
                        grace_deadline = Some(tokio::time::Instant::now() + grace);
                    }
                }
                Err(err @ ArchiveError::LinkDisabled { .. }) => {
                    warn!(
                        upstream = %self.upstreams[idx].label,
                        error = %err,
                        "upstream chain identity mismatch"
                    );
                    self.mark_unhealthy(idx);
                    mismatched += 1;
                    last_mismatch = Some(err);
                }
                Err(err) => {
                    warn!(
                        upstream = %self.upstreams[idx].label,
                        error = %err,
                        "upstream status check failed"
                    );
                    self.mark_unhealthy(idx);
                    last_err = Some(err);
                }
            }
        }
        (ok, mismatched, last_mismatch, last_err)
    }

    /// Verifies that at least `quorum` upstreams report matching `(chain_id, genesis_hash)`
    /// before the standalone writer provisions or opens an archive namespace.
    ///
    /// Returns a terminal [`ArchiveError::LinkDisabled`] when enough upstreams report a
    /// mismatched chain identity that `quorum` can never be satisfied by this pool, and a
    /// transient [`ArchiveError::Store`] when unreachable peers may still come online on the
    /// expected chain.
    pub async fn verify_startup_identity(&self) -> Result<(), ArchiveError> {
        let all: Vec<usize> = (0..self.upstreams.len()).collect();
        let (ok, mismatched, last_mismatch, last_err) =
            self.probe_statuses(&all, self.options.quorum).await;
        if ok.len() >= self.options.quorum {
            return Ok(());
        }
        if self.upstreams.len().saturating_sub(mismatched) < self.options.quorum {
            return Err(last_mismatch.unwrap_or_else(|| ArchiveError::LinkDisabled {
                reason: format!(
                    "upstream chain identity mismatch: {mismatched} of {} upstreams disagree with expected ({}, {})",
                    self.upstreams.len(),
                    self.chain_id,
                    self.genesis_hash
                ),
            }));
        }
        let reason =
            last_err.or(last_mismatch).map_or_else(|| "none".to_string(), |err| err.to_string());
        Err(ArchiveError::store(
            "upstream",
            format!(
                "only {} of {} required upstream nodes verified chain identity (last error: {reason})",
                ok.len(),
                self.options.quorum,
            ),
        ))
    }

    /// Queries `/v1/export/status` across the pool and returns the pool's finalized block number
    /// (highest across healthy upstreams when `quorum == 1`, or the `quorum`-th highest finalized
    /// height when `quorum >= 2`).
    ///
    /// A passing `/v1/export/status` verifies chain identity only and never clears an upstream's
    /// cooldown from a prior invalid block or header failure; non-cooled-down upstreams are
    /// queried first whenever at least `quorum` are healthy.
    pub async fn fetch_finalized(&self) -> Result<Option<u64>, ArchiveError> {
        let (healthy, cooled) = self.partition_upstreams();
        let (responses, mismatched, last_mismatch, last_err) =
            if healthy.len() >= self.options.quorum {
                let (mut ok, mut mismatched, mut last_mismatch, mut err) =
                    self.probe_statuses(&healthy, self.options.quorum).await;
                if ok.len() < self.options.quorum && !cooled.is_empty() {
                    let needed = self.options.quorum - ok.len();
                    let (extra, extra_mismatched, extra_mismatch, extra_err) =
                        self.probe_statuses(&cooled, needed).await;
                    ok.extend(extra);
                    mismatched += extra_mismatched;
                    if extra_mismatch.is_some() {
                        last_mismatch = extra_mismatch;
                    }
                    if extra_err.is_some() {
                        err = extra_err;
                    }
                }
                (ok, mismatched, last_mismatch, err)
            } else {
                let all: Vec<usize> = (0..self.upstreams.len()).collect();
                self.probe_statuses(&all, self.options.quorum).await
            };
        let mut healthy_responses = 0usize;
        let mut healthy_heights = Vec::new();
        let mut cooled_responses = 0usize;
        let mut cooled_heights = Vec::new();
        for (idx, status) in responses {
            if self.is_in_cooldown(idx) {
                cooled_responses += 1;
                if let Some(head) = status.finalized {
                    cooled_heights.push(head.number);
                }
            } else {
                healthy_responses += 1;
                if let Some(head) = status.finalized {
                    healthy_heights.push(head.number);
                }
            }
        }
        let mut finalized_heights = if healthy_responses >= self.options.quorum {
            healthy_heights
        } else if healthy_responses + cooled_responses >= self.options.quorum {
            healthy_heights.extend(cooled_heights);
            healthy_heights
        } else if self.upstreams.len().saturating_sub(mismatched) < self.options.quorum {
            return Err(last_mismatch.unwrap_or_else(|| ArchiveError::LinkDisabled {
                reason: format!(
                    "upstream chain identity mismatch: {mismatched} of {} upstreams disagree with expected ({}, {})",
                    self.upstreams.len(),
                    self.chain_id,
                    self.genesis_hash
                ),
            }));
        } else {
            return Err(ArchiveError::store(
                "upstream",
                format!(
                    "only {} of {} required upstream nodes responded cleanly (last error: {})",
                    healthy_responses + cooled_responses,
                    self.options.quorum,
                    last_err
                        .or(last_mismatch)
                        .map_or_else(|| "none".to_string(), |e| e.to_string())
                ),
            ));
        };
        finalized_heights.sort_unstable_by(|a, b| b.cmp(a));
        Ok(finalized_heights.get(self.options.quorum - 1).copied())
    }

    /// Queries `/v1/export/status` across the pool and returns the [`LocalAvailability`] of the
    /// healthy upstream with the lowest complete-block floor.
    ///
    /// Does not clear cooldown on penalized upstreams, and queries non-cooled-down upstreams
    /// first whenever any are healthy.
    pub async fn fetch_availability(&self) -> Result<LocalAvailability, ArchiveError> {
        let (healthy, cooled) = self.partition_upstreams();
        let (responses, mismatched, last_mismatch, last_err) = if !healthy.is_empty() {
            let (mut ok, mut mismatched, mut last_mismatch, mut err) =
                self.probe_statuses(&healthy, 1).await;
            if ok.is_empty() && !cooled.is_empty() {
                let (extra, extra_mismatched, extra_mismatch, extra_err) =
                    self.probe_statuses(&cooled, 1).await;
                ok.extend(extra);
                mismatched += extra_mismatched;
                if extra_mismatch.is_some() {
                    last_mismatch = extra_mismatch;
                }
                if extra_err.is_some() {
                    err = extra_err;
                }
            }
            (ok, mismatched, last_mismatch, err)
        } else {
            let all: Vec<usize> = (0..self.upstreams.len()).collect();
            self.probe_statuses(&all, 1).await
        };
        let mut best_healthy: Option<(u64, LocalAvailability)> = None;
        let mut best_cooled: Option<(u64, LocalAvailability)> = None;
        for (idx, status) in responses {
            let floor = Self::availability_floor(&status.availability);
            let target =
                if self.is_in_cooldown(idx) { &mut best_cooled } else { &mut best_healthy };
            if target.is_none_or(|(best_floor, _)| floor < best_floor) {
                *target = Some((floor, status.availability));
            }
        }
        if let Some((_, avail)) = best_healthy.or(best_cooled) {
            return Ok(avail);
        }
        if mismatched >= self.upstreams.len() {
            return Err(last_mismatch.unwrap_or_else(|| ArchiveError::LinkDisabled {
                reason: format!(
                    "all {} upstreams disagree with expected chain ({}, {})",
                    self.upstreams.len(),
                    self.chain_id,
                    self.genesis_hash
                ),
            }));
        }
        Err(last_err
            .or(last_mismatch)
            .unwrap_or_else(|| ArchiveError::store("upstream", "no upstream nodes healthy")))
    }

    /// Earliest complete block an upstream with `avail` can serve (ignoring optional senders,
    /// which are recovered from signatures when pruned).
    pub fn availability_floor(avail: &LocalAvailability) -> u64 {
        avail
            .headers
            .max(avail.bodies)
            .max(avail.receipts)
            .max(avail.account_changes)
            .max(avail.storage_changes)
    }

    /// Fetches and verifies one finalized header from upstream `idx`.
    async fn fetch_header_from(
        &self,
        idx: usize,
        number: u64,
        deadline: Instant,
    ) -> Result<Header, ArchiveError> {
        self.ensure_identity(idx, deadline).await?;
        let raw = self.upstreams[idx]
            .client
            .call(
                Method::POST,
                ROUTE_EXPORT_HEADER,
                Some(BlockRequest { number }.encode()),
                deadline,
            )
            .await?;
        let resp = ExportHeaderResponse::decode(&raw)?;
        let header = BlockCodec::decode_header(&resp.header)?;
        if header.number != number {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::Header,
                format!("upstream returned header {} for requested block {number}", header.number),
            ));
        }
        if number == 0 && header.hash_slow() != self.genesis_hash {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::Header,
                format!(
                    "upstream genesis header {} does not match expected {}",
                    header.hash_slow(),
                    self.genesis_hash
                ),
            ));
        }
        Ok(header)
    }

    /// Probes `/v1/export/header` concurrently across `indices` via [`FuturesUnordered`],
    /// returning immediately once `self.options.quorum` distinct upstreams agree on a hash.
    async fn probe_quorum_headers(
        &self,
        indices: &[usize],
        number: u64,
        deadline: Instant,
        state: &mut QuorumHeaderProbe,
    ) -> Option<(Header, B256)> {
        let mut probes: FuturesUnordered<_> = indices
            .iter()
            .copied()
            .map(|idx| async move { (idx, self.fetch_header_from(idx, number, deadline).await) })
            .collect();
        while let Some((idx, res)) = probes.next().await {
            match res {
                Ok(header) => {
                    let hash = header.hash_slow();
                    let entry = state.counts.entry(hash).or_insert((0, header));
                    entry.0 += 1;
                    if entry.0 >= self.options.quorum {
                        return Some((entry.1.clone(), hash));
                    }
                }
                Err(err @ ArchiveError::NotArchived { highest, .. }) => {
                    state.not_archived += 1;
                    if let Some(h) = highest {
                        state.highest_seen = Some(state.highest_seen.map_or(h, |cur| cur.max(h)));
                    }
                    state.last_err = Some(err);
                }
                Err(err @ ArchiveError::Pruned { .. }) => {
                    state.last_err = Some(err);
                }
                Err(err) => {
                    warn!(
                        upstream = %self.upstreams[idx].label,
                        block = number,
                        error = %err,
                        "upstream header quorum probe failed"
                    );
                    self.mark_unhealthy(idx);
                    state.last_err = Some(err);
                }
            }
        }
        None
    }

    /// Resolves a quorum-agreed finalized `(Header, B256)` for block `number` across distinct
    /// upstream full nodes without waiting for slow or cooled-down stragglers once quorum is met.
    ///
    /// Returns [`ArchiveError::NotArchived`] when every upstream reports `number` is not finalized
    /// yet, matching the `quorum == 1` path.
    pub(super) async fn resolve_quorum_header(
        &self,
        number: u64,
    ) -> Result<(Header, B256), ArchiveError> {
        let deadline = Instant::now() + self.options.timeout;
        let (healthy, cooled) = self.partition_upstreams();
        let mut state = QuorumHeaderProbe::default();
        if healthy.len() >= self.options.quorum {
            if let Some(agreed) =
                self.probe_quorum_headers(&healthy, number, deadline, &mut state).await
            {
                return Ok(agreed);
            }
            if !cooled.is_empty()
                && let Some(agreed) = self
                    .probe_quorum_headers(
                        &cooled,
                        number,
                        Instant::now() + self.options.timeout,
                        &mut state,
                    )
                    .await
            {
                return Ok(agreed);
            }
        } else {
            let all: Vec<usize> = (0..self.upstreams.len()).collect();
            if let Some(agreed) =
                self.probe_quorum_headers(&all, number, deadline, &mut state).await
            {
                return Ok(agreed);
            }
        }
        if state.counts.is_empty() && state.not_archived == self.upstreams.len() {
            return Err(ArchiveError::NotArchived { block: number, highest: state.highest_seen });
        }
        Err(ArchiveError::store(
            "quorum",
            format!(
                "no canonical hash for block {number} reached quorum {} across {} upstreams (distinct hashes seen: {}, last error: {})",
                self.options.quorum,
                self.upstreams.len(),
                state.counts.len(),
                state.last_err.map_or_else(|| "none".to_string(), |e| e.to_string())
            ),
        ))
    }

    /// Fetches a verified finalized header for `number`, enforcing quorum when `quorum >= 2`.
    pub async fn fetch_header(&self, number: u64) -> Result<Option<Header>, ArchiveError> {
        if self.options.quorum >= 2 {
            return match self.resolve_quorum_header(number).await {
                Ok((header, _)) => Ok(Some(header)),
                Err(ArchiveError::NotArchived { .. }) => Ok(None),
                Err(err) => Err(err),
            };
        }
        let mut all_not_archived = true;
        let mut last_err = None;
        for idx in self.candidate_order() {
            let deadline = Instant::now() + self.options.timeout;
            match self.fetch_header_from(idx, number, deadline).await {
                Ok(header) => {
                    // Do not clear a failure cooldown on an unverified header response (T10);
                    // cooldown clears only after a verified block batch or natural expiry.
                    return Ok(Some(header));
                }
                Err(ArchiveError::NotArchived { .. }) => {}
                Err(err @ ArchiveError::Pruned { .. }) => {
                    all_not_archived = false;
                    last_err = Some(err);
                }
                Err(err) => {
                    all_not_archived = false;
                    warn!(
                        upstream = %self.upstreams[idx].label,
                        block = number,
                        error = %err,
                        "upstream header fetch failed; failing over"
                    );
                    self.mark_unhealthy(idx);
                    last_err = Some(err);
                }
            }
        }
        if all_not_archived {
            return Ok(None);
        }
        Err(last_err.unwrap_or_else(|| ArchiveError::store("upstream", "header fetch failed")))
    }
}
