//! A minimal HTTP/1.1 client for the L1 execution and beacon APIs: plain or TLS (rustls with the
//! `ring` provider, the Mozilla roots and a post-quantum hybrid key exchange), keep-alive
//! connections reused across requests, and a deadline on every request. Copied from the node
//! package's upstream client and simplified; this crate must not depend on the node package.

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpStream, ToSocketAddrs},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use libcrux_ml_kem::mlkem768::{self, MlKem768Ciphertext, MlKem768PrivateKey};
use ring::rand::{SecureRandom, SystemRandom};
use rustls::{
    NamedGroup,
    crypto::{ActiveKeyExchange, SharedSecret, SupportedKxGroup},
};

/// The largest response read (a JSON-RPC batch of L1 blocks with their receipts is tens of MiB).
const MAX_RESPONSE_BYTES: usize = 512 * 1024 * 1024;
/// The longest status or header line read.
const MAX_HEADER_LINE: usize = 8 * 1024;
/// Idle connections kept per endpoint.
const MAX_IDLE_CONNECTIONS: usize = 8;

/// An HTTP endpoint (`http://` or `https://host[:port][/path]`) with a pool of keep-alive
/// connections. Clones share the pool.
#[derive(Clone)]
pub(crate) struct Http {
    host: String,
    port: u16,
    /// The URL's path, without a trailing slash (empty for the root).
    path: String,
    tls: Option<Arc<rustls::ClientConfig>>,
    timeout: Duration,
    idle: Arc<Mutex<Vec<Connection>>>,
}

impl std::fmt::Debug for Http {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let scheme = if self.tls.is_some() { "https" } else { "http" };
        write!(f, "Http({scheme}://{}:{}{})", self.host, self.port, self.path)
    }
}

/// A socket whose reads end at `until`, so a reply that trickles in cannot hold a request past its
/// deadline. `until` is set again for every request on a reused connection.
struct Deadline {
    until: Instant,
    stream: TcpStream,
}

impl Read for Deadline {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "request deadline passed"));
        }
        self.stream.set_read_timeout(Some(left))?;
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

/// One open connection, buffered for reading (the buffer outlives a request: it may hold nothing
/// else, since a response is read exactly to its end).
enum Connection {
    Plain(BufReader<Deadline>),
    Tls(Box<BufReader<rustls::StreamOwned<rustls::ClientConnection, Deadline>>>),
}

impl Connection {
    fn set_deadline(&mut self, until: Instant) {
        match self {
            Self::Plain(reader) => reader.get_mut().until = until,
            Self::Tls(reader) => reader.get_mut().sock.until = until,
        }
    }

    fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        match self {
            Self::Plain(reader) => {
                reader.get_mut().write_all(bytes)?;
                reader.get_mut().flush()
            }
            Self::Tls(reader) => {
                reader.get_mut().write_all(bytes)?;
                reader.get_mut().flush()
            }
        }
    }

    fn reader(&mut self) -> &mut dyn BufRead {
        match self {
            Self::Plain(reader) => reader,
            Self::Tls(reader) => reader.as_mut(),
        }
    }
}

/// An HTTP response: the status code and the body.
#[derive(Debug)]
pub(crate) struct Response {
    /// The status code, such as 200.
    pub(crate) status: u16,
    /// The whole body.
    pub(crate) body: Vec<u8>,
}

impl Http {
    /// Parses `url`, which must be `http://` or `https://host[:port][/path]`. Every request
    /// takes at most `timeout`, connect to last byte.
    pub(crate) fn new(url: &str, timeout: Duration) -> Result<Self, String> {
        let (rest, tls) = match (url.strip_prefix("http://"), url.strip_prefix("https://")) {
            (Some(rest), _) => (rest, false),
            (None, Some(rest)) => (rest, true),
            (None, None) => return Err(format!("{url}: only http:// and https:// are supported")),
        };
        let (authority, path) = match rest.find('/') {
            Some(index) => (&rest[..index], rest[index..].trim_end_matches('/')),
            None => (rest, ""),
        };
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) => {
                (host, port.parse::<u16>().map_err(|error| format!("{url}: port: {error}"))?)
            }
            None => (authority, if tls { 443 } else { 80 }),
        };
        if host.is_empty() {
            return Err(format!("{url}: no host"));
        }
        let tls = if tls { Some(tls_config().map_err(|error| format!("{url}: tls: {error}"))?) } else { None };
        Ok(Self {
            host: host.to_owned(),
            port,
            path: path.to_owned(),
            tls,
            timeout,
            idle: Arc::new(Mutex::new(Vec::new())),
        })
    }

    /// POSTs a JSON `body` to the URL's path.
    pub(crate) fn post_json(&self, body: &[u8]) -> std::io::Result<Response> {
        self.request("POST", "", Some(body))
    }

    /// GETs `path_and_query` below the URL's path, such as `/eth/v1/beacon/genesis`.
    pub(crate) fn get(&self, path_and_query: &str) -> std::io::Result<Response> {
        self.request("GET", path_and_query, None)
    }

    fn request(&self, method: &str, suffix: &str, body: Option<&[u8]>) -> std::io::Result<Response> {
        let mut head = format!(
            "{method} {}{suffix} HTTP/1.1\r\nHost: {}\r\nUser-Agent: base-tiger\r\n",
            if self.path.is_empty() && suffix.is_empty() { "/" } else { &self.path },
            self.host,
        );
        if let Some(body) = body {
            head.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                body.len()
            ));
        }
        head.push_str("\r\n");
        let mut bytes = head.into_bytes();
        bytes.extend_from_slice(body.unwrap_or_default());

        let until = Instant::now() + self.timeout;
        // A pooled connection the server has closed in the meantime fails on first use: the
        // request is a read, so it is sent once more on a fresh connection.
        let pooled = self.idle.lock().expect("idle connections").pop();
        if let Some(mut connection) = pooled {
            connection.set_deadline(until);
            if let Ok(response) = self.exchange(connection, &bytes) {
                return Ok(response);
            }
        }
        let connection = self.connect(until)?;
        self.exchange(connection, &bytes)
    }

    fn exchange(&self, mut connection: Connection, request: &[u8]) -> std::io::Result<Response> {
        connection.write_all(request)?;
        let (status, keep_alive, body) = read_response(connection.reader(), MAX_RESPONSE_BYTES)?;
        if keep_alive {
            let mut idle = self.idle.lock().expect("idle connections");
            if idle.len() < MAX_IDLE_CONNECTIONS {
                idle.push(connection);
            }
        }
        Ok(Response { status, body })
    }

    fn connect(&self, until: Instant) -> std::io::Result<Connection> {
        let address = (self.host.as_str(), self.port)
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| std::io::Error::other(format!("{} does not resolve", self.host)))?;
        let stream = TcpStream::connect_timeout(&address, self.timeout)?;
        stream.set_write_timeout(Some(self.timeout))?;
        stream.set_nodelay(true)?;
        let socket = Deadline { until, stream };
        Ok(match &self.tls {
            None => Connection::Plain(BufReader::with_capacity(64 * 1024, socket)),
            Some(config) => {
                let name = rustls::pki_types::ServerName::try_from(self.host.clone())
                    .map_err(std::io::Error::other)?;
                let connection = rustls::ClientConnection::new(Arc::clone(config), name)
                    .map_err(std::io::Error::other)?;
                Connection::Tls(Box::new(BufReader::with_capacity(
                    64 * 1024,
                    rustls::StreamOwned::new(connection, socket),
                )))
            }
        })
    }
}

/// The TLS client configuration for `https://` endpoints (the L1 APIs, an RPC forward target, a
/// stateless upstream): rustls with the `ring` provider, verifying against the Mozilla roots, and
/// the post-quantum hybrid [`X25519MlKem768`] as the preferred key exchange.
pub fn tls_config() -> Result<Arc<rustls::ClientConfig>, rustls::Error> {
    let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    let mut provider = rustls::crypto::ring::default_provider();
    provider.kx_groups.insert(0, &X25519MlKem768);
    let builder = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()?;
    Ok(Arc::new(builder.with_root_certificates(roots).with_no_client_auth()))
}

/// TLS 1.3's `X25519MLKEM768` key exchange (RFC 10024): ML-KEM-768 and X25519 together, so a
/// recorded session stays secret unless both break. It is the hybrid public endpoints serve. The
/// ClientHello also carries a plain X25519 share, so a server without it costs no extra round trip.
#[derive(Debug)]
pub struct X25519MlKem768;

/// An ML-KEM-768 ciphertext, the first part of the server's `X25519MLKEM768` share.
const MLKEM768_CIPHERTEXT_LEN: usize = 1088;

impl SupportedKxGroup for X25519MlKem768 {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, rustls::Error> {
        let mut seed = [0u8; 64];
        SystemRandom::new().fill(&mut seed).map_err(|_| rustls::Error::FailedToGetRandomBytes)?;
        let (private, public) = mlkem768::generate_key_pair(seed).into_parts();
        let x25519 = rustls::crypto::ring::kx_group::X25519.start()?;
        let mut share = public.as_slice().to_vec();
        share.extend_from_slice(x25519.pub_key());
        Ok(Box::new(HybridExchange { private, x25519, share }))
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }

    fn usable_for_version(&self, version: rustls::ProtocolVersion) -> bool {
        version == rustls::ProtocolVersion::TLSv1_3
    }
}

/// A started `X25519MLKEM768` exchange: the ML-KEM decapsulation key, the X25519 exchange, and
/// the client's share (encapsulation key, then X25519 key).
struct HybridExchange {
    private: MlKem768PrivateKey,
    x25519: Box<dyn ActiveKeyExchange>,
    share: Vec<u8>,
}

impl ActiveKeyExchange for HybridExchange {
    /// The server's share is the ML-KEM ciphertext and its X25519 key; the secret is the ML-KEM
    /// shared secret followed by the X25519 one.
    fn complete(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, rustls::Error> {
        let invalid = || rustls::Error::PeerMisbehaved(rustls::PeerMisbehaved::InvalidKeyShare);
        if peer.len() != MLKEM768_CIPHERTEXT_LEN + 32 {
            return Err(invalid());
        }
        let (ciphertext, x25519) = peer.split_at(MLKEM768_CIPHERTEXT_LEN);
        let ciphertext = MlKem768Ciphertext::try_from(ciphertext).map_err(|_| invalid())?;
        let mut secret = mlkem768::decapsulate(&self.private, &ciphertext).to_vec();
        secret.extend_from_slice(self.x25519.complete(x25519)?.secret_bytes());
        Ok(SharedSecret::from(secret))
    }

    fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
        Some((NamedGroup::X25519, self.x25519.pub_key()))
    }

    fn complete_hybrid_component(
        self: Box<Self>,
        peer: &[u8],
    ) -> Result<SharedSecret, rustls::Error> {
        self.x25519.complete(peer)
    }

    fn pub_key(&self) -> &[u8] {
        &self.share
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }
}

/// Reads an HTTP/1.1 response: its status code, whether the connection stays open after it, and
/// its body, which may be at most `max` bytes (whole, chunked, or to the end of the stream).
fn read_response(reader: &mut dyn BufRead, max: usize) -> std::io::Result<(u16, bool, Vec<u8>)> {
    fn read_line(reader: &mut dyn BufRead, line: &mut String) -> std::io::Result<()> {
        line.clear();
        match reader.take(MAX_HEADER_LINE as u64).read_line(line)? {
            0 => Err(std::io::Error::other("connection closed")),
            _ => Ok(()),
        }
    }
    let mut line = String::new();
    read_line(reader, &mut line)?;
    let status = line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| std::io::Error::other(format!("bad status line {:?}", line.trim())))?;
    let (mut length, mut chunked, mut keep_alive) = (None, false, true);
    loop {
        read_line(reader, &mut line)?;
        let header = line.trim_end();
        if header.is_empty() {
            break;
        }
        let Some((name, value)) = header.split_once(':') else { continue };
        let (name, value) = (name.trim(), value.trim());
        if name.eq_ignore_ascii_case("content-length") {
            length = Some(value.parse::<usize>().map_err(std::io::Error::other)?);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            chunked = value.eq_ignore_ascii_case("chunked");
        } else if name.eq_ignore_ascii_case("connection") {
            keep_alive = !value.eq_ignore_ascii_case("close");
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
                // Trailers, then the empty line that ends the message.
                loop {
                    read_line(reader, &mut line)?;
                    if line.trim_end().is_empty() {
                        break;
                    }
                }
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
        // Delimited by the end of the stream: the connection cannot carry another request.
        reader.take(max as u64).read_to_end(&mut body)?;
        keep_alive = false;
    }
    Ok((status, keep_alive, body))
}

#[cfg(test)]
mod tests {
    use std::{io::Cursor, net::TcpListener, thread};

    use super::*;

    #[test]
    fn reads_chunked_and_sized_bodies_back_to_back() {
        let wire = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x=y\r\nde\r\n0\r\n\r\n\
HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\n\r\nno";
        let mut reader = Cursor::new(&wire[..]);
        let (status, keep_alive, body) = read_response(&mut reader, 1024).unwrap();
        assert_eq!((status, keep_alive, body.as_slice()), (200, true, &b"abcde"[..]));
        let (status, keep_alive, body) = read_response(&mut reader, 1024).unwrap();
        assert_eq!((status, keep_alive, body.as_slice()), (404, true, &b"no"[..]));
        assert!(read_response(&mut Cursor::new(&wire[..]), 4).is_err(), "over the limit");
    }

    /// A server that answers two requests on one connection and then closes it: the client reuses
    /// the connection, and after the close sends the third request on a new one.
    #[test]
    fn reuses_connections_and_reconnects_after_close() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let mut accepted = 0;
            for stream in listener.incoming().take(2) {
                accepted += 1;
                let stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut writer = stream;
                for _ in 0..2 {
                    let mut line = String::new();
                    let mut length = 0;
                    loop {
                        line.clear();
                        if reader.read_line(&mut line).unwrap() == 0 {
                            return accepted;
                        }
                        if let Some(value) = line.strip_prefix("Content-Length: ") {
                            length = value.trim().parse().unwrap();
                        }
                        if line == "\r\n" {
                            break;
                        }
                    }
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).unwrap();
                    write!(writer, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len())
                        .unwrap();
                    writer.write_all(&body).unwrap();
                }
            }
            accepted
        });
        let http = Http::new(&format!("http://127.0.0.1:{port}"), Duration::from_secs(5)).unwrap();
        for body in [&b"one"[..], b"two", b"three"] {
            assert_eq!(http.post_json(body).unwrap().body, body);
        }
        drop(http);
        assert_eq!(server.join().unwrap(), 2, "two connections for three requests");
    }
}
