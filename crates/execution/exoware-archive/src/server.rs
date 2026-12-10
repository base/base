//! Standalone HTTP/2 reader server colocatable on the Exoware host with zero reth node
//! dependencies.
//!
//! [`ArchiveServer`] is generic over [`ArchiveStore`], so it can embed directly inside an
//! Exoware process over an in-process store handle or run as a colocated sidecar talking to
//! Exoware over loopback TCP. All cryptographic verification of headers, bodies, receipts,
//! senders, logs, and archive head hashes still runs locally on each remote execution node.

use std::{
    fmt,
    future::Future,
    hint::black_box,
    net::SocketAddr,
    pin::pin,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use alloy_primitives::B256;
use axum::{
    Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Request, State},
    http::{
        HeaderMap, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
    middleware::{Next, from_fn_with_state},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base_archive::{ArchiveError, BlockVerifier};
use base_execution_chainspec::BaseChainSpec;
use clap::Parser;
use futures::StreamExt;
use hyper::{body::Incoming, service::service_fn};
use hyper_util::{
    rt::{TokioExecutor, TokioIo, TokioTimer},
    server::{conn::auto::Builder as ConnBuilder, graceful::GracefulShutdown},
};
use tokio::{
    net::TcpListener,
    sync::{OnceCell, Semaphore},
};
use tower::ServiceExt;
use tracing::{debug, info, warn};

use crate::{
    ArchiveReader, ArchiveRequest, ArchiveStore, BlockRangeRequest, BlockRequest, BlockResponse,
    BlocksWithReceiptsResponse, CONTENT_TYPE_BINARY, ConcludeStateRequest, DEFAULT_CACHE_BYTES,
    DEFAULT_MAX_RESPONSE_BYTES, DEFAULT_NAMESPACE, DEFAULT_STORE_TIMEOUT, ExowareArchive,
    ExowareMetrics, ExowareStore, HashRequest, LogsRequest, LogsResponse, MAX_BLOCKS_WITH_RECEIPTS,
    MAX_PREFETCH_WINDOW_BLOCKS, MAX_PREFETCH_WINDOW_BYTES, MAX_REQUEST_BODY_BYTES,
    MAX_STATE_BATCH_KEYS, MAX_WILDCARD_LOG_BLOCKS, NoNodeState, OpenAttemptGuard, OpenStateRequest,
    OpenStateResponse, READER_TOKEN_ENV, ROUTE_BLOCK, ROUTE_BLOCKS_WITH_RECEIPTS, ROUTE_CONFIG,
    ROUTE_HEALTH, ROUTE_LOGS, ROUTE_STATE_CONCLUDE, ROUTE_STATE_OPEN, ROUTE_STATE_RESOLVE,
    ROUTE_TX_BY_HASH, ROUTE_TX_LOCATION, ReaderLimits, ResolveStateRequest, ResolveStateResponse,
    StateLookupKey, StateLookupValue, StateSnapshot, StoreSession, TxByHashResponse,
    TxLocationResponse, WireError,
};

/// Default per-request wall-clock deadline enforced by [`ArchiveServer`].
pub const DEFAULT_SERVER_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Default delay before retrying a failed lazy store open on the standalone server.
pub const DEFAULT_SERVER_RETRY_AFTER: Duration = Duration::from_secs(2);

/// Default concurrent request limit on [`ArchiveServer`].
pub const DEFAULT_SERVER_MAX_CONCURRENT_REQUESTS: usize = 256;

/// Default maximum live TCP connections accepted simultaneously by [`ArchiveServer::serve`].
pub const DEFAULT_SERVER_MAX_CONNECTIONS: usize = 1_024;

/// Default concurrent key resolutions per batched [`ROUTE_STATE_RESOLVE`] request.
pub const STATE_BATCH_CONCURRENCY: usize = 32;

/// Default loopback listen address for [`ArchiveServerArgs`].
pub const DEFAULT_SERVER_LISTEN_ADDR: &str = "127.0.0.1:8560";

/// Default loopback Exoware store HTTP/2 connections for [`ArchiveServerArgs`].
pub const DEFAULT_SERVER_STORE_CONNECTIONS: usize = 8;

/// Runtime configuration for [`ArchiveServer`].
#[derive(Clone)]
pub struct ArchiveServerConfig {
    /// Exoware reader limits and cross-request cache budget.
    pub reader_limits: ReaderLimits,
    /// Per-request deadline covering body reads, concurrency wait, and store reads (also used as
    /// the HTTP/1 header read timeout).
    pub request_timeout: Duration,
    /// Backoff before retrying a failed lazy archive open.
    pub retry_after: Duration,
    /// Maximum HTTP requests executed concurrently by the server (also caps HTTP/2 concurrent
    /// streams per connection).
    pub max_concurrent_requests: usize,
    /// Maximum live TCP connections accepted simultaneously by [`ArchiveServer::serve`].
    pub max_connections: usize,
    /// Maximum accepted HTTP request body size in bytes.
    pub max_request_bytes: usize,
    /// Maximum encoded HTTP response body size in bytes.
    pub max_response_bytes: usize,
    /// Maximum changeset prefetch window bytes allowed on [`ROUTE_STATE_OPEN`].
    pub max_prefetch_bytes: usize,
    /// Maximum changeset prefetch blocks allowed on [`ROUTE_STATE_OPEN`].
    pub max_prefetch_blocks: u64,
    /// Maximum block span allowed on one wildcard log scan.
    pub max_wildcard_log_blocks: u64,
    /// Optional shared Bearer token required on all routes except [`ROUTE_HEALTH`].
    pub auth_token: Option<String>,
}

impl fmt::Debug for ArchiveServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArchiveServerConfig")
            .field("reader_limits", &self.reader_limits)
            .field("request_timeout", &self.request_timeout)
            .field("retry_after", &self.retry_after)
            .field("max_concurrent_requests", &self.max_concurrent_requests)
            .field("max_connections", &self.max_connections)
            .field("max_request_bytes", &self.max_request_bytes)
            .field("max_response_bytes", &self.max_response_bytes)
            .field("max_prefetch_bytes", &self.max_prefetch_bytes)
            .field("max_prefetch_blocks", &self.max_prefetch_blocks)
            .field("max_wildcard_log_blocks", &self.max_wildcard_log_blocks)
            .field("auth_token", &self.auth_token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl Default for ArchiveServerConfig {
    fn default() -> Self {
        Self {
            reader_limits: ReaderLimits::default(),
            request_timeout: DEFAULT_SERVER_REQUEST_TIMEOUT,
            retry_after: DEFAULT_SERVER_RETRY_AFTER,
            max_concurrent_requests: DEFAULT_SERVER_MAX_CONCURRENT_REQUESTS,
            max_connections: DEFAULT_SERVER_MAX_CONNECTIONS,
            max_request_bytes: MAX_REQUEST_BODY_BYTES,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            max_prefetch_bytes: MAX_PREFETCH_WINDOW_BYTES,
            max_prefetch_blocks: MAX_PREFETCH_WINDOW_BLOCKS,
            max_wildcard_log_blocks: MAX_WILDCARD_LOG_BLOCKS,
            auth_token: None,
        }
    }
}

impl ArchiveServerConfig {
    /// Checks `headers` against [`Self::auth_token`] using constant-time byte comparison.
    pub fn authorize(&self, headers: &HeaderMap) -> bool {
        let Some(expected) = self.auth_token.as_deref() else {
            return true;
        };
        if expected.is_empty() {
            return false;
        }
        let Some(provided) = headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
        else {
            return false;
        };
        Self::constant_time_eq(provided.as_bytes(), expected.as_bytes())
    }

    /// Constant-time equality over two byte slices (also masking length differences in the loop).
    pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
        let max_len = a.len().max(b.len());
        let mut diff = usize::from(a.len() != b.len());
        for idx in 0..max_len {
            let lhs = a.get(idx).copied().unwrap_or(0);
            let rhs = b.get(idx).copied().unwrap_or(0);
            diff |= usize::from(black_box(lhs) ^ black_box(rhs));
        }
        black_box(diff) == 0
    }
}

/// Shared state backing an [`ArchiveServer`] router.
pub struct ArchiveServerState<S: ArchiveStore> {
    /// Connected Exoware store (in-process handle or loopback client).
    pub store: Arc<S>,
    /// Verifier used for fork-aware Regolith deposit-nonce checks.
    pub verifier: BlockVerifier,
    /// Expected chain id matching archive config `0x00`.
    pub chain_id: u64,
    /// Expected genesis hash matching archive config `0x00`.
    pub genesis_hash: B256,
    /// Server bounds, timeout, and optional Bearer token.
    pub config: ArchiveServerConfig,
    /// Lazily opened standalone [`ArchiveReader`].
    pub reader: OnceCell<Arc<ArchiveReader<S, NoNodeState>>>,
    /// Timestamp of the last failed lazy open attempt.
    pub open_failed_at: Mutex<Option<Instant>>,
    /// Concurrency limiter shared across all data endpoints.
    pub concurrency: Arc<Semaphore>,
}

impl<S: ArchiveStore> fmt::Debug for ArchiveServerState<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArchiveServerState")
            .field("chain_id", &self.chain_id)
            .field("genesis_hash", &self.genesis_hash)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl<S: ArchiveStore> ArchiveServerState<S> {
    /// Fails fast when an open attempt failed within [`ArchiveServerConfig::retry_after`].
    pub fn check_open_backoff(&self) -> Result<(), ArchiveError> {
        if let Some(at) = *self.open_failed_at.lock().unwrap_or_else(PoisonError::into_inner)
            && at.elapsed() < self.config.retry_after
        {
            return Err(ArchiveError::store(
                "open",
                "standalone archive reader failed to open recently",
            ));
        }
        Ok(())
    }

    /// Returns the underlying standalone [`ArchiveReader`], opening it lazily on first request.
    pub async fn reader(&self) -> Result<&Arc<ArchiveReader<S, NoNodeState>>, ArchiveError> {
        if let Some(reader) = self.reader.get() {
            return Ok(reader);
        }
        self.check_open_backoff()?;
        self.reader
            .get_or_try_init(|| async {
                self.check_open_backoff()?;
                let mut guard =
                    OpenAttemptGuard { failed_at: &self.open_failed_at, disarmed: false };
                let result = tokio::time::timeout(
                    self.config.request_timeout,
                    ArchiveReader::open(
                        ExowareArchive::new(Arc::clone(&self.store)),
                        self.verifier.clone(),
                        Arc::new(NoNodeState),
                        self.chain_id,
                        self.genesis_hash,
                        self.config.reader_limits,
                    ),
                )
                .await
                .map_err(|_| ArchiveError::store("open", "timed out"))?;
                match result {
                    Ok(reader) => {
                        guard.disarmed = true;
                        Ok(Arc::new(reader))
                    }
                    Err(err) => {
                        warn!(error = %err, "standalone archive reader failed to open");
                        *self.open_failed_at.lock().unwrap_or_else(PoisonError::into_inner) =
                            Some(Instant::now());
                        guard.disarmed = true;
                        Err(err)
                    }
                }
            })
            .await
    }

    /// Runs `read` inside one archive request (`begin` -> `read` -> `conclude`), retrying once
    /// from a fresh head if a cached-head request hits [`ArchiveError::NotArchived`].
    pub async fn request<T>(
        &self,
        read: impl Clone
        + AsyncFnOnce(
            &ArchiveReader<S, NoNodeState>,
            &ArchiveRequest<S::Session>,
        ) -> Result<T, ArchiveError>,
    ) -> Result<T, ArchiveError> {
        let reader = self.reader().await?;
        let mut request = reader.begin().await?;
        let mut result = read.clone()(reader.as_ref(), &request).await;
        if request.cached_head && matches!(result, Err(ArchiveError::NotArchived { .. })) {
            request = reader.begin_fresh().await?;
            result = read(reader.as_ref(), &request).await;
        }
        reader.conclude(&request, result).await
    }

    /// Resolves `keys` concurrently inside `request` while preserving exact request order.
    pub async fn resolve_keys(
        reader: &ArchiveReader<S, NoNodeState>,
        request: &ArchiveRequest<S::Session>,
        base: u64,
        account_frontier: u64,
        storage_frontier: u64,
        keys: &[StateLookupKey],
    ) -> Result<Vec<StateLookupValue>, ArchiveError> {
        let mut stream = futures::stream::iter(keys.iter().copied().map(|key| async move {
            match key {
                StateLookupKey::Account(address) => reader
                    .account_change_in(request, address, base, account_frontier)
                    .await
                    .map(StateLookupValue::Account),
                StateLookupKey::Storage(address, slot) => reader
                    .storage_change_in(request, address, slot, base, storage_frontier)
                    .await
                    .map(StateLookupValue::Storage),
            }
        }))
        .buffered(STATE_BATCH_CONCURRENCY);
        let mut values = Vec::with_capacity(keys.len());
        while let Some(res) = stream.next().await {
            values.push(res?);
        }
        Ok(values)
    }

    /// Middleware enforced on all protected routes before any request body bytes are read:
    /// checks Bearer authentication immediately, then bounds concurrency permit acquisition,
    /// body streaming, and handler execution under [`ArchiveServerConfig::request_timeout`].
    pub async fn guard_middleware(
        State(state): State<Arc<Self>>,
        request: Request,
        next: Next,
    ) -> Response {
        if !state.config.authorize(request.headers()) {
            return Self::error_response(WireError::Unauthorized);
        }
        let timeout = state.config.request_timeout;
        match tokio::time::timeout(timeout, async {
            let _permit = state.concurrency.acquire().await.map_err(|_| WireError::Store {
                reason: "archive server shutting down".to_string(),
            })?;
            Ok::<Response, WireError>(next.run(request).await)
        })
        .await
        {
            Ok(Ok(response)) => response,
            Ok(Err(err)) => Self::error_response(err),
            Err(_) => Self::error_response(WireError::Store {
                reason: format!("server request timeout of {timeout:?} exceeded"),
            }),
        }
    }

    /// Executes `op`, enforces [`ArchiveServerConfig::max_response_bytes`], and formats the
    /// binary HTTP response.
    pub async fn respond<F, Fut>(&self, op: F) -> Response
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Bytes, WireError>>,
    {
        match op().await {
            Ok(body) if body.len() > self.config.max_response_bytes => {
                Self::error_response(WireError::LimitExceeded {
                    reason: format!(
                        "response size {} exceeds {}-byte limit",
                        body.len(),
                        self.config.max_response_bytes
                    ),
                })
            }
            Ok(body) => Self::ok_response(body),
            Err(err) => Self::error_response(err),
        }
    }

    /// Formats a `200 OK` binary wire response.
    pub fn ok_response(body: Bytes) -> Response {
        (StatusCode::OK, [(CONTENT_TYPE, CONTENT_TYPE_BINARY)], body).into_response()
    }

    /// Formats a typed [`WireError`] response with its corresponding HTTP status code.
    pub fn error_response(err: WireError) -> Response {
        let status =
            StatusCode::from_u16(err.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (status, [(CONTENT_TYPE, CONTENT_TYPE_BINARY)], err.encode()).into_response()
    }
}

/// Embeddable HTTP/2 standalone archive reader server generic over any [`ArchiveStore`].
#[derive(Debug, Clone)]
pub struct ArchiveServer<S: ArchiveStore> {
    /// Shared server state.
    pub state: Arc<ArchiveServerState<S>>,
}

impl<S: ArchiveStore> ArchiveServer<S> {
    /// Wraps an already-opened standalone [`ArchiveReader`].
    pub fn new(reader: Arc<ArchiveReader<S, NoNodeState>>, config: ArchiveServerConfig) -> Self {
        let store = Arc::clone(&reader.archive.store);
        let verifier = reader.verifier.clone();
        let chain_id = reader.config.chain_id;
        let genesis_hash = reader.config.genesis_hash;
        let concurrency = Arc::new(Semaphore::new(config.max_concurrent_requests.max(1)));
        Self {
            state: Arc::new(ArchiveServerState {
                store,
                verifier,
                chain_id,
                genesis_hash,
                config,
                reader: OnceCell::new_with(Some(reader)),
                open_failed_at: Mutex::default(),
                concurrency,
            }),
        }
    }

    /// Creates a server that lazily opens [`ArchiveReader`] against `store` on first request.
    pub fn lazy(
        store: Arc<S>,
        verifier: BlockVerifier,
        chain_id: u64,
        genesis_hash: B256,
        config: ArchiveServerConfig,
    ) -> Self {
        let concurrency = Arc::new(Semaphore::new(config.max_concurrent_requests.max(1)));
        Self {
            state: Arc::new(ArchiveServerState {
                store,
                verifier,
                chain_id,
                genesis_hash,
                config,
                reader: OnceCell::new(),
                open_failed_at: Mutex::default(),
                concurrency,
            }),
        }
    }

    /// Builds the [`Router`] serving all `/v1/*` archive endpoints (embeddable inside an existing
    /// host server or passed directly to [`Self::serve`]).
    ///
    /// Bearer authentication, concurrency limiting, and per-request timeouts execute in middleware
    /// before request body extraction so unauthenticated or slow callers cannot consume permits or
    /// buffer request bodies unboundedly.
    pub fn router(self) -> Router {
        let max_request_bytes = self.state.config.max_request_bytes;
        let protected = Router::new()
            .route(ROUTE_CONFIG, get(Self::config_handler))
            .route(ROUTE_BLOCK, post(Self::block_handler))
            .route(ROUTE_BLOCKS_WITH_RECEIPTS, post(Self::blocks_with_receipts_handler))
            .route(ROUTE_TX_BY_HASH, post(Self::tx_by_hash_handler))
            .route(ROUTE_TX_LOCATION, post(Self::tx_location_handler))
            .route(ROUTE_LOGS, post(Self::logs_handler))
            .route(ROUTE_STATE_OPEN, post(Self::state_open_handler))
            .route(ROUTE_STATE_RESOLVE, post(Self::state_resolve_handler))
            .route(ROUTE_STATE_CONCLUDE, post(Self::state_conclude_handler))
            .layer(DefaultBodyLimit::max(max_request_bytes))
            .layer(from_fn_with_state(
                Arc::clone(&self.state),
                ArchiveServerState::<S>::guard_middleware,
            ))
            .with_state(self.state);
        Router::new()
            .route(ROUTE_HEALTH, get(Self::health))
            .layer(DefaultBodyLimit::max(0))
            .merge(protected)
    }

    /// Serves HTTP/2 (`h2c`) and HTTP/1.1 requests on `listener` until `shutdown` resolves,
    /// bounding live TCP connections, HTTP/1 header read time, and HTTP/2 concurrent streams.
    pub async fn serve(
        self,
        listener: TcpListener,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> std::io::Result<()> {
        let max_connections = self.state.config.max_connections.max(1);
        let max_concurrent_streams =
            self.state.config.max_concurrent_requests.clamp(1, u32::MAX as usize) as u32;
        let request_timeout = self.state.config.request_timeout;
        let router = self.router();
        let conn_permits = Arc::new(Semaphore::new(max_connections));
        let graceful = GracefulShutdown::new();
        let mut shutdown = pin!(shutdown);

        loop {
            let (stream, _peer) = tokio::select! {
                () = &mut shutdown => break,
                accepted = listener.accept() => match accepted {
                    Ok(pair) => pair,
                    Err(err) => {
                        warn!(error = %err, "archive server accept error");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                },
            };
            let Ok(permit) = Arc::clone(&conn_permits).try_acquire_owned() else {
                warn!(max_connections, "archive server connection limit reached; dropping socket");
                drop(stream);
                continue;
            };
            let _ = stream.set_nodelay(true);
            let mut builder = ConnBuilder::new(TokioExecutor::new());
            builder.http1().timer(TokioTimer::new()).header_read_timeout(request_timeout);
            builder
                .http2()
                .timer(TokioTimer::new())
                .max_concurrent_streams(max_concurrent_streams)
                .keep_alive_interval(Some(Duration::from_secs(30)))
                .keep_alive_timeout(Duration::from_secs(10));
            let svc_router = router.clone();
            let service = service_fn(move |req: axum::http::Request<Incoming>| {
                svc_router.clone().oneshot(req.map(Body::new))
            });
            let conn = builder.serve_connection(TokioIo::new(stream), service).into_owned();
            let fut = graceful.watch(conn);
            tokio::spawn(async move {
                let _permit = permit;
                if let Err(err) = fut.await {
                    debug!(error = %err, "archive server connection closed");
                }
            });
        }
        let _ = tokio::time::timeout(request_timeout, graceful.shutdown()).await;
        Ok(())
    }

    async fn health() -> impl IntoResponse {
        (StatusCode::OK, "ok")
    }

    async fn config_handler(State(state): State<Arc<ArchiveServerState<S>>>) -> Response {
        state
            .respond(|| async {
                let reader = state.reader().await.map_err(WireError::from_archive)?;
                Ok(Bytes::from(reader.config.encode()))
            })
            .await
    }

    async fn block_handler(
        State(state): State<Arc<ArchiveServerState<S>>>,
        body: Bytes,
    ) -> Response {
        state
            .respond(|| async {
                let req = BlockRequest::decode(&body)
                    .map_err(|err| WireError::InvalidConfig { reason: err.to_string() })?;
                let block = state
                    .request(async |reader, request| reader.raw_block_in(request, req.number).await)
                    .await
                    .map_err(WireError::from_archive)?;
                Ok(BlockResponse { block }.encode())
            })
            .await
    }

    async fn blocks_with_receipts_handler(
        State(state): State<Arc<ArchiveServerState<S>>>,
        body: Bytes,
    ) -> Response {
        state
            .respond(|| async {
                let req = BlockRangeRequest::decode(&body)
                    .map_err(|err| WireError::InvalidConfig { reason: err.to_string() })?;
                if req.from > req.to {
                    return Err(WireError::LimitExceeded {
                        reason: "from is above to".to_string(),
                    });
                }
                let span = req.to.saturating_sub(req.from).saturating_add(1);
                if span > MAX_BLOCKS_WITH_RECEIPTS {
                    return Err(WireError::LimitExceeded {
                        reason: format!(
                            "{span} blocks requested, limit {MAX_BLOCKS_WITH_RECEIPTS}"
                        ),
                    });
                }
                let max_response_bytes = state.config.max_response_bytes;
                let blocks = state
                    .request(async |reader, request| {
                        reader
                            .raw_blocks_with_receipts_in(
                                request,
                                req.from,
                                req.to,
                                max_response_bytes,
                            )
                            .await
                    })
                    .await
                    .map_err(WireError::from_archive)?;
                Ok(BlocksWithReceiptsResponse { blocks }.encode())
            })
            .await
    }

    async fn tx_by_hash_handler(
        State(state): State<Arc<ArchiveServerState<S>>>,
        body: Bytes,
    ) -> Response {
        state
            .respond(|| async {
                let req = HashRequest::decode(&body)
                    .map_err(|err| WireError::InvalidConfig { reason: err.to_string() })?;
                let resolved = AtomicBool::new(false);
                let result = state
                    .request(async |reader, request| {
                        let Some((number, index)) =
                            reader.locate_transaction_in(request, req.hash).await?
                        else {
                            return Ok(TxByHashResponse::Miss);
                        };
                        resolved.store(true, Ordering::Relaxed);
                        let block = reader.raw_block_in(request, number).await?;
                        Ok(TxByHashResponse::Found { number, index, block })
                    })
                    .await;
                match result {
                    Ok(resp) => Ok(resp.encode()),
                    Err(err) => {
                        let wire = WireError::from_archive(err);
                        if resolved.into_inner() {
                            Err(WireError::HashResolved(Box::new(wire)))
                        } else {
                            Err(wire)
                        }
                    }
                }
            })
            .await
    }

    async fn tx_location_handler(
        State(state): State<Arc<ArchiveServerState<S>>>,
        body: Bytes,
    ) -> Response {
        state
            .respond(|| async {
                let req = HashRequest::decode(&body)
                    .map_err(|err| WireError::InvalidConfig { reason: err.to_string() })?;
                let resolved = AtomicBool::new(false);
                let result = state
                    .request(async |reader, request| {
                        let Some((number, index)) =
                            reader.locate_transaction_in(request, req.hash).await?
                        else {
                            return Ok(TxLocationResponse::Miss);
                        };
                        resolved.store(true, Ordering::Relaxed);
                        let (header, body) = reader.raw_header_body_in(request, number).await?;
                        Ok(TxLocationResponse::Found { number, index, header, body })
                    })
                    .await;
                match result {
                    Ok(resp) => Ok(resp.encode()),
                    Err(err) => {
                        let wire = WireError::from_archive(err);
                        if resolved.into_inner() {
                            Err(WireError::HashResolved(Box::new(wire)))
                        } else {
                            Err(wire)
                        }
                    }
                }
            })
            .await
    }

    async fn logs_handler(
        State(state): State<Arc<ArchiveServerState<S>>>,
        body: Bytes,
    ) -> Response {
        state
            .respond(|| async {
                let req = LogsRequest::decode(&body)
                    .map_err(|err| WireError::InvalidConfig { reason: err.to_string() })?;
                let max_logs = req.max_logs.map(|m| usize::try_from(m).unwrap_or(usize::MAX));
                let max_wildcard = state.config.max_wildcard_log_blocks;
                let max_response_bytes = state.config.max_response_bytes;
                let blocks = state
                    .request(async |reader, request| {
                        reader
                            .raw_logs_in(
                                request,
                                &req.filter,
                                max_logs,
                                max_wildcard,
                                max_response_bytes,
                            )
                            .await
                    })
                    .await
                    .map_err(WireError::from_archive)?;
                Ok(LogsResponse { blocks }.encode())
            })
            .await
    }

    async fn state_open_handler(
        State(state): State<Arc<ArchiveServerState<S>>>,
        body: Bytes,
    ) -> Response {
        state
            .respond(|| async {
                let req = OpenStateRequest::decode(&body)
                    .map_err(|err| WireError::InvalidConfig { reason: err.to_string() })?;
                let prefetch_bytes = (req.prefetch_bytes as usize)
                    .min(state.config.max_prefetch_bytes)
                    .min(MAX_PREFETCH_WINDOW_BYTES);
                let prefetch_blocks = req
                    .prefetch_blocks
                    .min(state.config.max_prefetch_blocks)
                    .min(MAX_PREFETCH_WINDOW_BLOCKS);
                let resp = state
                    .request(async |reader, request| {
                        let header = reader.raw_header_in(request, req.number).await?;
                        let snapshot = request.snapshot.ok_or(ArchiveError::NotArchived {
                            block: req.number,
                            highest: None,
                        })?;
                        let (account_rows, storage_rows) =
                            if prefetch_bytes > 0 && prefetch_blocks > 0 {
                                reader
                                    .prefetch_raw_window_in(
                                        request,
                                        req.number,
                                        prefetch_blocks,
                                        prefetch_bytes,
                                    )
                                    .await
                            } else {
                                (Vec::new(), Vec::new())
                            };
                        let store_floor = request.session.observed().max(reader.head_floor());
                        Ok(OpenStateResponse {
                            header,
                            snapshot: StateSnapshot {
                                highest_segment: snapshot.highest_segment,
                                head_block: reader.config.last_block(snapshot.highest_segment),
                                head_hash: snapshot.marker.last_hash,
                                earliest_segment: snapshot.earliest_segment,
                                store_floor,
                            },
                            account_rows,
                            storage_rows,
                        })
                    })
                    .await
                    .map_err(WireError::from_archive)?;
                Ok(resp.encode())
            })
            .await
    }

    async fn state_resolve_handler(
        State(state): State<Arc<ArchiveServerState<S>>>,
        body: Bytes,
    ) -> Response {
        state
            .respond(|| async {
                let req = ResolveStateRequest::decode(&body)
                    .map_err(|err| WireError::InvalidConfig { reason: err.to_string() })?;
                if req.keys.is_empty() || req.keys.len() > MAX_STATE_BATCH_KEYS {
                    return Err(WireError::InvalidConfig {
                        reason: format!(
                            "state batch size {} must be in 1..={MAX_STATE_BATCH_KEYS}",
                            req.keys.len()
                        ),
                    });
                }
                if req.account_frontier < req.base || req.storage_frontier < req.base {
                    return Err(WireError::InvalidConfig {
                        reason: "state frontier cannot be below base block".to_string(),
                    });
                }
                let reader = state.reader().await.map_err(WireError::from_archive)?;
                let values = match req.snapshot {
                    Some(snap) => {
                        let request = reader
                            .verified_snapshot_request(
                                snap.highest_segment,
                                snap.earliest_segment,
                                snap.head_block,
                                snap.head_hash,
                                req.base,
                                snap.store_floor,
                            )
                            .await
                            .map_err(WireError::from_archive)?;
                        let res = ArchiveServerState::resolve_keys(
                            reader.as_ref(),
                            &request,
                            req.base,
                            req.account_frontier,
                            req.storage_frontier,
                            &req.keys,
                        )
                        .await;
                        ExowareMetrics::request_store_reads()
                            .record(request.session.calls() as f64);
                        res.map_err(WireError::from_archive)?
                    }
                    None => {
                        let mut request = if req.fresh {
                            reader.begin_fresh().await.map_err(WireError::from_archive)?
                        } else {
                            reader.begin().await.map_err(WireError::from_archive)?
                        };
                        let mut res = ArchiveServerState::resolve_keys(
                            reader.as_ref(),
                            &request,
                            req.base,
                            req.account_frontier,
                            req.storage_frontier,
                            &req.keys,
                        )
                        .await;
                        if request.cached_head
                            && matches!(res, Err(ArchiveError::NotArchived { .. }))
                        {
                            request =
                                reader.begin_fresh().await.map_err(WireError::from_archive)?;
                            res = ArchiveServerState::resolve_keys(
                                reader.as_ref(),
                                &request,
                                req.base,
                                req.account_frontier,
                                req.storage_frontier,
                                &req.keys,
                            )
                            .await;
                        }
                        reader.conclude(&request, res).await.map_err(WireError::from_archive)?
                    }
                };
                Ok(ResolveStateResponse { values }.encode())
            })
            .await
    }

    async fn state_conclude_handler(
        State(state): State<Arc<ArchiveServerState<S>>>,
        body: Bytes,
    ) -> Response {
        state
            .respond(|| async {
                let req = ConcludeStateRequest::decode(&body)
                    .map_err(|err| WireError::InvalidConfig { reason: err.to_string() })?;
                let reader = state.reader().await.map_err(WireError::from_archive)?;
                let effective_floor = req.store_floor.max(reader.head_floor());
                let request = ArchiveRequest {
                    session: reader.archive.store.fixed_session(effective_floor),
                    snapshot: None,
                    lowest_block: std::sync::atomic::AtomicU64::new(req.lowest_block),
                    segment_hashes: Mutex::default(),
                    cached_head: false,
                };
                reader.conclude(&request, Ok(())).await.map_err(WireError::from_archive)?;
                Ok(Bytes::new())
            })
            .await
    }
}

/// CLI arguments for running the standalone Exoware archive reader binary on the Exoware host.
///
/// Secrets (`EXOWARE_API_KEY` for upstream Exoware and `BASE_ARCHIVE_READER_TOKEN` for incoming
/// Bearer auth) are read strictly from environment variables; there are no CLI flags for them.
#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(
    name = "base-exoware-archive-reader",
    about = "Standalone HTTP/2 archive reader colocatable on the Exoware host (zero reth node dependencies)"
)]
pub struct ArchiveServerArgs {
    /// TCP listen address (`host:port`) for incoming HTTP/2 archive reader requests.
    #[arg(long = "listen", default_value = DEFAULT_SERVER_LISTEN_ADDR, value_name = "ADDR")]
    pub listen: SocketAddr,

    /// Upstream Exoware store URL (typically loopback `http://127.0.0.1:<port>`).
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

    /// Chain identity (`base` / `mainnet`, `base-sepolia` / `sepolia`, `zeronet`, `devnet`).
    #[arg(long = "chain", default_value = "base", value_name = "CHAIN")]
    pub chain: String,

    /// Per-call timeout to the upstream Exoware store.
    #[arg(
        long = "store-timeout",
        default_value = "5s",
        value_parser = humantime::parse_duration,
        value_name = "DURATION"
    )]
    pub store_timeout: Duration,

    /// Per-request deadline enforced on incoming reader requests.
    #[arg(
        long = "request-timeout",
        default_value = "10s",
        value_parser = humantime::parse_duration,
        value_name = "DURATION"
    )]
    pub request_timeout: Duration,

    /// Cross-request decoded cache budget in bytes; `0` disables caching.
    #[arg(long = "cache-bytes", default_value_t = DEFAULT_CACHE_BYTES, value_name = "BYTES")]
    pub cache_bytes: usize,

    /// Balanced HTTP/2 connections to the upstream Exoware store; `0` uses the SDK default.
    #[arg(
        long = "store-connections",
        default_value_t = DEFAULT_SERVER_STORE_CONNECTIONS,
        value_name = "N"
    )]
    pub store_connections: usize,

    /// Maximum concurrent incoming reader requests (also caps HTTP/2 concurrent streams per
    /// connection).
    #[arg(
        long = "max-concurrent-requests",
        default_value_t = DEFAULT_SERVER_MAX_CONCURRENT_REQUESTS,
        value_parser = Self::parse_nonzero_usize,
        value_name = "N"
    )]
    pub max_concurrent_requests: usize,

    /// Maximum live TCP connections accepted simultaneously.
    #[arg(
        long = "max-connections",
        default_value_t = DEFAULT_SERVER_MAX_CONNECTIONS,
        value_parser = Self::parse_nonzero_usize,
        value_name = "N"
    )]
    pub max_connections: usize,

    /// Maximum encoded HTTP response body size in bytes.
    #[arg(
        long = "max-response-bytes",
        default_value_t = DEFAULT_MAX_RESPONSE_BYTES,
        value_parser = Self::parse_nonzero_usize,
        value_name = "BYTES"
    )]
    pub max_response_bytes: usize,

    /// Maximum changeset prefetch window bytes allowed per `open_state` call (capped at
    /// [`MAX_PREFETCH_WINDOW_BYTES`]).
    #[arg(
        long = "max-prefetch-bytes",
        default_value_t = MAX_PREFETCH_WINDOW_BYTES,
        value_parser = Self::parse_max_prefetch_bytes,
        value_name = "BYTES"
    )]
    pub max_prefetch_bytes: usize,

    /// Maximum changeset prefetch window blocks allowed per `open_state` call (capped at
    /// [`MAX_PREFETCH_WINDOW_BLOCKS`]).
    #[arg(
        long = "max-prefetch-blocks",
        default_value_t = MAX_PREFETCH_WINDOW_BLOCKS,
        value_parser = Self::parse_max_prefetch_blocks,
        value_name = "BLOCKS"
    )]
    pub max_prefetch_blocks: u64,
}

impl ArchiveServerArgs {
    /// Parses a strictly positive `usize`.
    pub fn parse_nonzero_usize(raw: &str) -> Result<usize, String> {
        let value: usize = raw.parse().map_err(|err| format!("invalid integer {raw:?}: {err}"))?;
        if value == 0 {
            return Err("value must be at least 1".to_string());
        }
        Ok(value)
    }

    /// Parses `--max-prefetch-bytes` bounded by [`MAX_PREFETCH_WINDOW_BYTES`].
    pub fn parse_max_prefetch_bytes(raw: &str) -> Result<usize, String> {
        let value: usize = raw.parse().map_err(|err| format!("invalid integer {raw:?}: {err}"))?;
        if value > MAX_PREFETCH_WINDOW_BYTES {
            return Err(format!("value must be at most {MAX_PREFETCH_WINDOW_BYTES}"));
        }
        Ok(value)
    }

    /// Parses `--max-prefetch-blocks` bounded by [`MAX_PREFETCH_WINDOW_BLOCKS`].
    pub fn parse_max_prefetch_blocks(raw: &str) -> Result<u64, String> {
        let value: u64 = raw.parse().map_err(|err| format!("invalid integer {raw:?}: {err}"))?;
        if value > MAX_PREFETCH_WINDOW_BLOCKS {
            return Err(format!("value must be at most {MAX_PREFETCH_WINDOW_BLOCKS}"));
        }
        Ok(value)
    }

    /// Parses and validates `--namespace`.
    pub fn parse_namespace(namespace: &str) -> Result<String, ArchiveError> {
        ExowareStore::validate_namespace(namespace)?;
        Ok(namespace.to_string())
    }

    /// Resolves `--chain` into a [`BaseChainSpec`].
    pub fn chain_spec(&self) -> Result<Arc<BaseChainSpec>, ArchiveError> {
        let spec = match self.chain.as_str() {
            "base" | "mainnet" | "base-mainnet" => BaseChainSpec::mainnet(),
            "sepolia" | "base-sepolia" => BaseChainSpec::sepolia(),
            "zeronet" | "base-zeronet" => BaseChainSpec::zeronet(),
            "devnet" | "base-devnet" => BaseChainSpec::devnet(),
            other => {
                return Err(ArchiveError::InvalidConfig {
                    reason: format!(
                        "unsupported --chain {other:?}; expected base, base-sepolia, zeronet, or devnet"
                    ),
                });
            }
        };
        Ok(Arc::new(spec))
    }

    /// Reads optional [`READER_TOKEN_ENV`] from the environment, rejecting an explicitly empty
    /// or non-UTF-8 value so a misconfigured secret never silently disables authentication.
    pub fn read_env_token() -> Result<Option<String>, ArchiveError> {
        match std::env::var(READER_TOKEN_ENV) {
            Ok(token) => Self::parse_env_token(Some(token)),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(std::env::VarError::NotUnicode(_)) => Err(ArchiveError::InvalidConfig {
                reason: format!("{READER_TOKEN_ENV} must be valid UTF-8"),
            }),
        }
    }

    /// Validates an optional raw environment token string.
    pub fn parse_env_token(raw: Option<String>) -> Result<Option<String>, ArchiveError> {
        match raw {
            None => Ok(None),
            Some(token) if token.is_empty() => Err(ArchiveError::InvalidConfig {
                reason: format!("{READER_TOKEN_ENV} is set but empty"),
            }),
            Some(token) => Ok(Some(token)),
        }
    }

    /// Builds [`ArchiveServerConfig`] from these CLI arguments and optional `auth_token`.
    pub fn server_config(&self, auth_token: Option<String>) -> ArchiveServerConfig {
        ArchiveServerConfig {
            reader_limits: ReaderLimits {
                cache_bytes: self.cache_bytes,
                ..ReaderLimits::default()
            },
            request_timeout: self.request_timeout,
            max_concurrent_requests: self.max_concurrent_requests,
            max_connections: self.max_connections,
            max_response_bytes: self.max_response_bytes,
            max_prefetch_bytes: self.max_prefetch_bytes,
            max_prefetch_blocks: self.max_prefetch_blocks,
            auth_token,
            ..ArchiveServerConfig::default()
        }
    }

    /// Connects to Exoware and serves the standalone reader until Ctrl-C.
    ///
    /// Callers (such as `bin/exoware-archive-reader`) own tracing subscriber initialization.
    pub async fn run(self) -> Result<(), ArchiveError> {
        let chain_spec = self.chain_spec()?;
        let auth_token = Self::read_env_token()?;
        let auth_enabled = auth_token.is_some();
        let store = Arc::new(ExowareStore::connect_with(
            &self.store_url,
            &self.namespace,
            self.store_timeout,
            self.store_connections,
        )?);
        let chain_id = chain_spec.inner.chain.id();
        let genesis_hash = chain_spec.inner.genesis_hash();
        let server = ArchiveServer::lazy(
            store,
            BlockVerifier::new(chain_spec),
            chain_id,
            genesis_hash,
            self.server_config(auth_token),
        );
        let listener =
            TcpListener::bind(self.listen).await.map_err(|err| ArchiveError::store("bind", err))?;
        let bound = listener.local_addr().map_err(|err| ArchiveError::store("bind", err))?;
        info!(
            listen = %bound,
            namespace = %self.namespace,
            chain_id,
            auth_enabled,
            "standalone Exoware archive reader listening"
        );
        server
            .serve(listener, async {
                let _ = tokio::signal::ctrl_c().await;
            })
            .await
            .map_err(|err| ArchiveError::store("serve", err))
    }
}

impl Default for ArchiveServerArgs {
    fn default() -> Self {
        Self {
            listen: DEFAULT_SERVER_LISTEN_ADDR.parse().expect("valid default listen addr"),
            store_url: "http://127.0.0.1:8080".to_string(),
            namespace: DEFAULT_NAMESPACE.to_string(),
            chain: "base".to_string(),
            store_timeout: DEFAULT_STORE_TIMEOUT,
            request_timeout: DEFAULT_SERVER_REQUEST_TIMEOUT,
            cache_bytes: DEFAULT_CACHE_BYTES,
            store_connections: DEFAULT_SERVER_STORE_CONNECTIONS,
            max_concurrent_requests: DEFAULT_SERVER_MAX_CONCURRENT_REQUESTS,
            max_connections: DEFAULT_SERVER_MAX_CONNECTIONS,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            max_prefetch_bytes: MAX_PREFETCH_WINDOW_BYTES,
            max_prefetch_blocks: MAX_PREFETCH_WINDOW_BLOCKS,
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::error::ErrorKind::{UnknownArgument, ValueValidation};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
        sync::oneshot,
    };

    use super::*;

    #[test]
    fn bearer_authorization_and_redacted_debug() {
        let mut cfg = ArchiveServerConfig::default();
        let empty_headers = HeaderMap::new();
        assert!(cfg.authorize(&empty_headers), "no token configured allows requests");

        cfg.auth_token = Some("s3cr3t-token".to_string());
        let debug = format!("{cfg:?}");
        assert!(!debug.contains("s3cr3t-token"), "auth token must never appear in Debug: {debug}");
        assert!(debug.contains("<redacted>"));

        assert!(!cfg.authorize(&empty_headers), "missing header rejected");
        let mut wrong = HeaderMap::new();
        wrong.insert(AUTHORIZATION, "Bearer s3cr3t-toke".parse().unwrap());
        assert!(!cfg.authorize(&wrong), "prefix mismatch rejected");
        let mut wrong_scheme = HeaderMap::new();
        wrong_scheme.insert(AUTHORIZATION, "Basic s3cr3t-token".parse().unwrap());
        assert!(!cfg.authorize(&wrong_scheme), "non-Bearer scheme rejected");
        let mut good = HeaderMap::new();
        good.insert(AUTHORIZATION, "Bearer s3cr3t-token".parse().unwrap());
        assert!(cfg.authorize(&good), "matching Bearer token accepted");

        // Explicitly empty configured token fails closed.
        cfg.auth_token = Some(String::new());
        let mut empty_bearer = HeaderMap::new();
        empty_bearer.insert(AUTHORIZATION, "Bearer ".parse().unwrap());
        assert!(!cfg.authorize(&empty_bearer));
        assert!(ArchiveServerArgs::parse_env_token(Some(String::new())).is_err());
        assert_eq!(ArchiveServerArgs::parse_env_token(None).unwrap(), None);
        assert_eq!(
            ArchiveServerArgs::parse_env_token(Some("tok".to_string())).unwrap(),
            Some("tok".to_string())
        );
    }

    #[test]
    fn cli_args_reject_secret_flags_and_invalid_values() {
        let args = ArchiveServerArgs::try_parse_from([
            "base-exoware-archive-reader",
            "--listen",
            "127.0.0.1:9001",
            "--store-url",
            "http://127.0.0.1:8080",
            "--namespace",
            "base-archive/",
            "--chain",
            "base-sepolia",
            "--store-timeout",
            "3s",
            "--request-timeout",
            "12s",
            "--max-concurrent-requests",
            "64",
        ])
        .expect("valid args parse");
        assert_eq!(args.chain_spec().unwrap().inner.chain.id(), 84532);
        assert_eq!(args.max_concurrent_requests, 64);

        for (flags, kind) in [
            (vec!["--store-url", "http://127.0.0.1:8080", "--token", "secret"], UnknownArgument),
            (vec!["--store-url", "http://127.0.0.1:8080", "--api-key", "secret"], UnknownArgument),
            (
                vec!["--store-url", "http://127.0.0.1:8080", "--namespace", "bad-ns"],
                ValueValidation,
            ),
            (
                vec!["--store-url", "http://127.0.0.1:8080", "--max-concurrent-requests", "0"],
                ValueValidation,
            ),
            (
                vec!["--store-url", "http://127.0.0.1:8080", "--max-connections", "0"],
                ValueValidation,
            ),
            (
                vec!["--store-url", "http://127.0.0.1:8080", "--max-response-bytes", "0"],
                ValueValidation,
            ),
            (
                vec!["--store-url", "http://127.0.0.1:8080", "--max-prefetch-blocks", "65"],
                ValueValidation,
            ),
            (
                vec!["--store-url", "http://127.0.0.1:8080", "--max-prefetch-bytes", "16777217"],
                ValueValidation,
            ),
        ] {
            let err = ArchiveServerArgs::try_parse_from(
                ["base-exoware-archive-reader"].iter().chain(&flags).copied(),
            )
            .unwrap_err();
            assert_eq!(err.kind(), kind, "flags={flags:?}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pre_body_auth_timeout_and_header_slowloris_guards() {
        let store = Arc::new(
            ExowareStore::connect("http://127.0.0.1:1", DEFAULT_NAMESPACE, DEFAULT_STORE_TIMEOUT)
                .expect("store"),
        );
        let chain_spec = Arc::new(BaseChainSpec::devnet());
        let chain_id = chain_spec.inner.chain.id();
        let genesis_hash = chain_spec.inner.genesis_hash();
        let server = ArchiveServer::lazy(
            store,
            BlockVerifier::new(chain_spec),
            chain_id,
            genesis_hash,
            ArchiveServerConfig {
                request_timeout: Duration::from_millis(200),
                max_concurrent_requests: 1,
                max_connections: 16,
                auth_token: Some("top-secret".to_string()),
                ..ArchiveServerConfig::default()
            },
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let _ = server
                .serve(listener, async {
                    let _ = stop_rx.await;
                })
                .await;
        });

        // 1. Unauthenticated stalled body must be rejected immediately with 401 BEFORE reading
        //    body bytes or waiting for `request_timeout`.
        {
            let start = Instant::now();
            let mut stream = TcpStream::connect(addr).await.expect("connect");
            stream
                .write_all(
                    b"POST /v1/block HTTP/1.1\r\nHost: localhost\r\nContent-Length: 100000\r\n\r\n",
                )
                .await
                .expect("write");
            let mut buf = [0u8; 512];
            let n = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buf))
                .await
                .expect("401 must arrive promptly without waiting for body")
                .expect("read");
            let response = String::from_utf8_lossy(&buf[..n]);
            assert!(
                response.starts_with("HTTP/1.1 401 "),
                "expected immediate 401 Unauthorized, got: {response:?}"
            );
            assert!(
                start.elapsed() < Duration::from_millis(150),
                "unauthenticated rejection waited {:?} instead of failing before body read",
                start.elapsed()
            );
        }

        // 2. Authenticated stalled body must be aborted by `request_timeout` (not hang forever)
        //    and release its concurrency permit.
        {
            let mut stream = TcpStream::connect(addr).await.expect("connect");
            stream
                .write_all(
                    b"POST /v1/block HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer top-secret\r\nContent-Length: 100000\r\n\r\n",
                )
                .await
                .expect("write");
            let mut buf = [0u8; 512];
            let n = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buf))
                .await
                .expect("stalled authenticated body must time out")
                .expect("read");
            let response = String::from_utf8_lossy(&buf[..n]);
            assert!(
                response.starts_with("HTTP/1.1 503 "),
                "expected 503 timeout on stalled body, got: {response:?}"
            );
        }

        // 3. Incomplete HTTP/1 headers (slowloris) are closed by hyper's `header_read_timeout`.
        {
            let mut stream = TcpStream::connect(addr).await.expect("connect");
            stream.write_all(b"POST /v1/block HTTP/1.1\r\nHost: local").await.expect("write");
            let mut buf = [0u8; 128];
            let res = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buf))
                .await
                .expect("incomplete headers must close via header_read_timeout");
            assert!(
                matches!(res, Ok(0) | Err(_)),
                "expected EOF or reset on header slowloris, got {res:?}"
            );
        }

        // 4. Server remains healthy and concurrency permit was released.
        {
            let mut stream = TcpStream::connect(addr).await.expect("connect");
            stream
                .write_all(
                    b"GET /v1/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                )
                .await
                .expect("write");
            let mut resp = Vec::new();
            tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut resp))
                .await
                .expect("health responds promptly")
                .expect("read");
            assert!(
                String::from_utf8_lossy(&resp).starts_with("HTTP/1.1 200 "),
                "expected 200 on health after slowloris tests"
            );
        }

        let _ = stop_tx.send(());
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }
}
