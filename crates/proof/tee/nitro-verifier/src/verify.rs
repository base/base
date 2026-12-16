use crate::{AttestationDocument, Result, VerifierError};

/// Validates the contents of a Nitro attestation document.
#[derive(Debug)]
pub struct AttestationVerifier;

impl AttestationVerifier {
    /// Validates attestation document content (M-02 / `NitroValidator` checks).
    ///
    /// Per `NitroValidator.sol` reference:
    /// - `module_id` non-empty
    /// - `timestamp` non-zero
    /// - `digest` == `"SHA384"`
    /// - `cabundle` has 1..=32 certificates, each 1..=1024 bytes
    /// - leaf `certificate` is 1..=1024 bytes
    /// - PCR count between 1 and 32, each index 0-31
    /// - PCRs are not all zero (AWS Nitro debug-mode attestations)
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
        if doc.pcrs.values().all(|pcr| pcr.iter().all(|&byte| byte == 0)) {
            return Err(VerifierError::ContentValidation(
                "all PCRs are zero (Nitro debug mode)".into(),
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
}
