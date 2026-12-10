//! Bounded, authenticated read-only HTTP/2 export server for upstream full nodes.
//!
//! [`ExportServer`] wraps any [`BlockSource`] with zero reth node dependencies and serves
//! finalized canonical blocks, receipts, senders, and exact account/storage changesets to a
//! standalone archive writer sidecar. It reuses the same pre-body authentication, concurrency,
//! timeout, connection, per-IP, and idle-timeout hardening as [`crate::ArchiveServer`].

use std::{
    fmt,
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use alloy_eips::BlockNumHash;
use alloy_primitives::B256;
use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
    middleware::{Next, from_fn_with_state},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base_archive::{ArchiveError, BlockData, BlockSource, BlockVerifier, SegmentLoader};
use tokio::{net::TcpListener, sync::Semaphore};

use crate::{
    ArchiveServerConfig, ArchiveServerState, BlockCodec, BlockRangeRequest, BlockRequest,
    DEFAULT_MAX_EXPORT_BLOCKS_PER_REQUEST, DEFAULT_MAX_RESPONSE_BYTES, EXPORT_TOKEN_ENV,
    ExowareStore, ExportBlocksResponse, ExportHeaderResponse, ExportStatusResponse,
    MAX_EXPORT_BLOCKS_PER_REQUEST, MAX_REQUEST_BODY_BYTES, ROUTE_EXPORT_BLOCKS,
    ROUTE_EXPORT_HEADER, ROUTE_EXPORT_STATUS, ROUTE_HEALTH, RawExportBlock, WireError,
};

/// Default per-request wall-clock deadline enforced by [`ExportServer`].
pub const DEFAULT_EXPORT_SERVER_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Default idle timeout before closing an authenticated export connection with zero in-flight
/// requests.
pub const DEFAULT_EXPORT_SERVER_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Default concurrent request limit on [`ExportServer`].
pub const DEFAULT_EXPORT_SERVER_MAX_CONCURRENT_REQUESTS: usize = 64;

/// Default maximum live TCP connections accepted simultaneously by [`ExportServer::serve`].
pub const DEFAULT_EXPORT_SERVER_MAX_CONNECTIONS: usize = 128;

/// Default maximum live TCP connections accepted simultaneously from one peer IP address on a
/// non-loopback listener.
pub const DEFAULT_EXPORT_SERVER_MAX_CONNECTIONS_PER_IP: usize = 32;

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
            max_blocks_per_request: DEFAULT_MAX_EXPORT_BLOCKS_PER_REQUEST,
            auth_token: None,
        }
    }
}

impl ExportServerConfig {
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
        ArchiveServerConfig::constant_time_eq(provided.as_bytes(), expected.as_bytes())
    }

    /// Reads optional [`EXPORT_TOKEN_ENV`] from the environment, rejecting an explicitly empty
    /// or non-UTF-8 value so a misconfigured secret never silently disables authentication.
    pub fn read_env_token() -> Result<Option<String>, ArchiveError> {
        match std::env::var(EXPORT_TOKEN_ENV) {
            Ok(token) => Self::parse_env_token(Some(token)),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(std::env::VarError::NotUnicode(_)) => Err(ArchiveError::InvalidConfig {
                reason: format!("{EXPORT_TOKEN_ENV} must be valid UTF-8"),
            }),
        }
    }

    /// Validates an optional raw environment token string.
    pub fn parse_env_token(raw: Option<String>) -> Result<Option<String>, ArchiveError> {
        match raw {
            None => Ok(None),
            Some(token) if token.is_empty() => Err(ArchiveError::InvalidConfig {
                reason: format!("{EXPORT_TOKEN_ENV} is set but empty"),
            }),
            Some(token) => Ok(Some(token)),
        }
    }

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
        request: Request,
        next: Next,
    ) -> Response {
        if !state.config.authorize(request.headers()) {
            return ArchiveServerState::<ExowareStore>::error_response(WireError::Unauthorized);
        }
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
        Self {
            state: Arc::new(ExportServerState {
                source,
                chain_id,
                genesis_hash,
                config,
                concurrency,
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
                let max_blocks =
                    state.config.max_blocks_per_request.clamp(1, MAX_EXPORT_BLOCKS_PER_REQUEST);
                let span = req.to.saturating_sub(req.from).saturating_add(1);
                if span > max_blocks {
                    return Err(WireError::LimitExceeded {
                        reason: format!("{span} blocks requested, limit {max_blocks}"),
                    });
                }
                let max_response_bytes = state.config.max_response_bytes;
                let source = Arc::clone(&state.source);
                let cancelled = Arc::new(AtomicBool::new(false));
                let _cancel_guard = ExportCancelGuard { cancelled: Arc::clone(&cancelled) };
                let resp = tokio::task::spawn_blocking(move || {
                    Self::load_finalized_range(
                        source.as_ref(),
                        req.from,
                        req.to,
                        max_response_bytes,
                        &cancelled,
                    )
                })
                .await
                .map_err(|err| WireError::Store {
                    reason: format!("export blocks task failed: {err}"),
                })?
                .map_err(ExportServerState::<B>::map_source_error)?;
                Ok(resp.encode())
            })
            .await
    }

    /// Reads and encodes finalized blocks `from..=to`, enforcing finality, before/after
    /// availability checks, sender signature recovery fallback, cancellation, and incremental
    /// response byte bounds.
    pub fn load_finalized_range(
        source: &B,
        from: u64,
        to: u64,
        max_response_bytes: usize,
        cancelled: &AtomicBool,
    ) -> Result<ExportBlocksResponse, ArchiveError> {
        let finalized_opt = source.finalized_block_number()?;
        let Some(finalized_num) = finalized_opt.filter(|&f| f >= to) else {
            return Err(ArchiveError::NotArchived { block: to, highest: finalized_opt });
        };
        let finalized_header = source.header(finalized_num)?.ok_or_else(|| {
            ArchiveError::Local { reason: format!("finalized header {finalized_num} is missing") }
        })?;
        let finalized = BlockNumHash::new(finalized_num, finalized_header.hash_slow());

        SegmentLoader::check_available(&source.availability()?, from)?;
        let missing = |table: &'static str, block: u64| -> ArchiveError {
            match source
                .availability()
                .and_then(|avail| SegmentLoader::check_available(&avail, block))
            {
                Err(err) => err,
                Ok(()) => {
                    ArchiveError::Local { reason: format!("{table} for block {block} is missing") }
                }
            }
        };

        let span = to.saturating_sub(from).saturating_add(1) as usize;
        let mut blocks = Vec::with_capacity(span);
        let mut total_bytes = ExportBlocksResponse::HEADER_OVERHEAD;
        for number in from..=to {
            if cancelled.load(Ordering::Relaxed) {
                return Err(ArchiveError::store("export", "request cancelled"));
            }
            let header = source.header(number)?.ok_or_else(|| missing("headers", number))?;
            let body = source.body(number)?.ok_or_else(|| missing("bodies", number))?;
            let receipts = source.receipts(number)?.ok_or_else(|| missing("receipts", number))?;
            let senders = match source.senders(number)? {
                Some(senders) if senders.len() == body.transactions.len() => senders,
                _ => BlockVerifier::recover_senders(number, &body.transactions)?,
            };
            let block = BlockData {
                header,
                body,
                senders,
                receipts,
                account_changes: source.account_changes(number)?,
                storage_changes: source.storage_changes(number)?,
            };
            let raw = RawExportBlock::encode_block(&block)?;
            total_bytes = total_bytes.saturating_add(raw.encoded_len());
            if total_bytes > max_response_bytes {
                return Err(ArchiveError::LimitExceeded {
                    reason: format!(
                        "export range {from}..={to} exceeds {max_response_bytes}-byte limit at block {number}"
                    ),
                });
            }
            blocks.push(raw);
        }
        SegmentLoader::check_available(&source.availability()?, from)?;
        Ok(ExportBlocksResponse { finalized, blocks })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
        sync::oneshot,
    };

    use super::*;
    use crate::test_utils::{ChainFixture, FixtureNode};

    #[test]
    fn export_server_bearer_auth_and_redacted_debug() {
        let mut cfg = ExportServerConfig::default();
        assert!(cfg.authorize(&HeaderMap::new()));

        cfg.auth_token = Some("export-secret-token".to_string());
        let debug = format!("{cfg:?}");
        assert!(!debug.contains("export-secret-token"), "token redacted in Debug");
        assert!(debug.contains("<redacted>"));

        assert!(!cfg.authorize(&HeaderMap::new()));
        let mut bad = HeaderMap::new();
        bad.insert(AUTHORIZATION, "Bearer wrong".parse().unwrap());
        assert!(!cfg.authorize(&bad));
        let mut good = HeaderMap::new();
        good.insert(AUTHORIZATION, "Bearer export-secret-token".parse().unwrap());
        assert!(cfg.authorize(&good));

        cfg.auth_token = Some(String::new());
        let mut empty = HeaderMap::new();
        empty.insert(AUTHORIZATION, "Bearer ".parse().unwrap());
        assert!(!cfg.authorize(&empty), "empty configured token fails closed");
        assert!(ExportServerConfig::parse_env_token(Some(String::new())).is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn export_server_enforces_finality_pruning_bounds_and_pre_body_auth() {
        let fixture = Arc::new(ChainFixture::standard());
        let node = Arc::new(FixtureNode::new(Arc::clone(&fixture)));
        *node.finalized.lock().unwrap() = Some(10);

        // Unfinalized range rejected cleanly.
        let cancel = AtomicBool::new(false);
        assert!(matches!(
            ExportServer::load_finalized_range(node.as_ref(), 0, 11, 64 * 1024 * 1024, &cancel),
            Err(ArchiveError::NotArchived { block: 11, highest: Some(10) })
        ));

        // Pruned block rejected with LocalDataPruned.
        node.availability.lock().unwrap().storage_changes = 5;
        assert!(matches!(
            ExportServer::load_finalized_range(node.as_ref(), 4, 8, 64 * 1024 * 1024, &cancel),
            Err(ArchiveError::LocalDataPruned {
                table: "storage changesets",
                block: 4,
                earliest: 5
            })
        ));
        node.availability.lock().unwrap().storage_changes = 0;

        // Tight max_response_bytes fails with LimitExceeded before encoding all blocks.
        assert!(matches!(
            ExportServer::load_finalized_range(node.as_ref(), 0, 10, 128, &cancel),
            Err(ArchiveError::LimitExceeded { .. })
        ));

        // Sender table pruned -> recovers senders cleanly from signatures.
        node.availability.lock().unwrap().senders = 100;
        let resp =
            ExportServer::load_finalized_range(node.as_ref(), 4, 6, 64 * 1024 * 1024, &cancel)
                .expect("finalized range succeeds with sender recovery");
        assert_eq!(resp.finalized, BlockNumHash::new(10, fixture.blocks[10].hash()));
        assert_eq!(resp.blocks.len(), 3);
        assert_eq!(resp.blocks[1].decode_block().unwrap().senders, fixture.blocks[5].senders);

        // Pre-body auth rejects stalled unauthenticated body immediately with 401.
        let server = ExportServer::new(
            node,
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
    }
}
