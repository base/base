//! Certificate chain CRL distribution point and issuing parent CA key extraction.

use alloy_primitives::B256;
use p384::ecdsa::VerifyingKey as P384VerifyingKey;
use url::Url;
use x509_parser::{
    certificate::X509Certificate,
    extensions::{DistributionPointName, ParsedExtension},
    oid_registry::{
        OID_KEY_TYPE_EC_PUBLIC_KEY, OID_NIST_EC_P384, OID_X509_EXT_CRL_DISTRIBUTION_POINTS,
    },
    prelude::{FromDer, GeneralName},
};

use super::{CrlClient, CrlError, CrlErrorKind};
use crate::{CertKind, CertPlan};

/// Information extracted from a single certificate needed for CRL checking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CertCrlInfo {
    /// Position of the certificate in the chain (1-based non-root index).
    pub index: usize,
    /// Serial number of the certificate (big-endian, unsigned).
    pub serial_number: Vec<u8>,
    /// Raw DER encoding of the certificate's issuer `X509Name`.
    pub issuer_der: Vec<u8>,
    /// Uncompressed SEC1 P-384 public key bytes of the issuing parent CA.
    pub issuer_public_key: Vec<u8>,
    /// Full-scope HTTP(S) CRL distribution point URLs advertised by the certificate.
    pub crl_urls: Vec<Url>,
    /// Issuer/serial identity used by the hinted `CertManager`.
    pub revocation_id: B256,
}

impl CertCrlInfo {
    /// Extracts CRL information and issuing parent CA keys for non-root CA certificates that
    /// advertise a CRL distribution point in an authenticated registration plan.
    pub fn from_cert_plans(root_cert: &[u8], certs: &[CertPlan]) -> Result<Vec<Self>, CrlError> {
        let root = Self::parse_cert_der(root_cert, 0)?;
        let mut infos = Vec::new();
        let mut parent = Some(root);
        for (index, cert_plan) in certs.iter().enumerate() {
            if cert_plan.kind != CertKind::Ca {
                parent = None;
                continue;
            }
            let Some(parent_cert) = parent.as_ref() else {
                return Err(Self::cert_err(format!(
                    "certificate {}: parent is not a CA certificate",
                    index + 1
                )));
            };
            let cert = Self::parse_cert_der(&cert_plan.cert, index + 1)?;
            let cert_issuer = cert.tbs_certificate.issuer().as_raw();
            if parent_cert.subject().as_raw() != cert_issuer {
                return Err(Self::cert_err(format!(
                    "certificate {}: issuer does not match parent subject",
                    index + 1
                )));
            }
            let crl_urls = Self::extract_crl_distribution_points(&cert, index + 1)?;
            if !crl_urls.is_empty() {
                let issuer_public_key = Self::extract_parent_crl_signing_key(parent_cert, index)?;
                infos.push(Self {
                    index: index + 1,
                    serial_number: cert.tbs_certificate.serial.to_bytes_be(),
                    issuer_der: cert_issuer.to_vec(),
                    issuer_public_key,
                    crl_urls,
                    revocation_id: cert_plan.revocation_id,
                });
            }
            parent = Some(cert);
        }
        Ok(infos)
    }

    fn cert_err(detail: impl std::fmt::Display) -> CrlError {
        CrlError::new(CrlErrorKind::Certificate, format!("certificate parse error: {detail}"))
    }

    fn parse_cert_der(der: &[u8], cert_index: usize) -> Result<X509Certificate<'_>, CrlError> {
        let (remaining, cert) = X509Certificate::from_der(der)
            .map_err(|e| Self::cert_err(format!("certificate {cert_index}: {e}")))?;
        if !remaining.is_empty() {
            return Err(Self::cert_err(format!(
                "certificate {cert_index}: trailing DER data ({} bytes)",
                remaining.len()
            )));
        }
        Ok(cert)
    }

    fn extract_parent_crl_signing_key(
        parent: &X509Certificate<'_>,
        parent_index: usize,
    ) -> Result<Vec<u8>, CrlError> {
        let pk_alg = &parent.public_key().algorithm;
        if pk_alg.algorithm != OID_KEY_TYPE_EC_PUBLIC_KEY {
            return Err(Self::cert_err(format!(
                "parent certificate {parent_index}: unsupported public key algorithm {}",
                pk_alg.algorithm
            )));
        }
        let curve_oid =
            pk_alg.parameters.as_ref().and_then(|p| p.as_oid().ok()).ok_or_else(|| {
                Self::cert_err(format!(
                    "parent certificate {parent_index}: missing EC curve parameters OID"
                ))
            })?;
        if curve_oid != OID_NIST_EC_P384 {
            return Err(Self::cert_err(format!(
                "parent certificate {parent_index}: unsupported EC curve {curve_oid}"
            )));
        }
        let ku = parent
            .key_usage()
            .map_err(|e| {
                Self::cert_err(format!("parent certificate {parent_index}: keyUsage parse: {e}"))
            })?
            .ok_or_else(|| {
                Self::cert_err(format!(
                    "parent certificate {parent_index}: missing keyUsage extension"
                ))
            })?;
        if !ku.value.crl_sign() {
            return Err(Self::cert_err(format!(
                "parent certificate {parent_index}: keyUsage missing cRLSign"
            )));
        }
        let spki_bits = &parent.public_key().subject_public_key;
        if spki_bits.unused_bits != 0 {
            return Err(Self::cert_err(format!(
                "parent certificate {parent_index}: public key BIT STRING has {} unused bits",
                spki_bits.unused_bits
            )));
        }
        let pk_bytes = spki_bits.data.as_ref();
        if pk_bytes.len() != 97 || pk_bytes[0] != 0x04 {
            return Err(Self::cert_err(format!(
                "parent certificate {parent_index}: P-384 public key must be 97-byte uncompressed SEC1, got {} bytes",
                pk_bytes.len()
            )));
        }
        P384VerifyingKey::from_sec1_bytes(pk_bytes).map_err(|e| {
            Self::cert_err(format!(
                "parent certificate {parent_index}: invalid P-384 public key: {e}"
            ))
        })?;
        Ok(pk_bytes.to_vec())
    }

    fn extract_crl_distribution_points(
        cert: &X509Certificate<'_>,
        cert_index: usize,
    ) -> Result<Vec<Url>, CrlError> {
        let mut cdp_count = 0usize;
        let mut urls = Vec::new();
        for ext in cert.extensions() {
            if ext.oid != OID_X509_EXT_CRL_DISTRIBUTION_POINTS {
                continue;
            }
            cdp_count += 1;
            if cdp_count > 1 {
                return Err(Self::cert_err(format!(
                    "certificate {cert_index}: duplicate cRLDistributionPoints extension"
                )));
            }
            let ParsedExtension::CRLDistributionPoints(cdp) = ext.parsed_extension() else {
                return Err(Self::cert_err(format!(
                    "certificate {cert_index}: invalid cRLDistributionPoints extension"
                )));
            };
            for dp in cdp.iter() {
                if dp.reasons.is_some() || dp.crl_issuer.is_some() {
                    continue;
                }
                let Some(DistributionPointName::FullName(names)) = &dp.distribution_point else {
                    continue;
                };
                for gn in names {
                    let GeneralName::URI(uri) = gn else { continue };
                    if let Some(url) = CrlClient::parse_strict_http_url(uri) {
                        urls.push(url);
                    }
                }
            }
        }
        if cdp_count > 0 && urls.is_empty() {
            return Err(Self::cert_err(format!(
                "certificate {cert_index}: cRLDistributionPoints extension has no supported full-scope HTTP(S) URI"
            )));
        }
        Ok(urls)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{
        INTER1_EXPECTED_CRL_URL, INTER2_EXPECTED_CRL_URL, TestNitroPki, real_nitro_chain,
    };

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

    #[test]
    fn extracts_crl_distribution_point_url_and_parent_keys_from_real_nitro_chain() {
        let chain = real_nitro_chain();
        let plans: Vec<CertPlan> = chain[1..]
            .iter()
            .enumerate()
            .map(|(i, cert)| CertPlan {
                kind: if i == 3 { CertKind::Leaf } else { CertKind::Ca },
                label: format!("cert {}", i + 1),
                cert: cert.clone(),
                cert_hash: B256::ZERO,
                parent_cert_hash: B256::ZERO,
                revocation_id: B256::ZERO,
            })
            .collect();
        let infos = CertCrlInfo::from_cert_plans(&chain[0], &plans).unwrap();
        assert_eq!(infos.len(), 2);
        assert_eq!(infos[0].index, 1);
        assert_eq!(infos[0].crl_urls, vec![Url::parse(INTER1_EXPECTED_CRL_URL).unwrap()]);
        assert_eq!(infos[1].index, 2);
        assert_eq!(infos[1].crl_urls, vec![Url::parse(INTER2_EXPECTED_CRL_URL).unwrap()]);
    }

    #[test]
    fn rejects_unusable_or_duplicate_cdp_and_accepts_uppercase_http() {
        let pki = TestNitroPki::new(None, None);

        let bad_der = pki.cert_with_raw_cdp_extension(&[0xff, 0x01, 0x00]);
        let err = CertCrlInfo::from_cert_plans(&pki.root_cert, &[ca_plan(bad_der)]).unwrap_err();
        assert_eq!(err.kind(), CrlErrorKind::Certificate);

        let ldap_uri = b"ldap://example.com/a.crl";
        let ldap_cdp = TestNitroPki::der_tlv(0x86, ldap_uri);
        let full_name = TestNitroPki::der_tlv(0xa0, &ldap_cdp);
        let dp_name = TestNitroPki::der_tlv(0xa0, &full_name);
        let dp = TestNitroPki::der_sequence(&dp_name);
        let cdp = TestNitroPki::der_sequence(&dp);
        let ldap_cert = pki.cert_with_raw_cdp_extension(&cdp);
        let err = CertCrlInfo::from_cert_plans(&pki.root_cert, &[ca_plan(ldap_cert)]).unwrap_err();
        assert_eq!(err.kind(), CrlErrorKind::Certificate);

        // Scoped-only distribution point (reasons [1]) fails closed.
        let scoped_uri = TestNitroPki::der_tlv(
            0x86,
            b"http://aws-nitro-enclaves-crl.s3.amazonaws.com/crl/scoped.crl",
        );
        let scoped_dp_name = TestNitroPki::der_tlv(0xa0, &TestNitroPki::der_tlv(0xa0, &scoped_uri));
        let mut scoped_dp_body = scoped_dp_name;
        scoped_dp_body.extend_from_slice(&[0x81, 0x02, 0x07, 0x80]);
        let scoped_cdp = TestNitroPki::der_sequence(&TestNitroPki::der_sequence(&scoped_dp_body));
        let scoped_cert = pki.cert_with_raw_cdp_extension(&scoped_cdp);
        let err =
            CertCrlInfo::from_cert_plans(&pki.root_cert, &[ca_plan(scoped_cert)]).unwrap_err();
        assert_eq!(err.kind(), CrlErrorKind::Certificate);

        let dup_cdp =
            pki.cert_with_duplicate_cdp("http://aws-nitro-enclaves-crl.s3.amazonaws.com/crl/0");
        let err = CertCrlInfo::from_cert_plans(&pki.root_cert, &[ca_plan(dup_cdp)]).unwrap_err();
        assert_eq!(err.kind(), CrlErrorKind::Certificate);

        let upper_url = "HTTP://AWS-NITRO-ENCLAVES-CRL.S3.AMAZONAWS.COM/crl/test.crl";
        let upper_pki = TestNitroPki::new(Some(upper_url), None);
        let infos =
            CertCrlInfo::from_cert_plans(&upper_pki.root_cert, &upper_pki.cert_plans()).unwrap();
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].crl_urls, vec![Url::parse(upper_url).unwrap()]);

        // Multi-URI CDP preserves all full-scope HTTP(S) URIs for CrlClient allowlist selection.
        let non_allowed = b"http://example.com/internal.crl";
        let allowed = b"http://aws-nitro-enclaves-crl.s3.amazonaws.com/crl/preferred.crl";
        let mut names = TestNitroPki::der_tlv(0x86, non_allowed);
        names.extend_from_slice(&TestNitroPki::der_tlv(0x86, allowed));
        let full_name = TestNitroPki::der_tlv(0xa0, &names);
        let dp_name = TestNitroPki::der_tlv(0xa0, &full_name);
        let dp = TestNitroPki::der_sequence(&dp_name);
        let multi_cdp = TestNitroPki::der_sequence(&dp);
        let multi_cert = pki.cert_with_raw_cdp_extension(&multi_cdp);
        let infos = CertCrlInfo::from_cert_plans(&pki.root_cert, &[ca_plan(multi_cert)]).unwrap();
        assert_eq!(infos.len(), 1);
        assert_eq!(
            infos[0].crl_urls,
            vec![
                Url::parse(std::str::from_utf8(non_allowed).unwrap()).unwrap(),
                Url::parse(std::str::from_utf8(allowed).unwrap()).unwrap(),
            ]
        );
    }

    #[test]
    fn enforces_parent_linkage_crl_sign_and_uncompressed_spki() {
        let pki =
            TestNitroPki::new(Some("http://aws-nitro-enclaves-crl.s3.amazonaws.com/crl/0"), None);
        let plans = pki.cert_plans();

        // Missing cRLSign is rejected when child has a CDP URL.
        let no_crl_sign_root = pki.root_cert_without_crl_sign();
        let err = CertCrlInfo::from_cert_plans(&no_crl_sign_root, &[plans[0].clone()]).unwrap_err();
        assert_eq!(err.kind(), CrlErrorKind::Certificate);

        // Missing cRLSign is allowed when child has no CDP URL.
        let no_cdp_pki = TestNitroPki::new(None, None);
        let no_cdp_plans = no_cdp_pki.cert_plans();
        let infos = CertCrlInfo::from_cert_plans(
            &no_cdp_pki.root_cert_without_crl_sign(),
            &[no_cdp_plans[0].clone()],
        )
        .unwrap();
        assert!(infos.is_empty());

        // Non-CA preceding a CA breaks parent linkage.
        let non_ca_parent = vec![plans[3].clone(), plans[1].clone()];
        let err = CertCrlInfo::from_cert_plans(&pki.root_cert, &non_ca_parent).unwrap_err();
        assert_eq!(err.kind(), CrlErrorKind::Certificate);

        // Parent subject != child issuer is rejected.
        let err = CertCrlInfo::from_cert_plans(&pki.root_cert, &[plans[1].clone()]).unwrap_err();
        assert_eq!(err.kind(), CrlErrorKind::Certificate);

        // Compressed SEC1 parent key is rejected.
        let compressed_root = pki.root_cert_with_compressed_spki();
        let err = CertCrlInfo::from_cert_plans(&compressed_root, &[plans[0].clone()]).unwrap_err();
        assert_eq!(err.kind(), CrlErrorKind::Certificate);

        // Non-zero unused bits in parent SPKI BIT STRING is rejected.
        let bad_spki_root = pki.root_cert_with_spki_unused_bits(1);
        let err = CertCrlInfo::from_cert_plans(&bad_spki_root, &[plans[0].clone()]).unwrap_err();
        assert_eq!(err.kind(), CrlErrorKind::Certificate);
    }

    #[test]
    fn trailing_der_certificate_alias_returns_cert_parse_error() {
        let mut chain = real_nitro_chain();
        let root = chain[0].clone();
        let mut cert = chain.swap_remove(1);
        cert.extend_from_slice(b"chain-4256-trailing-der");
        let err = CertCrlInfo::from_cert_plans(&root, &[ca_plan(cert)]).unwrap_err();
        assert_eq!(err.kind(), CrlErrorKind::Certificate);
    }
}
