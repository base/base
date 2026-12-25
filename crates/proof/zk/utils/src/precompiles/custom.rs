//! Custom crypto provider for zkVM-accelerated precompile operations.

use alloy_primitives::keccak256;
use evm2::{Crypto, PrecompileHalt};
use k256::ecdsa::{RecoveryId, Signature as K256Signature, VerifyingKey as K256VerifyingKey};
use kzg_rs::{Bytes32, Bytes48, KzgProof, KzgSettings};
use p256::{
    EncodedPoint,
    ecdsa::{
        Signature as P256Signature, VerifyingKey as P256VerifyingKey,
        signature::hazmat::PrehashVerifier,
    },
};
use sha2::{Digest, Sha256};

/// Custom cryptography provider routing KZG, SHA-256, secp256k1, and secp256r1 through the
/// SP1-patched crate versions (`sha2 0.10`, `k256 0.13`, `p256 0.13`) and pure-Rust `kzg-rs`.
#[derive(Debug)]
pub struct CustomCrypto {
    kzg_settings: KzgSettings,
}

impl Default for CustomCrypto {
    fn default() -> Self {
        Self { kzg_settings: KzgSettings::load_trusted_setup_file().unwrap() }
    }
}

impl Crypto for CustomCrypto {
    fn sha256(&self, input: &[u8]) -> [u8; 32] {
        Sha256::digest(input).into()
    }

    fn secp256k1_ecrecover(
        &self,
        sig: &[u8; 64],
        mut recid: u8,
        msg: &[u8; 32],
    ) -> Result<[u8; 32], PrecompileHalt> {
        if recid > 1 {
            return Err(PrecompileHalt::Secp256k1RecoverFailed);
        }
        let mut sig =
            K256Signature::from_slice(sig).map_err(|_| PrecompileHalt::Secp256k1RecoverFailed)?;
        if let Some(sig_normalized) = sig.normalize_s() {
            sig = sig_normalized;
            recid ^= 1;
        }
        let recid = RecoveryId::from_byte(recid).ok_or(PrecompileHalt::Secp256k1RecoverFailed)?;
        let recovered_key = K256VerifyingKey::recover_from_prehash(msg, &sig, recid)
            .map_err(|_| PrecompileHalt::Secp256k1RecoverFailed)?;
        let mut hash = keccak256(&recovered_key.to_encoded_point(false).as_bytes()[1..]);
        hash[..12].fill(0);
        Ok(hash.0)
    }

    fn secp256r1_verify_signature(&self, msg: &[u8; 32], sig: &[u8; 64], pk: &[u8; 64]) -> bool {
        let Ok(signature) = P256Signature::from_slice(sig) else {
            return false;
        };
        let encoded_point = EncodedPoint::from_untagged_bytes(&(*pk).into());
        let Ok(public_key) = P256VerifyingKey::from_encoded_point(&encoded_point) else {
            return false;
        };
        public_key.verify_prehash(msg, &signature).is_ok()
    }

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

        let valid = KzgProof::verify_kzg_proof(&commitment, &z, &y, &proof, &self.kzg_settings)
            .map_err(|_| PrecompileHalt::BlobVerifyKzgProofFailed)?;

        if !valid {
            return Err(PrecompileHalt::BlobVerifyKzgProofFailed);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{Bytes, hex::FromHex};

    use super::*;

    #[test]
    fn custom_crypto_sha256_matches_standard_vector() {
        let crypto = CustomCrypto::default();
        let expected = <[u8; 32]>::from_hex(
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        )
        .unwrap();
        assert_eq!(crypto.sha256(b"abc"), expected);
    }

    #[test]
    fn custom_crypto_secp256k1_ecrecover_matches_default_crypto() {
        let crypto = CustomCrypto::default();
        let default = evm2::precompiles::DefaultCrypto::new();
        let msg = <[u8; 32]>::from_hex(
            "47173285a8d7341e5e972fc677286384f802f8ef42a5ec5f03bbfa254cb01fad",
        )
        .unwrap();
        let sig = <[u8; 64]>::from_hex(
            "650acf9d3f5f0a2c799776a1250355d8e405d738fa5097835e7c24ebe795deb4\
             7752e3a4207c4996e35c1e0e088f865d91870c26402689087330743f098e6426",
        )
        .unwrap();

        assert_eq!(
            crypto.secp256k1_ecrecover(&sig, 0, &msg).unwrap(),
            default.secp256k1_ecrecover(&sig, 0, &msg).unwrap(),
        );
        assert!(crypto.secp256k1_ecrecover(&[0u8; 64], 0, &msg).is_err());

        // High-S signature (`s' = n - s`) exercises `normalize_s()` and `recid ^= 1`.
        let secp256k1_n = alloy_primitives::U256::from_be_bytes(
            <[u8; 32]>::from_hex(
                "fffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141",
            )
            .unwrap(),
        );
        let s = alloy_primitives::U256::from_be_slice(&sig[32..]);
        let high_s = (secp256k1_n - s).to_be_bytes::<32>();
        let mut high_s_sig = sig;
        high_s_sig[32..].copy_from_slice(&high_s);
        assert_eq!(
            crypto.secp256k1_ecrecover(&high_s_sig, 1, &msg),
            default.secp256k1_ecrecover(&high_s_sig, 1, &msg),
        );
        assert_eq!(
            crypto.secp256k1_ecrecover(&high_s_sig, 1, &msg).unwrap(),
            crypto.secp256k1_ecrecover(&sig, 0, &msg).unwrap(),
        );

        // `recid >= 2` is out of range for Ethereum ecrecover (`v ∈ {27, 28}` → `recid ∈ {0, 1}`).
        for recid in [2u8, 3, 27, 255] {
            assert!(crypto.secp256k1_ecrecover(&sig, recid, &msg).is_err(), "recid={recid}");
        }
    }

    #[test]
    fn custom_crypto_secp256r1_verify_matches_rip7212_vector() {
        let crypto = CustomCrypto::default();
        let default = evm2::precompiles::DefaultCrypto::new();
        // Vector from daimo-eth/p256-verifier
        let input = Bytes::from_hex(
            "4cee90eb86eaa050036147a12d49004b6b9c72bd725d39d4785011fe190f0b4d\
             a73bd4903f0ce3b639bbbf6e8e80d16931ff4bcf5993d58468e8fb19086e8cac\
             36dbcd03009df8c59286b162af3bd7fcc0450c9aa81be5d10d312af6c66b1d60\
             4aebd3099c618202fcfe16ae7770b0c49ab5eadf74b754204a3bb6060e44eff3\
             7618b065f9832de4ca6ca971a7a1adc826d0f7c00181a5fb2ddf79ae00b4e10e",
        )
        .unwrap();
        let msg: [u8; 32] = input[..32].try_into().unwrap();
        let sig: [u8; 64] = input[32..96].try_into().unwrap();
        let pk: [u8; 64] = input[96..160].try_into().unwrap();

        assert!(crypto.secp256r1_verify_signature(&msg, &sig, &pk));
        assert_eq!(
            crypto.secp256r1_verify_signature(&msg, &sig, &pk),
            default.secp256r1_verify_signature(&msg, &sig, &pk),
        );

        // High-S signature (`s' = n - s`) is accepted under RIP-7212 / EIP-7951.
        let p256_n = alloy_primitives::U256::from_be_bytes(
            <[u8; 32]>::from_hex(
                "ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551",
            )
            .unwrap(),
        );
        let s = alloy_primitives::U256::from_be_slice(&sig[32..]);
        let high_s = (p256_n - s).to_be_bytes::<32>();
        let mut high_s_sig = sig;
        high_s_sig[32..].copy_from_slice(&high_s);
        assert!(crypto.secp256r1_verify_signature(&msg, &high_s_sig, &pk));
        assert_eq!(
            crypto.secp256r1_verify_signature(&msg, &high_s_sig, &pk),
            default.secp256r1_verify_signature(&msg, &high_s_sig, &pk),
        );

        // Identity point `(0, 0)` must be rejected, matching `DefaultCrypto`.
        let identity = [0u8; 64];
        assert!(!crypto.secp256r1_verify_signature(&msg, &sig, &identity));
        assert_eq!(
            crypto.secp256r1_verify_signature(&msg, &sig, &identity),
            default.secp256r1_verify_signature(&msg, &sig, &identity),
        );

        let mut wrong_msg = msg;
        wrong_msg[0] ^= 0x01;
        assert!(!crypto.secp256r1_verify_signature(&wrong_msg, &sig, &pk));
    }
}
