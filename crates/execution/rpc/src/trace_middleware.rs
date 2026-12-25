//! Middleware for extracting and applying W3C trace context from inbound JSON-RPC HTTP requests.
//!
//! Flow:
//!   HTTP layer: reads `traceparent`/`tracestate` headers → extracts [`opentelemetry::Context`] →
//!               attaches the context to the HTTP service future so `#[instrument]` spans on
//!               HTTP RPC handlers become children of the caller's trace. (Scope is HTTP-only;
//!               WebSocket upgrade tasks are spawned synchronously inside `TowerServiceNoHttp::call`
//!               before the returned future is polled.)

use std::{
    future::Future,
    task::{Context as TaskContext, Poll},
};

use futures::future::Either;
use http::{Request, Response};
use jsonrpsee_core_reth::{
    middleware::{Batch, Notification, Request as RpcRequest, RpcServiceT},
    server::MethodResponse,
};
use opentelemetry::{
    Context, global,
    trace::{FutureExt, TraceContextExt, WithContext},
};
use opentelemetry_http::HeaderExtractor;
use tower::{Layer, Service};

/// Inbound [`opentelemetry::Context`] extracted from request headers.
#[derive(Clone, Debug)]
pub struct InboundOtelContext(pub Context);

/// Tower layer that extracts W3C trace context from inbound HTTP headers.
#[derive(Clone, Debug, Default)]
pub struct OtelHttpMiddlewareLayer;

impl<S> Layer<S> for OtelHttpMiddlewareLayer {
    type Service = OtelHttpMiddleware<S>;

    fn layer(&self, inner: S) -> Self::Service {
        OtelHttpMiddleware { inner }
    }
}

/// Tower service that extracts W3C trace context from inbound HTTP headers and attaches it to
/// the inner service future.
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
    type Future = Either<WithContext<S::Future>, S::Future>;

    fn poll_ready(&mut self, cx: &mut TaskContext<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<ReqBody>) -> Self::Future {
        let cx = global::get_text_map_propagator(|propagator| {
            propagator.extract(&HeaderExtractor(req.headers()))
        });

        if cx.span().span_context().is_valid() {
            Either::Left(self.inner.call(req).with_context(cx))
        } else {
            Either::Right(self.inner.call(req))
        }
    }
}

/// RPC middleware layer (context propagation is handled at the HTTP layer by
/// [`OtelHttpMiddlewareLayer`]).
#[derive(Clone, Debug, Default)]
pub struct OtelRpcMiddlewareLayer;

impl<S> Layer<S> for OtelRpcMiddlewareLayer {
    type Service = OtelRpcMiddleware<S>;

    fn layer(&self, inner: S) -> Self::Service {
        OtelRpcMiddleware { inner }
    }
}

/// Pass-through RPC middleware kept for layer compatibility.
#[derive(Clone, Debug)]
pub struct OtelRpcMiddleware<S> {
    inner: S,
}

impl<S> RpcServiceT for OtelRpcMiddleware<S>
where
    S: RpcServiceT + Send + Sync + Clone + 'static,
{
    fn call<'a>(&self, req: RpcRequest<'a>) -> impl Future<Output = MethodResponse> + Send + 'a {
        self.inner.call(req)
    }

    fn batch<'a>(&self, req: Batch<'a>) -> impl Future<Output = MethodResponse> + Send + 'a {
        self.inner.batch(req)
    }

    fn notification<'a>(
        &self,
        req: Notification<'a>,
    ) -> impl Future<Output = MethodResponse> + Send + 'a {
        self.inner.notification(req)
    }
}
