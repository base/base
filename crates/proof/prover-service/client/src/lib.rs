#![doc = include_str!("../README.md")]

mod config;
pub use config::{
    ProverServiceClientBuildError, ProverServiceClientConfig, ProverServiceClientConfigError,
};

mod error;
pub use error::ProverServiceClientError;

mod retry;
pub use retry::retry;

#[cfg(test)]
pub mod test_utils;

mod requester;
pub use requester::{ProofRequesterClient, ProofRequesterProvider};

mod worker;
pub use worker::{ProverWorkerClient, ProverWorkerProvider};
