use core::fmt;

use crate::CryptoError;

/// Exact byte length of an `EIP-4844` blob (`4096` field elements of `32` bytes).
pub const BYTES_PER_BLOB: usize = 131_072;
/// Exact byte length of a compressed `BLS12-381` G1 `KZG` commitment.
pub const BYTES_PER_COMMITMENT: usize = 48;
/// Exact byte length of a compressed `BLS12-381` G1 `KZG` proof.
pub const BYTES_PER_PROOF: usize = 48;
/// Exact byte length of a `BLS12-381` scalar field element.
pub const BYTES_PER_FIELD_ELEMENT: usize = 32;
/// `EIP-4844` version byte prefixed onto `SHA-256` commitment digests.
pub const VERSIONED_HASH_VERSION_KZG: u8 = 0x01;

/// Explicit identifier for the concrete `KZG` backend implementation.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum KzgBackendId {
    /// C-backed `c-kzg` (`blst`) implementation.
    CKzg = 0x01,
    /// Pure-Rust `#![no_std]` `kzg-rs` implementation (suitable for zkVM guests).
    KzgRs = 0x02,
}

impl KzgBackendId {
    /// Returns the wire discriminator byte for this backend.
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Decodes a `KZG` backend identifier from its byte discriminator.
    pub const fn from_u8(byte: u8) -> Option<Self> {
        match byte {
            0x01 => Some(Self::CKzg),
            0x02 => Some(Self::KzgRs),
            _ => None,
        }
    }
}

impl fmt::Display for KzgBackendId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::CKzg => "c-kzg",
            Self::KzgRs => "kzg-rs",
        })
    }
}

/// Safe fixed-width `48`-byte `EIP-4844` `KZG` commitment decoupled from `c-kzg` and `kzg-rs`.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlobCommitment([u8; BYTES_PER_COMMITMENT]);

impl BlobCommitment {
    /// Creates a commitment from a fixed `48`-byte array.
    pub const fn new(bytes: [u8; BYTES_PER_COMMITMENT]) -> Self {
        Self(bytes)
    }

    /// Parses a commitment from a byte slice, rejecting any length other than `48`.
    pub fn try_from_slice(slice: &[u8]) -> Result<Self, CryptoError> {
        let bytes: [u8; BYTES_PER_COMMITMENT] = slice.try_into().map_err(|_| {
            CryptoError::InvalidEncoding { expected: BYTES_PER_COMMITMENT, actual: slice.len() }
        })?;
        Ok(Self(bytes))
    }

    /// Borrows the underlying `48`-byte commitment array.
    pub const fn as_bytes(&self) -> &[u8; BYTES_PER_COMMITMENT] {
        &self.0
    }
}

impl fmt::Debug for BlobCommitment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BlobCommitment(0x")?;
        for byte in &self.0 {
            write!(f, "{byte:02x}")?;
        }
        f.write_str(")")
    }
}

/// Safe fixed-width `48`-byte `EIP-4844` `KZG` proof decoupled from concrete backend layouts.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlobProof([u8; BYTES_PER_PROOF]);

impl BlobProof {
    /// Creates a proof from a fixed `48`-byte array.
    pub const fn new(bytes: [u8; BYTES_PER_PROOF]) -> Self {
        Self(bytes)
    }

    /// Parses a proof from a byte slice, rejecting any length other than `48`.
    pub fn try_from_slice(slice: &[u8]) -> Result<Self, CryptoError> {
        let bytes: [u8; BYTES_PER_PROOF] = slice.try_into().map_err(|_| {
            CryptoError::InvalidEncoding { expected: BYTES_PER_PROOF, actual: slice.len() }
        })?;
        Ok(Self(bytes))
    }

    /// Borrows the underlying `48`-byte proof array.
    pub const fn as_bytes(&self) -> &[u8; BYTES_PER_PROOF] {
        &self.0
    }
}

impl fmt::Debug for BlobProof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BlobProof(0x")?;
        for byte in &self.0 {
            write!(f, "{byte:02x}")?;
        }
        f.write_str(")")
    }
}

/// `EIP-4844` versioned blob hash (`0x01 || sha256(commitment)[1..]`).
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VersionedHash([u8; 32]);

impl VersionedHash {
    /// Creates a versioned hash directly from its `32`-byte representation.
    pub const fn new(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Derives an `EIP-4844` versioned hash by stamping [`VERSIONED_HASH_VERSION_KZG`] onto the
    /// leading byte of a `SHA-256` commitment digest.
    pub const fn from_commitment_digest(mut sha256_digest: [u8; 32]) -> Self {
        sha256_digest[0] = VERSIONED_HASH_VERSION_KZG;
        Self(sha256_digest)
    }

    /// Returns the leading version byte.
    pub const fn version(&self) -> u8 {
        self.0[0]
    }

    /// Borrows the underlying `32`-byte hash.
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// `32`-byte `BLS12-381` scalar evaluation point `z` for `KZG` point-evaluation precompiles.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KzgPoint(pub [u8; BYTES_PER_FIELD_ELEMENT]);

/// `32`-byte `BLS12-381` scalar evaluation output `y = p(z)` for `KZG` point evaluation.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KzgEvaluation(pub [u8; BYTES_PER_FIELD_ELEMENT]);

/// Object-safe verifier for `EIP-4844` `KZG` blob and point-evaluation proofs.
pub trait KzgVerifier: Send + Sync {
    /// Identifies the concrete backend powering this verifier.
    fn backend_id(&self) -> KzgBackendId;

    /// Verifies a single blob against its `KZG` commitment and proof.
    fn verify_blob_kzg_proof(
        &self,
        blob: &[u8; BYTES_PER_BLOB],
        commitment: &BlobCommitment,
        proof: &BlobProof,
    ) -> Result<(), CryptoError>;

    /// Verifies a batch of blobs against their commitments and proofs.
    ///
    /// Implementations must check `blobs.len() == commitments.len() == proofs.len()` before
    /// verifying any item and return [`CryptoError::BatchLengthMismatch`] on mismatch rather than
    /// truncating with `Iterator::zip`. Parallel slices match `c-kzg`'s batch layout, and each
    /// wrapper is `#[repr(transparent)]` over its fixed byte array.
    fn verify_blob_kzg_proof_batch(
        &self,
        blobs: &[[u8; BYTES_PER_BLOB]],
        commitments: &[BlobCommitment],
        proofs: &[BlobProof],
    ) -> Result<(), CryptoError>;

    /// Verifies a single point evaluation `p(z) = y` against `commitment` and `proof`.
    fn verify_kzg_proof(
        &self,
        commitment: &BlobCommitment,
        z: &KzgPoint,
        y: &KzgEvaluation,
        proof: &BlobProof,
    ) -> Result<(), CryptoError>;
}

/// Extension of [`KzgVerifier`] for batchers and builders that compute commitments and proofs.
pub trait KzgProver: KzgVerifier {
    /// Computes the `KZG` commitment for `blob`.
    fn blob_to_kzg_commitment(
        &self,
        blob: &[u8; BYTES_PER_BLOB],
    ) -> Result<BlobCommitment, CryptoError>;

    /// Computes the `KZG` proof for `blob` relative to `commitment`.
    fn compute_blob_kzg_proof(
        &self,
        blob: &[u8; BYTES_PER_BLOB],
        commitment: &BlobCommitment,
    ) -> Result<BlobProof, CryptoError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commitment_and_proof_validate_exact_length() {
        let valid = [0xab; BYTES_PER_COMMITMENT];
        assert_eq!(BlobCommitment::try_from_slice(&valid).expect("valid").as_bytes(), &valid);
        assert_eq!(BlobProof::try_from_slice(&valid).expect("valid").as_bytes(), &valid);

        assert_eq!(
            BlobCommitment::try_from_slice(&[0u8; 47]),
            Err(CryptoError::InvalidEncoding { expected: 48, actual: 47 }),
        );
        assert_eq!(
            BlobProof::try_from_slice(&[0u8; 49]),
            Err(CryptoError::InvalidEncoding { expected: 48, actual: 49 }),
        );
    }

    #[test]
    fn versioned_hash_stamps_eip4844_version_byte() {
        let mut digest = [0xee; 32];
        digest[0] = 0xff;
        let vh = VersionedHash::from_commitment_digest(digest);
        assert_eq!(vh.version(), VERSIONED_HASH_VERSION_KZG);
        assert_eq!(&vh.as_bytes()[1..], &[0xee; 31]);
    }

    const _: fn(&dyn KzgVerifier, &dyn KzgProver) = |_, _| {};

    #[test]
    fn kzg_backend_ids_roundtrip() {
        assert_eq!(KzgBackendId::from_u8(KzgBackendId::CKzg.as_u8()), Some(KzgBackendId::CKzg));
        assert_eq!(KzgBackendId::from_u8(KzgBackendId::KzgRs.as_u8()), Some(KzgBackendId::KzgRs));
        assert_eq!(KzgBackendId::from_u8(0x00), None);
    }
}
