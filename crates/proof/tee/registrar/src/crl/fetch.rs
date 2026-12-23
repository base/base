//! Bounded streaming HTTP fetching and host allowlisting for AWS Nitro CRLs.

use std::{sync::Arc, time::Duration};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use url::Url;

use super::{CrlCache, CrlError, CrlErrorKind};

/// Maximum allowed CRL HTTP response body size (10 mebibytes).
pub const MAX_CRL_RESPONSE_BYTES: usize = 10 * 1024 * 1024;

const INITIAL_CRL_BUFFER_CAP: usize = 64 * 1024;
const DEFAULT_CRL_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const ROOT_CRL_HOST: &str = "aws-nitro-enclaves-crl.s3.amazonaws.com";
const ROOT_CRL_REGIONAL_PREFIX: &str = "aws-nitro-enclaves-crl.s3.";
const AMAZONAWS_SUFFIX: &str = ".amazonaws.com";

/// HTTP client for fetching AWS Nitro CRLs with redirects disabled, streaming size limits,
/// bounded check concurrency, in-memory verified caching, and cancel-safe singleflight coalescing.
#[derive(Debug, Clone)]
pub struct CrlClient {
    http_client: reqwest::Client,
    semaphore: Arc<Semaphore>,
    enforce_https: bool,
    pub(super) cache: CrlCache,
}

impl CrlClient {
    /// Builds an HTTPS-only CRL client with redirects disabled so HTTP 3xx responses cannot bypass
    /// the host allowlist, bounding concurrent CRL fetches and verifications to `max_concurrency`.
    ///
    /// Plaintext `http://` CDP URLs embedded in AWS Nitro certificates are upgraded to `https://`
    /// on the wire before sending.
    pub fn new(timeout: Duration, max_concurrency: usize) -> Result<Self, CrlError> {
        let http_client = Self::client_builder(timeout).https_only(true).build().map_err(|e| {
            CrlError::new(CrlErrorKind::Fetch, format!("failed to build CRL HTTP client: {e}"))
        })?;
        Ok(Self::from_parts(http_client, max_concurrency, true))
    }

    fn from_parts(
        http_client: reqwest::Client,
        max_concurrency: usize,
        enforce_https: bool,
    ) -> Self {
        Self {
            http_client,
            semaphore: Arc::new(Semaphore::new(max_concurrency.max(1))),
            enforce_https,
            cache: CrlCache::new(),
        }
    }

    fn client_builder(timeout: Duration) -> reqwest::ClientBuilder {
        reqwest::Client::builder()
            .connect_timeout(timeout.min(DEFAULT_CRL_CONNECT_TIMEOUT))
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
    }

    /// Builds a test CRL HTTP client using the production timeout and no-redirect policy,
    /// overriding DNS resolution for `hosts` to local fixture addresses.
    #[cfg(test)]
    pub fn with_resolved_hosts(
        timeout: Duration,
        max_concurrency: usize,
        hosts: &[(&str, std::net::SocketAddr)],
    ) -> Result<Self, CrlError> {
        let mut builder = Self::client_builder(timeout).no_proxy();
        for &(host, addr) in hosts {
            builder = builder.resolve(host, addr);
        }
        let http_client = builder.build().map_err(|e| {
            CrlError::new(CrlErrorKind::Fetch, format!("failed to build CRL HTTP client: {e}"))
        })?;
        Ok(Self::from_parts(http_client, max_concurrency, false))
    }

    /// Parses `raw` as a strict ASCII HTTP(S) URL without control characters, whitespace, or
    /// backslashes.
    pub fn parse_strict_http_url(raw: &str) -> Option<Url> {
        if !raw.bytes().all(|b| b.is_ascii_graphic() && b != b'\\') {
            return None;
        }
        Url::parse(raw).ok().filter(|u| matches!(u.scheme(), "http" | "https"))
    }

    /// Returns whether a parsed `url` uses HTTP(S) on a default port and an allowlisted AWS Nitro
    /// Root CA CRL S3 hostname (`aws-nitro-enclaves-crl.s3[.region].amazonaws.com`).
    pub fn is_allowed_url(url: &Url) -> bool {
        matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none()
            && url.domain().is_some_and(Self::is_allowed_nitro_crl_domain)
    }

    /// Returns whether `url` parses as a strict HTTP(S) URL on a default port targeting an
    /// allowlisted AWS Nitro CRL S3 hostname.
    pub fn is_allowed_host(url: &str) -> bool {
        Self::parse_strict_http_url(url).is_some_and(|u| Self::is_allowed_url(&u))
    }

    /// Selects the first allowlisted AWS Nitro CRL URL from `urls`, or returns
    /// [`CrlErrorKind::Certificate`] if `urls` is empty or [`CrlErrorKind::HostNotAllowed`] if no
    /// URL is allowlisted.
    pub fn select_crl_url(urls: &[Url]) -> Result<&Url, CrlError> {
        let Some(first) = urls.first() else {
            return Err(CrlError::new(
                CrlErrorKind::Certificate,
                "certificate has no CRL distribution point URLs",
            ));
        };
        if let Some(allowed) = urls.iter().find(|u| Self::is_allowed_url(u)) {
            return Ok(allowed);
        }
        Err(CrlError::new(
            CrlErrorKind::HostNotAllowed,
            format!("CRL fetch error: {first}: URL is not an allowlisted AWS Nitro CRL endpoint"),
        ))
    }

    /// Validates `crl_url` against the AWS Nitro Root CA CRL host allowlist and returns the
    /// `https://` transport URL used for production fetches.
    pub fn transport_url(crl_url: &Url) -> Result<Url, CrlError> {
        if !Self::is_allowed_url(crl_url) {
            return Err(Self::host_not_allowed_err(crl_url));
        }
        Ok(Self::canonical_https_url(crl_url))
    }

    pub(super) fn canonical_https_url(crl_url: &Url) -> Url {
        let mut url = crl_url.clone();
        if url.scheme() == "http" {
            let _ = url.set_scheme("https");
        }
        url
    }

    fn host_not_allowed_err(crl_url: &Url) -> CrlError {
        CrlError::new(
            CrlErrorKind::HostNotAllowed,
            format!("CRL fetch error: {crl_url}: URL is not an allowlisted AWS Nitro CRL endpoint"),
        )
    }

    pub(super) async fn acquire_permit(&self) -> Result<OwnedSemaphorePermit, CrlError> {
        Arc::clone(&self.semaphore)
            .acquire_owned()
            .await
            .map_err(|_| CrlError::new(CrlErrorKind::Internal, "CRL semaphore closed unexpectedly"))
    }

    pub(super) async fn fetch_bytes(&self, crl_url: &Url) -> Result<Vec<u8>, CrlError> {
        let fetch_url = if self.enforce_https {
            Self::transport_url(crl_url)?
        } else {
            if !Self::is_allowed_url(crl_url) {
                return Err(Self::host_not_allowed_err(crl_url));
            }
            crl_url.clone()
        };

        let mut response = self.http_client.get(fetch_url).send().await.map_err(|e| {
            CrlError::new(CrlErrorKind::Fetch, format!("CRL fetch error: {crl_url}: {e}"))
        })?;

        if !response.status().is_success() {
            return Err(CrlError::new(
                CrlErrorKind::HttpStatus,
                format!("CRL fetch error: {crl_url}: HTTP {}", response.status()),
            ));
        }

        let mut crl_bytes = match response.content_length() {
            Some(len) if len > MAX_CRL_RESPONSE_BYTES as u64 => {
                return Err(CrlError::new(
                    CrlErrorKind::ResponseTooLarge,
                    format!(
                        "CRL fetch error: {crl_url}: response too large ({len} bytes, max {MAX_CRL_RESPONSE_BYTES})"
                    ),
                ));
            }
            Some(len) => Vec::with_capacity((len as usize).min(INITIAL_CRL_BUFFER_CAP)),
            None => Vec::new(),
        };

        while let Some(chunk) = response.chunk().await.map_err(|e| {
            CrlError::new(
                CrlErrorKind::Fetch,
                format!("CRL fetch error: {crl_url}: failed to read body: {e}"),
            )
        })? {
            let new_len = crl_bytes.len().saturating_add(chunk.len());
            if new_len > MAX_CRL_RESPONSE_BYTES {
                return Err(CrlError::new(
                    CrlErrorKind::ResponseTooLarge,
                    format!(
                        "CRL fetch error: {crl_url}: response too large ({new_len} bytes, max {MAX_CRL_RESPONSE_BYTES})"
                    ),
                ));
            }
            crl_bytes.extend_from_slice(&chunk);
        }

        Ok(crl_bytes)
    }
    fn is_allowed_nitro_crl_domain(host: &str) -> bool {
        if host == ROOT_CRL_HOST {
            return true;
        }
        if let Some(rest) = host.strip_prefix(ROOT_CRL_REGIONAL_PREFIX)
            && let Some(region) = rest.strip_suffix(AMAZONAWS_SUFFIX)
            && Self::is_valid_aws_region_label(region)
        {
            return true;
        }
        false
    }

    fn is_valid_aws_region_label(region: &str) -> bool {
        let bytes = region.as_bytes();
        if bytes.is_empty()
            || !bytes[0].is_ascii_lowercase()
            || !bytes[bytes.len() - 1].is_ascii_alphanumeric()
        {
            return false;
        }
        let mut has_hyphen = false;
        let mut prev_hyphen = false;
        for &b in bytes {
            if b == b'-' {
                if prev_hyphen {
                    return false;
                }
                has_hyphen = true;
                prev_hyphen = true;
            } else if b.is_ascii_lowercase() || b.is_ascii_digit() {
                prev_hyphen = false;
            } else {
                return false;
            }
        }
        has_hyphen
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crl_host_allowlist_check() {
        for (url, expected) in [
            (
                "http://aws-nitro-enclaves-crl.s3.amazonaws.com/crl/ab4960cc-7d63-42bd-9e9f-59338cb67f84.crl",
                true,
            ),
            (
                "http://aws-nitro-enclaves-crl.s3.us-east-1.amazonaws.com/crl/ab4960cc-7d63-42bd-9e9f-59338cb67f84.crl",
                true,
            ),
            // Regional CA CRL buckets return HTTP 403 AccessDenied on live certs and are not allowlisted.
            (crate::test_utils::INTER2_EXPECTED_CRL_URL, false),
            (
                "http://crl-ap-southeast-2-aws-nitro-enclaves.s3.ap-southeast-2.amazonaws.com/crl/test.crl",
                false,
            ),
            ("http://AWS-NITRO-ENCLAVES-CRL.S3.AMAZONAWS.COM/crl/test.crl", true),
            ("https://aws-nitro-enclaves-crl.s3.amazonaws.com/crl/test.crl", true),
            ("http://aws-nitro-enclaves-crl.s3.amazonaws.com:80/crl/test.crl", true),
            ("https://aws-nitro-enclaves-crl.s3.amazonaws.com:443/crl/test.crl", true),
            // Non-default ports are rejected in production.
            ("http://aws-nitro-enclaves-crl.s3.amazonaws.com:8080/crl/test.crl", false),
            ("https://aws-nitro-enclaves-crl.s3.amazonaws.com:8443/crl/test.crl", false),
            // Third-party attacker-controlled S3 buckets or mismatched regions are rejected.
            ("http://evil-nitro-enclave.s3.amazonaws.com/crl/test.crl", false),
            ("http://nitro-enclave-attacker.s3.us-east-1.amazonaws.com/crl/test.crl", false),
            ("http://nitro-enclave.amazonaws.com/crl/test.crl", false),
            (
                "http://crl-us-east-1-aws-nitro-enclaves.s3.eu-west-1.amazonaws.com/crl/test.crl",
                false,
            ),
            ("http://crl-foo.bar-aws-nitro-enclaves.s3.foo.bar.amazonaws.com/crl/test.crl", false),
            ("http://aws-nitro-enclaves-crl.s3.evil.amazonaws.com/crl/test.crl", false),
            // Non-HTTP schemes, foreign domains, IP literals, and userinfo are rejected.
            ("ftp://aws-nitro-enclaves-crl.s3.amazonaws.com/crl/test.crl", false),
            ("http://evil.com/crl/something.crl", false),
            ("http://s3.amazonaws.com/crl.crl", false),
            ("http://nitro-enclaves-crl.example.com/crl.crl", false),
            ("http://127.0.0.1/crl/test.crl", false),
            ("http://user@aws-nitro-enclaves-crl.s3.amazonaws.com/crl/test.crl", false),
            ("http://user:pass@aws-nitro-enclaves-crl.s3.amazonaws.com/crl/test.crl", false),
            // Control characters, whitespace, and backslashes are rejected before URL parsing.
            ("http://aws-nitro-enclaves-crl.s3.amazonaws.com/crl/\ttest.crl", false),
            ("http://aws-nitro-enclaves-crl.s3.amazonaws.com\\crl/test.crl", false),
        ] {
            assert_eq!(
                CrlClient::is_allowed_host(url),
                expected,
                "CrlClient::is_allowed_host({url}) should be {expected}"
            );
        }
    }

    #[tokio::test]
    async fn fetch_bytes_rejects_non_default_port_without_sending_request() {
        let server =
            crate::test_utils::CrlTestServer::new(vec![crate::test_utils::CrlTestServer::ok(
                b"unused",
            )]);
        let client = server.crl_client();
        let bad_port = Url::parse("http://aws-nitro-enclaves-crl.s3.amazonaws.com:8080/0").unwrap();
        let err = client.fetch_bytes(&bad_port).await.unwrap_err();
        assert_eq!(err.kind(), CrlErrorKind::HostNotAllowed);
        assert_eq!(server.request_count(), 0);
    }

    #[test]
    fn select_crl_url_prefers_allowlisted_host_and_rejects_disallowed_only() {
        let urls = vec![
            Url::parse("http://example.com/internal.crl").unwrap(),
            Url::parse("http://aws-nitro-enclaves-crl.s3.amazonaws.com/crl/preferred.crl").unwrap(),
        ];
        assert_eq!(
            CrlClient::select_crl_url(&urls).unwrap().as_str(),
            "http://aws-nitro-enclaves-crl.s3.amazonaws.com/crl/preferred.crl"
        );
        let disallowed = vec![Url::parse("http://example.com/internal.crl").unwrap()];
        let err = CrlClient::select_crl_url(&disallowed).unwrap_err();
        assert_eq!(err.kind(), CrlErrorKind::HostNotAllowed);
        let empty_err = CrlClient::select_crl_url(&[]).unwrap_err();
        assert_eq!(empty_err.kind(), CrlErrorKind::Certificate);
    }

    #[test]
    fn transport_url_upgrades_http_to_https_and_rejects_disallowed() {
        let http = Url::parse(crate::test_utils::INTER1_EXPECTED_CRL_URL).unwrap();
        let upgraded = CrlClient::transport_url(&http).unwrap();
        assert_eq!(upgraded.scheme(), "https");
        assert_eq!(upgraded.host_str(), http.host_str());
        assert_eq!(upgraded.path(), http.path());

        let https =
            Url::parse("https://aws-nitro-enclaves-crl.s3.us-east-1.amazonaws.com/crl/test.crl")
                .unwrap();
        assert_eq!(CrlClient::transport_url(&https).unwrap(), https);

        let regional = Url::parse(crate::test_utils::INTER2_EXPECTED_CRL_URL).unwrap();
        assert_eq!(
            CrlClient::transport_url(&regional).unwrap_err().kind(),
            CrlErrorKind::HostNotAllowed
        );
    }

    #[tokio::test]
    async fn new_builds_https_enforcing_client_and_rejects_disallowed_url() {
        let client = CrlClient::new(Duration::from_secs(5), 4).unwrap();
        assert!(client.enforce_https);
        let disallowed = Url::parse("http://example.com/crl/test.crl").unwrap();
        let err = client.fetch_bytes(&disallowed).await.unwrap_err();
        assert_eq!(err.kind(), CrlErrorKind::HostNotAllowed);
    }

    #[tokio::test]
    async fn fetch_bytes_with_enforce_https_upgrades_http_cdp_to_tls_on_the_wire() {
        use tokio::{io::AsyncReadExt, net::TcpListener};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut header = [0u8; 2];
            stream.read_exact(&mut header).await.unwrap();
            header
        });

        let http_client = CrlClient::client_builder(Duration::from_secs(5))
            .https_only(true)
            .no_proxy()
            .resolve(ROOT_CRL_HOST, addr)
            .build()
            .unwrap();
        let client = CrlClient::from_parts(http_client, 1, true);
        let http_cdp = Url::parse(crate::test_utils::INTER1_EXPECTED_CRL_URL).unwrap();
        assert_eq!(http_cdp.scheme(), "http");

        let err = client.fetch_bytes(&http_cdp).await.unwrap_err();
        assert_eq!(err.kind(), CrlErrorKind::Fetch);
        // TLS record layer: ContentType::Handshake (0x16), legacy major version 0x03 (not HTTP "GE").
        assert_eq!(server.await.unwrap(), [0x16, 0x03]);
    }
}
