//! Deterministic keys and pseudo-random words derived from the benchmark seed.

use alloy_primitives::{Address, B256, keccak256};
use alloy_signer_local::PrivateKeySigner;
use rayon::prelude::*;

/// Account families that receive independent key streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum KeyRole {
    /// Senders of the initially loaded validity transactions.
    Validity = 1,
    /// Senders of the ordinary traffic stream.
    Ordinary = 2,
    /// Senders of churn inserts.
    Churn = 3,
    /// Balance-gate accounts, which send their surplus away to close a gate.
    Gate = 4,
    /// The account that opens and closes gates.
    Flipper = 5,
}

/// Domain tags for [`SeedStream::word`], so independent decisions never share a draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DrawTag {
    /// Eligibility class.
    Class = 1,
    /// Gate within a class.
    Gate = 2,
    /// Predicate count under `--predicates mixed`.
    PredicateCount = 3,
    /// Shared filler location.
    Location = 4,
    /// Priority fee.
    PriorityFee = 5,
    /// Deadline spread.
    Deadline = 6,
    /// Calldata contents.
    Calldata = 7,
    /// Address derivation for diverse filler locations and watched accounts.
    Address = 8,
    /// Churn target choice.
    Churn = 9,
    /// Ordinary transaction shape.
    Ordinary = 10,
}

/// Deterministic randomness and key derivation from one seed.
///
/// Key `i` of a role is the first valid secp256k1 scalar among
/// `keccak256(seed || role || i || attempt)` for `attempt = 0, 1, ...`, so invalid scalars are
/// skipped without shifting any other key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeedStream {
    seed: u64,
}

impl SeedStream {
    /// Creates a stream for `seed`.
    pub const fn new(seed: u64) -> Self {
        Self { seed }
    }

    /// Returns the 32-byte hash for `(tag, a, b)`.
    pub fn hash(&self, tag: u8, a: u64, b: u64) -> B256 {
        let mut input = [0u8; 25];
        input[..8].copy_from_slice(&self.seed.to_be_bytes());
        input[8] = tag;
        input[9..17].copy_from_slice(&a.to_be_bytes());
        input[17..25].copy_from_slice(&b.to_be_bytes());
        keccak256(input)
    }

    /// Returns a uniformly distributed word for `(tag, a, b)`.
    pub fn word(&self, tag: DrawTag, a: u64, b: u64) -> u64 {
        let hash = self.hash(tag as u8, a, b);
        u64::from_be_bytes(hash[..8].try_into().expect("8-byte prefix"))
    }

    /// Returns a value uniformly distributed in `[0, 1)` for `(tag, a, b)`.
    pub fn unit(&self, tag: DrawTag, a: u64, b: u64) -> f64 {
        (self.word(tag, a, b) >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Returns a deterministic address that no generated key controls.
    pub fn address(&self, a: u64, b: u64) -> Address {
        Address::from_word(self.hash(DrawTag::Address as u8, a, b))
    }

    /// Returns signer `index` of `role`.
    pub fn signer(&self, role: KeyRole, index: u64) -> PrivateKeySigner {
        let mut attempt = 0u64;
        loop {
            let mut input = [0u8; 33];
            input[..8].copy_from_slice(&self.seed.to_be_bytes());
            input[8] = role as u8;
            input[9..17].copy_from_slice(&index.to_be_bytes());
            input[17..25].copy_from_slice(&attempt.to_be_bytes());
            input[25..].copy_from_slice(b"validity");
            if let Ok(signer) = PrivateKeySigner::from_bytes(&keccak256(input)) {
                return signer;
            }
            attempt += 1;
        }
    }

    /// Returns signers `0..count` of `role`, derived in parallel.
    pub fn signers(&self, role: KeyRole, count: usize) -> Vec<PrivateKeySigner> {
        (0..count as u64).into_par_iter().map(|index| self.signer(role, index)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_depend_on_seed_role_and_index_only() {
        let stream = SeedStream::new(7);
        assert_eq!(
            stream.signer(KeyRole::Validity, 3).address(),
            SeedStream::new(7).signer(KeyRole::Validity, 3).address()
        );
        assert_ne!(
            stream.signer(KeyRole::Validity, 3).address(),
            stream.signer(KeyRole::Validity, 4).address()
        );
        assert_ne!(
            stream.signer(KeyRole::Validity, 3).address(),
            stream.signer(KeyRole::Ordinary, 3).address()
        );
        assert_ne!(
            stream.signer(KeyRole::Validity, 3).address(),
            SeedStream::new(8).signer(KeyRole::Validity, 3).address()
        );
        let parallel = stream.signers(KeyRole::Churn, 4);
        assert_eq!(parallel[2].address(), stream.signer(KeyRole::Churn, 2).address());
    }

    #[test]
    fn unit_draws_stay_in_range() {
        let stream = SeedStream::new(1);
        assert!((0..1000).all(|i| (0.0..1.0).contains(&stream.unit(DrawTag::Class, i, 0))));
    }
}
