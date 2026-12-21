//! Reusable Nitro enclave proof pool.

use std::{
    fmt,
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use base_proof_host::{ProverConfig, ProverError, ProverService};
use base_proof_primitives::{ProofRequest, ProofResult};
use base_proof_tee_nitro_enclave::{EnclaveClient, EnclaveFailure, EnclaveLinkError};
use thiserror::Error;
use tokio::sync::Semaphore;
use tracing::warn;

use super::{
    NitroBackend, NitroHostError,
    registration::{RegistrationChecker, RegistrationError},
};

/// Maximum number of concurrent proof requests per enclave.
///
/// Proving is CPU- and memory-intensive. The host pool enforces the limit before
/// sending witnesses so callers can back off and retry instead of uploading
/// multi-GiB payloads to a busy enclave. Enclave-side [`EnclaveFailure::Busy`]
/// rejections fall through to other valid enclaves and map to [`NitroEnclavePoolError::Busy`]
/// when every valid enclave is busy.
pub const MAX_CONCURRENT_PROOF_REQUESTS_PER_ENCLAVE: usize = 1;

struct EnclaveService {
    enclave_client: Arc<EnclaveClient>,
    service: ProverService<NitroBackend>,
    prove_permit: Arc<Semaphore>,
}

/// Reusable host-side pool for proving through one or more Nitro enclaves.
///
/// The pool owns enclave clients, per-enclave proving services, per-enclave
/// concurrency permits, optional registration checks, and multi-enclave signer
/// selection.
pub struct NitroEnclavePool {
    enclaves: Vec<EnclaveService>,
    checker: Option<Arc<RegistrationChecker>>,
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
        let enclaves = enclave_clients
            .into_iter()
            .map(|enclave_client| {
                let backend = NitroBackend::new(Arc::clone(&enclave_client));
                EnclaveService {
                    enclave_client,
                    service: ProverService::new(config.clone(), backend),
                    prove_permit: Arc::new(Semaphore::new(
                        MAX_CONCURRENT_PROOF_REQUESTS_PER_ENCLAVE,
                    )),
                }
            })
            .collect();

        Self { enclaves, checker: None, preferred_start: AtomicUsize::new(0) }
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

    /// Returns the registration checker if one is configured.
    pub fn registration_checker(&self) -> Option<Arc<RegistrationChecker>> {
        self.checker.as_ref().map(Arc::clone)
    }

    /// Proves one request using the busy-enclave policy.
    ///
    /// Acquires a free valid enclave and falls through to remaining valid enclaves when an
    /// enclave rejects the request with [`EnclaveFailure::Busy`].
    pub async fn prove(&self, request: ProofRequest) -> Result<ProofResult, NitroEnclavePoolError> {
        let l2_block = request.claimed_l2_block_number;
        self.prove_with(l2_block, |index| {
            let request = request.clone();
            async move { self.enclaves[index].service.prove_block(request).await }
        })
        .await
    }

    async fn prove_with<F, Fut>(
        &self,
        l2_block: u64,
        mut run: F,
    ) -> Result<ProofResult, NitroEnclavePoolError>
    where
        F: FnMut(usize) -> Fut,
        Fut: Future<Output = Result<ProofResult, ProverError<NitroBackend>>>,
    {
        let candidate_indices = self.valid_candidate_indices().await?;
        let start = self.preferred_start.load(Ordering::Relaxed);
        let ordered = Self::rotate_candidates(&candidate_indices, start);

        for index in ordered {
            let Ok(permit) = Arc::clone(&self.enclaves[index].prove_permit).try_acquire_owned()
            else {
                continue;
            };

            let result = run(index).await;
            drop(permit);

            match result {
                Ok(proof) => return Ok(proof),
                Err(ProverError::Backend(NitroHostError::Link(EnclaveLinkError::Enclave(
                    EnclaveFailure::Busy,
                )))) => {
                    let next = (index + 1) % self.enclaves.len();
                    self.preferred_start.store(next, Ordering::Relaxed);
                    warn!(
                        enclave_index = index,
                        l2_block, "enclave reported busy; trying remaining valid enclaves"
                    );
                }
                Err(err) => return Err(NitroEnclavePoolError::Prover(err)),
            }
        }

        warn!(l2_block, "rejecting proof request: all valid enclaves already proving");
        Err(NitroEnclavePoolError::Busy)
    }

    async fn valid_candidate_indices(&self) -> Result<Vec<usize>, NitroEnclavePoolError> {
        match &self.checker {
            Some(checker) => Ok(checker
                .select_all_valid_enclaves()
                .await
                .map_err(NitroEnclavePoolError::Registration)?
                .into_iter()
                .map(|v| v.index)
                .collect()),
            // Constructor guarantees at least one enclave.
            None => Ok((0..self.enclaves.len()).collect()),
        }
    }

    fn rotate_candidates(candidates: &[usize], start: usize) -> Vec<usize> {
        let split = candidates.iter().position(|&idx| idx >= start).unwrap_or(0);
        let mut rotated = Vec::with_capacity(candidates.len());
        rotated.extend_from_slice(&candidates[split..]);
        rotated.extend_from_slice(&candidates[..split]);
        rotated
    }

    #[cfg(test)]
    async fn acquire_enclave(
        &self,
        l2_block: u64,
    ) -> Result<(&EnclaveService, tokio::sync::OwnedSemaphorePermit), NitroEnclavePoolError> {
        let candidate_indices = self.valid_candidate_indices().await?;
        let start = self.preferred_start.load(Ordering::Relaxed);
        let ordered = Self::rotate_candidates(&candidate_indices, start);

        ordered
            .into_iter()
            .find_map(|i| {
                Arc::clone(&self.enclaves[i].prove_permit)
                    .try_acquire_owned()
                    .ok()
                    .map(|permit| (&self.enclaves[i], permit))
            })
            .ok_or_else(|| {
                warn!(l2_block, "rejecting proof request: all valid enclaves already proving");
                NitroEnclavePoolError::Busy
            })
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

/// Error returned by [`NitroEnclavePool`] proof execution.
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
    /// No valid signer was available or signer validation failed.
    #[error("signer validation failed: {0}")]
    Registration(#[from] RegistrationError),
    /// Every valid enclave is already proving.
    #[error("enclave busy: another proof request is already in flight")]
    Busy,
    /// Witness generation or enclave proving failed.
    #[error(transparent)]
    Prover(#[from] ProverError<NitroBackend>),
}

impl NitroEnclavePoolError {
    /// Returns true if the pool had no available proof capacity.
    pub const fn is_busy(&self) -> bool {
        matches!(self, Self::Busy)
    }
}

#[cfg(test)]
mod tests {

    use alloy_genesis::ChainConfig;
    use base_common_genesis::RollupConfig;
    use base_proof_tee_nitro_enclave::Server as EnclaveServer;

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

    fn test_pool() -> NitroEnclavePool {
        let server = Arc::new(EnclaveServer::new_local().unwrap());
        let enclave_client = Arc::new(EnclaveClient::in_process(server));
        NitroEnclavePool::new(test_prover_config(), enclave_client)
    }

    async fn signer_for(enclave_client: &EnclaveClient) -> alloy_primitives::Address {
        enclave_client.signer_address().await.unwrap()
    }

    #[tokio::test]
    async fn prove_rejects_concurrent_request_when_permit_held() {
        let pool = test_pool();

        let permit = Arc::clone(&pool.enclaves[0].prove_permit)
            .try_acquire_owned()
            .expect("permit should be available before first acquire");

        let err = pool.prove(ProofRequest::for_tests(600, 30)).await.unwrap_err();
        assert!(matches!(err, NitroEnclavePoolError::Busy));
        assert!(err.is_busy());

        drop(permit);
        assert_eq!(pool.enclaves[0].prove_permit.available_permits(), 1);
    }

    #[tokio::test]
    async fn prove_permit_is_released_when_handle_dropped() {
        let pool = test_pool();

        let (_enclave, permit) = pool.acquire_enclave(0).await.unwrap();
        assert_eq!(pool.enclaves[0].prove_permit.available_permits(), 0);

        drop(permit);
        assert_eq!(
            pool.enclaves[0].prove_permit.available_permits(),
            MAX_CONCURRENT_PROOF_REQUESTS_PER_ENCLAVE,
            "permit must be released when the RAII handle is dropped"
        );
    }

    #[tokio::test]
    async fn prove_permit_is_per_enclave_in_multi_enclave_setup() {
        let first = Arc::new(EnclaveServer::new_local().unwrap());
        let second = Arc::new(EnclaveServer::new_local().unwrap());
        let first_enclave_client = Arc::new(EnclaveClient::in_process(first));
        let second_enclave_client = Arc::new(EnclaveClient::in_process(second));
        let pool = NitroEnclavePool::new_multi(
            test_prover_config(),
            vec![first_enclave_client, second_enclave_client],
        );

        let _held = Arc::clone(&pool.enclaves[0].prove_permit).try_acquire_owned().unwrap();

        assert_eq!(pool.enclaves[1].prove_permit.available_permits(), 1);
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

        let pool = NitroEnclavePool::new_multi(
            test_prover_config(),
            vec![Arc::clone(&t1), Arc::clone(&t2)],
        )
        .with_registration_checker(checker)
        .unwrap();

        let _held = Arc::clone(&pool.enclaves[0].prove_permit).try_acquire_owned().unwrap();

        let (enclave, _permit) = pool.acquire_enclave(0).await.expect("fall-through to enclave[1]");
        assert!(
            Arc::ptr_eq(&enclave.enclave_client, &pool.enclaves[1].enclave_client),
            "expected enclave[1] selected via fall-through"
        );
        assert_eq!(pool.enclaves[1].prove_permit.available_permits(), 0);
    }

    #[tokio::test]
    async fn prove_without_registration_checker_falls_through_when_first_is_busy() {
        let s1 = Arc::new(EnclaveServer::new_local().unwrap());
        let s2 = Arc::new(EnclaveServer::new_local().unwrap());
        let t1 = Arc::new(EnclaveClient::in_process(s1));
        let t2 = Arc::new(EnclaveClient::in_process(s2));
        let pool = NitroEnclavePool::new_multi(
            test_prover_config(),
            vec![Arc::clone(&t1), Arc::clone(&t2)],
        );

        let _held = Arc::clone(&pool.enclaves[0].prove_permit).try_acquire_owned().unwrap();

        let (enclave, _permit) = pool.acquire_enclave(0).await.expect("fall-through to enclave[1]");
        assert!(
            Arc::ptr_eq(&enclave.enclave_client, &pool.enclaves[1].enclave_client),
            "expected enclave[1] selected via fall-through without registration checker"
        );
        assert_eq!(pool.enclaves[1].prove_permit.available_permits(), 0);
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

    fn dummy_proof_result(signer: alloy_primitives::Address) -> ProofResult {
        ProofResult::Tee {
            aggregate_proposal: base_proof_primitives::Proposal {
                output_root: alloy_primitives::B256::ZERO,
                signature: alloy_primitives::Bytes::new(),
                l1_origin_hash: alloy_primitives::B256::ZERO,
                l1_origin_number: 0,
                l2_block_number: 600,
                prev_output_root: alloy_primitives::B256::ZERO,
                config_hash: alloy_primitives::B256::ZERO,
                schedule_id: alloy_primitives::B256::ZERO,
            },
            intermediate_roots: Vec::new(),
            tee_signer: signer,
        }
    }

    #[tokio::test]
    async fn enclave_busy_falls_through_to_next_enclave_and_rotates_preference() {
        let s1 = Arc::new(EnclaveServer::new_local().unwrap());
        let s2 = Arc::new(EnclaveServer::new_local().unwrap());
        let t1 = Arc::new(EnclaveClient::in_process(s1));
        let t2 = Arc::new(EnclaveClient::in_process(s2));
        let addr2 = signer_for(&t2).await;
        let pool = NitroEnclavePool::new_multi(
            test_prover_config(),
            vec![Arc::clone(&t1), Arc::clone(&t2)],
        );

        let attempted = std::sync::Mutex::new(Vec::new());
        let result = pool
            .prove_with(600, |index| {
                attempted.lock().unwrap().push(index);
                async move {
                    if index == 0 {
                        Err(ProverError::Backend(NitroHostError::Link(EnclaveLinkError::Enclave(
                            EnclaveFailure::Busy,
                        ))))
                    } else {
                        Ok(dummy_proof_result(addr2))
                    }
                }
            })
            .await
            .expect("busy enclave 0 should fall through to enclave 1");
        assert_eq!(attempted.lock().unwrap().as_slice(), &[0, 1]);
        assert!(matches!(result, ProofResult::Tee { tee_signer, .. } if tee_signer == addr2));
        assert_eq!(pool.enclaves[0].prove_permit.available_permits(), 1);
        assert_eq!(pool.enclaves[1].prove_permit.available_permits(), 1);

        // Subsequent calls start at enclave 1 instead of repeatedly hitting busy enclave 0.
        attempted.lock().unwrap().clear();
        let _ = pool
            .prove_with(601, |index| {
                attempted.lock().unwrap().push(index);
                async move { Ok(dummy_proof_result(addr2)) }
            })
            .await
            .expect("next call should succeed on preferred enclave 1");
        assert_eq!(attempted.lock().unwrap().as_slice(), &[1]);
    }

    #[tokio::test]
    async fn all_enclaves_reporting_busy_returns_pool_busy_and_releases_permits() {
        let s1 = Arc::new(EnclaveServer::new_local().unwrap());
        let s2 = Arc::new(EnclaveServer::new_local().unwrap());
        let t1 = Arc::new(EnclaveClient::in_process(s1));
        let t2 = Arc::new(EnclaveClient::in_process(s2));
        let pool = NitroEnclavePool::new_multi(test_prover_config(), vec![t1, t2]);

        let err = pool
            .prove_with(600, |_| async {
                Err(ProverError::Backend(NitroHostError::Link(EnclaveLinkError::Enclave(
                    EnclaveFailure::Busy,
                ))))
            })
            .await
            .unwrap_err();
        assert!(err.is_busy());
        assert_eq!(pool.enclaves[0].prove_permit.available_permits(), 1);
        assert_eq!(pool.enclaves[1].prove_permit.available_permits(), 1);
    }

    #[tokio::test]
    async fn non_busy_enclave_failure_does_not_fall_through() {
        let s1 = Arc::new(EnclaveServer::new_local().unwrap());
        let s2 = Arc::new(EnclaveServer::new_local().unwrap());
        let t1 = Arc::new(EnclaveClient::in_process(s1));
        let t2 = Arc::new(EnclaveClient::in_process(s2));
        let pool = NitroEnclavePool::new_multi(test_prover_config(), vec![t1, t2]);

        let attempts = AtomicUsize::new(0);
        let err = pool
            .prove_with(600, |_| {
                attempts.fetch_add(1, Ordering::Relaxed);
                async {
                    Err(ProverError::Backend(NitroHostError::Link(EnclaveLinkError::Enclave(
                        EnclaveFailure::InvalidRequest("too large".into()),
                    ))))
                }
            })
            .await
            .unwrap_err();
        assert_eq!(attempts.load(Ordering::Relaxed), 1);
        assert!(!err.is_busy());
        assert!(matches!(err, NitroEnclavePoolError::Prover(_)));
        assert_eq!(pool.enclaves[0].prove_permit.available_permits(), 1);
    }
}
