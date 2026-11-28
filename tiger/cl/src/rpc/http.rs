//! The HTTP/1.1 side of base-consensus's RPC server: hyper's request parsing, then the tower
//! stack base-consensus puts in front of jsonrpsee (a request timeout, the `GET /` health probe,
//! the `GET /healthz` proxy), then jsonrpsee's HTTP checks. One thread per connection, at most
//! `--rpc.max-concurrent` connections; further connections wait to be accepted, as requests
//! wait for base-consensus's concurrency limit.

use std::{
    io::{self, BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use super::jsonrpc::{self, INTERNAL_ERROR, MAX_SIZE, PARSE_ERROR, Params, Service};

/// hyper's default limit on a request head (its read buffer).
const MAX_HEAD: usize = 8192 + 4096 * 100;
/// hyper's limit on the number of request headers.
const MAX_HEADERS: usize = 100;
/// How long a keep-alive connection may sit idle before a request head arrives.
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// How many leading bytes jsonrpsee looks at for the first `{` or `[` of a body.
const MAX_LEADING_WHITESPACE: usize = 128;

const JSON: &str = "application/json; charset=utf-8";
const TEXT: &str = "text/plain";

/// A parsed request head.
#[derive(Debug)]
pub(super) struct Head {
    /// The method, case-sensitive.
    pub(super) method: String,
    /// The request target as sent.
    pub(super) target: String,
    /// Whether the request is HTTP/1.1 (else HTTP/1.0).
    pub(super) http11: bool,
    /// The headers, names lowercased, in order.
    pub(super) headers: Vec<(String, String)>,
}

impl Head {
    /// Every value of header `name`.
    pub(super) fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.headers.iter().filter(move |(n, _)| n == name).map(|(_, v)| v.as_str())
    }

    /// The first value of header `name`.
    pub(super) fn first<'a>(&'a self, name: &'a str) -> Option<&'a str> {
        self.all(name).next()
    }

    /// The `Content-Length` jsonrpsee reads: the only value of the header, as a u32.
    fn content_length_u32(&self) -> Option<u32> {
        let mut values = self.all("content-length");
        let value = values.next()?;
        if values.next().is_some() {
            return None;
        }
        value.parse().ok()
    }

    /// The path and query of the target (origin or absolute form).
    fn path_and_query(&self) -> (&str, Option<&str>) {
        let mut target = self.target.as_str();
        if let Some(rest) = target.strip_prefix("http://").or_else(|| target.strip_prefix("https://")) {
            target = rest.find('/').map_or("/", |i| &rest[i..]);
        }
        match target.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (target, None),
        }
    }

    /// Whether `header` lists `token` (case-insensitive, comma-separated).
    fn lists(&self, header: &str, token: &str) -> bool {
        self.all(header).any(|value| value.split(',').any(|item| item.trim().eq_ignore_ascii_case(token)))
    }

    /// A WebSocket upgrade, which base-consensus's HTTP-only server denies.
    fn is_upgrade(&self) -> bool {
        self.lists("connection", "upgrade") && self.lists("upgrade", "websocket")
    }
}

/// How a message body is framed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Framing {
    /// `Content-Length` bytes (0 when neither header is present).
    Length(u64),
    /// `Transfer-Encoding: chunked`.
    Chunked,
}

/// Why a head could not be read.
#[derive(Debug)]
pub(super) enum HeadError {
    /// The connection closed or failed; nothing to answer.
    Io,
    /// Malformed: hyper answers 400.
    Malformed,
    /// Over hyper's size or header count limit: hyper answers 431.
    TooLarge,
}

impl From<io::Error> for HeadError {
    fn from(_: io::Error) -> Self {
        Self::Io
    }
}

/// Reads one line (LF or CRLF terminated) of at most `budget` bytes, failing as soon as the bytes
/// read so far can no longer start a valid line, as httparse does.
fn read_line(reader: &mut impl BufRead, budget: &mut usize, valid_prefix: fn(&[u8]) -> bool) -> Result<Vec<u8>, HeadError> {
    let mut line = Vec::new();
    loop {
        let byte = *reader.fill_buf()?.first().ok_or(HeadError::Io)?;
        reader.consume(1);
        *budget = budget.checked_sub(1).ok_or(HeadError::TooLarge)?;
        if byte == b'\n' {
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Ok(line);
        }
        line.push(byte);
        if byte != b'\r' && !valid_prefix(&line) {
            return Err(HeadError::Malformed);
        }
    }
}

const fn is_tchar(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~')
}

/// Whether `line` can start `METHOD SP target SP HTTP/1.x`.
fn request_line_prefix(line: &[u8]) -> bool {
    let mut parts = line.splitn(3, |&b| b == b' ');
    let method = parts.next().unwrap_or_default();
    if !method.iter().all(|&b| is_tchar(b)) {
        return false;
    }
    let Some(target) = parts.next() else { return true };
    if method.is_empty() || !target.iter().all(|&b| b > 0x20 && b != 0x7f) {
        return false;
    }
    let Some(version) = parts.next() else { return true };
    !target.is_empty()
        && version.len() <= 8
        && version.iter().zip(b"HTTP/1.").all(|(a, b)| a == b)
        && version.get(7).is_none_or(|digit| matches!(digit, b'0' | b'1'))
}

/// Whether `line` can start `name: value`.
fn header_prefix(line: &[u8]) -> bool {
    match line.iter().position(|&b| b == b':') {
        None => line.iter().all(|&b| is_tchar(b)),
        Some(colon) => {
            colon > 0
                && line[..colon].iter().all(|&b| is_tchar(b))
                && line[colon + 1..].iter().all(|&b| b == b'\t' || (b >= 0x20 && b != 0x7f))
        }
    }
}

/// A message's start line and headers (names lowercased, in order).
pub(super) type RawHead = (String, Vec<(String, String)>);

/// Reads a start line and headers, as httparse reads them; a response's status line is not
/// checked. `Ok(None)` is a clean close before any byte of a new message.
pub(super) fn read_head(reader: &mut impl BufRead, request: bool) -> Result<Option<RawHead>, HeadError> {
    let mut budget = MAX_HEAD;
    let start_line: fn(&[u8]) -> bool = if request { request_line_prefix } else { |_| true };
    let start = loop {
        if reader.fill_buf()?.is_empty() {
            return Ok(None);
        }
        let line = read_line(reader, &mut budget, start_line)?;
        if !line.is_empty() {
            break String::from_utf8(line).map_err(|_| HeadError::Malformed)?;
        }
    };
    let mut headers = Vec::new();
    loop {
        let line = read_line(reader, &mut budget, header_prefix)?;
        if line.is_empty() {
            break;
        }
        if headers.len() == MAX_HEADERS {
            return Err(HeadError::TooLarge);
        }
        let line = String::from_utf8_lossy(&line);
        let Some((name, value)) = line.split_once(':') else { return Err(HeadError::Malformed) };
        headers.push((name.to_ascii_lowercase(), value.trim_matches([' ', '\t']).to_owned()));
    }
    Ok(Some((start, headers)))
}

/// The body framing of a message with `headers`, as hyper decides it; `None` is malformed.
pub(super) fn framing(headers: &[(String, String)]) -> Option<Framing> {
    let encodings: Vec<&str> =
        headers.iter().filter(|(n, _)| n == "transfer-encoding").flat_map(|(_, v)| v.split(',')).collect();
    if let Some(last) = encodings.last() {
        return last.trim().eq_ignore_ascii_case("chunked").then_some(Framing::Chunked);
    }
    let mut length = None;
    for (_, value) in headers.iter().filter(|(n, _)| n == "content-length") {
        if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let value: u64 = value.parse().ok()?;
        if length.is_some_and(|length| length != value) {
            return None;
        }
        length = Some(value);
    }
    Some(Framing::Length(length.unwrap_or(0)))
}

/// Why a body could not be read.
#[derive(Debug)]
pub(super) enum BodyError {
    /// Longer than the limit.
    TooLarge,
    /// A read failed, timed out or hit malformed chunking.
    Stream(io::Error),
}

/// Whether `line` can start a chunk size line: 1 to 16 hex digits, optional spaces or tabs, then
/// an optional `;` extension.
fn chunk_size_prefix(line: &[u8]) -> bool {
    let digits = line.iter().take_while(|b| b.is_ascii_hexdigit()).count();
    let rest = &line[digits..];
    let rest = &rest[rest.iter().take_while(|&&b| b == b' ' || b == b'\t').count()..];
    (1..=16).contains(&digits) && rest.first().is_none_or(|&b| b == b';')
}

/// Appends `length` body bytes to `body`, failing with [`BodyError::TooLarge`] once more than
/// `limit` bytes have arrived (not before, as hyper's limited body only fails on data it read).
fn read_into(reader: &mut impl BufRead, body: &mut Vec<u8>, length: u64, limit: usize) -> Result<(), BodyError> {
    let room = (limit - body.len()) as u64;
    let start = body.len();
    body.resize(start + length.min(room + 1) as usize, 0);
    reader.read_exact(&mut body[start..]).map_err(BodyError::Stream)?;
    if length > room {
        return Err(BodyError::TooLarge);
    }
    Ok(())
}

/// Reads a body of at most `limit` bytes. Returns it and the length of its first frame (the
/// first chunk of a chunked body), which jsonrpsee scans for leading whitespace.
pub(super) fn read_body(reader: &mut impl BufRead, framing: Framing, limit: usize) -> Result<(Vec<u8>, usize), BodyError> {
    let mut body = Vec::new();
    let Framing::Chunked = framing else {
        let Framing::Length(length) = framing else { unreachable!() };
        read_into(reader, &mut body, length, limit)?;
        let first = body.len();
        return Ok((body, first));
    };
    let malformed = || BodyError::Stream(io::ErrorKind::InvalidData.into());
    let mut first = None;
    loop {
        let mut budget = MAX_HEAD;
        let line = read_line(reader, &mut budget, chunk_size_prefix).map_err(|_| malformed())?;
        let digits = line.iter().take_while(|b| b.is_ascii_hexdigit()).count();
        let size = std::str::from_utf8(&line[..digits]).ok().and_then(|hex| u64::from_str_radix(hex, 16).ok());
        let size = size.ok_or_else(malformed)?;
        if size == 0 {
            // Trailers, up to the empty line.
            while !read_line(reader, &mut budget, header_prefix).map_err(|_| malformed())?.is_empty() {}
            return Ok((body, first.unwrap_or(0)));
        }
        read_into(reader, &mut body, size, limit)?;
        first.get_or_insert(body.len());
        let mut crlf = [0; 2];
        reader.read_exact(&mut crlf).map_err(BodyError::Stream)?;
        if crlf != *b"\r\n" {
            return Err(malformed());
        }
    }
}

/// A response to write.
#[derive(Debug)]
struct Response {
    status: u16,
    content_type: Option<&'static str>,
    body: Vec<u8>,
}

impl Response {
    fn new(status: u16, content_type: Option<&'static str>, body: impl Into<Vec<u8>>) -> Self {
        Self { status, content_type, body: body.into() }
    }
}

const fn reason(status: u16) -> &'static str {
    match status {
        100 => "Continue",
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        431 => "Request Header Fields Too Large",
        _ => "Internal Server Error",
    }
}

fn write_response(writer: &mut TcpStream, response: &Response, head_only: bool, close: bool) -> io::Result<()> {
    let mut out = format!("HTTP/1.1 {} {}\r\n", response.status, reason(response.status));
    if let Some(content_type) = response.content_type {
        out.push_str(&format!("content-type: {content_type}\r\n"));
    }
    out.push_str(&format!("content-length: {}\r\n", response.body.len()));
    if close {
        out.push_str("connection: close\r\n");
    }
    out.push_str("\r\n");
    let mut bytes = out.into_bytes();
    if !head_only {
        bytes.extend_from_slice(&response.body);
    }
    writer.write_all(&bytes)?;
    writer.flush()
}

/// The server's settings.
#[derive(Debug, Clone, Copy)]
pub(super) struct Limits {
    /// Most connections served at once.
    pub(super) max_connections: usize,
    /// base-consensus's `--rpc.timeout`: how long a request may take once its head is read.
    pub(super) timeout: Duration,
}

/// Accepts connections on `listener` until `stop` is set and a connection wakes the acceptor.
pub(super) fn spawn_acceptor(
    listener: TcpListener,
    service: Arc<dyn Service + Send + Sync>,
    limits: Limits,
    stop: Arc<AtomicBool>,
) -> io::Result<thread::JoinHandle<()>> {
    assert!(limits.max_connections > 0);
    let active = Arc::new((Mutex::new(0usize), Condvar::new()));
    thread::Builder::new().name("cl-rpc".into()).spawn(move || {
        for stream in listener.incoming() {
            if stop.load(Ordering::Acquire) {
                return;
            }
            let Ok(stream) = stream else { continue };
            {
                let (count, freed) = &*active;
                let mut count = count.lock().expect("connection count lock");
                while *count >= limits.max_connections {
                    count = freed.wait(count).expect("connection count lock");
                }
                *count += 1;
            }
            let (service, released) = (Arc::clone(&service), Arc::clone(&active));
            let spawned = thread::Builder::new().name("cl-rpc-conn".into()).spawn(move || {
                let _ = connection(&*service, stream, limits.timeout);
                let (count, freed) = &*released;
                *count.lock().expect("connection count lock") -= 1;
                freed.notify_one();
            });
            if spawned.is_err() {
                eprintln!("tiger-cl: rpc: could not spawn a connection thread");
                let (count, _) = &*active;
                *count.lock().expect("connection count lock") -= 1;
            }
        }
    })
}

fn connection(service: &dyn Service, stream: TcpStream, timeout: Duration) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    loop {
        reader.get_ref().set_read_timeout(Some(IDLE_TIMEOUT))?;
        let (start, headers) = match read_head(&mut reader, true) {
            Ok(Some(head)) => head,
            Ok(None) | Err(HeadError::Io) => return Ok(()),
            Err(HeadError::Malformed) => return write_response(&mut writer, &Response::new(400, None, ""), false, true),
            Err(HeadError::TooLarge) => return write_response(&mut writer, &Response::new(431, None, ""), false, true),
        };
        let deadline = Instant::now() + timeout;
        let mut parts = start.split(' ');
        let (Some(method), Some(target), Some(version), None) = (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return write_response(&mut writer, &Response::new(400, None, ""), false, true);
        };
        let http11 = match version {
            "HTTP/1.1" => true,
            "HTTP/1.0" => false,
            _ => return write_response(&mut writer, &Response::new(400, None, ""), false, true),
        };
        let Some(framing) = framing(&headers) else {
            return write_response(&mut writer, &Response::new(400, None, ""), false, true);
        };
        let head = Head { method: method.to_owned(), target: target.to_owned(), http11, headers };
        let mut keep_alive = if http11 { !head.lists("connection", "close") } else { head.lists("connection", "keep-alive") };
        let (response, consumed) = respond(service, &head, framing, &mut reader, &mut writer, deadline)?;
        if !consumed && framing != Framing::Length(0) {
            // hyper drains an unread body from what it has already read, and closes the
            // connection when that is not all of it.
            match framing {
                Framing::Length(length) if reader.buffer().len() as u64 >= length => reader.consume(length as usize),
                _ => keep_alive = false,
            }
        }
        write_response(&mut writer, &response, head.method == "HEAD", !keep_alive)?;
        if !keep_alive {
            return Ok(());
        }
    }
}

/// Answers one request; also returns whether its body was read.
fn respond(
    service: &dyn Service,
    head: &Head,
    framing: Framing,
    reader: &mut BufReader<TcpStream>,
    writer: &mut TcpStream,
    deadline: Instant,
) -> io::Result<(Response, bool)> {
    let (path, query) = head.path_and_query();
    // base-health's `EthHealthCheckLayer`: an empty `GET /` answers 200 with no body.
    let content_length = head.first("content-length").map_or(0, |value| value.parse::<i64>().unwrap_or(-1));
    if head.method == "GET" && path == "/" && query.is_none_or(str::is_empty) && content_length == 0 {
        return Ok((Response::new(200, None, ""), false));
    }
    // jsonrpsee's `ProxyGetRequestLayer`: `GET /healthz` calls `healthz` and answers its result,
    // or the error of the call it made, as a bare error object with status 500.
    if head.method == "GET" && path == "/healthz" {
        let error = if head.is_upgrade() {
            jsonrpc::RpcError::code(INTERNAL_ERROR).to_json()
        } else if head.content_length_u32().is_some_and(|length| length as usize > MAX_SIZE) {
            r#"{"code":-32007,"message":"Request is too big","data":"Exceeded max limit of 10485760"}"#.into()
        } else {
            return Ok(match service.call("healthz", Params::new(None)) {
                Ok(result) => (Response::new(200, Some(JSON), result), false),
                Err(error) => (Response::new(500, Some(JSON), error.to_json()), false),
            });
        };
        return Ok((Response::new(500, Some(JSON), error), false));
    }
    // jsonrpsee's HTTP transport.
    if head.is_upgrade() {
        return Ok((Response::new(403, Some(TEXT), ""), false));
    }
    if head.method != "POST" {
        let body = "Used HTTP Method is not allowed. POST is required\n";
        return Ok((Response::new(405, Some(TEXT), body), false));
    }
    if !head.first("content-type").is_some_and(is_json) {
        let body = "Supplied content type is not allowed. Content-Type: application/json is required\n";
        return Ok((Response::new(415, Some(TEXT), body), false));
    }
    if head.content_length_u32().is_some_and(|length| length as usize > MAX_SIZE) {
        return Ok((Response::new(413, Some(JSON), jsonrpc::too_large()), false));
    }
    if head.http11 && head.first("expect").is_some_and(|value| value.eq_ignore_ascii_case("100-continue")) {
        writer.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
    }
    let remaining = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(1));
    reader.get_ref().set_read_timeout(Some(remaining))?;
    let (body, first) = match read_body(reader, framing, MAX_SIZE) {
        Ok(body) => body,
        Err(BodyError::Stream(error)) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
            // tower-http's timeout: 408 with an empty body.
            return Ok((Response::new(408, None, ""), false));
        }
        // A read error, including the length limit hit while streaming, is jsonrpsee's
        // internal error.
        Err(_) => return Ok((Response::new(500, Some(JSON), jsonrpc::null_id_error(INTERNAL_ERROR)), false)),
    };
    let leading = &body[..first.min(MAX_LEADING_WHITESPACE)];
    let Some(start) = leading.iter().position(|b| !b.is_ascii_whitespace()) else {
        return Ok((Response::new(400, Some(JSON), jsonrpc::null_id_error(PARSE_ERROR)), true));
    };
    let single = match body[start] {
        b'{' => true,
        b'[' => false,
        _ => return Ok((Response::new(400, Some(JSON), jsonrpc::null_id_error(PARSE_ERROR)), true)),
    };
    let reply = jsonrpc::handle(service, &body[start..], single);
    Ok((Response::new(200, Some(JSON), reply), true))
}

/// The content types jsonrpsee accepts.
fn is_json(content_type: &str) -> bool {
    [
        "application/json",
        "application/json; charset=utf-8",
        "application/json;charset=utf-8",
        "application/json-rpc",
        "application/json-rpc;charset=utf-8",
        "application/json-rpc; charset=utf-8",
    ]
    .iter()
    .any(|accepted| content_type.eq_ignore_ascii_case(accepted))
}
