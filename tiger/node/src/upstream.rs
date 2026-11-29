//! The upstream base-reth JSON-RPC endpoint a stateless node reads what it does not hold: the
//! start block, and an execution witness for each block whose state is not all local.
//!
//! The client speaks HTTP/1.1 (one request per connection), plain or over TLS (rustls, Mozilla
//! roots). Every answer is verified (witness and proof nodes by hash against tiger's own state
//! roots, blocks by hash), so the channel adds no trust; TLS keeps an endpoint's key private.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    io::{BufRead, BufReader, Read, Write},
    net::{TcpStream, ToSocketAddrs},
    sync::{Arc, Condvar, Mutex, mpsc},
    thread,
    time::Duration,
};

use alloy_primitives::{Address, B256, Bytes, U256};
use alloy_rlp::Decodable;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[cfg(feature = "tp2p")]
use crate::WitnessSource;

/// How long one upstream request may take, connect to last byte (a full mainnet block's witness
/// takes the upstream up to about 15 s).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Witness requests in flight at once: generating one takes the upstream seconds for a full
/// mainnet block, and it serves many in parallel. The most `--stateless.witness-window` takes.
pub const WITNESS_WORKERS: usize = 64;
/// A witness fetch slower than this is logged.
const SLOW_WITNESS: Duration = Duration::from_secs(10);
/// How often, and how many times, a witness is asked again while the upstream does not have its
/// block yet (10 s in all): a tip block reaches the upstream about when it reaches this node.
const UNKNOWN_BLOCK_POLL: Duration = Duration::from_millis(50);
const UNKNOWN_BLOCK_POLLS: usize = 200;
/// Fetches of one block's witness before its import fails.
const MAX_WITNESS_ATTEMPTS: usize = 3;
/// Fetched witnesses kept until taken; older ones (of blocks that never came) are dropped.
const MAX_READY_WITNESSES: usize = 512;

/// The largest upstream response read (a witness of a full mainnet block is a few megabytes).
const MAX_RESPONSE_BYTES: usize = 256 * 1024 * 1024;
/// The longest response status or header line read.
const MAX_HEADER_LINE: usize = 8 * 1024;

/// An execution witness as base-reth's `debug_executionWitness` returns it.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ExecutionWitness {
    /// Trie nodes (RLP) the block reads and its root computation needs.
    pub state: Vec<Bytes>,
    /// Bytecodes the block runs.
    pub codes: Vec<Bytes>,
    /// Preimages of the accounts (20 bytes) and storage slots (32 bytes) the block read.
    #[serde(default)]
    pub keys: Vec<Bytes>,
    /// Ancestor headers (RLP) back to the oldest block hash the block reads.
    #[serde(default)]
    pub headers: Vec<Bytes>,
}

impl ExecutionWitness {
    /// The bytes its nodes, codes, keys and headers hold.
    pub fn size(&self) -> usize {
        [&self.state, &self.codes, &self.keys, &self.headers].iter().flat_map(|list| list.iter()).map(|bytes| bytes.len()).sum()
    }
}

/// An upstream JSON-RPC endpoint (`http://` or `https://host:port/path`).
#[derive(Debug, Clone)]
pub struct Upstream {
    host: String,
    port: u16,
    path: String,
    /// TLS settings for an `https://` endpoint, which the Mozilla root certificates verify.
    tls: Option<Arc<rustls::ClientConfig>>,
}

/// A connection to the upstream, plain or TLS.
trait Connection: Read + Write {}
impl<T: Read + Write> Connection for T {}

/// A socket whose reads end at `until`: each read waits at most the time left, so a reply that
/// trickles in cannot hold a request past its deadline.
struct Deadline {
    until: std::time::Instant,
    socket: TcpStream,
    stream: TcpStream,
}

impl Read for Deadline {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let left = self.until.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "upstream request deadline passed"));
        }
        self.socket.set_read_timeout(Some(left))?;
        self.stream.read(buf)
    }
}

impl Write for Deadline {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.stream.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

impl Upstream {
    /// Parses `url`, which must be `http://` or `https://host[:port][/path]`.
    pub fn new(url: &str) -> Result<Self, String> {
        let (rest, tls) = match (url.strip_prefix("http://"), url.strip_prefix("https://")) {
            (Some(rest), _) => (rest, false),
            (None, Some(rest)) => (rest, true),
            (None, None) => {
                return Err(format!("upstream {url}: only http:// and https:// are supported"));
            }
        };
        let (authority, path) = match rest.find('/') {
            Some(index) => (&rest[..index], &rest[index..]),
            None => (rest, "/"),
        };
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) => (
                host,
                port.parse::<u16>().map_err(|error| format!("upstream {url}: port: {error}"))?,
            ),
            None => (authority, if tls { 443 } else { 80 }),
        };
        if host.is_empty() {
            return Err(format!("upstream {url}: no host"));
        }
        let tls = tls.then(|| {
            let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map(|builder| {
                    Arc::new(builder.with_root_certificates(roots).with_no_client_auth())
                })
                .map_err(|error| format!("upstream {url}: tls: {error}"))
        });
        Ok(Self { host: host.to_owned(), port, path: path.to_owned(), tls: tls.transpose()? })
    }

    /// Calls `method` with `params` and returns its result.
    pub fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }).to_string();
        let response = self.post(&body).map_err(|error| format!("upstream {method}: {error}"))?;
        let mut reply: Value =
            serde_json::from_slice(&response).map_err(|error| format!("upstream {method}: reply: {error}"))?;
        if let Some(error) = reply.get("error") {
            return Err(format!("upstream {method}: {error}"));
        }
        Ok(reply["result"].take())
    }

    /// Calls every `(method, params)` in one JSON-RPC batch; results in the same order.
    pub fn call_batch(&self, calls: &[(&str, Value)]) -> Result<Vec<Value>, String> {
        let batch: Vec<Value> = calls
            .iter()
            .enumerate()
            .map(|(id, (method, params))| json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .collect();
        let response = self
            .post(&Value::Array(batch).to_string())
            .map_err(|error| format!("upstream batch: {error}"))?;
        let replies: Vec<Value> = serde_json::from_slice(&response)
            .map_err(|error| format!("upstream batch: reply: {error}"))?;
        let mut results = vec![Value::Null; calls.len()];
        let mut answered = 0;
        for mut reply in replies {
            let id = reply["id"]
                .as_u64()
                .and_then(|id| usize::try_from(id).ok())
                .filter(|id| *id < calls.len());
            let Some(id) = id else {
                return Err("upstream batch: reply with an unknown id".into());
            };
            if let Some(error) = reply.get("error") {
                return Err(format!("upstream {}: {error}", calls[id].0));
            }
            results[id] = reply["result"].take();
            answered += 1;
        }
        if answered != calls.len() {
            return Err("upstream batch: missing replies".into());
        }
        Ok(results)
    }

    /// The trie nodes proving `keys` (accounts with storage slots) and the code of `codes`
    /// (accounts), at block `block`, from `eth_getProof` and `eth_getCode` in one batch. Nothing
    /// in them is trusted: the caller keeps only the nodes that link by hash to the block's state
    /// root and the code that hashes to a known code hash.
    pub fn proofs(
        &self,
        block: B256,
        keys: &[(Address, Vec<U256>)],
        codes: &[Address],
    ) -> Result<(Vec<Bytes>, Vec<Bytes>), String> {
        let mut calls = Vec::with_capacity(keys.len() + codes.len());
        for (address, slots) in keys {
            let slots: Vec<B256> = slots.iter().map(|slot| B256::from(*slot)).collect();
            calls.push(("eth_getProof", json!([address, slots, block])));
        }
        for address in codes {
            calls.push(("eth_getCode", json!([address, block])));
        }
        let results = self.call_batch(&calls)?;
        let mut nodes = Vec::new();
        let bytes = |value: &Value| {
            serde_json::from_value::<Bytes>(value.clone()).map_err(|error| error.to_string())
        };
        for result in &results[..keys.len()] {
            for node in result["accountProof"].as_array().into_iter().flatten() {
                nodes.push(bytes(node)?);
            }
            for storage in result["storageProof"].as_array().into_iter().flatten() {
                for node in storage["proof"].as_array().into_iter().flatten() {
                    nodes.push(bytes(node)?);
                }
            }
        }
        let codes = results[keys.len()..].iter().map(bytes).collect::<Result<Vec<_>, _>>()?;
        Ok((nodes, codes))
    }

    /// The execution witness of block `hash` (number `number`). By number it is the witness of
    /// the upstream's canonical block at `number`, which may be another block (it then fails
    /// verification against tiger's roots); `by_hash` asks for `hash` itself, which base-reth
    /// serves several times slower (no proofs-history index), falling back to the number when the
    /// upstream lacks the method.
    pub fn execution_witness(
        &self,
        hash: B256,
        number: u64,
        by_hash: bool,
    ) -> Result<ExecutionWitness, String> {
        let by_number = || self.call("debug_executionWitness", json!([format!("{number:#x}")]));
        let result =
            match by_hash.then(|| self.call("debug_executionWitnessByBlockHash", json!([hash]))) {
                None => by_number()?,
                Some(Ok(result)) => result,
                // Only an upstream without the method falls back to the block number: one that
                // lacks the block (a reorged-out branch) would answer for another block.
                Some(Err(error)) if error.contains("-32601") => by_number()?,
                Some(Err(error)) => return Err(error),
            };
        serde_json::from_value(result)
            .map_err(|error| format!("upstream debug_executionWitness: {error}"))
    }

    /// The keys canonical block `number` reads and deletes, from the upstream's
    /// `prestateTracer`. Only a hint of which keys to prove: a reorged block's keys differ, and
    /// every value comes from proofs instead.
    pub fn block_keys(&self, number: u64) -> Result<BlockKeys, String> {
        let block = format!("{number:#x}");
        let reads = json!({ "tracer": "prestateTracer", "tracerConfig": { "disableCode": true } });
        let diff = json!({ "tracer": "prestateTracer", "tracerConfig": { "diffMode": true, "disableCode": true } });
        let traces = self.call_batch(&[
            ("debug_traceBlockByNumber", json!([block, reads])),
            ("debug_traceBlockByNumber", json!([block, diff])),
        ])?;
        let parse = |address: &String| {
            address.parse::<Address>().map_err(|error| format!("prestate account: {error}"))
        };
        let slots = |account: &Value| {
            account["storage"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(slot, _)| {
                    slot.parse::<U256>().map_err(|error| format!("prestate slot: {error}"))
                })
                .collect::<Result<BTreeSet<U256>, String>>()
        };
        let mut keys = BlockKeys::default();
        for trace in traces[0].as_array().into_iter().flatten() {
            for (address, account) in trace["result"].as_object().into_iter().flatten() {
                keys.read.entry(parse(address)?).or_default().extend(slots(account)?);
            }
        }
        // In diff mode a slot set to zero is in `pre` but not `post`, and so is a deleted account.
        for trace in traces[1].as_array().into_iter().flatten() {
            let post = &trace["result"]["post"];
            for (address, account) in trace["result"]["pre"].as_object().into_iter().flatten() {
                let after = &post[address.as_str()];
                let kept = slots(after)?;
                let deleted: BTreeSet<U256> = slots(account)?.difference(&kept).copied().collect();
                if after.is_null() || !deleted.is_empty() {
                    keys.deleted.entry(parse(address)?).or_default().extend(deleted);
                }
            }
        }
        Ok(keys)
    }

    /// The RLP of canonical block `block` (a number or tag) and its receipts (EIP-2718). The
    /// receipts are fetched by the block's hash: a tag such as `latest` may move on between the
    /// two calls.
    pub fn raw_block(&self, block: &str) -> Result<(Bytes, Vec<Bytes>), String> {
        let block_rlp: Bytes = serde_json::from_value(self.call("debug_getRawBlock", json!([block]))?)
            .map_err(|error| format!("upstream debug_getRawBlock: {error}"))?;
        let mut fields = &block_rlp[..];
        alloy_rlp::Header::decode(&mut fields).map_err(|error| format!("upstream block: {error}"))?;
        let hash = alloy_consensus::Header::decode(&mut fields).map_err(|error| format!("upstream block header: {error}"))?.hash_slow();
        let receipts: Vec<Bytes> = serde_json::from_value(self.call("debug_getRawReceipts", json!([hash]))?)
            .map_err(|error| format!("upstream debug_getRawReceipts: {error}"))?;
        Ok((block_rlp, receipts))
    }

    fn post(&self, body: &str) -> std::io::Result<Vec<u8>> {
        let address = (self.host.as_str(), self.port)
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| std::io::Error::other("host does not resolve"))?;
        let until = std::time::Instant::now() + REQUEST_TIMEOUT;
        let tcp = TcpStream::connect_timeout(&address, REQUEST_TIMEOUT)?;
        tcp.set_write_timeout(Some(REQUEST_TIMEOUT))?;
        let tcp = Deadline { until, socket: tcp.try_clone()?, stream: tcp };
        let mut stream: Box<dyn Connection> = match &self.tls {
            None => Box::new(tcp),
            Some(config) => {
                let name = rustls::pki_types::ServerName::try_from(self.host.clone())
                    .map_err(std::io::Error::other)?;
                let connection = rustls::ClientConnection::new(Arc::clone(config), name)
                    .map_err(std::io::Error::other)?;
                Box::new(rustls::StreamOwned::new(connection, tcp))
            }
        };
        write!(
            stream,
            "POST {} HTTP/1.1\r\nHost: {}:{}\r\nUser-Agent: base-tiger\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            self.path,
            self.host,
            self.port,
            body.len()
        )?;
        stream.flush()?;
        let (status, body) = read_response(&mut BufReader::new(stream), MAX_RESPONSE_BYTES)?;
        if status.split_whitespace().nth(1) != Some("200") {
            return Err(std::io::Error::other(format!("HTTP status {status}")));
        }
        Ok(body)
    }
}

/// Reads an HTTP/1.1 response: its status line (trimmed) and its body, which may be at most
/// `max` bytes (whole, chunked, or to the end of the stream).
pub(crate) fn read_response(reader: &mut impl BufRead, max: usize) -> std::io::Result<(String, Vec<u8>)> {
    fn read_line(reader: &mut impl BufRead, line: &mut String) -> std::io::Result<()> {
        line.clear();
        match reader.take(MAX_HEADER_LINE as u64).read_line(line)? {
            0 => Err(std::io::Error::other("connection closed")),
            _ => Ok(()),
        }
    }
    let mut line = String::new();
    read_line(reader, &mut line)?;
    let status = line.trim().to_owned();
    let (mut length, mut chunked) = (None, false);
    loop {
        read_line(reader, &mut line)?;
        let header = line.trim_end();
        if header.is_empty() {
            break;
        }
        let Some((name, value)) = header.split_once(':') else { continue };
        let value = value.trim();
        if name.trim().eq_ignore_ascii_case("content-length") {
            length = Some(value.parse::<usize>().map_err(std::io::Error::other)?);
        } else if name.trim().eq_ignore_ascii_case("transfer-encoding") && value.eq_ignore_ascii_case("chunked") {
            chunked = true;
        }
    }
    let too_large = || std::io::Error::other("response too large");
    let mut body = Vec::new();
    if chunked {
        loop {
            read_line(reader, &mut line)?;
            let size = usize::from_str_radix(line.trim().split(';').next().unwrap_or("0"), 16)
                .map_err(std::io::Error::other)?;
            if size == 0 {
                break;
            }
            if body.len() + size > max {
                return Err(too_large());
            }
            let start = body.len();
            body.resize(start + size, 0);
            reader.read_exact(&mut body[start..])?;
            read_line(reader, &mut line)?;
        }
    } else if let Some(length) = length {
        if length > max {
            return Err(too_large());
        }
        body.resize(length, 0);
        reader.read_exact(&mut body)?;
    } else {
        reader.take(max as u64).read_to_end(&mut body)?;
    }
    Ok((status, body))
}

/// The accounts and storage slots a block reads, and the accounts it deletes (with no slots) and
/// the slots it sets to zero.
#[derive(Debug, Default)]
pub struct BlockKeys {
    /// Read keys.
    pub read: BTreeMap<Address, BTreeSet<U256>>,
    /// Deleted keys.
    pub deleted: BTreeMap<Address, BTreeSet<U256>>,
}

/// Execution witnesses fetched ahead from the upstream, many at a time, so a stateless node keeps
/// up although each witness takes the upstream seconds to generate.
#[derive(Debug)]
pub struct Witnesses {
    jobs: Mutex<mpsc::Sender<(B256, u64, bool)>>,
    shared: Arc<(Mutex<WitnessSlots>, Condvar)>,
    window: Arc<std::sync::atomic::AtomicUsize>,
}

/// Fetched and in-flight witnesses, by block hash.
#[derive(Debug, Default)]
struct WitnessSlots {
    ready: HashMap<B256, Result<ExecutionWitness, String>>,
    order: VecDeque<B256>,
    inflight: HashSet<B256>,
    /// Blocks whose witness by number did not verify: fetched by hash instead.
    by_hash: HashSet<B256>,
    /// Failed fetches by block (a timeout under load), for [`Witnesses::retry_failed`].
    failures: HashMap<B256, usize>,
    /// Blocks whose witness was taken lately, oldest first: a late prefetch of one (behind the
    /// import) fetches nothing.
    taken: VecDeque<B256>,
    /// Blocks whose witnesses the import wants next, in import order ([`Witnesses::want`]): a
    /// fetch worker that finishes starts the next of them, so the window stays full while the
    /// import is busy elsewhere (committing a batch, or waiting for one slow witness).
    wanted: VecDeque<(B256, u64)>,
}

impl WitnessSlots {
    /// Takes the next wanted blocks into flight, up to `window` fetches, returning their jobs.
    fn fill(&mut self, window: usize) -> Vec<(B256, u64, bool)> {
        let mut jobs = Vec::new();
        while self.inflight.len() < window {
            let Some((hash, number)) = self.wanted.pop_front() else { break };
            if self.ready.contains_key(&hash) || self.taken.contains(&hash) || !self.inflight.insert(hash) {
                continue;
            }
            jobs.push((hash, number, self.by_hash.contains(&hash)));
        }
        jobs
    }
}

/// Where witnesses come from: the upstream RPC, or with feature `tp2p` tiger peers first.
#[cfg(not(feature = "tp2p"))]
type WitnessSource = Upstream;

impl Witnesses {
    /// Starts the fetch workers for `upstream`.
    pub fn new(upstream: &WitnessSource) -> Self {
        let (sender, receiver) = mpsc::channel::<(B256, u64, bool)>();
        let receiver = Arc::new(Mutex::new(receiver));
        let shared = Arc::new((Mutex::new(WitnessSlots::default()), Condvar::new()));
        let window = Arc::new(std::sync::atomic::AtomicUsize::new(crate::Node::WITNESS_WINDOW));
        for _ in 0..WITNESS_WORKERS {
            let (upstream, receiver, shared) = (upstream.clone(), Arc::clone(&receiver), Arc::clone(&shared));
            let (jobs, window) = (sender.clone(), Arc::clone(&window));
            thread::spawn(move || {
                loop {
                    let job = receiver.lock().expect("witness jobs").recv();
                    let Ok((hash, number, by_hash)) = job else { return };
                    let started = std::time::Instant::now();
                    let mut witness = upstream.execution_witness(hash, number, by_hash);
                    // A block prefetched before the upstream imported it: asked again shortly,
                    // rather than spending one of the import's attempts. (By hash, a block the
                    // upstream lacks may be a reorged-out one that never comes.)
                    for _ in 0..UNKNOWN_BLOCK_POLLS {
                        if by_hash || !witness.as_ref().is_err_and(|error| error.contains("-32001")) {
                            break;
                        }
                        thread::sleep(UNKNOWN_BLOCK_POLL);
                        witness = upstream.execution_witness(hash, number, by_hash);
                    }
                    let took = started.elapsed();
                    if let Err(error) = &witness {
                        eprintln!("tiger: witness of block {number} {hash} (by hash: {by_hash}) failed after {took:?}: {error}");
                    } else if took > SLOW_WITNESS {
                        eprintln!("tiger: witness of block {number} {hash} (by hash: {by_hash}) took {took:?}");
                    }
                    let (slots, ready) = &*shared;
                    let mut slots = slots.lock().expect("witness slots");
                    slots.inflight.remove(&hash);
                    slots.ready.insert(hash, witness);
                    slots.order.push_back(hash);
                    while slots.order.len() > MAX_READY_WITNESSES {
                        let oldest = slots.order.pop_front().expect("over capacity");
                        slots.ready.remove(&oldest);
                    }
                    let next = slots.fill(window.load(std::sync::atomic::Ordering::Relaxed));
                    drop(slots);
                    ready.notify_all();
                    for job in next {
                        let _ = jobs.send(job);
                    }
                }
            });
        }
        Self { jobs: Mutex::new(sender), shared, window }
    }

    /// Starts fetching the witness of block `hash` (number `number`) unless it is fetched or on
    /// its way, or [`Self::window`] fetches are in flight (a prefetch, asked again as the import
    /// moves on).
    pub fn request(&self, hash: B256, number: u64) {
        if self.shared.0.lock().expect("witness slots").taken.contains(&hash) {
            return;
        }
        self.send(hash, number, self.window());
    }

    /// Makes `blocks` (in import order) the blocks whose witnesses are fetched next, replacing
    /// the ones wanted before, and starts fetching them up to [`Self::window`] in flight; each
    /// finished fetch then starts the next, without waiting for the caller.
    pub fn want(&self, blocks: impl Iterator<Item = (B256, u64)>) {
        let mut slots = self.shared.0.lock().expect("witness slots");
        slots.wanted.clear();
        slots.wanted.extend(blocks);
        let jobs = slots.fill(self.window());
        drop(slots);
        let sender = self.jobs.lock().expect("witness jobs");
        for job in jobs {
            let _ = sender.send(job);
        }
    }

    /// Blocks whose witnesses are fetched at once ahead of the import
    /// (`--stateless.witness-window`).
    pub fn window(&self) -> usize {
        self.window.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Sets [`Self::window`], at most [`WITNESS_WORKERS`].
    pub fn set_window(&self, blocks: usize) {
        self.window.store(blocks.clamp(1, WITNESS_WORKERS), std::sync::atomic::Ordering::Relaxed);
    }

    fn send(&self, hash: B256, number: u64, max_inflight: usize) {
        let mut slots = self.shared.0.lock().expect("witness slots");
        if slots.ready.contains_key(&hash) || slots.inflight.len() >= max_inflight || !slots.inflight.insert(hash) {
            return;
        }
        let by_hash = slots.by_hash.contains(&hash);
        drop(slots);
        let _ = self.jobs.lock().expect("witness jobs").send((hash, number, by_hash));
    }

    /// Fetches the witness of block `hash` again, by hash, after the one by number did not
    /// verify. Returns false when it was already fetched by hash.
    pub fn retry_by_hash(&self, hash: B256, number: u64) -> bool {
        if !self.shared.0.lock().expect("witness slots").by_hash.insert(hash) {
            return false;
        }
        self.send(hash, number, usize::MAX);
        true
    }

    /// Fetches the witness of block `hash` again after a fetch failed, unless it failed
    /// [`MAX_WITNESS_ATTEMPTS`] times: one slow witness then costs one block's wait, not the
    /// sync round. Returns whether it is fetched again.
    pub fn retry_failed(&self, hash: B256, number: u64) -> bool {
        let mut slots = self.shared.0.lock().expect("witness slots");
        let failures = slots.failures.entry(hash).or_default();
        *failures += 1;
        if *failures >= MAX_WITNESS_ATTEMPTS {
            return false;
        }
        drop(slots);
        self.send(hash, number, usize::MAX);
        true
    }

    /// Whether the witness of block `hash` has arrived or is on its way.
    pub fn pending(&self, hash: &B256) -> bool {
        let slots = self.shared.0.lock().expect("witness slots");
        slots.ready.contains_key(hash) || slots.inflight.contains(hash)
    }

    /// Whether the witness of block `hash` has arrived (not a failed fetch).
    pub fn ready(&self, hash: &B256) -> bool {
        self.shared.0.lock().expect("witness slots").ready.get(hash).is_some_and(Result::is_ok)
    }

    /// The fetched witness of block `hash`, removed, if it has arrived.
    pub fn take(&self, hash: &B256) -> Option<Result<ExecutionWitness, String>> {
        let mut slots = self.shared.0.lock().expect("witness slots");
        let witness = slots.ready.remove(hash)?;
        slots.order.retain(|other| other != hash);
        slots.taken.push_back(*hash);
        if slots.taken.len() > MAX_READY_WITNESSES {
            slots.taken.pop_front();
        }
        Some(witness)
    }

    /// Forgets that block `hash` is fetched by hash (once its block is imported or rejected).
    pub fn forget(&self, hash: &B256) {
        let mut slots = self.shared.0.lock().expect("witness slots");
        slots.by_hash.remove(hash);
        slots.failures.remove(hash);
    }

    /// Requests the witness of block `hash` and waits until it has arrived (it stays for
    /// [`Self::take`]), at most `timeout`. Returns whether it arrived.
    pub fn wait(&self, hash: B256, number: u64, timeout: Duration) -> bool {
        // The block being imported is fetched whatever the window holds.
        self.send(hash, number, usize::MAX);
        let (slots, ready) = &*self.shared;
        let slots = slots.lock().expect("witness slots");
        let (slots, _) = ready
            .wait_timeout_while(slots, timeout, |slots| !slots.ready.contains_key(&hash))
            .expect("witness slots");
        slots.ready.contains_key(&hash)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
    };

    use alloy_primitives::Bytes;
    use alloy_rlp::Encodable;
    use serde_json::{Value, json};

    use super::Upstream;

    /// `latest` moves on between `debug_getRawBlock` and `debug_getRawReceipts` (an upstream
    /// behind a slow tunnel): the receipts must be those of the block fetched, by its hash.
    #[test]
    fn raw_block_fetches_the_receipts_of_the_block_it_fetched() {
        let header = alloy_consensus::Header { number: 7, ..Default::default() };
        let hash = header.hash_slow();
        let mut payload = Vec::new();
        header.encode(&mut payload);
        payload.extend_from_slice(&[0xc0, 0xc0]);
        let mut block = Vec::new();
        alloy_rlp::Header { list: true, payload_length: payload.len() }.encode(&mut block);
        block.extend_from_slice(&payload);
        let block = Bytes::from(block);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let served = block.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().take(2) {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        length = value.trim().parse().unwrap();
                    }
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let request: Value = serde_json::from_slice(&body).unwrap();
                let result = match request["method"].as_str().unwrap() {
                    "debug_getRawBlock" => json!(served),
                    // Block 7's receipts by its hash; by `latest`, those of the block after it.
                    _ if request["params"][0] == json!(hash) => json!(["0x07"]),
                    _ => json!(["0x08"]),
                };
                let response = json!({ "jsonrpc": "2.0", "id": request["id"], "result": result }).to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                    response.len()
                )
                .unwrap();
            }
        });

        let upstream = Upstream::new(&format!("http://{address}")).unwrap();
        let (fetched, receipts) = upstream.raw_block("latest").unwrap();
        assert_eq!(fetched, block);
        assert_eq!(receipts, vec![Bytes::from_static(&[0x07])]);
    }

    /// The fetch workers keep the window full from the wanted blocks on their own: one call to
    /// `want` fetches every block, two at a time, with nothing asking again (eagle's a14: while
    /// the import committed a batch, finished fetches left the window empty).
    #[cfg(not(feature = "tp2p"))]
    #[test]
    fn wanted_witnesses_are_fetched_without_asking_again() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let busy = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let most = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (served_busy, served_most) = (std::sync::Arc::clone(&busy), std::sync::Arc::clone(&most));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (busy, most) = (std::sync::Arc::clone(&served_busy), std::sync::Arc::clone(&served_most));
                std::thread::spawn(move || {
                    let mut stream = stream.unwrap();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut length = 0;
                    loop {
                        let mut line = String::new();
                        reader.read_line(&mut line).unwrap();
                        if let Some((name, value)) = line.split_once(':')
                            && name.eq_ignore_ascii_case("content-length")
                        {
                            length = value.trim().parse().unwrap();
                        }
                        if line == "\r\n" {
                            break;
                        }
                    }
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).unwrap();
                    let request: Value = serde_json::from_slice(&body).unwrap();
                    let now = busy.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    most.fetch_max(now, std::sync::atomic::Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    busy.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                    let result = json!({ "state": [], "codes": [], "keys": [], "headers": [] });
                    let response = json!({ "jsonrpc": "2.0", "id": request["id"], "result": result }).to_string();
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                        response.len()
                    )
                    .unwrap();
                });
            }
        });

        let witnesses = super::Witnesses::new(&Upstream::new(&format!("http://{address}")).unwrap());
        witnesses.set_window(2);
        let blocks: Vec<(alloy_primitives::B256, u64)> =
            (1..=12u64).map(|n| (alloy_primitives::B256::with_last_byte(n as u8), n)).collect();
        witnesses.want(blocks.iter().copied());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !blocks.iter().all(|(hash, _)| witnesses.ready(hash)) {
            assert!(std::time::Instant::now() < deadline, "not every wanted witness arrived");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(most.load(std::sync::atomic::Ordering::SeqCst), 2, "the window holds two in flight");
    }
}
