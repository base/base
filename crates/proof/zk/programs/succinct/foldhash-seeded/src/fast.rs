//! The foldhash implementation optimized for speed, keyed by an explicitly installed global seed.
//
// `FoldHasher` is adapted from `orlp/foldhash` v0.2.0
// (commit 8f878c636fda9c9e93384824ea45e06d03f009f5, Zlib license; see ../LICENSE).

use std::{
    hash::{BuildHasher, Hasher},
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::core::{SharedSeed, folded_multiply, hash_bytes_long, hash_bytes_short, rotate_right};

static SHARED_SEED: OnceLock<SharedSeed> = OnceLock::new();

/// Counts builders so each gets its own per-hasher seed. `hashbrown` goes quadratic when one table
/// is filled in another's iteration order under the same seed.
static PER_HASHER_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Random nonzero salt for deriving per-hasher seeds. Unsalted (`0`), counter `0` would produce
/// `per_hasher_seed = folded_multiply(0, seeds[0]) = 0` for every global seed, collapsing the
/// first two 64-bit limbs of any key whose first word is zero.
const PER_HASHER_SALT: u64 = 0x812f_5a88_c308_1b20;

/// A [`Hasher`] instance implementing foldhash, optimized for speed.
#[derive(Clone, Debug)]
pub struct FoldHasher<'a> {
    accumulator: u64,
    sponge: u128,
    sponge_len: u8,
    seeds: &'a [u64; 6],
}

impl<'a> FoldHasher<'a> {
    /// Initializes this [`FoldHasher`] with the given per-hasher seed and [`SharedSeed`].
    #[inline]
    pub const fn with_seed(per_hasher_seed: u64, shared_seed: &'a SharedSeed) -> Self {
        Self { accumulator: per_hasher_seed, sponge: 0, sponge_len: 0, seeds: shared_seed.seeds() }
    }

    #[inline(always)]
    fn write_num<T: Into<u128>>(&mut self, x: T) {
        let bits: usize = 8 * core::mem::size_of::<T>();
        if self.sponge_len as usize + bits > 128 {
            let lo = self.sponge as u64;
            let hi = (self.sponge >> 64) as u64;
            self.accumulator = folded_multiply(lo ^ self.accumulator, hi ^ self.seeds[0]);
            self.sponge = x.into();
            self.sponge_len = bits as u8;
        } else {
            self.sponge |= x.into() << self.sponge_len;
            self.sponge_len += bits as u8;
        }
    }
}

impl Hasher for FoldHasher<'_> {
    #[inline(always)]
    fn write(&mut self, bytes: &[u8]) {
        let len = bytes.len();
        self.accumulator = rotate_right(self.accumulator, len as u32);
        if len <= 16 {
            self.accumulator = hash_bytes_short(bytes, self.accumulator, self.seeds);
        } else {
            // SAFETY: checked that length is > 16 bytes.
            self.accumulator = unsafe { hash_bytes_long(bytes, self.accumulator, self.seeds) };
        }
    }

    #[inline(always)]
    fn write_u8(&mut self, i: u8) {
        self.write_num(i);
    }

    #[inline(always)]
    fn write_u16(&mut self, i: u16) {
        self.write_num(i);
    }

    #[inline(always)]
    fn write_u32(&mut self, i: u32) {
        self.write_num(i);
    }

    #[inline(always)]
    fn write_u64(&mut self, i: u64) {
        self.write_num(i);
    }

    #[inline(always)]
    fn write_u128(&mut self, i: u128) {
        let lo = i as u64;
        let hi = (i >> 64) as u64;
        self.accumulator = folded_multiply(lo ^ self.accumulator, hi ^ self.seeds[0]);
    }

    #[inline(always)]
    fn write_usize(&mut self, i: usize) {
        #[cfg(target_pointer_width = "32")]
        self.write_num(i as u32);
        #[cfg(target_pointer_width = "64")]
        self.write_num(i as u64);
    }

    #[inline(always)]
    fn finish(&self) -> u64 {
        if self.sponge_len > 0 {
            let lo = self.sponge as u64;
            let hi = (self.sponge >> 64) as u64;
            folded_multiply(lo ^ self.accumulator, hi ^ self.seeds[0])
        } else {
            self.accumulator
        }
    }
}

/// Builds [`FoldHasher`]s keyed by the installed global seed and a per-builder seed.
#[derive(Clone, Copy, Debug)]
pub struct RandomState {
    per_hasher_seed: u64,
    shared_seed: &'static SharedSeed,
}

impl RandomState {
    /// Installs the global seed that keys every [`RandomState`]. Must be called once, before any
    /// hash map is created.
    ///
    /// # Panics
    ///
    /// Panics if a seed is already installed.
    pub fn install_global_seed(seed: u64) {
        assert!(
            SHARED_SEED.set(SharedSeed::from_u64(seed)).is_ok(),
            "foldhash: global hash seed already installed"
        );
    }

    fn derive_per_hasher_seed(shared_seed: &SharedSeed, counter: u64) -> u64 {
        let mut hasher = FoldHasher::with_seed(PER_HASHER_SALT, shared_seed);
        hasher.write_u64(counter);
        hasher.finish()
    }
}

impl Default for RandomState {
    fn default() -> Self {
        let shared_seed = SHARED_SEED.get().expect(
            "foldhash: global hash seed not installed; the guest must call \
             RandomState::install_global_seed before creating a hash map",
        );
        let counter = PER_HASHER_COUNTER.fetch_add(1, Ordering::Relaxed);
        Self { per_hasher_seed: Self::derive_per_hasher_seed(shared_seed, counter), shared_seed }
    }
}

impl BuildHasher for RandomState {
    type Hasher = FoldHasher<'static>;

    #[inline(always)]
    fn build_hasher(&self) -> Self::Hasher {
        FoldHasher::with_seed(self.per_hasher_seed, self.shared_seed)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashSet,
        hash::{BuildHasher, Hasher},
        panic::{AssertUnwindSafe, catch_unwind},
    };

    use super::{FoldHasher, RandomState};
    use crate::SharedSeed;

    /// Hashes four 64-bit limbs directly without a length prefix, matching how
    /// `alloy-primitives`'s `FbBuildHasher<32>` hashes `U256` storage keys.
    fn hash_u256_limbs(mut hasher: FoldHasher<'_>, limbs: [u64; 4]) -> u64 {
        for word in limbs {
            hasher.write_u64(word);
        }
        hasher.finish()
    }

    #[test]
    fn different_global_seeds_break_precomputed_collisions() {
        let seed_a = SharedSeed::from_u64(0x1111_2222_3333_4444);
        let seed_b = SharedSeed::from_u64(0x5555_6666_7777_8888);

        let per_a = RandomState::derive_per_hasher_seed(&seed_a, 0);
        let per_b = RandomState::derive_per_hasher_seed(&seed_b, 0);
        assert_ne!(per_a, per_b);

        let key = [1u64, 2, 3, 4];
        assert_ne!(
            hash_u256_limbs(FoldHasher::with_seed(per_a, &seed_a), key),
            hash_u256_limbs(FoldHasher::with_seed(per_b, &seed_b), key),
        );

        // Keys whose top limb equals `seed_a.seeds()[0]` all collide to 0 under `seed_a`...
        let poison_top = seed_a.seeds()[0];
        let crafted_keys = [
            [0, 0, 0, poison_top],
            [1, 0, 0, poison_top],
            [2, 0, 0, poison_top],
            [3, 4, 5, poison_top],
        ];
        for limbs in crafted_keys {
            assert_eq!(hash_u256_limbs(FoldHasher::with_seed(per_a, &seed_a), limbs), 0);
        }

        // ...but do not collapse to 0 or collide with one another under `seed_b`.
        let hashes_b: HashSet<u64> = crafted_keys
            .into_iter()
            .map(|limbs| hash_u256_limbs(FoldHasher::with_seed(per_b, &seed_b), limbs))
            .collect();
        assert!(!hashes_b.contains(&0));
        assert_eq!(hashes_b.len(), crafted_keys.len());
    }

    #[test]
    fn per_hasher_salt_prevents_first_builder_collisions() {
        for raw_seed in [0u64, 1, 0xdead_beef_cafe_babe, u64::MAX - 1] {
            let shared = SharedSeed::from_u64(raw_seed);
            let per_zero = RandomState::derive_per_hasher_seed(&shared, 0);
            assert_ne!(per_zero, 0, "counter 0 must not derive a zero per-hasher seed");

            // If PER_HASHER_SALT were 0, `per_zero` would be 0 and `[0, c1, c2, c3]` would
            // ignore `c1` completely (yielding identical hashes for any two `c1` values).
            assert_ne!(
                hash_u256_limbs(FoldHasher::with_seed(per_zero, &shared), [0, 1, 2, 3]),
                hash_u256_limbs(FoldHasher::with_seed(per_zero, &shared), [0, 999, 2, 3]),
            );

            // Zero-word and swapped-word 256-bit keys must all hash distinctly on builder 0.
            let keys = [
                [0, 0, 0, 0],
                [1, 0, 0, 0],
                [0, 1, 0, 0],
                [0, 0, 1, 0],
                [0, 0, 0, 1],
                [1, 2, 3, 4],
                [4, 3, 2, 1],
                [2, 1, 4, 3],
            ];
            let hashes: HashSet<u64> = keys
                .into_iter()
                .map(|limbs| hash_u256_limbs(FoldHasher::with_seed(per_zero, &shared), limbs))
                .collect();
            assert_eq!(hashes.len(), keys.len());
        }
    }

    #[test]
    fn global_seed_install_lifecycle() {
        const INSTALLED_SEED: u64 = 0x5eed_cafe_1234_5678;
        RandomState::install_global_seed(INSTALLED_SEED);

        // Builder 0 (counter 0) uses the nonzero salt so zero-first-word keys do not collide.
        let builder_0 = RandomState::default();
        assert_ne!(
            hash_u256_limbs(builder_0.build_hasher(), [0, 1, 2, 3]),
            hash_u256_limbs(builder_0.build_hasher(), [0, 999, 2, 3]),
        );

        // Distinct builders hash the same key differently.
        let builder_1 = RandomState::default();
        let key = [1u64, 2, 3, 4];
        assert_ne!(builder_0.hash_one(key), builder_1.hash_one(key));

        // Prove `install_global_seed` actually installed `INSTALLED_SEED` (and not a constant
        // like 0): keys targeting seed 0 do not collapse to 0, while keys targeting
        // `INSTALLED_SEED` match its exact `seeds[0]` zero-factor behavior.
        let zero_poison = SharedSeed::from_u64(0).seeds()[0];
        let zero_targeted_hashes: HashSet<u64> = [0u64, 1, 2, 3]
            .into_iter()
            .map(|i| hash_u256_limbs(builder_0.build_hasher(), [i, 0, 0, zero_poison]))
            .collect();
        assert!(!zero_targeted_hashes.contains(&0));
        assert_eq!(zero_targeted_hashes.len(), 4);

        let installed_poison = SharedSeed::from_u64(INSTALLED_SEED).seeds()[0];
        assert_eq!(hash_u256_limbs(builder_0.build_hasher(), [7, 8, 9, installed_poison]), 0);

        // Re-installing the global seed must panic.
        let err = catch_unwind(AssertUnwindSafe(|| {
            RandomState::install_global_seed(0x9999);
        }))
        .expect_err("second install_global_seed must panic");
        let msg = err
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| err.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("");
        assert!(msg.contains("global hash seed already installed"), "unexpected panic: {msg}");
    }
}
