//! Forwarding the methods the server does not serve to an execution client, as base-consensus's
//! `ExecutionForwardingLayer` does with jsonrpsee's HTTP client: params untouched, the result or
//! error returned as is, and any other failure an internal error.

use std::{
    borrow::Cow,
    fmt,
    io::{self, BufReader, Read, Write},
    net::{TcpStream, ToSocketAddrs},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use serde::{
    Deserialize, Deserializer,
    de::{self, IgnoredAny, MapAccess, Visitor},
};
use serde_json::value::RawValue;

use super::{
    http::{self, Framing},
    jsonrpc::{INTERNAL_ERROR, Id, MAX_SIZE, RpcError, TwoPointZero},
};

/// An `http://` or `https://` execution client endpoint.
pub(super) struct Forwarder {
    host: String,
    port: u16,
    /// The TLS configuration of an `https://` endpoint.
    tls: Option<Arc<rustls::ClientConfig>>,
    /// The path and query requests are posted to.
    target: String,
    /// `Basic` credentials from the URL's user info.
    authorization: Option<String>,
    timeout: Duration,
    next_id: AtomicU64,
}

/// An error object as jsonrpsee's client reads it (jsonrpsee-types `ErrorObject`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ErrorObject<'a> {
    code: i32,
    #[serde(borrow)]
    message: Cow<'a, str>,
    #[serde(borrow)]
    data: Option<Cow<'a, RawValue>>,
}

/// A response as jsonrpsee's client reads it (jsonrpsee-types `Response`): `id` required,
/// exactly one of `result` and `error`, `jsonrpc` optional but `"2.0"` when present, other
/// members ignored, duplicates rejected.
struct Response<'a> {
    id: Id<'a>,
    payload: Result<&'a RawValue, ErrorObject<'a>>,
}

impl<'de> Deserialize<'de> for Response<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ResponseVisitor;

        impl<'de> Visitor<'de> for ResponseVisitor {
            type Value = Response<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("struct Response")
            }

            fn visit_map<V: MapAccess<'de>>(self, mut map: V) -> Result<Response<'de>, V::Error> {
                let (mut jsonrpc, mut result, mut error, mut id) = (None, None, None, None);
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    match key.as_ref() {
                        "jsonrpc" if jsonrpc.is_some() => return Err(de::Error::duplicate_field("jsonrpc")),
                        "jsonrpc" => jsonrpc = Some(map.next_value::<TwoPointZero>()?),
                        "result" if result.is_some() => return Err(de::Error::duplicate_field("result")),
                        "result" => result = Some(map.next_value::<&RawValue>()?),
                        "error" if error.is_some() => return Err(de::Error::duplicate_field("error")),
                        "error" => error = Some(map.next_value::<ErrorObject<'de>>()?),
                        "id" if id.is_some() => return Err(de::Error::duplicate_field("id")),
                        "id" => id = Some(map.next_value::<Id<'de>>()?),
                        _ => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                let id = id.ok_or_else(|| de::Error::missing_field("id"))?;
                let payload = match (result, error) {
                    (Some(_), Some(_)) => return Err(de::Error::custom("result and error are mutually exclusive")),
                    (Some(result), None) => Ok(result),
                    (None, Some(error)) => Err(error),
                    (None, None) => return Err(de::Error::missing_field("result/error")),
                };
                Ok(Response { id, payload })
            }
        }

        deserializer.deserialize_struct("Response", &["jsonrpc", "result", "error", "id"], ResponseVisitor)
    }
}

impl fmt::Debug for Forwarder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let scheme = if self.tls.is_some() { "https" } else { "http" };
        write!(f, "Forwarder({scheme}://{}:{}{})", self.host, self.port, self.target)
    }
}

/// A connection to the endpoint, plain or TLS.
trait Stream: Read + Write {}

impl<T: Read + Write> Stream for T {}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let word = chunk.iter().enumerate().fold(0u32, |acc, (i, &b)| acc | (u32::from(b) << (16 - 8 * i)));
        for i in 0..4 {
            out.push(if i <= chunk.len() { ALPHABET[((word >> (18 - 6 * i)) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

impl Forwarder {
    /// A forwarder to `url`, with base-consensus's `--rpc.timeout` per request. `https://`
    /// endpoints are verified against the Mozilla roots (jsonrpsee uses the platform's store).
    pub(super) fn new(url: &str, timeout: Duration) -> Result<Self, String> {
        let flag = "--rpc.execution-forwarding-endpoint";
        let (rest, tls) = match (url.strip_prefix("http://"), url.strip_prefix("https://")) {
            (Some(rest), _) => (rest, None),
            (None, Some(rest)) => {
                (rest, Some(crate::http::tls_config().map_err(|error| format!("{flag} {url}: tls: {error}"))?))
            }
            (None, None) => return Err(format!("{flag} {url}: only http:// and https:// endpoints are supported")),
        };
        let default_port = if tls.is_some() { 443 } else { 80 };
        let (authority, target) = match rest.find(['/', '?']) {
            Some(i) if rest.as_bytes()[i] == b'/' => (&rest[..i], rest[i..].to_owned()),
            Some(i) => (&rest[..i], format!("/{}", &rest[i..])),
            None => (rest, "/".to_owned()),
        };
        let (userinfo, hostport) = match authority.rsplit_once('@') {
            Some((userinfo, hostport)) => (Some(userinfo), hostport),
            None => (None, authority),
        };
        let authorization = userinfo
            .and_then(|userinfo| userinfo.split_once(':'))
            .map(|(user, password)| format!("Basic {}", base64(format!("{user}:{password}").as_bytes())));
        let bad = || format!("{flag} {url}: bad host or port");
        let port = |text: &str| text.parse::<u16>().map_err(|_| bad());
        let (host, port) = match hostport.strip_prefix('[') {
            Some(bracketed) => match bracketed.split_once(']').ok_or_else(bad)? {
                (host, "") => (host, default_port),
                (host, rest) => (host, port(rest.strip_prefix(':').ok_or_else(bad)?)?),
            },
            None => match hostport.rsplit_once(':') {
                Some((host, text)) => (host, port(text)?),
                None => (hostport, default_port),
            },
        };
        if host.is_empty() {
            return Err(bad());
        }
        let host = host.to_owned();
        Ok(Self { host, port, tls, target, authorization, timeout, next_id: AtomicU64::new(0) })
    }

    /// Calls `method` with the raw `params` and returns the endpoint's result or error.
    pub(super) fn call(&self, method: &str, params: Option<&str>) -> Result<String, RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut request = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":{}"#, super::jsonrpc::json_string(method));
        if let Some(params) = params {
            request.push_str(r#","params":"#);
            request.push_str(params);
        }
        request.push('}');
        let failed = || RpcError::new(INTERNAL_ERROR, "forwarding to the execution client failed");
        let body = self.post(&request).map_err(|error| {
            eprintln!("tiger-cl: rpc: failed to forward to the execution client: {error}");
            failed()
        })?;
        let response = serde_json::from_slice::<Response<'_>>(&body).map_err(|_| failed())?;
        if response.id != Id::Number(id) {
            return Err(failed());
        }
        match response.payload {
            Ok(result) => Ok(result.get().to_owned()),
            Err(error) => Err(RpcError {
                code: error.code,
                message: Cow::Owned(error.message.into_owned()),
                data: error.data.map(|data| data.get().to_owned()),
            }),
        }
    }

    /// Posts `body` and returns the response body: a 2xx answer whose body starts (after
    /// whitespace in its first 128 bytes) with `{` or `[`, at most 10 MB.
    fn post(&self, body: &str) -> io::Result<Vec<u8>> {
        let deadline = Instant::now() + self.timeout;
        let address = (self.host.as_str(), self.port)
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| io::Error::other("no address"))?;
        let stream = TcpStream::connect_timeout(&address, self.timeout)?;
        stream.set_write_timeout(Some(self.timeout))?;
        let host = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        let mut head = format!(
            "POST {} HTTP/1.1\r\nhost: {host}:{}\r\ncontent-type: application/json\r\naccept: application/json\r\ncontent-length: {}\r\nconnection: close\r\n",
            self.target,
            self.port,
            body.len()
        );
        if let Some(authorization) = &self.authorization {
            head.push_str(&format!("authorization: {authorization}\r\n"));
        }
        head.push_str("\r\n");
        // A clone of the socket sets the read timeout under the TLS session.
        let socket = stream.try_clone()?;
        let mut stream: Box<dyn Stream> = match &self.tls {
            None => Box::new(stream),
            Some(config) => {
                let name = rustls::pki_types::ServerName::try_from(self.host.clone()).map_err(io::Error::other)?;
                let connection = rustls::ClientConnection::new(Arc::clone(config), name).map_err(io::Error::other)?;
                Box::new(rustls::StreamOwned::new(connection, stream))
            }
        };
        socket.set_read_timeout(Some(self.timeout))?;
        stream.write_all(head.as_bytes())?;
        stream.write_all(body.as_bytes())?;
        stream.flush()?;
        let mut reader = BufReader::new(stream);
        let remaining = || deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(1));
        loop {
            socket.set_read_timeout(Some(remaining()))?;
            let (status_line, headers) = match http::read_head(&mut reader, false) {
                Ok(Some(head)) => head,
                Ok(None) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Err(_) => return Err(io::Error::other("malformed response head")),
            };
            let status: u16 = status_line
                .split(' ')
                .nth(1)
                .and_then(|code| code.parse().ok())
                .ok_or_else(|| io::Error::other("malformed status line"))?;
            if (100..200).contains(&status) {
                continue;
            }
            if !(200..300).contains(&status) {
                return Err(io::Error::other(format!("request rejected `{status}`")));
            }
            let framing = http::framing(&headers).ok_or_else(|| io::Error::other("malformed framing"))?;
            let framing = match framing {
                // Without a length, the body runs to the end of the connection.
                Framing::Length(0) if !headers.iter().any(|(n, _)| n == "content-length") => None,
                framing => Some(framing),
            };
            let (body, first) = match framing {
                Some(framing) => http::read_body(&mut reader, framing, MAX_SIZE)
                    .map_err(|_| io::Error::other("response body too large or unreadable"))?,
                None => {
                    let mut body = Vec::new();
                    (&mut reader).take(MAX_SIZE as u64 + 1).read_to_end(&mut body)?;
                    if body.len() > MAX_SIZE {
                        return Err(io::Error::other("response body too large"));
                    }
                    let first = body.len();
                    (body, first)
                }
            };
            let leading = &body[..first.min(128)];
            return match leading.iter().position(|b| !b.is_ascii_whitespace()) {
                Some(start) if matches!(body[start], b'{' | b'[') => Ok(body[start..].to_vec()),
                _ => Err(io::Error::other("malformed response body")),
            };
        }
    }
}
