//! Bounded, authenticated read-only HTTP/2 export server for upstream full nodes.
//!
//! [`ExportServer`] wraps any [`BlockSource`] with zero reth node dependencies and serves
//! finalized canonical blocks, receipts, senders, and exact account/storage changesets to a
//! standalone archive writer sidecar with constant-time Bearer auth, concurrency and byte-budget
//! caps, per-IP connection limits, first-authenticated-request deadlines, idle timeouts, and
//! stream stall timeouts.

use std::{
    collections::HashMap,
    fmt,
    future::Future,
    hint::black_box,
    io,
    net::IpAddr,
    pin::pin,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use alloy_eips::BlockNumHash;
use alloy_primitives::B256;
use axum::{
    Extension, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Request, State},
    http::{
        HeaderMap, HeaderValue, StatusCode,
        header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE},
    },
    middleware::{Next, from_fn_with_state},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base_archive::{ArchiveError, BlockSource, SegmentLoader};
use hyper::{body::Incoming, service::service_fn};
use hyper_util::{
    rt::{TokioExecutor, TokioIo, TokioTimer},
    server::conn::auto::Builder as ConnBuilder,
};
use tokio::{
    net::TcpListener,
    sync::{Notify, Semaphore, watch},
};
use tower::ServiceExt;
use tracing::{debug, warn};

use crate::{
    BlockCodec, BlockRangeRequest, BlockRequest, CONTENT_TYPE_BINARY,
    DEFAULT_MAX_EXPORT_BLOCKS_PER_REQUEST, DEFAULT_MAX_RESPONSE_BYTES, ExportBlocksResponse,
    ExportHeaderResponse, ExportStatusResponse, MAX_EXPORT_BLOCKS_PER_REQUEST,
    MAX_REQUEST_BODY_BYTES, ROUTE_EXPORT_BLOCKS, ROUTE_EXPORT_HEADER, ROUTE_EXPORT_STATUS,
    ROUTE_HEALTH, RawExportBlock, WireError,
};

/// Default per-request wall-clock deadline enforced by [`ExportServer`].
pub const DEFAULT_EXPORT_SERVER_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Default idle timeout before closing an authenticated export connection with zero in-flight
/// requests.
pub const DEFAULT_EXPORT_SERVER_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Default concurrent request limit on [`ExportServer`].
pub const DEFAULT_EXPORT_SERVER_MAX_CONCURRENT_REQUESTS: usize = 16;

/// Default maximum live TCP connections accepted simultaneously by [`ExportServer::serve`].
pub const DEFAULT_EXPORT_SERVER_MAX_CONNECTIONS: usize = 128;

/// Default maximum live TCP connections accepted simultaneously from one peer IP address on a
/// non-loopback listener.
pub const DEFAULT_EXPORT_SERVER_MAX_CONNECTIONS_PER_IP: usize = 32;

/// Default global ceiling on total in-flight `/v1/export/blocks` response buffer bytes across all
/// concurrent requests (`256 MiB`).
pub const DEFAULT_EXPORT_SERVER_MAX_IN_FLIGHT_RESPONSE_BYTES: usize = 256 * 1024 * 1024;

/// Chunk size used when streaming encoded `/v1/export/blocks` responses so slow readers keep
/// their byte-budget permit held until the payload drains.
const EXPORT_STREAM_CHUNK_BYTES: usize = 64 * 1024;

/// Runtime configuration for [`ExportServer`].
#[derive(Clone)]
pub struct ExportServerConfig {
    /// Per-request deadline covering body reads, concurrency wait, and blocking provider reads.
    pub request_timeout: Duration,
    /// Idle timeout before closing an authenticated connection with zero in-flight requests.
    pub idle_timeout: Duration,
    /// Maximum HTTP requests executed concurrently (also caps HTTP/2 concurrent streams).
    pub max_concurrent_requests: usize,
    /// Maximum live TCP connections accepted simultaneously.
    pub max_connections: usize,
    /// Maximum live TCP connections accepted simultaneously from one peer IP (`0` disables
    /// per-IP limiting, used by default on loopback listeners behind a local TLS reverse proxy).
    pub max_connections_per_ip: usize,
    /// Maximum accepted HTTP request body size in bytes.
    pub max_request_bytes: usize,
    /// Maximum encoded HTTP response body size in bytes.
    pub max_response_bytes: usize,
    /// Global ceiling on total in-flight `/v1/export/blocks` response bytes across concurrent
    /// requests (floored at [`Self::max_response_bytes`] so at least one request fits).
    pub max_in_flight_response_bytes: usize,
    /// Maximum consecutive blocks served by one [`ROUTE_EXPORT_BLOCKS`] request.
    pub max_blocks_per_request: u64,
    /// Optional shared Bearer token required on all routes except [`ROUTE_HEALTH`].
    pub auth_token: Option<String>,
}

impl fmt::Debug for ExportServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExportServerConfig")
            .field("request_timeout", &self.request_timeout)
            .field("idle_timeout", &self.idle_timeout)
            .field("max_concurrent_requests", &self.max_concurrent_requests)
            .field("max_connections", &self.max_connections)
            .field("max_connections_per_ip", &self.max_connections_per_ip)
            .field("max_request_bytes", &self.max_request_bytes)
            .field("max_response_bytes", &self.max_response_bytes)
            .field("max_in_flight_response_bytes", &self.max_in_flight_response_bytes)
            .field("max_blocks_per_request", &self.max_blocks_per_request)
            .field("auth_token", &self.auth_token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl Default for ExportServerConfig {
    fn default() -> Self {
        Self {
            request_timeout: DEFAULT_EXPORT_SERVER_REQUEST_TIMEOUT,
            idle_timeout: DEFAULT_EXPORT_SERVER_IDLE_TIMEOUT,
            max_concurrent_requests: DEFAULT_EXPORT_SERVER_MAX_CONCURRENT_REQUESTS,
            max_connections: DEFAULT_EXPORT_SERVER_MAX_CONNECTIONS,
            max_connections_per_ip: DEFAULT_EXPORT_SERVER_MAX_CONNECTIONS_PER_IP,
            max_request_bytes: MAX_REQUEST_BODY_BYTES,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            max_in_flight_response_bytes: DEFAULT_EXPORT_SERVER_MAX_IN_FLIGHT_RESPONSE_BYTES,
            max_blocks_per_request: DEFAULT_MAX_EXPORT_BLOCKS_PER_REQUEST,
            auth_token: None,
        }
    }
}

impl ExportServerConfig {
    /// Checks `headers` against [`Self::auth_token`] using constant-time byte comparison.
    pub fn authorize(&self, headers: &HeaderMap) -> bool {
        Self::authorize_headers(self.auth_token.as_deref(), headers)
    }

    /// Checks `headers` against an optional expected Bearer token using constant-time byte
    /// comparison.
    pub fn authorize_headers(expected: Option<&str>, headers: &HeaderMap) -> bool {
        let Some(expected) = expected else {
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

    /// Formats a successful binary wire response.
    pub fn ok_response(body: Bytes) -> Response {
        (StatusCode::OK, [(CONTENT_TYPE, CONTENT_TYPE_BINARY)], body).into_response()
    }

    /// Formats a structured [`WireError`] response with its canonical HTTP status code.
    pub fn error_response(err: WireError) -> Response {
        let status =
            StatusCode::from_u16(err.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (status, [(CONTENT_TYPE, CONTENT_TYPE_BINARY)], err.encode()).into_response()
    }

    /// Serves `router` over HTTP/2 (`h2c`) and HTTP/1.1 on `listener` until `shutdown` resolves,
    /// enforcing the connection, per-IP, first-authenticated-request, idle, HTTP/1 header, and
    /// HTTP/2 stream bounds configured on `self`.
    pub async fn serve_router(
        &self,
        router: Router,
        listener: TcpListener,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> io::Result<()> {
        let max_connections = self.max_connections.max(1);
        let max_connections_per_ip = self.max_connections_per_ip.min(max_connections);
        let max_concurrent_streams =
            self.max_concurrent_requests.clamp(1, u32::MAX as usize) as u32;
        let request_timeout = self.request_timeout;
        let idle_timeout = self.idle_timeout;
        let first_request_timeout = request_timeout.min(idle_timeout);
        let auth_cfg = Arc::new(self.clone());
        let conn_permits = Arc::new(Semaphore::new(max_connections));
        let ip_limiter = Arc::new(IpConnectionLimiter::default());
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (close_tx, close_rx) = watch::channel(());
        let mut shutdown = pin!(shutdown);

        loop {
            let (stream, peer) = tokio::select! {
                () = &mut shutdown => break,
                accepted = listener.accept() => match accepted {
                    Ok(pair) => pair,
                    Err(err) => {
                        warn!(error = %err, "export server accept error");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                },
            };
            let Ok(permit) = Arc::clone(&conn_permits).try_acquire_owned() else {
                warn!(max_connections, "export server connection limit reached; dropping socket");
                drop(stream);
                continue;
            };
            let ip_guard = if max_connections_per_ip > 0 {
                let Some(guard) = ip_limiter.try_acquire(peer.ip(), max_connections_per_ip) else {
                    warn!(
                        peer_ip = %peer.ip(),
                        max_connections_per_ip,
                        "export server per-IP connection limit reached; dropping socket"
                    );
                    drop(stream);
                    continue;
                };
                Some(guard)
            } else {
                None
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
            let activity = Arc::new(ConnectionActivity::default());
            let svc_activity = Arc::clone(&activity);
            let svc_auth = Arc::clone(&auth_cfg);
            let svc_router = router.clone();
            let service = service_fn(move |mut req: axum::http::Request<Incoming>| {
                let authorized = svc_auth.authorize(req.headers());
                let guard = svc_activity.start_request(authorized);
                req.extensions_mut().insert(Arc::clone(&svc_activity));
                let fut = svc_router.clone().oneshot(req.map(Body::new));
                async move {
                    let _guard = guard;
                    fut.await
                }
            });
            let conn = builder.serve_connection(TokioIo::new(stream), service).into_owned();
            let mut conn_shutdown = shutdown_rx.clone();
            let conn_close_guard = close_rx.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let _ip_guard = ip_guard;
                let _close_guard = conn_close_guard;
                let first_deadline = tokio::time::Instant::now() + first_request_timeout;
                let mut conn = pin!(conn);
                let mut drain_gracefully = false;
                loop {
                    if *conn_shutdown.borrow() {
                        drain_gracefully = true;
                        break;
                    }
                    let mut notified = pin!(activity.changed.notified());
                    notified.as_mut().enable();
                    if !activity.authenticated.load(Ordering::Acquire) {
                        tokio::select! {
                            res = &mut conn => {
                                if let Err(err) = res {
                                    debug!(error = %err, "export server connection closed");
                                }
                                break;
                            }
                            _ = conn_shutdown.changed() => {
                                drain_gracefully = true;
                                break;
                            }
                            () = &mut notified => {}
                            () = tokio::time::sleep_until(first_deadline) => {
                                debug!("closing unauthenticated or silent export server connection");
                                break;
                            }
                        }
                    } else if activity.in_flight.load(Ordering::Acquire) > 0 {
                        tokio::select! {
                            res = &mut conn => {
                                if let Err(err) = res {
                                    debug!(error = %err, "export server connection closed");
                                }
                                break;
                            }
                            _ = conn_shutdown.changed() => {
                                drain_gracefully = true;
                                break;
                            }
                            () = &mut notified => {}
                        }
                    } else {
                        tokio::select! {
                            res = &mut conn => {
                                if let Err(err) = res {
                                    debug!(error = %err, "export server connection closed");
                                }
                                break;
                            }
                            _ = conn_shutdown.changed() => {
                                drain_gracefully = true;
                                break;
                            }
                            () = &mut notified => {}
                            () = tokio::time::sleep(idle_timeout) => {
                                debug!("gracefully draining idle export server connection");
                                drain_gracefully = true;
                                break;
                            }
                        }
                    }
                }
                if drain_gracefully {
                    conn.as_mut().graceful_shutdown();
                    match tokio::time::timeout(request_timeout, &mut conn).await {
                        Ok(Err(err)) => {
                            debug!(error = %err, "export server connection drain error");
                        }
                        Err(_) => debug!("export server graceful connection drain timed out"),
                        Ok(Ok(())) => {}
                    }
                }
            });
        }
        let _ = shutdown_tx.send(true);
        drop(close_rx);
        let _ = tokio::time::timeout(request_timeout, close_tx.closed()).await;
        Ok(())
    }
}

/// Tracks active TCP connections per peer IP so a single source address cannot exhaust the
/// global connection limit.
#[derive(Debug, Default)]
pub struct IpConnectionLimiter {
    /// Active connection counts keyed by peer IP.
    pub counts: Mutex<HashMap<IpAddr, usize>>,
}

impl IpConnectionLimiter {
    /// Tries to reserve one slot for `ip` up to `limit`, returning a [`ConnectionGuard`] that
    /// decrements the count on drop.
    pub fn try_acquire(self: &Arc<Self>, ip: IpAddr, limit: usize) -> Option<ConnectionGuard> {
        let mut counts = self.counts.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = counts.entry(ip).or_insert(0);
        if *entry >= limit {
            return None;
        }
        *entry += 1;
        Some(ConnectionGuard { limiter: Arc::clone(self), ip })
    }
}

/// Drop guard releasing one per-IP connection slot acquired from [`IpConnectionLimiter`].
#[derive(Debug)]
pub struct ConnectionGuard {
    limiter: Arc<IpConnectionLimiter>,
    ip: IpAddr,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        let mut counts = self.limiter.counts.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = counts.get_mut(&self.ip) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(&self.ip);
            }
        }
    }
}

/// Per-connection liveness tracker enforcing a first-authenticated-request deadline and an
/// authenticated idle timeout across both HTTP/1 and HTTP/2 connections.
#[derive(Debug, Default)]
pub struct ConnectionActivity {
    /// Active requests or streamed responses currently in flight on this connection.
    pub in_flight: AtomicUsize,
    /// Whether this connection has presented at least one authorized request.
    pub authenticated: AtomicBool,
    /// Signaled on every transition of [`Self::in_flight`] or [`Self::authenticated`].
    pub changed: Notify,
}

impl ConnectionActivity {
    /// Marks a request or streamed body starting on this connection and returns an
    /// [`InFlightGuard`] that clears it.
    pub fn start_request(self: &Arc<Self>, authorized: bool) -> InFlightGuard {
        if authorized {
            self.authenticated.store(true, Ordering::Release);
        }
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        self.changed.notify_one();
        InFlightGuard { activity: Arc::clone(self) }
    }
}

/// Drop guard decrementing [`ConnectionActivity::in_flight`] when a request or stream finishes.
#[derive(Debug)]
pub struct InFlightGuard {
    activity: Arc<ConnectionActivity>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.activity.in_flight.fetch_sub(1, Ordering::AcqRel);
        self.activity.changed.notify_one();
    }
}

/// Request arrival timestamp attached by [`ExportServerState::guard_middleware`] so
/// [`ExportServer`] derives multi-block assembly budgets from total request elapsed time rather
/// than post-permit-wait time.
#[derive(Debug, Clone, Copy)]
pub struct ExportRequestStart(pub Instant);

/// Drop guard signaling a running blocking export loop to stop when its HTTP request times out or
/// is cancelled by client disconnect.
#[derive(Debug)]
pub struct ExportCancelGuard {
    /// Shared cancellation flag polled between block reads.
    pub cancelled: Arc<AtomicBool>,
}

impl Drop for ExportCancelGuard {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

/// Shared state backing an [`ExportServer`] router.
pub struct ExportServerState<B: BlockSource> {
    /// Node block source serving finalized canonical blocks and changesets.
    pub source: Arc<B>,
    /// Chain ID advertised on [`ROUTE_EXPORT_STATUS`].
    pub chain_id: u64,
    /// Genesis block hash advertised on [`ROUTE_EXPORT_STATUS`].
    pub genesis_hash: B256,
    /// Server bounds, timeouts, and optional Bearer token.
    pub config: ExportServerConfig,
    /// Concurrency limiter shared across all protected export endpoints.
    pub concurrency: Arc<Semaphore>,
    /// Global in-flight response byte budget (in `KiB` permits) bounding concurrent
    /// `/v1/export/blocks` allocations and pending TCP flush buffers.
    pub in_flight_bytes: Arc<Semaphore>,
}

impl<B: BlockSource> fmt::Debug for ExportServerState<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExportServerState")
            .field("chain_id", &self.chain_id)
            .field("genesis_hash", &self.genesis_hash)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl<B: BlockSource> ExportServerState<B> {
    /// Pre-body middleware enforcing Bearer auth, concurrency limiting, and per-request timeout
    /// before reading any request body bytes.
    pub async fn guard_middleware(
        State(state): State<Arc<Self>>,
        mut request: Request,
        next: Next,
    ) -> Response {
        if !ExportServerConfig::authorize_headers(
            state.config.auth_token.as_deref(),
            request.headers(),
        ) {
            return ExportServerConfig::error_response(WireError::Unauthorized);
        }
        let started = Instant::now();
        request.extensions_mut().insert(ExportRequestStart(started));
        let timeout = state.config.request_timeout;
        match tokio::time::timeout(timeout, async {
            let _permit = state.concurrency.acquire().await.map_err(|_| WireError::Store {
                reason: "export server shutting down".to_string(),
            })?;
            Ok::<Response, WireError>(next.run(request).await)
        })
        .await
        {
            Ok(Ok(response)) => response,
            Ok(Err(err)) => ExportServerConfig::error_response(err),
            Err(_) => ExportServerConfig::error_response(WireError::Store {
                reason: format!("export server request timeout of {timeout:?} exceeded"),
            }),
        }
    }

    /// Maps a [`BlockSource`] error into its corresponding [`WireError`].
    pub fn map_source_error(err: ArchiveError) -> WireError {
        match err {
            ArchiveError::LocalDataPruned { block, earliest, .. } => {
                WireError::Pruned { block, earliest }
            }
            ArchiveError::NotFinalized { last_block, finalized, .. } => {
                WireError::NotArchived { block: last_block, highest: finalized }
            }
            other => WireError::from_archive(other),
        }
    }

    /// Runs `op`, enforces [`ExportServerConfig::max_response_bytes`], and formats the binary
    /// HTTP response.
    pub async fn respond<F, Fut>(&self, op: F) -> Response
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Bytes, WireError>>,
    {
        match op().await {
            Ok(body) if body.len() > self.config.max_response_bytes => {
                ExportServerConfig::error_response(WireError::LimitExceeded {
                    reason: format!(
                        "export response size {} exceeds {}-byte limit",
                        body.len(),
                        self.config.max_response_bytes
                    ),
                })
            }
            Ok(body) => ExportServerConfig::ok_response(body),
            Err(err) => ExportServerConfig::error_response(err),
        }
    }
}

/// Read-only HTTP/2 export server generic over any [`BlockSource`].
#[derive(Debug, Clone)]
pub struct ExportServer<B: BlockSource> {
    /// Shared server state.
    pub state: Arc<ExportServerState<B>>,
}

impl<B: BlockSource> ExportServer<B> {
    /// Creates an export server backed by `source` for `(chain_id, genesis_hash)`.
    pub fn new(
        source: Arc<B>,
        chain_id: u64,
        genesis_hash: B256,
        config: ExportServerConfig,
    ) -> Self {
        let concurrency = Arc::new(Semaphore::new(config.max_concurrent_requests.max(1)));
        let budget_kib = config
            .max_in_flight_response_bytes
            .max(config.max_response_bytes)
            .div_ceil(1024)
            .clamp(1, u32::MAX as usize);
        let in_flight_bytes = Arc::new(Semaphore::new(budget_kib));
        Self {
            state: Arc::new(ExportServerState {
                source,
                chain_id,
                genesis_hash,
                config,
                concurrency,
                in_flight_bytes,
            }),
        }
    }

    /// Builds the [`Router`] serving [`ROUTE_HEALTH`] and the protected `/v1/export/*` routes.
    pub fn router(self) -> Router {
        let max_request_bytes = self.state.config.max_request_bytes;
        let protected = Router::new()
            .route(ROUTE_EXPORT_STATUS, get(Self::status_handler))
            .route(ROUTE_EXPORT_HEADER, post(Self::header_handler))
            .route(ROUTE_EXPORT_BLOCKS, post(Self::blocks_handler))
            .layer(DefaultBodyLimit::max(max_request_bytes))
            .layer(from_fn_with_state(
                Arc::clone(&self.state),
                ExportServerState::<B>::guard_middleware,
            ))
            .with_state(self.state);
        Router::new()
            .route(ROUTE_HEALTH, get(Self::health))
            .layer(DefaultBodyLimit::max(0))
            .merge(protected)
    }

    /// Serves HTTP/2 (`h2c`) and HTTP/1.1 export requests on `listener` until `shutdown` resolves.
    pub async fn serve(
        self,
        listener: TcpListener,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> io::Result<()> {
        let transport = self.state.config.clone();
        let router = self.router();
        transport.serve_router(router, listener, shutdown).await
    }

    async fn health() -> impl IntoResponse {
        (StatusCode::OK, "ok")
    }

    async fn status_handler(State(state): State<Arc<ExportServerState<B>>>) -> Response {
        state
            .respond(|| async {
                let source = Arc::clone(&state.source);
                let chain_id = state.chain_id;
                let genesis_hash = state.genesis_hash;
                let status = tokio::task::spawn_blocking(move || -> Result<_, ArchiveError> {
                    let finalized = match source.finalized_block_number()? {
                        Some(number) => {
                            let header =
                                source.header(number)?.ok_or_else(|| ArchiveError::Local {
                                    reason: format!("finalized header {number} is missing"),
                                })?;
                            Some(BlockNumHash::new(number, header.hash_slow()))
                        }
                        None => None,
                    };
                    let availability = source.availability()?;
                    Ok(ExportStatusResponse { chain_id, genesis_hash, finalized, availability })
                })
                .await
                .map_err(|err| WireError::Store {
                    reason: format!("export status task failed: {err}"),
                })?
                .map_err(ExportServerState::<B>::map_source_error)?;
                Ok(status.encode())
            })
            .await
    }

    async fn header_handler(
        State(state): State<Arc<ExportServerState<B>>>,
        body: Bytes,
    ) -> Response {
        state
            .respond(|| async {
                let req = BlockRequest::decode(&body)
                    .map_err(|err| WireError::InvalidConfig { reason: err.to_string() })?;
                let source = Arc::clone(&state.source);
                let raw_header =
                    tokio::task::spawn_blocking(move || -> Result<Bytes, ArchiveError> {
                        let finalized = source.finalized_block_number()?;
                        if finalized.is_none_or(|f| req.number > f) {
                            return Err(ArchiveError::NotArchived {
                                block: req.number,
                                highest: finalized,
                            });
                        }
                        let avail = source.availability()?;
                        if avail.headers > req.number {
                            return Err(ArchiveError::LocalDataPruned {
                                table: "headers",
                                block: req.number,
                                earliest: avail.headers,
                            });
                        }
                        let header =
                            source.header(req.number)?.ok_or_else(|| ArchiveError::Local {
                                reason: format!("header for block {} is missing", req.number),
                            })?;
                        Ok(Bytes::from(BlockCodec::encode_header(&header)))
                    })
                    .await
                    .map_err(|err| WireError::Store {
                        reason: format!("export header task failed: {err}"),
                    })?
                    .map_err(ExportServerState::<B>::map_source_error)?;
                Ok(ExportHeaderResponse { header: raw_header }.encode())
            })
            .await
    }

    async fn blocks_handler(
        State(state): State<Arc<ExportServerState<B>>>,
        started: Option<Extension<ExportRequestStart>>,
        activity: Option<Extension<Arc<ConnectionActivity>>>,
        body: Bytes,
    ) -> Response {
        let request_start = started.map_or_else(Instant::now, |Extension(s)| s.0);
        let req = match BlockRangeRequest::decode(&body) {
            Ok(req) => req,
            Err(err) => {
                return ExportServerConfig::error_response(WireError::InvalidConfig {
                    reason: err.to_string(),
                });
            }
        };
        if req.from > req.to {
            return ExportServerConfig::error_response(WireError::LimitExceeded {
                reason: "from is above to".to_string(),
            });
        }
        let max_blocks =
            state.config.max_blocks_per_request.clamp(1, MAX_EXPORT_BLOCKS_PER_REQUEST);
        let span = req.to.saturating_sub(req.from).saturating_add(1);
        if span > max_blocks {
            return ExportServerConfig::error_response(WireError::LimitExceeded {
                reason: format!("{span} blocks requested, limit {max_blocks}"),
            });
        }
        let max_response_bytes = state.config.max_response_bytes;
        let reserve_kib =
            u32::try_from(max_response_bytes.div_ceil(1024).max(1)).unwrap_or(u32::MAX);
        let total_budget = state
            .config
            .request_timeout
            .saturating_mul(9)
            .checked_div(10)
            .unwrap_or(Duration::ZERO)
            .max(Duration::from_millis(1));
        let budget_deadline = request_start + total_budget;
        let permit_wait_remaining = budget_deadline.saturating_duration_since(Instant::now());
        if permit_wait_remaining.is_zero() {
            return ExportServerConfig::error_response(WireError::Store {
                reason: "export server busy: request budget exhausted while waiting for capacity"
                    .to_string(),
            });
        }
        let bytes_permit = match tokio::time::timeout(
            permit_wait_remaining,
            Arc::clone(&state.in_flight_bytes).acquire_many_owned(reserve_kib),
        )
        .await
        {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) => {
                return ExportServerConfig::error_response(WireError::Store {
                    reason: "export server shutting down".to_string(),
                });
            }
            Err(_) => {
                return ExportServerConfig::error_response(WireError::Store {
                    reason: "export server busy: in-flight response byte budget exhausted"
                        .to_string(),
                });
            }
        };
        let assembly_start = Instant::now();
        let wait_elapsed = assembly_start.saturating_duration_since(request_start);
        let remaining = budget_deadline.saturating_duration_since(assembly_start);
        if remaining.is_zero() {
            return ExportServerConfig::error_response(WireError::Store {
                reason: "export server busy: request budget exhausted while waiting for capacity"
                    .to_string(),
            });
        }
        // Only classify a multi-block assembly timeout as `LimitExceeded` (which triggers writer
        // bisection) when the request spent the majority of its budget assembling blocks rather
        // than waiting for concurrency or byte-budget permits; otherwise return a retryable 503
        // busy error so the writer fails over without multiplying load on a saturated server.
        let capacity_contended = wait_elapsed >= remaining;
        let source = Arc::clone(&state.source);
        let cancelled = Arc::new(AtomicBool::new(false));
        let _cancel_guard = ExportCancelGuard { cancelled: Arc::clone(&cancelled) };
        let range_deadline = (req.from < req.to && !capacity_contended).then_some(budget_deadline);
        let load_task = tokio::task::spawn_blocking(move || {
            Self::load_finalized_range(
                source.as_ref(),
                req.from,
                req.to,
                max_response_bytes,
                range_deadline,
                &cancelled,
            )
        });
        let joined = if req.from < req.to {
            match tokio::time::timeout(remaining, load_task).await {
                Ok(joined) => joined,
                Err(_) if capacity_contended => {
                    return ExportServerConfig::error_response(WireError::Store {
                        reason:
                            "export server busy: capacity wait left insufficient assembly budget"
                                .to_string(),
                    });
                }
                Err(_) => {
                    return ExportServerConfig::error_response(WireError::LimitExceeded {
                        reason: format!(
                            "export range {}..={} exceeded assembly budget",
                            req.from, req.to
                        ),
                    });
                }
            }
        } else {
            load_task.await
        };
        let payload = match joined {
            Ok(Ok(payload)) => payload,
            Ok(Err(err)) => {
                return ExportServerConfig::error_response(
                    ExportServerState::<B>::map_source_error(err),
                );
            }
            Err(err) => {
                return ExportServerConfig::error_response(WireError::Store {
                    reason: format!("export blocks task failed: {err}"),
                });
            }
        };
        if payload.len() > max_response_bytes {
            return ExportServerConfig::error_response(WireError::LimitExceeded {
                reason: format!(
                    "export response size {} exceeds {max_response_bytes}-byte limit",
                    payload.len()
                ),
            });
        }
        // Release surplus permits above the shrunk backing allocation capacity immediately, and
        // hold the remaining permit plus a connection in-flight guard across bounded 64 KiB chunk
        // delivery. Each chunk is copied into its own 64 KiB `Bytes` so dropping `payload` on
        // stall timeout immediately frees the full allocation rather than keeping it pinned by a
        // slice in the channel or h2's send queue. Per-chunk stall timeout (`request_timeout`)
        // and whole-stream ceiling (`2 * max(idle_timeout, request_timeout)`) free the byte budget
        // even if a peer stops reading with a zero HTTP/2 window, while keeping honest slow
        // transfers in-flight so `idle_timeout` does not cut them off.
        let mut bytes_permit = bytes_permit;
        let held_bytes = payload.capacity().max(payload.len());
        let used_kib = held_bytes.div_ceil(1024).max(1).min(reserve_kib as usize);
        let stream_permit = if let Some(held) = bytes_permit.split(used_kib) {
            drop(bytes_permit);
            held
        } else {
            bytes_permit
        };
        let payload_len = payload.len();
        let stream_in_flight = activity.map(|Extension(act)| act.start_request(false));
        let chunk_timeout = state.config.request_timeout.max(Duration::from_millis(1));
        let stream_timeout = state
            .config
            .idle_timeout
            .saturating_mul(2)
            .max(state.config.request_timeout.saturating_mul(2))
            .max(Duration::from_millis(1));
        let timed_out = Arc::new(AtomicBool::new(false));
        let feeder_timed_out = Arc::clone(&timed_out);
        let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(1);
        tokio::spawn(async move {
            let _permit = stream_permit;
            let _in_flight = stream_in_flight;
            let total_deadline = tokio::time::Instant::now() + stream_timeout;
            let mut offset = 0usize;
            while offset < payload.len() {
                let end = offset.saturating_add(EXPORT_STREAM_CHUNK_BYTES).min(payload.len());
                let chunk = Bytes::copy_from_slice(&payload[offset..end]);
                offset = end;
                let step_deadline =
                    (tokio::time::Instant::now() + chunk_timeout).min(total_deadline);
                match tokio::time::timeout_at(step_deadline, tx.send(chunk)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => return,
                    Err(_) => {
                        feeder_timed_out.store(true, Ordering::Release);
                        return;
                    }
                }
            }
            drop(payload);
            // Wait for the transport to pull the final buffered chunk before releasing the
            // byte-budget permit and in-flight guard.
            let final_deadline = (tokio::time::Instant::now() + chunk_timeout).min(total_deadline);
            if tokio::time::timeout_at(final_deadline, tx.reserve()).await.is_err() {
                feeder_timed_out.store(true, Ordering::Release);
            }
        });
        let body = Body::from_stream(futures::stream::unfold(
            (rx, timed_out, false),
            |(mut rx, timed_out, done)| async move {
                if done {
                    return None;
                }
                if timed_out.load(Ordering::Acquire) {
                    return Some((
                        Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "export response stream timed out waiting for client",
                        )),
                        (rx, timed_out, true),
                    ));
                }
                match rx.recv().await {
                    Some(_) | None if timed_out.load(Ordering::Acquire) => Some((
                        Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "export response stream timed out waiting for client",
                        )),
                        (rx, timed_out, true),
                    )),
                    Some(chunk) => Some((Ok(chunk), (rx, timed_out, false))),
                    None => None,
                }
            },
        ));
        let mut response = Response::new(body);
        *response.status_mut() = StatusCode::OK;
        response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(CONTENT_TYPE_BINARY));
        response.headers_mut().insert(CONTENT_LENGTH, HeaderValue::from(payload_len));
        response
    }

    /// Reads and encodes finalized blocks `from..=to` directly into a single wire buffer,
    /// enforcing finality, before/after availability checks, sender signature recovery fallback,
    /// cancellation, optional multi-block assembly deadline, and incremental response byte bounds
    /// without double-buffering. Caps buffer growth at `max_response_bytes` and shrinks the
    /// returned buffer to fit so resident capacity matches the held in-flight byte permit.
    pub fn load_finalized_range(
        source: &B,
        from: u64,
        to: u64,
        max_response_bytes: usize,
        deadline: Option<Instant>,
        cancelled: &AtomicBool,
    ) -> Result<Vec<u8>, ArchiveError> {
        let finalized_opt = source.finalized_block_number()?;
        let Some(finalized_num) = finalized_opt.filter(|&f| f >= to) else {
            return Err(ArchiveError::NotArchived { block: to, highest: finalized_opt });
        };
        let finalized_header = source.header(finalized_num)?.ok_or_else(|| {
            ArchiveError::Local { reason: format!("finalized header {finalized_num} is missing") }
        })?;
        let finalized = BlockNumHash::new(finalized_num, finalized_header.hash_slow());

        let span = to.saturating_sub(from).saturating_add(1) as usize;
        if ExportBlocksResponse::HEADER_OVERHEAD > max_response_bytes {
            return Err(ArchiveError::LimitExceeded {
                reason: format!(
                    "export range {from}..={to} exceeds {max_response_bytes}-byte limit"
                ),
            });
        }
        let mut writer = ExportBlocksResponse::begin_writer(
            finalized,
            span,
            ExportBlocksResponse::HEADER_OVERHEAD,
        );
        let mut total_bytes = ExportBlocksResponse::HEADER_OVERHEAD;
        SegmentLoader::for_each_block(source, from, to, |block| {
            if cancelled.load(Ordering::Relaxed) {
                return Err(ArchiveError::store("export", "request cancelled"));
            }
            let number = block.number();
            if from < to && deadline.is_some_and(|d| Instant::now() >= d) {
                return Err(ArchiveError::LimitExceeded {
                    reason: format!(
                        "export range {from}..={to} exceeded assembly budget at block {number}"
                    ),
                });
            }
            let raw = RawExportBlock::encode_block(&block)?;
            total_bytes = total_bytes.saturating_add(raw.encoded_len());
            if total_bytes > max_response_bytes {
                return Err(ArchiveError::LimitExceeded {
                    reason: format!(
                        "export range {from}..={to} exceeds {max_response_bytes}-byte limit at block {number}"
                    ),
                });
            }
            if writer.buf.capacity() < total_bytes
                && writer.buf.capacity().saturating_mul(2) > max_response_bytes
            {
                writer.buf.reserve_exact(max_response_bytes.saturating_sub(writer.buf.len()));
            }
            raw.write(&mut writer);
            Ok(())
        })?;
        writer.buf.shrink_to_fit();
        Ok(writer.buf)
    }
}

#[cfg(test)]
mod tests {
    use alloy_consensus::Header;
    use alloy_primitives::Address;
    use axum::{
        body::to_bytes,
        http::{HeaderMap, Method, header::AUTHORIZATION},
    };
    use base_archive::{AccountChange, BlockBody, LocalAvailability, StorageChange};
    use base_common_consensus::BaseReceipt;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
        sync::oneshot,
    };
    use tower::ServiceExt;

    use super::*;
    use crate::{
        BearerToken, EXPORT_TOKEN_ENV,
        test_utils::{ChainFixture, FixtureNode},
    };

    struct SlowBodyNode {
        inner: Arc<FixtureNode>,
        per_block_delay: Duration,
    }

    impl BlockSource for SlowBodyNode {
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

    #[test]
    fn export_server_bearer_auth_and_redacted_debug() {
        let mut cfg = ExportServerConfig::default();
        assert!(ExportServerConfig::authorize_headers(
            cfg.auth_token.as_deref(),
            &HeaderMap::new()
        ));

        cfg.auth_token = Some("export-secret-token".to_string());
        let debug = format!("{cfg:?}");
        assert!(!debug.contains("export-secret-token"), "token redacted in Debug");
        assert!(debug.contains("<redacted>"));

        assert!(!cfg.authorize(&HeaderMap::new()));
        assert!(!ExportServerConfig::authorize_headers(
            cfg.auth_token.as_deref(),
            &HeaderMap::new()
        ));
        let mut bad = HeaderMap::new();
        bad.insert(AUTHORIZATION, "Bearer wrong".parse().unwrap());
        assert!(!cfg.authorize(&bad));
        assert!(!ExportServerConfig::authorize_headers(cfg.auth_token.as_deref(), &bad));
        let mut good = HeaderMap::new();
        good.insert(AUTHORIZATION, "Bearer export-secret-token".parse().unwrap());
        assert!(cfg.authorize(&good));
        assert!(ExportServerConfig::authorize_headers(cfg.auth_token.as_deref(), &good));

        cfg.auth_token = Some(String::new());
        let mut empty = HeaderMap::new();
        empty.insert(AUTHORIZATION, "Bearer ".parse().unwrap());
        assert!(
            !ExportServerConfig::authorize_headers(cfg.auth_token.as_deref(), &empty),
            "empty configured token fails closed"
        );
        assert!(BearerToken::parse_env(EXPORT_TOKEN_ENV, Some(String::new())).is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn export_server_enforces_finality_pruning_bounds_and_pre_body_auth() {
        let fixture = Arc::new(ChainFixture::standard());
        let node = Arc::new(FixtureNode::new(Arc::clone(&fixture)));
        *node.finalized.lock().unwrap() = Some(10);

        // Unfinalized range rejected cleanly.
        let cancel = AtomicBool::new(false);
        assert!(matches!(
            ExportServer::load_finalized_range(
                node.as_ref(),
                0,
                11,
                64 * 1024 * 1024,
                None,
                &cancel
            ),
            Err(ArchiveError::NotArchived { block: 11, highest: Some(10) })
        ));

        // Pruned block rejected with LocalDataPruned.
        node.availability.lock().unwrap().storage_changes = 5;
        assert!(matches!(
            ExportServer::load_finalized_range(
                node.as_ref(),
                4,
                8,
                64 * 1024 * 1024,
                None,
                &cancel
            ),
            Err(ArchiveError::LocalDataPruned {
                table: "storage changesets",
                block: 4,
                earliest: 5
            })
        ));
        node.availability.lock().unwrap().storage_changes = 0;

        // Tight max_response_bytes fails with LimitExceeded before encoding all blocks.
        assert!(matches!(
            ExportServer::load_finalized_range(node.as_ref(), 0, 10, 128, None, &cancel),
            Err(ArchiveError::LimitExceeded { .. })
        ));

        // Expired multi-block assembly deadline returns typed LimitExceeded so the writer bisects.
        assert!(matches!(
            ExportServer::load_finalized_range(
                node.as_ref(),
                0,
                10,
                64 * 1024 * 1024,
                Some(Instant::now()),
                &cancel,
            ),
            Err(ArchiveError::LimitExceeded { .. })
        ));

        // Sender table pruned -> recovers senders cleanly from signatures and shrinks the wire
        // buffer to fit so resident capacity matches held in-flight byte permits.
        node.availability.lock().unwrap().senders = 100;
        let encoded = ExportServer::load_finalized_range(
            node.as_ref(),
            4,
            6,
            64 * 1024 * 1024,
            None,
            &cancel,
        )
        .expect("finalized range succeeds with sender recovery");
        assert_eq!(
            encoded.capacity(),
            encoded.len(),
            "encoded export buffer must shrink to fit before streaming"
        );
        let tight_limit = encoded.len().saturating_add(16);
        let tight =
            ExportServer::load_finalized_range(node.as_ref(), 4, 6, tight_limit, None, &cancel)
                .expect("finalized range succeeds right under max_response_bytes");
        assert!(
            tight.capacity() <= tight_limit,
            "buffer capacity {} must not exceed max_response_bytes {tight_limit}",
            tight.capacity()
        );
        let resp = ExportBlocksResponse::decode(&encoded).expect("decode streamed wire response");
        assert_eq!(resp.finalized, BlockNumHash::new(10, fixture.blocks[10].hash()));
        assert_eq!(resp.blocks.len(), 3);
        assert_eq!(resp.blocks[1].decode_block().unwrap().senders, fixture.blocks[5].senders);

        // Pre-body auth rejects stalled unauthenticated body immediately with 401.
        let server = ExportServer::new(
            Arc::clone(&node),
            fixture.chain_spec.chain.id(),
            fixture.blocks[0].hash(),
            ExportServerConfig {
                request_timeout: Duration::from_millis(200),
                auth_token: Some("export-top-secret".to_string()),
                ..ExportServerConfig::default()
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

        let start = Instant::now();
        let mut stream = TcpStream::connect(addr).await.expect("connect");
        stream
            .write_all(
                b"POST /v1/export/blocks HTTP/1.1\r\nHost: localhost\r\nContent-Length: 100000\r\n\r\n",
            )
            .await
            .expect("write");
        let mut buf = [0u8; 256];
        let n = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buf))
            .await
            .expect("401 arrives promptly")
            .expect("read");
        assert!(
            String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 401 "),
            "unauthenticated export request must fail immediately with 401"
        );
        assert!(start.elapsed() < Duration::from_millis(150));

        let _ = stop_tx.send(());
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;

        // Global in-flight byte budget blocks a second concurrent /v1/export/blocks request while
        // the budget is exhausted and returns 503 on timeout instead of unbounded allocation.
        let budgeted = ExportServer::new(
            node,
            fixture.chain_spec.chain.id(),
            fixture.blocks[0].hash(),
            ExportServerConfig {
                request_timeout: Duration::from_millis(120),
                max_response_bytes: 64 * 1024,
                max_in_flight_response_bytes: 64 * 1024,
                ..ExportServerConfig::default()
            },
        );
        let held_budget = Arc::clone(&budgeted.state.in_flight_bytes)
            .acquire_many_owned(64)
            .await
            .expect("acquire full response byte budget");
        let budgeted_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let budgeted_addr = budgeted_listener.local_addr().expect("addr");
        let (stop_tx2, stop_rx2) = oneshot::channel::<()>();
        let task2 = tokio::spawn(async move {
            let _ = budgeted
                .serve(budgeted_listener, async {
                    let _ = stop_rx2.await;
                })
                .await;
        });

        let req_body = BlockRangeRequest { from: 4, to: 4 }.encode();
        let mut req_stream = TcpStream::connect(budgeted_addr).await.expect("connect");
        let req_header = format!(
            "POST /v1/export/blocks HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
            req_body.len()
        );
        req_stream.write_all(req_header.as_bytes()).await.expect("write header");
        req_stream.write_all(&req_body).await.expect("write body");
        let mut resp_buf = [0u8; 256];
        let resp_n = tokio::time::timeout(Duration::from_secs(2), req_stream.read(&mut resp_buf))
            .await
            .expect("503 arrives when byte budget stays exhausted")
            .expect("read");
        let status_line =
            String::from_utf8_lossy(&resp_buf[..resp_n]).lines().next().unwrap_or("").to_string();
        assert!(
            status_line.starts_with("HTTP/1.1 503 "),
            "exhausted in-flight byte budget must time out with 503, got {status_line}"
        );

        // Once the held byte budget is released, the identical request succeeds with 200 OK.
        drop(held_budget);
        let mut ok_stream = TcpStream::connect(budgeted_addr).await.expect("connect");
        ok_stream.write_all(req_header.as_bytes()).await.expect("write header");
        ok_stream.write_all(&req_body).await.expect("write body");
        let ok_n = tokio::time::timeout(Duration::from_secs(2), ok_stream.read(&mut resp_buf))
            .await
            .expect("200 arrives after byte budget release")
            .expect("read");
        let ok_line =
            String::from_utf8_lossy(&resp_buf[..ok_n]).lines().next().unwrap_or("").to_string();
        assert!(
            ok_line.starts_with("HTTP/1.1 200 "),
            "released in-flight byte budget must serve 200 OK, got {ok_line}"
        );

        let _ = stop_tx2.send(());
        let _ = tokio::time::timeout(Duration::from_secs(2), task2).await;

        // Multi-block assembly budget counts concurrency-permit wait time from request arrival so
        // waiting for a permit returns typed 400 LimitExceeded before guard_middleware fires 503.
        let slow_node = Arc::new(SlowBodyNode {
            inner: Arc::new(FixtureNode::new(Arc::clone(&fixture))),
            per_block_delay: Duration::from_millis(250),
        });
        let queued = ExportServer::new(
            slow_node,
            fixture.chain_spec.chain.id(),
            fixture.blocks[0].hash(),
            ExportServerConfig {
                max_concurrent_requests: 1,
                request_timeout: Duration::from_millis(1_000),
                ..ExportServerConfig::default()
            },
        );
        let held_conc = Arc::clone(&queued.state.concurrency)
            .acquire_owned()
            .await
            .expect("acquire sole concurrency permit");
        let queued_in_flight = Arc::clone(&queued.state.in_flight_bytes);
        let queued_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let queued_addr = queued_listener.local_addr().expect("addr");
        let (stop_tx3, stop_rx3) = oneshot::channel::<()>();
        let task3 = tokio::spawn(async move {
            let _ = queued
                .serve(queued_listener, async {
                    let _ = stop_rx3.await;
                })
                .await;
        });

        let multi_body = BlockRangeRequest { from: 0, to: 4 }.encode();
        let mut queued_stream = TcpStream::connect(queued_addr).await.expect("connect");
        let queued_header = format!(
            "POST /v1/export/blocks HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            multi_body.len()
        );
        queued_stream.write_all(queued_header.as_bytes()).await.expect("write header");
        queued_stream.write_all(&multi_body).await.expect("write body");
        // Hold the sole permit for 200ms of the 1000ms timeout (90% assembly budget = 900ms from
        // arrival). Without counting wait time, the post-permit 900ms budget would expire at
        // 1100ms, losing to guard_middleware's 1000ms 503 timeout.
        tokio::time::sleep(Duration::from_millis(200)).await;
        drop(held_conc);
        let mut q_buf = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), queued_stream.read_to_end(&mut q_buf))
            .await
            .expect("LimitExceeded arrives before guard_middleware 503 timeout")
            .expect("read");
        let split = q_buf
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP response header/body separator");
        let q_line =
            String::from_utf8_lossy(&q_buf[..split]).lines().next().unwrap_or("").to_string();
        assert!(
            q_line.starts_with("HTTP/1.1 400 "),
            "multi-block request whose permit wait + read exceeded 90% budget must return 400 LimitExceeded, got {q_line}"
        );
        let wire_err =
            WireError::decode(&q_buf[split + 4..]).expect("decode LimitExceeded wire error");
        assert!(
            matches!(wire_err, WireError::LimitExceeded { .. }),
            "expected WireError::LimitExceeded, got {wire_err:?}"
        );

        // When waiting for capacity consumes the budget (byte-budget exhaustion or majority-wait
        // contention), the server returns retryable 503 Store instead of 400 LimitExceeded so the
        // writer fails over without bisecting into hundreds of sub-requests.
        let held_bytes_full = Arc::clone(&queued_in_flight)
            .acquire_many_owned(queued_in_flight.available_permits() as u32)
            .await
            .expect("exhaust in-flight byte budget");
        let mut busy_stream = TcpStream::connect(queued_addr).await.expect("connect");
        busy_stream.write_all(queued_header.as_bytes()).await.expect("write header");
        busy_stream.write_all(&multi_body).await.expect("write body");
        let mut busy_buf = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), busy_stream.read_to_end(&mut busy_buf))
            .await
            .expect("byte-budget exhaustion returns 503 before client timeout")
            .expect("read");
        drop(held_bytes_full);
        let busy_split = busy_buf
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP response header/body separator");
        let busy_line = String::from_utf8_lossy(&busy_buf[..busy_split])
            .lines()
            .next()
            .unwrap_or("")
            .to_string();
        assert!(
            busy_line.starts_with("HTTP/1.1 503 "),
            "byte-budget contention must return 503 Store (not 400 LimitExceeded), got {busy_line}"
        );
        let busy_err =
            WireError::decode(&busy_buf[busy_split + 4..]).expect("decode busy wire error");
        assert!(
            matches!(busy_err, WireError::Store { .. }),
            "expected retryable WireError::Store on byte-budget contention, got {busy_err:?}"
        );

        // Majority-wait contention (600ms of 900ms budget spent waiting for bytes) also returns
        // retryable 503 Store rather than triggering bisection when the remaining 300ms expires.
        let held_bytes_partial = Arc::clone(&queued_in_flight)
            .acquire_many_owned(queued_in_flight.available_permits() as u32)
            .await
            .expect("exhaust in-flight byte budget");
        let mut contended_stream = TcpStream::connect(queued_addr).await.expect("connect");
        contended_stream.write_all(queued_header.as_bytes()).await.expect("write header");
        contended_stream.write_all(&multi_body).await.expect("write body");
        tokio::time::sleep(Duration::from_millis(600)).await;
        drop(held_bytes_partial);
        let mut contended_buf = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(3),
            contended_stream.read_to_end(&mut contended_buf),
        )
        .await
        .expect("majority-wait contention returns 503")
        .expect("read");
        let contended_split = contended_buf
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP response header/body separator");
        let contended_line = String::from_utf8_lossy(&contended_buf[..contended_split])
            .lines()
            .next()
            .unwrap_or("")
            .to_string();
        assert!(
            contended_line.starts_with("HTTP/1.1 503 "),
            "majority-wait contention must return 503 Store, got {contended_line}"
        );
        let contended_err = WireError::decode(&contended_buf[contended_split + 4..])
            .expect("decode contended wire error");
        assert!(
            matches!(contended_err, WireError::Store { .. }),
            "expected retryable WireError::Store on majority-wait contention, got {contended_err:?}"
        );

        let _ = stop_tx3.send(());
        let _ = tokio::time::timeout(Duration::from_secs(2), task3).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn export_stream_tracks_in_flight_and_releases_permits_on_slow_reader_timeout() {
        let fixture = Arc::new(ChainFixture::standard());
        let server = ExportServer::new(
            Arc::new(FixtureNode::new(Arc::clone(&fixture))),
            fixture.chain_spec.chain.id(),
            fixture.blocks[0].hash(),
            ExportServerConfig {
                request_timeout: Duration::from_millis(120),
                idle_timeout: Duration::from_millis(200),
                max_response_bytes: 64 * 1024,
                max_in_flight_response_bytes: 64 * 1024,
                ..ExportServerConfig::default()
            },
        );
        let in_flight_bytes = Arc::clone(&server.state.in_flight_bytes);
        let full_permits = in_flight_bytes.available_permits();
        let router = server.router();
        let activity = Arc::new(ConnectionActivity::default());

        // 1. A stalled client that never polls the streamed response holds both the byte permit
        //    and connection in-flight guard immediately, then automatically releases both once the
        //    per-chunk stall timeout expires, and any late read fails with an error.
        let mut req = Request::builder()
            .method(Method::POST)
            .uri(ROUTE_EXPORT_BLOCKS)
            .body(Body::from(BlockRangeRequest { from: 0, to: 4 }.encode()))
            .expect("build request");
        req.extensions_mut().insert(Arc::clone(&activity));
        let stalled_resp = router.clone().oneshot(req).await.expect("oneshot");
        assert_eq!(stalled_resp.status(), StatusCode::OK);
        assert!(
            in_flight_bytes.available_permits() < full_permits,
            "active response stream must hold its in-flight byte permit"
        );
        assert_eq!(
            activity.in_flight.load(Ordering::Acquire),
            1,
            "active response stream must keep connection in_flight > 0 past handler return"
        );

        // Hold stalled_resp unpolled until the stream feeder's stall timeout fires.
        tokio::time::timeout(Duration::from_secs(2), async {
            while in_flight_bytes.available_permits() < full_permits
                || activity.in_flight.load(Ordering::Acquire) > 0
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("stalled stream must release byte permit and in_flight guard on timeout");

        assert!(
            to_bytes(stalled_resp.into_body(), 1024 * 1024).await.is_err(),
            "reading a timed-out export stream must fail instead of returning stale bytes"
        );

        // 2. An honest reader drains the full body and releases both permit and in-flight guard.
        let mut ok_req = Request::builder()
            .method(Method::POST)
            .uri(ROUTE_EXPORT_BLOCKS)
            .body(Body::from(BlockRangeRequest { from: 0, to: 4 }.encode()))
            .expect("build request");
        ok_req.extensions_mut().insert(Arc::clone(&activity));
        let ok_resp = router.oneshot(ok_req).await.expect("oneshot");
        assert_eq!(ok_resp.status(), StatusCode::OK);
        assert_eq!(activity.in_flight.load(Ordering::Acquire), 1);
        let bytes = to_bytes(ok_resp.into_body(), 1024 * 1024).await.expect("drain full body");
        let decoded = ExportBlocksResponse::decode(&bytes).expect("decode exported blocks");
        assert_eq!(decoded.blocks.len(), 5);
        tokio::time::timeout(Duration::from_secs(2), async {
            while in_flight_bytes.available_permits() < full_permits
                || activity.in_flight.load(Ordering::Acquire) > 0
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("completed stream must release byte permit and in_flight guard");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn export_server_enforces_slowloris_per_ip_first_request_and_idle_limits() {
        let fixture = Arc::new(ChainFixture::standard());
        let server = ExportServer::new(
            Arc::new(FixtureNode::new(Arc::clone(&fixture))),
            fixture.chain_spec.chain.id(),
            fixture.blocks[0].hash(),
            ExportServerConfig {
                request_timeout: Duration::from_millis(200),
                idle_timeout: Duration::from_millis(500),
                max_connections: 16,
                max_connections_per_ip: 2,
                auth_token: Some("top-secret".to_string()),
                ..ExportServerConfig::default()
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

        // 1. Two unauthenticated sockets from 127.0.0.1: silent socket and idle HTTP/2 preface.
        let mut silent = TcpStream::connect(addr).await.expect("silent connect");
        let mut h2_idle = TcpStream::connect(addr).await.expect("h2 connect");
        h2_idle.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n").await.expect("write h2 preface");
        tokio::time::sleep(Duration::from_millis(40)).await;

        // 2. Third socket from same IP is dropped immediately by per-IP limit.
        let mut third = TcpStream::connect(addr).await.expect("3rd connect");
        let _ = third
            .write_all(b"GET /v1/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await;
        let mut third_buf = [0u8; 64];
        let third_res =
            tokio::time::timeout(Duration::from_millis(120), third.read(&mut third_buf))
                .await
                .expect("3rd socket must be closed immediately by per-IP limit");
        assert!(matches!(third_res, Ok(0) | Err(_)));

        // 3. Both silent and idle-h2 sockets close once first-request deadline expires.
        let mut buf = [0u8; 64];
        let silent_res = tokio::time::timeout(Duration::from_secs(2), silent.read(&mut buf))
            .await
            .expect("silent socket must close after first-request deadline");
        assert!(matches!(silent_res, Ok(0) | Err(_)));
        let h2_res = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match h2_idle.read(&mut buf).await {
                    Ok(0) => return Ok(0),
                    Ok(_) => continue,
                    Err(err) => return Err(err),
                }
            }
        })
        .await
        .expect("idle h2 socket must close after first-request deadline");
        assert!(matches!(h2_res, Ok(0) | Err(_)));

        // 4. Incomplete HTTP/1 headers (slowloris) close via header_read_timeout.
        let mut slow_hdr = TcpStream::connect(addr).await.expect("slow header connect");
        slow_hdr.write_all(b"POST /v1/export/blocks HTTP/1.1\r\nHost: local").await.expect("write");
        let hdr_res = tokio::time::timeout(Duration::from_secs(2), slow_hdr.read(&mut buf))
            .await
            .expect("incomplete headers must close via header_read_timeout");
        assert!(matches!(hdr_res, Ok(0) | Err(_)));

        // 5. Authenticated keep-alive connection closes gracefully after idle_timeout.
        let mut keep_alive = TcpStream::connect(addr).await.expect("keep-alive connect");
        keep_alive
            .write_all(
                b"GET /v1/health HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer top-secret\r\n\r\n",
            )
            .await
            .expect("write");
        let mut resp_buf = [0u8; 256];
        let n = tokio::time::timeout(Duration::from_secs(2), keep_alive.read(&mut resp_buf))
            .await
            .expect("initial authenticated health succeeds")
            .expect("read");
        assert!(String::from_utf8_lossy(&resp_buf[..n]).starts_with("HTTP/1.1 200 "));
        let idle_close =
            tokio::time::timeout(Duration::from_secs(2), keep_alive.read(&mut resp_buf))
                .await
                .expect("idle authenticated connection must close after idle_timeout");
        assert!(matches!(idle_close, Ok(0) | Err(_)));

        let _ = stop_tx.send(());
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }
}
