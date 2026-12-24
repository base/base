//! Reusable Nitro enclave proof pool.

use std::{
    fmt,
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use base_proof_host::{BackendError, Metrics, ProofRunner, ProverConfig, ProverError};
use base_proof_primitives::{ProofRequest, ProofResult};
use base_proof_tee_nitro_enclave::{
    EnclaveClient, EnclaveLinkError, EncodedProveRequest, Oracle, PayloadRetention,
    ProveEncodedOutcome,
};
use thiserror::Error;
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::{
    AfterProveReport, EnclaveStatsTarget, NitroHostError, NitroHostMetrics,
    registration::{RegistrationChecker, RegistrationError},
};

/// Maximum number of concurrent proof requests per enclave.
///
/// Proving is CPU- and memory-intensive. The enclave does not reject concurrent
/// requests itself; it would serialize them under load, adding queueing latency
/// and resource pressure. The pool enforces the limit host-side so callers can
/// back off and retry instead of piling up.
pub const MAX_CONCURRENT_PROOF_REQUESTS_PER_ENCLAVE: usize = 1;

/// Initial per-enclave cooldown duration after an [`base_proof_tee_nitro_enclave::EnclaveFailure::Busy`] rejection.
pub const DEFAULT_ENCLAVE_BUSY_INITIAL_BACKOFF: Duration = Duration::from_secs(15);

/// Maximum per-enclave cooldown duration after consecutive `Busy` rejections.
pub const DEFAULT_ENCLAVE_BUSY_MAX_BACKOFF: Duration = Duration::from_secs(300);

/// RAII reservation of one enclave slot in a [`NitroEnclavePool`].
///
/// Acquired before claiming a worker job via [`NitroEnclavePool::try_reserve_enclave`] and
/// consumed by [`EnclaveReservation::prove`] so concurrent claim polls cannot race for the same
/// enclave permit and a reservation can only prove against its owning pool. Dropping the
/// reservation releases the enclave permit automatically.
#[derive(Debug)]
pub struct EnclaveReservation {
    pool: Arc<NitroEnclavePool>,
    index: usize,
    permit: OwnedSemaphorePermit,
}

impl EnclaveReservation {
    /// Returns the zero-based index of the reserved enclave within its pool.
    #[must_use]
    pub const fn enclave_index(&self) -> usize {
        self.index
    }

    /// Proves one request starting on the reserved enclave, building the witness once and falling
    /// back to other valid enclaves if an enclave rejects the request as `Busy`. Releases the slot
    /// permit on completion or drop.
    pub async fn prove(
        self,
        request: ProofRequest,
    ) -> Result<ProofResult, ProverError<NitroHostError>> {
        let pool = Arc::clone(&self.pool);
        let dispatch_pool = Arc::clone(&pool);
        let l2_block = request.claimed_l2_block_number;
        pool.runner
            .prove_block_with(
                request,
                Oracle::empty(),
                Metrics::PROVER_NITRO,
                |oracle| async move {
                    let encoded = NitroEnclavePool::encode_witness(oracle)?;
                    let send_pool = Arc::clone(&dispatch_pool);
                    dispatch_pool
                        .dispatch_with_fallback(
                            l2_block,
                            self,
                            encoded,
                            move |index, payload, retention| {
                                let client = Arc::clone(&send_pool.enclaves[index].enclave_client);
                                async move {
                                    client
                                        .prove_encoded(payload, retention)
                                        .await
                                        .map_err(NitroHostError::Link)
                                }
                            },
                        )
                        .await
                },
            )
            .await
    }
}

#[derive(Debug, Default)]
struct BusyState {
    consecutive_busy_count: u32,
    cooldown_until: Option<Instant>,
}

impl BusyState {
    fn is_cooling_down(&self, now: Instant) -> bool {
        self.cooldown_until.is_some_and(|until| now < until)
    }

    fn record_busy(&mut self, now: Instant) -> Duration {
        let shift = self.consecutive_busy_count.min(31);
        let multiplier = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
        let cooldown = DEFAULT_ENCLAVE_BUSY_INITIAL_BACKOFF
            .saturating_mul(multiplier)
            .min(DEFAULT_ENCLAVE_BUSY_MAX_BACKOFF);
        self.consecutive_busy_count = self.consecutive_busy_count.saturating_add(1);
        self.cooldown_until = Some(now + cooldown);
        cooldown
    }

    const fn clear(&mut self) {
        self.consecutive_busy_count = 0;
        self.cooldown_until = None;
    }
}

struct EnclaveSlot {
    enclave_client: Arc<EnclaveClient>,
    prove_permit: Arc<Semaphore>,
    stats_target: Arc<EnclaveStatsTarget>,
    busy_state: Mutex<BusyState>,
}

/// Reusable host-side pool for proving through one or more Nitro enclaves.
///
/// The pool owns enclave clients, a shared [`ProofRunner`], per-enclave
/// concurrency permits, telemetry targets, optional registration checks, and
/// multi-enclave signer selection.
pub struct NitroEnclavePool {
    runner: ProofRunner,
    enclaves: Vec<EnclaveSlot>,
    checker: Option<Arc<RegistrationChecker>>,
    stats_cancel: CancellationToken,
    preferred_start: AtomicUsize,
}

impl fmt::Debug for NitroEnclavePool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NitroEnclavePool")
            .field("enclave_count", &self.enclaves.len())
            .field("has_registration_checker", &self.checker.is_some())
            .finish()
    }
}

impl Drop for NitroEnclavePool {
    fn drop(&mut self) {
        self.stats_cancel.cancel();
    }
}

impl NitroEnclavePool {
    /// Create a pool with one enclave client.
    pub fn new(config: ProverConfig, enclave_client: Arc<EnclaveClient>) -> Self {
        Self::new_multi(config, vec![enclave_client])
    }

    /// Create a pool with multiple enclave clients.
    ///
    /// # Panics
    ///
    /// Panics if `enclave_clients` is empty.
    pub fn new_multi(config: ProverConfig, enclave_clients: Vec<Arc<EnclaveClient>>) -> Self {
        assert!(!enclave_clients.is_empty(), "at least one enclave client is required");
        let stats_cancel = CancellationToken::new();
        let enclaves = enclave_clients
            .into_iter()
            .enumerate()
            .map(|(enclave_index, enclave_client)| {
                let stats_target =
                    Arc::new(EnclaveStatsTarget::new(enclave_index, Arc::clone(&enclave_client)));
                EnclaveSlot {
                    enclave_client,
                    prove_permit: Arc::new(Semaphore::new(
                        MAX_CONCURRENT_PROOF_REQUESTS_PER_ENCLAVE,
                    )),
                    stats_target,
                    busy_state: Mutex::new(BusyState::default()),
                }
            })
            .collect();

        Self {
            runner: ProofRunner::new(config),
            enclaves,
            checker: None,
            stats_cancel,
            preferred_start: AtomicUsize::new(0),
        }
    }

    /// Attach a registration checker used to select valid enclave signers.
    ///
    /// The checker must have been built from the exact same enclave client `Arc`s
    /// in the same order as this pool. The valid-signer indices returned by
    /// the checker are relative to that list, so accepting a different list
    /// could route proofs to an enclave that was not validated.
    pub fn with_registration_checker(
        mut self,
        checker: Arc<RegistrationChecker>,
    ) -> Result<Self, NitroEnclavePoolError> {
        self.validate_registration_checker(&checker)?;
        self.checker = Some(checker);
        Ok(self)
    }

    /// Returns the configured enclave clients.
    pub fn enclave_clients(&self) -> Vec<Arc<EnclaveClient>> {
        self.enclaves.iter().map(|enclave| Arc::clone(&enclave.enclave_client)).collect()
    }

    /// Returns the shared per-enclave telemetry targets in configured enclave order.
    pub fn stats_targets(&self) -> Vec<Arc<EnclaveStatsTarget>> {
        self.enclaves.iter().map(|enclave| Arc::clone(&enclave.stats_target)).collect()
    }

    /// Cancel any in-flight post-prove enclave stats tasks owned by this pool.
    pub fn cancel_stats(&self) {
        self.stats_cancel.cancel();
    }

    #[cfg(test)]
    pub(crate) fn stats_cancelled(&self) -> bool {
        self.stats_cancel.is_cancelled()
    }

    /// Attempts to reserve one valid, locally available enclave slot.
    ///
    /// Returns `Ok(None)` when every enclave is either holding a permit or in `Busy` cooldown, or
    /// when none of the currently valid enclaves has an available slot. The returned
    /// [`EnclaveReservation`] holds the slot's concurrency permit until consumed by
    /// [`EnclaveReservation::prove`] or dropped.
    pub async fn try_reserve_enclave(
        self: &Arc<Self>,
    ) -> Result<Option<EnclaveReservation>, RegistrationError> {
        self.try_reserve_matching(|_| true).await
    }

    async fn try_reserve_matching(
        self: &Arc<Self>,
        allow: impl Fn(usize) -> bool,
    ) -> Result<Option<EnclaveReservation>, RegistrationError> {
        let start = self.preferred_start.load(Ordering::Relaxed) % self.enclaves.len();
        let Some(checker) = &self.checker else {
            let len = self.enclaves.len();
            return Ok((0..len)
                .map(|offset| (start + offset) % len)
                .filter(|&index| allow(index))
                .find_map(|index| self.try_acquire_slot(index)));
        };

        checker
            .select_first_valid_enclave(
                start,
                |index| allow(index) && self.is_enclave_locally_available(index, Instant::now()),
                |valid| self.try_acquire_slot(valid.index),
            )
            .await
    }

    fn encode_witness(witness: Oracle) -> Result<EncodedProveRequest, NitroHostError> {
        let preimages = witness.into_preimages().map_err(NitroHostError::Enclave)?;
        let encoded = EncodedProveRequest::encode(preimages).map_err(NitroHostError::Link)?;
        #[cfg(feature = "metrics")]
        Metrics::witness_size_bytes(Metrics::PROVER_NITRO)
            .record(encoded.total_value_bytes() as f64);
        Ok(encoded)
    }

    fn is_enclave_cooling_down(&self, index: usize, now: Instant) -> bool {
        self.enclaves[index]
            .busy_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_cooling_down(now)
    }

    fn is_enclave_locally_available(&self, index: usize, now: Instant) -> bool {
        self.enclaves[index].prove_permit.available_permits() > 0
            && !self.is_enclave_cooling_down(index, now)
    }

    fn try_acquire_slot(self: &Arc<Self>, index: usize) -> Option<EnclaveReservation> {
        // Acquire the concurrency permit before checking cooldown. Paired with calling
        // `mark_enclave_busy` before dropping the permit on `Busy`, this closes the check-then-
        // acquire window where a concurrent reservation could slip in before cooldown is visible.
        let permit = Arc::clone(&self.enclaves[index].prove_permit).try_acquire_owned().ok()?;
        if self.is_enclave_cooling_down(index, Instant::now()) {
            drop(permit);
            return None;
        }
        Some(EnclaveReservation { pool: Arc::clone(self), index, permit })
    }

    fn mark_enclave_busy(&self, index: usize) -> Duration {
        let now = Instant::now();
        let cooldown = self.enclaves[index]
            .busy_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record_busy(now);
        let next = (index + 1) % self.enclaves.len();
        self.preferred_start.store(next, Ordering::Relaxed);
        cooldown
    }

    fn clear_enclave_busy(&self, index: usize) {
        self.enclaves[index]
            .busy_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    async fn dispatch_with_fallback<F, Fut>(
        self: &Arc<Self>,
        l2_block: u64,
        initial: EnclaveReservation,
        encoded: EncodedProveRequest,
        mut send: F,
    ) -> Result<ProofResult, BackendError<NitroHostError>>
    where
        F: FnMut(usize, EncodedProveRequest, PayloadRetention) -> Fut,
        Fut: Future<Output = Result<ProveEncodedOutcome, NitroHostError>>,
    {
        let mut tried = Vec::with_capacity(self.enclaves.len());
        let (mut reservation, mut payload) = (initial, encoded);

        loop {
            let EnclaveReservation { index, permit, .. } = reservation;
            tried.push(index);
            let has_untried_enclaves = tried.len() < self.enclaves.len();
            let retention = if has_untried_enclaves {
                PayloadRetention::RetainForFallback
            } else {
                PayloadRetention::DropAfterWrite
            };
            let mut report = AfterProveReport::new(
                Arc::clone(&self.enclaves[index].stats_target),
                self.stats_cancel.clone(),
            );
            match send(index, payload, retention).await {
                Ok(ProveEncodedOutcome::Proved(result)) => {
                    report.mark_succeeded();
                    drop(report);
                    self.clear_enclave_busy(index);
                    drop(permit);
                    return Ok(*result);
                }
                Ok(ProveEncodedOutcome::Busy(retry_payload)) => {
                    drop(report);
                    let enclave_label = index.to_string();
                    NitroHostMetrics::record_busy_rejection(&enclave_label);
                    let cooldown = self.mark_enclave_busy(index);
                    drop(permit);

                    if !has_untried_enclaves {
                        drop(retry_payload);
                        warn!(
                            l2_block,
                            enclave_index = index,
                            cooldown_secs = cooldown.as_secs(),
                            "enclave returned busy; no untried enclaves remain"
                        );
                        return Err(BackendError::Busy);
                    }

                    let now = Instant::now();
                    let has_local_fallback = (0..self.enclaves.len()).any(|candidate| {
                        !tried.contains(&candidate)
                            && self.is_enclave_locally_available(candidate, now)
                    });
                    if !has_local_fallback {
                        drop(retry_payload);
                        warn!(
                            l2_block,
                            enclave_index = index,
                            cooldown_secs = cooldown.as_secs(),
                            "enclave returned busy; no untried enclave is locally available"
                        );
                        return Err(BackendError::Busy);
                    }

                    let Some(retry_payload) = retry_payload else {
                        NitroHostMetrics::record_busy_payload_dropped(&enclave_label);
                        warn!(
                            l2_block,
                            enclave_index = index,
                            cooldown_secs = cooldown.as_secs(),
                            "enclave returned busy after payload was dropped; cannot fall back"
                        );
                        return Err(BackendError::Busy);
                    };

                    let next = match self
                        .try_reserve_matching(|candidate| !tried.contains(&candidate))
                        .await
                    {
                        Ok(Some(next)) => next,
                        Ok(None) => {
                            drop(retry_payload);
                            warn!(
                                l2_block,
                                enclave_index = index,
                                cooldown_secs = cooldown.as_secs(),
                                "enclave returned busy; no valid fallback enclave available"
                            );
                            return Err(BackendError::Busy);
                        }
                        Err(error) => {
                            drop(retry_payload);
                            warn!(
                                l2_block,
                                enclave_index = index,
                                cooldown_secs = cooldown.as_secs(),
                                error = %error,
                                "failed to revalidate fallback enclaves after busy rejection"
                            );
                            return Err(BackendError::Busy);
                        }
                    };

                    let fallback_label = next.index.to_string();
                    NitroHostMetrics::record_busy_fallback(&fallback_label);
                    info!(
                        l2_block,
                        busy_enclave_index = index,
                        fallback_enclave_index = next.index,
                        cooldown_secs = cooldown.as_secs(),
                        "enclave returned busy; falling back to sibling enclave"
                    );
                    reservation = next;
                    payload = retry_payload;
                }
                Err(error) => {
                    drop(report);
                    if matches!(error, NitroHostError::Link(EnclaveLinkError::Enclave(_))) {
                        self.clear_enclave_busy(index);
                    }
                    drop(permit);
                    return Err(BackendError::Failed(error));
                }
            }
        }
    }

    fn validate_registration_checker(
        &self,
        checker: &RegistrationChecker,
    ) -> Result<(), NitroEnclavePoolError> {
        let checker_enclave_clients = checker.enclave_clients();
        let first_mismatch_index =
            (checker_enclave_clients.len() == self.enclaves.len()).then(|| {
                self.enclaves.iter().zip(checker_enclave_clients.iter()).position(
                    |(enclave, checker_enclave_client)| {
                        !Arc::ptr_eq(&enclave.enclave_client, checker_enclave_client)
                    },
                )
            });

        match first_mismatch_index {
            Some(None) => Ok(()),
            Some(Some(index)) => Err(NitroEnclavePoolError::RegistrationCheckerMismatch {
                pool_enclave_client_count: self.enclaves.len(),
                checker_enclave_client_count: checker_enclave_clients.len(),
                first_mismatch_index: Some(index),
            }),
            None => Err(NitroEnclavePoolError::RegistrationCheckerMismatch {
                pool_enclave_client_count: self.enclaves.len(),
                checker_enclave_client_count: checker_enclave_clients.len(),
                first_mismatch_index: None,
            }),
        }
    }
}

/// Error returned when configuring a [`NitroEnclavePool`].
#[derive(Debug, Error)]
pub enum NitroEnclavePoolError {
    /// Registration checker enclave client list does not match the pool enclave client list.
    #[error(
        "registration checker enclave clients do not match pool enclave clients: pool has \
         {pool_enclave_client_count}, checker has {checker_enclave_client_count}, first mismatch \
         index: {first_mismatch_index:?}"
    )]
    RegistrationCheckerMismatch {
        /// Number of enclave clients configured in the pool.
        pool_enclave_client_count: usize,
        /// Number of enclave clients configured in the registration checker.
        checker_enclave_client_count: usize,
        /// First index with a different enclave client when both lists have equal length.
        first_mismatch_index: Option<usize>,
    },
}

#[cfg(test)]
mod tests {

    use std::sync::atomic::Ordering;

    use alloy_genesis::ChainConfig;
    use base_common_genesis::RollupConfig;
    use base_proof_tee_nitro_enclave::{
        EnclaveFailure, EnclaveRequest, EnclaveResponse, Frame, Server as EnclaveServer,
    };
    use tokio::{io::duplex, sync::Notify};

    use super::*;
    use crate::test_utils::MockRegistry;

    fn test_prover_config() -> ProverConfig {
        ProverConfig {
            l1_eth_url: "http://127.0.0.1:1".to_string(),
            l2_eth_url: "http://127.0.0.1:1".to_string(),
            l2_node_url: "http://127.0.0.1:1".to_string(),
            l1_beacon_url: "http://127.0.0.1:1".to_string(),
            l2_chain_id: 0,
            rollup_config: RollupConfig::default(),
            l1_config: ChainConfig::default(),
            enable_experimental_witness_endpoint: false,
        }
    }

    fn test_pool() -> Arc<NitroEnclavePool> {
        let server = Arc::new(EnclaveServer::new_local().unwrap());
        let enclave_client = Arc::new(EnclaveClient::in_process(server));
        Arc::new(NitroEnclavePool::new(test_prover_config(), enclave_client))
    }

    fn multi_pool(count: usize) -> Arc<NitroEnclavePool> {
        let clients = (0..count)
            .map(|_| {
                Arc::new(EnclaveClient::in_process(Arc::new(EnclaveServer::new_local().unwrap())))
            })
            .collect();
        Arc::new(NitroEnclavePool::new_multi(test_prover_config(), clients))
    }

    async fn signer_for(enclave_client: &EnclaveClient) -> alloy_primitives::Address {
        enclave_client.signer_address().await.unwrap()
    }

    #[tokio::test]
    async fn try_reserve_enclave_returns_none_when_permit_held() {
        let pool = test_pool();

        let permit = Arc::clone(&pool.enclaves[0].prove_permit)
            .try_acquire_owned()
            .expect("permit should be available before first acquire");

        assert!(pool.try_reserve_enclave().await.unwrap().is_none());

        drop(permit);
        assert!(pool.try_reserve_enclave().await.unwrap().is_some());
        assert_eq!(pool.enclaves[0].prove_permit.available_permits(), 1);
    }

    #[tokio::test]
    async fn prove_permit_is_released_when_handle_dropped() {
        let pool = test_pool();

        let reservation = pool.try_reserve_enclave().await.unwrap().unwrap();
        assert_eq!(reservation.enclave_index(), 0);
        assert_eq!(pool.enclaves[0].prove_permit.available_permits(), 0);

        drop(reservation);
        assert_eq!(
            pool.enclaves[0].prove_permit.available_permits(),
            MAX_CONCURRENT_PROOF_REQUESTS_PER_ENCLAVE,
            "permit must be released when the RAII handle is dropped"
        );
    }

    #[tokio::test]
    async fn prove_permit_is_per_enclave_in_multi_enclave_setup() {
        let pool = multi_pool(2);

        let _held = Arc::clone(&pool.enclaves[0].prove_permit).try_acquire_owned().unwrap();

        assert_eq!(pool.enclaves[1].prove_permit.available_permits(), 1);
        let reservation = pool.try_reserve_enclave().await.unwrap().unwrap();
        assert_eq!(reservation.enclave_index(), 1);
    }

    #[tokio::test]
    async fn prove_falls_through_to_second_enclave_when_first_is_busy() {
        let s1 = Arc::new(EnclaveServer::new_local().unwrap());
        let s2 = Arc::new(EnclaveServer::new_local().unwrap());
        let t1 = Arc::new(EnclaveClient::in_process(s1));
        let t2 = Arc::new(EnclaveClient::in_process(s2));

        let addr1 = signer_for(&t1).await;
        let addr2 = signer_for(&t2).await;

        let registry = MockRegistry::default();
        for signer in [addr1, addr2] {
            registry.set_signer_validity(signer, Ok(true));
        }

        let checker = Arc::new(
            RegistrationChecker::new(vec![Arc::clone(&t1), Arc::clone(&t2)], registry).unwrap(),
        );

        let pool = Arc::new(
            NitroEnclavePool::new_multi(
                test_prover_config(),
                vec![Arc::clone(&t1), Arc::clone(&t2)],
            )
            .with_registration_checker(checker)
            .unwrap(),
        );

        let _held = Arc::clone(&pool.enclaves[0].prove_permit).try_acquire_owned().unwrap();

        let reservation =
            pool.try_reserve_enclave().await.unwrap().expect("fall-through to enclave[1]");
        assert_eq!(reservation.enclave_index(), 1);
        assert_eq!(pool.enclaves[1].prove_permit.available_permits(), 0);
    }

    #[tokio::test]
    async fn prove_without_registration_checker_falls_through_when_first_is_busy() {
        let pool = multi_pool(2);

        let _held = Arc::clone(&pool.enclaves[0].prove_permit).try_acquire_owned().unwrap();

        let reservation =
            pool.try_reserve_enclave().await.unwrap().expect("fall-through to enclave[1]");
        assert_eq!(reservation.enclave_index(), 1);
        assert_eq!(pool.enclaves[1].prove_permit.available_permits(), 0);
    }

    #[tokio::test]
    async fn try_reserve_enclave_skips_busy_enclave_and_returns_none_when_only_free_enclave_is_invalid()
     {
        let s1 = Arc::new(EnclaveServer::new_local().unwrap());
        let s2 = Arc::new(EnclaveServer::new_local().unwrap());
        let t1 = Arc::new(EnclaveClient::in_process(s1));
        let t2 = Arc::new(EnclaveClient::in_process(s2));

        let addr1 = signer_for(&t1).await;
        let addr2 = signer_for(&t2).await;
        let registry = MockRegistry::default();
        registry.set_signer_validity(addr1, Ok(true));
        registry.set_signer_validity(addr2, Ok(false));

        let checker = Arc::new(
            RegistrationChecker::new(vec![Arc::clone(&t1), Arc::clone(&t2)], registry.clone())
                .unwrap(),
        );
        let pool = Arc::new(
            NitroEnclavePool::new_multi(
                test_prover_config(),
                vec![Arc::clone(&t1), Arc::clone(&t2)],
            )
            .with_registration_checker(checker)
            .unwrap(),
        );

        let _busy = Arc::clone(&pool.enclaves[0].prove_permit).try_acquire_owned().unwrap();
        let calls_before = registry.call_count.load(Ordering::Relaxed);
        assert!(pool.try_reserve_enclave().await.unwrap().is_none());
        assert_eq!(registry.call_count.load(Ordering::Relaxed) - calls_before, 1);
    }

    #[tokio::test]
    async fn try_reserve_enclave_stops_after_first_valid_enclave() {
        let s1 = Arc::new(EnclaveServer::new_local().unwrap());
        let s2 = Arc::new(EnclaveServer::new_local().unwrap());
        let t1 = Arc::new(EnclaveClient::in_process(s1));
        let t2 = Arc::new(EnclaveClient::in_process(s2));

        let addr1 = signer_for(&t1).await;
        let addr2 = signer_for(&t2).await;
        let registry = MockRegistry::default();
        registry.set_signer_validity(addr1, Ok(true));
        registry.set_signer_validity(addr2, Ok(true));

        let checker = Arc::new(
            RegistrationChecker::new(vec![Arc::clone(&t1), Arc::clone(&t2)], registry.clone())
                .unwrap(),
        );
        let pool = Arc::new(
            NitroEnclavePool::new_multi(
                test_prover_config(),
                vec![Arc::clone(&t1), Arc::clone(&t2)],
            )
            .with_registration_checker(checker)
            .unwrap(),
        );

        let calls_before = registry.call_count.load(Ordering::Relaxed);
        let reservation = pool.try_reserve_enclave().await.unwrap().unwrap();
        assert_eq!(reservation.enclave_index(), 0);
        assert_eq!(
            registry.call_count.load(Ordering::Relaxed) - calls_before,
            1,
            "reservation must stop after validating the first available valid enclave"
        );
    }

    #[tokio::test]
    async fn try_reserve_enclave_keeps_permit_free_during_registration_rpc() {
        let s1 = Arc::new(EnclaveServer::new_local().unwrap());
        let t1 = Arc::new(EnclaveClient::in_process(s1));
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let registry = MockRegistry::new(true);
        registry.set_validity_gate(Arc::clone(&entered), Arc::clone(&release));
        let checker = Arc::new(RegistrationChecker::new(vec![Arc::clone(&t1)], registry).unwrap());
        let pool = Arc::new(
            NitroEnclavePool::new(test_prover_config(), t1)
                .with_registration_checker(checker)
                .unwrap(),
        );

        let reserve_pool = Arc::clone(&pool);
        let reserve_task = tokio::spawn(async move { reserve_pool.try_reserve_enclave().await });
        entered.notified().await;

        // Permit must remain free while the L1 registration check is still in flight.
        assert_eq!(pool.enclaves[0].prove_permit.available_permits(), 1);
        let stolen = Arc::clone(&pool.enclaves[0].prove_permit).try_acquire_owned().unwrap();
        release.notify_one();

        // Once the RPC completes, the slot is already taken so reservation returns None cleanly.
        assert!(reserve_task.await.unwrap().unwrap().is_none());
        drop(stolen);
        assert_eq!(pool.enclaves[0].prove_permit.available_permits(), 1);
    }

    #[tokio::test]
    async fn with_registration_checker_rejects_extra_checker_enclave_client() {
        let s1 = Arc::new(EnclaveServer::new_local().unwrap());
        let s2 = Arc::new(EnclaveServer::new_local().unwrap());
        let t1 = Arc::new(EnclaveClient::in_process(s1));
        let t2 = Arc::new(EnclaveClient::in_process(s2));
        let registry = MockRegistry::default();
        let checker = Arc::new(
            RegistrationChecker::new(vec![Arc::clone(&t1), Arc::clone(&t2)], registry).unwrap(),
        );
        let pool = NitroEnclavePool::new(test_prover_config(), Arc::clone(&t1));

        let err = pool.with_registration_checker(checker).unwrap_err();
        assert!(matches!(
            err,
            NitroEnclavePoolError::RegistrationCheckerMismatch {
                pool_enclave_client_count: 1,
                checker_enclave_client_count: 2,
                first_mismatch_index: None,
            }
        ));
    }

    #[tokio::test]
    async fn with_registration_checker_rejects_reordered_checker_enclave_clients() {
        let s1 = Arc::new(EnclaveServer::new_local().unwrap());
        let s2 = Arc::new(EnclaveServer::new_local().unwrap());
        let t1 = Arc::new(EnclaveClient::in_process(s1));
        let t2 = Arc::new(EnclaveClient::in_process(s2));
        let registry = MockRegistry::default();
        let checker = Arc::new(
            RegistrationChecker::new(vec![Arc::clone(&t2), Arc::clone(&t1)], registry).unwrap(),
        );
        let pool = NitroEnclavePool::new_multi(
            test_prover_config(),
            vec![Arc::clone(&t1), Arc::clone(&t2)],
        );

        let err = pool.with_registration_checker(checker).unwrap_err();
        assert!(matches!(
            err,
            NitroEnclavePoolError::RegistrationCheckerMismatch {
                pool_enclave_client_count: 2,
                checker_enclave_client_count: 2,
                first_mismatch_index: Some(0),
            }
        ));
    }

    fn sample_proof() -> ProofResult {
        ProofResult::Zk { proof_bytes: vec![0xDE, 0xAD, 0xBE, 0xEF] }
    }

    fn sample_encoded() -> EncodedProveRequest {
        EncodedProveRequest::encode(Vec::new()).unwrap()
    }

    async fn validated_pool(
        count: usize,
    ) -> (Arc<NitroEnclavePool>, MockRegistry, Vec<alloy_primitives::Address>) {
        let clients: Vec<Arc<EnclaveClient>> = (0..count)
            .map(|_| {
                Arc::new(EnclaveClient::in_process(Arc::new(EnclaveServer::new_local().unwrap())))
            })
            .collect();
        let mut signers = Vec::with_capacity(count);
        let registry = MockRegistry::default();
        for client in &clients {
            let signer = signer_for(client).await;
            registry.set_signer_validity(signer, Ok(true));
            signers.push(signer);
        }
        let checker =
            Arc::new(RegistrationChecker::new(clients.clone(), registry.clone()).unwrap());
        let pool = Arc::new(
            NitroEnclavePool::new_multi(test_prover_config(), clients)
                .with_registration_checker(checker)
                .unwrap(),
        );
        (pool, registry, signers)
    }

    #[tokio::test(start_paused = true)]
    async fn single_enclave_busy_uses_drop_after_write_and_cools_down_until_expiry() {
        let pool = test_pool();
        let reservation = pool.try_reserve_enclave().await.unwrap().unwrap();
        let mut observed_retention = None;
        let err = pool
            .dispatch_with_fallback(
                10,
                reservation,
                sample_encoded(),
                |_index, _payload, retention| {
                    observed_retention = Some(retention);
                    async { Ok(ProveEncodedOutcome::Busy(None)) }
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, BackendError::Busy), "{err:?}");
        assert_eq!(observed_retention, Some(PayloadRetention::DropAfterWrite));
        assert!(pool.try_reserve_enclave().await.unwrap().is_none());

        tokio::time::advance(DEFAULT_ENCLAVE_BUSY_INITIAL_BACKOFF - Duration::from_millis(1)).await;
        assert!(pool.try_reserve_enclave().await.unwrap().is_none());

        tokio::time::advance(Duration::from_millis(1)).await;
        let next = pool.try_reserve_enclave().await.unwrap().expect("cooldown must have expired");
        assert_eq!(next.enclave_index(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn busy_backoff_doubles_to_cap_preserves_on_transport_error_and_resets_on_enclave_reply()
    {
        let pool = test_pool();
        let expected_backoffs = [15, 30, 60, 120, 240, 300, 300];
        for secs in expected_backoffs {
            let reservation = pool.try_reserve_enclave().await.unwrap().unwrap();
            let err = pool
                .dispatch_with_fallback(10, reservation, sample_encoded(), |_, _, _| async {
                    Ok(ProveEncodedOutcome::Busy(None))
                })
                .await
                .unwrap_err();
            assert!(matches!(err, BackendError::Busy));
            tokio::time::advance(Duration::from_secs(secs) - Duration::from_millis(1)).await;
            assert!(
                pool.try_reserve_enclave().await.unwrap().is_none(),
                "expected {secs}s cooldown"
            );
            tokio::time::advance(Duration::from_millis(1)).await;
        }

        // Transport error does not reset consecutive busy count (next Busy stays at max cap).
        let reservation = pool.try_reserve_enclave().await.unwrap().unwrap();
        let err = pool
            .dispatch_with_fallback(11, reservation, sample_encoded(), |_, _, _| async {
                Err(NitroHostError::Link(EnclaveLinkError::Timeout { operation: "prove" }))
            })
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            BackendError::Failed(NitroHostError::Link(EnclaveLinkError::Timeout { .. }))
        ));
        let reservation = pool.try_reserve_enclave().await.unwrap().unwrap();
        let _ = pool
            .dispatch_with_fallback(12, reservation, sample_encoded(), |_, _, _| async {
                Ok(ProveEncodedOutcome::Busy(None))
            })
            .await;
        tokio::time::advance(DEFAULT_ENCLAVE_BUSY_MAX_BACKOFF - Duration::from_millis(1)).await;
        assert!(pool.try_reserve_enclave().await.unwrap().is_none());
        tokio::time::advance(Duration::from_millis(1)).await;

        // A successful proof resets backoff back to the initial 15s duration.
        let reservation = pool.try_reserve_enclave().await.unwrap().unwrap();
        let proof = pool
            .dispatch_with_fallback(13, reservation, sample_encoded(), |_, _, _| async {
                Ok(ProveEncodedOutcome::Proved(Box::new(sample_proof())))
            })
            .await
            .unwrap();
        assert_eq!(proof, sample_proof());
        let reservation = pool.try_reserve_enclave().await.unwrap().unwrap();
        let _ = pool
            .dispatch_with_fallback(14, reservation, sample_encoded(), |_, _, _| async {
                Ok(ProveEncodedOutcome::Busy(None))
            })
            .await;
        tokio::time::advance(DEFAULT_ENCLAVE_BUSY_INITIAL_BACKOFF).await;
        let reservation = pool.try_reserve_enclave().await.unwrap().expect("reset to initial 15s");

        // A non-Busy enclave error also proves the enclave accepted the job and resets backoff.
        let err = pool
            .dispatch_with_fallback(15, reservation, sample_encoded(), |_, _, _| async {
                Err(NitroHostError::Link(EnclaveLinkError::Enclave(EnclaveFailure::Proof(
                    "bad witness".into(),
                ))))
            })
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            BackendError::Failed(NitroHostError::Link(EnclaveLinkError::Enclave(_)))
        ));
        let reservation = pool.try_reserve_enclave().await.unwrap().unwrap();
        let _ = pool
            .dispatch_with_fallback(16, reservation, sample_encoded(), |_, _, _| async {
                Ok(ProveEncodedOutcome::Busy(None))
            })
            .await;
        tokio::time::advance(DEFAULT_ENCLAVE_BUSY_INITIAL_BACKOFF).await;
        assert!(pool.try_reserve_enclave().await.unwrap().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn multi_enclave_busy_falls_back_over_real_enclave_client_frames_and_rotates() {
        let (pool, _registry, _signers) = validated_pool(2).await;
        let reservation = pool.try_reserve_enclave().await.unwrap().unwrap();
        assert_eq!(reservation.enclave_index(), 0);

        let expected_proof = sample_proof();
        let mut attempts = Vec::new();
        let proof = pool
            .dispatch_with_fallback(
                20,
                reservation,
                sample_encoded(),
                |index, payload, retention| {
                    attempts.push((index, retention));
                    let expected_proof = expected_proof.clone();
                    async move {
                        let (host_stream, mut peer_stream) = duplex(64 * 1024);
                        let server = tokio::spawn(async move {
                            let req: EnclaveRequest = Frame::read(&mut peer_stream).await.unwrap();
                            assert!(matches!(req, EnclaveRequest::Prove(ref p) if p.is_empty()));
                            let resp = if index == 0 {
                                EnclaveResponse::Failure(EnclaveFailure::Busy)
                            } else {
                                EnclaveResponse::Prove(Box::new(expected_proof))
                            };
                            Frame::write(&mut peer_stream, &resp).await.unwrap();
                        });
                        let outcome =
                            EnclaveClient::exchange_prove_encoded(host_stream, payload, retention)
                                .await
                                .map_err(NitroHostError::Link);
                        server.await.unwrap();
                        outcome
                    }
                },
            )
            .await
            .unwrap();

        assert_eq!(proof, expected_proof);
        assert_eq!(
            attempts,
            vec![(0, PayloadRetention::RetainForFallback), (1, PayloadRetention::DropAfterWrite),]
        );

        // Enclave 0 is cooling down, so immediate reservation picks enclave 1.
        let res = pool.try_reserve_enclave().await.unwrap().unwrap();
        assert_eq!(res.enclave_index(), 1);
        drop(res);

        // Even after enclave 0's cooldown expires, preferred_start stays rotated to enclave 1.
        tokio::time::advance(DEFAULT_ENCLAVE_BUSY_INITIAL_BACKOFF).await;
        let res = pool.try_reserve_enclave().await.unwrap().unwrap();
        assert_eq!(res.enclave_index(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn fallback_short_circuits_without_l1_rpcs_when_no_sibling_is_locally_free() {
        let (pool, registry, _signers) = validated_pool(2).await;
        let res0 = pool.try_reserve_enclave().await.unwrap().unwrap();
        let _res1 = pool.try_reserve_enclave().await.unwrap().unwrap();
        assert_eq!(res0.enclave_index(), 0);

        let calls_before = registry.call_count.load(Ordering::Relaxed);
        let err = pool
            .dispatch_with_fallback(21, res0, sample_encoded(), |_, payload, _| async move {
                Ok(ProveEncodedOutcome::Busy(Some(payload)))
            })
            .await
            .unwrap_err();
        assert!(matches!(err, BackendError::Busy));
        assert_eq!(registry.call_count.load(Ordering::Relaxed), calls_before);
    }

    #[tokio::test(start_paused = true)]
    async fn fallback_revalidates_skips_deregistered_and_stays_busy_on_l1_rpc_error() {
        // Deregistered sibling is rejected onchain and yields Busy without dispatching to it.
        let (pool, registry, signers) = validated_pool(2).await;
        let res0 = pool.try_reserve_enclave().await.unwrap().unwrap();
        registry.set_signer_validity(signers[1], Ok(false));
        let mut attempted = Vec::new();
        let err = pool
            .dispatch_with_fallback(22, res0, sample_encoded(), |index, payload, _| {
                attempted.push(index);
                async move { Ok(ProveEncodedOutcome::Busy(Some(payload))) }
            })
            .await
            .unwrap_err();
        assert!(matches!(err, BackendError::Busy));
        assert_eq!(attempted, vec![0]);

        // L1 RPC failure while revalidating fallback fails closed (never dispatches to enclave 1)
        // and returns Busy so duration histograms stay clean.
        let (pool, registry, signers) = validated_pool(2).await;
        let res0 = pool.try_reserve_enclave().await.unwrap().unwrap();
        registry.set_signer_validity(signers[1], Err(MockRegistry::RPC_ERROR));
        let mut attempted = Vec::new();
        let err = pool
            .dispatch_with_fallback(23, res0, sample_encoded(), |index, payload, _| {
                attempted.push(index);
                async move { Ok(ProveEncodedOutcome::Busy(Some(payload))) }
            })
            .await
            .unwrap_err();
        assert!(matches!(err, BackendError::Busy), "{err:?}");
        assert_eq!(attempted, vec![0]);
    }

    #[tokio::test(start_paused = true)]
    async fn sparse_valid_candidates_rotate_past_busy_enclave() {
        let (pool, registry, signers) = validated_pool(3).await;
        registry.set_signer_validity(signers[1], Ok(false));
        let res0 = pool.try_reserve_enclave().await.unwrap().unwrap();
        assert_eq!(res0.enclave_index(), 0);

        let mut attempted = Vec::new();
        let proof = pool
            .dispatch_with_fallback(24, res0, sample_encoded(), |index, payload, _| {
                attempted.push(index);
                async move {
                    if index == 0 {
                        Ok(ProveEncodedOutcome::Busy(Some(payload)))
                    } else {
                        Ok(ProveEncodedOutcome::Proved(Box::new(sample_proof())))
                    }
                }
            })
            .await
            .unwrap();
        assert_eq!(proof, sample_proof());
        assert_eq!(attempted, vec![0, 2]);
    }

    #[cfg(feature = "metrics")]
    #[tokio::test(start_paused = true)]
    async fn busy_fallback_and_dropped_payload_record_per_enclave_metrics() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        fn counter_value(
            snapshot: &[(
                metrics_util::CompositeKey,
                Option<metrics::Unit>,
                Option<metrics::SharedString>,
                DebugValue,
            )],
            name: &str,
            enclave: &str,
        ) -> u64 {
            snapshot
                .iter()
                .find_map(|(key, _, _, value)| {
                    if key.key().name() == name
                        && key
                            .key()
                            .labels()
                            .any(|label| label.key() == "enclave" && label.value() == enclave)
                    {
                        match value {
                            DebugValue::Counter(count) => Some(*count),
                            _ => None,
                        }
                    } else {
                        None
                    }
                })
                .unwrap_or(0)
        }

        let recorder = DebuggingRecorder::new();
        let _guard = metrics::set_default_local_recorder(&recorder);
        NitroHostMetrics::init_enclave("0");
        NitroHostMetrics::init_enclave("1");

        let pool = multi_pool(2);
        let res0 = pool.try_reserve_enclave().await.unwrap().unwrap();
        let _ = pool
            .dispatch_with_fallback(25, res0, sample_encoded(), |index, payload, _| async move {
                if index == 0 {
                    Ok(ProveEncodedOutcome::Busy(Some(payload)))
                } else {
                    Ok(ProveEncodedOutcome::Proved(Box::new(sample_proof())))
                }
            })
            .await
            .unwrap();

        // After enclave 0 cooldown expires, simulate payload dropped on enclave 1 while 0 is free.
        tokio::time::advance(DEFAULT_ENCLAVE_BUSY_INITIAL_BACKOFF).await;
        let res1 = pool.try_reserve_enclave().await.unwrap().unwrap();
        assert_eq!(res1.enclave_index(), 1);
        let err = pool
            .dispatch_with_fallback(26, res1, sample_encoded(), |_, _, _| async {
                Ok(ProveEncodedOutcome::Busy(None))
            })
            .await
            .unwrap_err();
        assert!(matches!(err, BackendError::Busy));

        let snapshot = recorder.snapshotter().snapshot().into_vec();
        assert_eq!(
            counter_value(
                &snapshot,
                "base_proof_tee_nitro_host.enclave_busy_rejections_total",
                "0"
            ),
            1
        );
        assert_eq!(
            counter_value(&snapshot, "base_proof_tee_nitro_host.enclave_busy_fallbacks_total", "1"),
            1
        );
        assert_eq!(
            counter_value(
                &snapshot,
                "base_proof_tee_nitro_host.enclave_busy_rejections_total",
                "1"
            ),
            1
        );
        assert_eq!(
            counter_value(
                &snapshot,
                "base_proof_tee_nitro_host.enclave_busy_payload_dropped_total",
                "1"
            ),
            1
        );
        assert_eq!(
            counter_value(
                &snapshot,
                "base_proof_tee_nitro_host.enclave_busy_payload_dropped_total",
                "0"
            ),
            0
        );
    }
}
