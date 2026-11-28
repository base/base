//! A raw HTTP/1.1 client that sends exactly the bytes a case asks for.
//!
//! The harness compares transport behavior (status codes, health-check short circuits, body
//! limits, content types), so it writes requests itself instead of going through a client
//! library that would add or normalize headers.

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    time::Duration,
};

use serde::{Deserialize, Serialize};

/// One HTTP request, written byte for byte.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawRequest {
    /// Request method, such as `POST`.
    pub method: String,
    /// Request target, such as `/` or `/healthz?x=1`.
    pub path: String,
    /// Headers in order. `Host` and `Connection: close` are added unless present.
    pub headers: Vec<(String, String)>,
    /// Request body. A `Content-Length` header is added for it unless one is present or
    /// `omit_length` is set.
    pub body: String,
    /// Sends the body without any `Content-Length` header.
    #[serde(default)]
    pub omit_length: bool,
}

impl RawRequest {
    /// A JSON-RPC POST of `body` with `Content-Type: application/json`.
    pub fn json_post(body: String) -> Self {
        Self {
            method: "POST".into(),
            path: "/".into(),
            headers: vec![("Content-Type".into(), "application/json".into())],
            body,
            omit_length: false,
        }
    }

    fn encode(&self, addr: SocketAddr) -> Vec<u8> {
        let has = |name: &str| self.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name));
        let mut out = format!("{} {} HTTP/1.1\r\n", self.method, self.path);
        if !has("host") {
            out.push_str(&format!("Host: {addr}\r\n"));
        }
        for (k, v) in &self.headers {
            out.push_str(&format!("{k}: {v}\r\n"));
        }
        if !(has("content-length")
            || self.omit_length
            || (self.body.is_empty() && self.method == "GET"))
        {
            out.push_str(&format!("Content-Length: {}\r\n", self.body.len()));
        }
        if !has("connection") {
            out.push_str("Connection: close\r\n");
        }
        out.push_str("\r\n");
        let mut bytes = out.into_bytes();
        bytes.extend_from_slice(self.body.as_bytes());
        bytes
    }
}

/// A parsed HTTP response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawResponse {
    /// Status code, or 0 when the connection failed or closed without a status line.
    pub status: u16,
    /// The `Content-Type` header, lowercased.
    pub content_type: Option<String>,
    /// Decoded body (chunked transfer decoded).
    pub body: String,
    /// Transport error, when the exchange failed.
    pub error: Option<String>,
}

/// Sends raw HTTP requests to one address.
#[derive(Debug, Clone, Copy)]
pub struct HttpClient {
    /// Server address.
    pub addr: SocketAddr,
    /// Connect, read and write timeout.
    pub timeout: Duration,
}

impl HttpClient {
    /// Sends `req` on a fresh connection and reads the whole response.
    pub fn send(&self, req: &RawRequest) -> RawResponse {
        match self.exchange(req) {
            Ok(r) => r,
            Err(e) => RawResponse {
                status: 0,
                content_type: None,
                body: String::new(),
                error: Some(e.to_string()),
            },
        }
    }

    fn exchange(&self, req: &RawRequest) -> std::io::Result<RawResponse> {
        let mut stream = TcpStream::connect_timeout(&self.addr, self.timeout)?;
        stream.set_read_timeout(Some(self.timeout))?;
        stream.set_write_timeout(Some(self.timeout))?;
        stream.write_all(&req.encode(self.addr))?;
        let mut buf = Vec::new();
        // A server may reset the connection after answering a request it refuses to read
        // (oversized bodies), so keep whatever arrived before the error.
        let mut chunk = [0u8; 65536];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(e) if buf.is_empty() => return Err(e),
                Err(_) => break,
            }
            if let Some(len) = Self::complete_len(&buf)
                && buf.len() >= len
            {
                break;
            }
        }
        Ok(Self::parse(&buf))
    }

    /// Returns the total length of a response with a `Content-Length`, once its headers arrived.
    fn complete_len(buf: &[u8]) -> Option<usize> {
        let end = buf.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
        let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
        let len = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))?
            .trim()
            .parse::<usize>()
            .ok()?;
        Some(end + len)
    }

    fn parse(mut buf: &[u8]) -> RawResponse {
        // Skip interim responses (`100 Continue`) before the final one.
        while buf.starts_with(b"HTTP/1.1 1") || buf.starts_with(b"HTTP/1.0 1") {
            match buf.windows(4).position(|w| w == b"\r\n\r\n") {
                Some(end) if end + 4 < buf.len() => buf = &buf[end + 4..],
                _ => break,
            }
        }
        let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
            return RawResponse {
                status: 0,
                content_type: None,
                body: String::from_utf8_lossy(buf).into_owned(),
                error: Some("no complete response head".into()),
            };
        };
        let head = String::from_utf8_lossy(&buf[..end]).into_owned();
        let mut lines = head.split("\r\n");
        let status = lines
            .next()
            .and_then(|l| l.split(' ').nth(1))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let mut content_type = None;
        let mut chunked = false;
        for l in lines {
            let Some((k, v)) = l.split_once(':') else { continue };
            let k = k.trim().to_ascii_lowercase();
            let v = v.trim().to_ascii_lowercase();
            if k == "content-type" {
                content_type = Some(v);
            } else if k == "transfer-encoding" && v.contains("chunked") {
                chunked = true;
            }
        }
        let raw = &buf[end + 4..];
        let body = if chunked { Self::dechunk(raw) } else { raw.to_vec() };
        RawResponse {
            status,
            content_type,
            body: String::from_utf8_lossy(&body).into_owned(),
            error: None,
        }
    }

    fn dechunk(mut raw: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        while let Some(pos) = raw.windows(2).position(|w| w == b"\r\n") {
            let size = std::str::from_utf8(&raw[..pos])
                .ok()
                .and_then(|s| {
                    usize::from_str_radix(s.split(';').next().unwrap_or("").trim(), 16).ok()
                })
                .unwrap_or(0);
            raw = &raw[pos + 2..];
            if size == 0 || raw.len() < size {
                out.extend_from_slice(&raw[..size.min(raw.len())]);
                break;
            }
            out.extend_from_slice(&raw[..size]);
            raw = raw.get(size + 2..).unwrap_or_default();
        }
        out
    }
}
