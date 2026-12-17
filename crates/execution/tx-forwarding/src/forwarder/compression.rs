//! Zstd compression of forwarded request bodies, negotiated per destination.

use std::{
    cell::RefCell,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::{Duration, Instant},
};

use http::{HeaderValue, StatusCode, header::CONTENT_ENCODING};
use http_body_util::{BodyExt, Full};
use jsonrpsee::{
    core::http_helpers::HttpError,
    http_client::{HttpBody, HttpRequest, HttpResponse, transport::Error as TransportError},
};
use tower::{Layer, Service};
use tracing::{debug, info};

/// Compression level for forwarded request bodies.
///
/// On Base mainnet transactions, level 1 compresses forwarding batches as well as the default
/// level 3 (about 80% smaller) at about half the CPU; see the `zstd_latency` bench.
pub const FORWARDING_ZSTD_LEVEL: i32 = 1;

/// How long a destination that rejected a compressed request is sent plain requests before
/// compression is tried again, so enabling decompression on it takes effect without a restart.
pub const ZSTD_RETRY_INTERVAL: Duration = Duration::from_secs(60);

thread_local! {
    /// One compression context per thread, reused across requests. Building a context costs
    /// several times more than compressing a single-transaction request with one.
    static COMPRESSOR: RefCell<Option<zstd::bulk::Compressor<'static>>> =
        RefCell::new(zstd::bulk::Compressor::new(FORWARDING_ZSTD_LEVEL).ok());
}

/// Layer that zstd-compresses request bodies when the destination accepts them.
///
/// HTTP has no way to learn ahead of time whether a server decodes compressed requests, so each
/// request is sent compressed with `Content-Encoding: zstd` until the destination rejects one. A
/// server that does not decode zstd answers 400 (a JSON-RPC server reading the compressed bytes as
/// malformed JSON) or 415 (a server that decodes other encodings, per RFC 7694). The rejected
/// request is then resent uncompressed, and the destination gets plain requests for
/// [`ZSTD_RETRY_INTERVAL`] before compression is tried again. A Base node decodes zstd requests
/// when started with `--http.decompression zstd`.
///
/// Build one layer per destination: the negotiated state is shared by every service it creates.
#[derive(Debug, Clone)]
pub struct ZstdRequestLayer {
    destination: Arc<str>,
    plain_until: Arc<Mutex<Option<Instant>>>,
}

impl ZstdRequestLayer {
    /// Creates a layer for requests to `destination`, which names it in logs.
    pub fn new(destination: impl Into<Arc<str>>) -> Self {
        Self { destination: destination.into(), plain_until: Arc::default() }
    }

    /// Whether to compress the next request: unless the destination rejected one within the last
    /// [`ZSTD_RETRY_INTERVAL`].
    fn compress_next(&self) -> bool {
        let mut plain_until = self.plain_until.lock().unwrap_or_else(|poison| poison.into_inner());
        match *plain_until {
            Some(until) if Instant::now() < until => false,
            Some(_) => {
                *plain_until = None;
                debug!(destination = %self.destination, "retrying zstd request compression");
                true
            }
            None => true,
        }
    }

    fn fall_back(&self, status: StatusCode) {
        *self.plain_until.lock().unwrap_or_else(|poison| poison.into_inner()) =
            Some(Instant::now() + ZSTD_RETRY_INTERVAL);
        info!(
            destination = %self.destination,
            status = %status,
            retry_after = ?ZSTD_RETRY_INTERVAL,
            "destination rejected a zstd request, sending uncompressed",
        );
    }
}

impl<S> Layer<S> for ZstdRequestLayer {
    type Service = ZstdRequest<S>;

    fn layer(&self, inner: S) -> Self::Service {
        ZstdRequest { inner, layer: self.clone() }
    }
}

/// Service created by [`ZstdRequestLayer`].
#[derive(Debug, Clone)]
pub struct ZstdRequest<S> {
    inner: S,
    layer: ZstdRequestLayer,
}

impl<S, B> Service<HttpRequest> for ZstdRequest<S>
where
    S: Service<HttpRequest, Response = HttpResponse<B>, Error = TransportError>
        + Clone
        + Send
        + 'static,
    S::Future: Send,
    B: Send,
{
    type Response = HttpResponse<B>;
    type Error = TransportError;
    type Future = Pin<Box<dyn Future<Output = Result<HttpResponse<B>, TransportError>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: HttpRequest) -> Self::Future {
        if !self.layer.compress_next() {
            return Box::pin(self.inner.call(request));
        }
        // Call the instance `poll_ready` drove ready, and leave a fresh clone in its place.
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        let layer = self.layer.clone();
        Box::pin(async move {
            let (parts, body) = request.into_parts();
            let body = body
                .collect()
                .await
                .map_err(|error| TransportError::Http(HttpError::Stream(error)))?
                .to_bytes();
            let plain =
                |parts| HttpRequest::from_parts(parts, HttpBody::new(Full::new(body.clone())));
            let Some(compressed) =
                COMPRESSOR.with_borrow_mut(|compressor| compressor.as_mut()?.compress(&body).ok())
            else {
                return inner.call(plain(parts)).await;
            };

            let mut compressed_parts = parts.clone();
            compressed_parts.headers.insert(CONTENT_ENCODING, HeaderValue::from_static("zstd"));
            let response =
                inner.call(HttpRequest::from_parts(compressed_parts, compressed.into())).await?;
            let status = response.status();
            if status != StatusCode::BAD_REQUEST && status != StatusCode::UNSUPPORTED_MEDIA_TYPE {
                return Ok(response);
            }
            layer.fall_back(status);
            std::future::poll_fn(|cx| inner.poll_ready(cx)).await?;
            inner.call(plain(parts)).await
        })
    }
}
