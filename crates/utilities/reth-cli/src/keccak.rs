//! Global Keccak-256 cache initialization utilities.

/// Number of entries in the global Keccak-256 cache (524,288 entries, ~64 `MiB`).
///
/// Raises the cache from `alloy-primitives`'s 131,072-entry (~16 `MiB`) default to
/// improve hit rates across block execution and trie hashing.
pub const KECCAK_CACHE_ENTRIES: usize = 1 << 19;

/// Global Keccak-256 cache initialization for Base execution layer binaries.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct KeccakCache;

impl KeccakCache {
    /// Initializes `alloy-primitives`'s global Keccak-256 cache to [`KECCAK_CACHE_ENTRIES`]
    /// entries when the `keccak-cache-global` feature is enabled.
    ///
    /// Must be called before the first `keccak256` call in the process. No-op when the
    /// `keccak-cache-global` feature is disabled.
    ///
    /// ### Panics
    ///
    /// Panics if the `keccak-cache-global` feature is enabled and the global cache was already
    /// initialized.
    pub fn init_keccak_cache() {
        #[cfg(feature = "keccak-cache-global")]
        assert!(
            alloy_primitives::utils::init_keccak_cache(KECCAK_CACHE_ENTRIES),
            "failed to initialize global keccak cache: already initialized"
        );
    }
}

/// Initializes `alloy-primitives`'s global Keccak-256 cache with Base's default entry count.
///
/// Use this at the start of execution layer binaries (`base`, `base-builder`, `base-reth-node`)
/// before any hashing occurs.
#[macro_export]
macro_rules! init_keccak_cache {
    () => {
        $crate::KeccakCache::init_keccak_cache()
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(feature = "keccak-cache-global")]
    fn initializes_keccak_cache_once() {
        KeccakCache::init_keccak_cache();
        assert!(std::panic::catch_unwind(KeccakCache::init_keccak_cache).is_err());
    }

    #[test]
    #[cfg(not(feature = "keccak-cache-global"))]
    fn init_keccak_cache_is_noop_without_feature() {
        KeccakCache::init_keccak_cache();
        KeccakCache::init_keccak_cache();
    }
}
