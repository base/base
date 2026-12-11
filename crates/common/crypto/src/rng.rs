use core::fmt;

use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::CryptoError;

/// Audited cryptographic randomness source decoupled from concrete `rand` / `getrandom` versions.
///
/// Library crates accept `&mut impl CryptoRngSource` or `&mut dyn CryptoRngSource` instead of
/// importing `rand_08` or mixing incompatible `RngCore` trait versions.
pub trait CryptoRngSource {
    /// Fills `dest` with cryptographically secure random bytes.
    fn fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), CryptoError>;

    /// Generates a fixed-size random byte array.
    fn fill_array<const N: usize>(&mut self) -> Result<[u8; N], CryptoError>
    where
        Self: Sized,
    {
        let mut buf = [0u8; N];
        self.fill_bytes(&mut buf)?;
        Ok(buf)
    }

    /// Generates a random `u64` from eight bytes decoded in little-endian order.
    fn next_u64(&mut self) -> Result<u64, CryptoError> {
        let mut buf = [0u8; 8];
        self.fill_bytes(&mut buf)?;
        Ok(u64::from_le_bytes(buf))
    }

    /// Generates a random `u32` from four bytes decoded in little-endian order.
    fn next_u32(&mut self) -> Result<u32, CryptoError> {
        let mut buf = [0u8; 4];
        self.fill_bytes(&mut buf)?;
        Ok(u32::from_le_bytes(buf))
    }
}

/// Fixed-size secret entropy buffer that redacts [`fmt::Debug`] output and zeroizes on drop.
pub struct EntropyBytes<const N: usize>([u8; N]);

impl<const N: usize> EntropyBytes<N> {
    /// Draws `N` secret bytes from `rng`.
    pub fn generate<R: CryptoRngSource + ?Sized>(rng: &mut R) -> Result<Self, CryptoError> {
        let mut out = Self([0u8; N]);
        rng.fill_bytes(&mut out.0)?;
        Ok(out)
    }

    /// Wraps `bytes` in a zeroize-on-drop container; callers must zeroize any prior copy.
    pub const fn from_bytes(bytes: [u8; N]) -> Self {
        Self(bytes)
    }

    /// Borrows the raw secret bytes.
    pub const fn as_bytes(&self) -> &[u8; N] {
        &self.0
    }
}

impl<const N: usize> fmt::Debug for EntropyBytes<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("EntropyBytes(<redacted>)")
    }
}

impl<const N: usize> Zeroize for EntropyBytes<N> {
    fn zeroize(&mut self) {
        self.0.zeroize();
    }
}

impl<const N: usize> Drop for EntropyBytes<N> {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl<const N: usize> ZeroizeOnDrop for EntropyBytes<N> {}

#[cfg(test)]
mod tests {
    use alloc::format;

    use super::*;

    struct SequentialRng(u8);

    impl CryptoRngSource for SequentialRng {
        fn fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), CryptoError> {
            for slot in dest {
                *slot = self.0;
                self.0 = self.0.wrapping_add(1);
            }
            Ok(())
        }
    }

    struct FailingRng;

    impl CryptoRngSource for FailingRng {
        fn fill_bytes(&mut self, _dest: &mut [u8]) -> Result<(), CryptoError> {
            Err(CryptoError::EntropyUnavailable)
        }
    }

    #[test]
    fn generates_bytes_and_primitives_in_little_endian() {
        let mut rng = SequentialRng(1);
        assert_eq!(rng.next_u32(), Ok(u32::from_le_bytes([1, 2, 3, 4])));
        assert_eq!(rng.next_u64(), Ok(u64::from_le_bytes([5, 6, 7, 8, 9, 10, 11, 12])));
        assert_eq!(rng.fill_array::<3>(), Ok([13, 14, 15]));
    }

    #[test]
    fn entropy_bytes_redacts_debug_and_propagates_errors() {
        let mut rng = SequentialRng(0xaa);
        let dyn_rng: &mut dyn CryptoRngSource = &mut rng;
        let secret = EntropyBytes::<4>::generate(dyn_rng).expect("entropy");
        assert_eq!(secret.as_bytes(), &[0xaa, 0xab, 0xac, 0xad]);

        let debug = format!("{secret:?}");
        assert_eq!(debug, "EntropyBytes(<redacted>)");
        assert!(!debug.contains("aa"));

        let mut failing = FailingRng;
        assert_eq!(
            EntropyBytes::<32>::generate(&mut failing).unwrap_err(),
            CryptoError::EntropyUnavailable
        );
    }
}
