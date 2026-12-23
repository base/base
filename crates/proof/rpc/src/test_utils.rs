//! Shared test utilities for mock HTTP JSON-RPC servers and tracing capture.

use std::{
    collections::VecDeque,
    fmt,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

/// One-shot HTTP responder callback that receives the raw request body and returns a raw HTTP
/// response.
pub type MockResponder = Box<dyn FnOnce(Vec<u8>) -> Vec<u8> + Send>;

/// Reads a single HTTP request from `stream` and returns its body bytes.
pub async fn read_http_request_body(stream: &mut TcpStream) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        let n = stream.read(&mut chunk).await.expect("read request headers");
        assert!(n > 0, "unexpected EOF before end of HTTP headers");
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]);
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_length {
        let n = stream.read(&mut chunk).await.expect("read request body");
        assert!(n > 0, "unexpected EOF before end of HTTP body");
        buf.extend_from_slice(&chunk[..n]);
    }
    buf.split_off(header_end)
}

/// Spawns a loopback HTTP server that serves a single request with `respond`.
pub async fn spawn_http_server(
    respond: impl FnOnce(Vec<u8>) -> Vec<u8> + Send + 'static,
) -> (SocketAddr, JoinHandle<()>) {
    let (addr, _, handle) = spawn_http_sequence(vec![Box::new(respond)]).await;
    (addr, handle)
}

/// Spawns a loopback HTTP server that serves each responder in `responders` in order and counts
/// accepted connections.
pub async fn spawn_http_sequence(
    responders: Vec<MockResponder>,
) -> (SocketAddr, Arc<AtomicUsize>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let calls = Arc::new(AtomicUsize::new(0));
    let server_calls = Arc::clone(&calls);
    let mut queue = VecDeque::from(responders);

    let handle = tokio::spawn(async move {
        while let Some(respond) = queue.pop_front() {
            let (mut stream, _) = listener.accept().await.expect("accept connection");
            server_calls.fetch_add(1, Ordering::SeqCst);
            let body = read_http_request_body(&mut stream).await;
            stream.write_all(&respond(body)).await.expect("write mock response");
            let _ = stream.shutdown().await;
        }
    });

    (addr, calls, handle)
}

/// Formats a raw HTTP/1.1 response with `content-length` and `connection: close`.
pub fn http_response(status: &str, extra_headers: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status}\r\n{extra_headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// Extracts the JSON-RPC `id` field from a serialized request body.
pub fn req_id(req_body: &[u8]) -> serde_json::Value {
    serde_json::from_slice::<serde_json::Value>(req_body)
        .expect("valid json-rpc request")
        .get("id")
        .expect("request id")
        .clone()
}

/// Formats a JSON-RPC error response matching the `id` from `req_body`.
pub fn json_rpc_error_body(req_body: &[u8], code: i64, message: &str) -> String {
    let id = req_id(req_body);
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    })
    .to_string()
}

/// Formats a JSON-RPC success response with a string `result` matching the `id` from `req_body`.
pub fn json_rpc_result_body(req_body: &[u8], result: &str) -> String {
    let id = req_id(req_body);
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
    .to_string()
}

struct SpanFieldVisitor(Vec<String>);

impl tracing::field::Visit for SpanFieldVisitor {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.0.push(format!("{}={value}", field.name()));
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        self.0.push(format!("{}={value:?}", field.name()));
    }
}

/// Tracing subscriber that records spans and events for unit test assertions.
#[derive(Debug)]
pub struct SpanCapture {
    next_id: AtomicU64,
    records: Arc<Mutex<Vec<String>>>,
}

impl SpanCapture {
    /// Creates a new [`Self`] alongside a shared handle to the recorded span and event lines.
    pub fn new() -> (Self, Arc<Mutex<Vec<String>>>) {
        let records = Arc::new(Mutex::new(Vec::new()));
        (Self { next_id: AtomicU64::new(1), records: Arc::clone(&records) }, records)
    }
}

impl tracing::Subscriber for SpanCapture {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.level() <= &tracing::Level::TRACE
    }

    fn new_span(&self, span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        let mut visitor = SpanFieldVisitor(Vec::new());
        span.record(&mut visitor);
        self.records.lock().expect("lock spans").push(format!(
            "{}({})",
            span.metadata().name(),
            visitor.0.join(", ")
        ));
        tracing::span::Id::from_u64(self.next_id.fetch_add(1, Ordering::Relaxed))
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut visitor = SpanFieldVisitor(Vec::new());
        event.record(&mut visitor);
        self.records.lock().expect("lock spans").push(format!(
            "event:{}({})",
            event.metadata().name(),
            visitor.0.join(", ")
        ));
    }

    fn enter(&self, _span: &tracing::span::Id) {}
    fn exit(&self, _span: &tracing::span::Id) {}
}
