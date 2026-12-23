//! RFC 5280 / RFC 5758 cryptographic CRL verification and monotonic rollback watermarks.

use std::{cmp::Ordering, collections::HashSet};

use p384::ecdsa::{
    Signature, VerifyingKey as P384VerifyingKey,
    signature::{Verifier, hazmat::PrehashVerifier},
};
use sha2::{Digest, Sha256, Sha512};
use url::Url;
use x509_parser::{
    asn1_rs::{Any, BitString, Class, FromDer as Asn1FromDer, Header, Tag},
    extensions::X509Extension,
    oid_registry::{
        OID_SIG_ECDSA_WITH_SHA256, OID_SIG_ECDSA_WITH_SHA384, OID_SIG_ECDSA_WITH_SHA512,
        OID_X509_EXT_CRL_NUMBER, OID_X509_EXT_ISSUER_DISTRIBUTION_POINT,
    },
    revocation_list::TbsCertList,
    x509::{AlgorithmIdentifier, X509Version},
};

use super::{CrlClient, CrlError, CrlErrorKind};

/// Maximum future clock skew tolerated on a CRL's `thisUpdate` timestamp (60 seconds).
pub const MAX_CRL_CLOCK_SKEW_SECS: i64 = 60;

/// DER-encoded OID bytes for `deltaCRLIndicator` (2.5.29.27).
const OID_DELTA_CRL_INDICATOR_BYTES: &[u8] = &[0x55, 0x1d, 0x1b];

/// Cryptographically verified X.509 CRL snapshot.
///
/// Built only by [`VerifiedCrl::from_der`] so unverified snapshots cannot be constructed.
///
/// ```compile_fail,E0451
/// use std::collections::HashSet;
/// use base_proof_tee_registrar::VerifiedCrl;
/// let _ = VerifiedCrl {
///     revoked_serials: HashSet::new(),
///     this_update_secs: 0,
///     crl_number: None,
///     next_update_secs: 1,
/// };
/// ```
#[derive(Debug, Clone)]
pub struct VerifiedCrl {
    revoked_serials: HashSet<Vec<u8>>,
    this_update_secs: i64,
    crl_number: Option<Vec<u8>>,
    next_update_secs: i64,
}

impl VerifiedCrl {
    /// Authenticates a DER-encoded CRL against `issuer_der` and `issuer_public_key` at `now_secs`.
    ///
    /// Parses only the outer `CertificateList` framing and verifies the P-384 ECDSA signature
    /// before decoding `TBSCertList`, so unauthenticated payloads cannot trigger entry parsing or
    /// allocation. Assumes the CRL covers CA certificates: `onlyContainsCACerts = TRUE` is
    /// accepted, while `onlyContainsUserCerts = TRUE` and `onlyContainsAttributeCerts = TRUE` are
    /// rejected.
    pub fn from_der(
        crl_url: &Url,
        crl_bytes: &[u8],
        issuer_der: &[u8],
        issuer_public_key: &[u8],
        now_secs: i64,
    ) -> Result<Self, CrlError> {
        let (tbs_der, outer_alg, sig_bits) =
            Self::parse_outer_certificate_list(crl_bytes, crl_url)?;
        Self::verify_outer_signature(tbs_der, &outer_alg, &sig_bits, issuer_public_key, crl_url)?;
        Self::decode_authenticated_tbs(tbs_der, &outer_alg, issuer_der, crl_url, now_secs)
    }

    /// Returns whether `serial_number` (big-endian unsigned) is listed as revoked in this CRL.
    pub fn is_revoked(&self, serial_number: &[u8]) -> bool {
        self.revoked_serials.contains(Self::normalize_serial_bytes(serial_number))
    }

    /// Returns the verified CRL's `thisUpdate` Unix timestamp in seconds.
    pub const fn this_update_secs(&self) -> i64 {
        self.this_update_secs
    }

    /// Returns the verified CRL's `cRLNumber` extension bytes (big-endian unsigned), if present.
    pub fn crl_number(&self) -> Option<&[u8]> {
        self.crl_number.as_deref()
    }

    /// Returns the verified CRL's `nextUpdate` Unix timestamp in seconds.
    pub const fn next_update_secs(&self) -> i64 {
        self.next_update_secs
    }

    fn parse_err(crl_url: &Url, detail: impl std::fmt::Display) -> CrlError {
        CrlError::new(CrlErrorKind::Parse, format!("CRL parse error: {crl_url}: {detail}"))
    }

    fn sig_err(crl_url: &Url, detail: impl std::fmt::Display) -> CrlError {
        CrlError::new(CrlErrorKind::Signature, format!("CRL verify error: {crl_url}: {detail}"))
    }

    fn ext_err(crl_url: &Url, detail: impl std::fmt::Display) -> CrlError {
        CrlError::new(CrlErrorKind::Extension, format!("CRL verify error: {crl_url}: {detail}"))
    }

    fn validity_err(crl_url: &Url, detail: impl std::fmt::Display) -> CrlError {
        CrlError::new(CrlErrorKind::Validity, format!("CRL validity error: {crl_url}: {detail}"))
    }

    fn is_universal_sequence(header: &Header<'_>) -> bool {
        header.class() == Class::Universal
            && header.tag() == Tag::Sequence
            && header.is_constructed()
    }

    fn parse_outer_certificate_list<'a>(
        crl_bytes: &'a [u8],
        crl_url: &Url,
    ) -> Result<(&'a [u8], AlgorithmIdentifier<'a>, BitString<'a>), CrlError> {
        let (rest, outer) = Any::from_der(crl_bytes).map_err(|e| Self::parse_err(crl_url, e))?;
        if !rest.is_empty() || !Self::is_universal_sequence(&outer.header) {
            return Err(Self::parse_err(crl_url, "invalid outer CertificateList DER"));
        }
        let (rest, tbs_any) = Any::from_der(outer.data).map_err(|e| Self::parse_err(crl_url, e))?;
        if !Self::is_universal_sequence(&tbs_any.header) {
            return Err(Self::parse_err(crl_url, "expected TBSCertList SEQUENCE"));
        }
        let tbs_der = &outer.data[..outer.data.len() - rest.len()];
        let (rest, outer_alg) =
            AlgorithmIdentifier::from_der(rest).map_err(|e| Self::parse_err(crl_url, e))?;
        let (rest, sig_bits) =
            BitString::from_der(rest).map_err(|e| Self::parse_err(crl_url, e))?;
        if !rest.is_empty() {
            return Err(Self::parse_err(crl_url, "trailing DER data in CertificateList"));
        }
        Ok((tbs_der, outer_alg, sig_bits))
    }

    fn verify_outer_signature(
        tbs_der: &[u8],
        outer_alg: &AlgorithmIdentifier<'_>,
        sig_bits: &BitString<'_>,
        issuer_public_key: &[u8],
        crl_url: &Url,
    ) -> Result<(), CrlError> {
        if sig_bits.unused_bits != 0 {
            return Err(Self::sig_err(
                crl_url,
                format!("signature BIT STRING has {} unused bits", sig_bits.unused_bits),
            ));
        }
        if outer_alg.parameters.is_some() {
            return Err(Self::sig_err(
                crl_url,
                format!("unexpected signature algorithm parameters for {}", outer_alg.algorithm),
            ));
        }
        let verifying_key = P384VerifyingKey::from_sec1_bytes(issuer_public_key)
            .map_err(|e| Self::sig_err(crl_url, format!("invalid issuer public key: {e}")))?;
        let signature = Signature::from_der(sig_bits.data.as_ref())
            .map_err(|e| Self::sig_err(crl_url, format!("invalid DER signature: {e}")))?;

        if outer_alg.algorithm == OID_SIG_ECDSA_WITH_SHA384 {
            verifying_key
                .verify(tbs_der, &signature)
                .map_err(|e| Self::sig_err(crl_url, format!("signature verification failed: {e}")))
        } else if outer_alg.algorithm == OID_SIG_ECDSA_WITH_SHA256 {
            let digest = Sha256::digest(tbs_der);
            verifying_key
                .verify_prehash(&digest, &signature)
                .map_err(|e| Self::sig_err(crl_url, format!("signature verification failed: {e}")))
        } else if outer_alg.algorithm == OID_SIG_ECDSA_WITH_SHA512 {
            let digest = Sha512::digest(tbs_der);
            verifying_key
                .verify_prehash(&digest, &signature)
                .map_err(|e| Self::sig_err(crl_url, format!("signature verification failed: {e}")))
        } else {
            Err(Self::sig_err(
                crl_url,
                format!("unsupported signature algorithm {}", outer_alg.algorithm),
            ))
        }
    }

    fn decode_authenticated_tbs(
        tbs_der: &[u8],
        outer_alg: &AlgorithmIdentifier<'_>,
        issuer_der: &[u8],
        crl_url: &Url,
        now_secs: i64,
    ) -> Result<Self, CrlError> {
        let (rest, tbs) =
            TbsCertList::from_der(tbs_der).map_err(|e| Self::parse_err(crl_url, e))?;
        if !rest.is_empty() {
            return Err(Self::parse_err(crl_url, "trailing DER data in TBSCertList"));
        }

        let is_v1 = match tbs.version {
            None => true,
            Some(X509Version::V2) => false,
            Some(_) => return Err(Self::ext_err(crl_url, "unsupported CRL version")),
        };

        if tbs.signature.algorithm != outer_alg.algorithm || tbs.signature.parameters.is_some() {
            return Err(Self::sig_err(
                crl_url,
                "TBS signature algorithm does not match outer signature algorithm",
            ));
        }

        if tbs.issuer.as_raw() != issuer_der {
            return Err(CrlError::new(
                CrlErrorKind::IssuerMismatch,
                format!("CRL verify error: {crl_url}: issuer does not match certificate issuer"),
            ));
        }

        let this_update_secs = tbs.this_update.timestamp();
        let next_update_secs = tbs
            .next_update
            .ok_or_else(|| Self::validity_err(crl_url, "missing nextUpdate"))?
            .timestamp();
        Self::validate_validity_window(this_update_secs, next_update_secs, now_secs, crl_url)?;

        if is_v1 && !tbs.extensions().is_empty() {
            return Err(Self::ext_err(crl_url, "v1 CRL must not contain extensions"));
        }
        let crl_number = Self::validate_crl_extensions(tbs.extensions(), crl_url)?;

        let mut revoked_serials = HashSet::with_capacity(tbs.revoked_certificates.len());
        let mut entry_oids = HashSet::new();
        for entry in &tbs.revoked_certificates {
            if !entry.extensions().is_empty() {
                if is_v1 {
                    return Err(Self::ext_err(crl_url, "v1 CRL must not contain extensions"));
                }
                entry_oids.clear();
                for ext in entry.extensions() {
                    if !entry_oids.insert(ext.oid.as_bytes()) {
                        return Err(Self::ext_err(crl_url, "duplicate CRL entry extension OID"));
                    }
                    if ext.critical {
                        return Err(Self::ext_err(
                            crl_url,
                            "unsupported critical CRL entry extension",
                        ));
                    }
                }
            }
            revoked_serials.insert(Self::normalize_serial_bytes(entry.raw_serial()).to_vec());
        }

        Ok(Self { revoked_serials, this_update_secs, crl_number, next_update_secs })
    }

    fn validate_validity_window(
        this_update_secs: i64,
        next_update_secs: i64,
        now_secs: i64,
        crl_url: &Url,
    ) -> Result<(), CrlError> {
        if next_update_secs <= this_update_secs {
            return Err(Self::validity_err(
                crl_url,
                format!(
                    "nextUpdate ({next_update_secs}) is not after thisUpdate ({this_update_secs})"
                ),
            ));
        }
        if this_update_secs > now_secs.saturating_add(MAX_CRL_CLOCK_SKEW_SECS) {
            return Err(Self::validity_err(
                crl_url,
                format!("CRL not yet valid (thisUpdate={this_update_secs}, now={now_secs})"),
            ));
        }
        if next_update_secs <= now_secs {
            return Err(Self::validity_err(
                crl_url,
                format!("CRL expired (nextUpdate={next_update_secs}, now={now_secs})"),
            ));
        }
        Ok(())
    }

    fn validate_crl_extensions(
        extensions: &[X509Extension<'_>],
        crl_url: &Url,
    ) -> Result<Option<Vec<u8>>, CrlError> {
        let mut seen_oids = HashSet::with_capacity(extensions.len());
        let mut crl_number = None;

        for ext in extensions {
            if !seen_oids.insert(ext.oid.as_bytes()) {
                return Err(Self::ext_err(crl_url, "duplicate CRL extension OID"));
            }
            if ext.oid.as_bytes() == OID_DELTA_CRL_INDICATOR_BYTES {
                return Err(Self::ext_err(crl_url, "delta CRLs are not supported"));
            }
            if ext.oid == OID_X509_EXT_ISSUER_DISTRIBUTION_POINT {
                Self::validate_issuing_distribution_point(ext.value, crl_url)?;
                continue;
            }
            if ext.oid == OID_X509_EXT_CRL_NUMBER {
                if ext.critical {
                    return Err(Self::ext_err(
                        crl_url,
                        format!("unsupported critical CRL extension {}", ext.oid),
                    ));
                }
                crl_number = Some(Self::validate_crl_number(ext.value, crl_url)?);
                continue;
            }
            if ext.critical {
                return Err(Self::ext_err(
                    crl_url,
                    format!("unsupported critical CRL extension {}", ext.oid),
                ));
            }
        }

        Ok(crl_number)
    }

    /// Validates `cRLNumber` (RFC 5280 Section 5.2.3) directly over DER: a non-negative minimal
    /// DER INTEGER of at most 20 octets with no trailing bytes inside the extension value.
    fn validate_crl_number(raw_value: &[u8], crl_url: &Url) -> Result<Vec<u8>, CrlError> {
        let malformed = || Self::ext_err(crl_url, "malformed cRLNumber extension");
        let (rest, int) = Any::from_der(raw_value).map_err(|_| malformed())?;
        if !rest.is_empty()
            || int.header.class() != Class::Universal
            || int.header.is_constructed()
            || int.header.tag() != Tag::Integer
        {
            return Err(malformed());
        }
        let data = int.data;
        if data.is_empty() || data.len() > 20 || (data[0] & 0x80) != 0 {
            return Err(malformed());
        }
        if data.len() > 1 && data[0] == 0x00 && (data[1] & 0x80) == 0 {
            return Err(malformed());
        }
        Ok(Self::normalize_serial_bytes(data).to_vec())
    }

    /// Validates `issuingDistributionPoint` (RFC 5280 Section 5.2.5) directly over DER because
    /// `x509-parser` 0.17 wraps optional IDP fields in `opt()` and misparses `[1] IMPLICIT`
    /// `nameRelativeToCRLIssuer`, silently dropping unsupported scoping fields instead of failing.
    fn validate_issuing_distribution_point(
        raw_value: &[u8],
        crl_url: &Url,
    ) -> Result<(), CrlError> {
        let malformed = || Self::ext_err(crl_url, "malformed issuingDistributionPoint extension");
        let unsupported = || Self::ext_err(crl_url, "unsupported issuingDistributionPoint scope");

        let (rest, seq) = Any::from_der(raw_value).map_err(|_| malformed())?;
        if !rest.is_empty() || !Self::is_universal_sequence(&seq.header) {
            return Err(malformed());
        }
        let mut rem = seq.data;
        let mut last_tag: Option<u32> = None;
        while !rem.is_empty() {
            let (next, field) = Any::from_der(rem).map_err(|_| malformed())?;
            rem = next;
            let tag = field.header.tag().0;
            if field.header.class() != Class::ContextSpecific
                || last_tag.is_some_and(|prev| tag <= prev)
            {
                return Err(malformed());
            }
            last_tag = Some(tag);

            match tag {
                // distributionPoint [0] EXPLICIT DistributionPointName
                0 if field.header.is_constructed() => {
                    let (dp_rest, dp) = Any::from_der(field.data).map_err(|_| malformed())?;
                    if !dp_rest.is_empty()
                        || dp.header.class() != Class::ContextSpecific
                        || !dp.header.is_constructed()
                    {
                        return Err(malformed());
                    }
                    match dp.header.tag().0 {
                        // fullName [0] IMPLICIT GeneralNames
                        0 if Self::idp_full_name_matches(dp.data, crl_url)? => {}
                        0 | 1 => return Err(unsupported()),
                        _ => return Err(malformed()),
                    }
                }
                // onlyContainsUserCerts [1], indirectCRL [4], onlyContainsAttributeCerts [5]
                // Tolerate explicit DEFAULT FALSE (0x00) from real-world CAs; reject TRUE (0xff) as
                // unsupported and any other encoding as malformed DER.
                1 | 4 | 5 if !field.header.is_constructed() => match field.data {
                    [0x00] => {}
                    [0xff] => return Err(unsupported()),
                    _ => return Err(malformed()),
                },
                // onlyContainsCACerts [2]: valid for CA CRLs whether TRUE (0xff) or explicit FALSE (0x00).
                2 if !field.header.is_constructed() => match field.data {
                    [0x00] | [0xff] => {}
                    _ => return Err(malformed()),
                },
                // onlySomeReasons [3] IMPLICIT ReasonFlags
                3 if !field.header.is_constructed() => return Err(unsupported()),
                _ => return Err(malformed()),
            }
        }
        Ok(())
    }

    fn idp_full_name_matches(raw_names: &[u8], crl_url: &Url) -> Result<bool, CrlError> {
        let malformed = || Self::ext_err(crl_url, "malformed issuingDistributionPoint extension");
        if raw_names.is_empty() {
            return Err(malformed());
        }
        let mut rem = raw_names;
        let mut matched = false;
        while !rem.is_empty() {
            let (next, gn) = Any::from_der(rem).map_err(|_| malformed())?;
            rem = next;
            if gn.header.class() != Class::ContextSpecific || gn.header.tag().0 > 8 {
                return Err(malformed());
            }
            // GeneralName::uniformResourceIdentifier [6] IMPLICIT IA5String
            if gn.header.tag().0 == 6 {
                if gn.header.is_constructed() || !gn.data.is_ascii() {
                    return Err(malformed());
                }
                let uri = std::str::from_utf8(gn.data).map_err(|_| malformed())?;
                if CrlClient::parse_strict_http_url(uri).is_some_and(|parsed| {
                    CrlClient::canonical_https_url(&parsed)
                        == CrlClient::canonical_https_url(crl_url)
                }) {
                    matched = true;
                }
            }
        }
        Ok(matched)
    }

    fn normalize_serial_bytes(raw: &[u8]) -> &[u8] {
        raw.iter()
            .position(|&b| b != 0)
            .map_or_else(|| &raw[raw.len().saturating_sub(1)..], |i| &raw[i..])
    }
}

/// In-memory monotonic version watermark recorded for one verified CRL stream to reject rollback
/// replays.
///
/// Watermarks are held in memory until their `max_next_update_secs` passes (after which any
/// replayed older CRL is already rejected as expired) and reset on process restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrlWatermark {
    this_update_secs: i64,
    crl_number: Option<Vec<u8>>,
    max_next_update_secs: i64,
}

impl CrlWatermark {
    /// Creates an initial watermark from a verified CRL.
    pub fn from_crl(crl: &VerifiedCrl) -> Self {
        Self {
            this_update_secs: crl.this_update_secs,
            crl_number: crl.crl_number.clone(),
            max_next_update_secs: crl.next_update_secs,
        }
    }

    /// Returns the latest `nextUpdate` Unix timestamp observed for this CRL stream.
    pub const fn max_next_update_secs(&self) -> i64 {
        self.max_next_update_secs
    }

    /// Rejects any `thisUpdate` or `cRLNumber` regression (or dropped `cRLNumber` once observed)
    /// and advances the watermark in place.
    pub fn check_and_advance(&mut self, crl_url: &Url, crl: &VerifiedCrl) -> Result<(), CrlError> {
        if crl.this_update_secs < self.this_update_secs {
            return Err(CrlError::new(
                CrlErrorKind::Rollback,
                format!(
                    "CRL rollback error: {crl_url}: thisUpdate ({}) regressed behind previously observed ({})",
                    crl.this_update_secs, self.this_update_secs,
                ),
            ));
        }
        match (crl.crl_number.as_deref(), self.crl_number.as_deref()) {
            (Some(new_num), Some(prev_num)) if Self::cmp_big_uint_be(new_num, prev_num).is_lt() => {
                return Err(CrlError::new(
                    CrlErrorKind::Rollback,
                    format!(
                        "CRL rollback error: {crl_url}: cRLNumber (0x{}) regressed behind previously observed (0x{})",
                        hex::encode(new_num),
                        hex::encode(prev_num),
                    ),
                ));
            }
            (None, Some(_)) => {
                return Err(CrlError::new(
                    CrlErrorKind::Rollback,
                    format!(
                        "CRL rollback error: {crl_url}: cRLNumber omitted after previously observed value"
                    ),
                ));
            }
            _ => {}
        }
        self.this_update_secs = self.this_update_secs.max(crl.this_update_secs);
        self.max_next_update_secs = self.max_next_update_secs.max(crl.next_update_secs);
        if let Some(new_num) = crl.crl_number.as_deref()
            && self.crl_number.as_deref() != Some(new_num)
        {
            self.crl_number = Some(new_num.to_vec());
        }
        Ok(())
    }

    fn cmp_big_uint_be(a: &[u8], b: &[u8]) -> Ordering {
        let a = VerifiedCrl::normalize_serial_bytes(a);
        let b = VerifiedCrl::normalize_serial_bytes(b);
        a.len().cmp(&b.len()).then_with(|| a.cmp(b))
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::B256;
    use x509_parser::{certificate::X509Certificate, prelude::FromDer};

    use super::*;
    use crate::{
        CertCrlInfo, CertKind, CertPlan,
        test_utils::{
            INTER1_EXPECTED_CRL_URL, REAL_AWS_NITRO_ROOT_CRL_HEX, TestCrlOptions, TestCrlSigAlg,
            TestNitroPki, real_nitro_chain,
        },
    };

    const TEST_NOW: i64 = 1_750_000_000;
    const TEST_CRL_URL_0: &str = "http://aws-nitro-enclaves-crl.s3.amazonaws.com/crl/0.crl";

    fn ca_plan(cert: Vec<u8>) -> CertPlan {
        CertPlan {
            kind: CertKind::Ca,
            label: "test CA".into(),
            cert,
            cert_hash: B256::ZERO,
            parent_cert_hash: B256::ZERO,
            revocation_id: B256::ZERO,
        }
    }

    fn verify_for(
        crl_bytes: &[u8],
        info: &CertCrlInfo,
        now_secs: i64,
    ) -> Result<VerifiedCrl, CrlError> {
        VerifiedCrl::from_der(
            &info.crl_urls[0],
            crl_bytes,
            &info.issuer_der,
            &info.issuer_public_key,
            now_secs,
        )
    }

    #[test]
    fn rejects_invalid_wrong_key_and_non_zero_unused_bits_signatures() {
        let pki = TestNitroPki::new(Some(TEST_CRL_URL_0), None);
        let infos = CertCrlInfo::from_cert_plans(&pki.root_cert, &pki.cert_plans()).unwrap();

        let mut corrupt_opts = TestCrlOptions::valid_at(TEST_NOW);
        corrupt_opts.corrupt_signature = true;
        let err =
            verify_for(&pki.sign_regional_crl(&corrupt_opts), &infos[0], TEST_NOW).unwrap_err();
        assert_eq!(err.kind(), CrlErrorKind::Signature);

        let wrong_key_crl = TestNitroPki::sign_crl(
            &pki.zonal_key,
            &pki.root_cert,
            &TestCrlOptions::valid_at(TEST_NOW),
        );
        let err = verify_for(&wrong_key_crl, &infos[0], TEST_NOW).unwrap_err();
        assert_eq!(err.kind(), CrlErrorKind::Signature);

        let regional_key_crl = TestNitroPki::sign_crl(
            &pki.regional_key,
            &pki.root_cert,
            &TestCrlOptions::valid_at(TEST_NOW),
        );
        let err = verify_for(&regional_key_crl, &infos[0], TEST_NOW).unwrap_err();
        assert_eq!(err.kind(), CrlErrorKind::Signature);

        let mut unused_bits_opts = TestCrlOptions::valid_at(TEST_NOW);
        unused_bits_opts.sig_unused_bits = 1;
        let err =
            verify_for(&pki.sign_regional_crl(&unused_bits_opts), &infos[0], TEST_NOW).unwrap_err();
        assert_eq!(err.kind(), CrlErrorKind::Signature);
    }

    #[test]
    fn verifies_signature_before_decoding_tbs() {
        let pki = TestNitroPki::new(Some(TEST_CRL_URL_0), None);
        let infos = CertCrlInfo::from_cert_plans(&pki.root_cert, &pki.cert_plans()).unwrap();
        let mut outer = TestNitroPki::der_sequence(&[0xff, 0x01, 0x00]);
        outer.extend_from_slice(&[
            0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x03,
        ]);
        outer.extend_from_slice(&[0x03, 0x05, 0x00, 0x30, 0x02, 0x02, 0x00]);
        let forged_garbage_tbs = TestNitroPki::der_sequence(&outer);
        let err = verify_for(&forged_garbage_tbs, &infos[0], TEST_NOW).unwrap_err();
        assert_eq!(err.kind(), CrlErrorKind::Signature);
    }

    #[test]
    fn rejects_issuer_mismatch() {
        let pki = TestNitroPki::new(Some(TEST_CRL_URL_0), None);
        let infos = CertCrlInfo::from_cert_plans(&pki.root_cert, &pki.cert_plans()).unwrap();
        let mut opts = TestCrlOptions::valid_at(TEST_NOW);
        let (_, regional_cert) = X509Certificate::from_der(&pki.regional_cert).unwrap();
        opts.issuer_der_override = Some(regional_cert.subject().as_raw().to_vec());
        let err = verify_for(&pki.sign_regional_crl(&opts), &infos[0], TEST_NOW).unwrap_err();
        assert_eq!(err.kind(), CrlErrorKind::IssuerMismatch);
    }

    #[test]
    fn validates_signature_algorithms_and_parameters() {
        let pki = TestNitroPki::new(Some(TEST_CRL_URL_0), None);
        let infos = CertCrlInfo::from_cert_plans(&pki.root_cert, &pki.cert_plans()).unwrap();

        for alg in
            [TestCrlSigAlg::EcdsaSha256, TestCrlSigAlg::EcdsaSha384, TestCrlSigAlg::EcdsaSha512]
        {
            let mut opts = TestCrlOptions::valid_at(TEST_NOW);
            opts.tbs_alg = alg;
            opts.outer_alg = alg;
            opts.signing_alg = alg;
            let crl = verify_for(&pki.sign_regional_crl(&opts), &infos[0], TEST_NOW)
                .expect("P-384 ECDSA with SHA-256/384/512 must be accepted");
            assert!(!crl.is_revoked(&infos[0].serial_number));
        }

        let mut wrong_digest = TestCrlOptions::valid_at(TEST_NOW);
        wrong_digest.tbs_alg = TestCrlSigAlg::EcdsaSha256;
        wrong_digest.outer_alg = TestCrlSigAlg::EcdsaSha256;
        wrong_digest.signing_alg = TestCrlSigAlg::EcdsaSha384;
        assert_eq!(
            verify_for(&pki.sign_regional_crl(&wrong_digest), &infos[0], TEST_NOW)
                .unwrap_err()
                .kind(),
            CrlErrorKind::Signature
        );

        let mut sha1_opts = TestCrlOptions::valid_at(TEST_NOW);
        sha1_opts.tbs_alg = TestCrlSigAlg::EcdsaSha1;
        sha1_opts.outer_alg = TestCrlSigAlg::EcdsaSha1;
        assert_eq!(
            verify_for(&pki.sign_regional_crl(&sha1_opts), &infos[0], TEST_NOW).unwrap_err().kind(),
            CrlErrorKind::Signature
        );

        let mut wrong_tbs = TestCrlOptions::valid_at(TEST_NOW);
        wrong_tbs.tbs_alg = TestCrlSigAlg::EcdsaSha256;
        assert_eq!(
            verify_for(&pki.sign_regional_crl(&wrong_tbs), &infos[0], TEST_NOW).unwrap_err().kind(),
            CrlErrorKind::Signature
        );

        let mut null_params = TestCrlOptions::valid_at(TEST_NOW);
        null_params.tbs_alg = TestCrlSigAlg::EcdsaSha384NullParams;
        null_params.outer_alg = TestCrlSigAlg::EcdsaSha384NullParams;
        assert_eq!(
            verify_for(&pki.sign_regional_crl(&null_params), &infos[0], TEST_NOW)
                .unwrap_err()
                .kind(),
            CrlErrorKind::Signature
        );
    }

    #[test]
    fn enforces_validity_window_and_clock_skew() {
        let pki = TestNitroPki::new(Some(TEST_CRL_URL_0), None);
        let infos = CertCrlInfo::from_cert_plans(&pki.root_cert, &pki.cert_plans()).unwrap();

        let mut missing_next = TestCrlOptions::valid_at(TEST_NOW);
        missing_next.next_update = None;
        assert_eq!(
            verify_for(&pki.sign_regional_crl(&missing_next), &infos[0], TEST_NOW)
                .unwrap_err()
                .kind(),
            CrlErrorKind::Validity
        );

        let mut expired = TestCrlOptions::valid_at(TEST_NOW);
        expired.this_update = TEST_NOW - 7200;
        expired.next_update = Some(TEST_NOW - 1);
        assert_eq!(
            verify_for(&pki.sign_regional_crl(&expired), &infos[0], TEST_NOW).unwrap_err().kind(),
            CrlErrorKind::Validity
        );

        let mut boundary = TestCrlOptions::valid_at(TEST_NOW);
        boundary.next_update = Some(TEST_NOW);
        assert_eq!(
            verify_for(&pki.sign_regional_crl(&boundary), &infos[0], TEST_NOW).unwrap_err().kind(),
            CrlErrorKind::Validity
        );

        let mut inverted = TestCrlOptions::valid_at(TEST_NOW);
        inverted.this_update = TEST_NOW;
        inverted.next_update = Some(TEST_NOW - 10);
        assert_eq!(
            verify_for(&pki.sign_regional_crl(&inverted), &infos[0], TEST_NOW).unwrap_err().kind(),
            CrlErrorKind::Validity
        );

        let mut future = TestCrlOptions::valid_at(TEST_NOW);
        future.this_update = TEST_NOW + MAX_CRL_CLOCK_SKEW_SECS + 1;
        future.next_update = Some(TEST_NOW + 3600);
        assert_eq!(
            verify_for(&pki.sign_regional_crl(&future), &infos[0], TEST_NOW).unwrap_err().kind(),
            CrlErrorKind::Validity
        );

        let mut skewed = TestCrlOptions::valid_at(TEST_NOW);
        skewed.this_update = TEST_NOW + MAX_CRL_CLOCK_SKEW_SECS;
        skewed.next_update = Some(TEST_NOW + 3600);
        let crl = verify_for(&pki.sign_regional_crl(&skewed), &infos[0], TEST_NOW)
            .expect("thisUpdate within 60s clock skew must be accepted");
        assert!(!crl.is_revoked(&infos[0].serial_number));
    }

    #[test]
    fn enforces_crl_and_entry_extensions_and_versions() {
        let pki = TestNitroPki::new(Some(TEST_CRL_URL_0), None);
        let infos = CertCrlInfo::from_cert_plans(&pki.root_cert, &pki.cert_plans()).unwrap();

        // Delta CRL (both critical and non-critical) rejected.
        for critical in [true, false] {
            let mut opts = TestCrlOptions::valid_at(TEST_NOW);
            opts.extensions_der.push(if critical {
                TestNitroPki::critical_extension_der(&[0x55, 0x1d, 0x1b], &[0x02, 0x01, 0x01])
            } else {
                TestNitroPki::non_critical_extension_der(&[0x55, 0x1d, 0x1b], &[0x02, 0x01, 0x01])
            });
            assert_eq!(
                verify_for(&pki.sign_regional_crl(&opts), &infos[0], TEST_NOW).unwrap_err().kind(),
                CrlErrorKind::Extension
            );
        }

        // Malformed and critical cRLNumber rejected; valid non-critical cRLNumber accepted.
        let mut valid_num = TestCrlOptions::valid_at(TEST_NOW);
        valid_num.extensions_der.push(TestNitroPki::crl_number_extension_der(42));
        let crl = verify_for(&pki.sign_regional_crl(&valid_num), &infos[0], TEST_NOW).unwrap();
        assert!(!crl.is_revoked(&infos[0].serial_number));

        let mut bad_num = TestCrlOptions::valid_at(TEST_NOW);
        bad_num
            .extensions_der
            .push(TestNitroPki::non_critical_extension_der(&[0x55, 0x1d, 0x14], &[0x05, 0x00]));
        assert_eq!(
            verify_for(&pki.sign_regional_crl(&bad_num), &infos[0], TEST_NOW).unwrap_err().kind(),
            CrlErrorKind::Extension
        );

        // Trailing bytes, negative value, non-minimal padding, and >20-octet cRLNumber rejected.
        for bad_crl_num in [
            &[0x02, 0x01, 0x01, 0x05, 0x00][..],
            &[0x02, 0x01, 0x80][..],
            &[0x02, 0x02, 0x00, 0x01][..],
            &[
                0x02, 0x15, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            ][..],
        ] {
            let mut opts = TestCrlOptions::valid_at(TEST_NOW);
            opts.extensions_der
                .push(TestNitroPki::non_critical_extension_der(&[0x55, 0x1d, 0x14], bad_crl_num));
            assert_eq!(
                verify_for(&pki.sign_regional_crl(&opts), &infos[0], TEST_NOW).unwrap_err().kind(),
                CrlErrorKind::Extension
            );
        }

        let mut crit_num = TestCrlOptions::valid_at(TEST_NOW);
        crit_num
            .extensions_der
            .push(TestNitroPki::critical_extension_der(&[0x55, 0x1d, 0x14], &[0x02, 0x01, 0x01]));
        assert_eq!(
            verify_for(&pki.sign_regional_crl(&crit_num), &infos[0], TEST_NOW).unwrap_err().kind(),
            CrlErrorKind::Extension
        );

        // Unknown critical extension and duplicate extension OID rejected.
        let mut unknown_crit = TestCrlOptions::valid_at(TEST_NOW);
        unknown_crit
            .extensions_der
            .push(TestNitroPki::critical_extension_der(&[0x55, 0x1d, 0x3e], &[0x05, 0x00]));
        assert_eq!(
            verify_for(&pki.sign_regional_crl(&unknown_crit), &infos[0], TEST_NOW)
                .unwrap_err()
                .kind(),
            CrlErrorKind::Extension
        );

        let mut dup_ext = TestCrlOptions::valid_at(TEST_NOW);
        dup_ext.extensions_der.push(TestNitroPki::crl_number_extension_der(1));
        dup_ext.extensions_der.push(TestNitroPki::crl_number_extension_der(2));
        assert_eq!(
            verify_for(&pki.sign_regional_crl(&dup_ext), &infos[0], TEST_NOW).unwrap_err().kind(),
            CrlErrorKind::Extension
        );

        // v3 and explicit v1 rejected; extensionless v1 accepted and detects revocation; v1 with
        // extensions rejected.
        for bad_ver in [0u8, 2u8] {
            let mut opts = TestCrlOptions::valid_at(TEST_NOW);
            opts.version_override = Some(Some(bad_ver));
            assert_eq!(
                verify_for(&pki.sign_regional_crl(&opts), &infos[0], TEST_NOW).unwrap_err().kind(),
                CrlErrorKind::Extension
            );
        }

        let mut v1_with_ext = TestCrlOptions::valid_at(TEST_NOW);
        v1_with_ext.version_override = Some(None);
        v1_with_ext.extensions_der.push(TestNitroPki::crl_number_extension_der(1));
        assert_eq!(
            verify_for(&pki.sign_regional_crl(&v1_with_ext), &infos[0], TEST_NOW)
                .unwrap_err()
                .kind(),
            CrlErrorKind::Extension
        );

        let mut valid_v1 = TestCrlOptions::valid_at(TEST_NOW);
        valid_v1.version_override = Some(None);
        valid_v1.revoked_serials.push(pki.regional_serial.clone());
        let crl = verify_for(&pki.sign_regional_crl(&valid_v1), &infos[0], TEST_NOW).unwrap();
        assert!(crl.is_revoked(&infos[0].serial_number));

        let mut v1_with_entry_ext = TestCrlOptions::valid_at(TEST_NOW);
        v1_with_entry_ext.version_override = Some(None);
        v1_with_entry_ext.revoked_serials.push(pki.regional_serial.clone());
        v1_with_entry_ext.entry_extensions_der.push(TestNitroPki::non_critical_extension_der(
            &[0x55, 0x1d, 0x15],
            &[0x0a, 0x01, 0x01],
        ));
        assert_eq!(
            verify_for(&pki.sign_regional_crl(&v1_with_entry_ext), &infos[0], TEST_NOW)
                .unwrap_err()
                .kind(),
            CrlErrorKind::Extension
        );

        // Entry extensions: non-critical accepted, critical and duplicate rejected.
        let mut ok_entry_ext = TestCrlOptions::valid_at(TEST_NOW);
        ok_entry_ext.revoked_serials.push(pki.regional_serial.clone());
        ok_entry_ext.entry_extensions_der.push(TestNitroPki::non_critical_extension_der(
            &[0x55, 0x1d, 0x15],
            &[0x0a, 0x01, 0x01],
        ));
        assert!(
            verify_for(&pki.sign_regional_crl(&ok_entry_ext), &infos[0], TEST_NOW)
                .unwrap()
                .is_revoked(&infos[0].serial_number)
        );

        let mut crit_entry_ext = TestCrlOptions::valid_at(TEST_NOW);
        crit_entry_ext.revoked_serials.push(pki.regional_serial.clone());
        crit_entry_ext
            .entry_extensions_der
            .push(TestNitroPki::critical_extension_der(&[0x55, 0x1d, 0x1d], &[0x30, 0x00]));
        assert_eq!(
            verify_for(&pki.sign_regional_crl(&crit_entry_ext), &infos[0], TEST_NOW)
                .unwrap_err()
                .kind(),
            CrlErrorKind::Extension
        );

        let mut dup_entry_ext = TestCrlOptions::valid_at(TEST_NOW);
        dup_entry_ext.revoked_serials.push(pki.regional_serial.clone());
        let reason_ext =
            TestNitroPki::non_critical_extension_der(&[0x55, 0x1d, 0x15], &[0x0a, 0x01, 0x01]);
        dup_entry_ext.entry_extensions_der.push(reason_ext.clone());
        dup_entry_ext.entry_extensions_der.push(reason_ext);
        assert_eq!(
            verify_for(&pki.sign_regional_crl(&dup_entry_ext), &infos[0], TEST_NOW)
                .unwrap_err()
                .kind(),
            CrlErrorKind::Extension
        );
    }

    #[test]
    fn validates_issuing_distribution_point_scope_and_tolerates_explicit_default_false() {
        let pki = TestNitroPki::new(Some(TEST_CRL_URL_0), None);
        let infos = CertCrlInfo::from_cert_plans(&pki.root_cert, &pki.cert_plans()).unwrap();

        // Matching URI + onlyContainsCACerts=TRUE accepted.
        let mut matching = TestCrlOptions::valid_at(TEST_NOW);
        matching.extensions_der.push(TestNitroPki::issuing_distribution_point_der(
            Some(TEST_CRL_URL_0),
            false,
            true,
            false,
        ));
        verify_for(&pki.sign_regional_crl(&matching), &infos[0], TEST_NOW)
            .expect("matching IDP URI with onlyContainsCACerts=TRUE must be accepted");

        // Scheme/host case-insensitive URI match accepted; path case mismatch rejected.
        let mut upper_idp = TestCrlOptions::valid_at(TEST_NOW);
        upper_idp.extensions_der.push(TestNitroPki::issuing_distribution_point_der(
            Some("HTTP://AWS-NITRO-ENCLAVES-CRL.S3.AMAZONAWS.COM/crl/0.crl"),
            false,
            false,
            false,
        ));
        verify_for(&pki.sign_regional_crl(&upper_idp), &infos[0], TEST_NOW)
            .expect("IDP scheme/host casing should match per RFC 3986");

        let mut https_idp = TestCrlOptions::valid_at(TEST_NOW);
        https_idp.extensions_der.push(TestNitroPki::issuing_distribution_point_der(
            Some("https://aws-nitro-enclaves-crl.s3.amazonaws.com/crl/0.crl"),
            false,
            false,
            false,
        ));
        verify_for(&pki.sign_regional_crl(&https_idp), &infos[0], TEST_NOW)
            .expect("IDP http/https scheme canonicalization should match CrlCacheKey");

        let mut wrong_path_case = TestCrlOptions::valid_at(TEST_NOW);
        wrong_path_case.extensions_der.push(TestNitroPki::issuing_distribution_point_der(
            Some("http://aws-nitro-enclaves-crl.s3.amazonaws.com/CRL/0.crl"),
            false,
            false,
            false,
        ));
        assert_eq!(
            verify_for(&pki.sign_regional_crl(&wrong_path_case), &infos[0], TEST_NOW)
                .unwrap_err()
                .kind(),
            CrlErrorKind::Extension
        );

        // Empty IDP and explicit DEFAULT FALSE booleans (common in real CAs) are accepted.
        let mut empty_idp = TestCrlOptions::valid_at(TEST_NOW);
        empty_idp
            .extensions_der
            .push(TestNitroPki::critical_extension_der(&[0x55, 0x1d, 0x1c], &[0x30, 0x00]));
        verify_for(&pki.sign_regional_crl(&empty_idp), &infos[0], TEST_NOW)
            .expect("empty IDP SEQUENCE must be accepted");

        let mut explicit_false_idp = TestCrlOptions::valid_at(TEST_NOW);
        explicit_false_idp.extensions_der.push(TestNitroPki::critical_extension_der(
            &[0x55, 0x1d, 0x1c],
            &[0x30, 0x06, 0x81, 0x01, 0x00, 0x84, 0x01, 0x00],
        ));
        verify_for(&pki.sign_regional_crl(&explicit_false_idp), &infos[0], TEST_NOW)
            .expect("explicit DEFAULT FALSE booleans in signed IDP must be tolerated");

        // Mismatched URI and unsupported scoping flags rejected.
        for bad_idp in [
            TestNitroPki::issuing_distribution_point_der(
                Some("http://aws-nitro-enclaves-crl.s3.amazonaws.com/crl/other.crl"),
                false,
                false,
                false,
            ),
            TestNitroPki::issuing_distribution_point_der(None, true, false, false),
            TestNitroPki::issuing_distribution_point_der(None, false, false, true),
            // onlyContainsAttributeCerts [5] = TRUE
            TestNitroPki::critical_extension_der(
                &[0x55, 0x1d, 0x1c],
                &[0x30, 0x03, 0x85, 0x01, 0xff],
            ),
            // onlySomeReasons [3]
            TestNitroPki::critical_extension_der(
                &[0x55, 0x1d, 0x1c],
                &[0x30, 0x04, 0x83, 0x02, 0x07, 0x80],
            ),
            // nameRelativeToCRLIssuer [0] [1] RDN
            TestNitroPki::critical_extension_der(
                &[0x55, 0x1d, 0x1c],
                &[0x30, 0x08, 0xa0, 0x06, 0xa1, 0x04, 0x30, 0x02, 0x06, 0x00],
            ),
            // Malformed non-SEQUENCE IDP payload.
            TestNitroPki::critical_extension_der(&[0x55, 0x1d, 0x1c], &[0x05, 0x00]),
            // Non-DER boolean value (neither 0x00 nor 0xff) for onlyContainsCACerts [2].
            TestNitroPki::critical_extension_der(
                &[0x55, 0x1d, 0x1c],
                &[0x30, 0x03, 0x82, 0x01, 0x01],
            ),
        ] {
            let mut opts = TestCrlOptions::valid_at(TEST_NOW);
            opts.extensions_der.push(bad_idp);
            assert_eq!(
                verify_for(&pki.sign_regional_crl(&opts), &infos[0], TEST_NOW).unwrap_err().kind(),
                CrlErrorKind::Extension
            );
        }

        let mut non_der_user_bool = TestCrlOptions::valid_at(TEST_NOW);
        non_der_user_bool.extensions_der.push(TestNitroPki::critical_extension_der(
            &[0x55, 0x1d, 0x1c],
            &[0x30, 0x03, 0x81, 0x01, 0x01],
        ));
        let err = verify_for(&pki.sign_regional_crl(&non_der_user_bool), &infos[0], TEST_NOW)
            .unwrap_err();
        assert_eq!(err.kind(), CrlErrorKind::Extension);
        assert!(err.to_string().contains("malformed"), "got: {err}");
    }

    #[test]
    fn verifies_real_aws_nitro_root_crl_fixture() {
        let chain = real_nitro_chain();
        let infos = CertCrlInfo::from_cert_plans(&chain[0], &[ca_plan(chain[1].clone())]).unwrap();
        assert_eq!(infos[0].crl_urls, vec![Url::parse(INTER1_EXPECTED_CRL_URL).unwrap()]);
        let real_crl_der = hex::decode(REAL_AWS_NITRO_ROOT_CRL_HEX).unwrap();

        // Fixture window: 2026-12-19T22:17:19Z (1_797_718_639) to 2026-12-20T23:17:19Z (1_797_808_639).
        let this_update = 1_797_718_639;
        let next_update = 1_797_808_639;
        let verified = verify_for(&real_crl_der, &infos[0], this_update - MAX_CRL_CLOCK_SKEW_SECS)
            .expect("real AWS Nitro Root CRL (ecdsa-with-SHA256) must verify within skew window");
        assert!(!verified.is_revoked(&infos[0].serial_number));
        assert_eq!(verified.this_update_secs(), this_update);
        assert_eq!(verified.next_update_secs(), next_update);
        assert_eq!(verified.crl_number(), Some(1_797_722_239_789u64.to_be_bytes()[2..].as_ref()));
        verify_for(&real_crl_der, &infos[0], next_update - 1)
            .expect("real AWS Nitro Root CRL must verify up to nextUpdate - 1");

        let too_early =
            verify_for(&real_crl_der, &infos[0], this_update - MAX_CRL_CLOCK_SKEW_SECS - 1)
                .unwrap_err();
        assert_eq!(too_early.kind(), CrlErrorKind::Validity);

        let expired = verify_for(&real_crl_der, &infos[0], next_update).unwrap_err();
        assert_eq!(expired.kind(), CrlErrorKind::Validity);
    }

    #[test]
    fn rejects_trailing_outer_der_and_normalizes_leading_zero_serials() {
        let pki = TestNitroPki::new(Some(TEST_CRL_URL_0), None);
        let infos = CertCrlInfo::from_cert_plans(&pki.root_cert, &pki.cert_plans()).unwrap();

        let mut opts = TestCrlOptions::valid_at(TEST_NOW);
        opts.revoked_serials.push(pki.regional_serial.clone());
        let valid = pki.sign_regional_crl(&opts);

        let mut aliased = valid.clone();
        aliased.extend_from_slice(b"trailing");
        assert_eq!(
            verify_for(&aliased, &infos[0], TEST_NOW).unwrap_err().kind(),
            CrlErrorKind::Parse
        );

        // Non-Universal ASN.1 class on outer CertificateList SEQUENCE is rejected.
        for bad_seq_tag in [0x70u8, 0xb0, 0xf0] {
            let mut non_universal = valid.clone();
            non_universal[0] = bad_seq_tag;
            assert_eq!(
                verify_for(&non_universal, &infos[0], TEST_NOW).unwrap_err().kind(),
                CrlErrorKind::Parse
            );
        }

        // Non-Universal ASN.1 class on inner TBSCertList SEQUENCE is rejected.
        let (_, outer) = Any::from_der(&valid).unwrap();
        let mut bad_tbs_content = outer.data.to_vec();
        bad_tbs_content[0] = 0xb0;
        let bad_tbs = TestNitroPki::der_sequence(&bad_tbs_content);
        assert_eq!(
            verify_for(&bad_tbs, &infos[0], TEST_NOW).unwrap_err().kind(),
            CrlErrorKind::Parse
        );

        let verified = verify_for(&valid, &infos[0], TEST_NOW).unwrap();
        let mut padded_serial = vec![0x00, 0x00];
        padded_serial.extend_from_slice(&infos[0].serial_number);
        assert!(verified.is_revoked(&padded_serial));
    }

    #[test]
    fn watermark_rejects_omitted_crl_number_after_observed_number() {
        let pki = TestNitroPki::new(Some(TEST_CRL_URL_0), None);
        let infos = CertCrlInfo::from_cert_plans(&pki.root_cert, &pki.cert_plans()).unwrap();

        let mut with_num = TestCrlOptions::valid_at(TEST_NOW);
        with_num.extensions_der.push(TestNitroPki::crl_number_extension_der(42));
        let first = verify_for(&pki.sign_regional_crl(&with_num), &infos[0], TEST_NOW).unwrap();
        let mut watermark = CrlWatermark::from_crl(&first);

        let without_num = TestCrlOptions::valid_at(TEST_NOW);
        let second = verify_for(&pki.sign_regional_crl(&without_num), &infos[0], TEST_NOW).unwrap();

        let err = watermark.check_and_advance(&infos[0].crl_urls[0], &second).unwrap_err();
        assert_eq!(err.kind(), CrlErrorKind::Rollback);
        assert!(err.to_string().contains("cRLNumber omitted"), "got: {err}");
    }

    #[test]
    fn watermark_compares_multibyte_crl_numbers_and_tracks_max_next_update() {
        let pki = TestNitroPki::new(Some(TEST_CRL_URL_0), None);
        let infos = CertCrlInfo::from_cert_plans(&pki.root_cert, &pki.cert_plans()).unwrap();
        let url = &infos[0].crl_urls[0];

        // 0x80 encodes in DER with a leading 0x00 sign byte; verify it normalizes to [0x80].
        let mut v128 = TestCrlOptions::valid_at(TEST_NOW);
        v128.next_update = Some(TEST_NOW + 5_000);
        v128.extensions_der.push(TestNitroPki::crl_number_extension_der(128));
        let first = verify_for(&pki.sign_regional_crl(&v128), &infos[0], TEST_NOW).unwrap();
        assert_eq!(first.crl_number(), Some(&[0x80][..]));
        let mut watermark = CrlWatermark::from_crl(&first);
        assert_eq!(watermark.max_next_update_secs(), TEST_NOW + 5_000);

        // Newer emergency CRL with multi-byte cRLNumber 256 and a shorter nextUpdate keeps
        // max_next_update_secs pinned to the longer validity horizon.
        let mut v256 = TestCrlOptions::valid_at(TEST_NOW);
        v256.next_update = Some(TEST_NOW + 600);
        v256.extensions_der.push(TestNitroPki::crl_number_extension_der(256));
        let second = verify_for(&pki.sign_regional_crl(&v256), &infos[0], TEST_NOW).unwrap();
        watermark.check_and_advance(url, &second).unwrap();
        assert_eq!(watermark.max_next_update_secs(), TEST_NOW + 5_000);

        // Regressing from 0x0100 back to 0x80 must fail and include both values in the error.
        let err = watermark.check_and_advance(url, &first).unwrap_err();
        assert_eq!(err.kind(), CrlErrorKind::Rollback);
        let msg = err.to_string();
        assert!(msg.contains("0x80") && msg.contains("0x0100"), "got: {msg}");
    }
}
