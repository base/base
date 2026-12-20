//! Synthetic P-384 Nitro-shaped X.509 PKI and `COSE_Sign1` attestation fixtures for tests.

use alloy_primitives::{Address, B256, keccak256};
use ciborium::value::Value;
use p384::ecdsa::{DerSignature, Signature, SigningKey, signature::Signer};

use crate::{
    AttestationPlanner, CertKind, CertPlan, RegistrationPlan,
    test_utils::{public_key_from_private, signer_from_private_key},
};

/// DER-encoded `AlgorithmIdentifier` for `ecdsa-with-SHA384` (OID 1.2.840.10045.4.3.3).
const ECDSA_SHA384_ALG_ID: [u8; 12] =
    [0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x03];

/// DER-encoded `AlgorithmIdentifier` for EC public key on curve P-384 (`secp384r1`).
const EC_P384_PUBKEY_ALG_ID: [u8; 18] = [
    0x30, 0x10, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x05, 0x2b, 0x81, 0x04,
    0x00, 0x22,
];

/// Parameters for constructing a synthetic X.509 v3 test certificate.
#[derive(Debug)]
pub struct TestCertSpec<'a> {
    /// Certificate serial number (big-endian unsigned).
    pub serial: &'a [u8],
    /// DER-encoded issuer distinguished name.
    pub issuer_dn: &'a [u8],
    /// DER-encoded subject distinguished name.
    pub subject_dn: &'a [u8],
    /// Validity `notBefore` Unix timestamp in seconds.
    pub not_before: i64,
    /// Validity `notAfter` Unix timestamp in seconds.
    pub not_after: i64,
    /// Whether `basicConstraints` sets `cA = TRUE`.
    pub is_ca: bool,
    /// Optional `pathLenConstraint` when `is_ca` is true.
    pub path_len: Option<u8>,
    /// Whether `keyUsage` includes `cRLSign`.
    pub crl_sign: bool,
    /// Optional HTTP(S) `cRLDistributionPoints` URI.
    pub crl_url: Option<&'a str>,
}

/// Self-contained P-384 Nitro-shaped test PKI with real X.509 v3 certificates and signed
/// `COSE_Sign1` attestations.
#[derive(Debug)]
pub struct TestNitroPki {
    /// Root CA signing key (signs Regional CA).
    pub root_key: SigningKey,
    /// Regional CA signing key (signs Zonal CA).
    pub regional_key: SigningKey,
    /// Zonal CA signing key (signs Instance CA).
    pub zonal_key: SigningKey,
    /// Instance CA signing key (signs Leaf certificate).
    pub instance_key: SigningKey,
    /// Leaf certificate signing key (signs COSE attestation).
    pub leaf_key: SigningKey,
    /// DER-encoded Root CA certificate.
    pub root_cert: Vec<u8>,
    /// DER-encoded Regional CA certificate.
    pub regional_cert: Vec<u8>,
    /// DER-encoded Zonal CA certificate.
    pub zonal_cert: Vec<u8>,
    /// DER-encoded Instance CA certificate.
    pub instance_cert: Vec<u8>,
    /// DER-encoded Leaf certificate.
    pub leaf_cert: Vec<u8>,
    /// Full-DER keccak256 hash of `root_cert`.
    pub root_cert_hash: B256,
    /// Serial number of Regional CA (big-endian unsigned).
    pub regional_serial: Vec<u8>,
    /// Serial number of Zonal CA (big-endian unsigned).
    pub zonal_serial: Vec<u8>,
}

impl TestNitroPki {
    /// Generates a full 5-certificate P-384 Nitro-shaped PKI whose Regional and Zonal CAs
    /// advertise `regional_crl_url` and `zonal_crl_url`.
    pub fn new(regional_crl_url: Option<&str>, zonal_crl_url: Option<&str>) -> Self {
        let root_key = deterministic_p384_key(0x11);
        let regional_key = deterministic_p384_key(0x22);
        let zonal_key = deterministic_p384_key(0x33);
        let instance_key = deterministic_p384_key(0x44);
        let leaf_key = deterministic_p384_key(0x55);

        let not_before = 1_577_836_800; // 2020-01-01T00:00:00Z
        let not_after = 2_524_608_000; // 2050-01-01T00:00:00Z

        let root_dn = der_cn_name("test.aws.nitro-enclaves.root");
        let regional_dn = der_cn_name("test.us-east-1.aws.nitro-enclaves");
        let zonal_dn = der_cn_name("test.zonal.us-east-1.aws.nitro-enclaves");
        let instance_dn = der_cn_name("test.instance.us-east-1.aws.nitro-enclaves");
        let leaf_dn = der_cn_name("test.leaf.us-east-1.aws.nitro-enclaves");

        let regional_serial = vec![0x80, 0x01, 0x02, 0x03];
        let zonal_serial = vec![0x04, 0x05, 0x06, 0x07];

        let root_cert = build_x509_cert(
            &TestCertSpec {
                serial: &[0x01],
                issuer_dn: &root_dn,
                subject_dn: &root_dn,
                not_before,
                not_after,
                is_ca: true,
                path_len: Some(3),
                crl_sign: true,
                crl_url: None,
            },
            &root_key,
            &root_key,
        );
        let regional_cert = build_x509_cert(
            &TestCertSpec {
                serial: &regional_serial,
                issuer_dn: &root_dn,
                subject_dn: &regional_dn,
                not_before,
                not_after,
                is_ca: true,
                path_len: Some(2),
                crl_sign: true,
                crl_url: regional_crl_url,
            },
            &regional_key,
            &root_key,
        );
        let zonal_cert = build_x509_cert(
            &TestCertSpec {
                serial: &zonal_serial,
                issuer_dn: &regional_dn,
                subject_dn: &zonal_dn,
                not_before,
                not_after,
                is_ca: true,
                path_len: Some(1),
                crl_sign: true,
                crl_url: zonal_crl_url,
            },
            &zonal_key,
            &regional_key,
        );
        let instance_cert = build_x509_cert(
            &TestCertSpec {
                serial: &[0x08, 0x09],
                issuer_dn: &zonal_dn,
                subject_dn: &instance_dn,
                not_before,
                not_after,
                is_ca: true,
                path_len: Some(0),
                crl_sign: false,
                crl_url: None,
            },
            &instance_key,
            &zonal_key,
        );
        let leaf_cert = build_x509_cert(
            &TestCertSpec {
                serial: &[0x0a, 0x0b],
                issuer_dn: &instance_dn,
                subject_dn: &leaf_dn,
                not_before,
                not_after,
                is_ca: false,
                path_len: None,
                crl_sign: false,
                crl_url: None,
            },
            &leaf_key,
            &instance_key,
        );

        let root_cert_hash = keccak256(&root_cert);
        Self {
            root_key,
            regional_key,
            zonal_key,
            instance_key,
            leaf_key,
            root_cert,
            regional_cert,
            zonal_cert,
            instance_cert,
            leaf_cert,
            root_cert_hash,
            regional_serial,
            zonal_serial,
        }
    }

    /// Builds a valid signed Nitro `COSE_Sign1` attestation and its [`RegistrationPlan`].
    pub fn signed_attestation(
        &self,
        signer_private_key: &[u8; 32],
        nonce: Option<&[u8]>,
        timestamp_ms: u64,
    ) -> (Vec<u8>, RegistrationPlan, Address) {
        let signer = signer_from_private_key(signer_private_key);
        let public_key = public_key_from_private(signer_private_key);

        let payload = Value::Map(vec![
            (Value::Text("module_id".into()), Value::Text("i-test-enc01".into())),
            (Value::Text("digest".into()), Value::Text("SHA384".into())),
            (Value::Text("timestamp".into()), Value::Integer(timestamp_ms.into())),
            (
                Value::Text("pcrs".into()),
                Value::Map(vec![(Value::Integer(0.into()), Value::Bytes(vec![0x42; 48]))]),
            ),
            (Value::Text("certificate".into()), Value::Bytes(self.leaf_cert.clone())),
            (
                Value::Text("cabundle".into()),
                Value::Array(vec![
                    Value::Bytes(self.root_cert.clone()),
                    Value::Bytes(self.regional_cert.clone()),
                    Value::Bytes(self.zonal_cert.clone()),
                    Value::Bytes(self.instance_cert.clone()),
                ]),
            ),
            (Value::Text("public_key".into()), Value::Bytes(public_key)),
            (Value::Text("user_data".into()), Value::Null),
            (
                Value::Text("nonce".into()),
                nonce.map_or(Value::Null, |bytes| Value::Bytes(bytes.to_vec())),
            ),
        ]);
        let mut encoded_payload = Vec::new();
        ciborium::ser::into_writer(&payload, &mut encoded_payload).unwrap();

        // Protected header: {1: -35} (ES384).
        let protected = vec![0xa1, 0x01, 0x38, 0x22];
        let sig_structure = Value::Array(vec![
            Value::Text("Signature1".into()),
            Value::Bytes(protected.clone()),
            Value::Bytes(Vec::new()),
            Value::Bytes(encoded_payload.clone()),
        ]);
        let mut tbs = Vec::new();
        ciborium::ser::into_writer(&sig_structure, &mut tbs).unwrap();

        let signature: Signature = self.leaf_key.sign(&tbs);
        let envelope = Value::Array(vec![
            Value::Bytes(protected),
            Value::Map(vec![]),
            Value::Bytes(encoded_payload),
            Value::Bytes(signature.to_bytes().to_vec()),
        ]);
        let mut attestation = Vec::new();
        ciborium::ser::into_writer(&envelope, &mut attestation).unwrap();

        let plan = AttestationPlanner::prepare_registration_plan_for_root(
            &attestation,
            self.root_cert_hash,
        )
        .unwrap();
        (attestation, plan, signer)
    }

    /// Builds [`CertPlan`] entries for the chain (Regional CA, Zonal CA, Instance CA, Leaf).
    pub fn cert_plans(&self) -> Vec<CertPlan> {
        let mut parent = self.root_cert_hash;
        let specs = [
            (CertKind::Ca, "regional CA", &self.regional_cert),
            (CertKind::Ca, "zonal CA", &self.zonal_cert),
            (CertKind::Ca, "issuer / instance CA", &self.instance_cert),
            (CertKind::Leaf, "client / leaf cert", &self.leaf_cert),
        ];
        specs
            .into_iter()
            .map(|(kind, label, cert)| {
                let (cert_hash, revocation_id) = crate::CertManagerKeys::keys(cert).unwrap();
                let plan = CertPlan {
                    kind,
                    label: label.into(),
                    cert: cert.clone(),
                    cert_hash,
                    parent_cert_hash: parent,
                    revocation_id,
                };
                parent = cert_hash;
                plan
            })
            .collect()
    }
}

fn deterministic_p384_key(seed: u8) -> SigningKey {
    let mut bytes = [0u8; 48];
    bytes[47] = seed;
    bytes[0] = seed;
    SigningKey::from_slice(&bytes).unwrap()
}

fn build_x509_cert(
    spec: &TestCertSpec<'_>,
    subject_key: &SigningKey,
    issuer_key: &SigningKey,
) -> Vec<u8> {
    let mut tbs_content = Vec::new();
    // [0] EXPLICIT INTEGER 2 (X.509 v3)
    tbs_content.extend_from_slice(&[0xa0, 0x03, 0x02, 0x01, 0x02]);
    tbs_content.extend_from_slice(&der_integer(spec.serial));
    tbs_content.extend_from_slice(&ECDSA_SHA384_ALG_ID);
    tbs_content.extend_from_slice(spec.issuer_dn);

    let mut validity = der_time(spec.not_before);
    validity.extend_from_slice(&der_time(spec.not_after));
    tbs_content.extend_from_slice(&der_sequence(&validity));
    tbs_content.extend_from_slice(spec.subject_dn);

    let pubkey_bytes = subject_key.verifying_key().to_encoded_point(false);
    let mut spki = EC_P384_PUBKEY_ALG_ID.to_vec();
    spki.extend_from_slice(&der_bit_string(pubkey_bytes.as_bytes()));
    tbs_content.extend_from_slice(&der_sequence(&spki));

    let mut extensions = Vec::new();
    // basicConstraints (OID 2.5.29.19, critical)
    let bc_val = if spec.is_ca {
        let mut bc = vec![0x01, 0x01, 0xff]; // cA = TRUE
        if let Some(len) = spec.path_len {
            bc.extend_from_slice(&der_integer(&[len]));
        }
        der_sequence(&bc)
    } else {
        der_sequence(&[])
    };
    extensions.extend_from_slice(&der_extension(&[0x55, 0x1d, 0x13], true, &bc_val));

    // keyUsage (OID 2.5.29.15, critical)
    let ku_val = if spec.is_ca {
        if spec.crl_sign {
            // digitalSignature (0) | keyCertSign (5) | cRLSign (6) -> 0x86, 1 unused bit
            vec![0x03, 0x02, 0x01, 0x86]
        } else {
            // keyCertSign (5) -> 0x04, 2 unused bits
            vec![0x03, 0x02, 0x02, 0x04]
        }
    } else {
        // digitalSignature (0) -> 0x80, 7 unused bits
        vec![0x03, 0x02, 0x07, 0x80]
    };
    extensions.extend_from_slice(&der_extension(&[0x55, 0x1d, 0x0f], true, &ku_val));

    // cRLDistributionPoints (OID 2.5.29.31, non-critical)
    if let Some(url) = spec.crl_url {
        let uri = der_tlv(0x86, url.as_bytes());
        let full_name = der_tlv(0xa0, &uri);
        let dp_name = der_tlv(0xa0, &full_name);
        let dp = der_sequence(&dp_name);
        let cdp = der_sequence(&dp);
        extensions.extend_from_slice(&der_extension(&[0x55, 0x1d, 0x1f], false, &cdp));
    }

    tbs_content.extend_from_slice(&der_tlv(0xa3, &der_sequence(&extensions)));

    let tbs = der_sequence(&tbs_content);
    let sig: DerSignature = issuer_key.sign(&tbs);
    let mut cert_content = tbs;
    cert_content.extend_from_slice(&ECDSA_SHA384_ALG_ID);
    cert_content.extend_from_slice(&der_bit_string(sig.as_bytes()));
    der_sequence(&cert_content)
}

fn der_extension(oid: &[u8], critical: bool, value: &[u8]) -> Vec<u8> {
    let mut content = der_tlv(0x06, oid);
    if critical {
        content.extend_from_slice(&[0x01, 0x01, 0xff]);
    }
    content.extend_from_slice(&der_tlv(0x04, value));
    der_sequence(&content)
}

fn der_cn_name(cn: &str) -> Vec<u8> {
    let mut attr = der_tlv(0x06, &[0x55, 0x04, 0x03]); // commonName (2.5.4.3)
    attr.extend_from_slice(&der_tlv(0x0c, cn.as_bytes())); // UTF8String
    der_sequence(&der_tlv(0x31, &der_sequence(&attr)))
}

fn der_len(len: usize) -> Vec<u8> {
    if len < 0x80 {
        vec![len as u8]
    } else if len <= 0xff {
        vec![0x81, len as u8]
    } else if len <= 0xffff {
        vec![0x82, (len >> 8) as u8, len as u8]
    } else {
        vec![0x83, (len >> 16) as u8, (len >> 8) as u8, len as u8]
    }
}

fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + 4 + content.len());
    out.push(tag);
    out.extend_from_slice(&der_len(content.len()));
    out.extend_from_slice(content);
    out
}

fn der_sequence(content: &[u8]) -> Vec<u8> {
    der_tlv(0x30, content)
}

fn der_integer(be_unsigned: &[u8]) -> Vec<u8> {
    let mut content = Vec::with_capacity(be_unsigned.len() + 1);
    if be_unsigned.is_empty() || be_unsigned[0] & 0x80 != 0 {
        content.push(0x00);
    }
    content.extend_from_slice(be_unsigned);
    der_tlv(0x02, &content)
}

fn der_bit_string(bytes: &[u8]) -> Vec<u8> {
    let mut content = Vec::with_capacity(bytes.len() + 1);
    content.push(0x00); // 0 unused bits
    content.extend_from_slice(bytes);
    der_tlv(0x03, &content)
}

fn der_time(unix_secs: i64) -> Vec<u8> {
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant's civil_from_days algorithm (days since 1970-01-01).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);

    if (1950..=2049).contains(&year) {
        let s = format!(
            "{:02}{:02}{:02}{:02}{:02}{:02}Z",
            year % 100,
            month,
            day,
            hour,
            minute,
            second
        );
        der_tlv(0x17, s.as_bytes())
    } else {
        let s = format!("{year:04}{month:02}{day:02}{hour:02}{minute:02}{second:02}Z");
        der_tlv(0x18, s.as_bytes())
    }
}
