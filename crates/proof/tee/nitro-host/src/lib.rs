#![doc = include_str!("../README.md")]

mod error;
pub use error::NitroHostError;

mod metrics;
pub use metrics::NitroHostMetrics;

mod stats;
pub use stats::{
    AfterProveReport, DEFAULT_ENCLAVE_STATS_INTERVAL, EnclaveStatsReporter, EnclaveStatsTarget,
    StatsTrigger,
};

mod config;
pub use config::{ConfigError, NitroWorkerConfig};

mod registration;
pub use registration::{RegistrationChecker, RegistrationError, ValidSigner};

mod proof_submitter;
pub use proof_submitter::{ProofSubmitterRequest, ProofSubmitterRequestError};

mod proof_generator;
pub use proof_generator::{
    DEFAULT_PROOF_GENERATOR_HEARTBEAT_INTERVAL,
    DEFAULT_PROOF_GENERATOR_HEARTBEAT_LOCK_DURATION_SECONDS,
    DEFAULT_PROOF_GENERATOR_MAX_CONSECUTIVE_HEARTBEAT_FAILURES,
    MIN_PROOF_GENERATOR_HEARTBEAT_INTERVAL, NITRO_MAX_DELIVERY_LEASE_RENEWAL,
    NITRO_SHUTDOWN_ABANDON_TIMEOUT, ProofGenerator, ProofGeneratorError,
    ProofGeneratorHeartbeatConfig, ProofGeneratorRequest,
};

mod host;
pub use host::NitroHost;

mod pool;
pub use pool::{
    DEFAULT_ENCLAVE_BUSY_INITIAL_BACKOFF, DEFAULT_ENCLAVE_BUSY_MAX_BACKOFF, EnclaveReservation,
    MAX_CONCURRENT_PROOF_REQUESTS_PER_ENCLAVE, NitroEnclavePool, NitroEnclavePoolError,
};

mod health;
pub use health::{RegistrationHealthConfig, RegistrationHealthzRpc};

mod server;
pub use server::NitroProverServer;

#[cfg(test)]
pub mod test_utils;
