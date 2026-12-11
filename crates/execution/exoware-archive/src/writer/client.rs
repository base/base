//! Ring-only `rustls` HTTP/2 client for upstream full-node export servers.
//!
//! Enforces T7/T10 transport security: rejects embedded URL credentials, requires `https://` for
//! non-loopback hosts unless `allow_insecure_http` is set, supports custom PEM root CAs, disables
//! HTTP redirects, sends `Authorization: Bearer` tokens, and bounds response reads incrementally.

use std::{
    fmt,
    net::IpAddr,
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

use base_archive::ArchiveError;
use bytes::Bytes;
use http::{
    Method, StatusCode,
    header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue},
};
use reqwest::Url;
use tracing::warn;

use super::{MAX_EXPORT_CONNECTIONS_PER_NODE, RemoteBlockSourceOptions};
use crate::{CONTENT_TYPE_BINARY, EXPORT_TOKEN_ENV, ExowareStore, MAX_ERROR_BODY_BYTES, WireError};

/// Balanced pool of HTTP/2 `reqwest` clients talking to one upstream full node's read-only export
/// server, enforcing HTTPS on non-loopback URLs, redirect refusal, redacted errors, Bearer auth,
/// and streaming response byte bounds.
pub struct ExportHttpClient {
    /// Normalized base URL without trailing slash.
    pub base_url: String,
    /// Independent HTTP/2 clients rotated round-robin to prevent head-of-line blocking.
    pub clients: Vec<reqwest::Client>,
    /// Round-robin selector.
    pub next: AtomicUsize,
    /// Pre-validated `Authorization: Bearer <token>` header, if configured.
    pub auth_header: Option<HeaderValue>,
    /// Client-side response body cap enforced while streaming chunks.
    pub max_response_bytes: usize,
}

impl fmt::Debug for ExportHttpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExportHttpClient")
            .field("connections", &self.clients.len())
            .field("auth_enabled", &self.auth_header.is_some())
            .field("max_response_bytes", &self.max_response_bytes)
            .finish_non_exhaustive()
    }
}

impl ExportHttpClient {
    /// Connects a balanced HTTP/2 client pool to an upstream export server `url`.
    pub fn connect(url: &str, options: &RemoteBlockSourceOptions) -> Result<Self, ArchiveError> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let parsed = Url::parse(url).map_err(|err| ArchiveError::InvalidConfig {
            reason: format!(
                "invalid upstream export URL: {}",
                ExowareStore::redact_userinfo(&err.to_string())
            ),
        })?;
        let scheme = parsed.scheme();
        if scheme != "http" && scheme != "https" {
            return Err(ArchiveError::InvalidConfig {
                reason: format!(
                    "unsupported upstream export URL scheme {scheme:?}; expected http or https"
                ),
            });
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(ArchiveError::InvalidConfig {
                reason: format!(
                    "upstream export URL must not embed credentials; set {EXPORT_TOKEN_ENV} instead"
                ),
            });
        }
        if scheme == "http" && !Self::is_loopback_host(parsed.host_str()) {
            if !options.allow_insecure_http {
                return Err(ArchiveError::InvalidConfig {
                    reason: "plaintext http:// is only allowed for loopback hosts; use https:// or pass --allow-insecure-http for an encrypted private tunnel".to_string(),
                });
            }
            warn!(
                "connecting over plaintext http:// to a non-loopback upstream export host; ensure transport is protected by an encrypted tunnel"
            );
        }
        let auth_header =
            match options.auth_token.as_ref() {
                None => None,
                Some(token) => {
                    let header = HeaderValue::from_str(&format!("Bearer {}", token.expose()))
                        .map_err(|_| ArchiveError::InvalidConfig {
                            reason: "upstream export auth token contains invalid HTTP header bytes"
                                .to_string(),
                        })?;
                    Some(header)
                }
            };
        let ca_certs = match &options.ca_cert_pem {
            Some(pem) => reqwest::Certificate::from_pem_bundle(pem).map_err(|err| {
                ArchiveError::InvalidConfig { reason: format!("invalid CA certificate: {err}") }
            })?,
            None => Vec::new(),
        };
        let connections = options.connections_per_node.clamp(1, MAX_EXPORT_CONNECTIONS_PER_NODE);
        let mut clients = Vec::with_capacity(connections);
        for _ in 0..connections {
            let mut builder = reqwest::Client::builder()
                // Never follow redirects from an untrusted server (prevents SSRF and Bearer
                // credential leakage to third-party targets).
                .redirect(reqwest::redirect::Policy::none())
                .http2_adaptive_window(true)
                .http2_keep_alive_interval(Some(Duration::from_secs(30)))
                .http2_keep_alive_while_idle(true);
            if scheme == "http" {
                builder = builder.http2_prior_knowledge();
            }
            for cert in &ca_certs {
                builder = builder.add_root_certificate(cert.clone());
            }
            let client = builder.build().map_err(|err| {
                ArchiveError::store("connect", ExowareStore::redact_userinfo(&err.to_string()))
            })?;
            clients.push(client);
        }
        let base_url = url.trim_end_matches('/').to_string();
        Ok(Self {
            base_url,
            clients,
            next: AtomicUsize::new(0),
            auth_header,
            max_response_bytes: options.max_response_bytes.max(1),
        })
    }

    /// Whether `host` refers to the local loopback interface (`localhost`, `127.0.0.0/8`, or `::1`).
    pub fn is_loopback_host(host: Option<&str>) -> bool {
        let Some(host) = host else {
            return false;
        };
        if host.eq_ignore_ascii_case("localhost") {
            return true;
        }
        let trimmed = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
        trimmed.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
    }

    /// Reads a response body incrementally, failing immediately with
    /// [`ArchiveError::LimitExceeded`] if total bytes exceed `limit`.
    async fn read_bounded_body(
        mut response: reqwest::Response,
        limit: usize,
    ) -> Result<Bytes, ArchiveError> {
        if let Some(declared) = response.content_length()
            && declared > limit as u64
        {
            return Err(ArchiveError::LimitExceeded {
                reason: format!(
                    "upstream response declares {declared} bytes, exceeding {limit}-byte limit"
                ),
            });
        }
        let capacity = response
            .content_length()
            .and_then(|len| usize::try_from(len).ok())
            .map_or(0, |len| len.min(limit).min(1024 * 1024));
        let mut out = Vec::with_capacity(capacity);
        while let Some(chunk) = response.chunk().await.map_err(|err| {
            ArchiveError::store("export", ExowareStore::redact_userinfo(&err.to_string()))
        })? {
            if out.len().saturating_add(chunk.len()) > limit {
                return Err(ArchiveError::LimitExceeded {
                    reason: format!("upstream response exceeded {limit}-byte limit"),
                });
            }
            out.extend_from_slice(&chunk);
        }
        Ok(Bytes::from(out))
    }

    /// Sends one HTTP/2 request to `route` bounded by `deadline`.
    pub async fn call(
        &self,
        method: Method,
        route: &str,
        body: Option<Bytes>,
        deadline: Instant,
    ) -> Result<Bytes, ArchiveError> {
        let client = &self.clients[self.next.fetch_add(1, Ordering::Relaxed) % self.clients.len()];
        let endpoint = format!("{}{route}", self.base_url);
        let mut req = client.request(method, endpoint);
        if let Some(auth) = &self.auth_header {
            req = req.header(AUTHORIZATION, auth.clone());
        }
        if let Some(payload) = body {
            req = req.header(CONTENT_TYPE, CONTENT_TYPE_BINARY).body(payload);
        }
        tokio::time::timeout_at(deadline.into(), async {
            let response = req.send().await.map_err(|err| {
                ArchiveError::store("export", ExowareStore::redact_userinfo(&err.to_string()))
            })?;
            let status = response.status();
            if status == StatusCode::OK {
                return Self::read_bounded_body(response, self.max_response_bytes).await;
            }
            let err_bytes =
                Self::read_bounded_body(response, MAX_ERROR_BODY_BYTES).await.unwrap_or_default();
            if let Ok(wire_err) = WireError::decode(&err_bytes) {
                return Err(wire_err.into_archive());
            }
            if status == StatusCode::UNAUTHORIZED {
                Err(ArchiveError::store("auth", "upstream export server rejected credentials"))
            } else {
                Err(ArchiveError::store(
                    "export",
                    format!("upstream export server returned HTTP {}", status.as_u16()),
                ))
            }
        })
        .await
        .map_err(|_| ArchiveError::store("export", "upstream export request timed out"))?
    }
}
