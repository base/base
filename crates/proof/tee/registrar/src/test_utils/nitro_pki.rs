//! Synthetic P-384 Nitro-shaped X.509 PKI, signed CRL, and `COSE_Sign1` attestation fixtures for tests.

use alloy_primitives::{B256, keccak256};
use ciborium::value::Value;
use p384::ecdsa::{
    DerSignature, Signature, SigningKey,
    signature::{Signer, hazmat::PrehashSigner},
};
use sha2::{Digest, Sha256, Sha512};
use x509_parser::{certificate::X509Certificate, prelude::FromDer};

use crate::{
    AttestationPlanner, CertKind, CertPlan, RegistrationPlan, test_utils::public_key_from_private,
};

/// DER-encoded `AlgorithmIdentifier` for `ecdsa-with-SHA384` (OID 1.2.840.10045.4.3.3).
const ECDSA_SHA384_ALG_ID: [u8; 12] =
    [0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x03];

/// DER-encoded `AlgorithmIdentifier` for `ecdsa-with-SHA256` (OID 1.2.840.10045.4.3.2).
const ECDSA_SHA256_ALG_ID: [u8; 12] =
    [0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];

/// DER-encoded `AlgorithmIdentifier` for `ecdsa-with-SHA512` (OID 1.2.840.10045.4.3.4).
const ECDSA_SHA512_ALG_ID: [u8; 12] =
    [0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x04];

/// DER-encoded `AlgorithmIdentifier` for `ecdsa-with-SHA1` (OID 1.2.840.10045.4.1).
const ECDSA_SHA1_ALG_ID: [u8; 11] =
    [0x30, 0x09, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x01];

/// DER-encoded `AlgorithmIdentifier` for `ecdsa-with-SHA384` with an illegal `NULL` parameter.
const ECDSA_SHA384_NULL_PARAMS_ALG_ID: [u8; 14] =
    [0x30, 0x0c, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x03, 0x05, 0x00];

/// DER-encoded `AlgorithmIdentifier` for EC public key on curve P-384 (`secp384r1`).
const EC_P384_PUBKEY_ALG_ID: [u8; 18] = [
    0x30, 0x10, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x05, 0x2b, 0x81, 0x04,
    0x00, 0x22,
];

/// DER `UTCTime` for `2020-01-01T00:00:00Z`.
const CERT_NOT_BEFORE_DER: &[u8] = b"\x17\x0d200101000000Z";

/// DER `GeneralizedTime` for `2050-01-01T00:00:00Z`.
const CERT_NOT_AFTER_DER: &[u8] = b"\x18\x0f20500101000000Z";

/// Signature algorithm encoded in test CRLs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TestCrlSigAlg {
    /// `ecdsa-with-SHA384` with absent parameters.
    EcdsaSha384,
    /// `ecdsa-with-SHA256` with absent parameters (used by live AWS Nitro Root CRLs).
    EcdsaSha256,
    /// `ecdsa-with-SHA512` with absent parameters.
    EcdsaSha512,
    /// Unsupported `ecdsa-with-SHA1`.
    EcdsaSha1,
    /// `ecdsa-with-SHA384` with forbidden `NULL` parameters.
    EcdsaSha384NullParams,
}

impl TestCrlSigAlg {
    const fn alg_id_der(self) -> &'static [u8] {
        match self {
            Self::EcdsaSha384 => &ECDSA_SHA384_ALG_ID,
            Self::EcdsaSha256 => &ECDSA_SHA256_ALG_ID,
            Self::EcdsaSha512 => &ECDSA_SHA512_ALG_ID,
            Self::EcdsaSha1 => &ECDSA_SHA1_ALG_ID,
            Self::EcdsaSha384NullParams => &ECDSA_SHA384_NULL_PARAMS_ALG_ID,
        }
    }
}

/// Options for building a DER-encoded X.509 v2 CRL in tests.
#[derive(Clone, Debug)]
pub struct TestCrlOptions {
    /// CRL `thisUpdate` timestamp in Unix seconds.
    pub this_update: i64,
    /// Optional CRL `nextUpdate` timestamp in Unix seconds.
    pub next_update: Option<i64>,
    /// Revoked certificate serial numbers (big-endian unsigned).
    pub revoked_serials: Vec<Vec<u8>>,
    /// Override the CRL issuer DER (defaults to the signing CA's subject).
    pub issuer_der_override: Option<Vec<u8>>,
    /// Algorithm encoded in `tbsCertList.signature`.
    pub tbs_alg: TestCrlSigAlg,
    /// Algorithm encoded in outer `CertificateList.signatureAlgorithm`.
    pub outer_alg: TestCrlSigAlg,
    /// Digest used when signing `tbsCertList` (defaults to matching `outer_alg`).
    pub signing_alg: TestCrlSigAlg,
    /// Corrupt one byte of the signature value after signing.
    pub corrupt_signature: bool,
    /// Number of unused bits to encode in the CRL signature BIT STRING header (must be 0 for valid CRLs).
    pub sig_unused_bits: u8,
    /// Optional raw DER-encoded CRL extensions to include in `[0] EXPLICIT`.
    pub extensions_der: Vec<Vec<u8>>,
    /// Optional explicit CRL version override: `Some(None)` omits version (v1), `Some(Some(v))` encodes `v`.
    pub version_override: Option<Option<u8>>,
    /// Optional raw DER-encoded extensions attached to each revoked certificate entry.
    pub entry_extensions_der: Vec<Vec<u8>>,
}

impl TestCrlOptions {
    /// Fresh valid CRL options centered around `now_secs`.
    pub fn valid_at(now_secs: i64) -> Self {
        Self {
            this_update: now_secs - 60,
            next_update: Some(now_secs + 3600),
            revoked_serials: Vec::new(),
            issuer_der_override: None,
            tbs_alg: TestCrlSigAlg::EcdsaSha384,
            outer_alg: TestCrlSigAlg::EcdsaSha384,
            signing_alg: TestCrlSigAlg::EcdsaSha384,
            corrupt_signature: false,
            sig_unused_bits: 0,
            extensions_der: Vec::new(),
            version_override: None,
            entry_extensions_der: Vec::new(),
        }
    }
}

/// Self-contained P-384 Nitro-shaped test PKI with real X.509 v3 certificates,
/// P-384 signed X.509 v2 CRLs, and signed `COSE_Sign1` attestations.
#[derive(Debug)]
pub struct TestNitroPki {
    /// Root CA signing key (signs Regional CA and Regional CA's CRL).
    pub root_key: SigningKey,
    /// Regional CA signing key (signs Zonal CA and Zonal CA's CRL).
    pub regional_key: SigningKey,
    /// Zonal CA signing key (signs Instance CA).
    pub zonal_key: SigningKey,
    leaf_key: SigningKey,
    /// DER-encoded Root CA certificate.
    pub root_cert: Vec<u8>,
    /// DER-encoded Regional CA certificate.
    pub regional_cert: Vec<u8>,
    zonal_cert: Vec<u8>,
    instance_cert: Vec<u8>,
    leaf_cert: Vec<u8>,
    /// Full-DER keccak256 hash of the synthetic root certificate.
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

        let root_dn = der_cn_name("test.aws.nitro-enclaves.root");
        let regional_dn = der_cn_name("test.us-east-1.aws.nitro-enclaves");
        let zonal_dn = der_cn_name("test.zonal.us-east-1.aws.nitro-enclaves");
        let instance_dn = der_cn_name("test.instance.us-east-1.aws.nitro-enclaves");
        let leaf_dn = der_cn_name("test.leaf.us-east-1.aws.nitro-enclaves");

        let regional_serial = vec![0x80, 0x01, 0x02, 0x03];
        let zonal_serial = vec![0x04, 0x05, 0x06, 0x07];

        let root_cert = build_x509_cert(
            &[0x01],
            (&root_dn, &root_key),
            (&root_dn, &root_key),
            Some(3),
            None,
            None,
        );
        let regional_cert = build_x509_cert(
            &regional_serial,
            (&root_dn, &root_key),
            (&regional_dn, &regional_key),
            Some(2),
            regional_crl_url,
            None,
        );
        let zonal_cert = build_x509_cert(
            &zonal_serial,
            (&regional_dn, &regional_key),
            (&zonal_dn, &zonal_key),
            Some(1),
            zonal_crl_url,
            None,
        );
        let instance_cert = build_x509_cert(
            &[0x08, 0x09],
            (&zonal_dn, &zonal_key),
            (&instance_dn, &instance_key),
            Some(0),
            None,
            None,
        );
        let leaf_cert = build_x509_cert(
            &[0x0a, 0x0b],
            (&instance_dn, &instance_key),
            (&leaf_dn, &leaf_key),
            None,
            None,
            None,
        );

        let root_cert_hash = keccak256(&root_cert);
        Self {
            root_key,
            regional_key,
            zonal_key,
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

    /// Builds `CertPlan` entries matching this PKI's non-root chain (`regional`, `zonal`, `instance`, `leaf`).
    pub fn cert_plans(&self) -> Vec<CertPlan> {
        [
            (CertKind::Ca, "regional CA", &self.regional_cert),
            (CertKind::Ca, "zonal CA", &self.zonal_cert),
            (CertKind::Ca, "issuer / instance CA", &self.instance_cert),
            (CertKind::Leaf, "client / leaf cert", &self.leaf_cert),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (kind, label, cert))| CertPlan {
            kind,
            label: label.into(),
            cert: cert.clone(),
            cert_hash: B256::repeat_byte((i + 1) as u8),
            parent_cert_hash: B256::repeat_byte(i as u8),
            revocation_id: B256::repeat_byte((0x10 + i) as u8),
        })
        .collect()
    }

    /// Builds a valid signed Nitro `COSE_Sign1` attestation and its [`RegistrationPlan`].
    pub fn signed_attestation(
        &self,
        signer_private_key: &[u8; 32],
        nonce: Option<&[u8]>,
        timestamp_ms: u64,
    ) -> (Vec<u8>, RegistrationPlan) {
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
        (attestation, plan)
    }

    /// Signs a CRL for the Regional CA (issued by the Root CA).
    pub fn sign_regional_crl(&self, opts: &TestCrlOptions) -> Vec<u8> {
        Self::sign_crl(&self.root_key, &self.root_cert, opts)
    }

    /// Signs a CRL for the Zonal CA (issued by the Regional CA).
    pub fn sign_zonal_crl(&self, opts: &TestCrlOptions) -> Vec<u8> {
        Self::sign_crl(&self.regional_key, &self.regional_cert, opts)
    }

    /// Builds and signs a DER-encoded X.509 CRL using `signing_key` and `issuer_cert_der`'s subject.
    pub fn sign_crl(
        signing_key: &SigningKey,
        issuer_cert_der: &[u8],
        opts: &TestCrlOptions,
    ) -> Vec<u8> {
        let (_, issuer_cert) = X509Certificate::from_der(issuer_cert_der).unwrap();
        let issuer_der =
            opts.issuer_der_override.as_deref().unwrap_or_else(|| issuer_cert.subject().as_raw());

        let mut tbs_content = Vec::new();
        match opts.version_override {
            None => tbs_content.extend_from_slice(&[0x02, 0x01, 0x01]),
            Some(None) => {}
            Some(Some(version)) => tbs_content.extend_from_slice(&[0x02, 0x01, version]),
        }
        tbs_content.extend_from_slice(opts.tbs_alg.alg_id_der());
        tbs_content.extend_from_slice(issuer_der);
        tbs_content.extend_from_slice(&der_time(opts.this_update));
        if let Some(next_update) = opts.next_update {
            tbs_content.extend_from_slice(&der_time(next_update));
        }

        if !opts.revoked_serials.is_empty() {
            let mut entries = Vec::new();
            let rev_date = der_time(opts.this_update);
            for serial in &opts.revoked_serials {
                let mut entry = der_integer(serial);
                entry.extend_from_slice(&rev_date);
                if !opts.entry_extensions_der.is_empty() {
                    let mut entry_exts = Vec::new();
                    for ext in &opts.entry_extensions_der {
                        entry_exts.extend_from_slice(ext);
                    }
                    entry.extend_from_slice(&der_sequence(&entry_exts));
                }
                entries.extend_from_slice(&der_sequence(&entry));
            }
            tbs_content.extend_from_slice(&der_sequence(&entries));
        }

        if !opts.extensions_der.is_empty() {
            let mut exts = Vec::new();
            for ext in &opts.extensions_der {
                exts.extend_from_slice(ext);
            }
            tbs_content.extend_from_slice(&der_tlv(0xa0, &der_sequence(&exts)));
        }

        let tbs = der_sequence(&tbs_content);
        let sig: DerSignature = match opts.signing_alg {
            TestCrlSigAlg::EcdsaSha256 => {
                let digest = Sha256::digest(&tbs);
                let raw: Signature = signing_key.sign_prehash(&digest).unwrap();
                raw.to_der()
            }
            TestCrlSigAlg::EcdsaSha512 => {
                let digest = Sha512::digest(&tbs);
                let raw: Signature = signing_key.sign_prehash(&digest).unwrap();
                raw.to_der()
            }
            TestCrlSigAlg::EcdsaSha384
            | TestCrlSigAlg::EcdsaSha1
            | TestCrlSigAlg::EcdsaSha384NullParams => signing_key.sign(&tbs),
        };
        let mut sig_bytes = sig.as_bytes().to_vec();
        if opts.corrupt_signature {
            let last = sig_bytes.len() - 1;
            sig_bytes[last] ^= 0xff;
        }

        let mut crl_content = tbs;
        crl_content.extend_from_slice(opts.outer_alg.alg_id_der());
        crl_content
            .extend_from_slice(&der_bit_string_with_unused(&sig_bytes, opts.sig_unused_bits));
        der_sequence(&crl_content)
    }

    /// Builds a critical X.509 extension DER.
    pub fn critical_extension_der(oid_bytes: &[u8], value: &[u8]) -> Vec<u8> {
        der_extension(oid_bytes, true, value)
    }

    /// Builds a non-critical X.509 extension DER.
    pub fn non_critical_extension_der(oid_bytes: &[u8], value: &[u8]) -> Vec<u8> {
        der_extension(oid_bytes, false, value)
    }

    /// Builds a non-critical `cRLNumber` (OID 2.5.29.20) CRL extension DER.
    pub fn crl_number_extension_der(number: u64) -> Vec<u8> {
        let bytes = number.to_be_bytes();
        let trimmed = bytes.iter().position(|&b| b != 0).map_or(&bytes[7..], |i| &bytes[i..]);
        der_extension(&[0x55, 0x1d, 0x14], false, &der_integer(trimmed))
    }

    /// Builds a DER-encoded X.509 v3 certificate with custom raw `cRLDistributionPoints` extension bytes.
    pub fn cert_with_raw_cdp_extension(&self, raw_cdp_value: &[u8]) -> Vec<u8> {
        let root_dn = der_cn_name("test.aws.nitro-enclaves.root");
        let subject_dn = der_cn_name("test.custom-cdp.aws.nitro-enclaves");
        build_x509_cert(
            &[0x42, 0x43],
            (&root_dn, &self.root_key),
            (&subject_dn, &self.regional_key),
            Some(2),
            None,
            Some(raw_cdp_value),
        )
    }

    /// Builds a DER-encoded X.509 v3 certificate with two `cRLDistributionPoints` extensions.
    pub fn cert_with_duplicate_cdp(&self, url: &str) -> Vec<u8> {
        let root_dn = der_cn_name("test.aws.nitro-enclaves.root");
        let subject_dn = der_cn_name("test.dup-cdp.aws.nitro-enclaves");
        let uri = der_tlv(0x86, url.as_bytes());
        let cdp = der_sequence(&der_sequence(&der_tlv(0xa0, &der_tlv(0xa0, &uri))));
        let ext = der_extension(&[0x55, 0x1d, 0x1f], false, &cdp);
        build_x509_cert_with_options(
            &[0x42, 0x44],
            (&root_dn, &self.root_key),
            (&subject_dn, &self.regional_key),
            Some(2),
            &TestCertOptions {
                extra_extensions: &[ext.clone(), ext],
                ..TestCertOptions::default()
            },
        )
    }

    /// Builds a copy of the synthetic Root CA certificate without the `cRLSign` keyUsage bit.
    pub fn root_cert_without_crl_sign(&self) -> Vec<u8> {
        let root_dn = der_cn_name("test.aws.nitro-enclaves.root");
        build_x509_cert_with_options(
            &[0x01],
            (&root_dn, &self.root_key),
            (&root_dn, &self.root_key),
            Some(3),
            &TestCertOptions { include_crl_sign: false, ..TestCertOptions::default() },
        )
    }

    /// Builds a copy of the synthetic Root CA certificate with a compressed SEC1 P-384 public key.
    pub fn root_cert_with_compressed_spki(&self) -> Vec<u8> {
        let root_dn = der_cn_name("test.aws.nitro-enclaves.root");
        build_x509_cert_with_options(
            &[0x01],
            (&root_dn, &self.root_key),
            (&root_dn, &self.root_key),
            Some(3),
            &TestCertOptions { compressed_spki: true, ..TestCertOptions::default() },
        )
    }

    /// Builds a copy of the synthetic Root CA certificate with `unused_bits` set in its SPKI BIT STRING.
    pub fn root_cert_with_spki_unused_bits(&self, unused_bits: u8) -> Vec<u8> {
        let root_dn = der_cn_name("test.aws.nitro-enclaves.root");
        build_x509_cert_with_options(
            &[0x01],
            (&root_dn, &self.root_key),
            (&root_dn, &self.root_key),
            Some(3),
            &TestCertOptions { spki_unused_bits: unused_bits, ..TestCertOptions::default() },
        )
    }

    /// Builds a critical `issuingDistributionPoint` (OID 2.5.29.28) CRL extension DER.
    pub fn issuing_distribution_point_der(
        uri: Option<&str>,
        only_contains_user_certs: bool,
        only_contains_ca_certs: bool,
        indirect_crl: bool,
    ) -> Vec<u8> {
        let mut fields = Vec::new();
        if let Some(uri) = uri {
            let gn_uri = der_tlv(0x86, uri.as_bytes());
            let full_name = der_tlv(0xa0, &gn_uri);
            fields.extend_from_slice(&der_tlv(0xa0, &full_name));
        }
        if only_contains_user_certs {
            fields.extend_from_slice(&[0x81, 0x01, 0xff]);
        }
        if only_contains_ca_certs {
            fields.extend_from_slice(&[0x82, 0x01, 0xff]);
        }
        if indirect_crl {
            fields.extend_from_slice(&[0x84, 0x01, 0xff]);
        }
        der_extension(&[0x55, 0x1d, 0x1c], true, &der_sequence(&fields))
    }

    /// Wraps `content` in a canonical DER TLV with the given tag byte.
    pub fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
        der_tlv(tag, content)
    }

    /// Wraps `content` in a canonical DER `SEQUENCE` TLV.
    pub fn der_sequence(content: &[u8]) -> Vec<u8> {
        der_sequence(content)
    }
}

fn deterministic_p384_key(seed: u8) -> SigningKey {
    let mut bytes = [0u8; 48];
    bytes[47] = seed;
    bytes[0] = seed;
    SigningKey::from_slice(&bytes).unwrap()
}

fn build_x509_cert(
    serial: &[u8],
    issuer: (&[u8], &SigningKey),
    subject: (&[u8], &SigningKey),
    ca_path_len: Option<u8>,
    crl_url: Option<&str>,
    raw_cdp_value: Option<&[u8]>,
) -> Vec<u8> {
    let mut extra_extensions = Vec::new();
    if let Some(raw_cdp) = raw_cdp_value {
        extra_extensions.push(der_extension(&[0x55, 0x1d, 0x1f], false, raw_cdp));
    } else if let Some(url) = crl_url {
        let uri = der_tlv(0x86, url.as_bytes());
        let full_name = der_tlv(0xa0, &uri);
        let dp_name = der_tlv(0xa0, &full_name);
        let dp = der_sequence(&dp_name);
        let cdp = der_sequence(&dp);
        extra_extensions.push(der_extension(&[0x55, 0x1d, 0x1f], false, &cdp));
    }
    build_x509_cert_with_options(
        serial,
        issuer,
        subject,
        ca_path_len,
        &TestCertOptions { extra_extensions: &extra_extensions, ..TestCertOptions::default() },
    )
}

struct TestCertOptions<'a> {
    include_crl_sign: bool,
    compressed_spki: bool,
    spki_unused_bits: u8,
    extra_extensions: &'a [Vec<u8>],
}

impl Default for TestCertOptions<'_> {
    fn default() -> Self {
        Self {
            include_crl_sign: true,
            compressed_spki: false,
            spki_unused_bits: 0,
            extra_extensions: &[],
        }
    }
}

fn build_x509_cert_with_options(
    serial: &[u8],
    (issuer_dn, issuer_key): (&[u8], &SigningKey),
    (subject_dn, subject_key): (&[u8], &SigningKey),
    ca_path_len: Option<u8>,
    opts: &TestCertOptions<'_>,
) -> Vec<u8> {
    let mut tbs_content = Vec::new();
    // [0] EXPLICIT INTEGER 2 (X.509 v3)
    tbs_content.extend_from_slice(&[0xa0, 0x03, 0x02, 0x01, 0x02]);
    tbs_content.extend_from_slice(&der_integer(serial));
    tbs_content.extend_from_slice(&ECDSA_SHA384_ALG_ID);
    tbs_content.extend_from_slice(issuer_dn);

    let mut validity = Vec::with_capacity(CERT_NOT_BEFORE_DER.len() + CERT_NOT_AFTER_DER.len());
    validity.extend_from_slice(CERT_NOT_BEFORE_DER);
    validity.extend_from_slice(CERT_NOT_AFTER_DER);
    tbs_content.extend_from_slice(&der_sequence(&validity));
    tbs_content.extend_from_slice(subject_dn);

    let pubkey_bytes = subject_key.verifying_key().to_encoded_point(opts.compressed_spki);
    let mut spki = EC_P384_PUBKEY_ALG_ID.to_vec();
    spki.extend_from_slice(&der_bit_string_with_unused(
        pubkey_bytes.as_bytes(),
        opts.spki_unused_bits,
    ));
    tbs_content.extend_from_slice(&der_sequence(&spki));

    let mut extensions = Vec::new();
    // basicConstraints (OID 2.5.29.19, critical)
    let bc_val = ca_path_len.map_or_else(
        || der_sequence(&[]),
        |len| {
            let mut bc = vec![0x01, 0x01, 0xff]; // cA = TRUE
            bc.extend_from_slice(&der_integer(&[len]));
            der_sequence(&bc)
        },
    );
    extensions.extend_from_slice(&der_extension(&[0x55, 0x1d, 0x13], true, &bc_val));

    // keyUsage (OID 2.5.29.15, critical)
    let ku_val: &[u8] = if ca_path_len.is_some() {
        if opts.include_crl_sign {
            // digitalSignature (0) | keyCertSign (5) | cRLSign (6) -> 0x86, 1 unused bit
            &[0x03, 0x02, 0x01, 0x86]
        } else {
            // digitalSignature (0) | keyCertSign (5) -> 0x84, 2 unused bits
            &[0x03, 0x02, 0x02, 0x84]
        }
    } else {
        // digitalSignature (0) -> 0x80, 7 unused bits
        &[0x03, 0x02, 0x07, 0x80]
    };
    extensions.extend_from_slice(&der_extension(&[0x55, 0x1d, 0x0f], true, ku_val));

    for ext in opts.extra_extensions {
        extensions.extend_from_slice(ext);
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
    der_bit_string_with_unused(bytes, 0)
}

fn der_bit_string_with_unused(bytes: &[u8], unused_bits: u8) -> Vec<u8> {
    let mut content = Vec::with_capacity(bytes.len() + 1);
    content.push(unused_bits);
    content.extend_from_slice(bytes);
    if unused_bits > 0
        && unused_bits < 8
        && let Some(last) = content.last_mut()
    {
        *last &= !((1u8 << unused_bits) - 1);
    }
    der_tlv(0x03, &content)
}

fn der_time(unix_secs: i64) -> Vec<u8> {
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    // Howard Hinnant's civil-from-days algorithm.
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
        let s = format!("{:02}{month:02}{day:02}{hour:02}{minute:02}{second:02}Z", year % 100);
        der_tlv(0x17, s.as_bytes())
    } else {
        let s = format!("{year:04}{month:02}{day:02}{hour:02}{minute:02}{second:02}Z");
        der_tlv(0x18, s.as_bytes())
    }
}
