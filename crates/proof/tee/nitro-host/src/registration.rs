//! Shared signer checker backed by the onchain `TEEProverRegistry`.
//!
//! Health accepts a currently valid signer or a registered image hash matching
//! the configured nonzero pending hash. Once healthy, it stays healthy forever
//! to avoid ASG replacement on transient L1 failures. Proving and enclave routing
//! still require current onchain validity and never accept the pending hash.
//!
//! # Trade-off: latching health after deregistration
//!
//! After a signer deregistration or image rotation the health latch stays set
//! while the proving guard rejects every request.  The prover will continue
//! returning 200 from `/healthz` but respond with `-32001` errors. The
//! registrar probes `/readyz` (not registration-gated) so bootstrap stays
//! independent of this latch. If another deployment uses `/healthz` as its
//! **sole** load-balancer signal with no retry layer, switch to a bounded latch
//! (e.g. stay healthy for N minutes after the last successful validation).

use std::{sync::Arc, time::Duration};

use alloy_primitives::{Address, B256};
use base_proof_contracts::{TEEProverRegistryClient, TEEProverRegistryContractClient};
use base_proof_tee_nitro_enclave::EnclaveClient;
use thiserror::Error;
use tokio::sync::OnceCell;
use tracing::warn;

use super::health::RegistrationHealthConfig;

const CHECK_TIMEOUT: Duration = Duration::from_secs(10);

/// Errors from signer-validity checks.
#[derive(Debug, Error)]
pub enum RegistrationError {
    /// L1 RPC URL could not be parsed.
    #[error("invalid L1 RPC URL {url}: {reason}")]
    InvalidRpcUrl {
        /// Invalid L1 RPC URL.
        url: String,
        /// Parse failure details.
        reason: String,
    },
    /// Enclave signer key could not be retrieved or parsed.
    #[error("signer setup failed: {0}")]
    Setup(String),
    /// L1 RPC call failed or timed out.
    #[error("L1 RPC failed for signer {signer}: {reason}")]
    Rpc {
        /// The signer address that was being checked.
        signer: Address,
        /// The underlying error message.
        reason: String,
    },
    /// The signer is not a valid signer in `TEEProverRegistry`.
    #[error("signer {signer} is not a valid signer in TEEProverRegistry")]
    NotValid {
        /// The signer address that failed validation.
        signer: Address,
    },
    /// No enclave signer is currently valid in `TEEProverRegistry`.
    #[error("no valid signer found among: {signers:?}")]
    NoValidSigner {
        /// The signer addresses that were checked.
        signers: Vec<Address>,
    },
}

/// A signer that has been confirmed valid onchain via `TEEProverRegistry`.
#[derive(Debug)]
pub struct ValidSigner {
    /// Index of the enclave in the configured enclave client list.
    pub index: usize,
    /// Ethereum address of the valid signer.
    pub signer: Address,
}

/// Checks enclave signers against the onchain `TEEProverRegistry`.
///
/// Proving and routing perform live validity checks against the current image
/// hash. Health also accepts a registered image matching an optional pending
/// hash, so the next image can deploy before onchain activation. Once either
/// health condition succeeds, [`check_health`](Self::check_health) stays healthy
/// without further registry calls.
pub struct RegistrationChecker {
    enclave_clients: Vec<Arc<EnclaveClient>>,
    registry: Box<dyn TEEProverRegistryClient>,
    healthy: OnceCell<()>,
    pending_image_hash: Option<B256>,
}

impl std::fmt::Debug for RegistrationChecker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegistrationChecker").finish_non_exhaustive()
    }
}

impl RegistrationChecker {
    /// Creates a new checker for the given enclave clients and registry client.
    ///
    /// Returns an error if `enclave_clients` is empty.
    pub fn new(
        enclave_clients: Vec<Arc<EnclaveClient>>,
        registry: impl TEEProverRegistryClient + 'static,
    ) -> Result<Self, RegistrationError> {
        if enclave_clients.is_empty() {
            return Err(RegistrationError::Setup("at least one enclave client is required".into()));
        }
        Ok(Self {
            enclave_clients,
            registry: Box::new(registry),
            healthy: OnceCell::new(),
            pending_image_hash: None,
        })
    }

    /// Configures an optional image hash accepted by health checks, but not proving.
    ///
    /// Returns [`RegistrationError::Setup`] if the pending hash is zero.
    pub fn with_pending_image_hash(
        mut self,
        pending_image_hash: Option<B256>,
    ) -> Result<Self, RegistrationError> {
        if pending_image_hash.is_some_and(|hash| hash.is_zero()) {
            return Err(RegistrationError::Setup("pending TEE image hash must be nonzero".into()));
        }
        self.pending_image_hash = pending_image_hash;
        Ok(self)
    }

    /// Creates a checker from a deployed `TEEProverRegistry` configuration.
    pub fn from_health_config(
        enclave_clients: Vec<Arc<EnclaveClient>>,
        config: &RegistrationHealthConfig,
    ) -> Result<Self, RegistrationError> {
        let l1_url = url::Url::parse(&config.l1_rpc_url).map_err(|err| {
            RegistrationError::InvalidRpcUrl {
                url: config.l1_rpc_url.clone(),
                reason: err.to_string(),
            }
        })?;
        let registry = TEEProverRegistryContractClient::new(config.registry_address, l1_url);

        Self::new(enclave_clients, registry)?.with_pending_image_hash(config.pending_image_hash)
    }

    /// Returns the configured enclave clients in checker index order.
    pub fn enclave_clients(&self) -> Vec<Arc<EnclaveClient>> {
        self.enclave_clients.iter().map(Arc::clone).collect()
    }

    async fn signer_address(enclave_client: &EnclaveClient) -> Result<Address, RegistrationError> {
        enclave_client
            .signer_address()
            .await
            .map_err(|e| RegistrationError::Setup(format!("signer public key: {e}")))
    }

    async fn is_valid_signer(&self, signer: Address) -> Result<bool, RegistrationError> {
        let result =
            tokio::time::timeout(CHECK_TIMEOUT, self.registry.is_valid_signer(signer)).await;

        match result {
            Ok(Ok(valid)) => Ok(valid),
            Ok(Err(e)) => Err(RegistrationError::Rpc { signer, reason: e.to_string() }),
            Err(_) => Err(RegistrationError::Rpc { signer, reason: "request timed out".into() }),
        }
    }

    async fn fetch_health(&self) -> Result<bool, RegistrationError> {
        let mut first_rpc_error = None;

        for (index, enclave_client) in self.enclave_clients.iter().enumerate() {
            let signer = match Self::signer_address(enclave_client).await {
                Ok(s) => s,
                Err(e) => {
                    warn!(error = %e, index, "skipping enclave client: key fetch failed");
                    continue;
                }
            };

            match self.is_valid_signer(signer).await {
                Ok(true) => return Ok(true),
                Ok(false) => {
                    if let Some(pending) = self.pending_image_hash {
                        match tokio::time::timeout(
                            CHECK_TIMEOUT,
                            self.registry.signer_image_hash(signer),
                        )
                        .await
                        {
                            Ok(Ok(image_hash)) if image_hash == pending => return Ok(true),
                            Ok(Ok(_)) => {}
                            Ok(Err(e)) => {
                                first_rpc_error.get_or_insert_with(|| RegistrationError::Rpc {
                                    signer,
                                    reason: e.to_string(),
                                });
                            }
                            Err(_) => {
                                first_rpc_error.get_or_insert_with(|| RegistrationError::Rpc {
                                    signer,
                                    reason: "request timed out".into(),
                                });
                            }
                        }
                    }
                    warn!(signer = %signer, index, "signer does not satisfy TEE registry health policy");
                }
                Err(e) => {
                    first_rpc_error.get_or_insert(e);
                }
            };
        }

        first_rpc_error.map_or(Ok(false), Err)
    }

    /// Returns `true` once any signer is valid or has the configured pending image.
    ///
    /// Success latches forever, even after deregistration. Before the latch,
    /// pending image reads run only for invalid signers, at most once per
    /// enclave client per call, with the same timeout as validity reads. An RPC
    /// failure returns an error if no other signer satisfies the health policy.
    /// See the [module-level docs](self) for the latch trade-off.
    pub async fn check_health(&self) -> Result<bool, RegistrationError> {
        if self.healthy.get().is_some() {
            return Ok(true);
        }
        let valid = self.fetch_health().await?;
        if valid {
            let _ = self.healthy.set(());
        }
        Ok(valid)
    }

    /// Fails the request unless the **first** enclave client's signer is currently
    /// valid.
    ///
    /// Fail-closed: if L1 is unreachable or the signer is not valid, the
    /// proof request is rejected.
    pub async fn require_valid_signer(&self) -> Result<(), RegistrationError> {
        // Constructor guarantees at least one enclave client.
        self.validate_enclave(0).await.map(|_| ())
    }

    /// Validates one enclave by index against the onchain `TEEProverRegistry`.
    ///
    /// Returns [`RegistrationError::Setup`] if `index` is out of bounds or the enclave's signer
    /// key could not be fetched or parsed, [`RegistrationError::NotValid`] if the signer is not
    /// valid onchain, or [`RegistrationError::Rpc`] if the L1 lookup failed or timed out.
    pub async fn validate_enclave(&self, index: usize) -> Result<ValidSigner, RegistrationError> {
        let enclave_client = self.enclave_clients.get(index).ok_or_else(|| {
            RegistrationError::Setup(format!("enclave index {index} out of bounds"))
        })?;
        let signer = Self::signer_address(enclave_client).await?;
        if self.is_valid_signer(signer).await? {
            Ok(ValidSigner { index, signer })
        } else {
            Err(RegistrationError::NotValid { signer })
        }
    }

    /// Validates candidate enclaves starting at `start_index` (wrapping around) until `try_claim`
    /// accepts one.
    ///
    /// Calls `is_candidate(index)` before querying L1 so unavailable slots do not trigger
    /// unnecessary RPCs, then calls `try_claim(valid)` after onchain validation succeeds so slow
    /// L1 RPCs never hold a caller-owned slot permit in flight.
    ///
    /// Returns:
    /// - `Ok(Some(claimed))` as soon as `try_claim` returns `Some(claimed)` for a valid enclave.
    /// - `Ok(None)` when a valid enclave was confirmed onchain but `try_claim` returned `None`, or
    ///   when at least one enclave was skipped by `is_candidate` and no L1 RPC error occurred.
    /// - `Err(first_rpc_error)` if no valid enclave was seen and at least one L1 RPC failed.
    /// - `Err(RegistrationError::NoValidSigner { signers })` if every enclave was checked, none
    ///   was skipped, and none was valid.
    pub async fn select_first_valid_enclave<T>(
        &self,
        start_index: usize,
        mut is_candidate: impl FnMut(usize) -> bool,
        mut try_claim: impl FnMut(ValidSigner) -> Option<T>,
    ) -> Result<Option<T>, RegistrationError> {
        let mut discovered = Vec::new();
        let mut first_rpc_error = None;
        let mut skipped_unavailable = false;
        let mut saw_valid = false;

        let len = self.enclave_clients.len();
        let start = start_index % len;
        for offset in 0..len {
            let index = (start + offset) % len;
            if !is_candidate(index) {
                skipped_unavailable = true;
                continue;
            }
            match self.validate_enclave(index).await {
                Ok(valid_signer) => {
                    saw_valid = true;
                    if let Some(claimed) = try_claim(valid_signer) {
                        return Ok(Some(claimed));
                    }
                }
                Err(RegistrationError::Setup(error)) => {
                    warn!(error = %error, index, "skipping enclave client: key fetch failed");
                }
                Err(RegistrationError::NotValid { signer }) => {
                    warn!(signer = %signer, index, "signer not valid in TEEProverRegistry");
                    discovered.push(signer);
                }
                Err(error @ RegistrationError::Rpc { signer, .. }) => {
                    warn!(
                        error = %error,
                        signer = %signer,
                        index,
                        "L1 RPC failed during validity check, skipping enclave"
                    );
                    first_rpc_error.get_or_insert(error);
                }
                Err(error) => {
                    warn!(error = %error, index, "signer validity check failed, skipping enclave");
                    first_rpc_error.get_or_insert(error);
                }
            }
        }

        if saw_valid {
            Ok(None)
        } else if let Some(error) = first_rpc_error {
            Err(error)
        } else if skipped_unavailable {
            Ok(None)
        } else {
            Err(RegistrationError::NoValidSigner { signers: discovered })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, atomic::Ordering};

    use base_proof_contracts::TEEProverRegistryClient;

    use super::*;
    use crate::test_utils::MockRegistry;

    fn test_checker_with_mock(
        registry: impl TEEProverRegistryClient + 'static,
    ) -> RegistrationChecker {
        let server = Arc::new(base_proof_tee_nitro_enclave::Server::new_local().unwrap());
        let enclave_client = Arc::new(EnclaveClient::in_process(server));
        RegistrationChecker::new(vec![enclave_client], registry).unwrap()
    }

    fn test_checker() -> RegistrationChecker {
        let server = Arc::new(base_proof_tee_nitro_enclave::Server::new_local().unwrap());
        let enclave_client = Arc::new(EnclaveClient::in_process(server));
        let dummy_url = url::Url::parse("http://localhost:1").unwrap();
        let registry = base_proof_contracts::TEEProverRegistryContractClient::new(
            alloy_primitives::Address::ZERO,
            dummy_url,
        );
        RegistrationChecker::new(vec![enclave_client], registry).unwrap()
    }

    fn two_enclave_client_checker(
        registry: impl TEEProverRegistryClient + 'static,
    ) -> RegistrationChecker {
        let s1 = Arc::new(base_proof_tee_nitro_enclave::Server::new_local().unwrap());
        let s2 = Arc::new(base_proof_tee_nitro_enclave::Server::new_local().unwrap());
        let t1 = Arc::new(EnclaveClient::in_process(s1));
        let t2 = Arc::new(EnclaveClient::in_process(s2));
        RegistrationChecker::new(vec![t1, t2], registry).unwrap()
    }

    async fn enclave_client_signer_address(enclave_client: &EnclaveClient) -> Address {
        enclave_client.signer_address().await.unwrap()
    }

    async fn two_enclave_client_signers(checker: &RegistrationChecker) -> (Address, Address) {
        let a = enclave_client_signer_address(&checker.enclave_clients[0]).await;
        let b = enclave_client_signer_address(&checker.enclave_clients[1]).await;
        (a, b)
    }

    #[tokio::test]
    async fn pending_health_accepts_only_the_configured_image() {
        let pending = B256::repeat_byte(1);
        let registry = MockRegistry::new(false);
        let checker = test_checker_with_mock(registry.clone())
            .with_pending_image_hash(Some(pending))
            .unwrap();

        for image_hash in [B256::ZERO, B256::repeat_byte(2)] {
            registry.set_image_hash(Ok(image_hash));
            assert!(!checker.check_health().await.unwrap());
        }

        assert_eq!(registry.image_hash_calls().len(), 2);
        registry.set_image_hash(Ok(pending));
        assert!(checker.check_health().await.unwrap());
        assert!(checker.check_health().await.unwrap());
        assert_eq!(registry.image_hash_calls().len(), 3);
        assert_eq!(registry.call_count.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn no_pending_hash_keeps_invalid_signers_unhealthy_without_image_reads() {
        let registry = MockRegistry::new(false);
        registry.set_image_hash(Err(MockRegistry::IMAGE_HASH_RPC_ERROR));
        let checker = test_checker_with_mock(registry.clone());

        assert!(!checker.check_health().await.unwrap());
        assert!(!checker.check_health().await.unwrap());
        assert_eq!(registry.call_count.load(Ordering::Relaxed), 2);
        assert_eq!(registry.image_hash_calls().len(), 0);
    }

    #[tokio::test]
    async fn pending_health_latch_does_not_authorize_proving_or_routing() {
        let pending = B256::repeat_byte(1);
        let registry = MockRegistry::default();
        let checker = two_enclave_client_checker(registry.clone())
            .with_pending_image_hash(Some(pending))
            .unwrap();
        let (pending_signer, current_signer) = two_enclave_client_signers(&checker).await;
        registry.set_signer_image_hash(pending_signer, Ok(pending));

        assert!(checker.check_health().await.unwrap());
        assert!(matches!(checker.require_valid_signer().await,
            Err(RegistrationError::NotValid { signer }) if signer == pending_signer));
        assert!(matches!(
            checker.select_first_valid_enclave(0, |_| true, Some).await,
            Err(RegistrationError::NoValidSigner { .. })
        ));

        registry.set_signer_validity(current_signer, Ok(true));
        let selected = checker
            .select_first_valid_enclave(0, |_| true, Some)
            .await
            .unwrap()
            .expect("valid enclave should be selected");
        assert_eq!(selected.signer, current_signer);
        assert_eq!(selected.index, 1);
        assert!(checker.check_health().await.unwrap());
        assert_eq!(registry.image_hash_calls(), vec![pending_signer]);
    }

    #[tokio::test]
    async fn pending_health_reads_each_invalid_enclave_client_once_per_poll_before_latch() {
        let pending = B256::repeat_byte(1);
        let registry = MockRegistry::default();
        let checker = two_enclave_client_checker(registry.clone())
            .with_pending_image_hash(Some(pending))
            .unwrap();
        let (a, b) = two_enclave_client_signers(&checker).await;

        assert!(!checker.check_health().await.unwrap());
        assert_eq!(registry.image_hash_calls(), vec![a, b]);
        assert!(!checker.check_health().await.unwrap());
        assert_eq!(registry.image_hash_calls(), vec![a, b, a, b]);
        registry.set_signer_image_hash(b, Ok(pending));
        assert!(checker.check_health().await.unwrap());
        assert_eq!(registry.image_hash_calls(), vec![a, b, a, b, a, b]);
        assert_eq!(registry.call_count.load(Ordering::Relaxed), 6);

        registry.set_validity(Err(MockRegistry::RPC_ERROR));
        registry.set_image_hash(Err(MockRegistry::IMAGE_HASH_RPC_ERROR));
        assert!(checker.check_health().await.unwrap());
        assert_eq!(registry.call_count.load(Ordering::Relaxed), 6);
        assert_eq!(registry.image_hash_calls().len(), 6);
    }

    #[tokio::test]
    async fn pending_health_skips_image_reads_for_valid_signers_and_validity_errors() {
        let registry = MockRegistry::default();
        let checker = two_enclave_client_checker(registry.clone())
            .with_pending_image_hash(Some(B256::repeat_byte(1)))
            .unwrap();
        let (a, b) = two_enclave_client_signers(&checker).await;
        registry.set_signer_validity(a, Err(MockRegistry::RPC_ERROR));
        registry.set_signer_validity(b, Ok(true));

        assert!(checker.check_health().await.unwrap());
        assert_eq!(registry.call_count.load(Ordering::Relaxed), 2);
        assert!(registry.image_hash_calls().is_empty());
    }

    #[tokio::test]
    async fn pending_health_image_rpc_failure_is_an_error_before_latch() {
        let registry = MockRegistry::new(false);
        registry.set_image_hash(Err(MockRegistry::IMAGE_HASH_RPC_ERROR));
        let checker = test_checker_with_mock(registry)
            .with_pending_image_hash(Some(B256::repeat_byte(1)))
            .unwrap();

        let error = checker.check_health().await.unwrap_err();
        assert!(matches!(error, RegistrationError::Rpc { .. }));
        assert!(error.to_string().contains(MockRegistry::IMAGE_HASH_RPC_ERROR));
    }

    #[tokio::test(start_paused = true)]
    async fn pending_health_image_rpc_timeout_is_an_error_before_latch() {
        let registry = MockRegistry::new(false);
        registry.image_hash_should_stall.store(true, Ordering::Relaxed);
        let checker = test_checker_with_mock(registry)
            .with_pending_image_hash(Some(B256::repeat_byte(1)))
            .unwrap();

        let result =
            tokio::time::timeout(CHECK_TIMEOUT + Duration::from_secs(1), checker.check_health())
                .await
                .expect("image hash read exceeded the registry check timeout");
        assert!(matches!(result, Err(RegistrationError::Rpc { .. })));
    }

    #[tokio::test]
    async fn pending_health_can_recover_from_one_image_rpc_failure() {
        let pending = B256::repeat_byte(1);
        let registry = MockRegistry::default();
        let checker = two_enclave_client_checker(registry.clone())
            .with_pending_image_hash(Some(pending))
            .unwrap();
        let (a, b) = two_enclave_client_signers(&checker).await;
        registry.set_signer_image_hash(a, Err(MockRegistry::IMAGE_HASH_RPC_ERROR));
        registry.set_signer_image_hash(b, Ok(pending));

        assert!(checker.check_health().await.unwrap());
        assert_eq!(registry.image_hash_calls(), vec![a, b]);
    }

    #[test]
    fn pending_health_rejects_zero_hash() {
        assert!(
            test_checker_with_mock(MockRegistry::new(false))
                .with_pending_image_hash(Some(B256::ZERO))
                .is_err()
        );
    }

    #[tokio::test]
    async fn health_returns_true_when_valid() {
        let checker = test_checker_with_mock(MockRegistry::new(true));
        assert!(checker.check_health().await.unwrap());
    }

    #[tokio::test]
    async fn health_returns_false_when_not_valid() {
        let checker = test_checker_with_mock(MockRegistry::new(false));
        assert!(!checker.check_health().await.unwrap());
    }

    #[tokio::test]
    async fn health_latches_after_first_success() {
        let registry = MockRegistry::new(true);
        let checker = test_checker_with_mock(registry.clone());

        assert!(checker.check_health().await.unwrap());

        registry.set_validity(Err(MockRegistry::RPC_ERROR));

        assert!(checker.check_health().await.unwrap());
    }

    #[tokio::test]
    async fn health_errors_on_rpc_failure_before_latch() {
        let registry = MockRegistry::new(false);
        registry.set_validity(Err(MockRegistry::RPC_ERROR));
        let checker = test_checker_with_mock(registry);
        assert!(checker.check_health().await.is_err());
    }

    #[tokio::test]
    async fn health_ok_on_rpc_failure_after_latch() {
        let registry = MockRegistry::new(true);
        let checker = test_checker_with_mock(registry.clone());
        assert!(checker.check_health().await.unwrap());

        registry.set_validity(Err(MockRegistry::RPC_ERROR));
        assert!(checker.check_health().await.unwrap());
    }

    #[tokio::test]
    async fn require_valid_signer_ok() {
        let checker = test_checker_with_mock(MockRegistry::new(true));
        assert!(checker.require_valid_signer().await.is_ok());
    }

    #[tokio::test]
    async fn require_valid_signer_rejects_when_invalid() {
        let checker = test_checker_with_mock(MockRegistry::new(false));
        assert!(matches!(
            checker.require_valid_signer().await.unwrap_err(),
            RegistrationError::NotValid { .. }
        ));
    }

    #[tokio::test]
    async fn require_valid_signer_rejects_on_rpc_error() {
        let checker = test_checker();
        assert!(matches!(
            checker.require_valid_signer().await.unwrap_err(),
            RegistrationError::Rpc { .. }
        ));
    }

    #[tokio::test]
    async fn each_call_hits_registry() {
        let registry = MockRegistry::new(true);
        let call_count = Arc::clone(&registry.call_count);
        let checker = test_checker_with_mock(registry);

        assert!(checker.require_valid_signer().await.is_ok());
        assert_eq!(call_count.load(Ordering::Relaxed), 1);

        assert!(checker.require_valid_signer().await.is_ok());
        assert_eq!(call_count.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn select_first_valid_skips_invalid_returns_only_valid() {
        let registry = MockRegistry::default();
        let checker = two_enclave_client_checker(registry.clone());
        let (addr0, addr1) = two_enclave_client_signers(&checker).await;

        registry.set_signer_validity(addr0, Ok(false));
        registry.set_signer_validity(addr1, Ok(true));

        let valid = checker.select_first_valid_enclave(0, |_| true, Some).await.unwrap().unwrap();
        assert_eq!(valid.index, 1);
        assert_eq!(valid.signer, addr1);
    }

    #[tokio::test]
    async fn select_first_valid_stops_at_first_valid_in_config_order() {
        let registry = MockRegistry::default();
        let checker = two_enclave_client_checker(registry.clone());
        let (addr0, addr1) = two_enclave_client_signers(&checker).await;

        registry.set_signer_validity(addr0, Ok(true));
        registry.set_signer_validity(addr1, Ok(true));

        let calls_before = registry.call_count.load(Ordering::Relaxed);
        let valid = checker.select_first_valid_enclave(0, |_| true, Some).await.unwrap().unwrap();
        assert_eq!(valid.index, 0);
        assert_eq!(valid.signer, addr0);
        assert_eq!(registry.call_count.load(Ordering::Relaxed) - calls_before, 1);
    }

    #[tokio::test]
    async fn select_first_valid_none_valid_returns_no_valid_signer() {
        let registry = MockRegistry::default();
        let checker = two_enclave_client_checker(registry);

        let err = checker.select_first_valid_enclave(0, |_| true, Some).await.unwrap_err();
        match err {
            RegistrationError::NoValidSigner { signers } => {
                assert_eq!(signers.len(), 2);
            }
            other => panic!("expected NoValidSigner, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn health_any_valid_returns_true() {
        let registry = MockRegistry::default();
        let checker = two_enclave_client_checker(registry.clone());
        let (addr0, addr1) = two_enclave_client_signers(&checker).await;

        registry.set_signer_validity(addr0, Ok(false));
        registry.set_signer_validity(addr1, Ok(true));

        assert!(checker.check_health().await.unwrap());
    }

    #[tokio::test]
    async fn health_latches_with_multi_enclave_client() {
        let registry = MockRegistry::default();
        let checker = two_enclave_client_checker(registry.clone());
        let (addr0, addr1) = two_enclave_client_signers(&checker).await;

        registry.set_signer_validity(addr0, Ok(true));
        registry.set_signer_validity(addr1, Ok(false));

        assert!(checker.check_health().await.unwrap());

        registry.set_validity(Err(MockRegistry::RPC_ERROR));

        assert!(checker.check_health().await.unwrap());
    }

    #[tokio::test]
    async fn select_first_valid_returns_valid_when_earlier_rpc_fails() {
        let registry = MockRegistry::default();
        let checker = two_enclave_client_checker(registry.clone());
        let (addr0, addr1) = two_enclave_client_signers(&checker).await;

        // Enclave 0's validity check fails at the RPC layer; enclave 1 is valid and must be
        // selected.
        registry.set_signer_validity(addr0, Err(MockRegistry::RPC_ERROR));
        registry.set_signer_validity(addr1, Ok(true));

        let valid = checker.select_first_valid_enclave(0, |_| true, Some).await.unwrap().unwrap();
        assert_eq!(valid.index, 1);
        assert_eq!(valid.signer, addr1);
    }

    #[tokio::test]
    async fn select_first_valid_propagates_rpc_error_when_none_valid() {
        let registry = MockRegistry::default();
        let checker = two_enclave_client_checker(registry.clone());
        let (addr0, addr1) = two_enclave_client_signers(&checker).await;

        // Enclave 0 RPC fails, enclave 1 reports not-valid. No valid signer,
        // so the RPC error should surface so the operator sees L1 trouble.
        registry.set_signer_validity(addr0, Err(MockRegistry::RPC_ERROR));
        registry.set_signer_validity(addr1, Ok(false));

        let err = checker.select_first_valid_enclave(0, |_| true, Some).await.unwrap_err();
        assert!(matches!(err, RegistrationError::Rpc { .. }), "got {err:?}");
    }

    #[tokio::test]
    async fn select_first_valid_returns_none_when_valid_enclave_claim_races_before_later_rpc_error()
    {
        let registry = MockRegistry::default();
        let checker = two_enclave_client_checker(registry.clone());
        let (addr0, addr1) = two_enclave_client_signers(&checker).await;

        // Enclave 0 is valid onchain, but its slot is claimed concurrently before `try_claim`
        // runs; enclave 1 then fails its L1 RPC. Because a valid enclave was confirmed, the
        // pool is busy rather than lacking valid signers.
        registry.set_signer_validity(addr0, Ok(true));
        registry.set_signer_validity(addr1, Err(MockRegistry::RPC_ERROR));

        let claimed = checker
            .select_first_valid_enclave(0, |_| true, |_valid| None::<ValidSigner>)
            .await
            .expect("confirmed valid enclave should return Ok(None) despite later RPC error");
        assert!(claimed.is_none());
    }

    #[tokio::test]
    async fn select_first_valid_rotates_from_start_index_and_wraps() {
        let registry = MockRegistry::default();
        let checker = two_enclave_client_checker(registry.clone());
        let (addr0, addr1) = two_enclave_client_signers(&checker).await;

        registry.set_signer_validity(addr0, Ok(true));
        registry.set_signer_validity(addr1, Ok(true));

        let calls_before = registry.call_count.load(Ordering::Relaxed);
        let valid = checker.select_first_valid_enclave(1, |_| true, Some).await.unwrap().unwrap();
        assert_eq!(valid.index, 1);
        assert_eq!(valid.signer, addr1);
        assert_eq!(registry.call_count.load(Ordering::Relaxed) - calls_before, 1);

        // Wrapping past index 1 selects enclave 0 when index 1 is not a candidate.
        let valid =
            checker.select_first_valid_enclave(1, |index| index != 1, Some).await.unwrap().unwrap();
        assert_eq!(valid.index, 0);
        assert_eq!(valid.signer, addr0);
    }

    #[tokio::test]
    async fn require_valid_signer_checks_first_enclave_client_only() {
        let registry = MockRegistry::default();
        let checker = two_enclave_client_checker(registry.clone());
        let (addr0, addr1) = two_enclave_client_signers(&checker).await;

        registry.set_signer_validity(addr0, Ok(false));
        registry.set_signer_validity(addr1, Ok(true));

        assert!(matches!(
            checker.require_valid_signer().await.unwrap_err(),
            RegistrationError::NotValid { .. }
        ));
    }

    #[tokio::test]
    async fn validate_enclave_queries_only_requested_index_and_maps_outcomes() {
        let registry = MockRegistry::default();
        let checker = two_enclave_client_checker(registry.clone());
        let (addr0, addr1) = two_enclave_client_signers(&checker).await;

        registry.set_signer_validity(addr0, Ok(false));
        registry.set_signer_validity(addr1, Ok(true));

        let calls_before = registry.call_count.load(Ordering::Relaxed);
        let valid = checker.validate_enclave(1).await.unwrap();
        assert_eq!(valid.index, 1);
        assert_eq!(valid.signer, addr1);
        assert_eq!(registry.call_count.load(Ordering::Relaxed) - calls_before, 1);

        let err = checker.validate_enclave(0).await.unwrap_err();
        assert!(matches!(err, RegistrationError::NotValid { signer } if signer == addr0));

        let err = checker.validate_enclave(99).await.unwrap_err();
        assert!(matches!(err, RegistrationError::Setup(_)));

        registry.set_signer_validity(addr1, Err(MockRegistry::RPC_ERROR));
        let err = checker.validate_enclave(1).await.unwrap_err();
        assert!(matches!(err, RegistrationError::Rpc { signer, .. } if signer == addr1));
    }
}
