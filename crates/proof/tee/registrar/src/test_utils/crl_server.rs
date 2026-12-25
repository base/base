//! Local HTTP server fixture for CRL admission, verification, caching, and streaming tests.

use std::{
    fmt,
    io::{Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use tokio::sync::watch;

use crate::CrlClient;

/// Deterministic synchronization gate for pausing a [`CrlTestServer`] response mid-flight.
#[derive(Clone, Debug)]
pub struct CrlGate {
    entered: Arc<watch::Sender<usize>>,
    released: Arc<(Mutex<bool>, Condvar)>,
}

impl CrlGate {
    /// Creates a closed gate.
    pub fn new() -> Self {
        let (entered, _rx) = watch::channel(0);
        Self { entered: Arc::new(entered), released: Arc::new((Mutex::new(false), Condvar::new())) }
    }

    /// Waits asynchronously until at least one server request has entered the gate.
    pub async fn wait_entered(&self) {
        let mut rx = self.entered.subscribe();
        tokio::time::timeout(Duration::from_secs(5), rx.wait_for(|&count| count > 0))
            .await
            .expect("timed out waiting for server request to enter gate")
            .expect("gate entered watch channel closed unexpectedly");
    }

    /// Releases every server request currently paused at this gate.
    pub fn release(&self) {
        let (lock, cvar) = &*self.released;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }

    fn enter_and_wait(&self, stop: &AtomicBool) -> bool {
        self.entered.send_modify(|count| *count += 1);
        let (lock, cvar) = &*self.released;
        let mut released = lock.lock().unwrap();
        while !*released {
            if stop.load(Ordering::SeqCst) {
                return false;
            }
            let (next_guard, _) = cvar.wait_timeout(released, Duration::from_millis(5)).unwrap();
            released = next_guard;
        }
        true
    }
}

impl Default for CrlGate {
    fn default() -> Self {
        Self::new()
    }
}

/// Configurable HTTP response served by [`CrlTestServer`].
#[derive(Clone)]
pub enum CrlTestResponse {
    /// Pre-formatted raw HTTP response bytes.
    Raw(Vec<u8>),
    /// Streaming `Transfer-Encoding: chunked` 200 OK response writing `count` copies of `chunk`.
    ChunkedStream {
        /// Bytes written per HTTP chunk.
        chunk: Vec<u8>,
        /// Number of chunks to stream before terminating.
        count: usize,
    },
    /// Runs `callback` on the server thread when the request arrives, then writes `response`.
    OnRequest {
        /// Hook executed after reading request headers and before writing the response.
        callback: Arc<dyn Fn() + Send + Sync>,
        /// Underlying response served after `callback` returns.
        response: Box<Self>,
    },
    /// Pauses on the server thread at `gate` until released (or server drop), then writes `response`.
    Gated {
        /// Synchronization gate signalled on entry and waited on before writing `response`.
        gate: CrlGate,
        /// Underlying response served once `gate` is released.
        response: Box<Self>,
    },
}

impl fmt::Debug for CrlTestResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Raw(bytes) => f.debug_tuple("Raw").field(&bytes.len()).finish(),
            Self::ChunkedStream { chunk, count } => f
                .debug_struct("ChunkedStream")
                .field("chunk_len", &chunk.len())
                .field("count", count)
                .finish(),
            Self::OnRequest { response, .. } => {
                f.debug_struct("OnRequest").field("response", response).finish()
            }
            Self::Gated { gate, response } => {
                f.debug_struct("Gated").field("gate", gate).field("response", response).finish()
            }
        }
    }
}

/// HTTP fixture routed through an allowlisted CRL hostname without external requests.
#[derive(Debug)]
pub struct CrlTestServer {
    addr: std::net::SocketAddr,
    client: CrlClient,
    responses: Arc<Mutex<Vec<CrlTestResponse>>>,
    request_count: Arc<AtomicUsize>,
    chunks_written: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    task: Option<JoinHandle<()>>,
}

impl CrlTestServer {
    /// Serves the indexed raw HTTP responses until dropped.
    pub fn new(responses: Vec<Vec<u8>>) -> Self {
        Self::with_responses(responses.into_iter().map(CrlTestResponse::Raw).collect())
    }

    /// Serves the indexed [`CrlTestResponse`] entries until dropped.
    pub fn with_responses(responses: Vec<CrlTestResponse>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let task_stop = Arc::clone(&stop);
        let responses = Arc::new(Mutex::new(responses));
        let task_responses = Arc::clone(&responses);
        let request_count = Arc::new(AtomicUsize::new(0));
        let task_requests = Arc::clone(&request_count);
        let chunks_written = Arc::new(AtomicUsize::new(0));
        let task_chunks_written = Arc::clone(&chunks_written);
        let task = thread::spawn(move || {
            let mut conn_handles: Vec<JoinHandle<()>> = Vec::new();
            while !task_stop.load(Ordering::SeqCst) {
                let Ok((mut stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(1));
                    continue;
                };
                let conn_responses = Arc::clone(&task_responses);
                let conn_requests = Arc::clone(&task_requests);
                let conn_chunks_written = Arc::clone(&task_chunks_written);
                let conn_stop = Arc::clone(&task_stop);
                conn_handles.push(thread::spawn(move || {
                    // macOS inherits the listener's nonblocking mode on accepted sockets.
                    stream.set_nonblocking(false).unwrap();
                    stream.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
                    stream.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
                    let mut request = Vec::new();
                    let mut buffer = [0; 4096];
                    while !request.ends_with(b"\r\n\r\n") {
                        match stream.read(&mut buffer) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => request.extend_from_slice(&buffer[..n]),
                        }
                    }
                    let request = String::from_utf8_lossy(&request);
                    let Some(path) = request.split_whitespace().nth(1) else {
                        return;
                    };
                    conn_requests.fetch_add(1, Ordering::SeqCst);
                    let Some(index) = path.trim_start_matches('/').parse::<usize>().ok() else {
                        return;
                    };
                    let Some(response) = conn_responses.lock().unwrap().get(index).cloned() else {
                        return;
                    };
                    write_response(&mut stream, response, &conn_chunks_written, &conn_stop);
                    let _ = stream.shutdown(Shutdown::Write);
                    while stream.read(&mut buffer).is_ok_and(|n| n != 0) {}
                }));
            }
            for handle in conn_handles {
                let _ = handle.join();
            }
        });
        let client = Self::build_client(addr, 4);
        Self { addr, client, responses, request_count, chunks_written, stop, task: Some(task) }
    }

    /// URL selecting one response.
    pub fn url(&self, index: usize) -> String {
        format!("http://aws-nitro-enclaves-crl.s3.amazonaws.com/{index}")
    }

    fn build_client(addr: std::net::SocketAddr, max_concurrency: usize) -> CrlClient {
        CrlClient::with_resolved_hosts(
            Duration::from_secs(10),
            max_concurrency,
            &[("aws-nitro-enclaves-crl.s3.amazonaws.com", addr)],
        )
        .unwrap()
    }

    /// Returns a [`CrlClient`] backed by this fixture's redirect-disabled client.
    pub fn crl_client(&self) -> CrlClient {
        self.client.clone()
    }

    /// Returns a [`CrlClient`] routed to this fixture with a custom concurrency limit.
    pub fn crl_client_with_concurrency(&self, max_concurrency: usize) -> CrlClient {
        Self::build_client(self.addr, max_concurrency)
    }

    /// Total number of HTTP requests received by this server.
    pub fn request_count(&self) -> usize {
        self.request_count.load(Ordering::SeqCst)
    }

    /// Total number of chunks written by [`CrlTestResponse::ChunkedStream`] responses.
    pub fn chunks_written(&self) -> usize {
        self.chunks_written.load(Ordering::SeqCst)
    }

    /// Replaces the response served at `index`.
    pub fn set_response(&self, index: usize, response: CrlTestResponse) {
        self.responses.lock().unwrap()[index] = response;
    }

    /// Successful HTTP response with a fixed body length.
    pub fn ok(body: &[u8]) -> Vec<u8> {
        let mut response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        response.extend_from_slice(body);
        response
    }
}

fn write_response(
    stream: &mut TcpStream,
    response: CrlTestResponse,
    chunks_written: &AtomicUsize,
    stop: &AtomicBool,
) {
    match response {
        CrlTestResponse::Raw(bytes) => {
            let _ = stream.write_all(&bytes);
        }
        CrlTestResponse::ChunkedStream { chunk, count } => {
            let header =
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            if stream.write_all(header).is_ok() {
                let chunk_hdr = format!("{:x}\r\n", chunk.len()).into_bytes();
                let mut ok = true;
                for _ in 0..count {
                    if stream.write_all(&chunk_hdr).is_err()
                        || stream.write_all(&chunk).is_err()
                        || stream.write_all(b"\r\n").is_err()
                    {
                        ok = false;
                        break;
                    }
                    chunks_written.fetch_add(1, Ordering::SeqCst);
                }
                if ok {
                    let _ = stream.write_all(b"0\r\n\r\n");
                }
            }
        }
        CrlTestResponse::OnRequest { callback, response } => {
            callback();
            write_response(stream, *response, chunks_written, stop);
        }
        CrlTestResponse::Gated { gate, response } => {
            if gate.enter_and_wait(stop) {
                write_response(stream, *response, chunks_written, stop);
            }
        }
    }
}

impl Drop for CrlTestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.task.take().unwrap().join().unwrap();
    }
}
