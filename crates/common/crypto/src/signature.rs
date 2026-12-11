use alloc::vec::Vec;
use core::fmt;

use zeroize::ZeroizeOnDrop;

use crate::{CryptoError, DomainTag};

/// Explicit signature scheme discriminator carried on versioned wire envelopes.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SchemeId {
    /// `secp256k1` `ECDSA` with mandatory low-S canonicalization.
    Secp256k1 = 0x01,
    /// `NIST P-256` (`secp256r1`) `ECDSA` (passkeys, `RIP-7212`, `Intel TDX`).
    Secp256r1 = 0x02,
    /// `NIST P-384` (`secp384r1`) `ECDSA` (`AWS Nitro` attestation).
    Secp384r1 = 0x03,
    /// `Ed25519` (`RFC 8032` strict verification).
    Ed25519 = 0x04,
    /// `BLS12-381` aggregatable signatures.
    Bls12381 = 0x05,
    /// `ML-DSA-65` (`FIPS 204`) post-quantum signatures.
    MlDsa65 = 0x10,
    /// Composite hybrid `Ed25519` + `ML-DSA-65` signatures.
    HybridEd25519MlDsa65 = 0x20,
}

impl SchemeId {
    /// Returns the wire discriminator byte for this scheme.
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Decodes a signature scheme from its wire discriminator byte.
    pub const fn from_u8(byte: u8) -> Option<Self> {
        match byte {
            0x01 => Some(Self::Secp256k1),
            0x02 => Some(Self::Secp256r1),
            0x03 => Some(Self::Secp384r1),
            0x04 => Some(Self::Ed25519),
            0x05 => Some(Self::Bls12381),
            0x10 => Some(Self::MlDsa65),
            0x20 => Some(Self::HybridEd25519MlDsa65),
            _ => None,
        }
    }

    /// Returns `true` when this scheme includes a post-quantum component.
    pub const fn is_post_quantum(self) -> bool {
        matches!(self, Self::MlDsa65 | Self::HybridEd25519MlDsa65)
    }
}

impl fmt::Display for SchemeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Secp256k1 => "secp256k1",
            Self::Secp256r1 => "secp256r1",
            Self::Secp384r1 => "secp384r1",
            Self::Ed25519 => "ed25519",
            Self::Bls12381 => "bls12-381",
            Self::MlDsa65 => "ml-dsa-65",
            Self::HybridEd25519MlDsa65 => "hybrid-ed25519-ml-dsa-65",
        })
    }
}

/// Asymmetric signature scheme with mandatory domain separation and canonical encoding guarantees.
pub trait SigningScheme: Send + Sync + 'static {
    /// Secret signing key type; must zeroize sensitive memory on drop.
    type PrivateKey: ZeroizeOnDrop + Send + Sync;
    /// Public verification key type.
    type PublicKey: Clone + Eq + fmt::Debug + AsRef<[u8]> + Send + Sync;
    /// Canonical signature type.
    type Signature: Clone + Eq + fmt::Debug + AsRef<[u8]> + Send + Sync;

    /// Explicit wire discriminator for this signature scheme.
    const SCHEME_ID: SchemeId;

    /// Derives the public key corresponding to `key`.
    fn public_key(key: &Self::PrivateKey) -> Self::PublicKey;

    /// Signs `msg` bound to `domain`.
    fn sign(key: &Self::PrivateKey, domain: DomainTag, msg: &[u8]) -> Self::Signature;

    /// Verifies `sig` over `msg` bound to `domain` under `pk`.
    fn verify(
        pk: &Self::PublicKey,
        domain: DomainTag,
        msg: &[u8],
        sig: &Self::Signature,
    ) -> Result<(), CryptoError>;
}

/// Object-safe signer for remote, hardware, or dynamically configured signing keys.
pub trait Signer: Send + Sync {
    /// Returns the scheme implemented by this signer.
    fn scheme_id(&self) -> SchemeId;

    /// Returns the encoded public key bytes for this signer.
    fn public_key_bytes(&self) -> Vec<u8>;

    /// Signs `msg` bound to `domain`, returning canonical signature bytes.
    fn sign_domain(&self, domain: DomainTag, msg: &[u8]) -> Result<Vec<u8>, CryptoError>;
}

/// Object-safe verifier for dynamic control-plane dispatch across active schemes.
pub trait Verifier: Send + Sync {
    /// Returns the scheme verified by this instance.
    fn scheme_id(&self) -> SchemeId;

    /// Verifies canonical `sig` bytes over `msg` bound to `domain` under encoded `pk` bytes.
    fn verify_domain(
        &self,
        pk: &[u8],
        domain: DomainTag,
        msg: &[u8],
        sig: &[u8],
    ) -> Result<(), CryptoError>;
}

/// Extension trait for schemes supporting public-key recovery from a signature.
pub trait RecoverableScheme: SigningScheme {
    /// Recovers the signer's public key over `msg` bound to `domain` using the same domain
    /// separation applied by [`SigningScheme::sign`] and [`SigningScheme::verify`].
    fn recover(
        domain: DomainTag,
        msg: &[u8],
        sig: &Self::Signature,
    ) -> Result<Self::PublicKey, CryptoError>;

    /// Recovers the signer's public key from a raw `32`-byte digest (`ecrecover`).
    ///
    /// Restricted to legacy unframed protocol digests (such as Ethereum transaction `ecrecover`,
    /// `EIP-712`, and legacy `P2P` v1-v3 envelopes). New protocols must use [`Self::recover`].
    fn recover_prehash(
        prehash: &[u8; 32],
        sig: &Self::Signature,
    ) -> Result<Self::PublicKey, CryptoError>;
}

/// Amortized batch verifier for a concrete [`SigningScheme`].
///
/// Borrows queued message slices for `'a` so callers can batch-verify without per-entry copies.
pub trait BatchVerifier<'a, S: SigningScheme> {
    /// Enqueues a `(pk, domain, msg, sig)` tuple for verification.
    fn push(
        &mut self,
        pk: &'a S::PublicKey,
        domain: DomainTag,
        msg: &'a [u8],
        sig: &'a S::Signature,
    );

    /// Returns the number of queued verification entries.
    fn len(&self) -> usize;

    /// Returns `true` when no entries are queued.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Verifies all queued entries, failing if any single signature is invalid.
    fn verify_all(self) -> Result<(), CryptoError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheme_id_roundtrip_and_post_quantum_flags() {
        for (scheme, wire, pq) in [
            (SchemeId::Secp256k1, 0x01, false),
            (SchemeId::Secp256r1, 0x02, false),
            (SchemeId::Secp384r1, 0x03, false),
            (SchemeId::Ed25519, 0x04, false),
            (SchemeId::Bls12381, 0x05, false),
            (SchemeId::MlDsa65, 0x10, true),
            (SchemeId::HybridEd25519MlDsa65, 0x20, true),
        ] {
            assert_eq!(scheme.as_u8(), wire);
            assert_eq!(SchemeId::from_u8(wire), Some(scheme));
            assert_eq!(scheme.is_post_quantum(), pq);
        }
        assert_eq!(SchemeId::from_u8(0x00), None);
        assert_eq!(SchemeId::from_u8(0xff), None);
    }

    const _: fn(&dyn Signer, &dyn Verifier) = |_, _| {};
}
