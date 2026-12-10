//! Bounded, authenticated read-only HTTP/2 export server for upstream full nodes.
//!
//! [`ExportServer`] wraps any [`BlockSource`] with zero reth node dependencies and serves
//! finalized canonical blocks, receipts, senders, and exact account/storage changesets to a
//! standalone archive writer sidecar. It reuses the same pre-body authentication, concurrency,
//! timeout, connection, per-IP, and idle-timeout hardening as [`crate::ArchiveServer`].

use std::{
    fmt,
    future::Future,
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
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
        HeaderValue, StatusCode,
        header::{CONTENT_LENGTH, CONTENT_TYPE},
    },
    middleware::{Next, from_fn_with_state},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base_archive::{ArchiveError, BlockSource, SegmentLoader};
use tokio::{net::TcpListener, sync::Semaphore};

use crate::{
    ArchiveServerConfig, ArchiveServerState, BlockCodec, BlockRangeRequest, BlockRequest,
    CONTENT_TYPE_BINARY, ConnectionActivity, DEFAULT_MAX_EXPORT_BLOCKS_PER_REQUEST,
    DEFAULT_MAX_RESPONSE_BYTES, ExowareStore, ExportBlocksResponse, ExportHeaderResponse,
    ExportStatusResponse, MAX_EXPORT_BLOCKS_PER_REQUEST, MAX_REQUEST_BODY_BYTES,
    ROUTE_EXPORT_BLOCKS, ROUTE_EXPORT_HEADER, ROUTE_EXPORT_STATUS, ROUTE_HEALTH, RawExportBlock,
    WireError,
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
    /// Converts connection and authentication bounds into [`ArchiveServerConfig`] so
    /// [`ExportServer::serve`] reuses [`ArchiveServerConfig::serve_router`].
    pub fn transport_config(&self) -> ArchiveServerConfig {
        ArchiveServerConfig {
            request_timeout: self.request_timeout,
            idle_timeout: self.idle_timeout,
            max_concurrent_requests: self.max_concurrent_requests,
            max_connections: self.max_connections,
            max_connections_per_ip: self.max_connections_per_ip,
            max_request_bytes: self.max_request_bytes,
            max_response_bytes: self.max_response_bytes,
            auth_token: self.auth_token.clone(),
            ..ArchiveServerConfig::default()
        }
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
        if !ArchiveServerConfig::authorize_headers(
            state.config.auth_token.as_deref(),
            request.headers(),
        ) {
            return ArchiveServerState::<ExowareStore>::error_response(WireError::Unauthorized);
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
            Ok(Err(err)) => ArchiveServerState::<ExowareStore>::error_response(err),
            Err(_) => ArchiveServerState::<ExowareStore>::error_response(WireError::Store {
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
                ArchiveServerState::<ExowareStore>::error_response(WireError::LimitExceeded {
                    reason: format!(
                        "export response size {} exceeds {}-byte limit",
                        body.len(),
                        self.config.max_response_bytes
                    ),
                })
            }
            Ok(body) => ArchiveServerState::<ExowareStore>::ok_response(body),
            Err(err) => ArchiveServerState::<ExowareStore>::error_response(err),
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
    ) -> std::io::Result<()> {
        let transport = self.state.config.transport_config();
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
                return ArchiveServerState::<ExowareStore>::error_response(
                    WireError::InvalidConfig { reason: err.to_string() },
                );
            }
        };
        if req.from > req.to {
            return ArchiveServerState::<ExowareStore>::error_response(WireError::LimitExceeded {
                reason: "from is above to".to_string(),
            });
        }
        let max_blocks =
            state.config.max_blocks_per_request.clamp(1, MAX_EXPORT_BLOCKS_PER_REQUEST);
        let span = req.to.saturating_sub(req.from).saturating_add(1);
        if span > max_blocks {
            return ArchiveServerState::<ExowareStore>::error_response(WireError::LimitExceeded {
                reason: format!("{span} blocks requested, limit {max_blocks}"),
            });
        }
        let max_response_bytes = state.config.max_response_bytes;
        let reserve_kib =
            u32::try_from(max_response_bytes.div_ceil(1024).max(1)).unwrap_or(u32::MAX);
        let bytes_permit =
            match Arc::clone(&state.in_flight_bytes).acquire_many_owned(reserve_kib).await {
                Ok(permit) => permit,
                Err(_) => {
                    return ArchiveServerState::<ExowareStore>::error_response(WireError::Store {
                        reason: "export server shutting down".to_string(),
                    });
                }
            };
        let source = Arc::clone(&state.source);
        let cancelled = Arc::new(AtomicBool::new(false));
        let _cancel_guard = ExportCancelGuard { cancelled: Arc::clone(&cancelled) };
        let range_deadline = (req.from < req.to).then(|| {
            let total_budget = state
                .config
                .request_timeout
                .saturating_mul(9)
                .checked_div(10)
                .unwrap_or(Duration::ZERO)
                .max(Duration::from_millis(1));
            request_start + total_budget
        });
        let remaining_budget = if let Some(deadline) = range_deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return ArchiveServerState::<ExowareStore>::error_response(
                    WireError::LimitExceeded {
                        reason: format!(
                            "export range {}..={} exceeded request assembly budget while waiting for capacity",
                            req.from, req.to
                        ),
                    },
                );
            }
            Some(remaining)
        } else {
            None
        };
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
        let joined = match remaining_budget {
            Some(budget) => match tokio::time::timeout(budget, load_task).await {
                Ok(joined) => joined,
                Err(_) => {
                    return ArchiveServerState::<ExowareStore>::error_response(
                        WireError::LimitExceeded {
                            reason: format!(
                                "export range {}..={} exceeded assembly budget",
                                req.from, req.to
                            ),
                        },
                    );
                }
            },
            None => load_task.await,
        };
        let payload = match joined {
            Ok(Ok(payload)) => payload,
            Ok(Err(err)) => {
                return ArchiveServerState::<ExowareStore>::error_response(
                    ExportServerState::<B>::map_source_error(err),
                );
            }
            Err(err) => {
                return ArchiveServerState::<ExowareStore>::error_response(WireError::Store {
                    reason: format!("export blocks task failed: {err}"),
                });
            }
        };
        if payload.len() > max_response_bytes {
            return ArchiveServerState::<ExowareStore>::error_response(WireError::LimitExceeded {
                reason: format!(
                    "export response size {} exceeds {max_response_bytes}-byte limit",
                    payload.len()
                ),
            });
        }
        // Release surplus permits above the actual encoded size immediately, and hold the
        // remaining permit plus a connection in-flight guard across bounded 64 KiB chunk
        // delivery. Each chunk is copied into its own 64 KiB `Bytes` so dropping `remaining` on
        // stall timeout immediately frees the full payload allocation rather than keeping it
        // pinned by a slice in the channel or h2's send queue. Per-chunk stall timeout
        // (`request_timeout`) and whole-stream ceiling (`2 * max(idle_timeout, request_timeout)`)
        // free the byte budget even if a peer stops reading with a zero HTTP/2 window, while
        // keeping honest slow transfers in-flight so `idle_timeout` does not cut them off.
        let mut bytes_permit = bytes_permit;
        let used_kib = payload.len().div_ceil(1024).max(1).min(reserve_kib as usize);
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
    /// without double-buffering.
    pub fn load_finalized_range(
        source: &B,
        from: u64,
        to: u64,
        max_response_bytes: usize,
        deadline: Option<Instant>,
        cancelled: &AtomicBool,
    ) -> Result<Bytes, ArchiveError> {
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
            raw.write(&mut writer);
            Ok(())
        })?;
        Ok(writer.finish())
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
        assert!(ArchiveServerConfig::authorize_headers(
            cfg.auth_token.as_deref(),
            &HeaderMap::new()
        ));

        cfg.auth_token = Some("export-secret-token".to_string());
        let debug = format!("{cfg:?}");
        assert!(!debug.contains("export-secret-token"), "token redacted in Debug");
        assert!(debug.contains("<redacted>"));

        let transport = cfg.transport_config();
        assert!(!transport.authorize(&HeaderMap::new()));
        assert!(!ArchiveServerConfig::authorize_headers(
            cfg.auth_token.as_deref(),
            &HeaderMap::new()
        ));
        let mut bad = HeaderMap::new();
        bad.insert(AUTHORIZATION, "Bearer wrong".parse().unwrap());
        assert!(!transport.authorize(&bad));
        assert!(!ArchiveServerConfig::authorize_headers(cfg.auth_token.as_deref(), &bad));
        let mut good = HeaderMap::new();
        good.insert(AUTHORIZATION, "Bearer export-secret-token".parse().unwrap());
        assert!(transport.authorize(&good));
        assert!(ArchiveServerConfig::authorize_headers(cfg.auth_token.as_deref(), &good));

        cfg.auth_token = Some(String::new());
        let mut empty = HeaderMap::new();
        empty.insert(AUTHORIZATION, "Bearer ".parse().unwrap());
        assert!(
            !ArchiveServerConfig::authorize_headers(cfg.auth_token.as_deref(), &empty),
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

        // Sender table pruned -> recovers senders cleanly from signatures.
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
}
