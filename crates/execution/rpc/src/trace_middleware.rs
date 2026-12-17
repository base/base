//! Propagate W3C trace context while polling the HTTP service, including JSON-RPC batches.

use std::task::{Context as TaskContext, Poll};

use http::{Request, Response};
use opentelemetry::{
    Context, global,
    trace::{FutureExt, TraceContextExt, WithContext},
};
use opentelemetry_http::HeaderExtractor;
use tower::{Layer, Service};

/// Tower layer that extracts W3C trace context from inbound HTTP headers.
#[derive(Clone, Debug, Default)]
pub struct OtelHttpMiddlewareLayer;

impl<S> Layer<S> for OtelHttpMiddlewareLayer {
    type Service = OtelHttpMiddleware<S>;

    fn layer(&self, inner: S) -> Self::Service {
        OtelHttpMiddleware { inner }
    }
}

/// Tower service that applies extracted context to the response future.
#[derive(Clone, Debug)]
pub struct OtelHttpMiddleware<S> {
    inner: S,
}

impl<S, ReqBody, ResBody> Service<Request<ReqBody>> for OtelHttpMiddleware<S>
where
    S: Service<Request<ReqBody>, Response = Response<ResBody>>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = WithContext<S::Future>;

    fn poll_ready(&mut self, cx: &mut TaskContext<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<ReqBody>) -> Self::Future {
        let cx = global::get_text_map_propagator(|propagator| {
            propagator.extract(&HeaderExtractor(req.headers()))
        });

        let parent = if cx.span().span_context().is_valid() { cx } else { Context::current() };
        self.inner.call(req).with_context(parent)
    }
}
