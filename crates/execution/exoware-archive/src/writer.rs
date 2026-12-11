//! Standalone archive writer sidecar and pooled multi-node [`BlockSource`] client.
//!
//! [`RemoteBlockSource`] pulls finalized blocks, receipts, senders, and exact account/storage
//! changesets over HTTP/2 from one or more upstream full nodes running [`crate::ExportServer`],
//! handling automatic failover/rotation, chain-identity checks, [`BlockVerifier`] cryptographic
//! verification, parent-hash chaining, response-size bisection, and optional multi-node hash
//! quorum. [`ArchiveWriter`] wires [`RemoteBlockSource`] directly into [`ExowareExporter`] so a
//! single standalone process owns all external-archive writes without duplicating publishing logic
//! or holding an in-node `ExEx` WAL.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt, fs,
    future::Future,
    net::IpAddr,
    path::PathBuf,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use alloy_consensus::Header;
use alloy_primitives::{Address, B256};
use base_archive::{
    AccountChange, ArchiveDomain, ArchiveError, BlockBody, BlockData, BlockSource, BlockVerifier,
    HistoryExporter, LocalAvailability, StorageChange,
};
use base_common_consensus::BaseReceipt;
use base_execution_chainspec::BaseChainSpec;
use bytes::Bytes;
use clap::Parser;
use futures::stream::{FuturesUnordered, StreamExt};
use http::{
    Method, StatusCode,
    header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue},
};
use reqwest::Url;
use tokio::sync::watch;
use tracing::{info, warn};

use crate::{
    ArchiveConfig, BearerToken, BlockCodec, BlockRangeRequest, BlockRequest, CONTENT_TYPE_BINARY,
    DEFAULT_EXPORT_BATCH_BLOCKS, DEFAULT_MAX_EXPORT_BLOCKS_PER_REQUEST, DEFAULT_MAX_RESPONSE_BYTES,
    DEFAULT_NAMESPACE, DEFAULT_PRUNE_GRACE_SEGMENTS, DEFAULT_STORE_TIMEOUT, EXPORT_TOKEN_ENV,
    ExowareExporter, ExowareStore, ExportBlocksResponse, ExportHeaderResponse,
    ExportStatusResponse, MAX_BLOCKS_PER_SEGMENT, MAX_ERROR_BODY_BYTES,
    MAX_EXPORT_BLOCKS_PER_REQUEST, PublisherOptions, ROUTE_EXPORT_BLOCKS, ROUTE_EXPORT_HEADER,
    ROUTE_EXPORT_STATUS, WireError,
};

/// Default per-request timeout when fetching blocks or status from an upstream full node.
pub const DEFAULT_EXPORT_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Default HTTP/2 connections maintained per upstream full node.
pub const DEFAULT_EXPORT_CONNECTIONS_PER_NODE: usize = 2;

/// Maximum HTTP/2 connections allowed per upstream full node.
pub const MAX_EXPORT_CONNECTIONS_PER_NODE: usize = 16;

/// Default cooldown applied to an upstream full node after a transport, auth, identity, or
/// verification failure before retrying it ahead of healthy peers.
pub const DEFAULT_UPSTREAM_COOLDOWN: Duration = Duration::from_secs(10);

/// Default blocks per segment (`N = 8192`, matching live `base-archive/`).
pub const DEFAULT_WRITER_SEGMENT_BLOCKS: u64 = 8_192;

/// Default balanced HTTP/2 connections from the standalone writer to the Exoware store.
pub const DEFAULT_WRITER_STORE_CONNECTIONS: usize = 4;

/// Default idle poll interval while waiting for the next segment to finalize.
pub const DEFAULT_WRITER_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Balanced pool of HTTP/2 `reqwest` clients talking to one upstream full node's read-only export
/// server, enforcing HTTPS on non-loopback URLs, redirect refusal, redacted errors, Bearer auth,
/// and streaming response byte bounds.
pub struct ExportHttpClient {
    /// Normalized base URL without trailing slash.
    pub base_url: String,
    /// Independent HTTP/2 clients rotated round-robin to prevent head-of-line blocking.
    pub clients: Vec<reqwest::Client>,
    /// Round-robin selector.
    pub next: AtomicUsize,
    /// Pre-validated `Authorization: Bearer <token>` header, if configured.
    pub auth_header: Option<HeaderValue>,
    /// Client-side response body cap enforced while streaming chunks.
    pub max_response_bytes: usize,
}

impl fmt::Debug for ExportHttpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExportHttpClient")
            .field("connections", &self.clients.len())
            .field("auth_enabled", &self.auth_header.is_some())
            .field("max_response_bytes", &self.max_response_bytes)
            .finish_non_exhaustive()
    }
}

impl ExportHttpClient {
    /// Connects a balanced HTTP/2 client pool to an upstream export server `url`.
    pub fn connect(url: &str, options: &RemoteBlockSourceOptions) -> Result<Self, ArchiveError> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let parsed = Url::parse(url).map_err(|err| ArchiveError::InvalidConfig {
            reason: format!(
                "invalid upstream export URL: {}",
                ExowareStore::redact_userinfo(&err.to_string())
            ),
        })?;
        let scheme = parsed.scheme();
        if scheme != "http" && scheme != "https" {
            return Err(ArchiveError::InvalidConfig {
                reason: format!(
                    "unsupported upstream export URL scheme {scheme:?}; expected http or https"
                ),
            });
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(ArchiveError::InvalidConfig {
                reason: format!(
                    "upstream export URL must not embed credentials; set {EXPORT_TOKEN_ENV} instead"
                ),
            });
        }
        if scheme == "http" && !Self::is_loopback_host(parsed.host_str()) {
            if !options.allow_insecure_http {
                return Err(ArchiveError::InvalidConfig {
                    reason: "plaintext http:// is only allowed for loopback hosts; use https:// or pass --allow-insecure-http for an encrypted private tunnel".to_string(),
                });
            }
            warn!(
                "connecting over plaintext http:// to a non-loopback upstream export host; ensure transport is protected by an encrypted tunnel"
            );
        }
        let auth_header = match options.auth_token.as_deref() {
            None => None,
            Some("") => {
                return Err(ArchiveError::InvalidConfig {
                    reason: "upstream export auth token must not be empty".to_string(),
                });
            }
            Some(token) => {
                let header = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| {
                    ArchiveError::InvalidConfig {
                        reason: "upstream export auth token contains invalid HTTP header bytes"
                            .to_string(),
                    }
                })?;
                Some(header)
            }
        };
        let connections = options.connections_per_node.clamp(1, MAX_EXPORT_CONNECTIONS_PER_NODE);
        let mut clients = Vec::with_capacity(connections);
        for _ in 0..connections {
            let mut builder = reqwest::Client::builder()
                // Never follow redirects from an untrusted server (prevents SSRF and Bearer
                // credential leakage to third-party targets).
                .redirect(reqwest::redirect::Policy::none())
                .http2_adaptive_window(true)
                .http2_keep_alive_interval(Some(Duration::from_secs(30)))
                .http2_keep_alive_while_idle(true);
            if scheme == "http" {
                builder = builder.http2_prior_knowledge();
            }
            if let Some(pem) = &options.ca_cert_pem {
                let cert = reqwest::Certificate::from_pem(pem).map_err(|err| {
                    ArchiveError::InvalidConfig { reason: format!("invalid CA certificate: {err}") }
                })?;
                builder = builder.add_root_certificate(cert);
            }
            let client = builder.build().map_err(|err| {
                ArchiveError::store("connect", ExowareStore::redact_userinfo(&err.to_string()))
            })?;
            clients.push(client);
        }
        let base_url = url.trim_end_matches('/').to_string();
        Ok(Self {
            base_url,
            clients,
            next: AtomicUsize::new(0),
            auth_header,
            max_response_bytes: options.max_response_bytes.max(1),
        })
    }

    /// Whether `host` refers to the local loopback interface (`localhost`, `127.0.0.0/8`, or `::1`).
    pub fn is_loopback_host(host: Option<&str>) -> bool {
        let Some(host) = host else {
            return false;
        };
        if host.eq_ignore_ascii_case("localhost") {
            return true;
        }
        let trimmed = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
        trimmed.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
    }

    /// Reads a response body incrementally, failing immediately with
    /// [`ArchiveError::LimitExceeded`] if total bytes exceed `limit`.
    async fn read_bounded_body(
        mut response: reqwest::Response,
        limit: usize,
    ) -> Result<Bytes, ArchiveError> {
        if let Some(declared) = response.content_length()
            && declared > limit as u64
        {
            return Err(ArchiveError::LimitExceeded {
                reason: format!(
                    "upstream response declares {declared} bytes, exceeding {limit}-byte limit"
                ),
            });
        }
        let capacity = response
            .content_length()
            .and_then(|len| usize::try_from(len).ok())
            .map_or(0, |len| len.min(limit).min(1024 * 1024));
        let mut out = Vec::with_capacity(capacity);
        while let Some(chunk) = response.chunk().await.map_err(|err| {
            ArchiveError::store("export", ExowareStore::redact_userinfo(&err.to_string()))
        })? {
            if out.len().saturating_add(chunk.len()) > limit {
                return Err(ArchiveError::LimitExceeded {
                    reason: format!("upstream response exceeded {limit}-byte limit"),
                });
            }
            out.extend_from_slice(&chunk);
        }
        Ok(Bytes::from(out))
    }

    /// Sends one HTTP/2 request to `route` bounded by `deadline`.
    pub async fn call(
        &self,
        method: Method,
        route: &str,
        body: Option<Bytes>,
        deadline: Instant,
    ) -> Result<Bytes, ArchiveError> {
        let client = &self.clients[self.next.fetch_add(1, Ordering::Relaxed) % self.clients.len()];
        let endpoint = format!("{}{route}", self.base_url);
        let mut req = client.request(method, endpoint);
        if let Some(auth) = &self.auth_header {
            req = req.header(AUTHORIZATION, auth.clone());
        }
        if let Some(payload) = body {
            req = req.header(CONTENT_TYPE, CONTENT_TYPE_BINARY).body(payload);
        }
        tokio::time::timeout_at(deadline.into(), async {
            let response = req.send().await.map_err(|err| {
                ArchiveError::store("export", ExowareStore::redact_userinfo(&err.to_string()))
            })?;
            let status = response.status();
            if status == StatusCode::OK {
                return Self::read_bounded_body(response, self.max_response_bytes).await;
            }
            let err_bytes =
                Self::read_bounded_body(response, MAX_ERROR_BODY_BYTES).await.unwrap_or_default();
            if let Ok(wire_err) = WireError::decode(&err_bytes) {
                return Err(wire_err.into_archive());
            }
            if status == StatusCode::UNAUTHORIZED {
                Err(ArchiveError::store("auth", "upstream export server rejected credentials"))
            } else {
                Err(ArchiveError::store(
                    "export",
                    format!("upstream export server returned HTTP {}", status.as_u16()),
                ))
            }
        })
        .await
        .map_err(|_| ArchiveError::store("export", "upstream export request timed out"))?
    }
}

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
    pub auth_token: Option<String>,
    /// Optional PEM root CA certificate for verifying private TLS upstream full nodes.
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
            .field("auth_token", &self.auth_token.as_ref().map(|_| "<redacted>"))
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
    async fn ensure_identity(&self, idx: usize, deadline: Instant) -> Result<(), ArchiveError> {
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
        counts: &mut HashMap<B256, (usize, Header)>,
        last_err: &mut Option<ArchiveError>,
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
                    let entry = counts.entry(hash).or_insert((0, header));
                    entry.0 += 1;
                    if entry.0 >= self.options.quorum {
                        return Some((entry.1.clone(), hash));
                    }
                }
                Err(err @ (ArchiveError::NotArchived { .. } | ArchiveError::Pruned { .. })) => {
                    *last_err = Some(err);
                }
                Err(err) => {
                    warn!(
                        upstream = %self.upstreams[idx].label,
                        block = number,
                        error = %err,
                        "upstream header quorum probe failed"
                    );
                    self.mark_unhealthy(idx);
                    *last_err = Some(err);
                }
            }
        }
        None
    }

    /// Resolves a quorum-agreed finalized `(Header, B256)` for block `number` across distinct
    /// upstream full nodes without waiting for slow or cooled-down stragglers once quorum is met.
    async fn resolve_quorum_header(&self, number: u64) -> Result<(Header, B256), ArchiveError> {
        let deadline = Instant::now() + self.options.timeout;
        let (healthy, cooled) = self.partition_upstreams();
        let mut counts: HashMap<B256, (usize, Header)> = HashMap::new();
        let mut last_err = None;
        if healthy.len() >= self.options.quorum {
            if let Some(agreed) = self
                .probe_quorum_headers(&healthy, number, deadline, &mut counts, &mut last_err)
                .await
            {
                return Ok(agreed);
            }
            if !cooled.is_empty()
                && let Some(agreed) = self
                    .probe_quorum_headers(
                        &cooled,
                        number,
                        Instant::now() + self.options.timeout,
                        &mut counts,
                        &mut last_err,
                    )
                    .await
            {
                return Ok(agreed);
            }
        } else {
            let all: Vec<usize> = (0..self.upstreams.len()).collect();
            if let Some(agreed) =
                self.probe_quorum_headers(&all, number, deadline, &mut counts, &mut last_err).await
            {
                return Ok(agreed);
            }
        }
        Err(ArchiveError::store(
            "quorum",
            format!(
                "no canonical hash for block {number} reached quorum {} across {} upstreams (distinct hashes seen: {}, last error: {})",
                self.options.quorum,
                self.upstreams.len(),
                counts.len(),
                last_err.map_or_else(|| "none".to_string(), |e| e.to_string())
            ),
        ))
    }

    /// Fetches a verified finalized header for `number`, enforcing quorum when `quorum >= 2`.
    pub async fn fetch_header(&self, number: u64) -> Result<Option<Header>, ArchiveError> {
        if self.options.quorum >= 2 {
            return self.resolve_quorum_header(number).await.map(|(header, _)| Some(header));
        }
        let mut all_not_archived = true;
        let mut last_err = None;
        for idx in self.candidate_order() {
            let deadline = Instant::now() + self.options.timeout;
            match self.fetch_header_from(idx, number, deadline).await {
                Ok(header) => {
                    self.clear_unhealthy(idx);
                    return Ok(Some(header));
                }
                Err(ArchiveError::NotArchived { .. }) => {}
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

    /// Decodes and cryptographically verifies every block in `resp` for `first..=last`, enforcing
    /// finality, genesis identity, parent-hash chaining, [`BlockVerifier`] checks, and any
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
            let expected_number = first + offset as u64;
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

        let mut pruned_count = 0usize;
        let mut earliest_pruned: Option<u64> = None;
        let mut not_archived_count = 0usize;
        let mut highest_seen: Option<u64> = None;
        let mut parent_mismatch_count = 0usize;
        let mut parent_mismatch: Option<(B256, B256)> = None;
        let mut limit_exceeded_count = 0usize;
        let mut limit_exceeded_reason: Option<String> = None;
        let mut last_err: Option<ArchiveError> = None;

        for idx in self.candidate_order() {
            let deadline = Instant::now() + self.options.timeout;
            if let Err(err) = self.ensure_identity(idx, deadline).await {
                warn!(
                    upstream = %self.upstreams[idx].label,
                    error = %err,
                    "upstream identity verification failed; failing over"
                );
                self.mark_unhealthy(idx);
                last_err = Some(err);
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
                Err(ArchiveError::LimitExceeded { reason }) => {
                    limit_exceeded_count += 1;
                    limit_exceeded_reason.get_or_insert(reason);
                    continue;
                }
                Err(ArchiveError::Pruned { earliest, .. }) => {
                    pruned_count += 1;
                    earliest_pruned =
                        Some(earliest_pruned.map_or(earliest, |cur| cur.min(earliest)));
                    continue;
                }
                Err(ArchiveError::NotArchived { highest, .. }) => {
                    not_archived_count += 1;
                    if let Some(h) = highest {
                        highest_seen = Some(highest_seen.map_or(h, |cur| cur.max(h)));
                    }
                    continue;
                }
                Err(err) => {
                    warn!(
                        upstream = %self.upstreams[idx].label,
                        first,
                        last,
                        error = %err,
                        "upstream block batch request failed; failing over"
                    );
                    self.mark_unhealthy(idx);
                    last_err = Some(err);
                    continue;
                }
            };
            let verified = ExportBlocksResponse::decode(&raw).and_then(|resp| {
                self.verify_chunk(first, last, expected_parent, quorum_last_hash, resp)
            });
            match verified {
                Ok(blocks) => {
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
                    if penalize_parent_mismatch {
                        self.mark_unhealthy(idx);
                    }
                    parent_mismatch_count += 1;
                    parent_mismatch.get_or_insert((predecessor_hash, parent_hash));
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
                    last_err = Some(err);
                }
            }
        }

        if pruned_count == self.upstreams.len() {
            return Err(ArchiveError::LocalDataPruned {
                table: "upstream",
                block: first,
                earliest: earliest_pruned.unwrap_or_else(|| first.saturating_add(1)),
            });
        }
        if first < last && limit_exceeded_count > 0 {
            return Ok(None);
        }
        if let Some(reason) = limit_exceeded_reason
            && limit_exceeded_count > 0
            && last_err.is_none()
            && not_archived_count == 0
            && parent_mismatch_count == 0
        {
            return Err(ArchiveError::LimitExceeded {
                reason: format!(
                    "single block {first} exceeds export response byte limit ({reason}); raise \
                     --max-source-response-bytes and --archive.export-server.max-response-bytes"
                ),
            });
        }
        if let Some((predecessor_hash, parent_hash)) = parent_mismatch
            && parent_mismatch_count > 0
            && last_err.is_none()
            && not_archived_count == 0
        {
            return Err(ArchiveError::LinkageQuarantined {
                segment: 0,
                predecessor_hash,
                parent_hash,
            });
        }
        if not_archived_count > 0 && last_err.is_none() && pruned_count == 0 {
            return Err(ArchiveError::NotArchived { block: last, highest: highest_seen });
        }
        Err(ArchiveError::store(
            "upstream",
            format!(
                "no upstream node served verified blocks {first}..={last} (pruned={pruned_count}, lagging={not_archived_count}, parent_mismatch={parent_mismatch_count}, last error: {})",
                last_err.map_or_else(|| "none".to_string(), |e| e.to_string())
            ),
        ))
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

/// Standalone single-writer archive exporter delegating publication to [`ExowareExporter`] over a
/// pooled [`RemoteBlockSource`].
#[derive(Debug)]
pub struct ArchiveWriter {
    /// Connected Exoware store namespace.
    pub store: Arc<ExowareStore>,
    /// Pooled upstream full-node block source.
    pub source: Arc<RemoteBlockSource>,
    /// Canonical block verifier.
    pub verifier: BlockVerifier,
    /// Expected archive configuration.
    pub config: ArchiveConfig,
    /// Publisher batching, retry, and retention options.
    pub options: PublisherOptions,
    /// Whether to provision the config row on startup if absent.
    pub provision: bool,
}

impl ArchiveWriter {
    /// Runs the standalone writer until `shutdown` resolves or a terminal error occurs, first
    /// confirming that at least `quorum` upstreams match `(chain_id, genesis_hash)` before
    /// delegating config provisioning, idempotent marker checks, publishing, and retention
    /// pruning to [`ExowareExporter`].
    pub async fn run_until(
        self,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), ArchiveError> {
        let mut shutdown = Box::pin(shutdown);
        let mut failures = 0usize;
        loop {
            let verified = tokio::select! {
                biased;
                () = &mut shutdown => return Ok(()),
                res = self.source.verify_startup_identity() => res,
            };
            match verified {
                Ok(()) => break,
                Err(err @ ArchiveError::LinkDisabled { .. }) => return Err(err),
                Err(err) => {
                    failures += 1;
                    warn!(
                        error = %err,
                        failures,
                        "upstream chain identity check not ready; writer retrying before opening archive"
                    );
                    tokio::select! {
                        biased;
                        () = &mut shutdown => return Ok(()),
                        () = tokio::time::sleep(self.options.backoff(failures)) => {}
                    }
                }
            }
        }
        let (archived_tx, _archived_rx) = watch::channel(None);
        let exporter: Box<dyn HistoryExporter> = Box::new(ExowareExporter {
            store: self.store,
            verifier: self.verifier,
            config: self.config,
            options: self.options,
            provision: self.provision,
        });
        let source: Arc<dyn BlockSource> = self.source;
        exporter.run(source, Box::new(|_| Ok(())), archived_tx, shutdown).await
    }
}

/// CLI arguments for the standalone Exoware archive writer sidecar (`base-exoware-archive-writer`).
///
/// Secrets are read exclusively from environment variables (`EXOWARE_API_KEY` for Exoware writes
/// and optional `BASE_ARCHIVE_EXPORT_TOKEN` for upstream full-node export server Bearer auth).
#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(next_help_heading = "Standalone archive writer")]
pub struct ArchiveWriterArgs {
    /// Exoware store URL to write archived segments into.
    #[arg(long = "store-url", value_name = "URL")]
    pub store_url: String,

    /// Key namespace inside Exoware (lowercase letters, digits, and `-`, ending in `/`).
    #[arg(
        long = "namespace",
        default_value = DEFAULT_NAMESPACE,
        value_parser = Self::parse_namespace,
        value_name = "NAMESPACE"
    )]
    pub namespace: String,

    /// Upstream full-node export server URL(s) (`https://...` or loopback `http://...`). Pass
    /// multiple times or comma-separated for automatic failover and rotation.
    #[arg(
        long = "source-url",
        required = true,
        num_args = 1..,
        value_delimiter = ',',
        value_name = "URL"
    )]
    pub source_urls: Vec<String>,

    /// Chain identity (`base` / `mainnet`, `base-sepolia` / `sepolia`, `base-zeronet` / `zeronet`, `dev`).
    #[arg(long = "chain", default_value = "base", value_name = "CHAIN")]
    pub chain: String,

    /// Optional PEM root CA certificate file for verifying private TLS upstream full nodes.
    #[arg(long = "ca-cert", value_name = "PATH")]
    pub ca_cert: Option<PathBuf>,

    /// Allow plaintext `http://` to non-loopback upstream full nodes (only safe over an encrypted
    /// private tunnel). Loopback `http://127.0.0.1` / `http://localhost` is always allowed.
    #[arg(long = "allow-insecure-http", default_value_t = false)]
    pub allow_insecure_http: bool,

    /// Minimum distinct upstream full nodes that must agree on each batch's terminal canonical
    /// block hash before publishing (`1..=source_urls.len()`).
    #[arg(
        long = "quorum",
        default_value_t = 1,
        value_parser = ArchiveConfig::parse_nonzero_usize,
        value_name = "N"
    )]
    pub quorum: usize,

    /// Write the archive config row (`0x00`) at startup if absent. An existing row must match.
    #[arg(long = "provision", default_value_t = false)]
    pub provision: bool,

    /// Blocks per segment (`1..=65536`; default `8192` matches live `base-archive/`).
    #[arg(
        long = "segment-blocks",
        default_value_t = DEFAULT_WRITER_SEGMENT_BLOCKS,
        value_parser = clap::value_parser!(u64).range(1..=MAX_BLOCKS_PER_SEGMENT),
        value_name = "BLOCKS"
    )]
    pub segment_blocks: u64,

    /// First archived block; must be a multiple of `--segment-blocks`.
    #[arg(long = "start-block", default_value_t = 0, value_name = "BLOCK")]
    pub start_block: u64,

    /// Most recent segments to retain in Exoware; older segments are pruned. Unset keeps all.
    #[arg(
        long = "retain-segments",
        value_parser = clap::value_parser!(u64).range(1..),
        value_name = "N"
    )]
    pub retain_segments: Option<u64>,

    /// Grace segments kept below the earliest served segment before physical deletion.
    #[arg(
        long = "prune-grace-segments",
        default_value_t = DEFAULT_PRUNE_GRACE_SEGMENTS,
        value_parser = clap::value_parser!(u64).range(1..),
        value_name = "N"
    )]
    pub prune_grace_segments: u64,

    /// Blocks loaded, verified, encoded, and written per streaming batch.
    #[arg(
        long = "export-batch-blocks",
        default_value_t = DEFAULT_EXPORT_BATCH_BLOCKS,
        value_parser = clap::value_parser!(u64).range(1..=MAX_BLOCKS_PER_SEGMENT),
        value_name = "BLOCKS"
    )]
    pub export_batch_blocks: u64,

    /// Per-call timeout to the Exoware store.
    #[arg(
        long = "store-timeout",
        default_value = "5s",
        value_parser = humantime::parse_duration,
        value_name = "DURATION"
    )]
    pub store_timeout: Duration,

    /// Balanced HTTP/2 connections to the Exoware store; `0` uses the SDK default.
    #[arg(
        long = "store-connections",
        default_value_t = DEFAULT_WRITER_STORE_CONNECTIONS,
        value_name = "N"
    )]
    pub store_connections: usize,

    /// Per-request timeout when querying upstream full-node export servers.
    #[arg(
        long = "source-timeout",
        default_value = "15s",
        value_parser = humantime::parse_duration,
        value_name = "DURATION"
    )]
    pub source_timeout: Duration,

    /// Independent HTTP/2 connections maintained per upstream full node (`1..=16`).
    #[arg(
        long = "source-connections",
        default_value_t = DEFAULT_EXPORT_CONNECTIONS_PER_NODE,
        value_parser = Self::parse_source_connections,
        value_name = "N"
    )]
    pub source_connections: usize,

    /// Hard client-side cap on any single upstream full-node HTTP response body in bytes.
    #[arg(
        long = "max-source-response-bytes",
        default_value_t = DEFAULT_MAX_RESPONSE_BYTES,
        value_parser = ArchiveConfig::parse_nonzero_usize,
        value_name = "BYTES"
    )]
    pub max_source_response_bytes: usize,

    /// Maximum consecutive blocks requested per upstream `/v1/export/blocks` call (`1..=1024`).
    #[arg(
        long = "max-blocks-per-request",
        default_value_t = DEFAULT_MAX_EXPORT_BLOCKS_PER_REQUEST,
        value_parser = clap::value_parser!(u64).range(1..=MAX_EXPORT_BLOCKS_PER_REQUEST),
        value_name = "BLOCKS"
    )]
    pub max_blocks_per_request: u64,

    /// Idle poll interval while waiting for the next segment to finalize.
    #[arg(
        long = "poll-interval",
        default_value = "2s",
        value_parser = humantime::parse_duration,
        value_name = "DURATION"
    )]
    pub poll_interval: Duration,

    /// Cooldown duration applied to an upstream full node after an error or verification failure.
    #[arg(
        long = "upstream-cooldown",
        default_value = "10s",
        value_parser = humantime::parse_duration,
        value_name = "DURATION"
    )]
    pub upstream_cooldown: Duration,
}

impl ArchiveWriterArgs {
    /// Parses `--source-connections` in `1..=MAX_EXPORT_CONNECTIONS_PER_NODE`.
    pub fn parse_source_connections(raw: &str) -> Result<usize, String> {
        let value: usize = raw.parse().map_err(|err| format!("invalid integer {raw:?}: {err}"))?;
        if value == 0 || value > MAX_EXPORT_CONNECTIONS_PER_NODE {
            return Err(format!(
                "source connections must be between 1 and {MAX_EXPORT_CONNECTIONS_PER_NODE}, got {value}"
            ));
        }
        Ok(value)
    }

    /// Parses and validates `--namespace`.
    pub fn parse_namespace(namespace: &str) -> Result<String, ArchiveError> {
        ExowareStore::validate_namespace(namespace)?;
        Ok(namespace.to_string())
    }

    /// Resolves `--chain` into a [`BaseChainSpec`] via [`BaseChainSpec::parse_chain`].
    pub fn chain_spec(&self) -> Result<Arc<BaseChainSpec>, ArchiveError> {
        BaseChainSpec::parse_chain(&self.chain).ok_or_else(|| ArchiveError::InvalidConfig {
            reason: format!(
                "unsupported --chain {:?}; expected base, mainnet, base-sepolia, sepolia, base-zeronet, zeronet, or dev",
                self.chain
            ),
        })
    }

    /// Builds the expected [`ArchiveConfig`] for `chain_id` and `genesis_hash`.
    pub fn archive_config(
        &self,
        chain_id: u64,
        genesis_hash: B256,
    ) -> Result<ArchiveConfig, ArchiveError> {
        if self.segment_blocks == 0 || !self.start_block.is_multiple_of(self.segment_blocks) {
            return Err(ArchiveError::InvalidConfig {
                reason: format!(
                    "--start-block {} is not a multiple of --segment-blocks {}",
                    self.start_block, self.segment_blocks
                ),
            });
        }
        ArchiveConfig::new(
            chain_id,
            genesis_hash,
            self.segment_blocks,
            self.start_block / self.segment_blocks,
            self.retain_segments,
        )
    }

    /// Builds [`PublisherOptions`] from these CLI arguments.
    pub fn publisher_options(&self) -> PublisherOptions {
        PublisherOptions {
            idle_interval: self.poll_interval,
            prune_grace_segments: self.prune_grace_segments,
            export_batch_blocks: self.export_batch_blocks,
            ..PublisherOptions::default()
        }
    }

    /// Builds [`RemoteBlockSourceOptions`] from these CLI arguments and loaded secrets/certs.
    pub const fn source_options(
        &self,
        auth_token: Option<String>,
        ca_cert_pem: Option<Vec<u8>>,
    ) -> RemoteBlockSourceOptions {
        RemoteBlockSourceOptions {
            timeout: self.source_timeout,
            max_response_bytes: self.max_source_response_bytes,
            max_blocks_per_request: self.max_blocks_per_request,
            connections_per_node: self.source_connections,
            quorum: self.quorum,
            cooldown: self.upstream_cooldown,
            allow_insecure_http: self.allow_insecure_http,
            auth_token,
            ca_cert_pem,
        }
    }

    /// Connects to Exoware and the upstream full-node pool, running the standalone writer until
    /// `shutdown` resolves.
    ///
    /// Callers (such as `bin/exoware-archive-writer`) own tracing subscriber initialization and OS
    /// signal wiring (`SIGINT` and `SIGTERM`).
    pub async fn run(
        self,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), ArchiveError> {
        let chain_spec = self.chain_spec()?;
        let chain_id = chain_spec.inner.chain.id();
        let genesis_hash = chain_spec.inner.genesis_hash();
        let config = self.archive_config(chain_id, genesis_hash)?;
        let options = self.publisher_options();
        options.validate()?;
        let auth_token = BearerToken::read_env(EXPORT_TOKEN_ENV)?;
        let auth_enabled = auth_token.is_some();
        let ca_cert_pem = self
            .ca_cert
            .as_ref()
            .map(|path| {
                fs::read(path).map_err(|err| ArchiveError::InvalidConfig {
                    reason: format!("failed to read --ca-cert {}: {err}", path.display()),
                })
            })
            .transpose()?;
        let verifier = BlockVerifier::new(chain_spec);
        let source = Arc::new(RemoteBlockSource::connect(
            &self.source_urls,
            verifier.clone(),
            chain_id,
            genesis_hash,
            self.source_options(auth_token, ca_cert_pem),
        )?);
        let store = Arc::new(ExowareStore::connect_with(
            &self.store_url,
            &self.namespace,
            self.store_timeout,
            self.store_connections,
        )?);
        info!(
            namespace = %self.namespace,
            chain_id,
            upstreams = source.upstreams.len(),
            quorum = self.quorum,
            auth_enabled,
            provision = self.provision,
            "starting standalone Exoware archive writer"
        );
        let writer =
            ArchiveWriter { store, source, verifier, config, options, provision: self.provision };
        writer.run_until(shutdown).await
    }
}

impl Default for ArchiveWriterArgs {
    fn default() -> Self {
        Self {
            store_url: "http://127.0.0.1:8080".to_string(),
            namespace: DEFAULT_NAMESPACE.to_string(),
            source_urls: vec!["http://127.0.0.1:8561".to_string()],
            chain: "base".to_string(),
            ca_cert: None,
            allow_insecure_http: false,
            quorum: 1,
            provision: false,
            segment_blocks: DEFAULT_WRITER_SEGMENT_BLOCKS,
            start_block: 0,
            retain_segments: None,
            prune_grace_segments: DEFAULT_PRUNE_GRACE_SEGMENTS,
            export_batch_blocks: DEFAULT_EXPORT_BATCH_BLOCKS,
            store_timeout: DEFAULT_STORE_TIMEOUT,
            store_connections: DEFAULT_WRITER_STORE_CONNECTIONS,
            source_timeout: DEFAULT_EXPORT_REQUEST_TIMEOUT,
            source_connections: DEFAULT_EXPORT_CONNECTIONS_PER_NODE,
            max_source_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            max_blocks_per_request: DEFAULT_MAX_EXPORT_BLOCKS_PER_REQUEST,
            poll_interval: DEFAULT_WRITER_POLL_INTERVAL,
            upstream_cooldown: DEFAULT_UPSTREAM_COOLDOWN,
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::error::ErrorKind::{UnknownArgument, ValueValidation};

    use super::*;

    #[test]
    fn writer_cli_args_enforce_https_quorum_dedup_and_reject_secret_flags() {
        let single = ArchiveWriterArgs::try_parse_from([
            "base-exoware-archive-writer",
            "--store-url",
            "http://127.0.0.1:8080",
            "--source-url",
            "http://127.0.0.1:8561",
            "--chain",
            "base-sepolia",
            "--provision",
        ])
        .expect("single loopback source parses");
        assert_eq!(single.source_urls, vec!["http://127.0.0.1:8561"]);
        assert_eq!(single.chain_spec().unwrap().inner.chain.id(), 84532);
        assert!(single.provision);

        let multi = ArchiveWriterArgs::try_parse_from([
            "base-exoware-archive-writer",
            "--store-url",
            "http://127.0.0.1:8080",
            "--source-url",
            "https://node-a.internal:8561,https://node-b.internal:8561",
            "--source-url",
            "https://node-c.internal:8561",
            "--quorum",
            "2",
            "--segment-blocks",
            "64",
            "--start-block",
            "128",
        ])
        .expect("multi-node comma + repeated source URLs parse");
        assert_eq!(multi.source_urls.len(), 3);
        assert_eq!(multi.quorum, 2);
        assert_eq!(multi.archive_config(8453, B256::ZERO).unwrap().start_segment, 2);

        let base_flags =
            ["--store-url", "http://127.0.0.1:8080", "--source-url", "http://127.0.0.1:8561"];
        for (extra, kind) in [
            (vec!["--token", "secret"], UnknownArgument),
            (vec!["--api-key", "secret"], UnknownArgument),
            (vec!["--export-token", "secret"], UnknownArgument),
            (vec!["--namespace", "bad-ns"], ValueValidation),
            (vec!["--quorum", "0"], ValueValidation),
            (vec!["--source-connections", "0"], ValueValidation),
            (vec!["--source-connections", "17"], ValueValidation),
            (vec!["--max-blocks-per-request", "0"], ValueValidation),
            (vec!["--max-blocks-per-request", "1025"], ValueValidation),
            (vec!["--max-source-response-bytes", "0"], ValueValidation),
        ] {
            let err = ArchiveWriterArgs::try_parse_from(
                ["base-exoware-archive-writer"].into_iter().chain(base_flags).chain(extra),
            )
            .unwrap_err();
            assert_eq!(err.kind(), kind);
        }

        // Unaligned start-block rejected.
        let unaligned = ArchiveWriterArgs {
            segment_blocks: 64,
            start_block: 100,
            ..ArchiveWriterArgs::default()
        };
        assert!(matches!(
            unaligned.archive_config(8453, B256::ZERO),
            Err(ArchiveError::InvalidConfig { .. })
        ));
        assert!(BearerToken::parse_env(EXPORT_TOKEN_ENV, Some(String::new())).is_err());

        // RemoteBlockSource enforces HTTPS on non-loopback, rejects duplicates & invalid quorum,
        // and redacts auth_token in Debug.
        let verifier = BlockVerifier::new(Arc::new(BaseChainSpec::devnet()));
        assert!(matches!(
            RemoteBlockSource::connect(
                &["http://10.0.0.5:8561".to_string()],
                verifier.clone(),
                1,
                B256::ZERO,
                RemoteBlockSourceOptions::default(),
            ),
            Err(ArchiveError::InvalidConfig { .. })
        ));
        assert!(
            RemoteBlockSource::connect(
                &["http://10.0.0.5:8561".to_string()],
                verifier.clone(),
                1,
                B256::ZERO,
                RemoteBlockSourceOptions {
                    allow_insecure_http: true,
                    ..RemoteBlockSourceOptions::default()
                },
            )
            .is_ok()
        );
        assert!(matches!(
            RemoteBlockSource::connect(
                &[
                    "https://node-a.internal:8561".to_string(),
                    "https://NODE-A.INTERNAL:8561/".to_string(),
                ],
                verifier.clone(),
                1,
                B256::ZERO,
                RemoteBlockSourceOptions { quorum: 2, ..RemoteBlockSourceOptions::default() },
            ),
            Err(ArchiveError::InvalidConfig { .. })
        ));
        assert!(matches!(
            RemoteBlockSource::connect(
                &["https://user:secret@node-a.internal:8561".to_string()],
                verifier.clone(),
                1,
                B256::ZERO,
                RemoteBlockSourceOptions::default(),
            ),
            Err(ArchiveError::InvalidConfig { .. })
        ));
        assert!(matches!(
            RemoteBlockSource::connect(
                &["http://127.0.0.1:8561".to_string()],
                verifier,
                1,
                B256::ZERO,
                RemoteBlockSourceOptions { quorum: 2, ..RemoteBlockSourceOptions::default() },
            ),
            Err(ArchiveError::InvalidConfig { .. })
        ));
        let opts = RemoteBlockSourceOptions {
            auth_token: Some("writer-top-secret".to_string()),
            ..RemoteBlockSourceOptions::default()
        };
        let debug = format!("{opts:?}");
        assert!(!debug.contains("writer-top-secret"), "auth_token must be redacted in Debug");
        assert!(debug.contains("<redacted>"));
    }

    #[cfg(feature = "export-server")]
    mod integration {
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
            ArchiveStore, ExowareArchive, ExportServer, ExportServerConfig, RawExportBlock,
            SegmentAuditor, StepOutcome,
            test_utils::{
                ChainFixture, FaultKind, FaultyStore, FixtureNode, PutFault, PutMatch, TEST_N,
                TEST_TIMEOUT, TestSimulator, dump, fast_options, fixture_config, publisher,
            },
        };

        async fn spawn_export_server<B: BlockSource + 'static>(
            node: Arc<B>,
            chain_id: u64,
            genesis_hash: B256,
            config: ExportServerConfig,
        ) -> (String, Arc<AtomicUsize>, oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
            let hits = Arc::new(AtomicUsize::new(0));
            let counted = Arc::clone(&hits);
            let server = ExportServer::new(node, chain_id, genesis_hash, config.clone());
            let router = server.router().layer(axum::middleware::from_fn(
                move |req: axum::http::Request<axum::body::Body>, next: axum::middleware::Next| {
                    let counted = Arc::clone(&counted);
                    async move {
                        if req.uri().path() == ROUTE_EXPORT_BLOCKS {
                            counted.fetch_add(1, Ordering::Relaxed);
                        }
                        next.run(req).await
                    }
                },
            ));
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let url = format!("http://{}", listener.local_addr().expect("addr"));
            let (stop_tx, stop_rx) = oneshot::channel::<()>();
            let transport = config.clone();
            let task = tokio::spawn(async move {
                let _ = transport
                    .serve_router(router, listener, async move {
                        let _ = stop_rx.await;
                    })
                    .await;
            });
            (url, hits, stop_tx, task)
        }

        async fn spawn_router(router: Router) -> (String, tokio::task::JoinHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let url = format!("http://{}", listener.local_addr().expect("addr"));
            let task = tokio::spawn(async move {
                let _ = axum::serve(listener, router).await;
            });
            (url, task)
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn standalone_writer_matches_in_process_byte_for_byte_and_is_idempotent() {
            tokio::time::timeout(TEST_TIMEOUT, async {
                let sim = TestSimulator::start().await;
                let fixture = Arc::new(ChainFixture::standard());
                let config = fixture_config(&fixture, TEST_N, 0, None);
                let chain_id = fixture.chain_spec.chain.id();
                let genesis_hash = fixture.blocks[0].hash();

                // Baseline: in-process SegmentPublisher over FixtureNode for segments 0..5.
                let baseline = sim.archive("inproc/", &config).await;
                let base_pub = publisher(
                    baseline.clone(),
                    Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                    fixture.verifier(),
                    config,
                    fast_options(),
                )
                .await;
                for seg in 0..5 {
                    base_pub.publish_segment(seg).await.unwrap();
                }

                // Standalone writer against two authenticated ExportServer upstreams with
                // export_batch_blocks = 3 so rotation spans both nodes mid-segment.
                let token = "writer-e2e-bearer-token".to_string();
                let srv_cfg = ExportServerConfig {
                    auth_token: Some(token.clone()),
                    ..ExportServerConfig::default()
                };
                let (url_a, hits_a, stop_a, _task_a) = spawn_export_server(
                    Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                    chain_id,
                    genesis_hash,
                    srv_cfg.clone(),
                )
                .await;
                let (url_b, hits_b, stop_b, _task_b) = spawn_export_server(
                    Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                    chain_id,
                    genesis_hash,
                    srv_cfg,
                )
                .await;

                // Wrong Bearer token fails before writing a single row.
                let unauth_archive = sim.archive("unauth/", &config).await;
                let unauth_src = Arc::new(
                    RemoteBlockSource::connect(
                        std::slice::from_ref(&url_a),
                        fixture.verifier(),
                        chain_id,
                        genesis_hash,
                        RemoteBlockSourceOptions {
                            auth_token: Some("wrong-token".to_string()),
                            cooldown: Duration::from_millis(50),
                            ..RemoteBlockSourceOptions::default()
                        },
                    )
                    .unwrap(),
                );
                let unauth_pub = publisher(
                    unauth_archive.clone(),
                    unauth_src,
                    fixture.verifier(),
                    config,
                    fast_options(),
                )
                .await;
                assert!(unauth_pub.step().await.is_err());
                assert_eq!(
                    ExowareArchive::<ExowareStore>::highest_marker(&unauth_archive.store.session())
                        .await
                        .unwrap(),
                    None
                );

                // Authorized writer publishes all 5 segments across both nodes.
                let standalone_archive = sim.archive("standalone/", &config).await;
                let source = Arc::new(
                    RemoteBlockSource::connect(
                        &[url_a.clone(), url_b.clone()],
                        fixture.verifier(),
                        chain_id,
                        genesis_hash,
                        RemoteBlockSourceOptions {
                            auth_token: Some(token.clone()),
                            ..RemoteBlockSourceOptions::default()
                        },
                    )
                    .unwrap(),
                );
                let mut opts = fast_options();
                opts.export_batch_blocks = 3;
                let pub_standalone = publisher(
                    standalone_archive.clone(),
                    source,
                    fixture.verifier(),
                    config,
                    opts,
                )
                .await;
                for _ in 0..5 {
                    assert!(matches!(
                        pub_standalone.step().await.unwrap(),
                        StepOutcome::Advanced { .. }
                    ));
                }
                assert!(hits_a.load(Ordering::Relaxed) > 0, "upstream A served batches");
                assert!(hits_b.load(Ordering::Relaxed) > 0, "upstream B served batches");
                assert_eq!(
                    dump(standalone_archive.store.as_ref()).await,
                    dump(baseline.store.as_ref()).await,
                    "standalone writer store must be byte-identical to in-process exporter"
                );
                let auditor =
                    SegmentAuditor::new(standalone_archive.clone(), config, fixture.verifier());
                for seg in 0..5 {
                    assert!(auditor.audit_segment(seg).await.unwrap().is_clean());
                }

                // Idempotent restart on a switched upstream (Node B only): zero puts, zero fetches!
                let hits_b_before = hits_b.load(Ordering::Relaxed);
                let counting_store =
                    Arc::new(FaultyStore::new(Arc::clone(&standalone_archive.store), vec![]));
                let restart_src = Arc::new(
                    RemoteBlockSource::connect(
                        std::slice::from_ref(&url_b),
                        fixture.verifier(),
                        chain_id,
                        genesis_hash,
                        RemoteBlockSourceOptions {
                            auth_token: Some(token.clone()),
                            ..RemoteBlockSourceOptions::default()
                        },
                    )
                    .unwrap(),
                );
                let restarted = publisher(
                    ExowareArchive::new(Arc::clone(&counting_store)),
                    restart_src,
                    fixture.verifier(),
                    config,
                    opts,
                )
                .await;
            let expected_finalized = Some(fixture.blocks.last().unwrap().number());
                assert!(matches!(
                    restarted.step().await.unwrap(),
                    StepOutcome::Waiting { segment: 5, finalized } if finalized == expected_finalized
                ));
                assert_eq!(counting_store.put_count(), 0, "idempotent restart writes zero rows");
                assert_eq!(
                    hits_b.load(Ordering::Relaxed),
                    hits_b_before,
                    "idempotent restart fetches zero already-published blocks"
                );

                // Mid-segment crash recovery while switching from Node A (then killed) to Node B.
                let crash_archive = sim.archive("crash-recover/", &config).await;
                let faulty = Arc::new(FaultyStore::new(
                    Arc::clone(&crash_archive.store),
                    vec![
                        PutFault { when: PutMatch::Index(2), kind: FaultKind::BeforeWrite },
                        PutFault { when: PutMatch::Index(3), kind: FaultKind::BeforeWrite },
                    ],
                ));
                let mut crash_opts = fast_options();
                crash_opts.max_batch_rows = 4;
                crash_opts.max_put_attempts = 2;
                let src_a = Arc::new(
                    RemoteBlockSource::connect(
                        std::slice::from_ref(&url_a),
                        fixture.verifier(),
                        chain_id,
                        genesis_hash,
                        RemoteBlockSourceOptions {
                            auth_token: Some(token.clone()),
                            ..RemoteBlockSourceOptions::default()
                        },
                    )
                    .unwrap(),
                );
                let pub_crash = publisher(
                    ExowareArchive::new(faulty),
                    src_a,
                    fixture.verifier(),
                    config,
                    crash_opts,
                )
                .await;
                assert!(pub_crash.step().await.is_err(), "mid-segment crash fails step");
                assert_eq!(
                    ExowareArchive::<ExowareStore>::highest_marker(&crash_archive.store.session())
                        .await
                        .unwrap(),
                    None,
                    "no marker committed after partial write"
                );
                // Shut down Node A completely and recover using [Node A (dead), Node B (live)].
                let _ = stop_a.send(());
                let (recover_stop_tx, recover_stop_rx) = oneshot::channel::<()>();
                let recover_src = Arc::new(
                    RemoteBlockSource::connect(
                        &[url_a, url_b],
                        fixture.verifier(),
                        chain_id,
                        genesis_hash,
                        RemoteBlockSourceOptions {
                            auth_token: Some(token),
                            cooldown: Duration::from_secs(5),
                            ..RemoteBlockSourceOptions::default()
                        },
                    )
                    .unwrap(),
                );
                let writer = ArchiveWriter {
                    store: Arc::clone(&crash_archive.store),
                    source: recover_src,
                    verifier: fixture.verifier(),
                    config,
                    options: fast_options(),
                    provision: false,
                };
                let writer_task = tokio::spawn(writer.run_until(async move {
                    let _ = recover_stop_rx.await;
                }));
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        if ExowareArchive::<ExowareStore>::highest_marker(
                            &crash_archive.store.session(),
                        )
                        .await
                        .unwrap()
                        .is_some_and(|h| h.segment >= 4)
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                })
                .await
                .expect("ArchiveWriter recovers cleanly on Node B");
                let _ = recover_stop_tx.send(());
                writer_task.await.unwrap().unwrap();
                assert_eq!(
                    dump(crash_archive.store.as_ref()).await,
                    dump(baseline.store.as_ref()).await,
                    "crash recovery across switched upstream is byte-identical"
                );
                let _ = stop_b.send(());
            })
            .await
            .expect("test timed out");
        }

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
                let p =
                    publisher(archive.clone(), source, fixture.verifier(), config, fast_options())
                        .await;

                // Segments 0 and 1 succeed by failing over to node 4 and bisecting its tight cap.
                assert!(matches!(
                    p.step().await.unwrap(),
                    StepOutcome::Advanced { segment: 0, .. }
                ));
                assert!(matches!(
                    p.step().await.unwrap(),
                    StepOutcome::Advanced { segment: 1, .. }
                ));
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
                assert!(matches!(
                    p.step().await.unwrap(),
                    StepOutcome::Advanced { segment: 2, .. }
                ));
                assert!(
                    pruned_hits.load(Ordering::Relaxed) > 0,
                    "segment 2 must fail over to node 3"
                );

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
                    fn receipts(
                        &self,
                        number: u64,
                    ) -> Result<Option<Vec<BaseReceipt>>, ArchiveError> {
                        self.inner.receipts(number)
                    }
                    fn senders(&self, number: u64) -> Result<Option<Vec<Address>>, ArchiveError> {
                        self.inner.senders(number)
                    }
                    fn account_changes(
                        &self,
                        number: u64,
                    ) -> Result<Vec<AccountChange>, ArchiveError> {
                        self.inner.account_changes(number)
                    }
                    fn storage_changes(
                        &self,
                        number: u64,
                    ) -> Result<Vec<StorageChange>, ArchiveError> {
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
                let slow_server = ExportServer::new(
                    slow_node,
                    chain_id,
                    genesis_hash,
                    slow_cfg.clone(),
                );
                let slow_router = slow_server.router().layer(axum::middleware::from_fn({
                    let hits = Arc::clone(&timeout_hits);
                    move |req: axum::http::Request<axum::body::Body>,
                          next: axum::middleware::Next| {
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
                    publisher(tiny_archive, tiny_src, fixture.verifier(), config, fast_options())
                        .await;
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
                let (h1_url, h1_hits, stop_h1, _) = spawn_export_server(
                    node1,
                    chain_id,
                    genesis_hash,
                    ExportServerConfig::default(),
                )
                .await;
                let (h2_url, _, stop_h2, _) = spawn_export_server(
                    node2,
                    chain_id,
                    genesis_hash,
                    ExportServerConfig::default(),
                )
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
                let mut marker0 =
                    ExowareArchive::<ExowareStore>::marker(&archive_q.store.session(), 0)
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
                let p_retry = publisher(
                    archive_q,
                    dead_and_mismatch,
                    fixture.verifier(),
                    config,
                    fast_options(),
                )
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
                                            RawExportBlock::encode_block(
                                                &fixture.blocks[n as usize],
                                            )
                                            .unwrap()
                                        })
                                        .collect()
                                };
                                ExportBlocksResponse {
                                    finalized: status.finalized.unwrap(),
                                    blocks,
                                }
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
                    publisher(archive_pf.clone(), pf_source, fixture.verifier(), config, pf_opts)
                        .await;
                assert!(matches!(
                    p_pf.step().await.unwrap(),
                    StepOutcome::Advanced { segment: 0, .. }
                ));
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
        async fn startup_identity_mismatch_halts_before_provisioning_config() {
            tokio::time::timeout(TEST_TIMEOUT, async {
                let sim = TestSimulator::start().await;
                let fixture = Arc::new(ChainFixture::standard());
                let chain_id = fixture.chain_spec.chain.id();
                let genesis_hash = fixture.blocks[0].hash();
                let wrong_chain_id = chain_id + 1;

                let wrong_node1 = Arc::new(FixtureNode::new(Arc::clone(&fixture)));
                let wrong_node2 = Arc::new(FixtureNode::new(Arc::clone(&fixture)));
                let right_node = Arc::new(FixtureNode::new(Arc::clone(&fixture)));

                let (wrong_url1, _hits1, stop_w1, _t1) = spawn_export_server(
                    wrong_node1,
                    wrong_chain_id,
                    genesis_hash,
                    ExportServerConfig::default(),
                )
                .await;
                let (wrong_url2, _hits2, stop_w2, _t2) = spawn_export_server(
                    wrong_node2,
                    wrong_chain_id,
                    genesis_hash,
                    ExportServerConfig::default(),
                )
                .await;
                let (right_url, _hits_r, stop_r, _tr) = spawn_export_server(
                    right_node,
                    chain_id,
                    genesis_hash,
                    ExportServerConfig::default(),
                )
                .await;

                // 1. Single mismatched upstream with --provision halts terminally with
                //    LinkDisabled and leaves the empty Exoware namespace unprovisioned.
                let store1 = sim.store("writer-mismatch-single/");
                let src1 = Arc::new(
                    RemoteBlockSource::connect(
                        std::slice::from_ref(&wrong_url1),
                        fixture.verifier(),
                        chain_id,
                        genesis_hash,
                        RemoteBlockSourceOptions::default(),
                    )
                    .expect("connect source"),
                );
                let writer1 = ArchiveWriter {
                    store: Arc::clone(&store1),
                    source: src1,
                    verifier: fixture.verifier(),
                    config: ArchiveConfig::new(chain_id, genesis_hash, 4, 0, None).unwrap(),
                    options: fast_options(),
                    provision: true,
                };
                let res1 = writer1.run_until(std::future::pending()).await;
                assert!(
                    matches!(res1, Err(ArchiveError::LinkDisabled { .. })),
                    "mismatched upstream must halt terminally with LinkDisabled, got {res1:?}"
                );
                assert_eq!(
                    ExowareArchive::<ExowareStore>::read_config(&store1.session()).await.unwrap(),
                    None,
                    "0x00 config row must not be provisioned when upstream chain mismatches"
                );

                // 2. Quorum=2 with 2 mismatched upstreams and 1 matching upstream cannot reach
                //    quorum, so it also halts terminally before provisioning 0x00.
                let store2 = sim.store("writer-mismatch-quorum/");
                let src2 = Arc::new(
                    RemoteBlockSource::connect(
                        &[wrong_url1, wrong_url2, right_url],
                        fixture.verifier(),
                        chain_id,
                        genesis_hash,
                        RemoteBlockSourceOptions {
                            quorum: 2,
                            ..RemoteBlockSourceOptions::default()
                        },
                    )
                    .expect("connect quorum source"),
                );
                let writer2 = ArchiveWriter {
                    store: Arc::clone(&store2),
                    source: src2,
                    verifier: fixture.verifier(),
                    config: ArchiveConfig::new(chain_id, genesis_hash, 4, 0, None).unwrap(),
                    options: fast_options(),
                    provision: true,
                };
                let res2 = writer2.run_until(std::future::pending()).await;
                assert!(
                    matches!(res2, Err(ArchiveError::LinkDisabled { .. })),
                    "quorum-impossible chain mismatch must halt with LinkDisabled, got {res2:?}"
                );
                assert_eq!(
                    ExowareArchive::<ExowareStore>::read_config(&store2.session()).await.unwrap(),
                    None,
                    "0x00 config row must not be provisioned when quorum cannot match chain"
                );

                let _ = stop_w1.send(());
                let _ = stop_w2.send(());
                let _ = stop_r.send(());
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
    }
}
