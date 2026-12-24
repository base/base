use p384::ecdsa::{Signature, VerifyingKey, signature::Verifier};
use sha2::{Digest, Sha256};

use crate::{AttestationDocument, CertChain, NitroCose, Result, VerifierError};

/// SHA-256 fingerprint of the pinned AWS Nitro Enclaves Root CA certificate (DER).
///
/// Matches the official AWS Nitro Enclaves root certificate fingerprint:
/// <https://docs.aws.amazon.com/enclaves/latest/user/verify-root.html>
pub const AWS_NITRO_ROOT_CERT_SHA256: [u8; 32] = [
    0x64, 0x1a, 0x03, 0x21, 0xa3, 0xe2, 0x44, 0xef, 0xe4, 0x56, 0x46, 0x31, 0x95, 0xd6, 0x06, 0x31,
    0x7e, 0xd7, 0xcd, 0xcc, 0x3c, 0x17, 0x56, 0xe0, 0x98, 0x93, 0xf3, 0xc6, 0x8f, 0x79, 0xbb, 0x5b,
];

/// Validates the contents of a Nitro attestation document.
#[derive(Debug)]
pub struct AttestationVerifier;

impl AttestationVerifier {
    /// Verifies a raw `COSE_Sign1` AWS Nitro Enclave attestation document against
    /// the pinned AWS Nitro Root CA ([`AWS_NITRO_ROOT_CERT_SHA256`]).
    ///
    /// Performs fail-closed verification:
    /// 1. Strict `COSE_Sign1` envelope and CBOR payload structure validation.
    /// 2. `AttestationDocument` deserialization and content validation (including non-zero PCR0).
    /// 3. Freshness check (`doc.timestamp <= now_ms` and `now_ms - doc.timestamp <= max_age_ms`).
    /// 4. Root certificate pinning (`SHA-256(cabundle[0]) == AWS_NITRO_ROOT_CERT_SHA256`).
    /// 5. Full X.509 certificate chain validation (`cabundle` + leaf `certificate`) at the
    ///    attestation timestamp.
    /// 6. `COSE_Sign1` ES384 signature verification against the leaf certificate's public key.
    pub fn verify_cose_attestation(
        attestation: &[u8],
        now_ms: u64,
        max_age_ms: u64,
    ) -> Result<AttestationDocument> {
        Self::verify_cose_attestation_with_root(
            attestation,
            &AWS_NITRO_ROOT_CERT_SHA256,
            now_ms,
            max_age_ms,
        )
    }

    /// Verifies a raw `COSE_Sign1` AWS Nitro Enclave attestation document against an
    /// explicitly pinned root certificate SHA-256 fingerprint.
    pub fn verify_cose_attestation_with_root(
        attestation: &[u8],
        expected_root_sha256: &[u8; 32],
        now_ms: u64,
        max_age_ms: u64,
    ) -> Result<AttestationDocument> {
        let cose = NitroCose::parse_sign1(attestation)?;
        NitroCose::validate_payload_structure(&cose.payload)?;

        let doc: AttestationDocument = ciborium::de::from_reader(cose.payload.as_slice())
            .map_err(|e| VerifierError::CoseParse(format!("attestation document decode: {e}")))?;
        Self::validate_attestation_content(&doc)?;

        // Freshness check: reject future-dated or expired attestations.
        let age_ms = now_ms.checked_sub(doc.timestamp).ok_or_else(|| {
            VerifierError::ContentValidation(format!(
                "attestation timestamp {} is in the future (now={now_ms})",
                doc.timestamp
            ))
        })?;
        if age_ms > max_age_ms {
            return Err(VerifierError::ContentValidation(format!(
                "attestation is too old (age={age_ms}ms, max_age={max_age_ms}ms)"
            )));
        }

        // Pin the root certificate hash before trusting the chain.
        let root_hash: [u8; 32] = Sha256::digest(doc.cabundle[0].as_slice()).into();
        if &root_hash != expected_root_sha256 {
            return Err(VerifierError::CertificateVerification(
                "attestation root certificate SHA-256 does not match pinned root".into(),
            ));
        }

        // Validate the full X.509 chain (root -> intermediates -> leaf) with no trusted prefix.
        let mut certs: Vec<&[u8]> = Vec::with_capacity(doc.cabundle.len() + 1);
        certs.extend(doc.cabundle.iter().map(|c| c.as_slice()));
        certs.push(doc.certificate.as_slice());
        let chain = CertChain::from_der(&certs)?;
        chain.verify_chain(0, doc.timestamp)?;

        // Verify the COSE_Sign1 ECDSA-SHA384 signature against the verified leaf public key.
        let verifying_key =
            VerifyingKey::from_sec1_bytes(chain.leaf_public_key()?).map_err(|e| {
                VerifierError::SignatureVerification(format!("invalid leaf public key: {e}"))
            })?;
        let signature = Signature::from_slice(&cose.signature).map_err(|e| {
            VerifierError::SignatureVerification(format!("invalid COSE signature: {e}"))
        })?;
        verifying_key.verify(&cose.attestation_tbs, &signature).map_err(|e| {
            VerifierError::SignatureVerification(format!("COSE signature verification failed: {e}"))
        })?;

        Ok(doc)
    }

    /// Validates attestation document content (M-02 / `NitroValidator` checks).
    ///
    /// Per `NitroValidator.sol` reference:
    /// - `module_id` non-empty
    /// - `timestamp` non-zero
    /// - `digest` == `"SHA384"`
    /// - `cabundle` has 1..=32 certificates, each 1..=1024 bytes
    /// - leaf `certificate` is 1..=1024 bytes
    /// - PCR count between 1 and 32, each index 0-31
    /// - PCR0 is present and not all zero (rejects AWS Nitro debug-mode attestations)
    /// - `public_key`: null or 1-1024 bytes (present-but-empty is rejected, matching Solidity)
    /// - `user_data`: null or <= 512 bytes
    /// - `nonce`: null or <= 512 bytes
    ///
    /// PCR duplicate detection requires a raw CBOR walk (maps collapse duplicates);
    /// callers that need that should validate the payload bytes separately.
    pub fn validate_attestation_content(doc: &AttestationDocument) -> Result<()> {
        if doc.module_id.is_empty() {
            return Err(VerifierError::ContentValidation("module_id is empty".into()));
        }

        if doc.timestamp == 0 {
            return Err(VerifierError::ContentValidation("timestamp is zero".into()));
        }

        if doc.digest != "SHA384" {
            return Err(VerifierError::ContentValidation(format!(
                "unsupported digest algorithm: '{}' (expected 'SHA384')",
                doc.digest
            )));
        }

        let cabundle_len = doc.cabundle.len();
        if cabundle_len == 0 || cabundle_len > 32 {
            return Err(VerifierError::ContentValidation(format!(
                "cabundle has {cabundle_len} certificates, must be 1-32"
            )));
        }
        for (i, cert) in doc.cabundle.iter().enumerate() {
            if cert.is_empty() || cert.len() > 1024 {
                return Err(VerifierError::ContentValidation(format!(
                    "cabundle[{i}] length {} out of range (1-1024)",
                    cert.len()
                )));
            }
        }
        if doc.certificate.is_empty() || doc.certificate.len() > 1024 {
            return Err(VerifierError::ContentValidation(format!(
                "certificate length {} out of range (1-1024)",
                doc.certificate.len()
            )));
        }

        // PCR count: 1-32, each index 0-31.
        // PCR sizes are statically enforced as 48 bytes by `ByteArray<48>`.
        let pcr_count = doc.pcrs.len();
        if pcr_count == 0 || pcr_count > 32 {
            return Err(VerifierError::ContentValidation(format!(
                "PCR count {pcr_count} out of range (must be 1-32)"
            )));
        }
        for &index in doc.pcrs.keys() {
            if index > 31 {
                return Err(VerifierError::ContentValidation(format!(
                    "PCR index {index} out of range (must be 0-31)"
                )));
            }
        }
        // Reject missing or all-zero PCR0 (AWS Nitro debug-mode attestations).
        // Checking PCR0 directly is required because a debug enclave can extend
        // user-controlled PCRs (e.g. PCR16) while PCR0 remains all-zero.
        let pcr0 = doc.pcrs.get(&0).ok_or_else(|| {
            VerifierError::ContentValidation("attestation document missing PCR0".into())
        })?;
        if pcr0.iter().all(|&byte| byte == 0) {
            return Err(VerifierError::ContentValidation(
                "PCR0 is all zero (Nitro debug mode)".into(),
            ));
        }

        // Optional field size limits. public_key min=1 means present-but-empty is
        // rejected, matching Solidity where `pubkeyLen == 0` means absent (null).
        if let Some(pk) = &doc.public_key
            && (pk.is_empty() || pk.len() > 1024)
        {
            return Err(VerifierError::ContentValidation(format!(
                "public_key length {} out of range (1-1024)",
                pk.len()
            )));
        }
        if let Some(ud) = &doc.user_data
            && ud.len() > 512
        {
            return Err(VerifierError::ContentValidation(format!(
                "user_data length {} exceeds maximum (512)",
                ud.len()
            )));
        }
        if let Some(n) = &doc.nonce
            && n.len() > 512
        {
            return Err(VerifierError::ContentValidation(format!(
                "nonce length {} exceeds maximum (512)",
                n.len()
            )));
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use rstest::rstest;
    use serde_bytes::{ByteArray, ByteBuf};

    use super::*;

    /// A minimal valid `AttestationDocument` for M-02 unit tests.
    fn valid_doc() -> AttestationDocument {
        let mut pcrs = BTreeMap::new();
        pcrs.insert(0, ByteArray::new([1u8; 48]));
        AttestationDocument {
            module_id: "test-module".into(),
            timestamp: 1_700_000_000_000,
            digest: "SHA384".into(),
            pcrs,
            certificate: ByteBuf::from(vec![0x30]),
            cabundle: vec![ByteBuf::from(vec![0x30])],
            public_key: None,
            user_data: None,
            nonce: None,
        }
    }

    // ── M-02: validate_attestation_content unit tests ───────────────────

    #[rstest]
    fn m02_valid_doc_passes() {
        assert!(AttestationVerifier::validate_attestation_content(&valid_doc()).is_ok());
    }

    #[rstest]
    fn m02_empty_module_id_rejected() {
        let mut doc = valid_doc();
        doc.module_id = String::new();
        let err = AttestationVerifier::validate_attestation_content(&doc).unwrap_err();
        assert!(err.to_string().contains("module_id"));
    }

    #[rstest]
    fn m02_zero_timestamp_rejected() {
        let mut doc = valid_doc();
        doc.timestamp = 0;
        let err = AttestationVerifier::validate_attestation_content(&doc).unwrap_err();
        assert!(err.to_string().contains("timestamp"));
    }

    #[rstest]
    fn m02_wrong_digest_rejected() {
        let mut doc = valid_doc();
        doc.digest = "SHA256".into();
        let err = AttestationVerifier::validate_attestation_content(&doc).unwrap_err();
        assert!(err.to_string().contains("SHA384"));
    }

    #[rstest]
    fn m02_empty_cabundle_rejected() {
        let mut doc = valid_doc();
        doc.cabundle.clear();
        let err = AttestationVerifier::validate_attestation_content(&doc).unwrap_err();
        assert!(err.to_string().contains("cabundle"));
    }

    #[rstest]
    fn m02_empty_pcrs_rejected() {
        let mut doc = valid_doc();
        doc.pcrs.clear();
        let err = AttestationVerifier::validate_attestation_content(&doc).unwrap_err();
        assert!(err.to_string().contains("PCR count"));
    }

    #[rstest]
    fn m02_all_zero_pcrs_rejected() {
        let mut doc = valid_doc();
        doc.pcrs.insert(0, ByteArray::new([0u8; 48]));
        doc.pcrs.insert(1, ByteArray::new([0u8; 48]));
        let err = AttestationVerifier::validate_attestation_content(&doc).unwrap_err();
        assert!(err.to_string().contains("debug mode"));
    }

    #[rstest]
    fn m02_pcr_index_out_of_range_rejected() {
        let mut doc = valid_doc();
        doc.pcrs.insert(32, ByteArray::new([0u8; 48]));
        let err = AttestationVerifier::validate_attestation_content(&doc).unwrap_err();
        assert!(err.to_string().contains("PCR index"));
    }

    #[rstest]
    fn m02_pcr_index_31_accepted() {
        let mut doc = valid_doc();
        doc.pcrs.insert(31, ByteArray::new([0u8; 48]));
        assert!(AttestationVerifier::validate_attestation_content(&doc).is_ok());
    }

    #[rstest]
    fn m02_public_key_empty_rejected() {
        let mut doc = valid_doc();
        doc.public_key = Some(ByteBuf::from(vec![]));
        let err = AttestationVerifier::validate_attestation_content(&doc).unwrap_err();
        assert!(err.to_string().contains("public_key"));
    }

    #[rstest]
    fn m02_public_key_too_large_rejected() {
        let mut doc = valid_doc();
        doc.public_key = Some(ByteBuf::from(vec![0u8; 1025]));
        let err = AttestationVerifier::validate_attestation_content(&doc).unwrap_err();
        assert!(err.to_string().contains("public_key"));
    }

    #[rstest]
    fn m02_user_data_too_large_rejected() {
        let mut doc = valid_doc();
        doc.user_data = Some(ByteBuf::from(vec![0u8; 513]));
        let err = AttestationVerifier::validate_attestation_content(&doc).unwrap_err();
        assert!(err.to_string().contains("user_data"));
    }

    #[rstest]
    fn m02_nonce_too_large_rejected() {
        let mut doc = valid_doc();
        doc.nonce = Some(ByteBuf::from(vec![0u8; 513]));
        let err = AttestationVerifier::validate_attestation_content(&doc).unwrap_err();
        assert!(err.to_string().contains("nonce"));
    }

    #[rstest]
    fn m02_valid_optional_fields_accepted() {
        let mut doc = valid_doc();
        doc.public_key = Some(ByteBuf::from(vec![0x04; 65]));
        doc.user_data = Some(ByteBuf::from(vec![0u8; 512]));
        doc.nonce = Some(ByteBuf::from(vec![0u8; 256]));
        assert!(AttestationVerifier::validate_attestation_content(&doc).is_ok());
    }

    #[rstest]
    fn m02_debug_enclave_zero_pcr0_with_nonzero_pcr16_rejected() {
        let mut doc = valid_doc();
        doc.pcrs.insert(0, ByteArray::new([0u8; 48]));
        doc.pcrs.insert(16, ByteArray::new([0xAAu8; 48]));
        let err = AttestationVerifier::validate_attestation_content(&doc).unwrap_err();
        assert!(err.to_string().contains("PCR0"), "unexpected error: {err}");
        assert!(err.to_string().contains("debug mode"), "unexpected error: {err}");
    }

    #[rstest]
    fn m02_missing_pcr0_rejected() {
        let mut doc = valid_doc();
        doc.pcrs.clear();
        doc.pcrs.insert(16, ByteArray::new([0xAAu8; 48]));
        let err = AttestationVerifier::validate_attestation_content(&doc).unwrap_err();
        assert!(err.to_string().contains("missing PCR0"), "unexpected error: {err}");
    }

    // ── End-to-end COSE_Sign1 + pinned AWS Nitro root tests ─────────────

    fn real_nitro_attestation_fixture() -> Vec<u8> {
        hex::decode(include_str!("../../registrar/src/testdata/nitro_attestation.hex").trim())
            .unwrap()
    }

    #[rstest]
    fn verify_cose_attestation_accepts_real_nitro_fixture() {
        let raw = real_nitro_attestation_fixture();
        let cose = NitroCose::parse_sign1(&raw).unwrap();
        let parsed: AttestationDocument =
            ciborium::de::from_reader(cose.payload.as_slice()).unwrap();
        let now_ms = parsed.timestamp + 1_000;

        let verified = AttestationVerifier::verify_cose_attestation(&raw, now_ms, 60_000).unwrap();
        assert_eq!(verified.module_id, parsed.module_id);
        assert_eq!(verified.timestamp, parsed.timestamp);
    }

    #[rstest]
    fn verify_cose_attestation_rejects_wrong_pinned_root() {
        let raw = real_nitro_attestation_fixture();
        let cose = NitroCose::parse_sign1(&raw).unwrap();
        let parsed: AttestationDocument =
            ciborium::de::from_reader(cose.payload.as_slice()).unwrap();
        let wrong_root = [0xFFu8; 32];

        let err = AttestationVerifier::verify_cose_attestation_with_root(
            &raw,
            &wrong_root,
            parsed.timestamp + 1_000,
            60_000,
        )
        .unwrap_err();
        assert!(
            matches!(err, VerifierError::CertificateVerification(_)),
            "unexpected error: {err}"
        );
        assert!(err.to_string().contains("pinned root"), "unexpected error: {err}");
    }

    #[rstest]
    fn verify_cose_attestation_rejects_tampered_signature() {
        let mut raw = real_nitro_attestation_fixture();
        let cose = NitroCose::parse_sign1(&raw).unwrap();
        let parsed: AttestationDocument =
            ciborium::de::from_reader(cose.payload.as_slice()).unwrap();
        // Flip the last byte of the COSE_Sign1 signature.
        let last = raw.len() - 1;
        raw[last] ^= 0x01;

        let err =
            AttestationVerifier::verify_cose_attestation(&raw, parsed.timestamp + 1_000, 60_000)
                .unwrap_err();
        assert!(matches!(err, VerifierError::SignatureVerification(_)), "unexpected error: {err}");
    }

    #[rstest]
    fn verify_cose_attestation_rejects_tampered_payload() {
        let mut raw = real_nitro_attestation_fixture();
        let cose = NitroCose::parse_sign1(&raw).unwrap();
        let parsed: AttestationDocument =
            ciborium::de::from_reader(cose.payload.as_slice()).unwrap();
        // Mutate the module_id bytes inside the signed CBOR payload.
        let needle = parsed.module_id.as_bytes();
        let pos = raw.windows(needle.len()).position(|w| w == needle).unwrap();
        raw[pos] ^= 0x01;

        let err =
            AttestationVerifier::verify_cose_attestation(&raw, parsed.timestamp + 1_000, 60_000)
                .unwrap_err();
        assert!(matches!(err, VerifierError::SignatureVerification(_)), "unexpected error: {err}");
    }

    #[rstest]
    fn verify_cose_attestation_rejects_stale_and_future_timestamps() {
        let raw = real_nitro_attestation_fixture();
        let cose = NitroCose::parse_sign1(&raw).unwrap();
        let parsed: AttestationDocument =
            ciborium::de::from_reader(cose.payload.as_slice()).unwrap();

        // Stale: age exceeds max_age_ms.
        let stale_err =
            AttestationVerifier::verify_cose_attestation(&raw, parsed.timestamp + 60_001, 60_000)
                .unwrap_err();
        assert!(matches!(stale_err, VerifierError::ContentValidation(_)));
        assert!(stale_err.to_string().contains("too old"), "unexpected error: {stale_err}");

        // Future: timestamp > now_ms.
        let future_err =
            AttestationVerifier::verify_cose_attestation(&raw, parsed.timestamp - 1, 60_000)
                .unwrap_err();
        assert!(matches!(future_err, VerifierError::ContentValidation(_)));
        assert!(future_err.to_string().contains("in the future"), "unexpected error: {future_err}");
    }

    #[rstest]
    fn verify_cose_attestation_rejects_trailing_bytes() {
        let mut raw = real_nitro_attestation_fixture();
        raw.push(0x00);
        let err =
            AttestationVerifier::verify_cose_attestation(&raw, u64::MAX, u64::MAX).unwrap_err();
        assert!(matches!(err, VerifierError::CoseParse(_)), "unexpected error: {err}");
    }
}
