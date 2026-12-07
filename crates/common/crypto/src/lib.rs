#![doc = include_str!("../README.md")]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

mod error;
pub use error::CryptoError;

mod hash;
pub use hash::{Committable, Digest, Digestible, FixedDigest, HashAlgorithmId, Hasher};

mod transcript;
pub use transcript::{DomainTag, LegacyDomain, Transcript};

mod signature;
pub use signature::{BatchVerifier, RecoverableScheme, SchemeId, Signer, SigningScheme, Verifier};

mod commitment;
pub use commitment::{
    BYTES_PER_BLOB, BYTES_PER_COMMITMENT, BYTES_PER_FIELD_ELEMENT, BYTES_PER_PROOF, BlobCommitment,
    BlobProof, KzgBackendId, KzgEvaluation, KzgPoint, KzgProver, KzgVerifier,
    VERSIONED_HASH_VERSION_KZG, VersionedHash,
};

mod registry;
pub use registry::{CryptoProvider, ForkScope, RolloutMode, SchemeProvider, SchemeRolloutPolicy};

mod auth;
pub use auth::{
    AuthenticatorId, NamedAuthPayload, PeerIdentityCodec, PeerIdentityKey, PeerKeyKind,
    SchemeTagged,
};

mod rng;
pub use rng::{CryptoRngSource, EntropyBytes};

#[cfg(any(test, feature = "test-utils"))]
pub mod test_utils;
