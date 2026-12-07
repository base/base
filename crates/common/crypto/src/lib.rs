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
