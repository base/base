//! In-memory verified CRL cache with cancel-safe singleflight coalescing and rollback watermarks.

use std::{
    collections::HashMap,
    future::Future,
    panic::AssertUnwindSafe,
    sync::{
        Arc, Mutex, RwLock, Weak,
        atomic::{AtomicI64, AtomicU64, Ordering},
    },
    time::Duration,
};

use futures::FutureExt;
use tokio::sync::watch;
use tracing::{debug, warn};
use url::Url;

use super::{CertCrlInfo, CrlClient, CrlError, CrlErrorKind, CrlWatermark, VerifiedCrl};
use crate::RegistrarMetrics;

/// Maximum duration a verified CRL remains cached before refreshing (5 minutes).
pub const CRL_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const UNPUBLISHED_MIN_NEXT_UPDATE: i64 = i64::MIN;

type FlightResult = Result<Arc<VerifiedCrl>, CrlError>;
type FlightRx = watch::Receiver<Option<FlightResult>>;
type FlightMap = HashMap<CrlCacheKey, (u64, Weak<FlightRx>)>;

/// Lookup key isolating cached CRLs by canonical HTTPS distribution point URL, issuer DN, and
/// parent CA key.
///
/// Plaintext `http://` distribution point URLs are canonicalized to `https://` so `http://` and
/// `https://` forms of the same AWS Nitro CRL endpoint share one cache entry, singleflight slot,
/// and rollback watermark.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CrlCacheKey {
    crl_url: Url,
    issuer_der: Vec<u8>,
    issuer_public_key: Vec<u8>,
}

impl CrlCacheKey {
    /// Builds a cache key, canonicalizing plaintext `http://` distribution point URLs to `https://`.
    pub fn new(crl_url: &Url, issuer_der: Vec<u8>, issuer_public_key: Vec<u8>) -> Self {
        Self { crl_url: CrlClient::canonical_https_url(crl_url), issuer_der, issuer_public_key }
    }

    /// Builds a cache key for one `(crl_url, info)` pair, canonicalizing `http://` to `https://`.
    pub fn from_info(crl_url: &Url, info: &CertCrlInfo) -> Self {
        Self::new(crl_url, info.issuer_der.clone(), info.issuer_public_key.clone())
    }

    /// Returns the canonical HTTPS distribution point URL for this cache key.
    pub const fn crl_url(&self) -> &Url {
        &self.crl_url
    }

    /// Returns the raw DER encoding of the CRL issuer's `X509Name`.
    pub fn issuer_der(&self) -> &[u8] {
        &self.issuer_der
    }

    /// Returns the uncompressed SEC1 P-384 public key bytes of the issuing parent CA.
    pub fn issuer_public_key(&self) -> &[u8] {
        &self.issuer_public_key
    }
}

/// Per-key verified CRL snapshot and monotonic rollback watermark stored inside [`CrlCache`].
#[derive(Debug)]
pub struct CrlCacheEntry {
    verified: Arc<VerifiedCrl>,
    fetched_at_secs: i64,
    refresh_at_secs: i64,
    last_checked_at_secs: AtomicI64,
    watermark: CrlWatermark,
}

impl CrlCacheEntry {
    const fn is_fresh_at(&self, now_secs: i64) -> bool {
        now_secs >= self.fetched_at_secs && now_secs < self.refresh_at_secs
    }

    fn touch(&self, now_secs: i64) {
        self.last_checked_at_secs.fetch_max(now_secs, Ordering::Relaxed);
    }

    fn is_recently_checked(&self, now_secs: i64) -> bool {
        let ttl_secs = i64::try_from(CRL_CACHE_TTL.as_secs()).unwrap_or(i64::MAX);
        now_secs.saturating_sub(self.last_checked_at_secs.load(Ordering::Relaxed)) <= ttl_secs
    }

    fn should_retain(&self, now_secs: i64) -> bool {
        self.watermark.max_next_update_secs() > now_secs || self.is_recently_checked(now_secs)
    }
}

/// Thread-safe in-memory cache of cryptographically verified CRLs with cancel-safe singleflight
/// coalescing and monotonic rollback watermarks.
///
/// Refresh failures (including [`CrlErrorKind::Rollback`]) intentionally fail closed once
/// [`CRL_CACHE_TTL`] (or `nextUpdate`) elapses so a replayed older CRL cannot freeze revocation
/// freshness until `nextUpdate`. Stale entries remain stored until their watermark's
/// `max_next_update_secs` passes and the key has not been checked for [`CRL_CACHE_TTL`], so
/// rollback protection holds across cache expiry and an actively failing expired key continues to
/// pin `crl_min_next_update_timestamp_secs` even while sibling keys stay healthy. Entries that
/// have not been checked within [`CRL_CACHE_TTL`] are excluded from
/// `crl_min_next_update_timestamp_secs` while other active keys exist so retired keys do not cause
/// false expiry alerts.
#[derive(Debug, Clone)]
pub struct CrlCache {
    entries: Arc<RwLock<HashMap<CrlCacheKey, CrlCacheEntry>>>,
    in_flight: Arc<Mutex<FlightMap>>,
    next_flight_id: Arc<AtomicU64>,
    last_published_min: Arc<AtomicI64>,
}

impl Default for CrlCache {
    fn default() -> Self {
        Self::new()
    }
}

impl CrlCache {
    /// Creates an empty CRL cache.
    pub fn new() -> Self {
        Self {
            entries: Arc::new(RwLock::new(HashMap::new())),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            next_flight_id: Arc::new(AtomicU64::new(0)),
            last_published_min: Arc::new(AtomicI64::new(UNPUBLISHED_MIN_NEXT_UPDATE)),
        }
    }

    fn get_fresh(&self, key: &CrlCacheKey, now_secs: i64) -> Option<Arc<VerifiedCrl>> {
        let entries = self.entries.read().unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = entries.get(key)?;
        entry.touch(now_secs);
        entry.is_fresh_at(now_secs).then(|| Arc::clone(&entry.verified))
    }

    fn insert_checked(
        &self,
        key: &CrlCacheKey,
        verified: VerifiedCrl,
        now_secs: i64,
    ) -> Result<Arc<VerifiedCrl>, CrlError> {
        let ttl_secs = i64::try_from(CRL_CACHE_TTL.as_secs()).unwrap_or(i64::MAX);
        let refresh_at_secs = verified.next_update_secs().min(now_secs.saturating_add(ttl_secs));

        let mut entries = self.entries.write().unwrap_or_else(|poisoned| poisoned.into_inner());
        let shared = if let Some(entry) = entries.get_mut(key) {
            entry.watermark.check_and_advance(&key.crl_url, &verified)?;
            let shared = Arc::new(verified);
            entry.verified = Arc::clone(&shared);
            entry.fetched_at_secs = now_secs;
            entry.refresh_at_secs = refresh_at_secs;
            entry.touch(now_secs);
            shared
        } else {
            let watermark = CrlWatermark::from_crl(&verified);
            let shared = Arc::new(verified);
            entries.insert(
                key.clone(),
                CrlCacheEntry {
                    verified: Arc::clone(&shared),
                    fetched_at_secs: now_secs,
                    refresh_at_secs,
                    last_checked_at_secs: AtomicI64::new(now_secs),
                    watermark,
                },
            );
            shared
        };
        entries.retain(|_, entry| entry.should_retain(now_secs));
        self.record_min_next_update(&entries, now_secs);
        Ok(shared)
    }

    fn remove_in_flight(&self, key: &CrlCacheKey, flight_id: u64) {
        let mut flights = self.in_flight.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if flights.get(key).is_some_and(|(id, _)| *id == flight_id) {
            flights.remove(key);
        }
    }

    /// Prunes entries whose watermark `max_next_update_secs` has passed and that have not been
    /// checked within [`CRL_CACHE_TTL`], updating `crl_min_next_update_timestamp_secs` under the
    /// write lock whenever pruning runs or the active minimum `nextUpdate` changes.
    ///
    /// Steady-state calls only acquire a shared read lock; the write lock is taken only when at
    /// least one entry needs pruning or the published gauge value must change.
    pub fn prune_expired(&self, now_secs: i64) {
        let entries = self.entries.read().unwrap_or_else(|poisoned| poisoned.into_inner());
        let needs_prune = entries.values().any(|entry| !entry.should_retain(now_secs));
        let needs_gauge_update = Self::min_next_update(&entries, now_secs)
            .is_some_and(|min| self.last_published_min.load(Ordering::Relaxed) != min);
        if !needs_prune && !needs_gauge_update {
            return;
        }
        drop(entries);

        let mut entries = self.entries.write().unwrap_or_else(|poisoned| poisoned.into_inner());
        entries.retain(|_, entry| entry.should_retain(now_secs));
        self.record_min_next_update(&entries, now_secs);
    }

    fn min_next_update(
        entries: &HashMap<CrlCacheKey, CrlCacheEntry>,
        now_secs: i64,
    ) -> Option<i64> {
        entries
            .values()
            .filter(|entry| entry.is_recently_checked(now_secs))
            .map(|entry| entry.verified.next_update_secs())
            .min()
            .or_else(|| entries.values().map(|entry| entry.verified.next_update_secs()).min())
    }

    fn record_min_next_update(&self, entries: &HashMap<CrlCacheKey, CrlCacheEntry>, now_secs: i64) {
        if let Some(min_next_update) = Self::min_next_update(entries, now_secs) {
            RegistrarMetrics::crl_min_next_update_timestamp_secs().set(min_next_update as f64);
            self.last_published_min.store(min_next_update, Ordering::Relaxed);
        }
    }

    /// Returns a fresh cached [`VerifiedCrl`] for `key`, or coalesces concurrent misses into one
    /// background `fetch` whose result (success or failure) is fanned out to every waiter without
    /// caching errors.
    ///
    /// `fetch` returns `(verified, verify_now_secs)` where `verify_now_secs` is the Unix timestamp
    /// in seconds sampled when `verified` was validated; [`CrlCache`] uses it to bound the entry's
    /// freshness window to `[verify_now_secs, min(nextUpdate, verify_now_secs + CRL_CACHE_TTL))`.
    ///
    /// Cancelling the leader does not abort waiting followers; cancelling all waiters signals
    /// `tx.closed()` so the background task drops the in-flight future and clears `in_flight`.
    pub async fn get_or_fetch<F, Fut>(
        &self,
        key: CrlCacheKey,
        now: impl Fn() -> i64,
        fetch: F,
    ) -> Result<Arc<VerifiedCrl>, CrlError>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<(VerifiedCrl, i64), CrlError>> + Send + 'static,
    {
        if let Some(cached) = self.get_fresh(&key, now()) {
            RegistrarMetrics::record_crl_cache_lookup(true);
            debug!(url = %key.crl_url, "CRL cache hit");
            return Ok(cached);
        }

        let shared_rx = {
            let mut flights =
                self.in_flight.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            flights.retain(|_, (_, weak)| weak.strong_count() > 0);
            if let Some(existing) = flights.get(&key).and_then(|(_, weak)| weak.upgrade()) {
                RegistrarMetrics::record_crl_cache_lookup(false);
                debug!(url = %key.crl_url, "joining in-flight CRL fetch");
                existing
            } else {
                if let Some(cached) = self.get_fresh(&key, now()) {
                    RegistrarMetrics::record_crl_cache_lookup(true);
                    debug!(url = %key.crl_url, "CRL cache hit after coalesced fetch");
                    return Ok(cached);
                }
                RegistrarMetrics::record_crl_cache_lookup(false);
                debug!(url = %key.crl_url, "fetching CRL");
                let (tx, rx) = watch::channel(None);
                let shared_rx = Arc::new(rx);
                let flight_id = self.next_flight_id.fetch_add(1, Ordering::Relaxed);
                flights.insert(key.clone(), (flight_id, Arc::downgrade(&shared_rx)));

                let cache = self.clone();
                let worker_key = key.clone();
                tokio::spawn(async move {
                    let outcome = tokio::select! {
                        biased;
                        () = tx.closed() => {
                            cache.remove_in_flight(&worker_key, flight_id);
                            return;
                        }
                        res = AssertUnwindSafe(async {
                            let (verified, verify_now) = fetch().await?;
                            cache.insert_checked(&worker_key, verified, verify_now)
                        })
                        .catch_unwind() => {
                            res.unwrap_or_else(|payload| {
                                let detail = payload
                                    .downcast_ref::<&str>()
                                    .copied()
                                    .or_else(|| {
                                        payload.downcast_ref::<String>().map(String::as_str)
                                    })
                                    .unwrap_or("unknown panic payload");
                                warn!(
                                    url = %worker_key.crl_url,
                                    panic = %detail,
                                    "in-flight CRL fetch task panicked"
                                );
                                Err(CrlError::new(
                                    CrlErrorKind::Internal,
                                    format!(
                                        "CRL fetch error: {}: in-flight fetch task panicked: {detail}",
                                        worker_key.crl_url
                                    ),
                                ))
                            })
                        }
                    };
                    // Remove before waking waiters so subsequent arrivals either hit the fresh
                    // cache entry or start a fresh fetch instead of joining a completed flight.
                    cache.remove_in_flight(&worker_key, flight_id);
                    let _ = tx.send(Some(outcome));
                });

                shared_rx
            }
        };

        let mut rx = (*shared_rx).clone();
        let outcome = rx
            .wait_for(|value| value.is_some())
            .await
            .map_err(|_| {
                CrlError::new(
                    CrlErrorKind::Internal,
                    format!("CRL fetch error: {}: in-flight fetch task terminated", key.crl_url),
                )
            })?
            .clone()
            .expect("wait_for guaranteed Some");
        // Keep `shared_rx` alive across the await so `in_flight`'s `Weak<FlightRx>` stays
        // upgradeable for concurrent followers; the cloned local `rx` keeps `tx.closed()` pending.
        drop(shared_rx);
        outcome
    }

    #[cfg(test)]
    pub(super) fn in_flight_waiter_count(&self, key: &CrlCacheKey) -> usize {
        let flights = self.in_flight.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        flights.get(key).map_or(0, |(_, weak)| weak.strong_count())
    }

    #[cfg(test)]
    pub(super) fn in_flight_len(&self) -> usize {
        self.in_flight.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).len()
    }

    #[cfg(all(test, feature = "metrics"))]
    pub(super) fn entry_count(&self) -> usize {
        self.entries.read().unwrap_or_else(|poisoned| poisoned.into_inner()).len()
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::B256;
    #[cfg(feature = "metrics")]
    use metrics_util::{
        MetricKind,
        debugging::{DebugValue, DebuggingRecorder},
    };

    use super::*;
    use crate::{
        CertKind, CertPlan,
        test_utils::{
            CrlGate, CrlTestResponse, CrlTestServer, INTER1_HEX, REAL_AWS_NITRO_ROOT_CRL_HEX,
            REAL_AWS_NITRO_ROOT_CRL_NEWER_HEX, ROOT_HEX, TestCrlOptions, TestNitroPki,
        },
    };

    const TEST_NOW: i64 = 1_750_000_000;

    fn test_pki_at(
        server: &CrlTestServer,
        regional_index: usize,
        zonal_index: usize,
    ) -> (TestNitroPki, Vec<CertCrlInfo>) {
        let pki =
            TestNitroPki::new(Some(&server.url(regional_index)), Some(&server.url(zonal_index)));
        let cert_plans = pki.cert_plans();
        let mut infos = CertCrlInfo::from_cert_plans(&pki.root_cert, &cert_plans).unwrap();
        // Append the Zonal CA entry so multi-key isolation and coalescing tests exercise distinct
        // `(url, issuer, key)` entries even though production `from_cert_plans` checks only `INTER1`.
        let zonal_infos =
            CertCrlInfo::from_cert_plans(&pki.regional_cert, &cert_plans[1..2]).unwrap();
        let mut second = zonal_infos.into_iter().next().unwrap();
        second.index = 2;
        infos.push(second);
        (pki, infos)
    }

    fn test_pki_and_infos(server: &CrlTestServer) -> (TestNitroPki, Vec<CertCrlInfo>) {
        test_pki_at(server, 0, 1)
    }

    fn set_ok(server: &CrlTestServer, index: usize, der: &[u8]) {
        server.set_response(index, CrlTestResponse::Raw(CrlTestServer::ok(der)));
    }

    fn resp_503() -> CrlTestResponse {
        CrlTestResponse::Raw(
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n".to_vec(),
        )
    }

    #[cfg(feature = "metrics")]
    fn gauge_in_snapshot(
        snap: &[(
            metrics_util::CompositeKey,
            Option<metrics::Unit>,
            Option<metrics::SharedString>,
            DebugValue,
        )],
    ) -> Option<f64> {
        snap.iter()
            .find(|(key, _, _, _)| {
                key.kind() == MetricKind::Gauge
                    && key.key().name() == "base_registrar.crl_min_next_update_timestamp_secs"
            })
            .map(|(_, _, _, value)| match value {
                DebugValue::Gauge(v) => v.into_inner(),
                other => panic!("expected gauge, got {other:?}"),
            })
    }

    #[cfg(feature = "metrics")]
    fn min_next_update_gauge(snapshotter: &metrics_util::debugging::Snapshotter) -> Option<f64> {
        gauge_in_snapshot(&snapshotter.snapshot().into_vec())
    }

    async fn wait_until(mut predicate: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !predicate() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("condition did not become true within timeout");
    }

    #[tokio::test]
    async fn cache_reuses_verified_crl_and_refreshes_on_ttl_next_update_or_clock_step_back() {
        let server = CrlTestServer::new(vec![Vec::new(), Vec::new()]);
        let (pki, infos) = test_pki_and_infos(&server);

        let regional_opts = TestCrlOptions::valid_at(TEST_NOW);
        let mut zonal_opts = TestCrlOptions::valid_at(TEST_NOW);
        zonal_opts.next_update = Some(TEST_NOW + 90);

        set_ok(&server, 0, &pki.sign_regional_crl(&regional_opts));
        set_ok(&server, 1, &pki.sign_zonal_crl(&zonal_opts));

        let client = server.crl_client();
        let first = client.check_chain_at(&infos, TEST_NOW).await;
        assert!(first.is_clean(), "{first:?}");
        assert_eq!(server.request_count(), 2);

        let second = client.check_chain_at(&infos, TEST_NOW + 89).await;
        assert!(second.is_clean(), "{second:?}");
        assert_eq!(server.request_count(), 2);

        // If the wall clock steps backward before fetched_at_secs, is_fresh_at returns false and
        // forces a refresh rather than serving a cached entry from the future.
        let stepped_back = client.check_chain_at(&infos[..1], TEST_NOW - 1).await;
        assert!(stepped_back.is_clean(), "{stepped_back:?}");
        assert_eq!(server.request_count(), 3);

        let mut updated_zonal = TestCrlOptions::valid_at(TEST_NOW + 90);
        updated_zonal.revoked_serials.push(pki.zonal_serial.clone());
        set_ok(&server, 1, &pki.sign_zonal_crl(&updated_zonal));

        let third = client.check_chain_at(&infos, TEST_NOW + 90).await;
        assert_eq!(server.request_count(), 4, "only expired zonal CRL should refetch");
        assert_eq!(third.revoked.len(), 1);
        assert_eq!(third.revoked[0].revocation_id, infos[1].revocation_id);

        let mut updated_regional = TestCrlOptions::valid_at(TEST_NOW + 300);
        updated_regional.revoked_serials.push(pki.regional_serial.clone());
        set_ok(&server, 0, &pki.sign_regional_crl(&updated_regional));

        let fourth = client.check_chain_at(&infos, TEST_NOW + 300).await;
        assert_eq!(server.request_count(), 5, "regional CRL must refresh after 5-minute cap");
        assert_eq!(fourth.revoked.len(), 2);

        server.set_response(0, resp_503());
        server.set_response(1, resp_503());
        let fifth = client.check_chain_at(&infos, TEST_NOW + 600).await;
        assert!(!fifth.is_clean());
        assert!(fifth.revoked.is_empty());
        assert_eq!(fifth.errors.len(), 2);
    }

    #[tokio::test]
    async fn failed_or_invalid_crls_are_not_cached() {
        let server = CrlTestServer::new(vec![CrlTestServer::ok(b"invalid DER"), Vec::new()]);
        let (pki, infos) = test_pki_and_infos(&server);
        let opts = TestCrlOptions::valid_at(TEST_NOW);
        set_ok(&server, 1, &pki.sign_zonal_crl(&opts));

        let client = server.crl_client();
        let first = client.check_chain_at(&infos, TEST_NOW).await;
        assert_eq!(first.errors.len(), 1);
        assert_eq!(server.request_count(), 2);

        set_ok(&server, 0, &pki.sign_regional_crl(&opts));
        let second = client.check_chain_at(&infos, TEST_NOW).await;
        assert!(second.is_clean(), "{second:?}");
        assert_eq!(server.request_count(), 3);
    }

    #[tokio::test]
    async fn cache_isolates_issuer_keys_and_canonicalizes_http_https_and_url_casing() {
        let server = CrlTestServer::new(vec![Vec::new()]);
        let shared_url = server.url(0);
        let pki = TestNitroPki::new(Some(&shared_url), Some(&shared_url));
        let cert_plans = pki.cert_plans();
        let mut infos = CertCrlInfo::from_cert_plans(&pki.root_cert, &cert_plans).unwrap();
        let zonal = CertCrlInfo::from_cert_plans(&pki.regional_cert, &cert_plans[1..2])
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        infos.push(zonal);
        let opts = TestCrlOptions::valid_at(TEST_NOW);

        set_ok(&server, 0, &pki.sign_regional_crl(&opts));
        let client = server.crl_client();
        let first = client.check_chain_at(&infos[..1], TEST_NOW).await;
        assert!(first.is_clean(), "{first:?}");
        assert_eq!(server.request_count(), 1);

        // Equivalent URLs differing only in scheme (http vs https), casing, or default port must
        // map to the same CrlCacheKey and hit the cached CRL without issuing another request.
        for alias in [
            "HTTP://AWS-NITRO-ENCLAVES-CRL.S3.AMAZONAWS.COM:80/0",
            "https://aws-nitro-enclaves-crl.s3.amazonaws.com:443/0",
        ] {
            let mut alias_info = infos[0].clone();
            alias_info.crl_urls = vec![Url::parse(alias).unwrap()];
            let hit = client.check_chain_at(std::slice::from_ref(&alias_info), TEST_NOW).await;
            assert!(hit.is_clean(), "{alias}: {hit:?}");
        }
        assert_eq!(server.request_count(), 1, "canonical URL aliases must share one cache key");

        let mut zonal_opts = TestCrlOptions::valid_at(TEST_NOW);
        zonal_opts.revoked_serials.push(pki.zonal_serial.clone());
        set_ok(&server, 0, &pki.sign_zonal_crl(&zonal_opts));
        let second = client.check_chain_at(&infos[1..2], TEST_NOW).await;
        assert_eq!(server.request_count(), 2, "different issuer on shared URL must not hit cache");
        assert_eq!(second.revoked.len(), 1);
        assert_eq!(second.revoked[0].revocation_id, infos[1].revocation_id);

        let recheck_regional = client.check_chain_at(&infos[..1], TEST_NOW).await;
        assert!(recheck_regional.is_clean(), "{recheck_regional:?}");
        assert_eq!(server.request_count(), 2, "regional CRL should remain cached alongside zonal");
    }

    #[tokio::test]
    async fn real_aws_nitro_root_crl_advances_and_rejects_unexpired_rollback_replay() {
        let older_der = hex::decode(REAL_AWS_NITRO_ROOT_CRL_HEX).unwrap();
        let newer_der = hex::decode(REAL_AWS_NITRO_ROOT_CRL_NEWER_HEX).unwrap();
        let root_der = hex::decode(ROOT_HEX).unwrap();
        let inter1_der = hex::decode(INTER1_HEX).unwrap();

        let server = CrlTestServer::new(vec![CrlTestServer::ok(&older_der)]);
        let regional_plan = CertPlan {
            kind: CertKind::Ca,
            label: "regional CA".into(),
            cert: inter1_der,
            cert_hash: B256::ZERO,
            parent_cert_hash: B256::ZERO,
            revocation_id: B256::ZERO,
        };
        let mut infos = CertCrlInfo::from_cert_plans(&root_der, &[regional_plan]).unwrap();
        infos[0].crl_urls = vec![Url::parse(&server.url(0)).unwrap()];

        // 2026-12-20T12:00:00Z: both the Dec 19 and Dec 20 Root CRLs are unexpired here.
        let overlap_now = 1_797_768_000;
        let client = server.crl_client();
        let first = client.check_chain_at(&infos, overlap_now).await;
        assert!(first.is_clean(), "{first:?}");

        set_ok(&server, 0, &newer_der);
        let second = client.check_chain_at(&infos, overlap_now + 300).await;
        assert!(second.is_clean(), "{second:?}");

        set_ok(&server, 0, &older_der);
        let replay = client.check_chain_at(&infos, overlap_now + 600).await;
        assert!(!replay.is_clean());
        assert_eq!(replay.errors.len(), 1, "{replay:?}");
        assert_eq!(replay.errors[0].kind(), CrlErrorKind::Rollback);
        assert!(
            replay.errors[0].to_string().contains("CRL rollback error"),
            "expected rollback rejection, got: {:?}",
            replay.errors
        );
    }

    #[tokio::test]
    async fn cache_rejects_this_update_and_crl_number_rollbacks_across_expiry() {
        let server = CrlTestServer::new(vec![Vec::new(), Vec::new()]);
        let (pki, infos) = test_pki_and_infos(&server);
        let client = server.crl_client();

        let mut v10 = TestCrlOptions::valid_at(TEST_NOW);
        v10.next_update = Some(TEST_NOW + 120);
        v10.extensions_der.push(TestNitroPki::crl_number_extension_der(10));
        set_ok(&server, 0, &pki.sign_regional_crl(&v10));
        let first = client.check_chain_at(&infos[..1], TEST_NOW).await;
        assert!(first.is_clean(), "{first:?}");

        let mut v10_refreshed = v10.clone();
        v10_refreshed.next_update = Some(TEST_NOW + 3600);
        set_ok(&server, 0, &pki.sign_regional_crl(&v10_refreshed));
        let same = client.check_chain_at(&infos[..1], TEST_NOW + 120).await;
        assert!(same.is_clean(), "{same:?}");

        let mut v9_same_time = v10_refreshed.clone();
        v9_same_time.extensions_der = vec![TestNitroPki::crl_number_extension_der(9)];
        set_ok(&server, 0, &pki.sign_regional_crl(&v9_same_time));
        let num_rollback = client.check_chain_at(&infos[..1], TEST_NOW + 500).await;
        assert_eq!(num_rollback.errors.len(), 1, "{num_rollback:?}");
        assert_eq!(num_rollback.errors[0].kind(), CrlErrorKind::Rollback);
        let num_msg = num_rollback.errors[0].to_string();
        assert!(
            num_msg.contains("cRLNumber") && num_msg.contains("0x09") && num_msg.contains("0x0a"),
            "got: {num_msg}"
        );

        let mut older_time = TestCrlOptions::valid_at(TEST_NOW);
        older_time.this_update = TEST_NOW - 120;
        older_time.next_update = Some(TEST_NOW + 10_000);
        older_time.extensions_der.push(TestNitroPki::crl_number_extension_der(11));
        set_ok(&server, 0, &pki.sign_regional_crl(&older_time));
        let time_rollback = client.check_chain_at(&infos[..1], TEST_NOW + 5_000).await;
        assert_eq!(time_rollback.errors.len(), 1, "{time_rollback:?}");
        assert_eq!(time_rollback.errors[0].kind(), CrlErrorKind::Rollback);
        assert!(time_rollback.errors[0].to_string().contains("thisUpdate"));
    }

    #[tokio::test]
    async fn concurrent_cache_misses_coalesce_to_single_http_fetch() {
        let server = CrlTestServer::new(vec![Vec::new(), Vec::new()]);
        let (pki, infos) = test_pki_and_infos(&server);
        let opts = TestCrlOptions::valid_at(TEST_NOW);
        let regional_gate = CrlGate::new();
        let zonal_gate = CrlGate::new();
        server.set_response(
            0,
            CrlTestResponse::Gated {
                gate: regional_gate.clone(),
                response: Box::new(CrlTestResponse::Raw(CrlTestServer::ok(
                    &pki.sign_regional_crl(&opts),
                ))),
            },
        );
        server.set_response(
            1,
            CrlTestResponse::Gated {
                gate: zonal_gate.clone(),
                response: Box::new(CrlTestResponse::Raw(CrlTestServer::ok(
                    &pki.sign_zonal_crl(&opts),
                ))),
            },
        );

        let regional_key = CrlCacheKey::from_info(&infos[0].crl_urls[0], &infos[0]);
        let zonal_key = CrlCacheKey::from_info(&infos[1].crl_urls[0], &infos[1]);
        let client = server.crl_client();
        let mut handles = Vec::new();
        for _ in 0..8 {
            let client = client.clone();
            let infos = infos.clone();
            handles.push(tokio::spawn(async move {
                let res = client.check_chain_at(&infos, TEST_NOW).await;
                assert!(res.is_clean(), "{res:?}");
            }));
        }

        regional_gate.wait_entered().await;
        zonal_gate.wait_entered().await;
        wait_until(|| {
            client.cache.in_flight_waiter_count(&regional_key) == 8
                && client.cache.in_flight_waiter_count(&zonal_key) == 8
        })
        .await;
        regional_gate.release();
        zonal_gate.release();

        for handle in handles {
            handle.await.unwrap();
        }
        assert_eq!(
            server.request_count(),
            2,
            "8 concurrent cold-cache checks for 2 URLs should coalesce into 2 HTTP requests"
        );
    }

    #[tokio::test]
    async fn concurrent_failures_coalesce_without_convoy_and_next_attempt_retries() {
        let gate = CrlGate::new();
        let fail_503 =
            CrlTestResponse::Gated { gate: gate.clone(), response: Box::new(resp_503()) };
        let server =
            CrlTestServer::with_responses(vec![fail_503, CrlTestResponse::Raw(Vec::new())]);
        let (pki, infos) = test_pki_and_infos(&server);
        let opts = TestCrlOptions::valid_at(TEST_NOW);
        set_ok(&server, 1, &pki.sign_zonal_crl(&opts));

        let key = CrlCacheKey::from_info(&infos[0].crl_urls[0], &infos[0]);
        let client = server.crl_client();
        let mut handles = Vec::new();
        for _ in 0..8 {
            let client = client.clone();
            let infos = infos[..1].to_vec();
            handles.push(tokio::spawn(async move {
                let res = client.check_chain_at(&infos, TEST_NOW).await;
                assert_eq!(res.errors.len(), 1, "{res:?}");
                assert_eq!(res.errors[0].kind(), CrlErrorKind::HttpStatus);
            }));
        }

        gate.wait_entered().await;
        wait_until(|| client.cache.in_flight_waiter_count(&key) == 8).await;
        gate.release();

        for handle in handles {
            handle.await.unwrap();
        }
        assert_eq!(
            server.request_count(),
            1,
            "8 concurrent failing fetches must coalesce into 1 HTTP request with no convoy"
        );

        set_ok(&server, 0, &pki.sign_regional_crl(&opts));
        let recovered = client.check_chain_at(&infos[..1], TEST_NOW).await;
        assert!(recovered.is_clean(), "{recovered:?}");
        assert_eq!(server.request_count(), 2);
    }

    #[tokio::test]
    async fn cancelling_leader_does_not_abort_follower_waiting_on_in_flight_fetch() {
        let server = CrlTestServer::new(vec![Vec::new(), Vec::new()]);
        let (pki, infos) = test_pki_and_infos(&server);
        let opts = TestCrlOptions::valid_at(TEST_NOW);
        let gate = CrlGate::new();
        server.set_response(
            0,
            CrlTestResponse::Gated {
                gate: gate.clone(),
                response: Box::new(CrlTestResponse::Raw(CrlTestServer::ok(
                    &pki.sign_regional_crl(&opts),
                ))),
            },
        );

        let key = CrlCacheKey::from_info(&infos[0].crl_urls[0], &infos[0]);
        let client = server.crl_client();
        let leader_client = client.clone();
        let leader_infos = infos[..1].to_vec();
        let leader = tokio::spawn(async move {
            let _ = leader_client.check_chain_at(&leader_infos, TEST_NOW).await;
        });

        gate.wait_entered().await;
        wait_until(|| client.cache.in_flight_waiter_count(&key) == 1).await;

        let follower_client = client.clone();
        let follower_infos = infos[..1].to_vec();
        let follower = tokio::spawn(async move {
            let res = follower_client.check_chain_at(&follower_infos, TEST_NOW).await;
            assert!(res.is_clean(), "{res:?}");
        });

        wait_until(|| client.cache.in_flight_waiter_count(&key) == 2).await;

        leader.abort();
        let _ = leader.await;
        wait_until(|| client.cache.in_flight_waiter_count(&key) == 1).await;

        gate.release();
        follower.await.unwrap();
        assert_eq!(server.request_count(), 1);
    }

    #[tokio::test]
    async fn cancelling_all_waiters_aborts_in_flight_fetch_and_cleans_up() {
        let server = CrlTestServer::new(vec![Vec::new(), Vec::new()]);
        let (pki, infos) = test_pki_and_infos(&server);
        let opts = TestCrlOptions::valid_at(TEST_NOW);
        let gate = CrlGate::new();
        server.set_response(
            0,
            CrlTestResponse::Gated {
                gate: gate.clone(),
                response: Box::new(CrlTestResponse::Raw(CrlTestServer::ok(
                    &pki.sign_regional_crl(&opts),
                ))),
            },
        );

        let client = server.crl_client();
        let waiter_client = client.clone();
        let waiter_infos = infos[..1].to_vec();
        let waiter = tokio::spawn(async move {
            let _ = waiter_client.check_chain_at(&waiter_infos, TEST_NOW).await;
        });

        gate.wait_entered().await;
        assert_eq!(client.cache.in_flight_len(), 1);

        waiter.abort();
        let _ = waiter.await;

        // The background worker must observe `tx.closed()` and clear `in_flight` even while the
        // HTTP server has not released its response.
        wait_until(|| client.cache.in_flight_len() == 0).await;

        gate.release();
        set_ok(&server, 0, &pki.sign_regional_crl(&opts));
        let subsequent = client.check_chain_at(&infos[..1], TEST_NOW).await;
        assert!(subsequent.is_clean(), "{subsequent:?}");
        assert_eq!(server.request_count(), 2);
    }

    #[tokio::test]
    async fn concurrent_misses_on_shared_key_evaluate_each_certificate_serial() {
        let server = CrlTestServer::new(vec![Vec::new(), Vec::new()]);
        let (pki, infos) = test_pki_and_infos(&server);
        let mut opts = TestCrlOptions::valid_at(TEST_NOW);
        opts.revoked_serials.push(pki.regional_serial.clone());
        let gate = CrlGate::new();
        server.set_response(
            0,
            CrlTestResponse::Gated {
                gate: gate.clone(),
                response: Box::new(CrlTestResponse::Raw(CrlTestServer::ok(
                    &pki.sign_regional_crl(&opts),
                ))),
            },
        );

        let revoked_info = infos[0].clone();
        let mut clean_info = infos[0].clone();
        clean_info.serial_number = vec![0x99, 0x88, 0x77, 0x66];
        let key = CrlCacheKey::from_info(&revoked_info.crl_urls[0], &revoked_info);

        let client = server.crl_client();
        let c1 = client.clone();
        let c2 = client.clone();
        let revoked_task = tokio::spawn(async move {
            let res = c1.check_chain_at(std::slice::from_ref(&revoked_info), TEST_NOW).await;
            assert_eq!(res.revoked.len(), 1, "{res:?}");
            assert!(res.errors.is_empty(), "{res:?}");
        });
        let clean_task = tokio::spawn(async move {
            let res = c2.check_chain_at(std::slice::from_ref(&clean_info), TEST_NOW).await;
            assert!(res.is_clean(), "{res:?}");
        });

        gate.wait_entered().await;
        wait_until(|| client.cache.in_flight_waiter_count(&key) == 2).await;
        gate.release();

        revoked_task.await.unwrap();
        clean_task.await.unwrap();
        assert_eq!(server.request_count(), 1, "shared key must coalesce into one HTTP request");
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn crl_cache_records_lookups_next_update_timestamp_and_prunes_expired_watermarks() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            let runtime =
                tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async {
                let server =
                    CrlTestServer::new(vec![Vec::new(), CrlTestServer::ok(b"invalid DER")]);
                let (pki, infos) = test_pki_and_infos(&server);
                let mut opts = TestCrlOptions::valid_at(TEST_NOW);
                let first_next_update = TEST_NOW + 600;
                opts.next_update = Some(first_next_update);
                set_ok(&server, 0, &pki.sign_regional_crl(&opts));

                let client = server.crl_client();
                // First pass: 2 misses (index 0 succeeds, index 1 fails parse).
                let first = client.check_chain_at(&infos, TEST_NOW).await;
                assert_eq!(first.errors.len(), 1);
                assert_eq!(client.cache.entry_count(), 1);

                // Second pass at +100s: index 0 hits cache, index 1 misses & fails parse.
                let second = client.check_chain_at(&infos, TEST_NOW + 100).await;
                assert_eq!(second.errors.len(), 1);

                // Third pass past nextUpdate with 503 on index 0: actively checked expired entry is
                // retained for CRL_CACHE_TTL and keeps publishing the expired nextUpdate timestamp
                // so `metric - time() <= 0` alerts accurately even when checks fail.
                server.set_response(0, resp_503());
                let third = client.check_chain_at(&infos, TEST_NOW + 650).await;
                assert_eq!(third.errors.len(), 2);
                assert_eq!(client.cache.entry_count(), 1);
                // Snapshot once after the expired 503 pass (DebuggingRecorder resets values on
                // snapshot): verify lookup counts and that the gauge kept the expired nextUpdate.
                let pre_recovery = snapshotter.snapshot().into_vec();
                let count_lookups = |snap: &[(
                    metrics_util::CompositeKey,
                    Option<metrics::Unit>,
                    Option<metrics::SharedString>,
                    DebugValue,
                )],
                                     outcome: &str|
                 -> u64 {
                    snap.iter()
                        .filter(|(key, _, _, _)| {
                            key.key().name() == "base_registrar.crl_cache_lookup_total"
                                && key
                                    .key()
                                    .labels()
                                    .any(|l| l.key() == "outcome" && l.value() == outcome)
                        })
                        .map(|(_, _, _, value)| match value {
                            DebugValue::Counter(count) => *count,
                            other => panic!("expected counter, got {other:?}"),
                        })
                        .sum()
                };
                assert_eq!(count_lookups(&pre_recovery, RegistrarMetrics::CACHE_LOOKUP_MISS), 5);
                assert_eq!(count_lookups(&pre_recovery, RegistrarMetrics::CACHE_LOOKUP_HIT), 1);
                assert_eq!(gauge_in_snapshot(&pre_recovery), Some(first_next_update as f64));

                // Recovery publishes the new nextUpdate timestamp and counts 1 more miss.
                let recovered_next_update = TEST_NOW + 4650;
                let mut recovered_opts = TestCrlOptions::valid_at(TEST_NOW + 650);
                recovered_opts.next_update = Some(recovered_next_update);
                set_ok(&server, 0, &pki.sign_regional_crl(&recovered_opts));
                let fourth = client.check_chain_at(&infos[..1], TEST_NOW + 650).await;
                assert!(fourth.is_clean(), "{fourth:?}");
                let post_recovery = snapshotter.snapshot().into_vec();
                assert_eq!(count_lookups(&post_recovery, RegistrarMetrics::CACHE_LOOKUP_MISS), 1);
                assert_eq!(gauge_in_snapshot(&post_recovery), Some(recovered_next_update as f64));

                // Once the expired entry is no longer checked past CRL_CACHE_TTL, pruning removes it
                // and the gauge retains its last observed timestamp.
                client.cache.prune_expired(recovered_next_update + 301);
                assert_eq!(client.cache.entry_count(), 0);
            });
        });
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn min_next_update_gauge_tracks_earliest_unexpired_crl_across_keys() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            let runtime =
                tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async {
                let server = CrlTestServer::new(vec![Vec::new(), Vec::new()]);
                let (pki, infos) = test_pki_and_infos(&server);
                let client = server.crl_client();

                // Cold-start failure leaves the #[no_zero] gauge absent.
                server.set_response(0, resp_503());
                let cold = client.check_chain_at(&infos[..1], TEST_NOW).await;
                assert_eq!(cold.errors.len(), 1);
                assert_eq!(min_next_update_gauge(&snapshotter), None);

                // Regional valid +3600s, Zonal valid +1000s -> gauge reports earliest (TEST_NOW + 1000).
                let mut reg_opts = TestCrlOptions::valid_at(TEST_NOW);
                reg_opts.next_update = Some(TEST_NOW + 3600);
                let mut zon_opts = TestCrlOptions::valid_at(TEST_NOW);
                zon_opts.next_update = Some(TEST_NOW + 1000);
                set_ok(&server, 0, &pki.sign_regional_crl(&reg_opts));
                set_ok(&server, 1, &pki.sign_zonal_crl(&zon_opts));

                let ok = client.check_chain_at(&infos, TEST_NOW).await;
                assert!(ok.is_clean(), "{ok:?}");
                assert_eq!(min_next_update_gauge(&snapshotter), Some((TEST_NOW + 1000) as f64));

                // At +400s (past 5m TTL), Regional refreshes while Zonal fails 503; gauge still
                // reports Zonal's earlier nextUpdate (TEST_NOW + 1000) until it expires.
                let mut reg_refreshed = TestCrlOptions::valid_at(TEST_NOW + 400);
                reg_refreshed.next_update = Some(TEST_NOW + 4400);
                set_ok(&server, 0, &pki.sign_regional_crl(&reg_refreshed));
                server.set_response(1, resp_503());

                let degraded = client.check_chain_at(&infos, TEST_NOW + 400).await;
                assert_eq!(degraded.errors.len(), 1);
                assert_eq!(min_next_update_gauge(&snapshotter), Some((TEST_NOW + 1000) as f64));
                assert_eq!(client.cache.entry_count(), 2);

                // At +1001s (past Zonal's nextUpdate), Zonal is still actively checked and failing
                // while Regional stays healthy across alternating single-key checks. Zonal must stay
                // retained so Regional's healthy check does not mask the expired Zonal CRL.
                let mut reg_refreshed2 = TestCrlOptions::valid_at(TEST_NOW + 1001);
                reg_refreshed2.next_update = Some(TEST_NOW + 5001);
                set_ok(&server, 0, &pki.sign_regional_crl(&reg_refreshed2));

                let zonal_expired = client.check_chain_at(&infos[1..2], TEST_NOW + 1001).await;
                assert_eq!(zonal_expired.errors.len(), 1);
                assert_eq!(client.cache.entry_count(), 2);

                let regional_healthy = client.check_chain_at(&infos[..1], TEST_NOW + 1005).await;
                assert!(regional_healthy.is_clean(), "{regional_healthy:?}");
                assert_eq!(client.cache.entry_count(), 2);
                assert_eq!(min_next_update_gauge(&snapshotter), Some((TEST_NOW + 1000) as f64));

                // Once Zonal is no longer checked for more than CRL_CACHE_TTL (+1302s), it ages out
                // and only Regional's cached entry remains in the cache and gauge.
                let after_prune = client.check_chain_at(&infos[..1], TEST_NOW + 1302).await;
                assert!(after_prune.is_clean(), "{after_prune:?}");
                assert_eq!(client.cache.entry_count(), 1);
                assert_eq!(min_next_update_gauge(&snapshotter), Some((TEST_NOW + 5001) as f64));
            });
        });
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn retired_unexpired_key_ages_out_of_gauge_while_retaining_rollback_watermark() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            let runtime =
                tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async {
                let server = CrlTestServer::new(vec![Vec::new(), Vec::new()]);
                let (pki, infos) = test_pki_and_infos(&server);
                let client = server.crl_client();

                let mut reg_opts = TestCrlOptions::valid_at(TEST_NOW);
                reg_opts.next_update = Some(TEST_NOW + 3_600);
                let mut zon_v10 = TestCrlOptions::valid_at(TEST_NOW);
                zon_v10.next_update = Some(TEST_NOW + 1_800);
                zon_v10.extensions_der.push(TestNitroPki::crl_number_extension_der(10));
                set_ok(&server, 0, &pki.sign_regional_crl(&reg_opts));
                set_ok(&server, 1, &pki.sign_zonal_crl(&zon_v10));

                assert!(client.check_chain_at(&infos, TEST_NOW).await.is_clean());
                assert_eq!(min_next_update_gauge(&snapshotter), Some((TEST_NOW + 1_800) as f64));

                // Refresh Regional at +300s (past its initial TTL) while Zonal is still at the
                // inclusive 300s active boundary and continues setting the minimum.
                let mut reg_v2 = TestCrlOptions::valid_at(TEST_NOW + 300);
                reg_v2.next_update = Some(TEST_NOW + 4_300);
                set_ok(&server, 0, &pki.sign_regional_crl(&reg_v2));
                assert!(client.check_chain_at(&infos[..1], TEST_NOW + 300).await.is_clean());
                assert_eq!(min_next_update_gauge(&snapshotter), Some((TEST_NOW + 1_800) as f64));

                // At +301s, Regional is a cache hit (no insert_checked), and retired Zonal is past
                // CRL_CACHE_TTL but still unexpired (+1800s). Zonal must stay retained for rollback
                // protection while aging out of the gauge so it cannot false-page on expiry.
                assert!(client.check_chain_at(&infos[..1], TEST_NOW + 301).await.is_clean());
                assert_eq!(client.cache.entry_count(), 2);
                assert_eq!(min_next_update_gauge(&snapshotter), Some((TEST_NOW + 4_300) as f64));

                // A later Regional refresh still excludes retired Zonal from the gauge.
                let mut reg_v3 = TestCrlOptions::valid_at(TEST_NOW + 600);
                reg_v3.next_update = Some(TEST_NOW + 4_600);
                set_ok(&server, 0, &pki.sign_regional_crl(&reg_v3));
                assert!(client.check_chain_at(&infos[..1], TEST_NOW + 600).await.is_clean());
                assert_eq!(client.cache.entry_count(), 2);
                assert_eq!(min_next_update_gauge(&snapshotter), Some((TEST_NOW + 4_600) as f64));

                // Replaying an older CRL for Zonal before its max_next_update_secs is still
                // rejected by the retained rollback watermark, and checking Zonal makes it active
                // in the gauge again.
                let mut zon_v9 = TestCrlOptions::valid_at(TEST_NOW);
                zon_v9.next_update = Some(TEST_NOW + 1_800);
                zon_v9.extensions_der.push(TestNitroPki::crl_number_extension_der(9));
                set_ok(&server, 1, &pki.sign_zonal_crl(&zon_v9));
                let replay = client.check_chain_at(&infos[1..2], TEST_NOW + 601).await;
                assert_eq!(replay.errors.len(), 1, "{replay:?}");
                assert_eq!(replay.errors[0].kind(), CrlErrorKind::Rollback);
                assert_eq!(min_next_update_gauge(&snapshotter), Some((TEST_NOW + 1_800) as f64));
            });
        });
    }

    #[tokio::test]
    async fn panicking_fetch_cleans_up_in_flight_slot_and_allows_retry() {
        let server = CrlTestServer::new(vec![Vec::new()]);
        let (pki, infos) = test_pki_and_infos(&server);
        let key = CrlCacheKey::from_info(&infos[0].crl_urls[0], &infos[0]);
        let cache = CrlCache::new();

        let err = cache
            .get_or_fetch(key.clone(), || TEST_NOW, || async { panic!("boom") })
            .await
            .unwrap_err();
        assert_eq!(err.kind(), CrlErrorKind::Internal);
        assert!(err.to_string().contains("boom"), "got: {err}");
        assert_eq!(cache.in_flight_len(), 0);

        let opts = TestCrlOptions::valid_at(TEST_NOW);
        let verified = VerifiedCrl::from_der(
            &infos[0].crl_urls[0],
            &pki.sign_regional_crl(&opts),
            &infos[0].issuer_der,
            &infos[0].issuer_public_key,
            TEST_NOW,
        )
        .unwrap();
        let recovered = cache
            .get_or_fetch(key, || TEST_NOW, move || async move { Ok((verified, TEST_NOW)) })
            .await
            .unwrap();
        assert!(!recovered.is_revoked(&infos[0].serial_number));
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn standalone_cache_canonicalizes_key_and_updates_gauge_on_insert() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            let runtime =
                tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async {
                let server = CrlTestServer::new(vec![Vec::new(), Vec::new()]);
                let (pki, infos) = test_pki_and_infos(&server);
                let http_url =
                    Url::parse("http://aws-nitro-enclaves-crl.s3.amazonaws.com/0").unwrap();
                let https_url =
                    Url::parse("https://aws-nitro-enclaves-crl.s3.amazonaws.com/0").unwrap();
                let key_http = CrlCacheKey::new(
                    &http_url,
                    infos[0].issuer_der.clone(),
                    infos[0].issuer_public_key.clone(),
                );
                let key_https = CrlCacheKey::new(
                    &https_url,
                    infos[0].issuer_der.clone(),
                    infos[0].issuer_public_key.clone(),
                );
                assert_eq!(key_http, key_https);
                assert_eq!(key_http.crl_url(), &https_url);
                assert_eq!(key_http.issuer_der(), infos[0].issuer_der.as_slice());
                assert_eq!(key_http.issuer_public_key(), infos[0].issuer_public_key.as_slice());

                let cache = CrlCache::new();
                let mut opts = TestCrlOptions::valid_at(TEST_NOW);
                opts.next_update = Some(TEST_NOW + 1_200);
                let verified = VerifiedCrl::from_der(
                    &http_url,
                    &pki.sign_regional_crl(&opts),
                    &infos[0].issuer_der,
                    &infos[0].issuer_public_key,
                    TEST_NOW,
                )
                .unwrap();
                cache
                    .get_or_fetch(
                        key_http,
                        || TEST_NOW,
                        move || async move { Ok((verified, TEST_NOW)) },
                    )
                    .await
                    .unwrap();
                assert_eq!(min_next_update_gauge(&snapshotter), Some((TEST_NOW + 1_200) as f64));
            });
        });
    }
}
