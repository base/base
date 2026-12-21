//! Custom crypto provider for KZG proof verification.

use kzg_rs::{Bytes32, Bytes48, KzgProof, get_kzg_settings};
use revm::precompile::{Crypto, PrecompileHalt};
use spin::Once;

/// Custom cryptography provider using `kzg-rs` for KZG proof verification.
///
/// KZG trusted setup settings are lazily initialized and cached on first use via
/// [`get_kzg_settings`].
#[derive(Debug, Default, Clone, Copy)]
pub struct CustomCrypto;

impl CustomCrypto {
    /// Installs [`CustomCrypto`] as the global `revm` crypto provider once.
    pub fn install() {
        static INSTALLED: Once = Once::new();
        INSTALLED.call_once(|| {
            revm::precompile::install_crypto(Self);
        });
    }
}

impl Crypto for CustomCrypto {
    fn verify_kzg_proof(
        &self,
        z: &[u8; 32],
        y: &[u8; 32],
        commitment: &[u8; 48],
        proof: &[u8; 48],
    ) -> Result<(), PrecompileHalt> {
        let z = Bytes32::from_slice(z).map_err(|_| PrecompileHalt::BlobVerifyKzgProofFailed)?;
        let y = Bytes32::from_slice(y).map_err(|_| PrecompileHalt::BlobVerifyKzgProofFailed)?;
        let commitment = Bytes48::from_slice(commitment)
            .map_err(|_| PrecompileHalt::BlobVerifyKzgProofFailed)?;
        let proof =
            Bytes48::from_slice(proof).map_err(|_| PrecompileHalt::BlobVerifyKzgProofFailed)?;

        let kzg_settings = get_kzg_settings();
        let valid = KzgProof::verify_kzg_proof(&commitment, &z, &y, &proof, &kzg_settings)
            .map_err(|_| PrecompileHalt::BlobVerifyKzgProofFailed)?;

        if !valid {
            return Err(PrecompileHalt::BlobVerifyKzgProofFailed);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_is_idempotent() {
        CustomCrypto::install();
        CustomCrypto::install();
    }

    #[test]
    fn verify_kzg_proof_rejects_invalid_proof_with_cached_settings() {
        let crypto = CustomCrypto;
        let result = crypto.verify_kzg_proof(&[0u8; 32], &[0u8; 32], &[0u8; 48], &[0u8; 48]);
        assert_eq!(result, Err(PrecompileHalt::BlobVerifyKzgProofFailed));
    }
}
