//! Integration tests for rollup client cache and retry behavior.

use std::{
    collections::VecDeque,
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use alloy_primitives::B256;
use base_proof_rpc::{RollupClient, RollupProvider, RpcClientConfig, RpcError};
use base_retry::RetryConfig;
use metrics_util::debugging::{DebugValue, DebuggingRecorder};
use serde_json::Value;
use url::Url;

fn repeated_hash(byte: &str) -> String {
    format!("0x{}", byte.repeat(32))
}

fn output_response(id: &Value, output_root: &str, block_number: u64) -> String {
    format!(
        r#"{{"jsonrpc":"2.0","id":{id},"result":{{"outputRoot":"{output_root}","blockRef":{{"hash":"0x3333333333333333333333333333333333333333333333333333333333333333","number":{block_number},"parentHash":"0x2222222222222222222222222222222222222222222222222222222222222222","timestamp":1234567890,"l1origin":{{"hash":"0x1111111111111111111111111111111111111111111111111111111111111111","number":100}},"sequenceNumber":0}}}}}}"#
    )
}

fn read_http_request(stream: &mut TcpStream) -> String {
    let mut bytes = Vec::new();
    let mut buf = [0; 1024];

    loop {
        let read = stream.read(&mut buf).expect("read request");
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&buf[..read]);

        let Some(headers_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&bytes[..headers_end]);
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(": ")?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.parse::<usize>().expect("content length"))
            })
            .unwrap_or_default();

        if bytes.len() >= headers_end + 4 + content_length {
            break;
        }
    }

    String::from_utf8(bytes).expect("request is UTF-8")
}

fn request_id(request: &str) -> Value {
    let body_start = request.find("\r\n\r\n").expect("request has body separator") + 4;
    let body: Value = serde_json::from_str(&request[body_start..]).expect("request body is JSON");

    body.get("id").cloned().expect("request has JSON-RPC id")
}

enum MockAction {
    DropConnection,
    Output { output_root: String, block_number: u64 },
    Error { code: i64, message: &'static str },
}

struct MockRollupRpc {
    url: Url,
    addr: SocketAddr,
    calls: Arc<AtomicUsize>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockRollupRpc {
    fn start(actions: impl Into<VecDeque<MockAction>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock rollup RPC");
        let addr = listener.local_addr().expect("local address");
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_thread = Arc::clone(&calls);
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_for_thread = Arc::clone(&shutdown);
        let mut actions = actions.into();

        let handle = thread::spawn(move || {
            loop {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                if shutdown_for_thread.load(Ordering::SeqCst) {
                    break;
                }
                calls_for_thread.fetch_add(1, Ordering::SeqCst);

                let action = actions.pop_front().unwrap_or(MockAction::DropConnection);
                if matches!(action, MockAction::DropConnection) {
                    drop(stream);
                    continue;
                }

                let request = read_http_request(&mut stream);
                let id = request_id(&request);
                let body = match action {
                    MockAction::DropConnection => unreachable!(),
                    MockAction::Output { output_root, block_number } => {
                        assert!(
                            request.contains("optimism_outputAtBlock"),
                            "unexpected request: {request}"
                        );
                        assert!(
                            request.contains(&format!("0x{block_number:x}")),
                            "request did not ask for block {block_number}: {request}"
                        );
                        output_response(&id, &output_root, block_number)
                    }
                    MockAction::Error { code, message } => format!(
                        r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":{code},"message":"{message}"}}}}"#
                    ),
                };

                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).expect("write response");
            }
        });

        Self {
            url: Url::parse(&format!("http://{addr}")).expect("mock URL"),
            addr,
            calls,
            shutdown,
            handle: Some(handle),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Drop for MockRollupRpc {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let result = handle.join();
            if !thread::panicking() {
                result.expect("mock rollup RPC thread panicked");
            }
        }
    }
}

fn retry_client(url: Url, max_retries: u32) -> RollupClient {
    let config = RpcClientConfig::new(url).with_timeout(Duration::from_secs(2)).with_retry_config(
        RetryConfig::new(max_retries, Duration::from_millis(1), Duration::from_millis(1)),
    );
    RollupClient::new(config).expect("rollup client")
}

#[tokio::test(flavor = "multi_thread")]
async fn fresh_output_at_block_bypasses_and_updates_cache() {
    let block_number = 12_345;
    let stale_root_hex = repeated_hash("11");
    let fresh_root_hex = repeated_hash("22");
    let stale_root: B256 = stale_root_hex.parse().expect("stale root");
    let fresh_root: B256 = fresh_root_hex.parse().expect("fresh root");

    let server = MockRollupRpc::start([
        MockAction::Output { output_root: stale_root_hex, block_number },
        MockAction::Output { output_root: fresh_root_hex, block_number },
    ]);
    let recorder = DebuggingRecorder::new();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let config = RpcClientConfig::new(server.url.clone())
        .with_timeout(Duration::from_secs(5))
        .with_metrics_prefix("proposer");
    let client = RollupClient::new(config).expect("rollup client");

    let first = client.output_at_block(block_number).await.expect("first cached read");
    assert_eq!(first.output_root, stale_root);
    assert_eq!(server.calls(), 1);

    let cached = client.output_at_block(block_number).await.expect("second cached read");
    assert_eq!(cached.output_root, stale_root);
    assert_eq!(server.calls(), 1);

    let fresh =
        client.fresh_output_at_block(block_number).await.expect("fresh output-at-block read");
    assert_eq!(fresh.output_root, fresh_root);
    assert_eq!(server.calls(), 2);

    let updated_cached = client.output_at_block(block_number).await.expect("updated cached read");
    assert_eq!(updated_cached.output_root, fresh_root);
    assert_eq!(server.calls(), 2);

    drop(server);

    let snapshot = recorder.snapshotter().snapshot().into_vec();
    for (name, count) in [("proposer_cache_misses_total", 1), ("proposer_cache_hits_total", 2)] {
        assert!(
            snapshot.iter().any(|(key, _, _, value)| {
                key.key().name() == name && *value == DebugValue::Counter(count)
            }),
            "expected {name} to be {count}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sync_status_retries_transient_transport_errors() {
    let server = MockRollupRpc::start([MockAction::DropConnection, MockAction::DropConnection]);
    let client = retry_client(server.url.clone(), 1);

    let err = client.sync_status().await.expect_err("dropped connections should fail");

    assert!(matches!(err, RpcError::Transport(_)), "expected Transport error, got {err:?}");
    assert_eq!(server.calls(), 2, "expected initial attempt plus one retry");
}

#[tokio::test(flavor = "multi_thread")]
async fn output_at_block_retries_transient_transport_error_and_recovers() {
    let block_number = 42;
    let expected_root_hex = repeated_hash("aa");
    let expected_root: B256 = expected_root_hex.parse().expect("valid root");
    let server = MockRollupRpc::start([
        MockAction::DropConnection,
        MockAction::Output { output_root: expected_root_hex, block_number },
    ]);
    let client = retry_client(server.url.clone(), 1);

    let output = client
        .output_at_block(block_number)
        .await
        .expect("retry after dropped connection should succeed");

    assert_eq!(output.output_root, expected_root);
    assert_eq!(server.calls(), 2, "expected initial attempt plus one retry");
}

#[tokio::test(flavor = "multi_thread")]
async fn json_rpc_error_responses_are_not_retried() {
    let server = MockRollupRpc::start([
        MockAction::Error { code: -32000, message: "sync status unavailable" },
        MockAction::Error { code: -32000, message: "block not found" },
    ]);
    let client = retry_client(server.url.clone(), 2);

    let sync_err = client.sync_status().await.expect_err("JSON-RPC error should fail");
    assert!(
        matches!(sync_err, RpcError::InvalidResponse(_)),
        "expected InvalidResponse, got {sync_err:?}"
    );
    assert_eq!(server.calls(), 1, "sync_status must not retry JSON-RPC error");

    let output_err = client.output_at_block(42).await.expect_err("JSON-RPC error should fail");
    assert!(
        matches!(output_err, RpcError::InvalidResponse(_)),
        "expected InvalidResponse, got {output_err:?}"
    );
    assert_eq!(server.calls(), 2, "output_at_block must not retry JSON-RPC error");
}
