//! Deterministic test doubles and reusable backend conformance checks for `base-common-crypto`.
//!
//! Hand-rolled (rather than `mockall`) for associated-type trait families exported behind
//! `test-utils`. Doubles use placeholder algorithm/scheme/backend IDs for isolated wiring tests
//! and must never be registered alongside real backends in a shared dispatch registry.

use core::fmt;

use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::{
    BYTES_PER_BLOB, BlobCommitment, BlobProof, CryptoError, CryptoRngSource, Digest, DomainTag,
    FixedDigest, HashAlgorithmId, Hasher, KzgBackendId, KzgEvaluation, KzgPoint, KzgVerifier,
    SchemeId, SigningScheme, Transcript,
};

/// Deterministic `SplitMix64` implementation of [`CryptoRngSource`] for reproducible tests.
#[derive(Debug, Clone)]
pub struct DeterministicRng(pub u64);

impl CryptoRngSource for DeterministicRng {
    fn fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), CryptoError> {
        for chunk in dest.chunks_mut(8) {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let z = (self.0 ^ (self.0 >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            let z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            chunk.copy_from_slice(&(z ^ (z >> 31)).to_le_bytes()[..chunk.len()]);
        }
        Ok(())
    }
}

/// Non-cryptographic deterministic `32`-byte [`Hasher`] using placeholder [`HashAlgorithmId::Sha256`].
#[derive(Default, Debug, Clone)]
pub struct MockHasher {
    state: [u64; 4],
    count: u64,
}

impl Hasher for MockHasher {
    type Digest = FixedDigest<32>;
    const ALGORITHM_ID: HashAlgorithmId = HashAlgorithmId::Sha256;

    fn update(&mut self, bytes: &[u8]) {
        for &b in bytes {
            let i = (self.count as usize) & 3;
            let mix = self.state[i]
                .wrapping_add(u64::from(b))
                .wrapping_add(self.count.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            self.state[i] =
                (mix ^ self.state[(i + 3) & 3].rotate_left(17)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            self.count = self.count.wrapping_add(1);
        }
    }

    fn finalize(self) -> Self::Digest {
        let mut out = [0u8; 32];
        for (chunk, word) in out.chunks_exact_mut(8).zip(self.state) {
            chunk.copy_from_slice(&word.to_be_bytes());
        }
        FixedDigest::new(out)
    }
}

/// Deterministic test private key implementing [`ZeroizeOnDrop`] with redacted [`fmt::Debug`].
#[derive(Clone)]
pub struct MockPrivateKey([u8; 32]);

impl MockPrivateKey {
    /// Generates a deterministic mock private key from `seed`.
    pub fn from_seed(seed: u64) -> Self {
        Self(DeterministicRng(seed).fill_array::<32>().expect("deterministic rng never fails"))
    }
}

impl fmt::Debug for MockPrivateKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MockPrivateKey(<redacted>)")
    }
}

impl Drop for MockPrivateKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl ZeroizeOnDrop for MockPrivateKey {}

/// Public key emitted by [`MockSigningScheme`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MockPublicKey([u8; 32]);

impl AsRef<[u8]> for MockPublicKey {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

/// Signature emitted by [`MockSigningScheme`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MockSignature([u8; 32]);

impl AsRef<[u8]> for MockSignature {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

/// Non-cryptographic [`SigningScheme`] double enforcing domain/key binding under placeholder [`SchemeId::Ed25519`].
#[derive(Debug, Clone, Copy)]
pub struct MockSigningScheme;

impl MockSigningScheme {
    fn mac(domain: DomainTag, key: &[u8], msg: &[u8]) -> [u8; 32] {
        let mut t = Transcript::<MockHasher>::new(domain);
        t.append_message(b"key", key).append_message(b"msg", msg);
        t.finalize().into_array()
    }
}

impl SigningScheme for MockSigningScheme {
    type PrivateKey = MockPrivateKey;
    type PublicKey = MockPublicKey;
    type Signature = MockSignature;
    const SCHEME_ID: SchemeId = SchemeId::Ed25519;

    fn public_key(key: &Self::PrivateKey) -> Self::PublicKey {
        MockPublicKey(Self::mac(DomainTag::for_test(b"base:test:mock-pk:v1"), &key.0, b""))
    }

    fn sign(key: &Self::PrivateKey, domain: DomainTag, msg: &[u8]) -> Self::Signature {
        MockSignature(Self::mac(domain, Self::public_key(key).as_ref(), msg))
    }

    fn verify(
        pk: &Self::PublicKey,
        domain: DomainTag,
        msg: &[u8],
        sig: &Self::Signature,
    ) -> Result<(), CryptoError> {
        (Self::mac(domain, pk.as_ref(), msg) == sig.0)
            .then_some(())
            .ok_or(CryptoError::InvalidSignature)
    }
}

/// Configurable [`KzgVerifier`] test double (defaults to placeholder [`KzgBackendId::KzgRs`]).
#[derive(Debug, Clone, Copy)]
pub struct MockKzgVerifier {
    /// Whether well-formed verification requests succeed.
    pub accept: bool,
    /// Placeholder backend identifier reported by [`KzgVerifier::backend_id`].
    pub backend: KzgBackendId,
}

impl KzgVerifier for MockKzgVerifier {
    fn backend_id(&self) -> KzgBackendId {
        self.backend
    }

    fn verify_blob_kzg_proof(
        &self,
        _: &[u8; BYTES_PER_BLOB],
        _: &BlobCommitment,
        _: &BlobProof,
    ) -> Result<(), CryptoError> {
        self.accept.then_some(()).ok_or(CryptoError::CommitmentVerificationFailed)
    }

    fn verify_blob_kzg_proof_batch(
        &self,
        blobs: &[[u8; BYTES_PER_BLOB]],
        commitments: &[BlobCommitment],
        proofs: &[BlobProof],
    ) -> Result<(), CryptoError> {
        for actual in [commitments.len(), proofs.len()] {
            if blobs.len() != actual {
                return Err(CryptoError::BatchLengthMismatch { expected: blobs.len(), actual });
            }
        }
        self.accept.then_some(()).ok_or(CryptoError::CommitmentVerificationFailed)
    }

    fn verify_kzg_proof(
        &self,
        _: &BlobCommitment,
        _: &KzgPoint,
        _: &KzgEvaluation,
        _: &BlobProof,
    ) -> Result<(), CryptoError> {
        self.accept.then_some(()).ok_or(CryptoError::CommitmentVerificationFailed)
    }
}

/// Reusable conformance suite every concrete cryptographic backend crate must pass.
#[derive(Debug, Clone, Copy)]
pub struct CryptoConformance;

impl CryptoConformance {
    /// Asserts digest length invariants, streaming equivalence, and basic collision resistance.
    pub fn check_hasher<H: Hasher>() {
        assert_eq!(<H::Digest as Digest>::LEN, H::ALGORITHM_ID.digest_len());
        let one_shot = H::hash(b"base-conformance-vector");
        assert_eq!(one_shot.as_bytes().len(), <H::Digest as Digest>::LEN);
        let mut h = H::default();
        h.update(b"base-conformance");
        h.update(b"-vector");
        assert_eq!(one_shot, H::hash_slices(&[b"base-", b"conformance-", b"vector"]));
        assert_eq!(one_shot, h.finalize());
        assert_ne!(one_shot, H::hash(b"base-conformance-vector!"));
    }

    /// Verifies known-answer `(input, expected_digest_bytes)` vectors against `H`.
    pub fn check_hasher_kat<H: Hasher>(vectors: &[(&[u8], &[u8])]) {
        for &(input, expected) in vectors {
            assert_eq!(H::hash(input).as_bytes(), expected);
        }
    }

    /// Asserts valid roundtrips, domain isolation, wrong-key rejection, and tamper rejection.
    pub fn check_signing_scheme<S: SigningScheme>(sk1: &S::PrivateKey, sk2: &S::PrivateKey) {
        let (pk1, pk2) = (S::public_key(sk1), S::public_key(sk2));
        let sig = S::sign(sk1, DomainTag::P2P_PAYLOAD_V4, b"payload");
        assert!(S::verify(&pk1, DomainTag::P2P_PAYLOAD_V4, b"payload", &sig).is_ok());
        assert!(S::verify(&pk1, DomainTag::TEE_PROPOSAL_V1, b"payload", &sig).is_err());
        assert!(S::verify(&pk1, DomainTag::P2P_PAYLOAD_V4, b"tampered", &sig).is_err());
        assert!(S::verify(&pk2, DomainTag::P2P_PAYLOAD_V4, b"payload", &sig).is_err());
    }

    /// Asserts that `verifier` rejects mismatched batch slice lengths before verifying items.
    pub fn check_kzg_verifier<V: KzgVerifier + ?Sized>(verifier: &V) {
        let (c, p) = ([BlobCommitment::new([0u8; 48])], [BlobProof::new([0u8; 48])]);
        for res in [
            verifier.verify_blob_kzg_proof_batch(&[], &c, &[]),
            verifier.verify_blob_kzg_proof_batch(&[], &[], &p),
        ] {
            assert!(matches!(res, Err(CryptoError::BatchLengthMismatch { .. })));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conformance_suite_and_doubles_behave_deterministically() {
        CryptoConformance::check_hasher::<MockHasher>();
        let kat = MockHasher::hash(b"kat");
        CryptoConformance::check_hasher_kat::<MockHasher>(&[(b"kat", kat.as_bytes())]);
        let (k1, k2) = (MockPrivateKey::from_seed(1), MockPrivateKey::from_seed(2));
        CryptoConformance::check_signing_scheme::<MockSigningScheme>(&k1, &k2);
        assert_eq!(DeterministicRng(42).next_u64(), DeterministicRng(42).next_u64());
        let ok = MockKzgVerifier { accept: true, backend: KzgBackendId::CKzg };
        let bad = MockKzgVerifier { accept: false, backend: KzgBackendId::KzgRs };
        assert_eq!(ok.backend_id(), KzgBackendId::CKzg);
        CryptoConformance::check_kzg_verifier(&ok);
        let (c, p) = (BlobCommitment::new([0u8; 48]), BlobProof::new([0u8; 48]));
        let (z, y) = (KzgPoint([0u8; 32]), KzgEvaluation([0u8; 32]));
        assert!(ok.verify_kzg_proof(&c, &z, &y, &p).is_ok());
        assert!(bad.verify_kzg_proof(&c, &z, &y, &p).is_err());
    }

    #[test]
    #[should_panic(expected = "base:test:")]
    fn for_test_rejects_production_domain_prefix() {
        let _ = DomainTag::for_test(b"base:p2p-payload:v4");
    }
}
