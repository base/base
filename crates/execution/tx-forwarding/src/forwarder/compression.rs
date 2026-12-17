//! Zstd compression of forwarded request bodies.

use std::{
    cell::RefCell,
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use http::{HeaderValue, header::CONTENT_ENCODING};
use http_body_util::{BodyExt, Full};
use jsonrpsee::{
    core::http_helpers::HttpError,
    http_client::{HttpBody, HttpRequest, transport::Error as TransportError},
};
use tower::{Layer, Service};

/// Compression level for forwarded request bodies.
///
/// On Base mainnet transactions, level 1 compresses forwarding batches as well as the default
/// level 3 (about 80% smaller) at about half the CPU; see the `zstd_latency` bench.
pub const FORWARDING_ZSTD_LEVEL: i32 = 1;

thread_local! {
    /// One compression context per thread, reused across requests. Building a context costs
    /// several times more than compressing a single-transaction request with one.
    static COMPRESSOR: RefCell<Option<zstd::bulk::Compressor<'static>>> =
        RefCell::new(zstd::bulk::Compressor::new(FORWARDING_ZSTD_LEVEL).ok());
}

/// Layer that zstd-compresses request bodies and marks them `Content-Encoding: zstd`.
///
/// Every destination must decode zstd requests (`--http.decompression zstd`, the default for
/// `base-builder`). A body that fails to compress is sent uncompressed.
#[derive(Debug, Clone, Copy)]
pub struct ZstdRequestLayer {
    enabled: bool,
}

impl ZstdRequestLayer {
    /// Creates a layer that compresses request bodies when `enabled` and passes them through
    /// unchanged otherwise.
    pub const fn new(enabled: bool) -> Self {
        Self { enabled }
    }
}

impl<S> Layer<S> for ZstdRequestLayer {
    type Service = ZstdRequest<S>;

    fn layer(&self, inner: S) -> Self::Service {
        ZstdRequest { inner, enabled: self.enabled }
    }
}

/// Service created by [`ZstdRequestLayer`].
#[derive(Debug, Clone)]
pub struct ZstdRequest<S> {
    inner: S,
    enabled: bool,
}

impl<S> Service<HttpRequest> for ZstdRequest<S>
where
    S: Service<HttpRequest, Error = TransportError> + Clone + Send + 'static,
    S::Future: Send,
{
    type Response = S::Response;
    type Error = TransportError;
    type Future = Pin<Box<dyn Future<Output = Result<S::Response, TransportError>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: HttpRequest) -> Self::Future {
        if !self.enabled {
            return Box::pin(self.inner.call(request));
        }
        // Call the instance `poll_ready` drove ready, and leave a fresh clone in its place.
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        Box::pin(async move {
            let (mut parts, body) = request.into_parts();
            let body = body
                .collect()
                .await
                .map_err(|error| TransportError::Http(HttpError::Stream(error)))?
                .to_bytes();
            let compressed =
                COMPRESSOR.with_borrow_mut(|compressor| compressor.as_mut()?.compress(&body).ok());
            let body = match compressed {
                Some(compressed) => {
                    parts.headers.insert(CONTENT_ENCODING, HeaderValue::from_static("zstd"));
                    HttpBody::from(compressed)
                }
                None => HttpBody::new(Full::new(body)),
            };
            inner.call(HttpRequest::from_parts(parts, body)).await
        })
    }
}
