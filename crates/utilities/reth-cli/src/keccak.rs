//! Global Keccak-256 cache initialization utilities.

/// Default number of entries in the global Keccak-256 cache (524,288 entries, ~64 `MiB`).
///
/// Raises the cache from `alloy-primitives`'s 131,072-entry (~16 `MiB`) default to
/// improve hit rates across block execution and trie hashing.
pub const KECCAK_CACHE_ENTRIES: usize = 1 << 19;

/// Minimum supported entry count for `alloy-primitives`'s `fixed-cache`-backed Keccak cache.
pub const MIN_KECCAK_CACHE_ENTRIES: usize = 4;

/// Environment variable overriding the global Keccak-256 cache entry count.
///
/// When set to a non-empty value, must parse as a power of two at least
/// [`MIN_KECCAK_CACHE_ENTRIES`] (for example `131072`, `524288`, or `1048576`).
pub const KECCAK_CACHE_ENTRIES_ENV: &str = "BASE_KECCAK_CACHE_ENTRIES";

/// Global Keccak-256 cache initialization for Base execution layer binaries.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct KeccakCache;

impl KeccakCache {
    /// Parses a [`KECCAK_CACHE_ENTRIES_ENV`] value into a validated cache entry count.
    ///
    /// Returns [`KECCAK_CACHE_ENTRIES`] when `raw` is `None` or blank. Rejects values
    /// that do not parse as a power of two at least [`MIN_KECCAK_CACHE_ENTRIES`], as
    /// required by `fixed-cache`.
    pub fn parse_entries(raw: Option<&str>) -> Result<usize, String> {
        let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(KECCAK_CACHE_ENTRIES);
        };

        let entries = trimmed.parse::<usize>().map_err(|err| {
            format!(
                "invalid {KECCAK_CACHE_ENTRIES_ENV}={trimmed:?}: {err} (expected a power of two >= {MIN_KECCAK_CACHE_ENTRIES})"
            )
        })?;

        if entries < MIN_KECCAK_CACHE_ENTRIES || !entries.is_power_of_two() {
            return Err(format!(
                "invalid {KECCAK_CACHE_ENTRIES_ENV}={entries}: must be a power of two >= {MIN_KECCAK_CACHE_ENTRIES}"
            ));
        }

        Ok(entries)
    }

    /// Reads the configured entry count from [`KECCAK_CACHE_ENTRIES_ENV`], falling back
    /// to [`KECCAK_CACHE_ENTRIES`] when unset or empty.
    ///
    /// ### Panics
    ///
    /// Panics if [`KECCAK_CACHE_ENTRIES_ENV`] is set to an invalid value or a value that is
    /// not a power of two at least [`MIN_KECCAK_CACHE_ENTRIES`].
    pub fn configured_entries() -> usize {
        match std::env::var(KECCAK_CACHE_ENTRIES_ENV) {
            Ok(raw) => Self::parse_entries(Some(&raw)).unwrap_or_else(|err| panic!("{err}")),
            Err(std::env::VarError::NotPresent) => KECCAK_CACHE_ENTRIES,
            Err(std::env::VarError::NotUnicode(_)) => {
                panic!("{KECCAK_CACHE_ENTRIES_ENV} must be valid UTF-8")
            }
        }
    }

    /// Initializes `alloy-primitives`'s global Keccak-256 cache using
    /// [`KECCAK_CACHE_ENTRIES_ENV`] (defaulting to [`KECCAK_CACHE_ENTRIES`]) when the
    /// `keccak-cache-global` feature is enabled.
    ///
    /// Must be called before the first `keccak256` call in the process. No-op when the
    /// `keccak-cache-global` feature is disabled (still validates [`KECCAK_CACHE_ENTRIES_ENV`]).
    ///
    /// ### Panics
    ///
    /// Panics if [`KECCAK_CACHE_ENTRIES_ENV`] is invalid or if the `keccak-cache-global`
    /// feature is enabled and the global cache was already initialized.
    pub fn init_keccak_cache() {
        let entries = Self::configured_entries();
        #[cfg(feature = "keccak-cache-global")]
        assert!(
            alloy_primitives::utils::init_keccak_cache(entries),
            "failed to initialize global keccak cache: already initialized"
        );
        #[cfg(not(feature = "keccak-cache-global"))]
        let _ = entries;
    }
}

/// Initializes `alloy-primitives`'s global Keccak-256 cache with Base's configured entry count.
///
/// Reads [`KECCAK_CACHE_ENTRIES_ENV`] when set, falling back to [`KECCAK_CACHE_ENTRIES`].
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
    fn parse_entries_defaults_when_unset_or_blank() {
        assert_eq!(KeccakCache::parse_entries(None), Ok(KECCAK_CACHE_ENTRIES));
        assert_eq!(KeccakCache::parse_entries(Some("")), Ok(KECCAK_CACHE_ENTRIES));
        assert_eq!(KeccakCache::parse_entries(Some("   ")), Ok(KECCAK_CACHE_ENTRIES));
    }

    #[test]
    fn parse_entries_accepts_powers_of_two() {
        assert_eq!(KeccakCache::parse_entries(Some("4")), Ok(4));
        assert_eq!(KeccakCache::parse_entries(Some("131072")), Ok(131_072));
        assert_eq!(KeccakCache::parse_entries(Some(" 1048576 ")), Ok(1_048_576));
    }

    #[test]
    fn parse_entries_rejects_invalid_too_small_and_non_powers_of_two() {
        assert!(KeccakCache::parse_entries(Some("0")).is_err());
        assert!(KeccakCache::parse_entries(Some("1")).is_err());
        assert!(KeccakCache::parse_entries(Some("2")).is_err());
        assert!(KeccakCache::parse_entries(Some("100")).is_err());
        assert!(KeccakCache::parse_entries(Some("-1")).is_err());
        assert!(KeccakCache::parse_entries(Some("abc")).is_err());
    }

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
