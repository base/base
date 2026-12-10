//! HTTP/2 [`HistoryReader`] and [`ArchiveStateSession`] client connecting a remote execution node
//! to a standalone [`crate::ArchiveServer`] colocated on the Exoware host.
//!
//! The remote node keeps its own local [`NodeState`] (`canonical_hash`, archive-head state
//! fallback for [`StateChangeLookup::UnchangedAt`], and `Bytecodes`) and runs [`BlockVerifier`]
//! locally on every block, transaction, receipt, Regolith deposit nonce, and log response, so an
//! untrusted or compromised standalone reader cannot inject forged chain data.

use std::{
    fmt,
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use alloy_consensus::{Header, constants::KECCAK_EMPTY};
use alloy_primitives::{Address, B256, Bloom, Bytes as AlloyBytes, U256};
use async_trait::async_trait;
use base_archive::{
    AccountChange, AccountInfo, ArchiveDomain, ArchiveError, ArchiveMetrics, ArchiveStateSession,
    ArchivedBlock, ArchivedLog, BlockBody, BlockVerifier, HashLookup, HistoryReader, LogFilter,
    StorageChange,
};
use base_common_consensus::{BaseReceipt, BaseTimeUpdateTx};
use bytes::Bytes;
use http::{
    Method, StatusCode, Version,
    header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue},
};
use reqwest::Url;
use tokio::sync::{Notify, OnceCell, oneshot};
use tracing::{error, warn};

use crate::{
    ArchiveConfig, ArchiveReader, BlockCodec, BlockRangeRequest, BlockRequest, BlockResponse,
    BlocksWithReceiptsResponse, CONTENT_TYPE_BINARY, ChangeRow, ChangesetWindow,
    ConcludeStateRequest, DEFAULT_MAX_RESPONSE_BYTES, DEFAULT_PREFETCH_BLOCKS,
    DEFAULT_PREFETCH_BYTES, ExowareStore, HashRequest, LogsRequest, LogsResponse,
    MAX_ERROR_BODY_BYTES, MAX_STATE_BATCH_KEYS, OpenAttemptGuard, OpenStateRequest,
    OpenStateResponse, ROUTE_BLOCK, ROUTE_BLOCKS_WITH_RECEIPTS, ROUTE_CONFIG, ROUTE_LOGS,
    ROUTE_STATE_CONCLUDE, ROUTE_STATE_OPEN, ROUTE_STATE_RESOLVE, ROUTE_TX_BY_HASH,
    ROUTE_TX_LOCATION, RawBlockRows, ReadMemo, ResolveStateRequest, ResolveStateResponse,
    StateChangeLookup, StateLookupKey, StateLookupValue, StateSnapshot, TxByHashResponse,
    TxLocationResponse, WireError,
};

/// Default balanced HTTP/2 connections maintained by [`RemoteHttpClient`].
pub const DEFAULT_REMOTE_CONNECTIONS: usize = 8;

/// Maximum balanced HTTP/2 connections accepted by [`RemoteHttpClient`].
pub const MAX_REMOTE_CONNECTIONS: usize = 64;

/// Coalescing window during which concurrent speculative `warm_key` calls merge into one batched
/// [`ROUTE_STATE_RESOLVE`] HTTP/2 request.
pub const WARM_COALESCE_WINDOW: Duration = Duration::from_micros(500);

/// Runtime options for [`RemoteHistoryReader`].
#[derive(Clone)]
pub struct RemoteReaderOptions {
    /// Budget covering non-execution HTTP requests and lazy open handshake.
    pub budget: Duration,
    /// Delay before retrying a failed lazy handshake open.
    pub retry_after: Duration,
    /// Per-execution changeset prefetch budget requested on [`ROUTE_STATE_OPEN`]; `0` disables
    /// changeset window prefetching.
    pub prefetch_bytes: usize,
    /// Blocks after the base block requested in the changeset prefetch window.
    pub prefetch_blocks: u64,
    /// Hard client-side cap on any single HTTP response body (enforced incrementally on chunks).
    pub max_response_bytes: usize,
    /// Independent HTTP/2 connections to the standalone reader (`1..=64`).
    pub connections: usize,
    /// Optional local node history retention in blocks. When set, handshake disables the remote
    /// link if `min_retention_blocks <= config.blocks_per_segment` so `UnchangedAt` fallbacks
    /// cannot silently fail against locally pruned state.
    pub min_retention_blocks: Option<u64>,
    /// Allow plaintext `http://` to non-loopback hosts (only safe over an encrypted private
    /// tunnel such as `WireGuard` or a mutual-TLS mesh). Default: `false`.
    pub allow_insecure_http: bool,
    /// Optional shared Bearer token sent as `Authorization: Bearer <token>`.
    pub auth_token: Option<String>,
    /// Optional custom root CA PEM certificate for verifying private TLS deployments.
    pub ca_cert_pem: Option<Vec<u8>>,
}

impl fmt::Debug for RemoteReaderOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteReaderOptions")
            .field("budget", &self.budget)
            .field("retry_after", &self.retry_after)
            .field("prefetch_bytes", &self.prefetch_bytes)
            .field("prefetch_blocks", &self.prefetch_blocks)
            .field("max_response_bytes", &self.max_response_bytes)
            .field("connections", &self.connections)
            .field("min_retention_blocks", &self.min_retention_blocks)
            .field("allow_insecure_http", &self.allow_insecure_http)
            .field("auth_token", &self.auth_token.as_ref().map(|_| "<redacted>"))
            .field("ca_cert_pem", &self.ca_cert_pem.as_ref().map(|_| "<pem>"))
            .finish()
    }
}

impl Default for RemoteReaderOptions {
    fn default() -> Self {
        Self {
            budget: Duration::from_secs(5),
            retry_after: Duration::from_secs(2),
            prefetch_bytes: DEFAULT_PREFETCH_BYTES,
            prefetch_blocks: DEFAULT_PREFETCH_BLOCKS,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            connections: DEFAULT_REMOTE_CONNECTIONS,
            min_retention_blocks: None,
            allow_insecure_http: false,
            auth_token: None,
            ca_cert_pem: None,
        }
    }
}

/// Balanced pool of HTTP/2 `reqwest` clients enforcing redirect refusal, redacted errors, Bearer
/// auth, and streaming response byte bounds.
pub struct RemoteHttpClient {
    /// Normalized base URL without trailing slash.
    pub base_url: String,
    /// Independent HTTP/2 clients rotated round-robin to prevent head-of-line blocking.
    pub clients: Vec<reqwest::Client>,
    /// Round-robin selector.
    pub next: AtomicUsize,
    /// Pre-validated `Authorization: Bearer <token>` header, if configured.
    pub auth_header: Option<HeaderValue>,
    /// Default client-side response body cap.
    pub max_response_bytes: usize,
}

impl fmt::Debug for RemoteHttpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteHttpClient")
            .field("connections", &self.clients.len())
            .field("auth_enabled", &self.auth_header.is_some())
            .field("max_response_bytes", &self.max_response_bytes)
            .finish_non_exhaustive()
    }
}

impl RemoteHttpClient {
    /// Connects a balanced HTTP/2 client pool to a standalone reader `url`.
    pub fn connect(url: &str, options: &RemoteReaderOptions) -> Result<Self, ArchiveError> {
        Self::connect_with_labels(
            url,
            options,
            crate::READER_TOKEN_ENV,
            "--archive.remote.allow-insecure-http",
        )
    }

    /// Connects a balanced HTTP/2 client pool to `url`, naming `token_env` and `insecure_flag`
    /// in validation errors.
    pub fn connect_with_labels(
        url: &str,
        options: &RemoteReaderOptions,
        token_env: &str,
        insecure_flag: &str,
    ) -> Result<Self, ArchiveError> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let parsed = Url::parse(url).map_err(|err| ArchiveError::InvalidConfig {
            reason: format!(
                "invalid remote archive URL: {}",
                ExowareStore::redact_userinfo(&err.to_string())
            ),
        })?;
        let scheme = parsed.scheme();
        if scheme != "http" && scheme != "https" {
            return Err(ArchiveError::InvalidConfig {
                reason: format!(
                    "unsupported remote archive URL scheme {scheme:?}; expected http or https"
                ),
            });
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(ArchiveError::InvalidConfig {
                reason: format!(
                    "remote archive URL must not embed credentials; set {token_env} instead"
                ),
            });
        }
        if scheme == "http" && !Self::is_loopback_host(parsed.host_str()) {
            if !options.allow_insecure_http {
                return Err(ArchiveError::InvalidConfig {
                    reason: format!(
                        "plaintext http:// is only allowed for loopback hosts; use https:// or pass {insecure_flag} for an encrypted private tunnel"
                    ),
                });
            }
            warn!(
                "connecting over plaintext http:// to a non-loopback host; ensure transport is protected by an encrypted tunnel"
            );
        }
        let auth_header = match options.auth_token.as_deref() {
            None => None,
            Some("") => {
                return Err(ArchiveError::InvalidConfig {
                    reason: "remote archive auth token must not be empty".to_string(),
                });
            }
            Some(token) => {
                let header = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| {
                    ArchiveError::InvalidConfig {
                        reason: "remote archive auth token contains invalid HTTP header bytes"
                            .to_string(),
                    }
                })?;
                Some(header)
            }
        };
        let connections = options.connections.clamp(1, MAX_REMOTE_CONNECTIONS);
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
        trimmed.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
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
                    "remote response declares {declared} bytes, exceeding {limit}-byte limit"
                ),
            });
        }
        let capacity = response
            .content_length()
            .and_then(|len| usize::try_from(len).ok())
            .map_or(0, |len| len.min(limit).min(1024 * 1024));
        let mut out = Vec::with_capacity(capacity);
        while let Some(chunk) = response.chunk().await.map_err(|err| {
            ArchiveError::store("remote", ExowareStore::redact_userinfo(&err.to_string()))
        })? {
            if out.len().saturating_add(chunk.len()) > limit {
                return Err(ArchiveError::LimitExceeded {
                    reason: format!("remote response exceeded {limit}-byte limit"),
                });
            }
            out.extend_from_slice(&chunk);
        }
        Ok(Bytes::from(out))
    }

    /// Sends one HTTP/2 request to `route` bounded by `deadline`, returning `(body, http_version)`
    /// or `(ArchiveError, hash_resolved)`.
    pub async fn call_with_version(
        &self,
        method: Method,
        route: &str,
        body: Option<Bytes>,
        deadline: Instant,
    ) -> Result<(Bytes, Version), (ArchiveError, bool)> {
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
                (
                    ArchiveError::store("remote", ExowareStore::redact_userinfo(&err.to_string())),
                    false,
                )
            })?;
            let status = response.status();
            let version = response.version();
            if status == StatusCode::OK {
                let bytes = Self::read_bounded_body(response, self.max_response_bytes)
                    .await
                    .map_err(|err| (err, false))?;
                return Ok((bytes, version));
            }
            let err_bytes =
                Self::read_bounded_body(response, MAX_ERROR_BODY_BYTES).await.unwrap_or_default();
            if let Ok(wire_err) = WireError::decode(&err_bytes) {
                return Err(wire_err.into_archive());
            }
            let err = if status == StatusCode::UNAUTHORIZED {
                ArchiveError::store("auth", "remote archive reader rejected credentials")
            } else {
                ArchiveError::store(
                    "remote",
                    format!("remote archive reader returned HTTP {}", status.as_u16()),
                )
            };
            Err((err, false))
        })
        .await
        .map_err(|_| (ArchiveError::store("remote", "remote archive request timed out"), false))?
    }

    /// Sends one HTTP/2 request to `route` bounded by `deadline`, discarding the HTTP version.
    pub async fn call(
        &self,
        method: Method,
        route: &str,
        body: Option<Bytes>,
        deadline: Instant,
    ) -> Result<Bytes, (ArchiveError, bool)> {
        self.call_with_version(method, route, body, deadline).await.map(|(bytes, _)| bytes)
    }
}

/// Pending speculative key lookup waiting for the next batched [`ROUTE_STATE_RESOLVE`] flush.
#[derive(Debug)]
pub struct PendingWarm {
    /// Key to resolve.
    pub key: StateLookupKey,
    /// Channel delivering the resolved wire value for [`Self::key`].
    pub reply: oneshot::Sender<Result<StateLookupValue, ArchiveError>>,
}

/// Coalescing queue merging concurrent `warm_key` calls into batched HTTP/2 resolve requests.
#[derive(Debug, Default)]
pub struct WarmQueue {
    /// Keys waiting to be flushed.
    pub pending: Vec<PendingWarm>,
    /// Monotonic sequence number assigned to the next pushed entry.
    pub next_seq: u64,
    /// Sequence number of the frontmost entry still in [`Self::pending`]; any caller whose
    /// `seq < drained_seq` has already been drained into an in-flight batch.
    pub drained_seq: u64,
    /// Whether a leader task is currently collecting the next batch before draining.
    pub leader_active: bool,
}

/// Releases batch leadership and wakes remaining pending callers if a leader is cancelled while
/// collecting a batch.
#[derive(Debug)]
pub struct WarmLeaderGuard<'a> {
    /// Queue protected by this leader.
    pub queue: &'a Mutex<WarmQueue>,
    /// Waiter handoff notifier woken if pending entries remain when leadership is released.
    pub handoff: &'a Notify,
    /// True until the leader drains its batch and releases leadership normally.
    pub active: bool,
}

impl Drop for WarmLeaderGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
            queue.leader_active = false;
            if !queue.pending.is_empty() {
                self.handoff.notify_waiters();
            }
        }
    }
}

/// Pinned remote [`ArchiveStateSession`] spanning one historical EVM execution.
///
/// Serves prefetched changeset windows locally in zero round trips, coalesces speculative
/// `warm_key` reads into batched HTTP/2 [`ROUTE_STATE_RESOLVE`] requests, verifies
/// [`StateChangeLookup::UnchangedAt`] head hashes against the local node, and delegates unchanged
/// keys to local [`crate::NodeState`].
pub struct RemoteStateSession {
    /// Block whose post-state this session serves.
    pub number: u64,
    /// Pinned stateless snapshot returned by [`ROUTE_STATE_OPEN`].
    pub snapshot: StateSnapshot,
    /// Whether the remote archive has retention enabled (requires [`ROUTE_STATE_CONCLUDE`]).
    pub retain_segments_enabled: bool,
    /// Prefetched account changesets for `number + 1..=accounts.frontier`.
    pub accounts: ChangesetWindow<AccountChange>,
    /// Prefetched storage changesets for `number + 1..=storage.frontier`.
    pub storage: ChangesetWindow<StorageChange>,
    /// Per-execution resolved account memo.
    pub accounts_read: ReadMemo<Address, Option<AccountInfo>>,
    /// Per-execution resolved storage memo.
    pub storage_read: ReadMemo<(Address, B256), U256>,
    /// Archive head once verified against the local node's canonical hash.
    pub node_head: OnceLock<u64>,
    /// Shared HTTP/2 client pool.
    pub client: Arc<RemoteHttpClient>,
    /// Local execution node state.
    pub node: Arc<dyn base_archive::NodeState>,
    /// Execution deadline.
    pub deadline: Instant,
    /// Speculative warm-key batching queue.
    pub warm_queue: Mutex<WarmQueue>,
    /// Wakes the active batch leader early once [`MAX_STATE_BATCH_KEYS`] keys accumulate.
    pub warm_full: Notify,
    /// Wakes pending callers when batch leadership becomes available for remaining queued keys.
    pub warm_handoff: Notify,
}

impl fmt::Debug for RemoteStateSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteStateSession")
            .field("number", &self.number)
            .field("snapshot", &self.snapshot)
            .field("retain_segments_enabled", &self.retain_segments_enabled)
            .field("account_frontier", &self.accounts.frontier)
            .field("storage_frontier", &self.storage.frontier)
            .finish_non_exhaustive()
    }
}

impl RemoteStateSession {
    /// Verifies `head_block`'s canonical hash on the local node once per execution session.
    async fn verified_node_head(
        &self,
        head_block: u64,
        head_hash: B256,
    ) -> Result<u64, ArchiveError> {
        if head_block != self.snapshot.head_block || head_hash != self.snapshot.head_hash {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::Marker,
                format!(
                    "remote reader returned head ({head_block}, {head_hash}), expected pinned ({}, {})",
                    self.snapshot.head_block, self.snapshot.head_hash
                ),
            ));
        }
        if let Some(verified) = self.node_head.get() {
            return Ok(*verified);
        }
        ArchiveMetrics::node_head_checks().increment(1);
        let node_hash = self.node.canonical_hash(head_block).await?;
        if node_hash != Some(head_hash) {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::Marker,
                format!(
                    "node hash of archive head block {head_block} is {node_hash:?}, remote reader claims {head_hash}"
                ),
            ));
        }
        Ok(*self.node_head.get_or_init(|| head_block))
    }

    /// Sends one pinned [`ROUTE_STATE_RESOLVE`] batch for `keys` and validates value alignment.
    pub async fn resolve_batch(
        &self,
        keys: &[StateLookupKey],
    ) -> Result<Vec<StateLookupValue>, ArchiveError> {
        let req = ResolveStateRequest {
            base: self.number,
            account_frontier: self.accounts.frontier,
            storage_frontier: self.storage.frontier,
            snapshot: Some(self.snapshot),
            fresh: false,
            keys: keys.to_vec(),
        };
        let body = self
            .client
            .call(Method::POST, ROUTE_STATE_RESOLVE, Some(req.encode()), self.deadline)
            .await
            .map_err(|(err, _)| err)?;
        let resp = ResolveStateResponse::decode(&body)
            .map_err(ArchiveReader::<ExowareStore, crate::NoNodeState>::integrity)?;
        if resp.values.len() != keys.len() {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::StateHistory,
                format!(
                    "remote reader returned {} state values for {} requested keys",
                    resp.values.len(),
                    keys.len()
                ),
            ));
        }
        for (key, value) in keys.iter().zip(&resp.values) {
            let matches = matches!(
                (key, value),
                (StateLookupKey::Account(_), StateLookupValue::Account(_))
                    | (StateLookupKey::Storage(_, _), StateLookupValue::Storage(_))
            );
            if !matches {
                return Err(ArchiveError::unavailable(
                    ArchiveDomain::StateHistory,
                    "remote reader returned mismatched state value variant",
                ));
            }
        }
        Ok(resp.values)
    }

    /// Resolves a single key through the coalescing speculative batch queue.
    ///
    /// Leadership covers only collecting and draining one batch (at most [`MAX_STATE_BATCH_KEYS`]
    /// keys): once a leader drains its batch, it immediately hands off leadership to any remaining
    /// queued callers and returns as soon as its own batch completes, so its `ReadMemo` cell never
    /// stays locked across subsequent unrelated batches.
    async fn enqueue_warm(&self, key: StateLookupKey) -> Result<StateLookupValue, ArchiveError> {
        let (tx, mut rx) = oneshot::channel();
        let my_seq = {
            let mut queue = self.warm_queue.lock().unwrap_or_else(PoisonError::into_inner);
            let seq = queue.next_seq;
            queue.next_seq = queue.next_seq.saturating_add(1);
            queue.pending.push(PendingWarm { key, reply: tx });
            if queue.pending.len() >= MAX_STATE_BATCH_KEYS {
                self.warm_full.notify_one();
            }
            seq
        };

        loop {
            let notified = self.warm_handoff.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let action = {
                let mut queue = self.warm_queue.lock().unwrap_or_else(PoisonError::into_inner);
                if my_seq < queue.drained_seq {
                    None
                } else if !queue.leader_active {
                    queue.leader_active = true;
                    Some(true)
                } else {
                    Some(false)
                }
            };

            match action {
                None => break,
                Some(false) => {
                    tokio::select! {
                        res = &mut rx => {
                            return res.map_err(|_| {
                                ArchiveError::store("remote", "speculative batch cancelled")
                            })?;
                        }
                        () = &mut notified => {}
                    }
                }
                Some(true) => {
                    let mut guard = WarmLeaderGuard {
                        queue: &self.warm_queue,
                        handoff: &self.warm_handoff,
                        active: true,
                    };
                    let full = self.warm_full.notified();
                    tokio::pin!(full);
                    full.as_mut().enable();
                    let needs_coalesce = {
                        let queue = self.warm_queue.lock().unwrap_or_else(PoisonError::into_inner);
                        queue.pending.len() < MAX_STATE_BATCH_KEYS
                    };
                    if needs_coalesce {
                        tokio::select! {
                            () = tokio::time::sleep(WARM_COALESCE_WINDOW) => {}
                            () = &mut full => {}
                        }
                    }
                    let (mut batch, drained_seq) = {
                        let mut queue =
                            self.warm_queue.lock().unwrap_or_else(PoisonError::into_inner);
                        let take = queue.pending.len().min(MAX_STATE_BATCH_KEYS);
                        let batch = queue.pending.drain(..take).collect::<Vec<_>>();
                        queue.drained_seq = queue.drained_seq.saturating_add(take as u64);
                        queue.leader_active = false;
                        guard.active = false;
                        if !queue.pending.is_empty() {
                            self.warm_handoff.notify_waiters();
                        }
                        (batch, queue.drained_seq)
                    };
                    batch.retain(|item| !item.reply.is_closed());
                    if !batch.is_empty() {
                        let keys: Vec<StateLookupKey> = batch.iter().map(|item| item.key).collect();
                        match self.resolve_batch(&keys).await {
                            Ok(values) => {
                                for (item, value) in batch.into_iter().zip(values) {
                                    let _ = item.reply.send(Ok(value));
                                }
                            }
                            Err(err) => {
                                for item in batch {
                                    let _ = item.reply.send(Err(err.clone()));
                                }
                            }
                        }
                    }
                    if my_seq < drained_seq {
                        break;
                    }
                }
            }
        }

        rx.await.map_err(|_| ArchiveError::store("remote", "speculative batch cancelled"))?
    }

    async fn finish_account(
        &self,
        address: Address,
        lookup: StateChangeLookup<Option<AccountInfo>>,
    ) -> Result<Option<AccountInfo>, ArchiveError> {
        match lookup {
            StateChangeLookup::Changed(value) => Ok(value),
            StateChangeLookup::UnchangedAt { head_block, head_hash } => {
                let head = self.verified_node_head(head_block, head_hash).await?;
                ArchiveMetrics::node_state_reads().increment(1);
                self.node.account_at(head, address).await
            }
        }
    }

    async fn finish_storage(
        &self,
        address: Address,
        slot: B256,
        lookup: StateChangeLookup<U256>,
    ) -> Result<U256, ArchiveError> {
        match lookup {
            StateChangeLookup::Changed(value) => Ok(value),
            StateChangeLookup::UnchangedAt { head_block, head_hash } => {
                let head = self.verified_node_head(head_block, head_hash).await?;
                ArchiveMetrics::node_state_reads().increment(1);
                self.node.storage_at(head, address, slot).await
            }
        }
    }
}

#[async_trait]
impl ArchiveStateSession for RemoteStateSession {
    async fn account(&self, address: Address) -> Result<Option<AccountInfo>, ArchiveError> {
        if let Some(change) = self.accounts.find(|c| c.address.cmp(&address)) {
            return Ok(change.before);
        }
        let cell = Arc::clone(
            self.accounts_read
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(address)
                .or_default(),
        );
        cell.get_or_try_init(|| async {
            let values = self.resolve_batch(&[StateLookupKey::Account(address)]).await?;
            let StateLookupValue::Account(lookup) = values[0] else {
                return Err(ArchiveError::unavailable(
                    ArchiveDomain::StateHistory,
                    "expected account value",
                ));
            };
            self.finish_account(address, lookup).await
        })
        .await
        .copied()
    }

    async fn storage(&self, address: Address, key: B256) -> Result<U256, ArchiveError> {
        if let Some(change) = self.storage.find(|c| (c.address, c.slot).cmp(&(address, key))) {
            return Ok(change.before);
        }
        let cell = Arc::clone(
            self.storage_read
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry((address, key))
                .or_default(),
        );
        cell.get_or_try_init(|| async {
            let values = self.resolve_batch(&[StateLookupKey::Storage(address, key)]).await?;
            let StateLookupValue::Storage(lookup) = values[0] else {
                return Err(ArchiveError::unavailable(
                    ArchiveDomain::StateHistory,
                    "expected storage value",
                ));
            };
            self.finish_storage(address, key, lookup).await
        })
        .await
        .copied()
    }

    async fn conclude(&self, outcome: Result<(), ArchiveError>) -> Result<(), ArchiveError> {
        if self.retain_segments_enabled {
            let req = ConcludeStateRequest {
                lowest_block: self.number,
                store_floor: self.snapshot.store_floor,
            };
            self.client
                .call(Method::POST, ROUTE_STATE_CONCLUDE, Some(req.encode()), self.deadline)
                .await
                .map_err(|(err, _)| err)?;
        }
        if let Err(ArchiveError::Unavailable { domain, reason }) = &outcome {
            ArchiveMetrics::faults(domain.name()).increment(1);
            warn!(domain = domain.name(), reason = %reason, "archive answer rejected");
        }
        outcome
    }

    fn supports_speculation(&self) -> bool {
        true
    }

    fn known_account(&self, address: Address) -> Option<Option<AccountInfo>> {
        if let Some(change) = self.accounts.find(|c| c.address.cmp(&address)) {
            return Some(change.before);
        }
        let read = self.accounts_read.lock().unwrap_or_else(PoisonError::into_inner);
        read.get(&address).and_then(|cell| cell.get().copied())
    }

    fn known_storage(&self, address: Address, key: B256) -> Option<U256> {
        if let Some(change) = self.storage.find(|c| (c.address, c.slot).cmp(&(address, key))) {
            return Some(change.before);
        }
        let read = self.storage_read.lock().unwrap_or_else(PoisonError::into_inner);
        read.get(&(address, key)).and_then(|cell| cell.get().copied())
    }

    async fn warm_key(&self, address: Address, slot: Option<B256>) {
        let known = slot.map_or_else(
            || self.known_account(address).is_some(),
            |slot| self.known_storage(address, slot).is_some(),
        );
        if known {
            ArchiveMetrics::speculative_reads_unneeded().increment(1);
            return;
        }
        match slot {
            None => {
                let cell = Arc::clone(
                    self.accounts_read
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .entry(address)
                        .or_default(),
                );
                let _ = cell
                    .get_or_try_init(|| async {
                        ArchiveMetrics::speculative_reads().increment(1);
                        let StateLookupValue::Account(lookup) =
                            self.enqueue_warm(StateLookupKey::Account(address)).await?
                        else {
                            return Err(ArchiveError::unavailable(
                                ArchiveDomain::StateHistory,
                                "expected account value",
                            ));
                        };
                        self.finish_account(address, lookup).await
                    })
                    .await;
            }
            Some(slot) => {
                let cell = Arc::clone(
                    self.storage_read
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .entry((address, slot))
                        .or_default(),
                );
                let _ = cell
                    .get_or_try_init(|| async {
                        ArchiveMetrics::speculative_reads().increment(1);
                        let StateLookupValue::Storage(lookup) =
                            self.enqueue_warm(StateLookupKey::Storage(address, slot)).await?
                        else {
                            return Err(ArchiveError::unavailable(
                                ArchiveDomain::StateHistory,
                                "expected storage value",
                            ));
                        };
                        self.finish_storage(address, slot, lookup).await
                    })
                    .await;
            }
        }
    }
}

/// Verified [`HistoryReader`] talking over HTTP/2 to a standalone Exoware-box archive reader.
pub struct RemoteHistoryReader {
    /// Balanced HTTP/2 client pool.
    pub client: Arc<RemoteHttpClient>,
    /// Local execution node state (`canonical_hash`, head state fallback, bytecodes).
    pub node: Arc<dyn base_archive::NodeState>,
    /// Local cryptographic header/body/receipt/sender/Regolith-nonce verifier.
    pub verifier: BlockVerifier,
    /// Expected chain id.
    pub chain_id: u64,
    /// Expected genesis hash.
    pub genesis_hash: B256,
    /// Budgets, retry backoff, prefetch limits, and response size caps.
    pub options: RemoteReaderOptions,
    /// Verified remote archive config, lazily fetched on first request.
    pub config: OnceCell<ArchiveConfig>,
    /// Timestamp and original error of the last failed lazy handshake attempt.
    pub open_failed_at: Mutex<Option<(Instant, ArchiveError)>>,
}

impl fmt::Debug for RemoteHistoryReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteHistoryReader")
            .field("client", &self.client)
            .field("chain_id", &self.chain_id)
            .field("genesis_hash", &self.genesis_hash)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl RemoteHistoryReader {
    /// Creates an unopened remote reader handle; performs `/v1/config` handshake on first read.
    pub fn connect(
        url: &str,
        node: Arc<dyn base_archive::NodeState>,
        verifier: BlockVerifier,
        chain_id: u64,
        genesis_hash: B256,
        options: RemoteReaderOptions,
    ) -> Result<Self, ArchiveError> {
        let client = Arc::new(RemoteHttpClient::connect(url, &options)?);
        Ok(Self {
            client,
            node,
            verifier,
            chain_id,
            genesis_hash,
            options,
            config: OnceCell::new(),
            open_failed_at: Mutex::default(),
        })
    }

    fn integrity(err: ArchiveError) -> ArchiveError {
        match err {
            ArchiveError::Decode { domain, reason } => ArchiveError::Unavailable { domain, reason },
            other => other,
        }
    }

    fn record_result<T>(result: Result<T, ArchiveError>) -> Result<T, ArchiveError> {
        if let Err(ArchiveError::Unavailable { domain, reason }) = &result {
            ArchiveMetrics::faults(domain.name()).increment(1);
            warn!(domain = domain.name(), reason = %reason, "remote archive answer rejected");
        }
        result
    }

    /// Returns the original handshake error immediately when a handshake failed within
    /// [`RemoteReaderOptions::retry_after`].
    pub fn check_open_backoff(&self) -> Result<(), ArchiveError> {
        if let Some((at, err)) =
            &*self.open_failed_at.lock().unwrap_or_else(PoisonError::into_inner)
            && at.elapsed() < self.options.retry_after
        {
            return Err(err.clone());
        }
        Ok(())
    }

    /// Fetches and verifies remote [`ArchiveConfig`] on first call.
    pub async fn config(&self, deadline: Instant) -> Result<ArchiveConfig, ArchiveError> {
        if let Some(config) = self.config.get() {
            return Ok(*config);
        }
        self.check_open_backoff()?;
        let config = self
            .config
            .get_or_try_init(|| async {
                self.check_open_backoff()?;
                let mut guard =
                    OpenAttemptGuard { failed_at: &self.open_failed_at, disarmed: false };
                let result = async {
                    let raw = self
                        .client
                        .call(Method::GET, ROUTE_CONFIG, None, deadline)
                        .await
                        .map_err(|(err, _)| err)?;
                    let config = ArchiveConfig::decode(&raw).map_err(Self::integrity)?;
                    let mismatch = if config.chain_id != self.chain_id {
                        Some(format!(
                            "remote archive chain id {} differs from node chain id {}",
                            config.chain_id, self.chain_id
                        ))
                    } else if config.genesis_hash != self.genesis_hash {
                        Some(format!(
                            "remote archive genesis {} differs from node genesis {}",
                            config.genesis_hash, self.genesis_hash
                        ))
                    } else if let Some(min_retention) = self.options.min_retention_blocks
                        && min_retention <= config.blocks_per_segment
                    {
                        Some(format!(
                            "node min-retention-blocks ({min_retention}) must exceed remote archive segment size ({}); raise --archive.remote.min-retention-blocks",
                            config.blocks_per_segment
                        ))
                    } else {
                        None
                    };
                    if let Some(reason) = mismatch {
                        ArchiveMetrics::link_disabled().set(1.0);
                        error!(reason = %reason, "remote archive link disabled");
                        return Err(ArchiveError::LinkDisabled { reason });
                    }
                    ArchiveMetrics::link_disabled().set(0.0);
                    Ok(config)
                }
                .await;
                match result {
                    Ok(config) => {
                        guard.disarmed = true;
                        Ok(config)
                    }
                    Err(err) => {
                        warn!(error = %err, "remote archive reader unavailable; serving local data");
                        *self.open_failed_at.lock().unwrap_or_else(PoisonError::into_inner) =
                            Some((Instant::now(), err.clone()));
                        guard.disarmed = true;
                        Err(err)
                    }
                }
            })
            .await?;
        Ok(*config)
    }

    /// Decodes `raw_header` and verifies `header.number == number` and
    /// `header.hash_slow() == self.node.canonical_hash(number)`. Fails closed if the local node
    /// lacks the canonical header hash.
    pub async fn verify_canonical_header(
        &self,
        number: u64,
        raw_header: &[u8],
    ) -> Result<(Header, B256), ArchiveError> {
        let header = BlockCodec::decode_header(raw_header).map_err(Self::integrity)?;
        if header.number != number {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::Header,
                format!("remote response for block {number} holds header {}", header.number),
            ));
        }
        let hash = header.hash_slow();
        let expected = self.node.canonical_hash(number).await?;
        if expected != Some(hash) {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::Header,
                format!("remote header {number} hashes to {hash}, local canonical is {expected:?}"),
            ));
        }
        Ok((header, hash))
    }

    /// Decodes and cryptographically verifies a full [`RawBlockRows`] locally.
    pub async fn verify_raw_block(
        &self,
        number: u64,
        raw: RawBlockRows,
    ) -> Result<ArchivedBlock, ArchiveError> {
        let (header, hash) = self.verify_canonical_header(number, &raw.header).await?;
        let body = BlockCodec::decode_body(&raw.body).map_err(Self::integrity)?;
        self.verifier.verify_body(&header, &body)?;
        let receipts = BlockCodec::decode_receipts(&raw.receipts).map_err(Self::integrity)?;
        self.verifier.verify_receipts(&header, body.transactions.len(), &receipts)?;
        let senders = BlockCodec::decode_senders(&raw.senders).map_err(Self::integrity)?;
        self.verifier.verify_senders(number, &body.transactions, &senders)?;
        if self.verifier.deposit_nonce_uncovered(header.timestamp)
            && receipts.iter().any(|r| matches!(r, BaseReceipt::Deposit(_)))
        {
            let raw_changes = raw.regolith_account_changes.ok_or_else(|| {
                ArchiveError::unavailable(
                    ArchiveDomain::AccountChanges,
                    format!(
                        "remote block {number} omitted Regolith account changes required for deposit nonce verification"
                    ),
                )
            })?;
            let changes =
                BlockCodec::decode_account_changes(&raw_changes).map_err(Self::integrity)?;
            self.verifier.verify_deposit_nonces(&header, &senders, &receipts, &changes)?;
        }
        Ok(ArchivedBlock { hash, header, body, receipts, senders })
    }

    async fn verify_node_head(
        &self,
        base: u64,
        head_block: u64,
        head_hash: B256,
    ) -> Result<u64, ArchiveError> {
        if head_block < base {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::Marker,
                format!("remote archive head {head_block} is below requested block {base}"),
            ));
        }
        ArchiveMetrics::node_head_checks().increment(1);
        let node_hash = self.node.canonical_hash(head_block).await?;
        if node_hash != Some(head_hash) {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::Marker,
                format!(
                    "node hash of archive head block {head_block} is {node_hash:?}, remote reader claims {head_hash}"
                ),
            ));
        }
        Ok(head_block)
    }

    async fn resolve_point_state(
        &self,
        key: StateLookupKey,
        block: u64,
        fresh: bool,
        deadline: Instant,
    ) -> Result<StateLookupValue, ArchiveError> {
        let req = ResolveStateRequest {
            base: block,
            account_frontier: block,
            storage_frontier: block,
            snapshot: None,
            fresh,
            keys: vec![key],
        };
        let raw = self
            .client
            .call(Method::POST, ROUTE_STATE_RESOLVE, Some(req.encode()), deadline)
            .await
            .map_err(|(err, _)| err)?;
        let resp = ResolveStateResponse::decode(&raw).map_err(Self::integrity)?;
        if resp.values.len() != 1 {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::StateHistory,
                format!("expected 1 state value, got {}", resp.values.len()),
            ));
        }
        Ok(resp.values[0])
    }

    fn decode_window<T: ChangeRow>(
        base: u64,
        head_block: u64,
        max_blocks: u64,
        rows: Vec<Bytes>,
        used: &mut usize,
        budget: usize,
    ) -> Result<ChangesetWindow<T>, ArchiveError> {
        if rows.len() as u64 > max_blocks || base.saturating_add(rows.len() as u64) > head_block {
            return Err(ArchiveError::unavailable(
                T::FAMILY.domain(),
                "remote prefetch window exceeds requested bounds or archive head",
            ));
        }
        let mut window = ChangesetWindow::empty(base);
        for raw in rows {
            let decoded = T::decode(&raw).map_err(Self::integrity)?;
            let cost = T::bytes(&decoded);
            if used.saturating_add(cost) > budget {
                return Err(ArchiveError::unavailable(
                    T::FAMILY.domain(),
                    "remote prefetch window exceeds requested byte budget",
                ));
            }
            *used += cost;
            window.rows.push(Arc::new(decoded));
            window.frontier += 1;
        }
        Ok(window)
    }

    fn extract_logs(
        block_hash: B256,
        header: &Header,
        body: &BlockBody,
        receipts: &[BaseReceipt],
        filter: &LogFilter,
        max_logs: Option<usize>,
        out: &mut Vec<ArchivedLog>,
    ) -> Result<(), ArchiveError> {
        let number = header.number;
        let block_timestamp_ms =
            BaseTimeUpdateTx::extract_timestamp_ms(&body.transactions, number, header.timestamp)
                .ok();
        let mut log_index = 0u64;
        for (tx_index, (tx, receipt)) in body.transactions.iter().zip(receipts).enumerate() {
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
                    if let Some(max) = max_logs
                        && out.len() > max
                    {
                        return Err(ArchiveError::TooManyLogs { max, crossing: number });
                    }
                }
                log_index += 1;
            }
        }
        Ok(())
    }
}

#[async_trait]
impl HistoryReader for RemoteHistoryReader {
    async fn block(&self, number: u64) -> Result<ArchivedBlock, ArchiveError> {
        ArchiveMetrics::requests().increment(1);
        let deadline = Instant::now() + self.options.budget;
        let result = async {
            self.config(deadline).await?;
            let raw = self
                .client
                .call(Method::POST, ROUTE_BLOCK, Some(BlockRequest { number }.encode()), deadline)
                .await
                .map_err(|(err, _)| err)?;
            let resp = BlockResponse::decode(&raw).map_err(Self::integrity)?;
            self.verify_raw_block(number, resp.block).await
        }
        .await;
        Self::record_result(result)
    }

    async fn blocks_with_receipts(
        &self,
        from: u64,
        to: u64,
    ) -> Result<Vec<(Header, BlockBody, Vec<BaseReceipt>)>, ArchiveError> {
        ArchiveMetrics::requests().increment(1);
        if from > to {
            return Err(ArchiveError::LimitExceeded { reason: "from is above to".to_string() });
        }
        let deadline = Instant::now() + self.options.budget;
        let result = async {
            self.config(deadline).await?;
            let raw = self
                .client
                .call(
                    Method::POST,
                    ROUTE_BLOCKS_WITH_RECEIPTS,
                    Some(BlockRangeRequest { from, to }.encode()),
                    deadline,
                )
                .await
                .map_err(|(err, _)| err)?;
            let resp = BlocksWithReceiptsResponse::decode(&raw).map_err(Self::integrity)?;
            let expected_len = to.saturating_sub(from).saturating_add(1);
            if resp.blocks.len() as u64 != expected_len {
                return Err(ArchiveError::unavailable(
                    ArchiveDomain::Header,
                    format!(
                        "remote reader returned {} of {expected_len} blocks for {from}..={to}",
                        resp.blocks.len()
                    ),
                ));
            }
            let mut out = Vec::with_capacity(resp.blocks.len());
            for (expected, item) in (from..=to).zip(resp.blocks) {
                if item.number != expected {
                    return Err(ArchiveError::unavailable(
                        ArchiveDomain::Header,
                        format!(
                            "remote range expected block {expected}, got block {}",
                            item.number
                        ),
                    ));
                }
                let (header, _) = self.verify_canonical_header(expected, &item.header).await?;
                let body = BlockCodec::decode_body(&item.body).map_err(Self::integrity)?;
                self.verifier.verify_body(&header, &body)?;
                let receipts =
                    BlockCodec::decode_receipts(&item.receipts).map_err(Self::integrity)?;
                self.verifier.verify_receipts(&header, body.transactions.len(), &receipts)?;
                if self.verifier.deposit_nonce_uncovered(header.timestamp)
                    && receipts.iter().any(|r| matches!(r, BaseReceipt::Deposit(_)))
                {
                    let (raw_senders, raw_changes) = item.regolith_proof.ok_or_else(|| {
                        ArchiveError::unavailable(
                            ArchiveDomain::AccountChanges,
                            format!("remote block {expected} omitted Regolith deposit proof"),
                        )
                    })?;
                    let senders =
                        BlockCodec::decode_senders(&raw_senders).map_err(Self::integrity)?;
                    self.verifier.verify_senders(expected, &body.transactions, &senders)?;
                    let changes = BlockCodec::decode_account_changes(&raw_changes)
                        .map_err(Self::integrity)?;
                    self.verifier.verify_deposit_nonces(&header, &senders, &receipts, &changes)?;
                }
                out.push((header, body, receipts));
            }
            Ok(out)
        }
        .await;
        Self::record_result(result)
    }

    async fn transaction_by_hash(&self, hash: B256) -> HashLookup<(ArchivedBlock, usize)> {
        ArchiveMetrics::requests().increment(1);
        let deadline = Instant::now() + self.options.budget;
        if let Err(err) = self.config(deadline).await {
            return HashLookup::classify(Err(err), false);
        }
        let raw = match self
            .client
            .call(Method::POST, ROUTE_TX_BY_HASH, Some(HashRequest { hash }.encode()), deadline)
            .await
        {
            Ok(raw) => raw,
            Err((err, resolved)) => {
                let err = Self::record_result::<()>(Err(err)).unwrap_err();
                return HashLookup::classify(Err(err), resolved);
            }
        };
        let resp = match TxByHashResponse::decode(&raw).map_err(Self::integrity) {
            Ok(resp) => resp,
            Err(err) => {
                let err = Self::record_result::<()>(Err(err)).unwrap_err();
                return HashLookup::classify(Err(err), true);
            }
        };
        let TxByHashResponse::Found { number, index, block } = resp else {
            return HashLookup::Miss;
        };
        let outcome = async {
            let verified = self.verify_raw_block(number, block).await?;
            let index = index as usize;
            if verified.body.transactions.get(index).is_none_or(|tx| tx.tx_hash() != hash) {
                return Err(ArchiveError::unavailable(
                    ArchiveDomain::TxHash,
                    format!(
                        "remote locator for {hash} points at block {number} index {index}, which holds another transaction"
                    ),
                ));
            }
            Ok(Some((verified, index)))
        }
        .await;
        HashLookup::classify(Self::record_result(outcome), true)
    }

    async fn transaction_location(&self, hash: B256) -> HashLookup<(u64, B256, u64)> {
        ArchiveMetrics::requests().increment(1);
        let deadline = Instant::now() + self.options.budget;
        if let Err(err) = self.config(deadline).await {
            return HashLookup::classify(Err(err), false);
        }
        let raw = match self
            .client
            .call(Method::POST, ROUTE_TX_LOCATION, Some(HashRequest { hash }.encode()), deadline)
            .await
        {
            Ok(raw) => raw,
            Err((err, resolved)) => {
                let err = Self::record_result::<()>(Err(err)).unwrap_err();
                return HashLookup::classify(Err(err), resolved);
            }
        };
        let resp = match TxLocationResponse::decode(&raw).map_err(Self::integrity) {
            Ok(resp) => resp,
            Err(err) => {
                let err = Self::record_result::<()>(Err(err)).unwrap_err();
                return HashLookup::classify(Err(err), true);
            }
        };
        let TxLocationResponse::Found { number, index, header, body } = resp else {
            return HashLookup::Miss;
        };
        let outcome = async {
            let (decoded_header, block_hash) =
                self.verify_canonical_header(number, &header).await?;
            let decoded_body = BlockCodec::decode_body(&body).map_err(Self::integrity)?;
            self.verifier.verify_body(&decoded_header, &decoded_body)?;
            if decoded_body
                .transactions
                .get(index as usize)
                .is_none_or(|tx| tx.tx_hash() != hash)
            {
                return Err(ArchiveError::unavailable(
                    ArchiveDomain::TxHash,
                    format!(
                        "remote locator for {hash} points at block {number} index {index}, which holds another transaction"
                    ),
                ));
            }
            Ok(Some((number, block_hash, u64::from(index))))
        }
        .await;
        HashLookup::classify(Self::record_result(outcome), true)
    }

    async fn logs(
        &self,
        filter: &LogFilter,
        max_logs: Option<usize>,
    ) -> Result<Vec<ArchivedLog>, ArchiveError> {
        ArchiveMetrics::requests().increment(1);
        if filter.from > filter.to {
            return Err(ArchiveError::LimitExceeded { reason: "from is above to".to_string() });
        }
        let deadline = Instant::now() + self.options.budget;
        let result = async {
            self.config(deadline).await?;
            let req = LogsRequest {
                filter: filter.clone(),
                max_logs: max_logs.map(|m| m as u64),
            };
            let raw = self
                .client
                .call(Method::POST, ROUTE_LOGS, Some(req.encode()), deadline)
                .await
                .map_err(|(err, _)| err)?;
            let resp = LogsResponse::decode(&raw).map_err(Self::integrity)?;
            let mut out = Vec::new();
            if filter.is_wildcard() {
                let mut next_expected: Option<u64> = Some(filter.from);
                for block in resp.blocks {
                    let Some(expected) = next_expected else {
                        return Err(ArchiveError::unavailable(
                            ArchiveDomain::LogIndex,
                            format!(
                                "wildcard log response returned extra block {} past {}",
                                block.number, filter.to
                            ),
                        ));
                    };
                    if block.number != expected || block.number > filter.to {
                        return Err(ArchiveError::unavailable(
                            ArchiveDomain::LogIndex,
                            format!(
                                "wildcard log response expected block {expected} (<= {}), got {}",
                                filter.to, block.number
                            ),
                        ));
                    }
                    next_expected = block.number.checked_add(1);
                    let (header, block_hash) =
                        self.verify_canonical_header(block.number, &block.header).await?;
                    match (block.body, block.receipts) {
                        (None, None) => {
                            if header.logs_bloom != Bloom::ZERO {
                                return Err(ArchiveError::unavailable(
                                    ArchiveDomain::LogIndex,
                                    format!(
                                        "wildcard log response omitted body/receipts for non-zero bloom block {}",
                                        block.number
                                    ),
                                ));
                            }
                        }
                        (Some(raw_body), Some(raw_receipts)) => {
                            let body =
                                BlockCodec::decode_body(&raw_body).map_err(Self::integrity)?;
                            self.verifier.verify_body(&header, &body)?;
                            let receipts = BlockCodec::decode_receipts(&raw_receipts)
                                .map_err(Self::integrity)?;
                            self.verifier.verify_receipts(
                                &header,
                                body.transactions.len(),
                                &receipts,
                            )?;
                            Self::extract_logs(
                                block_hash,
                                &header,
                                &body,
                                &receipts,
                                filter,
                                max_logs,
                                &mut out,
                            )?;
                        }
                        _ => {
                            return Err(ArchiveError::unavailable(
                                ArchiveDomain::LogIndex,
                                format!(
                                    "wildcard log response for block {} had mismatched body/receipts presence",
                                    block.number
                                ),
                            ));
                        }
                    }
                }
                if next_expected.is_some_and(|n| n <= filter.to) {
                    return Err(ArchiveError::unavailable(
                        ArchiveDomain::LogIndex,
                        format!(
                            "wildcard log response ended early, missing blocks through {}",
                            filter.to
                        ),
                    ));
                }
            } else {
                let mut prev: Option<u64> = None;
                for block in resp.blocks {
                    if !(filter.from..=filter.to).contains(&block.number)
                        || prev.is_some_and(|p| block.number <= p)
                    {
                        return Err(ArchiveError::unavailable(
                            ArchiveDomain::LogIndex,
                            format!(
                                "indexed log response returned out-of-range or out-of-order block {}",
                                block.number
                            ),
                        ));
                    }
                    prev = Some(block.number);
                    let (Some(raw_body), Some(raw_receipts)) = (block.body, block.receipts) else {
                        return Err(ArchiveError::unavailable(
                            ArchiveDomain::LogIndex,
                            format!(
                                "indexed log response omitted body/receipts for block {}",
                                block.number
                            ),
                        ));
                    };
                    let (header, block_hash) =
                        self.verify_canonical_header(block.number, &block.header).await?;
                    let body = BlockCodec::decode_body(&raw_body).map_err(Self::integrity)?;
                    self.verifier.verify_body(&header, &body)?;
                    let receipts =
                        BlockCodec::decode_receipts(&raw_receipts).map_err(Self::integrity)?;
                    self.verifier.verify_receipts(&header, body.transactions.len(), &receipts)?;
                    Self::extract_logs(
                        block_hash,
                        &header,
                        &body,
                        &receipts,
                        filter,
                        max_logs,
                        &mut out,
                    )?;
                }
            }
            Ok(out)
        }
        .await;
        Self::record_result(result)
    }

    async fn account_at(
        &self,
        address: Address,
        block: u64,
    ) -> Result<Option<AccountInfo>, ArchiveError> {
        ArchiveMetrics::requests().increment(1);
        let deadline = Instant::now() + self.options.budget;
        let result = async {
            self.config(deadline).await?;
            for fresh in [false, true] {
                let StateLookupValue::Account(lookup) = self
                    .resolve_point_state(StateLookupKey::Account(address), block, fresh, deadline)
                    .await?
                else {
                    return Err(ArchiveError::unavailable(
                        ArchiveDomain::StateHistory,
                        "expected account state lookup value",
                    ));
                };
                match lookup {
                    StateChangeLookup::Changed(value) => return Ok(value),
                    StateChangeLookup::UnchangedAt { head_block, head_hash } => {
                        let head = self.verify_node_head(block, head_block, head_hash).await?;
                        ArchiveMetrics::node_state_reads().increment(1);
                        match self.node.account_at(head, address).await {
                            Err(ArchiveError::Local { .. }) if !fresh => continue,
                            other => return other,
                        }
                    }
                }
            }
            unreachable!("loop always returns on fresh = true")
        }
        .await;
        Self::record_result(result)
    }

    async fn storage_at(
        &self,
        address: Address,
        key: B256,
        block: u64,
    ) -> Result<U256, ArchiveError> {
        ArchiveMetrics::requests().increment(1);
        let deadline = Instant::now() + self.options.budget;
        let result = async {
            self.config(deadline).await?;
            for fresh in [false, true] {
                let StateLookupValue::Storage(lookup) = self
                    .resolve_point_state(
                        StateLookupKey::Storage(address, key),
                        block,
                        fresh,
                        deadline,
                    )
                    .await?
                else {
                    return Err(ArchiveError::unavailable(
                        ArchiveDomain::StateHistory,
                        "expected storage state lookup value",
                    ));
                };
                match lookup {
                    StateChangeLookup::Changed(value) => return Ok(value),
                    StateChangeLookup::UnchangedAt { head_block, head_hash } => {
                        let head = self.verify_node_head(block, head_block, head_hash).await?;
                        ArchiveMetrics::node_state_reads().increment(1);
                        match self.node.storage_at(head, address, key).await {
                            Err(ArchiveError::Local { .. }) if !fresh => continue,
                            other => return other,
                        }
                    }
                }
            }
            unreachable!("loop always returns on fresh = true")
        }
        .await;
        Self::record_result(result)
    }

    async fn code_at(&self, address: Address, block: u64) -> Result<AlloyBytes, ArchiveError> {
        let Some(account) = self.account_at(address, block).await? else {
            return Ok(AlloyBytes::new());
        };
        if account.code_hash == KECCAK_EMPTY || account.code_hash == B256::ZERO {
            return Ok(AlloyBytes::new());
        }
        self.node.bytecode(account.code_hash).await?.ok_or_else(|| ArchiveError::Local {
            reason: format!("bytecode {} of {address} is missing", account.code_hash),
        })
    }

    async fn open_state(
        &self,
        number: u64,
        hash: B256,
        deadline: Instant,
    ) -> Result<Arc<dyn ArchiveStateSession>, ArchiveError> {
        ArchiveMetrics::requests().increment(1);
        let result = async {
            let config = self.config(deadline).await?;
            let prefetch_bytes = u32::try_from(self.options.prefetch_bytes).unwrap_or(u32::MAX);
            let req = OpenStateRequest {
                number,
                prefetch_bytes,
                prefetch_blocks: self.options.prefetch_blocks,
            };
            let raw = self
                .client
                .call(Method::POST, ROUTE_STATE_OPEN, Some(req.encode()), deadline)
                .await
                .map_err(|(err, _)| err)?;
            let resp = OpenStateResponse::decode(&raw).map_err(Self::integrity)?;
            let header = BlockCodec::decode_header(&resp.header).map_err(Self::integrity)?;
            if header.number != number || header.hash_slow() != hash {
                return Err(ArchiveError::unavailable(
                    ArchiveDomain::BlockHash,
                    format!(
                        "remote block {number} header ({}, {}) does not match node hash {hash}",
                        header.number,
                        header.hash_slow()
                    ),
                ));
            }
            if resp.snapshot.head_block < number
                || resp.snapshot.earliest_segment > resp.snapshot.highest_segment
            {
                return Err(ArchiveError::unavailable(
                    ArchiveDomain::Marker,
                    "remote state snapshot has invalid segment bounds",
                ));
            }
            let mut used = 0usize;
            let accounts = Self::decode_window::<AccountChange>(
                number,
                resp.snapshot.head_block,
                self.options.prefetch_blocks,
                resp.account_rows,
                &mut used,
                self.options.prefetch_bytes,
            )?;
            let storage = Self::decode_window::<StorageChange>(
                number,
                resp.snapshot.head_block,
                self.options.prefetch_blocks,
                resp.storage_rows,
                &mut used,
                self.options.prefetch_bytes,
            )?;
            Ok(Arc::new(RemoteStateSession {
                number,
                snapshot: resp.snapshot,
                retain_segments_enabled: config.retain_segments.is_some(),
                accounts,
                storage,
                accounts_read: Mutex::default(),
                storage_read: Mutex::default(),
                node_head: OnceLock::new(),
                client: Arc::clone(&self.client),
                node: Arc::clone(&self.node),
                deadline,
                warm_queue: Mutex::default(),
                warm_full: Notify::new(),
                warm_handoff: Notify::new(),
            }) as Arc<dyn ArchiveStateSession>)
        }
        .await;
        Self::record_result(result)
    }
}

#[cfg(all(test, feature = "remote-server"))]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use axum::{
        Router,
        extract::State,
        http::StatusCode,
        routing::{get, post},
    };
    use base_common_consensus::DepositReceiptExt;
    use tokio::net::TcpListener;

    use super::*;
    use crate::{
        ArchiveServer, ArchiveServerConfig, MAX_REQUEST_BODY_BYTES, NoNodeState, ReaderLimits,
        test_utils::{
            ChainFixture, FixtureNode, SPARSE_BLOCKS, SPARSE_SLOT, TEST_N, TEST_TIMEOUT,
            TestSimulator, fixture_config, publish_through,
        },
    };

    async fn spawn_router(router: Router) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        (format!("http://{addr}"), task)
    }

    /// Full HTTP/2 (`h2c`) end-to-end check between `RemoteHistoryReader` and `ArchiveServer`
    /// covering blocks (including Regolith deposit nonces), `blocks_with_receipts`, tx locators,
    /// indexed + wildcard logs, point state + `UnchangedAt` local fallback + `code_at`,
    /// prefetched changeset windows, speculative batch coalescing, Bearer auth, and retention
    /// prune-race rejection on `conclude`.
    #[tokio::test(flavor = "multi_thread")]
    async fn remote_reader_http2_end_to_end_and_batching() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture_config(&fixture, TEST_N, 0, None);
            let archive = sim.archive("remote-e2e/", &config).await;
            publish_through(&archive, &fixture, config, 4).await;

            let standalone = Arc::new(
                ArchiveReader::open(
                    archive.clone(),
                    fixture.verifier(),
                    Arc::new(NoNodeState),
                    fixture.chain_spec.chain.id(),
                    fixture.blocks[0].hash(),
                    ReaderLimits { head_ttl: Duration::ZERO, ..Default::default() },
                )
                .await
                .expect("standalone opens"),
            );
            let token = "test-bearer-token-123".to_string();
            let server = ArchiveServer::new(
                standalone,
                ArchiveServerConfig {
                    auth_token: Some(token.clone()),
                    ..ArchiveServerConfig::default()
                },
            );

            // Count incoming `/v1/state/resolve` HTTP requests to verify speculative coalescing.
            let resolve_hits = Arc::new(AtomicUsize::new(0));
            let inner = server.router();
            let counted = Arc::clone(&resolve_hits);
            let counting_router = inner.layer(axum::middleware::from_fn(
                move |req: axum::http::Request<axum::body::Body>, next: axum::middleware::Next| {
                    let counted = Arc::clone(&counted);
                    async move {
                        if req.uri().path() == ROUTE_STATE_RESOLVE {
                            counted.fetch_add(1, Ordering::Relaxed);
                        }
                        next.run(req).await
                    }
                },
            ));
            let (url, _srv_task) = spawn_router(counting_router).await;

            let node: Arc<dyn base_archive::NodeState> =
                Arc::new(FixtureNode::new(Arc::clone(&fixture)));

            // Missing Bearer token fails authentication before returning any data.
            let unauth = RemoteHistoryReader::connect(
                &url,
                Arc::clone(&node),
                fixture.verifier(),
                fixture.chain_spec.chain.id(),
                fixture.blocks[0].hash(),
                RemoteReaderOptions {
                    retry_after: Duration::ZERO,
                    ..RemoteReaderOptions::default()
                },
            )
            .expect("client builds");
            assert!(matches!(unauth.block(5).await, Err(ArchiveError::Store { op: "auth", .. })));

            // Authorized client verifies HTTP/2 (`h2c`) transport and every read path.
            let reader = RemoteHistoryReader::connect(
                &url,
                Arc::clone(&node),
                fixture.verifier(),
                fixture.chain_spec.chain.id(),
                fixture.blocks[0].hash(),
                RemoteReaderOptions {
                    auth_token: Some(token),
                    retry_after: Duration::ZERO,
                    ..RemoteReaderOptions::default()
                },
            )
            .expect("client builds");

            // Confirm transport negotiates HTTP/2 prior knowledge.
            let (_, version) = reader
                .client
                .call_with_version(
                    Method::GET,
                    ROUTE_CONFIG,
                    None,
                    Instant::now() + Duration::from_secs(5),
                )
                .await
                .expect("config succeeds");
            assert_eq!(version, Version::HTTP_2, "standalone reader must serve HTTP/2");

            // Blocks across Regolith (5) and post-Canyon (20).
            for n in [5u64, 20] {
                let got = reader.block(n).await.expect("block verified");
                assert_eq!(got.header, fixture.blocks[n as usize].header);
                assert_eq!(got.body, fixture.blocks[n as usize].body);
                assert_eq!(got.receipts, fixture.blocks[n as usize].receipts);
                assert_eq!(got.senders, fixture.blocks[n as usize].senders);
            }

            // Consecutive range (`eth_feeHistory`), spanning Regolith and Canyon.
            let range = reader.blocks_with_receipts(4, 21).await.expect("range verified");
            assert_eq!(range.len(), 18);
            assert_eq!(range[1].2, fixture.blocks[5].receipts);

            // Transaction lookup & location.
            let tx_hash = fixture.blocks[10].body.transactions[0].tx_hash();
            match reader.transaction_by_hash(tx_hash).await {
                HashLookup::Found((block, idx)) => {
                    assert_eq!(block.header.number, 10);
                    assert_eq!(idx, 0);
                }
                other => panic!("expected tx Found, got {other:?}"),
            }
            match reader.transaction_location(tx_hash).await {
                HashLookup::Found((num, hash, idx)) => {
                    assert_eq!((num, hash, idx), (10, fixture.blocks[10].hash(), 0));
                }
                other => panic!("expected location Found, got {other:?}"),
            }
            assert!(matches!(
                reader.transaction_by_hash(B256::repeat_byte(0x99)).await,
                HashLookup::Miss
            ));

            // Indexed and wildcard logs match the fixture exactly.
            let indexed = reader
                .logs(
                    &LogFilter {
                        from: 1,
                        to: 20,
                        addresses: vec![fixture.contracts[0]],
                        topics: Default::default(),
                    },
                    None,
                )
                .await
                .expect("indexed logs");
            assert!(!indexed.is_empty());
            let wildcard = reader
                .logs(&LogFilter { from: 1, to: 10, ..Default::default() }, None)
                .await
                .expect("wildcard logs");
            assert!(!wildcard.is_empty());

            // Point state: changed in archive (`depositor`, `contracts[1]` at block 10 -> 8) vs
            // unchanged through head (`contracts[1]` at block 32 -> 32 via local `NodeState`),
            // plus local bytecode lookup.
            assert_eq!(
                reader.account_at(fixture.depositor, 5).await.unwrap(),
                fixture.states[5].accounts.get(&fixture.depositor).copied()
            );
            assert_eq!(
                reader.storage_at(fixture.contracts[1], SPARSE_SLOT, 10).await.unwrap(),
                U256::from(8)
            );
            let after_sparse = *SPARSE_BLOCKS.last().unwrap();
            assert_eq!(
                reader.storage_at(fixture.contracts[1], SPARSE_SLOT, after_sparse).await.unwrap(),
                U256::from(after_sparse)
            );
            assert_eq!(
                reader.account_at(fixture.sparse, after_sparse).await.unwrap(),
                fixture.states[after_sparse as usize].accounts.get(&fixture.sparse).copied()
            );
            assert_eq!(
                reader.code_at(fixture.contracts[0], 10).await.unwrap(),
                AlloyBytes::from_static(&crate::test_utils::CONTRACT_CODE)
            );

            // State session: prefetched window answers changed keys in 0 extra HTTP calls, and
            // 20 concurrent speculative `warm_key` calls coalesce into far fewer than 20 HTTP calls.
            let deadline = Instant::now() + Duration::from_secs(10);
            let session =
                reader.open_state(5, fixture.blocks[5].hash(), deadline).await.expect("open_state");
            resolve_hits.store(0, Ordering::Relaxed);
            // `depositor` changed in block 6 (inside prefetch window 6..=13) -> 0 resolve calls!
            assert_eq!(
                session.account(fixture.depositor).await.unwrap(),
                fixture.states[5].accounts.get(&fixture.depositor).copied()
            );
            assert_eq!(
                resolve_hits.load(Ordering::Relaxed),
                0,
                "prefetched key needs 0 HTTP calls"
            );

            // Launch 20 concurrent speculative warm_key calls for cold keys not in prefetch window.
            let sparse = fixture.sparse;
            let warm_futs: Vec<_> = (0u8..20)
                .map(|i| {
                    let s = Arc::clone(&session);
                    async move {
                        s.warm_key(sparse, Some(B256::with_last_byte(100 + i))).await;
                    }
                })
                .collect();
            futures::future::join_all(warm_futs).await;
            let hits = resolve_hits.load(Ordering::Relaxed);
            assert!(
                (1..=3).contains(&hits),
                "20 speculative warm_keys should coalesce, saw {hits} HTTP calls"
            );
            // Subsequent read hits memo in 0 extra HTTP calls.
            assert_eq!(
                session.storage(fixture.sparse, B256::with_last_byte(100)).await.unwrap(),
                U256::ZERO
            );
            assert_eq!(resolve_hits.load(Ordering::Relaxed), hits);
            session.conclude(Ok(())).await.expect("conclude succeeds");
        })
        .await
        .expect("test timed out");
    }

    /// A rogue/tampered standalone reader server cannot bypass local cryptographic verification,
    /// head-hash anchoring, wildcard log completeness, or streaming response bounds.
    #[tokio::test(flavor = "multi_thread")]
    async fn tampered_remote_server_responses_are_rejected_locally() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture_config(&fixture, TEST_N, 0, None);
            let block5 = &fixture.blocks[5];
            let block6 = &fixture.blocks[6];

            #[derive(Clone)]
            struct RogueState {
                config: ArchiveConfig,
                block5_raw: RawBlockRows,
                block6_raw: RawBlockRows,
                forged_regolith: RawBlockRows,
                forged_sender: RawBlockRows,
                forged_head_hash: B256,
            }

            let encode_raw = |b: &crate::BlockData| RawBlockRows {
                header: Bytes::from(BlockCodec::encode_header(&b.header)),
                body: Bytes::from(BlockCodec::encode_body(&b.body)),
                receipts: Bytes::from(BlockCodec::encode_receipts(&b.receipts)),
                senders: Bytes::from(BlockCodec::encode_senders(&b.senders)),
                regolith_account_changes: Some(Bytes::from(
                    BlockCodec::encode_account_changes(b.number(), &b.account_changes).unwrap(),
                )),
            };
            let block5_raw = encode_raw(block5);
            let block6_raw = encode_raw(block6);

            let mut bad_receipts = block5.receipts.clone();
            bad_receipts[0].as_deposit_receipt_mut().expect("deposit").deposit_nonce = Some(999);
            let forged_regolith = RawBlockRows {
                receipts: Bytes::from(BlockCodec::encode_receipts(&bad_receipts)),
                ..block5_raw.clone()
            };

            let mut bad_senders = block6.senders.clone();
            bad_senders[0] = Address::repeat_byte(0xEE);
            let forged_sender = RawBlockRows {
                senders: Bytes::from(BlockCodec::encode_senders(&bad_senders)),
                ..block6_raw.clone()
            };

            let rogue = Arc::new(RogueState {
                config,
                block5_raw,
                block6_raw,
                forged_regolith,
                forged_sender,
                forged_head_hash: B256::repeat_byte(0xDD),
            });

            let router = Router::new()
                .route(
                    ROUTE_CONFIG,
                    get(|State(s): State<Arc<RogueState>>| async move {
                        (StatusCode::OK, Bytes::from(s.config.encode()))
                    }),
                )
                .route(
                    ROUTE_BLOCK,
                    post(|State(s): State<Arc<RogueState>>, body: Bytes| async move {
                        let req = BlockRequest::decode(&body).unwrap();
                        let resp = match req.number {
                            // Block 5: forged Regolith deposit nonce (passes receipt root!).
                            5 => BlockResponse { block: s.forged_regolith.clone() }.encode(),
                            // Block 6: forged sender.
                            6 => BlockResponse { block: s.forged_sender.clone() }.encode(),
                            // Block 7: wrong block swapped in (block 5 header for block 7).
                            7 => BlockResponse { block: s.block5_raw.clone() }.encode(),
                            // Block 8: oversized response past client max_response_bytes.
                            8 => Bytes::from(vec![0u8; 256 * 1024]),
                            _ => BlockResponse { block: s.block6_raw.clone() }.encode(),
                        };
                        (StatusCode::OK, resp)
                    }),
                )
                .route(
                    ROUTE_TX_BY_HASH,
                    post(|State(s): State<Arc<RogueState>>| async move {
                        // Points any queried tx hash at valid block 5 index 0 (wrong tx hash).
                        let resp = TxByHashResponse::Found {
                            number: 5,
                            index: 0,
                            block: s.block5_raw.clone(),
                        };
                        (StatusCode::OK, resp.encode())
                    }),
                )
                .route(
                    ROUTE_LOGS,
                    post(|State(s): State<Arc<RogueState>>, body: Bytes| async move {
                        let req = LogsRequest::decode(&body).unwrap();
                        let resp = if req.filter.from == 5 && req.filter.to == 5 {
                            // Wildcard forgery: omit body/receipts even though block 5 has logs!
                            LogsResponse {
                                blocks: vec![crate::RawLogBlockRows {
                                    number: 5,
                                    header: s.block5_raw.header.clone(),
                                    body: None,
                                    receipts: None,
                                }],
                            }
                        } else {
                            // Truncated wildcard response (omits block 6).
                            LogsResponse {
                                blocks: vec![crate::RawLogBlockRows {
                                    number: 5,
                                    header: s.block5_raw.header.clone(),
                                    body: Some(s.block5_raw.body.clone()),
                                    receipts: Some(s.block5_raw.receipts.clone()),
                                }],
                            }
                        };
                        (StatusCode::OK, resp.encode())
                    }),
                )
                .route(
                    ROUTE_STATE_RESOLVE,
                    post(|State(s): State<Arc<RogueState>>| async move {
                        // Claims key is unchanged at a forged archive head hash.
                        let resp = ResolveStateResponse {
                            values: vec![StateLookupValue::Account(
                                StateChangeLookup::UnchangedAt {
                                    head_block: 15,
                                    head_hash: s.forged_head_hash,
                                },
                            )],
                        };
                        (StatusCode::OK, resp.encode())
                    }),
                )
                .with_state(rogue);

            let (url, _task) = spawn_router(router).await;
            let node: Arc<dyn base_archive::NodeState> =
                Arc::new(FixtureNode::new(Arc::clone(&fixture)));
            let reader = RemoteHistoryReader::connect(
                &url,
                node,
                fixture.verifier(),
                fixture.chain_spec.chain.id(),
                fixture.blocks[0].hash(),
                RemoteReaderOptions {
                    max_response_bytes: 64 * 1024,
                    retry_after: Duration::ZERO,
                    ..RemoteReaderOptions::default()
                },
            )
            .expect("client builds");

            // 1. Regolith deposit-nonce tampering caught locally.
            assert!(matches!(
                reader.block(5).await,
                Err(ArchiveError::Unavailable { domain: ArchiveDomain::Receipts, .. })
            ));
            // 2. Forged sender caught locally.
            assert!(matches!(
                reader.block(6).await,
                Err(ArchiveError::Unavailable { domain: ArchiveDomain::Senders, .. })
            ));
            // 3. Swapped block header caught locally.
            assert!(matches!(
                reader.block(7).await,
                Err(ArchiveError::Unavailable { domain: ArchiveDomain::Header, .. })
            ));
            // 4. Oversized response aborted before buffering past max_response_bytes as
            // `LimitExceeded` (mapped to INVALID_PARAMS, not a 4444 integrity fault).
            assert!(matches!(reader.block(8).await, Err(ArchiveError::LimitExceeded { .. })));
            // 5. Forged tx locator pointing at a different tx fails closed (`HashLookup::Failed`).
            assert!(matches!(
                reader.transaction_by_hash(B256::repeat_byte(0xAA)).await,
                HashLookup::Failed(ArchiveError::Unavailable { domain: ArchiveDomain::TxHash, .. })
            ));
            // 6. Wildcard zero-bloom suppression forgery caught locally.
            assert!(matches!(
                reader.logs(&LogFilter { from: 5, to: 5, ..Default::default() }, None).await,
                Err(ArchiveError::Unavailable { domain: ArchiveDomain::LogIndex, .. })
            ));
            // 7. Truncated wildcard log range caught locally.
            assert!(matches!(
                reader.logs(&LogFilter { from: 5, to: 6, ..Default::default() }, None).await,
                Err(ArchiveError::Unavailable { domain: ArchiveDomain::LogIndex, .. })
            ));
            // 8. Forged `UnchangedAt` archive head hash caught locally before reading local state.
            assert!(matches!(
                reader.account_at(fixture.depositor, 5).await,
                Err(ArchiveError::Unavailable { domain: ArchiveDomain::Marker, .. })
            ));

            // 9. Chain-id mismatch on handshake disables the link (`LinkDisabled`).
            let wrong_chain = RemoteHistoryReader::connect(
                &url,
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                fixture.verifier(),
                fixture.chain_spec.chain.id() + 1,
                fixture.blocks[0].hash(),
                RemoteReaderOptions {
                    retry_after: Duration::ZERO,
                    ..RemoteReaderOptions::default()
                },
            )
            .expect("client builds");
            assert!(matches!(wrong_chain.block(5).await, Err(ArchiveError::LinkDisabled { .. })));

            // 10. Local node retention <= remote segment size disables the link (`LinkDisabled`),
            //     while `blocks_per_segment + 1` passes handshake.
            let tight_retention = RemoteHistoryReader::connect(
                &url,
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                fixture.verifier(),
                fixture.chain_spec.chain.id(),
                fixture.blocks[0].hash(),
                RemoteReaderOptions {
                    retry_after: Duration::ZERO,
                    min_retention_blocks: Some(TEST_N),
                    ..RemoteReaderOptions::default()
                },
            )
            .expect("client builds");
            assert!(matches!(
                tight_retention.block(5).await,
                Err(ArchiveError::LinkDisabled { .. })
            ));
            let safe_retention = RemoteHistoryReader::connect(
                &url,
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                fixture.verifier(),
                fixture.chain_spec.chain.id(),
                fixture.blocks[0].hash(),
                RemoteReaderOptions {
                    retry_after: Duration::ZERO,
                    min_retention_blocks: Some(TEST_N + 1),
                    ..RemoteReaderOptions::default()
                },
            )
            .expect("client builds");
            assert!(!matches!(
                safe_retention.block(5).await,
                Err(ArchiveError::LinkDisabled { .. })
            ));
        })
        .await
        .expect("test timed out");
    }

    /// When archive retention is enabled, `RemoteStateSession::conclude` invokes
    /// `/v1/state/conclude` and returns `ArchiveError::Pruned` if retention moved past the
    /// session's base block.
    #[tokio::test(flavor = "multi_thread")]
    async fn remote_state_session_enforces_retention_prune_on_conclude() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture_config(&fixture, TEST_N, 0, Some(2));
            let archive = sim.archive("remote-prune/", &config).await;
            publish_through(&archive, &fixture, config, 1).await;

            let standalone = Arc::new(
                ArchiveReader::open(
                    archive.clone(),
                    fixture.verifier(),
                    Arc::new(NoNodeState),
                    fixture.chain_spec.chain.id(),
                    fixture.blocks[0].hash(),
                    ReaderLimits { head_ttl: Duration::ZERO, ..Default::default() },
                )
                .await
                .expect("standalone opens"),
            );
            let server = ArchiveServer::new(standalone, ArchiveServerConfig::default());
            let (url, _task) = spawn_router(server.router()).await;

            let reader = RemoteHistoryReader::connect(
                &url,
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                fixture.verifier(),
                fixture.chain_spec.chain.id(),
                fixture.blocks[0].hash(),
                RemoteReaderOptions {
                    retry_after: Duration::ZERO,
                    ..RemoteReaderOptions::default()
                },
            )
            .expect("client builds");

            let session = reader
                .open_state(1, fixture.blocks[1].hash(), Instant::now() + Duration::from_secs(10))
                .await
                .expect("open_state on segment 0 succeeds while highest is 1");

            // Publish segment 2 so retention (retain = 2 -> earliest = 1) passes block 1.
            publish_through(&archive, &fixture, config, 2).await;

            assert!(
                matches!(
                    session.conclude(Ok(())).await,
                    Err(ArchiveError::Pruned { block: 1, .. })
                ),
                "conclude must fail with Pruned after retention moves past segment 0"
            );
        })
        .await
        .expect("test timed out");
    }

    /// A malicious `/v1/state/resolve` caller sending a forged `StateSnapshot` past the
    /// published archive head or with a mismatched tip hash is rejected before reading or
    /// populating the shared `ReadCache`, so later published segments still resolve truthfully.
    #[tokio::test(flavor = "multi_thread")]
    async fn forged_future_snapshot_rejected_and_does_not_poison_read_cache() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture_config(&fixture, TEST_N, 0, None);
            let archive = sim.archive("remote-poison/", &config).await;
            // Publish only segments 0..=2 (blocks 0..=23). `contracts[1]` `SPARSE_SLOT`
            // changes at blocks 8, 12, 31 (seg 3), and 32 (seg 4); value at block 15 is 12.
            publish_through(&archive, &fixture, config, 2).await;

            let standalone = Arc::new(
                ArchiveReader::open(
                    archive.clone(),
                    fixture.verifier(),
                    Arc::new(NoNodeState),
                    fixture.chain_spec.chain.id(),
                    fixture.blocks[0].hash(),
                    ReaderLimits { head_ttl: Duration::ZERO, ..Default::default() },
                )
                .await
                .expect("standalone opens"),
            );
            let server = ArchiveServer::new(standalone, ArchiveServerConfig::default());
            let (url, _task) = spawn_router(server.router()).await;

            let client =
                RemoteHttpClient::connect(&url, &RemoteReaderOptions::default()).expect("client");
            let deadline = Instant::now() + Duration::from_secs(5);

            // 1. Forged future `highest_segment = 4` (archive head is 2) must be rejected.
            let forged_future = ResolveStateRequest {
                snapshot: Some(StateSnapshot {
                    highest_segment: 4,
                    head_block: config.last_block(4),
                    head_hash: fixture.blocks[config.last_block(4) as usize].hash(),
                    earliest_segment: 0,
                    store_floor: None,
                }),
                fresh: false,
                base: 15,
                account_frontier: 15,
                storage_frontier: 15,
                keys: vec![StateLookupKey::Storage(fixture.contracts[1], SPARSE_SLOT)],
            };
            let err = client
                .call(Method::POST, ROUTE_STATE_RESOLVE, Some(forged_future.encode()), deadline)
                .await
                .expect_err("forged future snapshot must be rejected");
            assert!(
                matches!(err.0, ArchiveError::InvalidConfig { .. }),
                "expected InvalidConfig for future snapshot, got {:?}",
                err.0
            );

            // 2. Forged live-tip `head_hash` at `highest_segment = 2` must also be rejected.
            let forged_hash = ResolveStateRequest {
                snapshot: Some(StateSnapshot {
                    highest_segment: 2,
                    head_block: config.last_block(2),
                    head_hash: B256::repeat_byte(0xFF),
                    earliest_segment: 0,
                    store_floor: None,
                }),
                fresh: false,
                base: 15,
                account_frontier: 15,
                storage_frontier: 15,
                keys: vec![StateLookupKey::Storage(fixture.contracts[1], SPARSE_SLOT)],
            };
            let err = client
                .call(Method::POST, ROUTE_STATE_RESOLVE, Some(forged_hash.encode()), deadline)
                .await
                .expect_err("forged tip head_hash must be rejected");
            assert!(
                matches!(err.0, ArchiveError::InvalidConfig { .. }),
                "expected InvalidConfig for mismatched tip head_hash, got {:?}",
                err.0
            );

            // Now publish segments 3..=4 (containing the real changes at blocks 31 and 32).
            publish_through(&archive, &fixture, config, 4).await;

            // An honest remote reader must resolve `SPARSE_SLOT` at block 15 to 12 (the
            // before-value recorded in segment 3), proving the shared `ReadCache` was not
            // poisoned with an empty `KeyPostings { to: 4 }` entry.
            let reader = RemoteHistoryReader::connect(
                &url,
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                fixture.verifier(),
                fixture.chain_spec.chain.id(),
                fixture.blocks[0].hash(),
                RemoteReaderOptions {
                    retry_after: Duration::ZERO,
                    ..RemoteReaderOptions::default()
                },
            )
            .expect("reader builds");
            assert_eq!(
                reader.storage_at(fixture.contracts[1], SPARSE_SLOT, 15).await.unwrap(),
                U256::from(12),
                "honest read after later segments publish must not see poisoned cache"
            );
        })
        .await
        .expect("test timed out");
    }

    /// Server-side `max_response_bytes` aborts oversized `blocks_with_receipts` and `logs`
    /// queries early with `ArchiveError::LimitExceeded` (rather than buffering unbounded rows or
    /// surfacing a `4444` integrity fault).
    #[tokio::test(flavor = "multi_thread")]
    async fn server_response_size_cap_returns_limit_exceeded() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture_config(&fixture, TEST_N, 0, None);
            let archive = sim.archive("remote-cap/", &config).await;
            publish_through(&archive, &fixture, config, 2).await;

            let standalone = Arc::new(
                ArchiveReader::open(
                    archive.clone(),
                    fixture.verifier(),
                    Arc::new(NoNodeState),
                    fixture.chain_spec.chain.id(),
                    fixture.blocks[0].hash(),
                    ReaderLimits::default(),
                )
                .await
                .expect("standalone opens"),
            );
            // Large enough for `/v1/config` (57 bytes), small enough to trip on multi-block reads.
            let server = ArchiveServer::new(
                standalone,
                ArchiveServerConfig { max_response_bytes: 512, ..ArchiveServerConfig::default() },
            );
            let (url, _task) = spawn_router(server.router()).await;

            let reader = RemoteHistoryReader::connect(
                &url,
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                fixture.verifier(),
                fixture.chain_spec.chain.id(),
                fixture.blocks[0].hash(),
                RemoteReaderOptions {
                    retry_after: Duration::ZERO,
                    ..RemoteReaderOptions::default()
                },
            )
            .expect("reader builds");

            assert!(matches!(
                reader.blocks_with_receipts(1, 10).await,
                Err(ArchiveError::LimitExceeded { .. })
            ));
            assert!(matches!(
                reader.logs(&LogFilter { from: 1, to: 10, ..Default::default() }, None).await,
                Err(ArchiveError::LimitExceeded { .. })
            ));
            assert!(matches!(
                reader
                    .logs(
                        &LogFilter {
                            from: 1,
                            to: 20,
                            addresses: vec![fixture.contracts[0]],
                            topics: Default::default(),
                        },
                        None,
                    )
                    .await,
                Err(ArchiveError::LimitExceeded { .. })
            ));
        })
        .await
        .expect("test timed out");
    }

    #[test]
    fn remote_http_client_enforces_https_and_rejects_embedded_credentials() {
        let default_opts = RemoteReaderOptions::default();
        // Plaintext non-loopback HTTP is rejected by default (even without a Bearer token).
        assert!(matches!(
            RemoteHttpClient::connect("http://10.0.0.5:8560", &default_opts),
            Err(ArchiveError::InvalidConfig { .. })
        ));
        assert!(matches!(
            RemoteHttpClient::connect("http://reader.internal:8560", &default_opts),
            Err(ArchiveError::InvalidConfig { .. })
        ));
        // Embedded credentials are always rejected.
        assert!(matches!(
            RemoteHttpClient::connect("https://user:pass@reader.internal:8560", &default_opts),
            Err(ArchiveError::InvalidConfig { .. })
        ));
        // Loopback HTTP and any HTTPS URL are accepted by default.
        for url in [
            "http://127.0.0.1:8560",
            "http://127.0.0.2:8560",
            "http://[::1]:8560",
            "http://localhost:8560",
            "https://reader.internal:8560",
        ] {
            assert!(RemoteHttpClient::connect(url, &default_opts).is_ok(), "url={url}");
        }
        // Explicit opt-in allows plaintext HTTP for encrypted private tunnels.
        let tunnel_opts =
            RemoteReaderOptions { allow_insecure_http: true, ..RemoteReaderOptions::default() };
        assert!(RemoteHttpClient::connect("http://10.0.0.5:8560", &tunnel_opts).is_ok());
    }

    /// The `warm_key` batch leader must release its own `ReadMemo` cell as soon as its batch
    /// resolves instead of blocking across subsequent batches, both when new keys arrive during
    /// an in-flight batch and when a burst exceeds [`MAX_STATE_BATCH_KEYS`].
    #[tokio::test(flavor = "multi_thread")]
    async fn warm_key_leader_releases_cell_before_later_batches() {
        tokio::time::timeout(TEST_TIMEOUT, async {
            let sim = TestSimulator::start().await;
            let fixture = Arc::new(ChainFixture::standard());
            let config = fixture_config(&fixture, TEST_N, 0, None);
            let archive = sim.archive("remote-handoff/", &config).await;
            publish_through(&archive, &fixture, config, 4).await;

            let standalone = Arc::new(
                ArchiveReader::open(
                    archive,
                    fixture.verifier(),
                    Arc::new(NoNodeState),
                    fixture.chain_spec.chain.id(),
                    fixture.blocks[0].hash(),
                    ReaderLimits { head_ttl: Duration::ZERO, ..Default::default() },
                )
                .await
                .expect("standalone opens"),
            );
            let server = ArchiveServer::new(standalone, ArchiveServerConfig::default());

            #[derive(Default)]
            struct BatchGate {
                hits: AtomicUsize,
                batch1_started: Notify,
                release_batch1: Notify,
                batch2_started: Notify,
                release_batch2: Notify,
                batch3_addrs: Mutex<Vec<Address>>,
                batch4_started: Notify,
                release_batch4: Notify,
            }
            let gate = Arc::new(BatchGate::default());
            let gate_mw = Arc::clone(&gate);
            let router = server.router().layer(axum::middleware::from_fn(
                move |req: axum::http::Request<axum::body::Body>, next: axum::middleware::Next| {
                    let gate = Arc::clone(&gate_mw);
                    async move {
                        let req = if req.uri().path() == ROUTE_STATE_RESOLVE {
                            let hit = gate.hits.fetch_add(1, Ordering::SeqCst) + 1;
                            match hit {
                                1 => {
                                    gate.batch1_started.notify_one();
                                    gate.release_batch1.notified().await;
                                    req
                                }
                                2 => {
                                    gate.batch2_started.notify_one();
                                    gate.release_batch2.notified().await;
                                    req
                                }
                                3 => {
                                    let (parts, body) = req.into_parts();
                                    let bytes = axum::body::to_bytes(body, MAX_REQUEST_BODY_BYTES)
                                        .await
                                        .expect("read batch3 body");
                                    let decoded =
                                        ResolveStateRequest::decode(&bytes).expect("decode batch3");
                                    let addrs: Vec<Address> = decoded
                                        .keys
                                        .iter()
                                        .filter_map(|k| match k {
                                            StateLookupKey::Account(a) => Some(*a),
                                            StateLookupKey::Storage(_, _) => None,
                                        })
                                        .collect();
                                    *gate.batch3_addrs.lock().unwrap() = addrs;
                                    axum::http::Request::from_parts(
                                        parts,
                                        axum::body::Body::from(bytes),
                                    )
                                }
                                4 => {
                                    gate.batch4_started.notify_one();
                                    gate.release_batch4.notified().await;
                                    req
                                }
                                _ => req,
                            }
                        } else {
                            req
                        };
                        next.run(req).await
                    }
                },
            ));
            let (url, server_task) = spawn_router(router).await;

            let reader = RemoteHistoryReader::connect(
                &url,
                Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                fixture.verifier(),
                fixture.chain_spec.chain.id(),
                fixture.blocks[0].hash(),
                RemoteReaderOptions {
                    prefetch_blocks: 0,
                    prefetch_bytes: 0,
                    ..RemoteReaderOptions::default()
                },
            )
            .expect("reader builds");
            let session = reader
                .open_state(5, fixture.blocks[5].hash(), Instant::now() + Duration::from_secs(30))
                .await
                .expect("open_state");

            // 1. Key arrives while batch 1 is in flight: releasing batch 1 must unblock the
            //    leader's key even while batch 2 remains gated at the server.
            let addr1 = fixture.depositor;
            let addr2 = Address::repeat_byte(0xAA);
            let s1 = Arc::clone(&session);
            let warm1 = tokio::spawn(async move { s1.warm_key(addr1, None).await });
            gate.batch1_started.notified().await;

            let s2 = Arc::clone(&session);
            let warm2 = tokio::spawn(async move { s2.warm_key(addr2, None).await });
            gate.batch2_started.notified().await;

            gate.release_batch1.notify_one();
            warm1.await.expect("warm1 finishes immediately after batch 1");
            let acct1 = tokio::time::timeout(Duration::from_secs(2), session.account(addr1))
                .await
                .expect("main pass must not block on gated batch 2")
                .expect("account1 succeeds");
            assert_eq!(acct1, fixture.states[5].accounts.get(&addr1).copied());

            gate.release_batch2.notify_one();
            warm2.await.expect("warm2 finishes once batch 2 releases");
            assert!(session.known_account(addr2).is_some(), "batch 2 populated addr2");

            // 2. Burst exceeding MAX_STATE_BATCH_KEYS (66 keys -> batch 3 of 64 + batch 4 of 2):
            //    all batch-3 keys must complete while batch 4 is still gated, and handoff must
            //    wake a remaining waiter to drain batch 4 once released.
            let burst: Vec<Address> = (1u8..=(MAX_STATE_BATCH_KEYS as u8 + 2))
                .map(|i| {
                    let mut raw = [0u8; 20];
                    raw[0] = 0x77;
                    raw[19] = i;
                    Address::from(raw)
                })
                .collect();
            let mut handles = Vec::with_capacity(burst.len());
            for addr in &burst {
                let s = Arc::clone(&session);
                let addr = *addr;
                handles.push(tokio::spawn(async move { s.warm_key(addr, None).await }));
            }
            gate.batch4_started.notified().await;

            // Every key resolved in batch 3 (including batch 3's leader) must populate its
            // ReadMemo cell while overflow batch 4 is still blocked.
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let batch3_addrs = gate.batch3_addrs.lock().unwrap().clone();
                    if !batch3_addrs.is_empty()
                        && batch3_addrs.iter().all(|a| session.known_account(*a).is_some())
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("all batch 3 keys must populate while overflow batch 4 is still blocked");

            gate.release_batch4.notify_one();
            for handle in handles {
                handle.await.expect("burst warm task completes");
            }
            for addr in &burst {
                assert!(session.known_account(*addr).is_some(), "addr {addr} must be warmed");
            }

            server_task.abort();
        })
        .await
        .expect("test timed out");
    }
}
