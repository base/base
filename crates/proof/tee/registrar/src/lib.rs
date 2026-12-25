#![doc = include_str!("../README.md")]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

mod crl;
pub use crl::{
    CRL_CACHE_TTL, CertCrlInfo, CrlCache, CrlCacheEntry, CrlCacheKey, CrlCheckResult, CrlClient,
    CrlError, CrlErrorKind, CrlWatermark, MAX_CRL_CLOCK_SKEW_SECS, MAX_CRL_RESPONSE_BYTES,
    VerifiedCrl,
};

mod discovery;
pub use discovery::AwsTargetGroupDiscovery;

mod driver;
pub use driver::{
    DEFAULT_MAX_CONCURRENCY, DriverConfig, INSTANCE_CACHE_TTL_CYCLES, InstanceObservation,
    RegisterableSigner, RegistrationDriver,
};

mod error;
pub use error::{HintError, HintResult, PlannerError, PlannerResult, RegistrarError, Result};

mod hints;
pub use hints::P384Hints;

mod metrics;
pub use metrics::RegistrarMetrics;

mod cbor;
pub use cbor::{CborItem, NitroCose, ParsedCoseSign1};

mod planner;
pub use planner::{AttestationPlanner, CertManagerKeys, PINNED_ROOT_CERT_HASH};

mod prover;
pub use prover::ProverClient;

mod reconciler;
pub use reconciler::{CachedInstance, ProtectedSigners, SignerReconciler, SignerReconciliation};

mod registration_tasks;
pub use registration_tasks::{PendingRegistration, RegistrationTaskSet};

mod signer_manager;
pub use signer_manager::{
    CacheTxAttempt, CertManagerResolver, DEFAULT_MAX_TX_RETRIES, DEFAULT_TX_RETRY_DELAY_SECS,
    SignerManager, SignerManagerConfig,
};

mod service;
pub use service::{RegistrarConfig, RegistryCertManagerResolver};

mod traits;
pub use traits::{EnclaveEndpointClient, InstanceDiscovery};

mod types;
pub use types::{
    CertKind, CertPlan, InstanceHealthStatus, ProverInstance, RegistrationHints, RegistrationPlan,
};

#[cfg(test)]
pub mod test_utils;
