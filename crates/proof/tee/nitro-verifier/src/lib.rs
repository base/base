#![doc = include_str!("../README.md")]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

mod attestation;
pub use attestation::AttestationDocument;

mod cose;
pub use cose::{CborItem, NitroCose, ParsedCoseSign1};

mod error;
pub use error::{Result, VerifierError};

mod verify;
pub use verify::{AWS_NITRO_ROOT_CERT_SHA256, AttestationVerifier};

mod x509;
pub use x509::CertChain;
