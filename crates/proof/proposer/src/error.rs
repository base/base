//! Error types for the proposer.

use std::any::Any;

use base_proof_rpc::RpcError;
use base_proof_submission::ProofSubmissionError;
use thiserror::Error;

/// Main error type for the proposer.
#[derive(Debug, Error)]
pub enum ProposerError {
    /// RPC communication error.
    #[error("rpc error: {0}")]
    Rpc(#[from] RpcError),

    /// Prover server error.
    #[error("prover error: {0}")]
    Prover(String),

    /// Contract interaction error.
    #[error("contract error: {0}")]
    Contract(String),

    /// Proof submission error.
    #[error(transparent)]
    Submission(#[from] ProofSubmissionError),

    /// Configuration error.
    #[error("config error: {0}")]
    Config(String),

    /// Internal logic error.
    #[error("internal error: {0}")]
    Internal(String),
}

impl ProposerError {
    /// Returns the metrics label for this error variant.
    pub const fn metric_label(&self) -> &'static str {
        match self {
            Self::Rpc(_) => "rpc",
            Self::Prover(_) => "prover",
            Self::Contract(_) => "contract",
            Self::Submission(err) => err.metric_label(),
            Self::Config(_) => "config",
            Self::Internal(_) => "internal",
        }
    }

    /// Extracts a human-readable message from a caught panic payload.
    pub fn panic_payload_message(payload: &(dyn Any + Send)) -> &str {
        payload
            .downcast_ref::<&'static str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("unknown panic payload")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panic_payload_message_handles_str_string_and_unknown_payloads() {
        let static_str: Box<dyn Any + Send> = Box::new("boom");
        assert_eq!(ProposerError::panic_payload_message(static_str.as_ref()), "boom");

        let owned: Box<dyn Any + Send> = Box::new(String::from("formatted panic"));
        assert_eq!(ProposerError::panic_payload_message(owned.as_ref()), "formatted panic");

        let unknown: Box<dyn Any + Send> = Box::new(42_u32);
        assert_eq!(ProposerError::panic_payload_message(unknown.as_ref()), "unknown panic payload");
    }
}
