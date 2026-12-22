//! Synthetic P-384 Nitro-shaped X.509 PKI and `COSE_Sign1` attestation fixtures for tests.

use alloy_primitives::{B256, keccak256};
use ciborium::value::Value;
use p384::ecdsa::{DerSignature, Signature, SigningKey, signature::Signer};

use crate::{AttestationPlanner, RegistrationPlan, test_utils::public_key_from_private};

/// DER-encoded `AlgorithmIdentifier` for `ecdsa-with-SHA384` (OID 1.2.840.10045.4.3.3).
const ECDSA_SHA384_ALG_ID: [u8; 12] =
    [0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x03];

/// DER-encoded `AlgorithmIdentifier` for EC public key on curve P-384 (`secp384r1`).
const EC_P384_PUBKEY_ALG_ID: [u8; 18] = [
    0x30, 0x10, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x05, 0x2b, 0x81, 0x04,
    0x00, 0x22,
];

/// DER `UTCTime` for `2020-01-01T00:00:00Z`.
const CERT_NOT_BEFORE_DER: &[u8] = b"\x17\x0d200101000000Z";

/// DER `GeneralizedTime` for `2050-01-01T00:00:00Z`.
const CERT_NOT_AFTER_DER: &[u8] = b"\x18\x0f20500101000000Z";

/// Self-contained P-384 Nitro-shaped test PKI with real X.509 v3 certificates and signed
/// `COSE_Sign1` attestations.
#[derive(Debug)]
pub struct TestNitroPki {
    leaf_key: SigningKey,
    root_cert: Vec<u8>,
    regional_cert: Vec<u8>,
    zonal_cert: Vec<u8>,
    instance_cert: Vec<u8>,
    leaf_cert: Vec<u8>,
    /// Full-DER keccak256 hash of the synthetic root certificate.
    pub root_cert_hash: B256,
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

        let root_cert =
            build_x509_cert(&[0x01], (&root_dn, &root_key), (&root_dn, &root_key), Some(3), None);
        let regional_cert = build_x509_cert(
            &[0x80, 0x01, 0x02, 0x03],
            (&root_dn, &root_key),
            (&regional_dn, &regional_key),
            Some(2),
            regional_crl_url,
        );
        let zonal_cert = build_x509_cert(
            &[0x04, 0x05, 0x06, 0x07],
            (&regional_dn, &regional_key),
            (&zonal_dn, &zonal_key),
            Some(1),
            zonal_crl_url,
        );
        let instance_cert = build_x509_cert(
            &[0x08, 0x09],
            (&zonal_dn, &zonal_key),
            (&instance_dn, &instance_key),
            Some(0),
            None,
        );
        let leaf_cert = build_x509_cert(
            &[0x0a, 0x0b],
            (&instance_dn, &instance_key),
            (&leaf_dn, &leaf_key),
            None,
            None,
        );

        let root_cert_hash = keccak256(&root_cert);
        Self {
            leaf_key,
            root_cert,
            regional_cert,
            zonal_cert,
            instance_cert,
            leaf_cert,
            root_cert_hash,
        }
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
}

fn deterministic_p384_key(seed: u8) -> SigningKey {
    let mut bytes = [0u8; 48];
    bytes[47] = seed;
    bytes[0] = seed;
    SigningKey::from_slice(&bytes).unwrap()
}

fn build_x509_cert(
    serial: &[u8],
    (issuer_dn, issuer_key): (&[u8], &SigningKey),
    (subject_dn, subject_key): (&[u8], &SigningKey),
    ca_path_len: Option<u8>,
    crl_url: Option<&str>,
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

    let pubkey_bytes = subject_key.verifying_key().to_encoded_point(false);
    let mut spki = EC_P384_PUBKEY_ALG_ID.to_vec();
    spki.extend_from_slice(&der_bit_string(pubkey_bytes.as_bytes()));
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
        // digitalSignature (0) | keyCertSign (5) | cRLSign (6) -> 0x86, 1 unused bit
        &[0x03, 0x02, 0x01, 0x86]
    } else {
        // digitalSignature (0) -> 0x80, 7 unused bits
        &[0x03, 0x02, 0x07, 0x80]
    };
    extensions.extend_from_slice(&der_extension(&[0x55, 0x1d, 0x0f], true, ku_val));

    // cRLDistributionPoints (OID 2.5.29.31, non-critical)
    if let Some(url) = crl_url {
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
