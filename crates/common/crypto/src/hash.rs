use core::{fmt, hash::Hash};

/// Explicit discriminator for cryptographic hash algorithms.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HashAlgorithmId {
    /// `Keccak-256` (Ethereum state trie, transaction, and legacy envelope hashing).
    Keccak256 = 0x01,
    /// `SHA-256` (`EIP-4844` versioned hashes, `P2P` envelope digests, and `PreimageKey`).
    Sha256 = 0x02,
    /// `SHA-384` (`AWS Nitro` `P-384` attestation and certificate chains).
    Sha384 = 0x03,
    /// `SHA-512` (`Ed25519` and 64-byte digests).
    Sha512 = 0x04,
    /// `BLAKE3` (high-throughput snapshot and artifact checksums).
    Blake3 = 0x05,
}

impl HashAlgorithmId {
    /// Returns the wire discriminator byte for this algorithm.
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Decodes a hash algorithm from its wire discriminator byte.
    pub const fn from_u8(byte: u8) -> Option<Self> {
        match byte {
            0x01 => Some(Self::Keccak256),
            0x02 => Some(Self::Sha256),
            0x03 => Some(Self::Sha384),
            0x04 => Some(Self::Sha512),
            0x05 => Some(Self::Blake3),
            _ => None,
        }
    }

    /// Returns the fixed digest length in bytes for this algorithm.
    pub const fn digest_len(self) -> usize {
        match self {
            Self::Keccak256 | Self::Sha256 | Self::Blake3 => 32,
            Self::Sha384 => 48,
            Self::Sha512 => 64,
        }
    }
}

impl fmt::Display for HashAlgorithmId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Keccak256 => "keccak256",
            Self::Sha256 => "sha256",
            Self::Sha384 => "sha384",
            Self::Sha512 => "sha512",
            Self::Blake3 => "blake3",
        })
    }
}

/// Fixed-size cryptographic digest produced by a [`Hasher`].
pub trait Digest:
    Copy + Eq + Ord + Hash + fmt::Debug + AsRef<[u8]> + Send + Sync + 'static
{
    /// Fixed byte length of this digest; implementations must return a slice of length `LEN` from [`AsRef::as_ref`].
    const LEN: usize;

    /// Returns the digest as a byte slice.
    fn as_bytes(&self) -> &[u8] {
        self.as_ref()
    }
}

/// Fixed-width byte-array implementation of [`Digest`].
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FixedDigest<const N: usize>([u8; N]);

impl<const N: usize> FixedDigest<N> {
    /// All-zero digest constant.
    pub const ZERO: Self = Self([0u8; N]);

    /// Creates a new digest from a fixed-size byte array.
    pub const fn new(bytes: [u8; N]) -> Self {
        Self(bytes)
    }

    /// Borrows the underlying byte array.
    pub const fn as_array(&self) -> &[u8; N] {
        &self.0
    }

    /// Consumes the digest and returns the underlying byte array.
    pub const fn into_array(self) -> [u8; N] {
        self.0
    }
}

impl<const N: usize> From<[u8; N]> for FixedDigest<N> {
    fn from(bytes: [u8; N]) -> Self {
        Self(bytes)
    }
}

impl<const N: usize> AsRef<[u8]> for FixedDigest<N> {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl<const N: usize> fmt::Display for FixedDigest<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in &self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl<const N: usize> fmt::Debug for FixedDigest<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("0x")?;
        fmt::Display::fmt(self, f)
    }
}

impl<const N: usize> Digest for FixedDigest<N> {
    const LEN: usize = N;
}

/// Streaming domain-agnostic cryptographic hash function.
///
/// Implementations whose [`Self::Digest`] length disagrees with [`Self::ALGORITHM_ID`] fail to
/// compile on [`Self::hash`] and [`Self::hash_slices`]:
/// ```compile_fail
/// use base_common_crypto::{FixedDigest, HashAlgorithmId, Hasher};
/// #[derive(Default, Clone, Debug)] struct Bad;
/// impl Hasher for Bad {
///     type Digest = FixedDigest<32>;
///     const ALGORITHM_ID: HashAlgorithmId = HashAlgorithmId::Sha512;
///     fn update(&mut self, _: &[u8]) {}
///     fn finalize(self) -> Self::Digest { FixedDigest::ZERO }
/// }
/// let _ = Bad::hash(b"x");
/// ```
pub trait Hasher: Default + Clone + fmt::Debug + Send + Sync + 'static {
    /// Fixed-width digest emitted by [`Self::finalize`].
    type Digest: Digest;

    /// Explicit identifier for the hash algorithm implemented by this type.
    const ALGORITHM_ID: HashAlgorithmId;

    /// Absorbs additional input bytes into the hash state.
    fn update(&mut self, bytes: &[u8]);

    /// Consumes the hash state and emits the final digest.
    fn finalize(self) -> Self::Digest;

    /// Computes the one-shot digest of a single byte slice.
    fn hash(bytes: &[u8]) -> Self::Digest {
        const { assert!(<Self::Digest as Digest>::LEN == Self::ALGORITHM_ID.digest_len()) };
        let mut hasher = Self::default();
        hasher.update(bytes);
        hasher.finalize()
    }

    /// Computes the digest over a sequence of byte slices without concatenation.
    fn hash_slices(slices: &[&[u8]]) -> Self::Digest {
        const { assert!(<Self::Digest as Digest>::LEN == Self::ALGORITHM_ID.digest_len()) };
        let mut hasher = Self::default();
        for slice in slices {
            hasher.update(slice);
        }
        hasher.finalize()
    }
}

/// Type whose full serialized representation has a unique cryptographic [`Digest`].
pub trait Digestible {
    /// Canonical digest type emitted for this value.
    type Digest: Digest;

    /// Computes the full-content digest using the type's protocol-defined hash algorithm.
    fn digest(&self) -> Self::Digest;
}

/// Type with a canonical protocol commitment distinct from its full [`Digestible`] hash.
pub trait Committable {
    /// Canonical commitment digest type emitted for this value.
    type Commitment: Digest;

    /// Computes the canonical protocol commitment using the type's protocol-defined algorithm.
    fn commitment(&self) -> Self::Commitment;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default, Clone, Debug)]
    struct CountingHasher([u8; 32], usize);

    impl Hasher for CountingHasher {
        type Digest = FixedDigest<32>;
        const ALGORITHM_ID: HashAlgorithmId = HashAlgorithmId::Sha256;

        fn update(&mut self, bytes: &[u8]) {
            for &b in bytes {
                self.0[self.1 % 32] = self.0[self.1 % 32].wrapping_add(b).rotate_left(3);
                self.1 += 1;
            }
        }

        fn finalize(self) -> Self::Digest {
            FixedDigest::new(self.0)
        }
    }

    #[test]
    fn algorithm_id_roundtrip_and_lengths() {
        for (alg, wire, len) in [
            (HashAlgorithmId::Keccak256, 0x01, 32),
            (HashAlgorithmId::Sha256, 0x02, 32),
            (HashAlgorithmId::Sha384, 0x03, 48),
            (HashAlgorithmId::Sha512, 0x04, 64),
            (HashAlgorithmId::Blake3, 0x05, 32),
        ] {
            assert_eq!(alg.as_u8(), wire);
            assert_eq!(HashAlgorithmId::from_u8(wire), Some(alg));
            assert_eq!(alg.digest_len(), len);
        }
        assert_eq!(HashAlgorithmId::from_u8(0x00), None);
        assert_eq!(HashAlgorithmId::from_u8(0xff), None);
    }

    #[test]
    fn streaming_and_sliced_hashing_match_one_shot() {
        let one_shot = CountingHasher::hash(b"base-modular-crypto");
        let sliced = CountingHasher::hash_slices(&[b"base-", b"modular-", b"crypto"]);
        let mut streaming = CountingHasher::default();
        streaming.update(b"base-modular");
        streaming.update(b"-crypto");
        assert_eq!(one_shot, sliced);
        assert_eq!(one_shot, streaming.finalize());
        assert_eq!(<FixedDigest<32> as Digest>::LEN, 32);
    }
}
