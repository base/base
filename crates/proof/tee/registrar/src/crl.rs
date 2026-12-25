//! CRL (Certificate Revocation List) checking for the AWS Nitro Root-issued Regional CA
//! (`INTER1`) certificate.
//!
//! Enabled checks authenticate each fetched CRL over HTTPS per RFC 5280 (P-384 ECDSA with
//! SHA-256, SHA-384, or SHA-512 against the issuing Root CA public key, issuer match,
//! `thisUpdate`/`nextUpdate` validity, extension scoping, and in-memory monotonic
//! `thisUpdate`/`cRLNumber` rollback tracking), cache verified CRLs per `(url, issuer, key)` with
//! cancel-safe singleflight coalescing across successes and failures, bound streaming HTTP reads
//! and blocking verification concurrency, and fail closed on fetch, parse, signature, issuer,
//! rollback, or expiry errors while retaining confirmed revocations from other certificates in a
//! checked slice.

use std::time::{SystemTime, UNIX_EPOCH};

use futures::future::join_all;
use tracing::{debug, warn};
use url::Url;

mod cache;
pub use cache::{CRL_CACHE_TTL, CrlCache, CrlCacheEntry, CrlCacheKey};

mod cert_info;
pub use cert_info::CertCrlInfo;

mod fetch;
pub use fetch::{CrlClient, MAX_CRL_RESPONSE_BYTES};

mod verify;
pub use verify::{CrlWatermark, MAX_CRL_CLOCK_SKEW_SECS, VerifiedCrl};

/// CRL evidence from a chain, including failures alongside confirmed revocations.
#[derive(Debug, Default)]
pub struct CrlCheckResult<'a> {
    /// Certificates confirmed revoked by a cryptographically verified CRL.
    pub revoked: Vec<&'a CertCrlInfo>,
    /// Checks that could not determine certificate revocation status.
    pub errors: Vec<CrlError>,
}

impl CrlCheckResult<'_> {
    /// Whether every applicable CRL check succeeded without detecting revocation.
    pub const fn is_clean(&self) -> bool {
        self.revoked.is_empty() && self.errors.is_empty()
    }
}

impl CrlClient {
    /// Checks all intermediate CRL distribution points concurrently (bounded by this client's
    /// concurrency limit) without discarding partial evidence.
    ///
    /// Each check holds its concurrency permit across both the async HTTP fetch and the blocking
    /// cryptographic verification so cancellation never releases a slot before in-flight blocking
    /// work exits.
    pub async fn check_chain<'a>(&self, cert_infos: &'a [CertCrlInfo]) -> CrlCheckResult<'a> {
        self.check_chain_with(cert_infos, Self::now_secs, VerifiedCrl::from_der).await
    }

    /// Checks all intermediate CRL distribution points at a deterministic Unix timestamp.
    #[cfg(test)]
    pub async fn check_chain_at<'a>(
        &self,
        cert_infos: &'a [CertCrlInfo],
        now_secs: i64,
    ) -> CrlCheckResult<'a> {
        self.check_chain_with(cert_infos, move || now_secs, VerifiedCrl::from_der).await
    }

    async fn check_chain_with<'a, N, V>(
        &self,
        cert_infos: &'a [CertCrlInfo],
        now: N,
        verify: V,
    ) -> CrlCheckResult<'a>
    where
        N: Fn() -> i64 + Send + Sync + Clone + 'static,
        V: Fn(&Url, &[u8], &[u8], &[u8], i64) -> Result<VerifiedCrl, CrlError>
            + Send
            + Sync
            + Clone
            + 'static,
    {
        let outcomes = join_all(cert_infos.iter().map(|info| {
            let now = now.clone();
            let verify = verify.clone();
            async move { (info, self.check_cert_with(info, now, verify).await) }
        }))
        .await;

        let mut result = CrlCheckResult::default();
        for (info, outcome) in outcomes {
            match outcome {
                Ok(true) => {
                    warn!(
                        cert_index = info.index,
                        serial = %hex::encode(&info.serial_number),
                        revocation_id = %info.revocation_id,
                        "certificate found on CRL"
                    );
                    result.revoked.push(info);
                }
                Ok(false) => {
                    debug!(cert_index = info.index, "certificate not on CRL");
                }
                Err(e) => {
                    warn!(
                        cert_index = info.index,
                        reason = e.kind().as_label(),
                        error = %e,
                        "CRL check indeterminate, blocking registration"
                    );
                    result.errors.push(e);
                }
            }
        }

        if !cert_infos.is_empty() {
            self.cache.prune_expired(now());
        }

        result
    }

    async fn check_cert_with<N, V>(
        &self,
        info: &CertCrlInfo,
        now: N,
        verify: V,
    ) -> Result<bool, CrlError>
    where
        N: Fn() -> i64 + Send + Sync + Clone + 'static,
        V: Fn(&Url, &[u8], &[u8], &[u8], i64) -> Result<VerifiedCrl, CrlError>
            + Send
            + Sync
            + 'static,
    {
        let crl_url = Self::select_crl_url(&info.crl_urls)?.clone();
        let key = CrlCacheKey::from_info(&crl_url, info);
        let client = self.clone();
        let issuer_der = info.issuer_der.clone();
        let issuer_public_key = info.issuer_public_key.clone();
        let fetch_now = now.clone();
        let verified = self
            .cache
            .get_or_fetch(key, now, move || async move {
                client
                    .fetch_and_verify_crl(
                        &crl_url,
                        issuer_der,
                        issuer_public_key,
                        &fetch_now,
                        verify,
                    )
                    .await
            })
            .await?;
        Ok(verified.is_revoked(&info.serial_number))
    }

    async fn fetch_and_verify_crl<N, V>(
        &self,
        crl_url: &Url,
        issuer_der: Vec<u8>,
        issuer_public_key: Vec<u8>,
        now: &N,
        verify: V,
    ) -> Result<(VerifiedCrl, i64), CrlError>
    where
        N: Fn() -> i64,
        V: Fn(&Url, &[u8], &[u8], &[u8], i64) -> Result<VerifiedCrl, CrlError> + Send + 'static,
    {
        let permit = self.acquire_permit().await?;
        let crl_bytes = self.fetch_bytes(crl_url).await?;
        // Sample time after network I/O completes so slow fetches do not validate against stale time.
        let verify_now = now();
        let owned_url = crl_url.clone();
        // Move `permit` into `spawn_blocking` so cancelling all waiters keeps the concurrency slot
        // occupied until blocking verification exits.
        let verified = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            verify(&owned_url, &crl_bytes, &issuer_der, &issuer_public_key, verify_now)
        })
        .await
        .map_err(|e| {
            CrlError::new(
                CrlErrorKind::Internal,
                format!("CRL verify error: {crl_url}: verification task failed: {e}"),
            )
        })??;
        Ok((verified, verify_now))
    }

    fn now_secs() -> i64 {
        let duration = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
    }
}

/// Bounded failure category for [`CrlError`], used for error classification, structured tracing,
/// and `crl_errors_total` metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrlErrorKind {
    /// Certificate DER parsing, CDP extraction, or parent CA key/linkage validation failed.
    Certificate,
    /// Distribution point host is outside the AWS Nitro CRL allowlist.
    HostNotAllowed,
    /// HTTP client construction, network transport, timeout, or body-read failure.
    Fetch,
    /// CRL endpoint returned a non-2xx HTTP status code.
    HttpStatus,
    /// CRL HTTP response exceeded [`MAX_CRL_RESPONSE_BYTES`].
    ResponseTooLarge,
    /// CRL DER decoding failed or contained trailing bytes.
    Parse,
    /// CRL signature algorithm, parameters, key, or ECDSA verification failed.
    Signature,
    /// CRL issuer DN did not match the issuing parent CA subject DN.
    IssuerMismatch,
    /// CRL validity window failed (`nextUpdate` missing/expired or `thisUpdate` too far ahead).
    Validity,
    /// CRL version, duplicate/critical extension, or `issuingDistributionPoint` scope was rejected.
    Extension,
    /// CRL `thisUpdate` or `cRLNumber` regressed behind a previously verified CRL.
    Rollback,
    /// Internal CRL verification or singleflight worker task panicked or terminated unexpectedly.
    Internal,
}

impl CrlErrorKind {
    /// Returns the bounded `reason` label for structured tracing and `crl_errors_total` metrics.
    pub const fn as_label(self) -> &'static str {
        match self {
            Self::Certificate => "certificate",
            Self::HostNotAllowed => "host_not_allowed",
            Self::Fetch => "fetch",
            Self::HttpStatus => "http_status",
            Self::ResponseTooLarge => "response_too_large",
            Self::Parse => "parse",
            Self::Signature => "signature",
            Self::IssuerMismatch => "issuer_mismatch",
            Self::Validity => "validity",
            Self::Extension => "extension",
            Self::Rollback => "rollback",
            Self::Internal => "internal",
        }
    }
}

/// Error specific to CRL checking.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct CrlError {
    kind: CrlErrorKind,
    message: String,
}

impl CrlError {
    /// Creates a structured CRL error with a bounded failure category and detail message.
    pub fn new(kind: CrlErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into() }
    }

    /// Returns the bounded failure category for this error.
    pub const fn kind(&self) -> CrlErrorKind {
        self.kind
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc, Mutex,
            atomic::{AtomicI64, AtomicUsize, Ordering},
            mpsc,
        },
        time::Duration,
    };

    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::test_utils::{CrlTestResponse, CrlTestServer, TestCrlOptions, TestNitroPki};

    const TEST_NOW: i64 = 1_750_000_000;

    fn test_pki_and_infos(server: &CrlTestServer) -> (TestNitroPki, Vec<CertCrlInfo>) {
        let pki = TestNitroPki::new(Some(&server.url(0)), Some(&server.url(1)));
        let cert_plans = pki.cert_plans();
        let mut infos = CertCrlInfo::from_cert_plans(&pki.root_cert, &cert_plans).unwrap();
        // Append a second entry (zonal CA backed by regional CA) directly so `check_chain`
        // multi-entry concurrency, partial-failure, and panic tests exercise 2-element slices
        // even though `from_cert_plans` scopes production checks to the Root-issued Regional CA.
        let zonal_infos =
            CertCrlInfo::from_cert_plans(&pki.regional_cert, &cert_plans[1..2]).unwrap();
        let mut second = zonal_infos.into_iter().next().unwrap();
        second.index = 2;
        infos.push(second);
        (pki, infos)
    }

    #[tokio::test]
    async fn signed_clean_crls_pass_verification() {
        let server = CrlTestServer::new(vec![Vec::new(), Vec::new()]);
        let (pki, infos) = test_pki_and_infos(&server);
        let opts = TestCrlOptions::valid_at(TEST_NOW);
        server.set_response(
            0,
            CrlTestResponse::Raw(CrlTestServer::ok(&pki.sign_regional_crl(&opts))),
        );
        server.set_response(1, CrlTestResponse::Raw(CrlTestServer::ok(&pki.sign_zonal_crl(&opts))));

        let result =
            server.crl_client().check_chain_with(&infos, || TEST_NOW, VerifiedCrl::from_der).await;
        assert!(result.is_clean(), "{result:?}");
        assert_eq!(server.request_count(), 2);
    }

    #[tokio::test]
    async fn partial_failure_cannot_report_a_clean_chain() {
        let server = CrlTestServer::new(vec![Vec::new(), CrlTestServer::ok(b"invalid DER")]);
        let (pki, infos) = test_pki_and_infos(&server);
        let opts = TestCrlOptions::valid_at(TEST_NOW);
        server.set_response(
            0,
            CrlTestResponse::Raw(CrlTestServer::ok(&pki.sign_regional_crl(&opts))),
        );

        let result =
            server.crl_client().check_chain_with(&infos, || TEST_NOW, VerifiedCrl::from_der).await;
        assert!(!result.is_clean(), "partial CRL failure must not become a clean result");
        assert!(result.revoked.is_empty());
        assert_eq!(result.errors.len(), 1, "{result:?}");
    }

    #[tokio::test]
    async fn chain_check_retains_revocation_evidence_in_either_failure_order() {
        for revoked_index in 0..2 {
            let server = CrlTestServer::new(vec![CrlTestServer::ok(b"invalid DER"); 2]);
            let (pki, infos) = test_pki_and_infos(&server);
            let mut opts = TestCrlOptions::valid_at(TEST_NOW);
            if revoked_index == 0 {
                opts.revoked_serials.push(pki.regional_serial.clone());
                server.set_response(
                    0,
                    CrlTestResponse::Raw(CrlTestServer::ok(&pki.sign_regional_crl(&opts))),
                );
            } else {
                opts.revoked_serials.push(pki.zonal_serial.clone());
                server.set_response(
                    1,
                    CrlTestResponse::Raw(CrlTestServer::ok(&pki.sign_zonal_crl(&opts))),
                );
            }

            let result = server
                .crl_client()
                .check_chain_with(&infos, || TEST_NOW, VerifiedCrl::from_der)
                .await;
            assert!(!result.is_clean());
            assert_eq!(result.errors.len(), 1, "{result:?}");
            assert_eq!(result.revoked.len(), 1);
            assert_eq!(result.revoked[0].revocation_id, infos[revoked_index].revocation_id);
        }
    }

    #[tokio::test]
    async fn oversized_chunked_response_is_rejected_while_streaming() {
        let chunk = vec![0xab; 64 * 1024];
        let server = CrlTestServer::with_responses(vec![
            CrlTestResponse::ChunkedStream { chunk, count: 512 },
            CrlTestResponse::Raw(Vec::new()),
        ]);
        let (pki, infos) = test_pki_and_infos(&server);
        let opts = TestCrlOptions::valid_at(TEST_NOW);
        server.set_response(1, CrlTestResponse::Raw(CrlTestServer::ok(&pki.sign_zonal_crl(&opts))));

        let result =
            server.crl_client().check_chain_with(&infos, || TEST_NOW, VerifiedCrl::from_der).await;
        assert!(!result.is_clean());
        assert_eq!(result.errors.len(), 1, "{result:?}");
        assert_eq!(result.errors[0].kind(), CrlErrorKind::ResponseTooLarge);
        assert!(
            result.errors[0].to_string().contains("response too large"),
            "expected response too large error, got: {}",
            result.errors[0]
        );
        assert!(
            server.chunks_written() < 512,
            "client should abort streaming before server writes all 512 chunks (wrote {})",
            server.chunks_written()
        );
    }

    #[tokio::test]
    async fn check_chain_samples_clock_after_fetch() {
        let clock = Arc::new(AtomicI64::new(TEST_NOW));
        let clock_on_request = Arc::clone(&clock);
        let server = CrlTestServer::with_responses(vec![
            CrlTestResponse::Raw(Vec::new()),
            CrlTestResponse::Raw(Vec::new()),
        ]);
        let (pki, infos) = test_pki_and_infos(&server);
        let mut regional_opts = TestCrlOptions::valid_at(TEST_NOW);
        regional_opts.next_update = Some(TEST_NOW + 10);
        server.set_response(
            0,
            CrlTestResponse::OnRequest {
                callback: Arc::new(move || {
                    clock_on_request.store(TEST_NOW + 15, Ordering::SeqCst);
                }),
                response: Box::new(CrlTestResponse::Raw(CrlTestServer::ok(
                    &pki.sign_regional_crl(&regional_opts),
                ))),
            },
        );
        server.set_response(
            1,
            CrlTestResponse::Raw(CrlTestServer::ok(
                &pki.sign_zonal_crl(&TestCrlOptions::valid_at(TEST_NOW + 15)),
            )),
        );

        let result = server
            .crl_client()
            .check_chain_with(&infos, move || clock.load(Ordering::SeqCst), VerifiedCrl::from_der)
            .await;
        assert!(!result.is_clean());
        assert_eq!(result.errors.len(), 1, "{result:?}");
        assert_eq!(result.errors[0].kind(), CrlErrorKind::Validity);
        assert!(result.errors[0].to_string().contains("CRL expired"), "got: {:?}", result.errors);
    }

    #[tokio::test]
    async fn http_redirect_fails_closed_without_following() {
        let server = CrlTestServer::new(vec![Vec::new(), Vec::new(), Vec::new()]);
        let (pki, infos) = test_pki_and_infos(&server);
        let opts = TestCrlOptions::valid_at(TEST_NOW);
        let redirect = format!(
            "HTTP/1.1 302 Found\r\nLocation: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            server.url(2)
        )
        .into_bytes();
        server.set_response(0, CrlTestResponse::Raw(redirect));
        server.set_response(1, CrlTestResponse::Raw(CrlTestServer::ok(&pki.sign_zonal_crl(&opts))));
        server.set_response(
            2,
            CrlTestResponse::Raw(CrlTestServer::ok(&pki.sign_regional_crl(&opts))),
        );

        let result =
            server.crl_client().check_chain_with(&infos, || TEST_NOW, VerifiedCrl::from_der).await;
        assert!(!result.is_clean());
        assert_eq!(result.errors.len(), 1, "{result:?}");
        assert_eq!(result.errors[0].kind(), CrlErrorKind::HttpStatus);
        assert_eq!(server.request_count(), 2, "redirect target must never be requested");
    }

    #[tokio::test]
    async fn cancelled_blocking_verification_holds_permit_until_exit() {
        let server = CrlTestServer::new(vec![Vec::new(), Vec::new()]);
        let (pki, infos) = test_pki_and_infos(&server);
        let opts = TestCrlOptions::valid_at(TEST_NOW);
        server.set_response(
            0,
            CrlTestResponse::Raw(CrlTestServer::ok(&pki.sign_regional_crl(&opts))),
        );
        server.set_response(1, CrlTestResponse::Raw(CrlTestServer::ok(&pki.sign_zonal_crl(&opts))));

        let client = server.crl_client_with_concurrency(1);
        let entered = Arc::new(Notify::new());
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let cancel = CancellationToken::new();

        let task_client = client.clone();
        let task_cancel = cancel.clone();
        let task_entered = Arc::clone(&entered);
        let task_release = Arc::clone(&release_rx);
        let first_infos = vec![infos[0].clone()];
        let handle = tokio::spawn(async move {
            task_cancel
                .run_until_cancelled(task_client.check_chain_with(
                    &first_infos,
                    || TEST_NOW,
                    move |url, bytes, issuer_der, issuer_pk, now| {
                        task_entered.notify_one();
                        let _ = task_release.lock().unwrap().recv();
                        VerifiedCrl::from_der(url, bytes, issuer_der, issuer_pk, now)
                    },
                ))
                .await
                .is_some()
        });

        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("blocking verification should start");
        cancel.cancel();
        let cancelled = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("cancelled future should return promptly")
            .unwrap();
        assert!(!cancelled, "expected cancellation during blocking verify");
        // A second check on the concurrency-1 client must block until the cancelled blocking task exits.
        let second_client = client.clone();
        let second_infos = vec![infos[1].clone()];
        let second_handle = tokio::spawn(async move {
            second_client
                .check_chain_with(&second_infos, || TEST_NOW, VerifiedCrl::from_der)
                .await
                .is_clean()
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            server.request_count(),
            1,
            "second check must wait for the cancelled blocking verification to exit"
        );

        let _ = release_tx.send(());
        let second_clean = tokio::time::timeout(Duration::from_secs(5), second_handle)
            .await
            .expect("second check should finish once cancelled blocking verification exits")
            .unwrap();
        assert!(second_clean);
        assert_eq!(server.request_count(), 2);
    }

    #[tokio::test]
    async fn panicked_blocking_verification_releases_permit_and_checks_remaining_certs() {
        let server = CrlTestServer::new(vec![Vec::new(), Vec::new()]);
        let (pki, infos) = test_pki_and_infos(&server);
        let opts = TestCrlOptions::valid_at(TEST_NOW);
        let mut revoked_zonal = TestCrlOptions::valid_at(TEST_NOW);
        revoked_zonal.revoked_serials.push(pki.zonal_serial.clone());
        server.set_response(
            0,
            CrlTestResponse::Raw(CrlTestServer::ok(&pki.sign_regional_crl(&opts))),
        );
        server.set_response(
            1,
            CrlTestResponse::Raw(CrlTestServer::ok(&pki.sign_zonal_crl(&revoked_zonal))),
        );

        let client = server.crl_client_with_concurrency(1);
        let calls = Arc::new(AtomicUsize::new(0));
        let verify_calls = Arc::clone(&calls);
        let result = client
            .check_chain_with(
                &infos,
                || TEST_NOW,
                move |url, bytes, issuer_der, issuer_pk, now| {
                    if url.path() == "/0" {
                        verify_calls.fetch_add(1, Ordering::SeqCst);
                        panic!("simulated verifier panic");
                    }
                    VerifiedCrl::from_der(url, bytes, issuer_der, issuer_pk, now)
                },
            )
            .await;

        assert!(!result.is_clean());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(result.errors.len(), 1);
        assert_eq!(result.errors[0].kind(), CrlErrorKind::Internal);
        assert_eq!(result.revoked.len(), 1, "remaining cert revocation must still be detected");
        assert_eq!(result.revoked[0].revocation_id, infos[1].revocation_id);
    }

    #[tokio::test]
    async fn check_chain_bounds_concurrency_to_client_limit() {
        let server = CrlTestServer::new(vec![Vec::new(), Vec::new()]);
        let (pki, infos) = test_pki_and_infos(&server);
        let opts = TestCrlOptions::valid_at(TEST_NOW);
        let first_entered = Arc::new(Notify::new());
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));

        let req0_entered = Arc::clone(&first_entered);
        let req0_release = Arc::clone(&release_rx);
        let req0_in_flight = Arc::clone(&in_flight);
        let req0_max = Arc::clone(&max_in_flight);
        server.set_response(
            0,
            CrlTestResponse::OnRequest {
                callback: Arc::new(move || {
                    let active = req0_in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    req0_max.fetch_max(active, Ordering::SeqCst);
                    req0_entered.notify_one();
                    let _ = req0_release.lock().unwrap().recv();
                    req0_in_flight.fetch_sub(1, Ordering::SeqCst);
                }),
                response: Box::new(CrlTestResponse::Raw(CrlTestServer::ok(
                    &pki.sign_regional_crl(&opts),
                ))),
            },
        );
        let req1_in_flight = Arc::clone(&in_flight);
        let req1_max = Arc::clone(&max_in_flight);
        server.set_response(
            1,
            CrlTestResponse::OnRequest {
                callback: Arc::new(move || {
                    let active = req1_in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    req1_max.fetch_max(active, Ordering::SeqCst);
                    req1_in_flight.fetch_sub(1, Ordering::SeqCst);
                }),
                response: Box::new(CrlTestResponse::Raw(CrlTestServer::ok(
                    &pki.sign_zonal_crl(&opts),
                ))),
            },
        );

        let client = server.crl_client_with_concurrency(1);
        let check = tokio::spawn(async move {
            client.check_chain_with(&infos, || TEST_NOW, VerifiedCrl::from_der).await.is_clean()
        });

        tokio::time::timeout(Duration::from_secs(5), first_entered.notified())
            .await
            .expect("first CRL fetch should enter server");
        // Hold the first request open so any concurrent second fetch would hit the server.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            server.request_count(),
            1,
            "second CRL fetch must block while concurrency-1 slot is held"
        );
        assert_eq!(in_flight.load(Ordering::SeqCst), 1);
        let _ = release_tx.send(());
        let clean = tokio::time::timeout(Duration::from_secs(5), check)
            .await
            .expect("chain check should complete")
            .unwrap();
        assert!(clean);
        assert_eq!(server.request_count(), 2);
        assert_eq!(max_in_flight.load(Ordering::SeqCst), 1);
    }
}
