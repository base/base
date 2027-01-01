//! Reusable Nitro enclave proof pool.

use std::{fmt, sync::Arc};

use base_proof_host::{Metrics, ProofRunner, ProverConfig, ProverError};
use base_proof_primitives::{ProofRequest, ProofResult};
use base_proof_tee_nitro_enclave::{EnclaveClient, Oracle};
use thiserror::Error;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

use super::{
    AfterProveReport, EnclaveStatsTarget, NitroHostError,
    registration::{RegistrationChecker, RegistrationError},
};

/// Maximum number of concurrent proof requests per enclave.
///
/// Proving is CPU- and memory-intensive. The enclave does not reject concurrent
/// requests itself; it would serialize them under load, adding queueing latency
/// and resource pressure. The pool enforces the limit host-side so callers can
/// back off and retry instead of piling up.
pub const MAX_CONCURRENT_PROOF_REQUESTS_PER_ENCLAVE: usize = 1;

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

    /// Proves one request on the reserved enclave, releasing the slot permit on completion or drop.
    pub async fn prove(
        self,
        request: ProofRequest,
    ) -> Result<ProofResult, ProverError<NitroHostError>> {
        let enclave = &self.pool.enclaves[self.index];
        let stats_cancel = self.pool.stats_cancel.clone();
        let _permit = self.permit;
        self.pool
            .runner
            .prove_block_with(
                request,
                Oracle::empty(),
                Metrics::PROVER_NITRO,
                |oracle| async move {
                    let preimages = oracle.into_preimages().map_err(NitroHostError::Enclave)?;
                    #[cfg(feature = "metrics")]
                    Metrics::witness_size_bytes(Metrics::PROVER_NITRO).record(
                        preimages.iter().map(|(_, value)| value.len()).sum::<usize>() as f64,
                    );
                    let mut report =
                        AfterProveReport::new(Arc::clone(&enclave.stats_target), stats_cancel);
                    let result = enclave.enclave_client.prove(preimages).await?;
                    report.mark_succeeded();
                    Ok(result)
                },
            )
            .await
    }
}

struct EnclaveSlot {
    enclave_client: Arc<EnclaveClient>,
    prove_permit: Arc<Semaphore>,
    stats_target: Arc<EnclaveStatsTarget>,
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
                }
            })
            .collect();

        Self { runner: ProofRunner::new(config), enclaves, checker: None, stats_cancel }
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
    /// Returns `Ok(None)` when every enclave is already holding a permit or when none of the
    /// currently valid enclaves has a free slot. The returned [`EnclaveReservation`] holds the
    /// slot's concurrency permit until consumed by [`EnclaveReservation::prove`] or dropped.
    pub async fn try_reserve_enclave(
        self: &Arc<Self>,
    ) -> Result<Option<EnclaveReservation>, RegistrationError> {
        let Some(checker) = &self.checker else {
            return Ok(self.enclaves.iter().enumerate().find_map(|(index, slot)| {
                Arc::clone(&slot.prove_permit)
                    .try_acquire_owned()
                    .ok()
                    .map(|permit| EnclaveReservation { pool: Arc::clone(self), index, permit })
            }));
        };

        checker
            .select_first_valid_enclave(
                |index| self.enclaves[index].prove_permit.available_permits() > 0,
                |valid| {
                    Arc::clone(&self.enclaves[valid.index].prove_permit)
                        .try_acquire_owned()
                        .ok()
                        .map(|permit| EnclaveReservation {
                            pool: Arc::clone(self),
                            index: valid.index,
                            permit,
                        })
                },
            )
            .await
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
    use base_proof_tee_nitro_enclave::Server as EnclaveServer;
    use tokio::sync::Notify;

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
}
