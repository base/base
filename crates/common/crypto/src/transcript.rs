use crate::{Digest, Hasher};

/// Frame separator tag for transcript domain initialization.
const TAG_INIT: u8 = 0x00;
/// Frame separator tag for labeled message absorption.
const TAG_MESSAGE: u8 = 0x01;
/// Frame separator tag for transcript forking.
const TAG_FORK: u8 = 0x02;
/// Fixed protocol prefix absorbed into every [`Transcript`].
const TRANSCRIPT_PREFIX: &[u8] = b"base-transcript:v1";

/// Compile-time domain separator preventing cross-protocol hash and signature replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DomainTag(&'static [u8]);

impl DomainTag {
    /// `P2P` v4 unsafe payload gossip envelopes.
    pub const P2P_PAYLOAD_V4: Self = Self(b"base:p2p-payload:v4");
    /// `TxBase` (`0x79`) sender authorization payload.
    pub const TX_BASE_SENDER_V1: Self = Self(b"base:tx-base:sender:v1");
    /// `TxBase` (`0x79`) payer authorization payload.
    pub const TX_BASE_PAYER_V1: Self = Self(b"base:tx-base:payer:v1");
    /// Execution txpool validity sidecar signature.
    pub const VALIDITY_SIDECAR_V1: Self = Self(b"base:txpool:validity:v1");
    /// `TEE` enclave proposal attestation binding.
    pub const TEE_PROPOSAL_V1: Self = Self(b"base:proof:tee-proposal:v1");
    /// `TEE` registrar challenge nonce binding.
    pub const REGISTRAR_NONCE_V1: Self = Self(b"base:proof:registrar-nonce:v1");
    /// Proof schedule hash-chain commitment.
    pub const SCHEDULE_CHAIN_V1: Self = Self(b"base:proof:schedule:v1");
    /// Observability event identifier hashing.
    pub const OBSERVABILITY_EVENT_V1: Self = Self(b"base:obs:event-id:v1");
    /// Multi-prover settlement quorum certificate binding.
    pub const QUORUM_CERTIFICATE_V1: Self = Self(b"base:proof:quorum-cert:v1");

    /// Returns the raw static domain separator bytes.
    pub const fn as_bytes(self) -> &'static [u8] {
        self.0
    }
}

/// Explicit opt-in marker for pre-existing unframed legacy protocol formats.
///
/// Diagnostic/type marker only: does not expose wire bytes and must never be hashed into legacy
/// preimages. New protocols must use [`DomainTag`] and [`Transcript`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LegacyDomain(&'static str);

impl LegacyDomain {
    /// Legacy `P2P` v1 unsafe payload envelope format.
    pub const P2P_PAYLOAD_V1: Self = Self("p2p-payload-v1");
    /// Legacy `P2P` v2 unsafe payload envelope format.
    pub const P2P_PAYLOAD_V2: Self = Self("p2p-payload-v2");
    /// Legacy `P2P` v3 unsafe payload envelope format.
    pub const P2P_PAYLOAD_V3: Self = Self("p2p-payload-v3");
    /// Legacy `EIP-712` txpool validity signature format.
    pub const EIP712_VALIDITY: Self = Self("eip712-validity");
}

/// Length-prefixed, domain-separated hashing transcript over any [`Hasher`].
///
/// Every absorbed label and payload is prefixed with a frame tag and big-endian `u64` length so
/// distinct field boundaries, domain tags, and forks cannot collide.
#[derive(Debug, Clone)]
pub struct Transcript<H: Hasher> {
    hasher: H,
}

impl<H: Hasher> Transcript<H> {
    /// Starts a new transcript initialized with a mandatory [`DomainTag`].
    pub fn new(domain: DomainTag) -> Self {
        const { assert!(<H::Digest as Digest>::LEN == H::ALGORITHM_ID.digest_len()) };
        let mut hasher = H::default();
        hasher.update(TRANSCRIPT_PREFIX);
        hasher.update(&[TAG_INIT]);
        Self::write_framed(&mut hasher, domain.as_bytes());
        Self { hasher }
    }

    /// Absorbs a labeled byte payload with length framing on both label and payload.
    pub fn append_message(&mut self, label: &[u8], payload: &[u8]) -> &mut Self {
        self.hasher.update(&[TAG_MESSAGE]);
        Self::write_framed(&mut self.hasher, label);
        Self::write_framed(&mut self.hasher, payload);
        self
    }

    /// Absorbs a labeled big-endian `u64` value.
    pub fn append_u64(&mut self, label: &[u8], value: u64) -> &mut Self {
        self.append_message(label, &value.to_be_bytes())
    }

    /// Absorbs a labeled [`Digest`] value.
    pub fn append_digest<D: Digest>(&mut self, label: &[u8], digest: &D) -> &mut Self {
        self.append_message(label, digest.as_bytes())
    }

    /// Clones the transcript state and binds an independent child fork label.
    #[must_use]
    pub fn fork(&self, label: &[u8]) -> Self {
        let mut cloned = self.hasher.clone();
        cloned.update(&[TAG_FORK]);
        Self::write_framed(&mut cloned, label);
        Self { hasher: cloned }
    }

    /// Consumes the transcript and emits the final [`Hasher::Digest`].
    pub fn finalize(self) -> H::Digest {
        self.hasher.finalize()
    }

    /// Convenience one-shot helper hashing a single message under `domain`.
    pub fn digest_message(domain: DomainTag, payload: &[u8]) -> H::Digest {
        let mut transcript = Self::new(domain);
        transcript.append_message(b"msg", payload);
        transcript.finalize()
    }

    fn write_framed(hasher: &mut H, bytes: &[u8]) {
        hasher.update(&(bytes.len() as u64).to_be_bytes());
        hasher.update(bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FixedDigest, HashAlgorithmId};

    #[derive(Default, Clone, Debug)]
    struct MixingHasher {
        state: [u64; 4],
        count: u64,
    }

    impl Hasher for MixingHasher {
        type Digest = FixedDigest<32>;
        const ALGORITHM_ID: HashAlgorithmId = HashAlgorithmId::Sha256;

        fn update(&mut self, bytes: &[u8]) {
            for &b in bytes {
                let i = (self.count as usize) & 3;
                let prev = self.state[(i + 3) & 3];
                self.state[i] = self.state[i]
                    .wrapping_add(u64::from(b))
                    .wrapping_add(self.count.wrapping_mul(0x9e37_79b9_7f4a_7c15))
                    ^ prev.rotate_left(17);
                self.state[i] = self.state[i].wrapping_mul(0xbf58_476d_1ce4_e5b9);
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

    #[test]
    fn domains_isolate_identical_payloads() {
        let a = Transcript::<MixingHasher>::digest_message(DomainTag::P2P_PAYLOAD_V4, b"block");
        let b = Transcript::<MixingHasher>::digest_message(DomainTag::TEE_PROPOSAL_V1, b"block");
        assert_ne!(a, b);
        assert_eq!(
            a,
            Transcript::<MixingHasher>::digest_message(DomainTag::P2P_PAYLOAD_V4, b"block")
        );
    }

    #[test]
    fn length_framing_blocks_boundary_shift_collisions() {
        let mut t1 = Transcript::<MixingHasher>::new(DomainTag::SCHEDULE_CHAIN_V1);
        t1.append_message(b"ab", b"c");

        let mut t2 = Transcript::<MixingHasher>::new(DomainTag::SCHEDULE_CHAIN_V1);
        t2.append_message(b"a", b"bc");

        let mut t3 = Transcript::<MixingHasher>::new(DomainTag::SCHEDULE_CHAIN_V1);
        t3.append_message(b"k", b"a").append_message(b"k", b"b");

        let mut t4 = Transcript::<MixingHasher>::new(DomainTag::SCHEDULE_CHAIN_V1);
        t4.append_message(b"k", b"ab");

        assert_ne!(t1.finalize(), t2.finalize());
        assert_ne!(t3.finalize(), t4.finalize());
    }

    #[test]
    fn fork_is_deterministic_and_distinct_from_messages() {
        let base = Transcript::<MixingHasher>::new(DomainTag::QUORUM_CERTIFICATE_V1);
        let left_a = base.fork(b"tee").finalize();
        let left_b = base.fork(b"tee").finalize();
        let right = base.fork(b"zk").finalize();

        let mut as_msg = base;
        as_msg.append_message(b"tee", b"");

        assert_eq!(left_a, left_b);
        assert_ne!(left_a, right);
        assert_ne!(left_a, as_msg.finalize());
    }

    #[derive(Clone, Debug)]
    struct RecordingHasher {
        buf: [u8; 128],
        len: usize,
    }

    impl Default for RecordingHasher {
        fn default() -> Self {
            Self { buf: [0u8; 128], len: 0 }
        }
    }

    impl Hasher for RecordingHasher {
        type Digest = FixedDigest<32>;
        const ALGORITHM_ID: HashAlgorithmId = HashAlgorithmId::Sha256;

        fn update(&mut self, bytes: &[u8]) {
            self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
            self.len += bytes.len();
        }

        fn finalize(self) -> Self::Digest {
            FixedDigest::ZERO
        }
    }

    #[test]
    fn registered_domains_are_distinct() {
        let tags: [&[u8]; 9] = [
            DomainTag::P2P_PAYLOAD_V4.as_bytes(),
            DomainTag::TX_BASE_SENDER_V1.as_bytes(),
            DomainTag::TX_BASE_PAYER_V1.as_bytes(),
            DomainTag::VALIDITY_SIDECAR_V1.as_bytes(),
            DomainTag::TEE_PROPOSAL_V1.as_bytes(),
            DomainTag::REGISTRAR_NONCE_V1.as_bytes(),
            DomainTag::SCHEDULE_CHAIN_V1.as_bytes(),
            DomainTag::OBSERVABILITY_EVENT_V1.as_bytes(),
            DomainTag::QUORUM_CERTIFICATE_V1.as_bytes(),
        ];
        for (i, tag) in tags.iter().enumerate() {
            assert!(!tag.is_empty());
            for other in &tags[i + 1..] {
                assert_ne!(tag, other);
            }
        }
        let legacy = [
            LegacyDomain::P2P_PAYLOAD_V1,
            LegacyDomain::P2P_PAYLOAD_V2,
            LegacyDomain::P2P_PAYLOAD_V3,
            LegacyDomain::EIP712_VALIDITY,
        ];
        for (i, d) in legacy.iter().enumerate() {
            assert!(!legacy[i + 1..].contains(d));
        }
    }

    #[test]
    fn framing_byte_stream_known_answer() {
        let mut t = Transcript::<RecordingHasher>::new(DomainTag::P2P_PAYLOAD_V4);
        t.append_message(b"k", b"hi");
        let forked = t.fork(b"f");
        let mut expected = [0u8; 76];
        let mut cursor = 0usize;
        for part in [
            b"base-transcript:v1".as_slice(),
            &[0x00],
            &19u64.to_be_bytes(),
            b"base:p2p-payload:v4",
            &[0x01],
            &1u64.to_be_bytes(),
            b"k",
            &2u64.to_be_bytes(),
            b"hi",
            &[0x02],
            &1u64.to_be_bytes(),
            b"f",
        ] {
            expected[cursor..cursor + part.len()].copy_from_slice(part);
            cursor += part.len();
        }
        assert_eq!(cursor, expected.len());
        assert_eq!(&forked.hasher.buf[..forked.hasher.len], &expected);
    }
}
