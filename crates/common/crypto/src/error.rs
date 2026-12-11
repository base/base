use thiserror::Error;

/// Unified error type returned by Base cryptographic traits and provider backends.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CryptoError {
    /// Signature verification failed or signature bytes are malformed.
    #[error("invalid signature")]
    InvalidSignature,
    /// Public key bytes failed decoding or curve validation.
    #[error("invalid public key")]
    InvalidPublicKey,
    /// Private key bytes failed decoding or scalar range validation.
    #[error("invalid private key")]
    InvalidPrivateKey,
    /// Public key recovery from signature and prehash failed.
    #[error("public key recovery failed")]
    RecoveryFailed,
    /// Signature failed canonical low-S or strict encoding checks.
    #[error("malleable signature rejected")]
    MalleableSignature,
    /// Encoded artifact length did not match the required wire size.
    #[error("invalid encoding length: expected {expected} bytes, got {actual}")]
    InvalidEncoding {
        /// Expected byte length.
        expected: usize,
        /// Actual byte length supplied.
        actual: usize,
    },
    /// Wire envelope specified an unrecognized signature [`crate::SchemeId`].
    #[error("unsupported signature scheme discriminator: 0x{0:02x}")]
    UnsupportedScheme(u8),
    /// Wire artifact specified an unrecognized [`crate::HashAlgorithmId`].
    #[error("unsupported hash algorithm discriminator: 0x{0:02x}")]
    UnsupportedAlgorithm(u8),
    /// Polynomial or blob commitment proof verification failed.
    #[error("commitment verification failed")]
    CommitmentVerificationFailed,
    /// Cryptographic entropy source failed to produce random bytes.
    #[error("cryptographic entropy source unavailable")]
    EntropyUnavailable,
    /// Batch signature verification failed.
    #[error("batch verification failed")]
    BatchVerificationFailed {
        /// Optional zero-based index of the first failing signature when identified.
        index: Option<usize>,
    },
    /// Batch inputs had mismatched slice lengths before cryptographic verification ran.
    #[error("batch input length mismatch: expected {expected} items, got {actual}")]
    BatchLengthMismatch {
        /// Reference batch length (such as `blobs.len()`).
        expected: usize,
        /// Conflicting slice length supplied.
        actual: usize,
    },
    /// Scope (such as an unknown chain identifier) has no configured cryptographic policy.
    #[error("unknown cryptographic policy scope")]
    UnknownScope,
    /// Signature scheme is not permitted under the active rollout policy for this scope.
    #[error("signature scheme not active under rollout policy: 0x{0:02x}")]
    SchemeNotActive(u8),
}
