//! Hardened HTTP/2 (`h2c`) and HTTP/1.1 connection transport for [`super::ExportServer`].
//!
//! Enforces T10 transport limits: global and per-IP TCP caps ([`IpConnectionLimiter`]),
//! HTTP/1 header-read timeout, HTTP/2 `max_concurrent_streams` and keep-alive probes, a
//! first-authenticated-request deadline, authenticated idle timeout, and graceful GOAWAY drain.

use std::{
    collections::HashMap,
    future::Future,
    io,
    net::IpAddr,
    pin::pin,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{Router, body::Body};
use hyper::{body::Incoming, service::service_fn};
use hyper_util::{
    rt::{TokioExecutor, TokioIo, TokioTimer},
    server::conn::auto::Builder as ConnBuilder,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Notify, OwnedSemaphorePermit, Semaphore, watch},
};
use tower::ServiceExt;
use tracing::{debug, warn};

use super::ExportServerConfig;

impl ExportServerConfig {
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
        let request_timeout = self.request_timeout;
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
            tokio::spawn(Self::serve_connection(
                Arc::clone(&auth_cfg),
                router.clone(),
                stream,
                permit,
                ip_guard,
                shutdown_rx.clone(),
                close_rx.clone(),
            ));
        }
        let _ = shutdown_tx.send(true);
        drop(close_rx);
        let _ = tokio::time::timeout(request_timeout, close_tx.closed()).await;
        Ok(())
    }

    /// Runs one accepted TCP connection until completion, shutdown, first-request expiry, or
    /// authenticated idle timeout, draining gracefully with GOAWAY when appropriate.
    async fn serve_connection(
        config: Arc<Self>,
        router: Router,
        stream: TcpStream,
        _permit: OwnedSemaphorePermit,
        _ip_guard: Option<ConnectionGuard>,
        mut conn_shutdown: watch::Receiver<bool>,
        _close_guard: watch::Receiver<()>,
    ) {
        let request_timeout = config.request_timeout;
        let idle_timeout = config.idle_timeout;
        let first_request_timeout = request_timeout.min(idle_timeout);
        let max_concurrent_streams =
            config.max_concurrent_requests.clamp(1, u32::MAX as usize) as u32;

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
        let svc_auth = Arc::clone(&config);
        let service = service_fn(move |mut req: axum::http::Request<Incoming>| {
            let authorized = svc_auth.authorize(req.headers());
            let guard = svc_activity.start_request(authorized);
            req.extensions_mut().insert(Arc::clone(&svc_activity));
            let fut = router.clone().oneshot(req.map(Body::new));
            async move {
                let _guard = guard;
                fut.await
            }
        });

        let first_deadline = tokio::time::Instant::now() + first_request_timeout;
        let mut conn = pin!(builder.serve_connection(TokioIo::new(stream), service).into_owned());
        let mut drain_gracefully = false;
        loop {
            if *conn_shutdown.borrow() {
                drain_gracefully = true;
                break;
            }
            let mut notified = pin!(activity.changed.notified());
            notified.as_mut().enable();
            let (deadline, graceful_on_timeout) = if !activity.authenticated.load(Ordering::Acquire)
            {
                (Some(first_deadline), false)
            } else if activity.in_flight.load(Ordering::Acquire) > 0 {
                (None, false)
            } else {
                (Some(tokio::time::Instant::now() + idle_timeout), true)
            };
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
                () = async {
                    match deadline {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    if graceful_on_timeout {
                        debug!("gracefully draining idle export server connection");
                        drain_gracefully = true;
                    } else {
                        debug!("closing unauthenticated or silent export server connection");
                    }
                    break;
                }
            }
        }
        if drain_gracefully {
            conn.as_mut().graceful_shutdown();
            match tokio::time::timeout(request_timeout, &mut conn).await {
                Ok(Err(err)) => debug!(error = %err, "export server connection drain error"),
                Err(_) => debug!("export server graceful connection drain timed out"),
                Ok(Ok(())) => {}
            }
        }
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

#[cfg(test)]
mod tests {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
        sync::oneshot,
    };

    use super::*;
    use crate::{
        ExportServer,
        test_utils::{ChainFixture, FixtureNode},
    };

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
                auth_token: Some(crate::BearerToken::new("top-secret").unwrap()),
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
