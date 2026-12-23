//! Signer lifecycle orchestration for the registrar.
//!
//! Coordinates hinted certificate caching, signer registration, and orphaned
//! signer cleanup after the driver has resolved discovered prover instances.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use alloy_primitives::{Address, B256, Bytes, b256, keccak256};
use alloy_sol_types::SolCall;
use async_trait::async_trait;
use base_proof_contracts::{
    CertManagerAuthorizationError, CertManagerClient, ContractError, ITEEProverRegistry,
    TEEProverRegistryClient, decode_cert_manager_authorization_error,
    encode_register_signer_calldata, encode_revoke_cert_calldata,
    encode_verify_ca_cert_with_hints_calldata, encode_verify_client_cert_with_hints_calldata,
};
use base_tx_manager::{TxCandidate, TxManager, TxManagerError};
use tokio::{
    sync::{Mutex as AsyncMutex, Semaphore},
    task,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, instrument, warn};

use crate::{
    AttestationPlanner, CertKind, CertPlan, P384Hints, PINNED_ROOT_CERT_HASH, ProtectedSigners,
    RegistrarError, RegistrarMetrics, RegistrationHints, RegistrationPlan, Result, crl,
};

/// Default maximum number of transaction submission retries for transient
/// errors before giving up.
pub const DEFAULT_MAX_TX_RETRIES: u32 = 3;

/// Default initial delay between transaction submission retries in seconds.
pub const DEFAULT_TX_RETRY_DELAY_SECS: u64 = 5;

const ATTESTATION_NONCE_DOMAIN: &[u8] = b"base-proof-tee-registrar:attestation-nonce:v1";
const CRL_FETCH_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_TX_RETRY_BACKOFF_DELAY: Duration = Duration::from_secs(60);
/// Inline retries for transient `isRevoked` read failures; exhausting them fails the attempt closed.
const MAX_IS_REVOKED_RETRIES: u32 = 3;
const IS_REVOKED_RETRY_DELAY: Duration = Duration::from_millis(250);
const DEBUG_MODE_PCR0_HASH: B256 =
    b256!("0xc980e59163ce244bb4bb6211f48c7b46f88a4f40943e84eb99bdc41e129bd293");

/// Runtime configuration for [`SignerManager`].
#[derive(Debug, Clone, Copy)]
pub struct SignerManagerConfig {
    /// Maximum concurrent hint-generation, attestation-authentication, and CRL-check tasks.
    pub max_concurrency: usize,
    /// Maximum number of transaction submission retries for transient errors.
    pub max_tx_retries: u32,
    /// Delay between transaction submission retries.
    pub tx_retry_delay: Duration,
    /// Maximum attestation age accepted before onchain submission.
    pub max_attestation_age: Duration,
    /// Enables fail-closed AWS CRL checks and issuer/serial revocation transactions.
    pub crl_checks_enabled: bool,
}

/// What one certificate-cache transaction attempt did onchain.
///
/// Each variant maps to exactly one terminal `cert_cache_tx_total` outcome, so the retry loop can
/// record the counter from this value instead of at each of its exits.
#[derive(Debug)]
pub enum CacheTxAttempt {
    /// The submitted transaction cached a usable certificate.
    Cached,
    /// The certificate is cached, but not by this attempt's successful receipt.
    ObservedCached,
    /// The signer task was cancelled before the onchain state could be confirmed.
    Cancelled,
    /// The transaction was included but reverted.
    Reverted(RegistrarError),
    /// The attempt failed permanently.
    Failed(RegistrarError),
    /// The submission failed with a retryable error and retries remain.
    Retry(TxManagerError),
}

impl CacheTxAttempt {
    /// Returns the bounded `cert_cache_tx_total` outcome label for this attempt.
    pub const fn outcome(&self) -> &'static str {
        match self {
            Self::Cached => RegistrarMetrics::TX_OUTCOME_SUCCEEDED,
            Self::ObservedCached => RegistrarMetrics::TX_OUTCOME_OBSERVED_CACHED,
            Self::Cancelled => RegistrarMetrics::TX_OUTCOME_CANCELLED,
            Self::Reverted(_) => RegistrarMetrics::TX_OUTCOME_REVERTED,
            Self::Failed(_) => RegistrarMetrics::TX_OUTCOME_FAILED,
            Self::Retry(_) => RegistrarMetrics::TX_OUTCOME_RETRY,
        }
    }
}

/// Resolves the certificate manager to use for one registration attempt.
#[async_trait]
pub trait CertManagerResolver<C>: Send + Sync + std::fmt::Debug {
    /// Read the current binding from the configured registry and validator.
    async fn resolve(&self, registry: &dyn TEEProverRegistryClient) -> Result<C>;
}

/// Coordinates signer registration and orphan signer deregistration.
#[derive(Debug)]
pub struct SignerManager<R, C, T> {
    registry: R,
    cert_manager_resolver: Box<dyn CertManagerResolver<C>>,
    tx_manager: T,
    hint_semaphore: Arc<Semaphore>,
    auth_semaphore: Arc<Semaphore>,
    cert_locks: Mutex<HashMap<B256, Weak<AsyncMutex<()>>>>,
    crl_client: Option<crl::CrlClient>,
    #[cfg(test)]
    trusted_root_cert_hash: B256,
    max_tx_retries: u32,
    tx_retry_delay: Duration,
    max_attestation_age: Duration,
}

impl<R, C, T> SignerManager<R, C, T> {
    /// Creates a signer manager from the signer lifecycle dependencies.
    ///
    /// Every registration attempt resolves its certificate manager through
    /// `cert_manager_resolver`, so a registry or validator upgrade takes effect on the next attempt.
    pub fn new(
        registry: R,
        cert_manager_resolver: impl CertManagerResolver<C> + 'static,
        tx_manager: T,
        config: SignerManagerConfig,
    ) -> Result<Self> {
        let crl_client = config
            .crl_checks_enabled
            .then(|| crl::CrlClient::new(CRL_FETCH_TIMEOUT, config.max_concurrency))
            .transpose()
            .map_err(|e| RegistrarError::Config(e.to_string()))?;
        Ok(Self {
            registry,
            cert_manager_resolver: Box::new(cert_manager_resolver),
            tx_manager,
            hint_semaphore: Arc::new(Semaphore::new(config.max_concurrency.max(1))),
            auth_semaphore: Arc::new(Semaphore::new(config.max_concurrency.max(1))),
            cert_locks: Mutex::new(HashMap::new()),
            crl_client,
            #[cfg(test)]
            trusted_root_cert_hash: PINNED_ROOT_CERT_HASH,
            max_tx_retries: config.max_tx_retries,
            tx_retry_delay: config.tx_retry_delay,
            max_attestation_age: config.max_attestation_age,
        })
    }

    /// Derives the deterministic attestation nonce for a registry/signer pair.
    pub fn attestation_nonce_for(registry_address: Address, signer: Address) -> [u8; 32] {
        let mut input = Vec::with_capacity(
            ATTESTATION_NONCE_DOMAIN.len()
                + registry_address.as_slice().len()
                + signer.as_slice().len(),
        );
        input.extend_from_slice(ATTESTATION_NONCE_DOMAIN);
        input.extend_from_slice(registry_address.as_slice());
        input.extend_from_slice(signer.as_slice());
        *keccak256(input)
    }

    fn cert_lock(&self, cert_hash: B256) -> Arc<AsyncMutex<()>> {
        let mut locks = self.cert_locks.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(&cert_hash).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(AsyncMutex::new(()));
        locks.insert(cert_hash, Arc::downgrade(&lock));
        lock
    }

    fn retry_delay(&self, retry: u32) -> Duration {
        self.tx_retry_delay
            .saturating_mul(2_u32.saturating_pow(retry.saturating_sub(1)))
            .min(MAX_TX_RETRY_BACKOFF_DELAY.max(self.tx_retry_delay))
    }

    fn now() -> (u64, u64) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        (now.as_secs(), u64::try_from(now.as_millis()).unwrap_or(u64::MAX))
    }

    fn ensure_attestation_fresh(&self, signer: Address, timestamp_ms: u64) -> Result<()> {
        let (now_secs, now_ms) = Self::now();
        let timestamp_secs = timestamp_ms / 1000;
        // A same-second attestation is valid to submit because transaction execution will occur
        // in a later block; the Registry remains the authority on its block-timestamp boundary.
        if timestamp_secs > now_secs {
            return Err(RegistrarError::FutureAttestationProof { signer, timestamp_ms });
        }
        if timestamp_secs.saturating_add(self.max_attestation_age.as_secs()) <= now_secs {
            let age = Duration::from_millis(now_ms.saturating_sub(timestamp_ms));
            warn!(
                signer = %signer,
                age_secs = age.as_secs(),
                max_age_secs = self.max_attestation_age.as_secs(),
                timestamp_ms,
                "pre-submission freshness check failed"
            );
            return Err(RegistrarError::StaleAttestationProof {
                signer,
                age,
                max_age: self.max_attestation_age,
            });
        }
        Ok(())
    }
}

impl<R, C, T> SignerManager<R, C, T>
where
    R: TEEProverRegistryClient,
{
    /// Derives the deterministic attestation nonce for a signer.
    pub fn attestation_nonce(&self, signer: Address) -> [u8; 32] {
        Self::attestation_nonce_for(self.registry.address(), signer)
    }

    fn validate_plan(&self, expected_signer: Address, plan: &RegistrationPlan) -> Result<()> {
        if plan.signer != expected_signer {
            return Err(RegistrarError::InvalidAttestationProof(format!(
                "signer mismatch: expected {expected_signer}, got {}",
                plan.signer
            )));
        }
        let expected_nonce = self.attestation_nonce(expected_signer);
        if plan.nonce.as_deref() != Some(expected_nonce.as_slice()) {
            return Err(RegistrarError::InvalidAttestationProof(format!(
                "nonce mismatch for signer {expected_signer}: expected 0x{}, got {}",
                hex::encode(expected_nonce),
                plan.nonce
                    .as_deref()
                    .map(|nonce| format!("0x{}", hex::encode(nonce)))
                    .unwrap_or_else(|| "null".into())
            )));
        }
        if plan.pcr0.len() != 48 || keccak256(&plan.pcr0) == DEBUG_MODE_PCR0_HASH {
            return Err(RegistrarError::InvalidAttestationProof(
                "PCR0 must be a non-debug 48-byte measurement".into(),
            ));
        }
        #[cfg(test)]
        let trusted_root = self.trusted_root_cert_hash;
        #[cfg(not(test))]
        let trusted_root = PINNED_ROOT_CERT_HASH;
        if plan.root_cert_hash != trusted_root || keccak256(&plan.root_cert) != trusted_root {
            return Err(RegistrarError::InvalidAttestationProof(
                "registration plan does not use the pinned Nitro root certificate".into(),
            ));
        }
        if plan.certs.last().is_none_or(|cert| cert.kind != CertKind::Leaf) {
            return Err(RegistrarError::InvalidAttestationProof(
                "certificate plan must end in one leaf certificate".into(),
            ));
        }
        if plan.certs[..plan.certs.len() - 1].iter().any(|cert| cert.kind != CertKind::Ca) {
            return Err(RegistrarError::InvalidAttestationProof(
                "non-leaf certificate plan contains a non-CA certificate".into(),
            ));
        }
        let mut parent_hash = plan.root_cert_hash;
        for cert in &plan.certs {
            if cert.parent_cert_hash != parent_hash {
                return Err(RegistrarError::InvalidAttestationProof(format!(
                    "certificate {} has an unexpected parent hash",
                    cert.label
                )));
            }
            parent_hash = cert.cert_hash;
        }
        if plan.leaf_cert_hash != parent_hash {
            return Err(RegistrarError::InvalidAttestationProof(
                "leaf certificate hash does not match the final cache step".into(),
            ));
        }
        self.ensure_attestation_fresh(expected_signer, plan.timestamp)
    }
}

impl<R, C, T> SignerManager<R, C, T>
where
    R: TEEProverRegistryClient,
    C: CertManagerClient,
    T: TxManager,
{
    /// Attempts to register a signer onchain if it is not already registered.
    #[instrument(
        name = "registrar.register_signer",
        skip_all,
        fields(instance_id = %instance_id, signer = %signer_address),
        err(Display)
    )]
    pub async fn register_signer(
        &self,
        instance_id: &str,
        signer_address: Address,
        attestation_bytes: &[u8],
        signer_cancel: &CancellationToken,
    ) -> Result<()> {
        #[cfg(test)]
        let plan = AttestationPlanner::prepare_registration_plan_for_root(
            attestation_bytes,
            self.trusted_root_cert_hash,
        )?;
        #[cfg(not(test))]
        let plan = AttestationPlanner::prepare_registration_plan(attestation_bytes)?;
        self.register_plan(instance_id, signer_address, plan, None, signer_cancel).await
    }

    async fn register_plan(
        &self,
        instance_id: &str,
        signer_address: Address,
        plan: RegistrationPlan,
        prepared_hints: Option<RegistrationHints>,
        signer_cancel: &CancellationToken,
    ) -> Result<()> {
        let result = self
            .register_plan_attempt(instance_id, signer_address, plan, prepared_hints, signer_cancel)
            .await;
        // `proof_stale` counts registration attempts abandoned because the attestation aged out.
        if matches!(result, Err(RegistrarError::StaleAttestationProof { .. })) {
            RegistrarMetrics::record_registration_stage(
                RegistrarMetrics::REGISTRATION_STAGE_PROOF_STALE,
            );
        }
        result
    }

    async fn register_plan_attempt(
        &self,
        instance_id: &str,
        signer_address: Address,
        plan: RegistrationPlan,
        prepared_hints: Option<RegistrationHints>,
        signer_cancel: &CancellationToken,
    ) -> Result<()> {
        self.validate_plan(signer_address, &plan)?;
        if signer_cancel.is_cancelled() {
            return Ok(());
        }

        // Pin one binding for every read and write in this attempt.
        let Some(cert_manager) = signer_cancel
            .run_until_cancelled(self.cert_manager_resolver.resolve(&self.registry))
            .await
            .transpose()?
        else {
            return Ok(());
        };
        let cert_manager = &cert_manager;

        // Keep revocation monitoring active for already-registered signers. Persisting a newly
        // observed CRL entry protects every future registration that shares this certificate chain.
        if !self.check_revocations(cert_manager, &plan, signer_cancel).await? {
            return Ok(());
        }
        let authenticated = if let Some(crl_client) = &self.crl_client {
            if !self.check_crls(cert_manager, &plan, crl_client, signer_cancel).await? {
                return Ok(());
            }
            true
        } else {
            false
        };

        let Some(already_registered) = signer_cancel
            .run_until_cancelled(self.registry.is_registered_signer(signer_address))
            .await
            .transpose()?
        else {
            return Ok(());
        };
        if already_registered {
            RegistrarMetrics::record_registration_stage(
                RegistrarMetrics::REGISTRATION_STAGE_ALREADY_REGISTERED,
            );
            debug!(signer = %signer_address, instance = %instance_id, "already registered");
            return Ok(());
        }

        if !self.validate_root_cache(cert_manager, &plan, signer_cancel).await? {
            return Ok(());
        }
        if !authenticated && !self.authenticate_plan(&plan, signer_cancel).await? {
            return Ok(());
        }

        let hints = match prepared_hints {
            Some(hints) => hints,
            None => {
                RegistrarMetrics::record_registration_stage(
                    RegistrarMetrics::REGISTRATION_STAGE_PROOF_STARTED,
                );
                let Some(permit) = signer_cancel
                    .run_until_cancelled(Arc::clone(&self.hint_semaphore).acquire_owned())
                    .await
                else {
                    RegistrarMetrics::record_registration_stage(
                        RegistrarMetrics::REGISTRATION_STAGE_PROOF_CANCELLED,
                    );
                    return Ok(());
                };
                let permit = permit.map_err(|_| {
                    RegistrarMetrics::record_registration_stage(
                        RegistrarMetrics::REGISTRATION_STAGE_PROOF_FAILED,
                    );
                    RegistrarError::Service("hint-generation semaphore closed unexpectedly".into())
                })?;
                let hint_plan = plan.clone();
                let task = task::spawn_blocking(move || {
                    let _permit = permit;
                    P384Hints::for_registration_plan(&hint_plan.root_cert, &hint_plan)
                });
                let Some(hints) = signer_cancel.run_until_cancelled(task).await else {
                    RegistrarMetrics::record_registration_stage(
                        RegistrarMetrics::REGISTRATION_STAGE_PROOF_CANCELLED,
                    );
                    return Ok(());
                };
                let hints = hints
                    .map_err(|e| {
                        RegistrarMetrics::record_registration_stage(
                            RegistrarMetrics::REGISTRATION_STAGE_PROOF_FAILED,
                        );
                        RegistrarError::Service(format!("hint-generation task failed: {e}"))
                    })?
                    .map_err(|e| {
                        RegistrarMetrics::record_registration_stage(
                            RegistrarMetrics::REGISTRATION_STAGE_PROOF_FAILED,
                        );
                        crate::PlannerError::from(e)
                    })?;
                RegistrarMetrics::record_registration_stage(
                    RegistrarMetrics::REGISTRATION_STAGE_PROOF_SUCCEEDED,
                );
                hints
            }
        };

        if hints.cert_signature_hints.len() != plan.certs.len() {
            return Err(RegistrarError::InvalidAttestationProof(format!(
                "certificate hint count mismatch: expected {}, got {}",
                plan.certs.len(),
                hints.cert_signature_hints.len()
            )));
        }
        for (cert, cert_hints) in plan.certs.iter().zip(&hints.cert_signature_hints) {
            RegistrarMetrics::record_hint_size(
                RegistrarMetrics::cert_kind_label(cert.kind),
                cert_hints.len(),
            );
        }
        RegistrarMetrics::record_hint_size(
            RegistrarMetrics::HINT_KIND_ATTESTATION,
            hints.attestation_hints.len(),
        );
        for (cert, cert_hints) in plan.certs.iter().zip(&hints.cert_signature_hints) {
            if !self
                .ensure_cert_cached(
                    cert_manager,
                    cert,
                    cert_hints,
                    signer_address,
                    plan.timestamp,
                    signer_cancel,
                )
                .await?
            {
                return Ok(());
            }
        }

        self.submit_registration(instance_id, signer_address, &plan, &hints, signer_cancel).await
    }

    async fn authenticate_plan(
        &self,
        plan: &RegistrationPlan,
        signer_cancel: &CancellationToken,
    ) -> Result<bool> {
        let Some(permit) = signer_cancel
            .run_until_cancelled(Arc::clone(&self.auth_semaphore).acquire_owned())
            .await
        else {
            return Ok(false);
        };
        let permit = permit.map_err(|_| {
            RegistrarError::Service("authentication semaphore closed unexpectedly".into())
        })?;
        let plan = plan.clone();
        #[cfg(test)]
        let trusted_root = self.trusted_root_cert_hash;
        let task = task::spawn_blocking(move || {
            let _permit = permit;
            #[cfg(test)]
            {
                AttestationPlanner::authenticate_registration_plan_for_root(&plan, trusted_root)
            }
            #[cfg(not(test))]
            {
                AttestationPlanner::authenticate_registration_plan(&plan)
            }
        });
        let Some(result) = signer_cancel.run_until_cancelled(task).await else {
            return Ok(false);
        };
        result
            .map_err(|e| RegistrarError::Service(format!("authentication task failed: {e}")))??;
        Ok(true)
    }

    async fn check_revocations(
        &self,
        cert_manager: &C,
        plan: &RegistrationPlan,
        signer_cancel: &CancellationToken,
    ) -> Result<bool> {
        let checks = std::iter::once(("pinned root certificate", plan.root_cert_hash))
            .chain(plan.certs.iter().map(|cert| (cert.label.as_str(), cert.revocation_id)));
        for (label, cert_id) in checks {
            RegistrarMetrics::onchain_revocation_checks_total().increment(1);
            let Some(revoked) =
                self.is_revoked_with_retry(cert_manager, cert_id, signer_cancel).await?
            else {
                return Ok(false);
            };
            if revoked {
                RegistrarMetrics::onchain_revocations_detected().increment(1);
                if !self.authenticate_plan(plan, signer_cancel).await? {
                    return Ok(false);
                }
                self.deregister_revoked_signer(plan.signer, signer_cancel).await;
                return Err(RegistrarError::RevokedCertificate { label: label.into(), cert_id });
            }
        }
        Ok(true)
    }

    /// Reads `isRevoked`, retrying transient transport failures; `None` means cancelled.
    async fn is_revoked_with_retry(
        &self,
        cert_manager: &C,
        cert_id: B256,
        signer_cancel: &CancellationToken,
    ) -> Result<Option<bool>> {
        let mut retry = 0;
        loop {
            let Some(result) =
                signer_cancel.run_until_cancelled(cert_manager.is_revoked(cert_id)).await
            else {
                return Ok(None);
            };
            match result {
                Err(error) if error.is_transient() && retry < MAX_IS_REVOKED_RETRIES => {
                    let delay = IS_REVOKED_RETRY_DELAY.saturating_mul(1 << retry);
                    retry += 1;
                    warn!(
                        error = %error,
                        cert_id = %cert_id,
                        retry,
                        max_retries = MAX_IS_REVOKED_RETRIES,
                        delay = ?delay,
                        "transient isRevoked failure, retrying"
                    );
                    if signer_cancel.run_until_cancelled(tokio::time::sleep(delay)).await.is_none()
                    {
                        return Ok(None);
                    }
                }
                result => return Ok(Some(result?)),
            }
        }
    }

    async fn validate_root_cache(
        &self,
        cert_manager: &C,
        plan: &RegistrationPlan,
        signer_cancel: &CancellationToken,
    ) -> Result<bool> {
        let root = CertPlan {
            kind: CertKind::Ca,
            label: "pinned root certificate".into(),
            cert: plan.root_cert.clone(),
            cert_hash: plan.root_cert_hash,
            parent_cert_hash: B256::ZERO,
            revocation_id: plan.root_cert_hash,
        };
        match self.validate_cached_cert(cert_manager, &root, signer_cancel).await? {
            None => Ok(false),
            Some(true) => Ok(true),
            Some(false) => Err(RegistrarError::InvalidAttestationProof(
                "pinned root certificate is not cached by CertManager".into(),
            )),
        }
    }

    async fn check_crls(
        &self,
        cert_manager: &C,
        plan: &RegistrationPlan,
        crl_client: &crl::CrlClient,
        signer_cancel: &CancellationToken,
    ) -> Result<bool> {
        // Authenticate the Nitro attestation and certificate chain before any outbound CRL fetches
        // so untrusted endpoints cannot trigger SSRF/DoS via forged CDP URLs.
        if !self.authenticate_plan(plan, signer_cancel).await? {
            return Ok(false);
        }
        let cert_infos = crl::CertCrlInfo::from_cert_plans(&plan.root_cert, &plan.certs)
            .inspect_err(|e| {
                RegistrarMetrics::crl_checks_total().increment(1);
                RegistrarMetrics::crl_check_outcomes_total(
                    RegistrarMetrics::CRL_OUTCOME_INDETERMINATE,
                )
                .increment(1);
                RegistrarMetrics::record_crl_error(e.kind().as_label());
            })?;
        let Some(mut result) =
            signer_cancel.run_until_cancelled(crl_client.check_chain(&cert_infos)).await
        else {
            return Ok(false);
        };
        RegistrarMetrics::crl_checks_total().increment(1);
        if !result.errors.is_empty() {
            RegistrarMetrics::crl_check_outcomes_total(RegistrarMetrics::CRL_OUTCOME_INDETERMINATE)
                .increment(1);
            for err in &result.errors {
                RegistrarMetrics::record_crl_error(err.kind().as_label());
            }
        }
        if result.is_clean() {
            RegistrarMetrics::crl_check_outcomes_total(RegistrarMetrics::CRL_OUTCOME_CLEAN)
                .increment(1);
            return Ok(true);
        }
        if result.revoked.is_empty() {
            return Err(result.errors.remove(0).into());
        }
        RegistrarMetrics::crl_check_outcomes_total(RegistrarMetrics::CRL_OUTCOME_REVOKED)
            .increment(1);
        RegistrarMetrics::crl_revocations_detected().increment(result.revoked.len() as u64);
        for cert in &result.revoked {
            if let Err(e) = self
                .submit_revocation(cert_manager, cert.revocation_id, plan.signer, signer_cancel)
                .await
            {
                warn!(
                    error = %e,
                    cert_id = %cert.revocation_id,
                    "failed to persist CRL revocation"
                );
                RegistrarMetrics::revoke_cert_tx_failures().increment(1);
            }
        }
        self.deregister_revoked_signer(plan.signer, signer_cancel).await;
        let first = result.revoked[0];
        Err(RegistrarError::RevokedCertificate {
            label: format!("CA certificate {}", first.index),
            cert_id: first.revocation_id,
        })
    }

    /// Attempts deregistration after the caller confirms revocation, recording failures.
    pub async fn deregister_revoked_signer(&self, signer: Address, cancel: &CancellationToken) {
        if let Err(error) = self.submit_deregistration(signer, cancel).await {
            warn!(%error, %signer, "failed to deregister revoked signer");
            RegistrarMetrics::processing_errors_total().increment(1);
        }
    }

    /// Deregisters a registered signer with bounded retries and cooperative cancellation.
    pub async fn submit_deregistration(
        &self,
        signer: Address,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let Some(registered) = cancel
            .run_until_cancelled(self.registry.is_registered_signer(signer))
            .await
            .transpose()?
        else {
            return Ok(());
        };
        if !registered {
            return Ok(());
        }
        let candidate = TxCandidate {
            tx_data: Bytes::from(ITEEProverRegistry::deregisterSignerCall { signer }.abi_encode()),
            to: Some(self.registry.address()),
            ..Default::default()
        };
        for retry in 0..=self.max_tx_retries {
            if cancel.is_cancelled() {
                return Ok(());
            }
            // Once sent, let TxManager finish tracking the transaction even if the signer task is cancelled.
            let result = self.tx_manager.send(candidate.clone()).await;
            if let Ok(receipt) = &result
                && receipt.inner.status()
            {
                info!(%signer, tx_hash = %receipt.transaction_hash, "revoked signer deregistered");
                RegistrarMetrics::deregistrations_total().increment(1);
                return Ok(());
            }
            let observed =
                cancel.run_until_cancelled(self.registry.is_registered_signer(signer)).await;
            match observed {
                None => return Ok(()),
                Some(Ok(false)) => {
                    RegistrarMetrics::deregistrations_total().increment(1);
                    return Ok(());
                }
                Some(Err(error)) => {
                    warn!(%error, %signer, "failed to query signer after deregistration")
                }
                Some(Ok(true)) => {}
            }
            match result {
                Ok(receipt) => {
                    return Err(RegistrarError::ReceiptReverted {
                        tx_hash: receipt.transaction_hash,
                    });
                }
                Err(error) => {
                    if !error.is_retryable() || retry == self.max_tx_retries {
                        return Err(error.into());
                    }
                    if !self
                        .sleep_before_retry(retry + 1, signer, "deregistration", &error, cancel)
                        .await
                    {
                        return Ok(());
                    }
                }
            }
        }
        unreachable!("bounded deregistration retry loop must return")
    }

    async fn submit_revocation(
        &self,
        cert_manager: &C,
        cert_id: B256,
        signer: Address,
        signer_cancel: &CancellationToken,
    ) -> Result<()> {
        let candidate = TxCandidate {
            tx_data: encode_revoke_cert_calldata(cert_id),
            to: Some(cert_manager.address()),
            ..Default::default()
        };
        for retry in 0..=self.max_tx_retries {
            if signer_cancel.is_cancelled() {
                return Ok(());
            }
            let result = self.tx_manager.send(candidate.clone()).await;
            let observed_revoked =
                self.is_revoked_with_retry(cert_manager, cert_id, signer_cancel).await;
            if matches!(observed_revoked, Ok(None)) {
                return Ok(());
            }
            if matches!(observed_revoked, Ok(Some(true))) {
                RegistrarMetrics::revoke_cert_success_total().increment(1);
                return Ok(());
            }
            match result {
                Ok(receipt) if receipt.inner.status() => {
                    return Err(RegistrarError::InvalidAttestationProof(format!(
                        "revokeCert transaction {} succeeded without setting revocation state",
                        receipt.transaction_hash
                    )));
                }
                Ok(receipt) => {
                    RegistrarMetrics::revoke_cert_reverted_total().increment(1);
                    return Err(RegistrarError::ReceiptReverted {
                        tx_hash: receipt.transaction_hash,
                    });
                }
                Err(error) => {
                    if Self::cert_manager_authorization_error(&error).is_some() {
                        warn!(
                            error = %error,
                            cert_id = %cert_id,
                            "CertManager revocation sender is not authorized"
                        );
                    }
                    if !error.is_retryable() || retry == self.max_tx_retries {
                        return Err(error.into());
                    }
                    let retry = retry + 1;
                    if !self
                        .sleep_before_retry(retry, signer, "revocation", &error, signer_cancel)
                        .await
                    {
                        return Ok(());
                    }
                }
            }
        }
        unreachable!("bounded revocation retry loop must return")
    }

    fn cert_manager_authorization_error(
        error: &TxManagerError,
    ) -> Option<CertManagerAuthorizationError> {
        let TxManagerError::ExecutionReverted { data, reason } = error else {
            return None;
        };
        data.as_deref()
            .and_then(|data| decode_cert_manager_authorization_error(data.as_ref()))
            .or_else(|| {
                let reason = reason.as_deref()?;
                if reason.contains("NotOwner") {
                    Some(CertManagerAuthorizationError::NotOwner)
                } else if reason.contains("NotRevoker") {
                    Some(CertManagerAuthorizationError::NotRevoker)
                } else {
                    None
                }
            })
    }

    async fn ensure_cert_cached(
        &self,
        cert_manager: &C,
        cert: &CertPlan,
        signature_hints: &[u8],
        signer: Address,
        timestamp_ms: u64,
        signer_cancel: &CancellationToken,
    ) -> Result<bool> {
        let lock = self.cert_lock(cert.cert_hash);
        let Some(_guard) = signer_cancel.run_until_cancelled(lock.lock()).await else {
            return Ok(false);
        };

        match self.validate_cached_cert(cert_manager, cert, signer_cancel).await? {
            None => return Ok(false),
            Some(true) => {
                RegistrarMetrics::record_cache_lookup(cert.kind, true);
                return Ok(true);
            }
            Some(false) => RegistrarMetrics::record_cache_lookup(cert.kind, false),
        }

        let tx_data = match cert.kind {
            CertKind::Ca => encode_verify_ca_cert_with_hints_calldata(
                Bytes::copy_from_slice(&cert.cert),
                cert.parent_cert_hash,
                Bytes::copy_from_slice(signature_hints),
            ),
            CertKind::Leaf => encode_verify_client_cert_with_hints_calldata(
                Bytes::copy_from_slice(&cert.cert),
                cert.parent_cert_hash,
                Bytes::copy_from_slice(signature_hints),
            ),
        };
        let candidate =
            TxCandidate { tx_data, to: Some(cert_manager.address()), ..Default::default() };

        for retry in 0..=self.max_tx_retries {
            if signer_cancel.is_cancelled() {
                return Ok(false);
            }
            self.ensure_attestation_fresh(signer, timestamp_ms)?;
            RegistrarMetrics::record_cache_tx(cert.kind, RegistrarMetrics::TX_OUTCOME_SUBMITTED);
            let attempt =
                self.cache_tx_attempt(cert_manager, cert, &candidate, retry, signer_cancel).await;
            RegistrarMetrics::record_cache_tx(cert.kind, attempt.outcome());
            match attempt {
                CacheTxAttempt::Cached | CacheTxAttempt::ObservedCached => return Ok(true),
                CacheTxAttempt::Cancelled => return Ok(false),
                CacheTxAttempt::Reverted(error) | CacheTxAttempt::Failed(error) => {
                    return Err(error);
                }
                CacheTxAttempt::Retry(error) => {
                    if !self
                        .sleep_before_retry(
                            retry + 1,
                            signer,
                            "certificate cache",
                            &error,
                            signer_cancel,
                        )
                        .await
                    {
                        return Ok(false);
                    }
                }
            }
        }
        unreachable!("bounded certificate retry loop must return")
    }

    /// Sends one certificate-cache transaction and classifies what it did onchain.
    ///
    /// The outcome is returned rather than recorded here so that every exit of the retry loop
    /// pairs its `submitted` count with exactly one terminal `cert_cache_tx_total` outcome.
    async fn cache_tx_attempt(
        &self,
        cert_manager: &C,
        cert: &CertPlan,
        candidate: &TxCandidate,
        retry: u32,
        signer_cancel: &CancellationToken,
    ) -> CacheTxAttempt {
        let result = self.tx_manager.send(candidate.clone()).await;
        let state_error = match self.validate_cached_cert(cert_manager, cert, signer_cancel).await {
            Ok(Some(true)) => {
                return if result.as_ref().is_ok_and(|receipt| receipt.inner.status()) {
                    CacheTxAttempt::Cached
                } else {
                    CacheTxAttempt::ObservedCached
                };
            }
            Ok(None) => return CacheTxAttempt::Cancelled,
            Err(
                error @ (RegistrarError::ExpiredCertificate { .. }
                | RegistrarError::RevokedCertificate { .. }
                | RegistrarError::InvalidAttestationProof(_)),
            ) => return CacheTxAttempt::Failed(error),
            Err(error) => {
                warn!(
                    error = %error,
                    cert_hash = %cert.cert_hash,
                    "failed to reread certificate state after transaction"
                );
                Some(error)
            }
            Ok(Some(false)) => None,
        };

        match result {
            Ok(receipt) if receipt.inner.status() => {
                CacheTxAttempt::Failed(state_error.unwrap_or_else(|| {
                    RegistrarError::InvalidAttestationProof(format!(
                        "certificate {} was not usable after successful cache transaction {}",
                        cert.label, receipt.transaction_hash
                    ))
                }))
            }
            Ok(receipt) => CacheTxAttempt::Reverted(RegistrarError::CertificateCacheReverted {
                cert_hash: cert.cert_hash,
                tx_hash: receipt.transaction_hash,
            }),
            Err(error) if error.is_retryable() && retry < self.max_tx_retries => {
                CacheTxAttempt::Retry(error)
            }
            Err(error) => CacheTxAttempt::Failed(error.into()),
        }
    }

    async fn validate_cached_cert(
        &self,
        cert_manager: &C,
        cert: &CertPlan,
        signer_cancel: &CancellationToken,
    ) -> Result<Option<bool>> {
        let Some(verified) = signer_cancel
            .run_until_cancelled(cert_manager.load_verified(cert.cert_hash))
            .await
            .transpose()?
        else {
            return Ok(None);
        };
        let Some(revoked) =
            self.is_revoked_with_retry(cert_manager, cert.revocation_id, signer_cancel).await?
        else {
            return Ok(None);
        };
        if revoked {
            return Err(RegistrarError::RevokedCertificate {
                label: cert.label.clone(),
                cert_id: cert.revocation_id,
            });
        }
        if verified.public_key.is_empty() {
            return Ok(Some(false));
        }
        let (now_secs, _) = Self::now();
        if verified.not_after < now_secs {
            return Err(RegistrarError::ExpiredCertificate {
                label: cert.label.clone(),
                not_after: verified.not_after,
            });
        }
        if verified.ca != (cert.kind == CertKind::Ca) {
            return Err(RegistrarError::InvalidAttestationProof(format!(
                "cached certificate {} has the wrong certificate kind",
                cert.label
            )));
        }

        let warm_result = match cert.kind {
            CertKind::Ca => {
                let Some(result) = signer_cancel
                    .run_until_cancelled(cert_manager.verify_ca_cert_with_hints(
                        Bytes::copy_from_slice(&cert.cert),
                        cert.parent_cert_hash,
                        Bytes::new(),
                    ))
                    .await
                else {
                    return Ok(None);
                };
                result.map(|returned_hash| returned_hash == cert.cert_hash)
            }
            CertKind::Leaf => {
                let Some(result) = signer_cancel
                    .run_until_cancelled(cert_manager.verify_client_cert_with_hints(
                        Bytes::copy_from_slice(&cert.cert),
                        cert.parent_cert_hash,
                        Bytes::new(),
                    ))
                    .await
                else {
                    return Ok(None);
                };
                result.map(|returned| !returned.ca && !returned.public_key.is_empty())
            }
        };
        match warm_result {
            Ok(true) => Ok(Some(true)),
            Ok(false) => Err(RegistrarError::InvalidAttestationProof(format!(
                "cached certificate {} returned inconsistent metadata",
                cert.label
            ))),
            Err(error)
                if error.is_execution_revert()
                    || matches!(&error, ContractError::Validation(_)) =>
            {
                Err(RegistrarError::InvalidAttestationProof(format!(
                    "cached certificate {} failed warm validation: {error}",
                    cert.label
                )))
            }
            Err(error) => Err(error.into()),
        }
    }

    #[instrument(
        name = "registrar.submit_registration",
        skip_all,
        fields(instance_id = %instance_id, signer = %signer)
    )]
    async fn submit_registration(
        &self,
        instance_id: &str,
        signer: Address,
        plan: &RegistrationPlan,
        hints: &RegistrationHints,
        signer_cancel: &CancellationToken,
    ) -> Result<()> {
        let candidate = TxCandidate {
            tx_data: encode_register_signer_calldata(
                Bytes::copy_from_slice(&plan.attestation_tbs),
                Bytes::copy_from_slice(&plan.signature),
                Bytes::copy_from_slice(&hints.attestation_hints),
            ),
            to: Some(self.registry.address()),
            ..Default::default()
        };
        for retry in 0..=self.max_tx_retries {
            if signer_cancel.is_cancelled() {
                return Ok(());
            }
            self.ensure_attestation_fresh(signer, plan.timestamp)?;
            let Some(registered) = signer_cancel
                .run_until_cancelled(self.registry.is_registered_signer(signer))
                .await
                .transpose()?
            else {
                return Ok(());
            };
            if registered {
                RegistrarMetrics::record_registration_stage(
                    RegistrarMetrics::REGISTRATION_STAGE_TX_OBSERVED_REGISTERED,
                );
                return Ok(());
            }

            info!(
                signer = %signer,
                instance = %instance_id,
                registry = %self.registry.address(),
                "sending hinted registration transaction"
            );
            RegistrarMetrics::record_registration_stage(
                RegistrarMetrics::REGISTRATION_STAGE_TX_SUBMITTED,
            );
            let result = self.tx_manager.send(candidate.clone()).await;
            match result {
                Ok(receipt) if receipt.inner.status() => {
                    info!(signer = %signer, tx_hash = %receipt.transaction_hash, "signer registered");
                    RegistrarMetrics::record_registration_stage(
                        RegistrarMetrics::REGISTRATION_STAGE_TX_SUCCEEDED,
                    );
                    RegistrarMetrics::registrations_total().increment(1);
                    return Ok(());
                }
                Ok(receipt) => {
                    match self.observed_registered(signer, signer_cancel).await {
                        Some(true) | None => return Ok(()),
                        Some(false) => {}
                    }
                    RegistrarMetrics::record_registration_stage(
                        RegistrarMetrics::REGISTRATION_STAGE_TX_REVERTED,
                    );
                    return Err(RegistrarError::ReceiptReverted {
                        tx_hash: receipt.transaction_hash,
                    });
                }
                Err(error) => {
                    match self.observed_registered(signer, signer_cancel).await {
                        Some(true) => {
                            info!(
                                signer = %signer,
                                error = %error,
                                "registration transaction errored but signer is registered"
                            );
                            return Ok(());
                        }
                        None => return Ok(()),
                        Some(false) => {}
                    }
                    if !error.is_retryable() || retry == self.max_tx_retries {
                        RegistrarMetrics::record_registration_stage(
                            RegistrarMetrics::REGISTRATION_STAGE_TX_FAILED,
                        );
                        return Err(error.into());
                    }
                    let retry = retry + 1;
                    RegistrarMetrics::record_registration_stage(
                        RegistrarMetrics::REGISTRATION_STAGE_TX_RETRY,
                    );
                    if !self
                        .sleep_before_retry(retry, signer, "registration", &error, signer_cancel)
                        .await
                    {
                        return Ok(());
                    }
                }
            }
        }
        unreachable!("bounded registration retry loop must return")
    }

    async fn observed_registered(
        &self,
        signer: Address,
        signer_cancel: &CancellationToken,
    ) -> Option<bool> {
        let result =
            signer_cancel.run_until_cancelled(self.registry.is_registered_signer(signer)).await?;
        let registered = match result {
            Ok(registered) => registered,
            Err(error) => {
                warn!(
                    error = %error,
                    signer = %signer,
                    "failed to query registration state after transaction"
                );
                return Some(false);
            }
        };
        if registered {
            RegistrarMetrics::record_registration_stage(
                RegistrarMetrics::REGISTRATION_STAGE_TX_OBSERVED_REGISTERED,
            );
            RegistrarMetrics::registrations_total().increment(1);
        }
        Some(registered)
    }

    async fn sleep_before_retry(
        &self,
        retry: u32,
        signer: Address,
        operation: &'static str,
        error: &TxManagerError,
        signer_cancel: &CancellationToken,
    ) -> bool {
        let delay = self.retry_delay(retry);
        warn!(
            error = %error,
            signer = %signer,
            operation,
            retry,
            max_retries = self.max_tx_retries,
            delay = ?delay,
            "transaction submission failed, retrying"
        );
        signer_cancel.run_until_cancelled(tokio::time::sleep(delay)).await.is_some()
    }

    /// Queries onchain signers and deregisters orphans.
    pub async fn run_orphan_dereg(
        &self,
        protected_signers: &ProtectedSigners,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let Some(registered_signers) =
            cancel.run_until_cancelled(self.registry.get_registered_signers()).await.transpose()?
        else {
            debug!("cancelled before loading registered signers for orphan deregistration");
            return Ok(());
        };
        for signer in
            registered_signers.into_iter().filter(|addr| !protected_signers.contains(addr))
        {
            if cancel.is_cancelled() {
                break;
            }
            let candidate = TxCandidate {
                tx_data: Bytes::from(
                    ITEEProverRegistry::deregisterSignerCall { signer }.abi_encode(),
                ),
                to: Some(self.registry.address()),
                ..Default::default()
            };
            match self.tx_manager.send(candidate).await {
                Ok(receipt) if receipt.inner.status() => {
                    info!(signer = %signer, tx_hash = %receipt.transaction_hash, "signer deregistered");
                    RegistrarMetrics::deregistrations_total().increment(1);
                }
                Ok(receipt) => {
                    warn!(
                        signer = %signer,
                        tx_hash = %receipt.transaction_hash,
                        "deregistration transaction reverted"
                    );
                    RegistrarMetrics::processing_errors_total().increment(1);
                }
                Err(e) => {
                    warn!(error = %e, signer = %signer, "failed to deregister signer");
                    RegistrarMetrics::processing_errors_total().increment(1);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    //! These hand-rolled mocks share one ordered state across contract reads and transaction
    //! writes, which `mockall` cannot express while transactions race through per-certificate locks.

    #[cfg(feature = "metrics")]
    use std::sync::mpsc;
    use std::{
        collections::{HashSet, VecDeque},
        sync::{
            OnceLock,
            atomic::{AtomicBool, Ordering},
        },
    };

    use alloy_primitives::Address;
    use alloy_transport::TransportErrorKind;
    use async_trait::async_trait;
    use base_proof_contracts::{ContractError, ICertManager, VerifiedCert};
    use base_tx_manager::{SendHandle, TxManagerError, test_utils::MockTxManager};
    use ciborium::value::Value;
    #[cfg(feature = "metrics")]
    use metrics_util::{
        MetricKind,
        debugging::{DebugValue, DebuggingRecorder},
    };

    use super::*;
    use crate::{
        DEFAULT_MAX_CONCURRENCY,
        test_utils::{
            CrlTestResponse, CrlTestServer, EP1, HARDHAT_KEY_0, HARDHAT_KEY_1,
            StaticCertManagerResolver, TEST_REGISTRY_ADDRESS, TestCrlOptions, TestNitroPki,
            healthy_prover_instance, public_key_from_private, signer_from_private_key,
        },
    };

    const TEST_INSTANCE: &str = "i-registrar-test";
    const TEST_CERT_MANAGER_ADDRESS: Address = Address::repeat_byte(0x22);
    const REFRESHED_CERT_MANAGER_ADDRESS: Address = Address::repeat_byte(0x44);
    const TEST_MAX_AGE: Duration = Duration::from_secs(3600);
    const TEST_RETRY_DELAY: Duration = Duration::from_secs(1);
    const SIGNER_A: Address = Address::repeat_byte(0xaa);
    const SIGNER_B: Address = Address::repeat_byte(0xbb);

    #[derive(Clone, Debug)]
    struct MockCertSpec {
        hash: B256,
        parent: B256,
        revocation_id: B256,
        kind: CertKind,
        verified: VerifiedCert,
    }

    #[derive(Clone, Debug)]
    enum MockTxOutcome {
        Success,
        Error(TxManagerError),
        ApplyThenError(TxManagerError),
        ApplyThenRevert,
    }

    #[derive(Debug, Default)]
    struct MockChainState {
        specs: HashMap<Vec<u8>, MockCertSpec>,
        cached: HashMap<B256, (B256, VerifiedCert)>,
        revoked: HashSet<B256>,
        registered: HashSet<Address>,
        sent: Vec<(Option<Address>, Bytes)>,
        outcomes: VecDeque<MockTxOutcome>,
        final_signer: Option<Address>,
        cert_reads: usize,
        transient_is_revoked_failures: usize,
    }

    #[derive(Clone, Debug, Default)]
    struct MockChain(Arc<Mutex<MockChainState>>);

    impl MockChain {
        fn with_plan(plan: &RegistrationPlan) -> Self {
            let chain = Self::default();
            let root = MockCertSpec {
                hash: plan.root_cert_hash,
                parent: B256::ZERO,
                revocation_id: plan.root_cert_hash,
                kind: CertKind::Ca,
                verified: verified_cert(CertKind::Ca),
            };
            let mut state = chain.0.lock().unwrap();
            state.specs.insert(plan.root_cert.clone(), root.clone());
            state.cached.insert(root.hash, (root.parent, root.verified));
            for cert in &plan.certs {
                state.specs.insert(
                    cert.cert.clone(),
                    MockCertSpec {
                        hash: cert.cert_hash,
                        parent: cert.parent_cert_hash,
                        revocation_id: cert.revocation_id,
                        kind: cert.kind,
                        verified: verified_cert(cert.kind),
                    },
                );
            }
            drop(state);
            chain
        }

        fn precache(&self, plan: &RegistrationPlan, prefix_len: usize) {
            let mut state = self.0.lock().unwrap();
            for cert in plan.certs.iter().take(prefix_len) {
                let spec = state.specs.get(&cert.cert).unwrap().clone();
                state.cached.insert(spec.hash, (spec.parent, spec.verified));
            }
        }

        fn set_outcomes(&self, outcomes: impl IntoIterator<Item = MockTxOutcome>) {
            self.0.lock().unwrap().outcomes = outcomes.into_iter().collect();
        }

        fn tx_count_to(&self, address: Address) -> usize {
            self.0.lock().unwrap().sent.iter().filter(|(to, _)| *to == Some(address)).count()
        }

        fn sent(&self) -> Vec<(Option<Address>, Bytes)> {
            self.0.lock().unwrap().sent.clone()
        }

        fn cert_reads(&self) -> usize {
            self.0.lock().unwrap().cert_reads
        }

        fn apply(&self, candidate: &TxCandidate) {
            let mut state = self.0.lock().unwrap();
            let data = candidate.tx_data.as_ref();
            if data.starts_with(&ICertManager::verifyCACertWithHintsCall::SELECTOR) {
                let call = ICertManager::verifyCACertWithHintsCall::abi_decode(data).unwrap();
                let spec = state.specs.get(call.cert.as_ref()).unwrap().clone();
                assert_eq!(spec.kind, CertKind::Ca);
                assert_eq!(spec.parent, call.parentCertHash);
                state.cached.insert(spec.hash, (spec.parent, spec.verified));
            } else if data.starts_with(&ICertManager::verifyClientCertWithHintsCall::SELECTOR) {
                let call = ICertManager::verifyClientCertWithHintsCall::abi_decode(data).unwrap();
                let spec = state.specs.get(call.cert.as_ref()).unwrap().clone();
                assert_eq!(spec.kind, CertKind::Leaf);
                assert_eq!(spec.parent, call.parentCertHash);
                state.cached.insert(spec.hash, (spec.parent, spec.verified));
            } else if data.starts_with(&ICertManager::revokeCertCall::SELECTOR) {
                let call = ICertManager::revokeCertCall::abi_decode(data).unwrap();
                state.revoked.insert(call.certId);
            } else if data.starts_with(&ITEEProverRegistry::registerSignerCall::SELECTOR) {
                if let Some(signer) = state.final_signer {
                    state.registered.insert(signer);
                }
            } else if data.starts_with(&ITEEProverRegistry::deregisterSignerCall::SELECTOR) {
                let call = ITEEProverRegistry::deregisterSignerCall::abi_decode(data).unwrap();
                state.registered.remove(&call.signer);
            }
        }
    }

    #[derive(Clone, Debug)]
    struct MockRegistry {
        chain: MockChain,
        stall_get_registered: Arc<AtomicBool>,
    }

    #[async_trait]
    impl TEEProverRegistryClient for MockRegistry {
        fn address(&self) -> Address {
            TEST_REGISTRY_ADDRESS
        }

        async fn nitro_validator(&self) -> std::result::Result<Address, ContractError> {
            Ok(Address::repeat_byte(0x33))
        }

        async fn is_valid_signer(
            &self,
            signer: Address,
        ) -> std::result::Result<bool, ContractError> {
            self.is_registered_signer(signer).await
        }

        async fn signer_image_hash(
            &self,
            _signer: Address,
        ) -> std::result::Result<B256, ContractError> {
            unreachable!("registrar does not read signer image hashes")
        }

        async fn is_registered_signer(
            &self,
            signer: Address,
        ) -> std::result::Result<bool, ContractError> {
            Ok(self.chain.0.lock().unwrap().registered.contains(&signer))
        }

        async fn get_registered_signers(&self) -> std::result::Result<Vec<Address>, ContractError> {
            if self.stall_get_registered.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            Ok(self.chain.0.lock().unwrap().registered.iter().copied().collect())
        }
    }

    #[derive(Clone, Debug)]
    struct MockCertManager {
        chain: MockChain,
        address: Address,
    }

    /// Returns one scripted binding per resolution, modelling a proxy upgrade between attempts.
    #[derive(Debug)]
    struct MockCertManagerResolver(Mutex<VecDeque<MockCertManager>>);

    #[async_trait]
    impl CertManagerResolver<MockCertManager> for MockCertManagerResolver {
        async fn resolve(
            &self,
            _registry: &dyn TEEProverRegistryClient,
        ) -> Result<MockCertManager> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .pop_front()
                .expect("unscripted certificate-manager resolution"))
        }
    }

    impl MockCertManager {
        fn warm(
            &self,
            cert: &Bytes,
            parent_cert_hash: B256,
            kind: CertKind,
        ) -> std::result::Result<(B256, VerifiedCert), ContractError> {
            let mut state = self.chain.0.lock().unwrap();
            state.cert_reads += 1;
            let spec = state
                .specs
                .get(cert.as_ref())
                .ok_or_else(|| ContractError::validation("unknown certificate"))?
                .clone();
            let (cached_parent, verified) = state
                .cached
                .get(&spec.hash)
                .cloned()
                .ok_or_else(|| ContractError::validation("inverse hint underflow"))?;
            if cached_parent != parent_cert_hash {
                return Err(ContractError::validation("parent cert mismatch"));
            }
            if spec.kind != kind || verified.ca != (kind == CertKind::Ca) {
                return Err(ContractError::validation("cert is not a CA"));
            }
            if state.revoked.contains(&spec.revocation_id) {
                return Err(ContractError::validation("cert revoked"));
            }
            Ok((spec.hash, verified))
        }
    }

    #[async_trait]
    impl CertManagerClient for MockCertManager {
        fn address(&self) -> Address {
            self.address
        }

        async fn verify_ca_cert_with_hints(
            &self,
            cert: Bytes,
            parent_cert_hash: B256,
            _signature_hints: Bytes,
        ) -> std::result::Result<B256, ContractError> {
            Ok(self.warm(&cert, parent_cert_hash, CertKind::Ca)?.0)
        }

        async fn verify_client_cert_with_hints(
            &self,
            cert: Bytes,
            parent_cert_hash: B256,
            _signature_hints: Bytes,
        ) -> std::result::Result<VerifiedCert, ContractError> {
            Ok(self.warm(&cert, parent_cert_hash, CertKind::Leaf)?.1)
        }

        async fn load_verified(
            &self,
            cert_hash: B256,
        ) -> std::result::Result<VerifiedCert, ContractError> {
            let mut state = self.chain.0.lock().unwrap();
            state.cert_reads += 1;
            Ok(state
                .cached
                .get(&cert_hash)
                .map(|(_, cert)| cert.clone())
                .unwrap_or_else(empty_verified_cert))
        }

        async fn is_revoked(&self, cert_id: B256) -> std::result::Result<bool, ContractError> {
            let mut state = self.chain.0.lock().unwrap();
            state.cert_reads += 1;
            if state.transient_is_revoked_failures > 0 {
                state.transient_is_revoked_failures -= 1;
                return Err(ContractError::provider(
                    "isRevoked failed",
                    TransportErrorKind::http_error(502, "Bad Gateway".into()),
                ));
            }
            Ok(state.revoked.contains(&cert_id))
        }
    }

    #[derive(Clone, Debug)]
    struct ChainTxManager {
        chain: MockChain,
    }

    impl TxManager for ChainTxManager {
        async fn send(&self, candidate: TxCandidate) -> base_tx_manager::SendResponse {
            let outcome = {
                let mut state = self.chain.0.lock().unwrap();
                state.sent.push((candidate.to, candidate.tx_data.clone()));
                state.outcomes.pop_front().unwrap_or(MockTxOutcome::Success)
            };
            match outcome {
                MockTxOutcome::Success => {
                    self.chain.apply(&candidate);
                    Ok(MockTxManager::receipt_with_status(true, B256::ZERO))
                }
                MockTxOutcome::Error(error) => Err(error),
                MockTxOutcome::ApplyThenError(error) => {
                    self.chain.apply(&candidate);
                    Err(error)
                }
                MockTxOutcome::ApplyThenRevert => {
                    self.chain.apply(&candidate);
                    Ok(MockTxManager::receipt_with_status(false, B256::ZERO))
                }
            }
        }

        async fn send_async(&self, _candidate: TxCandidate) -> SendHandle {
            unreachable!("registrar tests use synchronous transaction submission")
        }

        fn sender_address(&self) -> Address {
            Address::ZERO
        }
    }

    type TestManager = SignerManager<MockRegistry, MockCertManager, ChainTxManager>;

    fn verified_cert(kind: CertKind) -> VerifiedCert {
        VerifiedCert {
            ca: kind == CertKind::Ca,
            not_after: SignerManager::<(), (), ()>::now().0 + 10_000,
            max_path_len: if kind == CertKind::Ca { 3 } else { 0 },
            subject_hash: B256::repeat_byte(0x44),
            public_key: Bytes::from(vec![0x55; 96]),
        }
    }

    fn empty_verified_cert() -> VerifiedCert {
        VerifiedCert {
            ca: false,
            not_after: 0,
            max_path_len: 0,
            subject_hash: B256::ZERO,
            public_key: Bytes::new(),
        }
    }

    fn root_cert() -> Vec<u8> {
        static ROOT: OnceLock<Vec<u8>> = OnceLock::new();
        ROOT.get_or_init(|| {
            let attestation =
                hex::decode(include_str!("testdata/nitro_attestation.hex").trim()).unwrap();
            AttestationPlanner::prepare_registration_plan(&attestation).unwrap().root_cert
        })
        .clone()
    }

    fn synthetic_plan(signer: Address) -> RegistrationPlan {
        let (_, now_ms) = SignerManager::<(), (), ()>::now();
        let mut parent = PINNED_ROOT_CERT_HASH;
        let mut certs = Vec::new();
        for index in 1..=4u8 {
            let hash = B256::repeat_byte(index);
            certs.push(CertPlan {
                kind: if index == 4 { CertKind::Leaf } else { CertKind::Ca },
                label: format!("certificate {index}"),
                cert: vec![index],
                cert_hash: hash,
                parent_cert_hash: parent,
                revocation_id: B256::repeat_byte(index + 0x10),
            });
            parent = hash;
        }
        RegistrationPlan {
            signer,
            pcr0: vec![0x42; 48],
            timestamp: now_ms.saturating_sub(1_000),
            nonce: Some(TestManager::attestation_nonce_for(TEST_REGISTRY_ADDRESS, signer).to_vec()),
            root_cert_hash: PINNED_ROOT_CERT_HASH,
            root_cert: root_cert(),
            leaf_cert_hash: parent,
            attestation_tbs: vec![signer.as_slice()[19]],
            signature: vec![0x66; 96],
            certs,
        }
    }

    fn synthetic_hints() -> RegistrationHints {
        RegistrationHints {
            cert_signature_hints: (1..=4).map(|index| vec![index; 48]).collect(),
            attestation_hints: vec![0x77; 48],
        }
    }

    fn manager_with_plan(plan: &RegistrationPlan) -> (Arc<TestManager>, MockChain) {
        manager_with_config(plan, DEFAULT_MAX_TX_RETRIES, TEST_RETRY_DELAY, TEST_MAX_AGE)
    }

    fn manager_with_config(
        plan: &RegistrationPlan,
        max_tx_retries: u32,
        tx_retry_delay: Duration,
        max_attestation_age: Duration,
    ) -> (Arc<TestManager>, MockChain) {
        let chain = MockChain::with_plan(plan);
        let resolver = StaticCertManagerResolver(MockCertManager {
            chain: chain.clone(),
            address: TEST_CERT_MANAGER_ADDRESS,
        });
        let manager = manager_with_resolver(
            &chain,
            resolver,
            max_tx_retries,
            tx_retry_delay,
            max_attestation_age,
        );
        (Arc::new(manager), chain)
    }

    fn manager_with_resolver(
        chain: &MockChain,
        resolver: impl CertManagerResolver<MockCertManager> + 'static,
        max_tx_retries: u32,
        tx_retry_delay: Duration,
        max_attestation_age: Duration,
    ) -> TestManager {
        SignerManager::new(
            MockRegistry {
                chain: chain.clone(),
                stall_get_registered: Arc::new(AtomicBool::new(false)),
            },
            resolver,
            ChainTxManager { chain: chain.clone() },
            SignerManagerConfig {
                max_concurrency: DEFAULT_MAX_CONCURRENCY,
                max_tx_retries,
                tx_retry_delay,
                max_attestation_age,
                crl_checks_enabled: false,
            },
        )
        .unwrap()
    }

    /// The binding the manager's resolver returns for the next attempt.
    async fn resolved_binding(manager: &TestManager) -> MockCertManager {
        manager.cert_manager_resolver.resolve(&manager.registry).await.unwrap()
    }

    #[tokio::test]
    async fn each_registration_attempt_uses_the_binding_resolved_for_it() {
        let plan = synthetic_plan(SIGNER_A);
        let registry = MockChain::with_plan(&plan);
        let first = MockChain::with_plan(&plan);
        let second = MockChain::with_plan(&plan);
        let manager = manager_with_resolver(
            &registry,
            MockCertManagerResolver(Mutex::new(VecDeque::from([
                MockCertManager { chain: first.clone(), address: Address::repeat_byte(0x66) },
                MockCertManager { chain: second.clone(), address: Address::repeat_byte(0x77) },
            ]))),
            DEFAULT_MAX_TX_RETRIES,
            TEST_RETRY_DELAY,
            TEST_MAX_AGE,
        );

        // The synthetic certificate chain is not signed, so each attempt fails authentication
        // after its revocation and root-cache reads and before any write.
        let cancel = CancellationToken::new();
        let attempt = || {
            manager.register_plan(
                TEST_INSTANCE,
                plan.signer,
                plan.clone(),
                Some(synthetic_hints()),
                &cancel,
            )
        };
        assert!(attempt().await.is_err());
        let first_reads = first.cert_reads();
        assert!(first_reads > 0);
        assert_eq!(second.cert_reads(), 0);

        assert!(attempt().await.is_err());
        assert_eq!(first.cert_reads(), first_reads, "second attempt reused the first binding");
        assert!(second.cert_reads() > 0);
    }

    /// A binding at a different address over the same chain state, as returned after an upgrade.
    async fn refreshed_binding(manager: &TestManager) -> MockCertManager {
        MockCertManager {
            address: REFRESHED_CERT_MANAGER_ADDRESS,
            ..resolved_binding(manager).await
        }
    }

    async fn cache_and_register(manager: &TestManager, plan: RegistrationPlan) -> Result<()> {
        let cancel = CancellationToken::new();
        let hints = synthetic_hints();
        let cert_manager = refreshed_binding(manager).await;
        for (cert, hint) in plan.certs.iter().zip(&hints.cert_signature_hints) {
            if !manager
                .ensure_cert_cached(&cert_manager, cert, hint, plan.signer, plan.timestamp, &cancel)
                .await?
            {
                return Ok(());
            }
        }
        manager.submit_registration(TEST_INSTANCE, plan.signer, &plan, &hints, &cancel).await
    }

    #[tokio::test(start_paused = true)]
    async fn revoked_deregistration_retries_and_observes_ambiguous_success() {
        for (outcome, expected_sends) in [
            (MockTxOutcome::Error(TxManagerError::Rpc("temporary".into())), 2),
            (MockTxOutcome::ApplyThenError(TxManagerError::Rpc("receipt timeout".into())), 1),
            (MockTxOutcome::ApplyThenRevert, 1),
        ] {
            let plan = signed_fixture_plan();
            let (manager, chain) = manager_with_plan(&plan);
            {
                let mut state = chain.0.lock().unwrap();
                state.registered.insert(plan.signer);
                state.revoked.insert(plan.certs[0].revocation_id);
            }
            chain.set_outcomes([outcome]);
            let result = manager
                .check_revocations(
                    &resolved_binding(&manager).await,
                    &plan,
                    &CancellationToken::new(),
                )
                .await;
            assert!(matches!(result, Err(RegistrarError::RevokedCertificate { .. })));
            assert!(!chain.0.lock().unwrap().registered.contains(&plan.signer));
            assert_eq!(chain.tx_count_to(TEST_REGISTRY_ADDRESS), expected_sends);
        }
    }

    #[tokio::test]
    async fn clean_crls_allow_authenticated_chain_for_new_and_registered_signers() {
        let (server, pki) = clean_crl_server_and_pki(TestManager::now().0 as i64);
        let (_, plan) = signed_pki_attestation(&pki, &HARDHAT_KEY_1, TestManager::now().1 - 1_000);
        let (manager, chain) = manager_with_pki_crl(&pki, &plan, &server, TEST_MAX_AGE);
        AttestationPlanner::authenticate_registration_plan_for_root(&plan, pki.root_cert_hash)
            .unwrap();
        assert!(
            manager
                .check_crls(
                    &resolved_binding(&manager).await,
                    &plan,
                    &server.crl_client(),
                    &CancellationToken::new(),
                )
                .await
                .unwrap()
        );
        chain.0.lock().unwrap().registered.insert(plan.signer);
        assert!(
            manager
                .check_crls(
                    &resolved_binding(&manager).await,
                    &plan,
                    &server.crl_client(),
                    &CancellationToken::new(),
                )
                .await
                .unwrap()
        );
        assert!(chain.sent().is_empty());
        assert_eq!(
            server.request_count(),
            1,
            "Root CA CRL (INTER1) should be fetched once and served from in-memory cache on the second check; INTER2 must be skipped"
        );
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn crl_metrics_distinguish_clean_indeterminate_and_revoked_checks() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            let runtime =
                tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async {
                let now_secs = TestManager::now().0 as i64;
                for case in 0..3 {
                    let server = CrlTestServer::new(vec![Vec::new()]);
                    let pki = TestNitroPki::new(
                        Some(&server.url(0)),
                        Some(crate::test_utils::INTER2_EXPECTED_CRL_URL),
                    );
                    let clean_opts = TestCrlOptions::valid_at(now_secs);
                    let mut revoked_regional = TestCrlOptions::valid_at(now_secs);
                    revoked_regional.revoked_serials.push(pki.regional_serial.clone());

                    let regional_clean = CrlTestServer::ok(&pki.sign_regional_crl(&clean_opts));
                    let regional_revoked =
                        CrlTestServer::ok(&pki.sign_regional_crl(&revoked_regional));
                    let invalid = CrlTestServer::ok(b"invalid DER");

                    let response = match case {
                        0 => regional_clean,
                        1 => invalid,
                        _ => regional_revoked,
                    };
                    server.set_response(0, CrlTestResponse::Raw(response));

                    let (_, plan) =
                        signed_pki_attestation(&pki, &HARDHAT_KEY_1, TestManager::now().1 - 1_000);
                    let (manager, chain) = manager_with_pki_crl(&pki, &plan, &server, TEST_MAX_AGE);
                    chain.0.lock().unwrap().registered.insert(plan.signer);
                    let _ = manager
                        .check_crls(
                            &resolved_binding(&manager).await,
                            &plan,
                            &server.crl_client(),
                            &CancellationToken::new(),
                        )
                        .await;
                }
            });
        });
        let snapshot = snapshotter.snapshot().into_vec();
        for (outcome, expected) in [
            (RegistrarMetrics::CRL_OUTCOME_CLEAN, 1),
            (RegistrarMetrics::CRL_OUTCOME_INDETERMINATE, 1),
            (RegistrarMetrics::CRL_OUTCOME_REVOKED, 1),
        ] {
            let count: u64 = snapshot
                .iter()
                .filter(|(key, _, _, _)| {
                    key.key().name() == "base_registrar.crl_check_outcomes_total"
                        && key
                            .key()
                            .labels()
                            .any(|label| label.key() == "outcome" && label.value() == outcome)
                })
                .map(|(_, _, _, value)| match value {
                    DebugValue::Counter(count) => *count,
                    other => panic!("expected counter, got {other:?}"),
                })
                .sum();
            assert_eq!(count, expected, "CRL outcome {outcome}");
        }
        let parse_errors: u64 = snapshot
            .iter()
            .filter(|(key, _, _, _)| {
                key.key().name() == "base_registrar.crl_errors_total"
                    && key
                        .key()
                        .labels()
                        .any(|label| label.key() == "reason" && label.value() == "parse")
            })
            .map(|(_, _, _, value)| match value {
                DebugValue::Counter(count) => *count,
                other => panic!("expected counter, got {other:?}"),
            })
            .sum();
        assert_eq!(parse_errors, 1, "indeterminate case must record per-reason crl_errors_total");
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn crl_rollback_records_metric_once_and_keeps_registered_signer() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let now_secs = TestManager::now().0 as i64;
        let server = CrlTestServer::new(vec![Vec::new()]);
        let pki = TestNitroPki::new(
            Some(&server.url(0)),
            Some(crate::test_utils::INTER2_EXPECTED_CRL_URL),
        );
        let (_, plan) = signed_pki_attestation(&pki, &HARDHAT_KEY_1, TestManager::now().1 - 1_000);
        let (manager, chain) = manager_with_pki_crl(&pki, &plan, &server, TEST_MAX_AGE);
        chain.0.lock().unwrap().registered.insert(plan.signer);
        let client = server.crl_client();
        let cert_infos = crl::CertCrlInfo::from_cert_plans(&plan.root_cert, &plan.certs).unwrap();

        let mut v10 = TestCrlOptions::valid_at(now_secs - 600);
        v10.next_update = Some(now_secs + 3_600);
        v10.extensions_der.push(TestNitroPki::crl_number_extension_der(10));
        server
            .set_response(0, CrlTestResponse::Raw(CrlTestServer::ok(&pki.sign_regional_crl(&v10))));
        // Seed the cache past CRL_CACHE_TTL so check_crls forces a refresh at wall-clock time.
        let seeded = runtime.block_on(client.check_chain_at(&cert_infos, now_secs - 600));
        assert!(seeded.is_clean(), "{seeded:?}");

        let mut v9 = TestCrlOptions::valid_at(now_secs - 600);
        v9.next_update = Some(now_secs + 3_600);
        v9.extensions_der.push(TestNitroPki::crl_number_extension_der(9));
        server
            .set_response(0, CrlTestResponse::Raw(CrlTestServer::ok(&pki.sign_regional_crl(&v9))));

        metrics::with_local_recorder(&recorder, || {
            runtime.block_on(async {
                let err = manager
                    .check_crls(
                        &resolved_binding(&manager).await,
                        &plan,
                        &client,
                        &CancellationToken::new(),
                    )
                    .await
                    .unwrap_err();
                assert!(
                    matches!(err, RegistrarError::Crl(ref crl_err) if crl_err.kind() == crl::CrlErrorKind::Rollback),
                    "expected CRL rollback error, got: {err:?}"
                );
            });
        });

        assert!(
            chain.sent().is_empty(),
            "CRL rollback must not deregister an already-registered signer or submit revocations"
        );

        let snapshot = snapshotter.snapshot().into_vec();
        let count_metric = |name: &str, label_filter: Option<(&str, &str)>| -> u64 {
            snapshot
                .iter()
                .filter(|(key, _, _, _)| {
                    key.key().name() == name
                        && label_filter.is_none_or(|(k, v)| {
                            key.key().labels().any(|label| label.key() == k && label.value() == v)
                        })
                })
                .map(|(_, _, _, value)| match value {
                    DebugValue::Counter(count) => *count,
                    other => panic!("expected counter, got {other:?}"),
                })
                .sum()
        };
        assert_eq!(count_metric("base_registrar.crl_checks_total", None), 1);
        assert_eq!(
            count_metric(
                "base_registrar.crl_check_outcomes_total",
                Some(("outcome", RegistrarMetrics::CRL_OUTCOME_INDETERMINATE)),
            ),
            1
        );
        assert_eq!(
            count_metric("base_registrar.crl_errors_total", Some(("reason", "rollback"))),
            1
        );
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn cancelled_crl_check_does_not_inflate_crl_checks_total() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            let runtime =
                tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async {
                let (server, pki) = clean_crl_server_and_pki(TestManager::now().0 as i64);
                let entered = Arc::new(tokio::sync::Notify::new());
                let (release_tx, release_rx) = mpsc::channel::<()>();
                let release_rx = Arc::new(Mutex::new(release_rx));
                let req_entered = Arc::clone(&entered);
                let req_release = Arc::clone(&release_rx);
                let clean_opts = TestCrlOptions::valid_at(TestManager::now().0 as i64);
                server.set_response(
                    0,
                    CrlTestResponse::OnRequest {
                        callback: Arc::new(move || {
                            req_entered.notify_one();
                            let _ = req_release.lock().unwrap().recv();
                        }),
                        response: Box::new(CrlTestResponse::Raw(CrlTestServer::ok(
                            &pki.sign_regional_crl(&clean_opts),
                        ))),
                    },
                );
                let (_, plan) =
                    signed_pki_attestation(&pki, &HARDHAT_KEY_1, TestManager::now().1 - 1_000);
                let (manager, _) = manager_with_pki_crl(&pki, &plan, &server, TEST_MAX_AGE);

                let cancel = CancellationToken::new();
                let task_cancel = cancel.clone();
                let manager_task = Arc::clone(&manager);
                let client = server.crl_client();
                let check = tokio::spawn(async move {
                    let cert_manager = resolved_binding(&manager_task).await;
                    manager_task.check_crls(&cert_manager, &plan, &client, &task_cancel).await
                });

                tokio::time::timeout(Duration::from_secs(5), entered.notified())
                    .await
                    .expect("CRL check should finish auth, acquire crl_semaphore, and start fetch");
                cancel.cancel();
                let res = tokio::time::timeout(Duration::from_secs(5), check)
                    .await
                    .expect("cancelled CRL check should return promptly")
                    .unwrap()
                    .unwrap();
                assert!(!res, "cancelled CRL check should return Ok(false)");
                drop(release_tx);
            });
        });
        let snapshot = snapshotter.snapshot().into_vec();
        let total: u64 = snapshot
            .iter()
            .filter(|(key, _, _, _)| key.key().name() == "base_registrar.crl_checks_total")
            .map(|(_, _, _, value)| match value {
                DebugValue::Counter(count) => *count,
                other => panic!("expected counter, got {other:?}"),
            })
            .sum();
        assert_eq!(total, 0, "cancelled CRL check must not increment crl_checks_total");
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_during_revoked_deregistration_backoff_stops_retry() {
        let plan = synthetic_plan(SIGNER_A);
        let (manager, chain) = manager_with_plan(&plan);
        chain.0.lock().unwrap().registered.insert(plan.signer);
        chain.set_outcomes([MockTxOutcome::Error(TxManagerError::Rpc("temporary".into()))]);
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let task =
            tokio::spawn(
                async move { manager.submit_deregistration(SIGNER_A, &task_cancel).await },
            );
        while chain.sent().is_empty() {
            tokio::task::yield_now().await;
        }
        cancel.cancel();
        task.await.unwrap().unwrap();
        assert!(chain.0.lock().unwrap().registered.contains(&SIGNER_A));
        assert_eq!(chain.tx_count_to(TEST_REGISTRY_ADDRESS), 1);
    }

    fn signed_fixture_plan() -> RegistrationPlan {
        let raw = hex::decode(include_str!("testdata/nitro_attestation.hex").trim()).unwrap();
        AttestationPlanner::prepare_registration_plan(&raw).unwrap()
    }

    fn forged_attestation() -> (Vec<u8>, RegistrationPlan) {
        let raw = hex::decode(include_str!("testdata/nitro_attestation.hex").trim()).unwrap();
        let signer = signer_from_private_key(&HARDHAT_KEY_1);
        let cose = crate::NitroCose::parse_sign1(&raw).unwrap();
        let mut payload: Value = ciborium::de::from_reader(cose.payload.as_slice()).unwrap();
        for (key, value) in payload.as_map_mut().unwrap() {
            match key.as_text().unwrap() {
                "nonce" => {
                    *value = Value::Bytes(
                        TestManager::attestation_nonce_for(TEST_REGISTRY_ADDRESS, signer).to_vec(),
                    )
                }
                "timestamp" => *value = Value::Integer((TestManager::now().1 - 1_000).into()),
                "public_key" => *value = Value::Bytes(public_key_from_private(&HARDHAT_KEY_1)),
                _ => {}
            }
        }
        let mut encoded_payload = Vec::new();
        ciborium::ser::into_writer(&payload, &mut encoded_payload).unwrap();
        let envelope = Value::Array(vec![
            Value::Bytes(vec![0xa1, 0x01, 0x38, 0x22]),
            Value::Map(vec![]),
            Value::Bytes(encoded_payload),
            Value::Bytes(cose.signature),
        ]);
        let mut attestation = Vec::new();
        ciborium::ser::into_writer(&envelope, &mut attestation).unwrap();
        let plan = AttestationPlanner::prepare_registration_plan(&attestation).unwrap();
        (attestation, plan)
    }

    fn manager_with_crl(
        plan: &RegistrationPlan,
        server: &CrlTestServer,
    ) -> (Arc<TestManager>, MockChain) {
        let max_age = Duration::from_secs(TestManager::now().0 - plan.timestamp / 1000 + 3600);
        let (mut manager, chain) =
            manager_with_config(plan, DEFAULT_MAX_TX_RETRIES, TEST_RETRY_DELAY, max_age);
        Arc::get_mut(&mut manager).unwrap().crl_client = Some(server.crl_client());
        (manager, chain)
    }

    fn signed_pki_attestation(
        pki: &TestNitroPki,
        signer_key: &[u8; 32],
        timestamp_ms: u64,
    ) -> (Vec<u8>, RegistrationPlan) {
        let signer = signer_from_private_key(signer_key);
        let nonce = TestManager::attestation_nonce_for(TEST_REGISTRY_ADDRESS, signer);
        pki.signed_attestation(signer_key, Some(&nonce), timestamp_ms)
    }

    fn manager_with_pki_crl(
        pki: &TestNitroPki,
        plan: &RegistrationPlan,
        server: &CrlTestServer,
        max_attestation_age: Duration,
    ) -> (Arc<TestManager>, MockChain) {
        let (mut manager, chain) = manager_with_config(
            plan,
            DEFAULT_MAX_TX_RETRIES,
            TEST_RETRY_DELAY,
            max_attestation_age,
        );
        let inner = Arc::get_mut(&mut manager).unwrap();
        inner.trusted_root_cert_hash = pki.root_cert_hash;
        inner.crl_client = Some(server.crl_client());
        (manager, chain)
    }

    fn clean_crl_server_and_pki(now_secs: i64) -> (CrlTestServer, TestNitroPki) {
        let server = CrlTestServer::new(vec![Vec::new()]);
        let pki = TestNitroPki::new(
            Some(&server.url(0)),
            Some(crate::test_utils::INTER2_EXPECTED_CRL_URL),
        );
        let opts = TestCrlOptions::valid_at(now_secs);
        server.set_response(
            0,
            CrlTestResponse::Raw(CrlTestServer::ok(&pki.sign_regional_crl(&opts))),
        );
        (server, pki)
    }

    fn regional_revoked_crl_server_and_pki(now_secs: i64) -> (CrlTestServer, TestNitroPki) {
        let (server, pki) = clean_crl_server_and_pki(now_secs);
        let mut revoked_regional = TestCrlOptions::valid_at(now_secs);
        revoked_regional.revoked_serials.push(pki.regional_serial.clone());
        server.set_response(
            0,
            CrlTestResponse::Raw(CrlTestServer::ok(&pki.sign_regional_crl(&revoked_regional))),
        );
        (server, pki)
    }

    #[tokio::test]
    async fn forged_public_attestation_cannot_deregister_another_signer() {
        for onchain_revoked in [true, false] {
            let server = CrlTestServer::new(vec![CrlTestServer::ok(b"unused"); 2]);
            let (attestation, plan) = forged_attestation();
            let (manager, chain) = manager_with_crl(&plan, &server);
            {
                let mut state = chain.0.lock().unwrap();
                state.registered.insert(plan.signer);
                if onchain_revoked {
                    state.revoked.insert(plan.certs[0].revocation_id);
                }
            }

            let result = manager
                .register_signer(
                    TEST_INSTANCE,
                    plan.signer,
                    &attestation,
                    &CancellationToken::new(),
                )
                .await;

            assert!(
                chain.sent().is_empty(),
                "forged payload submitted a destructive transaction: {result:?}"
            );
            assert!(chain.0.lock().unwrap().registered.contains(&plan.signer));
            assert!(matches!(result, Err(RegistrarError::Planning(_))));
            assert_eq!(
                server.request_count(),
                0,
                "unauthenticated attestation must be rejected before any CRL HTTP fetch"
            );
            let result = manager
                .register_plan(
                    TEST_INSTANCE,
                    plan.signer,
                    plan.clone(),
                    Some(synthetic_hints()),
                    &CancellationToken::new(),
                )
                .await;
            assert!(matches!(result, Err(RegistrarError::Planning(_))));
            assert!(chain.sent().is_empty(), "prepared hints must not bypass authentication");
            assert_eq!(
                server.request_count(),
                0,
                "unauthenticated register_plan must not trigger CRL HTTP fetch"
            );
        }
    }

    #[tokio::test]
    async fn already_registered_signer_skips_auth_and_semaphore_when_crl_disabled() {
        let (attestation, plan) = forged_attestation();
        let (manager, chain) = manager_with_plan(&plan);
        chain.0.lock().unwrap().registered.insert(plan.signer);

        // Exhaust both semaphores so any auth or hint attempt would deadlock.
        let _held_hint_permits =
            manager.hint_semaphore.acquire_many(DEFAULT_MAX_CONCURRENCY as u32).await.unwrap();
        let _held_auth_permits =
            manager.auth_semaphore.acquire_many(DEFAULT_MAX_CONCURRENCY as u32).await.unwrap();

        tokio::time::timeout(
            Duration::from_secs(2),
            manager.register_signer(
                TEST_INSTANCE,
                plan.signer,
                &attestation,
                &CancellationToken::new(),
            ),
        )
        .await
        .expect(
            "already-registered poll with CRLs disabled must not wait on hint or auth semaphores",
        )
        .expect("already-registered poll with CRLs disabled must skip authenticate_plan");

        assert!(chain.sent().is_empty());
    }

    #[tokio::test]
    async fn crl_monitoring_does_not_block_behind_hint_generation() {
        let (server, pki) = clean_crl_server_and_pki(TestManager::now().0 as i64);
        let (attestation, plan) =
            signed_pki_attestation(&pki, &HARDHAT_KEY_1, TestManager::now().1 - 1_000);
        let (manager, chain) = manager_with_pki_crl(&pki, &plan, &server, TEST_MAX_AGE);
        chain.0.lock().unwrap().registered.insert(plan.signer);

        // Saturate hint_semaphore to simulate concurrent P-384 hint generation for new signers.
        let _held_hint_permits =
            manager.hint_semaphore.acquire_many(DEFAULT_MAX_CONCURRENCY as u32).await.unwrap();

        tokio::time::timeout(
            Duration::from_secs(2),
            manager.register_signer(
                TEST_INSTANCE,
                plan.signer,
                &attestation,
                &CancellationToken::new(),
            ),
        )
        .await
        .expect("CRL monitoring must not wait on hint_semaphore")
        .expect("clean CRL check for already-registered signer should succeed");

        assert_eq!(server.request_count(), 1);
        assert!(chain.sent().is_empty());
    }

    #[tokio::test]
    async fn clean_crl_allows_new_signer_registration() {
        let (server, pki) = clean_crl_server_and_pki(TestManager::now().0 as i64);
        let (_, plan) = signed_pki_attestation(&pki, &HARDHAT_KEY_1, TestManager::now().1 - 1_000);
        let (manager, chain) = manager_with_pki_crl(&pki, &plan, &server, TEST_MAX_AGE);
        chain.precache(&plan, plan.certs.len());
        chain.0.lock().unwrap().final_signer = Some(plan.signer);

        manager
            .register_plan(
                TEST_INSTANCE,
                plan.signer,
                plan.clone(),
                Some(synthetic_hints()),
                &CancellationToken::new(),
            )
            .await
            .expect("clean CRL should allow unregistered signer to complete registration");

        assert_eq!(server.request_count(), 1);
        assert_eq!(chain.tx_count_to(TEST_REGISTRY_ADDRESS), 1);
        assert!(chain.0.lock().unwrap().registered.contains(&plan.signer));
    }

    #[tokio::test]
    async fn tampered_plan_with_prepared_hints_cannot_submit_transactions() {
        for revoked in [true, false] {
            let mut plan = signed_fixture_plan();
            plan.signer = signer_from_private_key(&HARDHAT_KEY_1);
            plan.nonce = Some(
                TestManager::attestation_nonce_for(TEST_REGISTRY_ADDRESS, plan.signer).to_vec(),
            );
            plan.timestamp = TestManager::now().1 - 1000;
            let (manager, chain) = manager_with_plan(&plan);
            if revoked {
                let mut state = chain.0.lock().unwrap();
                state.registered.insert(plan.signer);
                state.revoked.insert(plan.certs[0].revocation_id);
            }
            let result = manager
                .register_plan(
                    TEST_INSTANCE,
                    plan.signer,
                    plan,
                    Some(synthetic_hints()),
                    &CancellationToken::new(),
                )
                .await;
            assert!(matches!(result, Err(RegistrarError::Planning(_))));
            assert!(chain.sent().is_empty());
        }
    }

    #[tokio::test]
    async fn crl_failures_block_registration_without_register_transaction() {
        let now_secs = TestManager::now().0 as i64;
        type FailureResponseFactory = Box<dyn Fn(&TestNitroPki) -> CrlTestResponse>;
        let cases: Vec<(&str, &str, FailureResponseFactory)> = vec![
            ("network", "error sending request", Box::new(|_| CrlTestResponse::Raw(Vec::new()))),
            (
                "HTTP",
                "HTTP 503",
                Box::new(|_| {
                    CrlTestResponse::Raw(
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n".to_vec(),
                    )
                }),
            ),
            (
                "body-read",
                "failed to read body",
                Box::new(|_| {
                    CrlTestResponse::Raw(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nshort".to_vec(),
                    )
                }),
            ),
            (
                "size",
                "response too large",
                Box::new(|_| {
                    CrlTestResponse::Raw(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 10485761\r\n\r\n".to_vec(),
                    )
                }),
            ),
            (
                "DER",
                "CRL parse error",
                Box::new(|_| CrlTestResponse::Raw(CrlTestServer::ok(b"invalid DER"))),
            ),
            (
                "unadvertised chunked size",
                "response too large",
                Box::new(|_| CrlTestResponse::ChunkedStream {
                    chunk: vec![0xab; 64 * 1024],
                    count: 512,
                }),
            ),
            (
                "forged signature",
                "signature verification failed",
                Box::new(move |pki| {
                    let opts = TestCrlOptions::valid_at(now_secs);
                    let crl = TestNitroPki::sign_crl(&pki.zonal_key, &pki.root_cert, &opts);
                    CrlTestResponse::Raw(CrlTestServer::ok(&crl))
                }),
            ),
            (
                "expired CRL",
                "CRL expired",
                Box::new(move |pki| {
                    let mut opts = TestCrlOptions::valid_at(now_secs);
                    opts.this_update = now_secs - 7200;
                    opts.next_update = Some(now_secs - 60);
                    CrlTestResponse::Raw(CrlTestServer::ok(&pki.sign_regional_crl(&opts)))
                }),
            ),
            (
                "missing nextUpdate",
                "missing nextUpdate",
                Box::new(move |pki| {
                    let mut opts = TestCrlOptions::valid_at(now_secs);
                    opts.next_update = None;
                    CrlTestResponse::Raw(CrlTestServer::ok(&pki.sign_regional_crl(&opts)))
                }),
            ),
        ];
        for (kind, expected_error, make_response) in cases {
            let server = CrlTestServer::new(vec![Vec::new()]);
            let pki = TestNitroPki::new(
                Some(&server.url(0)),
                Some(crate::test_utils::INTER2_EXPECTED_CRL_URL),
            );
            server.set_response(0, make_response(&pki));
            let (attestation, plan) =
                signed_pki_attestation(&pki, &HARDHAT_KEY_1, TestManager::now().1 - 1_000);
            let (manager, chain) = manager_with_pki_crl(&pki, &plan, &server, TEST_MAX_AGE);
            chain.precache(&plan, plan.certs.len());
            let result = manager
                .register_plan(
                    TEST_INSTANCE,
                    plan.signer,
                    plan.clone(),
                    Some(synthetic_hints()),
                    &CancellationToken::new(),
                )
                .await;
            assert!(
                matches!(&result, Err(RegistrarError::Crl(error)) if error.to_string().contains(expected_error)),
                "{kind}: expected {expected_error}, got {result:?}"
            );
            assert!(
                chain.sent().is_empty(),
                "{kind}: indeterminate CRL must not submit registerSigner"
            );
            let result = manager
                .register_signer(
                    TEST_INSTANCE,
                    plan.signer,
                    &attestation,
                    &CancellationToken::new(),
                )
                .await;
            assert!(
                matches!(result, Err(RegistrarError::Crl(_))),
                "{kind}: public admission must reject indeterminate CRL, got {result:?}"
            );
            chain.0.lock().unwrap().registered.insert(plan.signer);
            let result = manager
                .register_signer(
                    TEST_INSTANCE,
                    plan.signer,
                    &attestation,
                    &CancellationToken::new(),
                )
                .await;
            assert!(
                matches!(result, Err(RegistrarError::Crl(_))),
                "{kind}: already-registered CRL must remain indeterminate"
            );
            assert!(
                chain.0.lock().unwrap().registered.contains(&plan.signer),
                "indeterminate status is not evidence for deregistration"
            );
            assert!(
                chain.sent().is_empty(),
                "{kind}: public admission must not submit any transaction"
            );
        }
    }

    #[tokio::test]
    async fn crl_revocation_blocks_new_registration_and_retries_deregistration_next_cycle() {
        let (server, pki) = regional_revoked_crl_server_and_pki(TestManager::now().0 as i64);
        let (_, plan) = signed_pki_attestation(&pki, &HARDHAT_KEY_1, TestManager::now().1 - 1_000);
        let (manager, chain) = manager_with_pki_crl(&pki, &plan, &server, TEST_MAX_AGE);
        let result = manager
            .check_crls(
                &refreshed_binding(&manager).await,
                &plan,
                &server.crl_client(),
                &CancellationToken::new(),
            )
            .await;
        assert!(
            matches!(result, Err(RegistrarError::RevokedCertificate { .. })),
            "expected confirmed revocation, got {result:?}"
        );
        assert_eq!(chain.tx_count_to(REFRESHED_CERT_MANAGER_ADDRESS), 1);
        assert_eq!(chain.tx_count_to(TEST_CERT_MANAGER_ADDRESS), 0);
        assert_eq!(
            chain.tx_count_to(TEST_REGISTRY_ADDRESS),
            0,
            "confirmed revocation must not register a new signer"
        );
        assert!(chain.0.lock().unwrap().revoked.contains(&plan.certs[0].revocation_id));
        chain.0.lock().unwrap().registered.insert(plan.signer);
        chain.set_outcomes([MockTxOutcome::Error(TxManagerError::ExecutionReverted {
            data: None,
            reason: Some("temporary authorization failure".into()),
        })]);
        for _ in 0..2 {
            let result = manager
                .check_revocations(
                    &resolved_binding(&manager).await,
                    &plan,
                    &CancellationToken::new(),
                )
                .await;
            assert!(matches!(result, Err(RegistrarError::RevokedCertificate { .. })));
        }
        assert!(
            !chain.0.lock().unwrap().registered.contains(&plan.signer),
            "durable sentinel must not short-circuit subsequent deregistration retries"
        );
        assert_eq!(chain.tx_count_to(TEST_REGISTRY_ADDRESS), 2);
    }

    #[tokio::test]
    async fn crl_revocation_deregisters_registered_signer_even_if_persistence_fails() {
        let (server, pki) = regional_revoked_crl_server_and_pki(TestManager::now().0 as i64);
        let (_, plan) = signed_pki_attestation(&pki, &HARDHAT_KEY_1, TestManager::now().1 - 1_000);
        let (manager, chain) = manager_with_pki_crl(&pki, &plan, &server, TEST_MAX_AGE);
        chain.0.lock().unwrap().registered.insert(plan.signer);
        chain.set_outcomes([MockTxOutcome::Error(TxManagerError::ExecutionReverted {
            data: None,
            reason: Some("not authorized".into()),
        })]);
        let result = manager
            .check_crls(
                &resolved_binding(&manager).await,
                &plan,
                &server.crl_client(),
                &CancellationToken::new(),
            )
            .await;
        assert!(
            matches!(result, Err(RegistrarError::RevokedCertificate { .. })),
            "confirmed revocation must still reject when persistence fails: {result:?}"
        );
        assert!(
            !chain.0.lock().unwrap().registered.contains(&plan.signer),
            "persistence failure must not prevent explicit deregisterSigner"
        );
        assert_eq!(chain.tx_count_to(TEST_REGISTRY_ADDRESS), 1);
    }

    #[tokio::test]
    async fn submit_revocation_persists_confirmed_revocation_after_attestation_ages_out() {
        let (now_secs, now_ms) = TestManager::now();
        let (server, pki) = regional_revoked_crl_server_and_pki(now_secs as i64);
        // Timestamp is 120s old, well past the 60s `max_attestation_age`.
        let (_, plan) = signed_pki_attestation(&pki, &HARDHAT_KEY_1, now_ms - 120_000);
        let (manager, chain) = manager_with_pki_crl(&pki, &plan, &server, Duration::from_secs(60));
        chain.0.lock().unwrap().registered.insert(plan.signer);
        chain.set_outcomes([MockTxOutcome::Error(TxManagerError::Rpc("temporary".into()))]);

        let result = manager
            .check_crls(
                &resolved_binding(&manager).await,
                &plan,
                &server.crl_client(),
                &CancellationToken::new(),
            )
            .await;
        assert!(
            matches!(result, Err(RegistrarError::RevokedCertificate { .. })),
            "expected confirmed revocation, got {result:?}"
        );
        assert!(
            chain.0.lock().unwrap().revoked.contains(&plan.certs[0].revocation_id),
            "submit_revocation must persist revokeCert across retries after attestation ages out"
        );
        assert_eq!(chain.tx_count_to(TEST_CERT_MANAGER_ADDRESS), 2);
        assert!(!chain.0.lock().unwrap().registered.contains(&plan.signer));
    }

    #[tokio::test]
    async fn cold_chain_submits_four_cache_transactions_then_registration() {
        let plan = synthetic_plan(SIGNER_A);
        let (manager, chain) = manager_with_plan(&plan);

        cache_and_register(&manager, plan).await.unwrap();

        assert_eq!(chain.tx_count_to(REFRESHED_CERT_MANAGER_ADDRESS), 4);
        assert_eq!(chain.tx_count_to(TEST_CERT_MANAGER_ADDRESS), 0);
        assert_eq!(chain.tx_count_to(TEST_REGISTRY_ADDRESS), 1);
    }

    #[tokio::test]
    async fn every_cache_prefix_submits_only_missing_suffix_and_registration() {
        for prefix in 0..=4 {
            let plan = synthetic_plan(SIGNER_A);
            let (manager, chain) = manager_with_plan(&plan);
            chain.precache(&plan, prefix);

            cache_and_register(&manager, plan).await.unwrap();

            assert_eq!(
                chain.tx_count_to(REFRESHED_CERT_MANAGER_ADDRESS),
                4 - prefix,
                "prefix {prefix}"
            );
            assert_eq!(chain.tx_count_to(TEST_REGISTRY_ADDRESS), 1, "prefix {prefix}");
        }
    }

    #[tokio::test]
    async fn cached_cas_and_new_leaf_submit_two_transactions() {
        let plan = synthetic_plan(SIGNER_A);
        let (manager, chain) = manager_with_plan(&plan);
        chain.precache(&plan, 3);

        cache_and_register(&manager, plan).await.unwrap();

        assert_eq!(chain.sent().len(), 2);
        assert_eq!(chain.tx_count_to(REFRESHED_CERT_MANAGER_ADDRESS), 1);
        assert_eq!(chain.tx_count_to(TEST_REGISTRY_ADDRESS), 1);
    }

    #[tokio::test]
    async fn fully_warm_chain_submits_only_registration() {
        let plan = synthetic_plan(SIGNER_A);
        let (manager, chain) = manager_with_plan(&plan);
        chain.precache(&plan, 4);

        cache_and_register(&manager, plan).await.unwrap();

        assert_eq!(chain.sent().len(), 1);
        assert_eq!(chain.tx_count_to(TEST_REGISTRY_ADDRESS), 1);
    }

    #[tokio::test]
    async fn concurrent_registrations_cache_shared_chain_once() {
        let plan_a = synthetic_plan(SIGNER_A);
        let plan_b = synthetic_plan(SIGNER_B);
        let (manager, chain) = manager_with_plan(&plan_a);
        {
            let mut state = chain.0.lock().unwrap();
            for cert in &plan_b.certs {
                state.specs.entry(cert.cert.clone()).or_insert_with(|| MockCertSpec {
                    hash: cert.cert_hash,
                    parent: cert.parent_cert_hash,
                    revocation_id: cert.revocation_id,
                    kind: cert.kind,
                    verified: verified_cert(cert.kind),
                });
            }
        }
        let first = {
            let manager = Arc::clone(&manager);
            tokio::spawn(async move { cache_and_register(&manager, plan_a).await })
        };
        let second = {
            let manager = Arc::clone(&manager);
            tokio::spawn(async move { cache_and_register(&manager, plan_b).await })
        };

        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();

        assert_eq!(chain.tx_count_to(REFRESHED_CERT_MANAGER_ADDRESS), 4);
        assert_eq!(chain.tx_count_to(TEST_REGISTRY_ADDRESS), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn ambiguous_cache_error_and_reverted_receipt_reread_usable_state() {
        for first_outcome in [
            MockTxOutcome::ApplyThenError(TxManagerError::Rpc("receipt timeout".into())),
            MockTxOutcome::ApplyThenRevert,
        ] {
            let plan = synthetic_plan(SIGNER_A);
            let (manager, chain) = manager_with_plan(&plan);
            chain.set_outcomes([first_outcome]);

            cache_and_register(&manager, plan).await.unwrap();

            assert_eq!(chain.tx_count_to(REFRESHED_CERT_MANAGER_ADDRESS), 4);
            assert_eq!(chain.tx_count_to(TEST_REGISTRY_ADDRESS), 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn ambiguous_final_error_and_reverted_receipt_observe_registration() {
        for final_outcome in [
            MockTxOutcome::ApplyThenError(TxManagerError::Rpc("receipt timeout".into())),
            MockTxOutcome::ApplyThenRevert,
        ] {
            let plan = synthetic_plan(SIGNER_A);
            let (manager, chain) = manager_with_plan(&plan);
            chain.0.lock().unwrap().final_signer = Some(SIGNER_A);
            chain.set_outcomes(
                std::iter::repeat_n(MockTxOutcome::Success, 4).chain([final_outcome]),
            );

            cache_and_register(&manager, plan).await.unwrap();

            assert_eq!(chain.tx_count_to(TEST_REGISTRY_ADDRESS), 1);
        }
    }

    #[tokio::test]
    async fn expired_cached_certificate_is_rejected_without_transaction() {
        let plan = synthetic_plan(SIGNER_A);
        let (manager, chain) = manager_with_plan(&plan);
        chain.precache(&plan, 1);
        chain.0.lock().unwrap().cached.get_mut(&plan.certs[0].cert_hash).unwrap().1.not_after = 1;

        let result = cache_and_register(&manager, plan).await;

        assert!(matches!(result, Err(RegistrarError::ExpiredCertificate { .. })));
        assert!(chain.sent().is_empty());
    }

    #[tokio::test]
    async fn root_and_certificate_revocations_are_rejected_before_cache_transactions() {
        let plan = signed_fixture_plan();
        for cert_id in [PINNED_ROOT_CERT_HASH, plan.certs[1].revocation_id] {
            let (manager, chain) = manager_with_plan(&plan);
            chain.0.lock().unwrap().revoked.insert(cert_id);

            let result = manager
                .check_revocations(
                    &resolved_binding(&manager).await,
                    &plan,
                    &CancellationToken::new(),
                )
                .await;

            assert!(matches!(result, Err(RegistrarError::RevokedCertificate { .. })));
            assert!(chain.sent().is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn transient_is_revoked_failures_retry_inline_and_fail_closed_when_exhausted() {
        let (attestation, plan) = forged_attestation();

        let (manager, chain) = manager_with_plan(&plan);
        {
            let mut state = chain.0.lock().unwrap();
            state.registered.insert(plan.signer);
            state.transient_is_revoked_failures = 1;
        }
        manager
            .register_signer(TEST_INSTANCE, plan.signer, &attestation, &CancellationToken::new())
            .await
            .expect("a single transient isRevoked failure should be retried inline");
        assert!(chain.0.lock().unwrap().registered.contains(&plan.signer));
        assert!(chain.sent().is_empty());

        let (manager, chain) = manager_with_plan(&plan);
        chain.0.lock().unwrap().transient_is_revoked_failures = usize::MAX;
        let result = manager
            .register_signer(TEST_INSTANCE, plan.signer, &attestation, &CancellationToken::new())
            .await;
        assert!(
            matches!(&result, Err(RegistrarError::Contract(error)) if error.is_transient()),
            "unknown revocation status must fail closed, got {result:?}"
        );
        assert!(!chain.0.lock().unwrap().registered.contains(&plan.signer));
        assert!(chain.sent().is_empty(), "exhausted retries must not submit registerSigner");
    }

    #[tokio::test(start_paused = true)]
    async fn validate_cached_cert_retries_transient_is_revoked_failures_inline() {
        let plan = synthetic_plan(SIGNER_A);
        let (manager, chain) = manager_with_plan(&plan);
        let cert_manager = resolved_binding(&manager).await;
        chain.precache(&plan, 1);
        chain.0.lock().unwrap().transient_is_revoked_failures = 1;

        let valid = manager
            .validate_cached_cert(&cert_manager, &plan.certs[0], &CancellationToken::new())
            .await
            .expect("a single transient isRevoked failure in validate_cached_cert should retry");
        assert_eq!(valid, Some(true));

        chain.0.lock().unwrap().transient_is_revoked_failures = usize::MAX;
        let err = manager
            .validate_cached_cert(&cert_manager, &plan.certs[0], &CancellationToken::new())
            .await
            .unwrap_err();
        assert!(
            matches!(&err, RegistrarError::Contract(error) if error.is_transient()),
            "exhausted retries in validate_cached_cert must fail closed, got {err:?}"
        );
    }

    #[tokio::test]
    async fn already_registered_signer_still_checks_revocation_state() {
        let plan = signed_fixture_plan();
        let (manager, chain) = manager_with_plan(&plan);
        {
            let mut state = chain.0.lock().unwrap();
            state.registered.insert(plan.signer);
            state.revoked.insert(plan.certs[0].revocation_id);
        }

        let result = manager
            .check_revocations(&resolved_binding(&manager).await, &plan, &CancellationToken::new())
            .await;

        assert!(matches!(result, Err(RegistrarError::RevokedCertificate { .. })));
        assert!(
            !chain.0.lock().unwrap().registered.contains(&plan.signer),
            "revoked registered signer must be explicitly deregistered"
        );
        assert_eq!(chain.tx_count_to(TEST_REGISTRY_ADDRESS), 1);
    }

    #[tokio::test]
    async fn cached_parent_mismatch_is_rejected_without_recache_transaction() {
        let plan = synthetic_plan(SIGNER_A);
        let (manager, chain) = manager_with_plan(&plan);
        chain.precache(&plan, 1);
        chain.0.lock().unwrap().cached.get_mut(&plan.certs[0].cert_hash).unwrap().0 =
            B256::repeat_byte(0xfe);

        let result = cache_and_register(&manager, plan).await;

        assert!(
            matches!(result, Err(RegistrarError::InvalidAttestationProof(reason)) if reason.contains("parent cert mismatch"))
        );
        assert!(chain.sent().is_empty());
    }

    #[tokio::test]
    async fn real_attestation_signer_and_nonce_rejections_happen_before_contract_reads() {
        let attestation =
            hex::decode(include_str!("testdata/nitro_attestation.hex").trim()).unwrap();
        let parsed = AttestationPlanner::prepare_registration_plan(&attestation).unwrap();
        for signer in [SIGNER_B, parsed.signer] {
            let plan = synthetic_plan(signer);
            let (manager, chain) = manager_with_plan(&plan);

            let result = manager
                .register_signer(TEST_INSTANCE, signer, &attestation, &CancellationToken::new())
                .await;

            assert!(matches!(result, Err(RegistrarError::InvalidAttestationProof(_))));
            assert_eq!(chain.cert_reads(), 0);
            assert!(chain.sent().is_empty());
        }
    }

    #[tokio::test]
    async fn pcr_future_and_stale_plans_are_rejected_before_transactions() {
        let (_, now_ms) = TestManager::now();
        for mutation in 0..3 {
            let mut plan = synthetic_plan(SIGNER_A);
            match mutation {
                0 => plan.pcr0 = vec![0; 47],
                1 => plan.timestamp = now_ms + 10_000,
                _ => {
                    plan.timestamp = now_ms.saturating_sub(TEST_MAX_AGE.as_millis() as u64 + 2_000)
                }
            }
            let (manager, chain) = manager_with_plan(&plan);

            let result = manager
                .register_plan(
                    TEST_INSTANCE,
                    plan.signer,
                    plan,
                    Some(synthetic_hints()),
                    &CancellationToken::new(),
                )
                .await;

            assert!(result.is_err());
            assert!(chain.sent().is_empty());
        }
    }

    #[cfg(feature = "metrics")]
    #[tokio::test]
    async fn initially_stale_registration_counts_as_proof_stale() {
        let mut plan = synthetic_plan(SIGNER_A);
        plan.timestamp = TestManager::now().1 - TEST_MAX_AGE.as_millis() as u64 - 2_000;
        let (manager, chain) = manager_with_plan(&plan);
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let result = manager
            .register_plan(TEST_INSTANCE, plan.signer, plan, None, &CancellationToken::new())
            .await;
        assert!(matches!(result, Err(RegistrarError::StaleAttestationProof { .. })));
        assert!(chain.sent().is_empty());
        assert!(snapshotter.snapshot().into_vec().iter().any(|(key, _, _, value)| {
            key.key().name() == "base_registrar.registration_stage_total"
                && key.key().labels().any(|label| {
                    label.key() == "stage"
                        && label.value() == RegistrarMetrics::REGISTRATION_STAGE_PROOF_STALE
                })
                && matches!(value, DebugValue::Counter(1))
        }));
    }

    #[test]
    fn same_second_attestation_is_not_rejected_locally() {
        let mut plan = synthetic_plan(SIGNER_A);
        let (manager, _) = manager_with_plan(&plan);
        plan.timestamp = TestManager::now().1;

        manager.validate_plan(SIGNER_A, &plan).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn retryable_cache_error_retries_same_calldata_with_backoff() {
        let plan = synthetic_plan(SIGNER_A);
        let (manager, chain) = manager_with_config(&plan, 2, TEST_RETRY_DELAY, TEST_MAX_AGE);
        chain.set_outcomes([MockTxOutcome::Error(TxManagerError::Rpc("temporary".into()))]);
        let start = tokio::time::Instant::now();

        cache_and_register(&manager, plan).await.unwrap();

        assert_eq!(start.elapsed(), TEST_RETRY_DELAY);
        assert_eq!(chain.tx_count_to(REFRESHED_CERT_MANAGER_ADDRESS), 5);
        let sent = chain.sent();
        assert_eq!(sent[0], sent[1]);
    }

    /// Every cache transaction counted as `submitted` must also report exactly one terminal
    /// outcome, otherwise `cert_cache_tx_total` cannot be reconciled on a dashboard.
    #[cfg(feature = "metrics")]
    #[test]
    fn cache_tx_submitted_count_matches_terminal_outcomes() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        metrics::with_local_recorder(&recorder, || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .unwrap();
            runtime.block_on(async {
                for outcome in [
                    MockTxOutcome::Success,
                    MockTxOutcome::Error(TxManagerError::Rpc("temporary".into())),
                    MockTxOutcome::ApplyThenError(TxManagerError::Rpc("receipt timeout".into())),
                    MockTxOutcome::ApplyThenRevert,
                ] {
                    let plan = synthetic_plan(SIGNER_A);
                    let (manager, chain) = manager_with_plan(&plan);
                    chain.set_outcomes([outcome]);
                    cache_and_register(&manager, plan).await.unwrap();
                }
            });
        });

        let snapshot = snapshotter.snapshot().into_vec();
        let count = |outcome: &str| -> u64 {
            snapshot
                .iter()
                .filter(|(key, _, _, _)| {
                    key.kind() == MetricKind::Counter
                        && key.key().name() == "base_registrar.cert_cache_tx_total"
                        && key
                            .key()
                            .labels()
                            .any(|label| label.key() == "outcome" && label.value() == outcome)
                })
                .map(|(_, _, _, value)| match value {
                    DebugValue::Counter(count) => *count,
                    other => panic!("expected a counter, got {other:?}"),
                })
                .sum()
        };

        let submitted = count(RegistrarMetrics::TX_OUTCOME_SUBMITTED);
        let terminal: u64 = [
            RegistrarMetrics::TX_OUTCOME_SUCCEEDED,
            RegistrarMetrics::TX_OUTCOME_OBSERVED_CACHED,
            RegistrarMetrics::TX_OUTCOME_REVERTED,
            RegistrarMetrics::TX_OUTCOME_RETRY,
            RegistrarMetrics::TX_OUTCOME_FAILED,
            RegistrarMetrics::TX_OUTCOME_CANCELLED,
        ]
        .into_iter()
        .map(count)
        .sum();

        assert_eq!(submitted, terminal, "submitted cache transactions must all reach a terminal");
        assert!(count(RegistrarMetrics::TX_OUTCOME_RETRY) > 0, "retry exit was not exercised");
        assert!(
            count(RegistrarMetrics::TX_OUTCOME_OBSERVED_CACHED) > 0,
            "ambiguous-receipt exit was not exercised"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_during_retry_backoff_stops_without_another_send() {
        let plan = synthetic_plan(SIGNER_A);
        let (manager, chain) = manager_with_plan(&plan);
        chain.set_outcomes([MockTxOutcome::Error(TxManagerError::Rpc("temporary".into()))]);
        let cancel = CancellationToken::new();
        let cancel_task = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            cancel_task.cancel();
        });

        let cached = manager
            .ensure_cert_cached(
                &resolved_binding(&manager).await,
                &plan.certs[0],
                &synthetic_hints().cert_signature_hints[0],
                plan.signer,
                plan.timestamp,
                &cancel,
            )
            .await
            .unwrap();
        assert!(!cached);

        assert_eq!(chain.sent().len(), 1);
    }

    #[tokio::test]
    async fn orphan_deregistration_submits_only_unprotected_signers() {
        let plan = synthetic_plan(SIGNER_A);
        let (manager, chain) = manager_with_plan(&plan);
        chain.0.lock().unwrap().registered.extend([SIGNER_A, SIGNER_B]);

        let protected = crate::SignerReconciler::new(2)
            .step(
                vec![(
                    healthy_prover_instance(EP1),
                    crate::InstanceObservation::Resolved {
                        signers: vec![SIGNER_A],
                        registerable: vec![],
                    },
                )],
                std::iter::empty(),
            )
            .orphan_cleanup
            .unwrap();
        manager.run_orphan_dereg(&protected, &CancellationToken::new()).await.unwrap();

        assert_eq!(chain.tx_count_to(TEST_REGISTRY_ADDRESS), 1);
        let sent = chain.sent();
        let call = ITEEProverRegistry::deregisterSignerCall::abi_decode(&sent[0].1).unwrap();
        assert_eq!(call.signer, SIGNER_B);
    }

    #[tokio::test]
    async fn orphan_deregistration_stops_while_registry_read_is_cancelled() {
        let plan = synthetic_plan(SIGNER_A);
        let (manager, chain) = manager_with_plan(&plan);
        manager.registry.stall_get_registered.store(true, Ordering::SeqCst);
        let cancel = CancellationToken::new();
        let protected = crate::SignerReconciler::new(2)
            .step(vec![], std::iter::empty())
            .orphan_cleanup
            .unwrap();
        let run = manager.run_orphan_dereg(&protected, &cancel);
        tokio::pin!(run);
        tokio::select! {
            result = &mut run => panic!("orphan pass returned before cancellation: {result:?}"),
            () = tokio::task::yield_now() => {}
        }
        cancel.cancel();

        run.await.unwrap();
        assert!(chain.sent().is_empty());
    }

    #[test]
    fn nonce_is_bound_to_registry_and_signer() {
        let signer = signer_from_private_key(&HARDHAT_KEY_0);
        assert_ne!(
            TestManager::attestation_nonce_for(TEST_REGISTRY_ADDRESS, signer),
            TestManager::attestation_nonce_for(Address::repeat_byte(2), signer)
        );
        assert_ne!(
            TestManager::attestation_nonce_for(TEST_REGISTRY_ADDRESS, signer),
            TestManager::attestation_nonce_for(
                TEST_REGISTRY_ADDRESS,
                signer_from_private_key(&HARDHAT_KEY_1)
            )
        );
    }
}
