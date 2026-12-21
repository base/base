//! Strict `COSE_Sign1` and CBOR payload parser for AWS Nitro Enclave attestations.
//!
//! Preserves raw protected/payload byte-string TLVs when constructing the COSE
//! `Sig_structure` (`attestation_tbs`) so signatures are verified over the exact
//! signed bytes without reserialization.

use std::collections::BTreeSet;

use crate::{Result, VerifierError};

const MAX_CBOR_NESTING_DEPTH: usize = 64;
const MAX_PCRS: usize = 32;
const MAX_CABUNDLE_CERTS: usize = 32;
const MAX_CABUNDLE_CERT_BYTES: usize = 1024;
const P384_SIGNATURE_BYTES: usize = 96;

const CBOR_MAJOR_UINT: u8 = 0;
const CBOR_MAJOR_NEG_INT: u8 = 1;
const CBOR_MAJOR_BYTE_STRING: u8 = 2;
const CBOR_MAJOR_TEXT_STRING: u8 = 3;
const CBOR_MAJOR_ARRAY: u8 = 4;
const CBOR_MAJOR_MAP: u8 = 5;
const CBOR_MAJOR_TAG: u8 = 6;
const CBOR_MAJOR_SIMPLE: u8 = 7;
const CBOR_BREAK: u8 = 0xff;

const COSE_SIGN1_TAG_BYTE: u8 = 0xd2;
const COSE_SIGN1_ARRAY_BYTE: u8 = 0x84;
const CBOR_EMPTY_BYTE_STRING: u8 = 0x40;

/// Top-level Nitro attestation fields that must appear at most once.
const KNOWN_ATTESTATION_KEYS: &[&str] = &[
    "module_id",
    "digest",
    "certificate",
    "public_key",
    "user_data",
    "nonce",
    "timestamp",
    "cabundle",
    "pcrs",
];

/// Encoded Nitro protected-header content selecting ES384 (`{1: -35}`) as a CBOR bstr TLV.
const NITRO_PROTECTED_HEADER_TLV: &[u8] = &[0x44, 0xa1, 0x01, 0x38, 0x22];

/// `Sig_structure` array header + `"Signature1"` context string.
const COSE_SIG_STRUCTURE_PREFIX: &[u8] =
    &[0x84, 0x6a, b'S', b'i', b'g', b'n', b'a', b't', b'u', b'r', b'e', b'1'];

/// Strictly parsed `COSE_Sign1` fields extracted from an AWS Nitro attestation.
#[derive(Debug)]
pub struct ParsedCoseSign1 {
    /// COSE `Sig_structure` bytes built from raw protected/payload TLVs (no reserialization).
    pub attestation_tbs: Vec<u8>,
    /// Raw attestation document payload bytes (CBOR map).
    pub payload: Vec<u8>,
    /// 96-byte P-384 ECDSA signature (`r || s`).
    pub signature: Vec<u8>,
}

/// Low-level CBOR item cursor used by [`NitroCose`].
#[derive(Clone, Copy, Debug)]
pub struct CborItem {
    /// CBOR major type.
    pub major: u8,
    /// Decoded additional-information value (length, tag, integer, etc.).
    pub value: u64,
    /// Whether the item uses indefinite-length encoding.
    pub indefinite: bool,
    /// Start offset of the item's content (after the header).
    pub content_start: usize,
    /// End offset (exclusive) of the complete item.
    pub end: usize,
}

impl CborItem {
    /// Decodes the complete CBOR item at `start`.
    pub fn read(bytes: &[u8], start: usize) -> Result<Self> {
        Self::read_at(bytes, start, 0)
    }

    /// Decodes an item with `depth` enclosing containers already entered.
    pub fn read_at(bytes: &[u8], start: usize, depth: usize) -> Result<Self> {
        if depth > MAX_CBOR_NESTING_DEPTH {
            return Err(VerifierError::CoseParse(format!(
                "CBOR nesting exceeds maximum depth {MAX_CBOR_NESTING_DEPTH}"
            )));
        }
        if start >= bytes.len() {
            return Err(VerifierError::CoseParse("CBOR read out of bounds".into()));
        }

        let initial = bytes[start];
        let major = initial >> 5;
        let ai = initial & 0x1f;
        let (value, header_len, indefinite) = Self::read_additional_info(bytes, start + 1, ai)?;
        let content_start = start + header_len;
        let mut end = content_start;

        match major {
            CBOR_MAJOR_BYTE_STRING | CBOR_MAJOR_TEXT_STRING => {
                if indefinite {
                    return Err(VerifierError::CoseParse(
                        "unsupported indefinite CBOR byte/text string".into(),
                    ));
                }
                let len = usize::try_from(value).map_err(|_| {
                    VerifierError::CoseParse(
                        "CBOR item length exceeds platform address space".into(),
                    )
                })?;
                let Some(content_end) = content_start.checked_add(len) else {
                    return Err(VerifierError::CoseParse("CBOR item length out of bounds".into()));
                };
                if content_end > bytes.len() {
                    return Err(VerifierError::CoseParse("CBOR item length out of bounds".into()));
                }
                end = content_end;
            }
            CBOR_MAJOR_ARRAY => {
                if indefinite {
                    loop {
                        if end >= bytes.len() {
                            return Err(VerifierError::CoseParse(
                                "indefinite CBOR array missing break".into(),
                            ));
                        }
                        if bytes[end] == CBOR_BREAK {
                            end += 1;
                            break;
                        }
                        let item = Self::read_at(bytes, end, depth + 1)?;
                        end = item.end;
                    }
                } else {
                    let remaining = bytes.len().saturating_sub(end) as u64;
                    if value > remaining {
                        return Err(VerifierError::CoseParse(
                            "CBOR array claims more items than remaining bytes".into(),
                        ));
                    }
                    for _ in 0..value {
                        let item = Self::read_at(bytes, end, depth + 1)?;
                        end = item.end;
                    }
                }
            }
            CBOR_MAJOR_MAP => {
                if indefinite {
                    loop {
                        if end >= bytes.len() {
                            return Err(VerifierError::CoseParse(
                                "indefinite CBOR map missing break".into(),
                            ));
                        }
                        if bytes[end] == CBOR_BREAK {
                            end += 1;
                            break;
                        }
                        let key = Self::read_at(bytes, end, depth + 1)?;
                        let map_value = Self::read_at(bytes, key.end, depth + 1)?;
                        end = map_value.end;
                    }
                } else {
                    let remaining = bytes.len().saturating_sub(end) as u64;
                    if value > remaining / 2 {
                        return Err(VerifierError::CoseParse(
                            "CBOR map claims more items than remaining bytes".into(),
                        ));
                    }
                    for _ in 0..value {
                        let key = Self::read_at(bytes, end, depth + 1)?;
                        let map_value = Self::read_at(bytes, key.end, depth + 1)?;
                        end = map_value.end;
                    }
                }
            }
            CBOR_MAJOR_UINT | CBOR_MAJOR_NEG_INT => {
                if indefinite {
                    return Err(VerifierError::CoseParse(format!(
                        "unsupported indefinite CBOR major type {major}"
                    )));
                }
            }
            CBOR_MAJOR_TAG => {
                if indefinite {
                    return Err(VerifierError::CoseParse("unsupported indefinite CBOR tag".into()));
                }
                let tagged = Self::read_at(bytes, content_start, depth + 1)?;
                end = tagged.end;
            }
            CBOR_MAJOR_SIMPLE => {
                if indefinite {
                    return Err(VerifierError::CoseParse("unexpected CBOR break marker".into()));
                }
            }
            _ => {
                return Err(VerifierError::CoseParse(format!(
                    "unsupported CBOR major type {major}"
                )));
            }
        }

        if end > bytes.len() {
            return Err(VerifierError::CoseParse("CBOR item length out of bounds".into()));
        }
        Ok(Self { major, value, indefinite, content_start, end })
    }

    /// Decodes the additional-information portion of a CBOR header.
    ///
    /// Returns `(value, header_length_including_initial_byte, indefinite)`.
    pub fn read_additional_info(bytes: &[u8], offset: usize, ai: u8) -> Result<(u64, usize, bool)> {
        match ai {
            0..=23 => Ok((u64::from(ai), 1, false)),
            24 => {
                if offset >= bytes.len() {
                    return Err(VerifierError::CoseParse("CBOR uint8 out of bounds".into()));
                }
                Ok((u64::from(bytes[offset]), 2, false))
            }
            25 => {
                if offset + 2 > bytes.len() {
                    return Err(VerifierError::CoseParse("CBOR uint16 out of bounds".into()));
                }
                Ok((u64::from(u16::from_be_bytes([bytes[offset], bytes[offset + 1]])), 3, false))
            }
            26 => {
                if offset + 4 > bytes.len() {
                    return Err(VerifierError::CoseParse("CBOR uint32 out of bounds".into()));
                }
                Ok((
                    u64::from(u32::from_be_bytes([
                        bytes[offset],
                        bytes[offset + 1],
                        bytes[offset + 2],
                        bytes[offset + 3],
                    ])),
                    5,
                    false,
                ))
            }
            27 => {
                if offset + 8 > bytes.len() {
                    return Err(VerifierError::CoseParse("CBOR uint64 out of bounds".into()));
                }
                let mut buf = [0u8; 8];
                buf.copy_from_slice(&bytes[offset..offset + 8]);
                Ok((u64::from_be_bytes(buf), 9, false))
            }
            31 => Ok((0, 1, true)),
            _ => Err(VerifierError::CoseParse(format!(
                "unsupported CBOR additional information {ai}"
            ))),
        }
    }

    /// Ensures this item has the expected CBOR major type.
    pub fn require_major(self, major: u8, label: &str) -> Result<Self> {
        if self.major != major {
            return Err(VerifierError::CoseParse(format!(
                "{label} has unexpected CBOR major type {}",
                self.major
            )));
        }
        Ok(self)
    }
}

/// Strict `COSE_Sign1` and CBOR payload parser for AWS Nitro attestations.
#[derive(Debug, Default)]
pub struct NitroCose;

impl NitroCose {
    /// Parses a `COSE_Sign1` attestation envelope and constructs its raw `Sig_structure` TBS.
    ///
    /// Accepts optional compact tag `0xD2` followed by compact 4-element array `0x84`,
    /// requires an ES384 protected header (`{1: -35}`), a 96-byte P-384 signature, and
    /// rejects trailing bytes.
    pub fn parse_sign1(attestation: &[u8]) -> Result<ParsedCoseSign1> {
        if attestation.is_empty() {
            return Err(VerifierError::CoseParse("empty attestation".into()));
        }

        let mut offset = 0usize;
        if attestation[0] == COSE_SIGN1_TAG_BYTE {
            offset = 1;
        }
        if offset >= attestation.len() || attestation[offset] != COSE_SIGN1_ARRAY_BYTE {
            return Err(VerifierError::CoseParse(
                "COSE_Sign1 must use compact array header 0x84 (optional compact tag 0xD2)".into(),
            ));
        }
        offset += 1;

        let protected = CborItem::read(attestation, offset)?
            .require_major(CBOR_MAJOR_BYTE_STRING, "protected header")?;
        let unprotected = CborItem::read(attestation, protected.end)?
            .require_major(CBOR_MAJOR_MAP, "unprotected header")?;
        let payload = CborItem::read(attestation, unprotected.end)?
            .require_major(CBOR_MAJOR_BYTE_STRING, "payload")?;
        let signature = CborItem::read(attestation, payload.end)?
            .require_major(CBOR_MAJOR_BYTE_STRING, "signature")?;

        let sig_len = signature.end - signature.content_start;
        if sig_len != P384_SIGNATURE_BYTES {
            return Err(VerifierError::CoseParse(format!(
                "COSE_Sign1 signature must be {P384_SIGNATURE_BYTES} bytes, got {sig_len}"
            )));
        }
        if signature.end != attestation.len() {
            return Err(VerifierError::CoseParse("trailing data after COSE_Sign1 message".into()));
        }

        let raw_protected = &attestation[offset..protected.end];
        if raw_protected != NITRO_PROTECTED_HEADER_TLV {
            return Err(VerifierError::CoseParse(
                "COSE_Sign1 protected header must select ES384".into(),
            ));
        }
        let raw_payload_tlv = &attestation[unprotected.end..payload.end];

        let mut attestation_tbs = Vec::with_capacity(
            COSE_SIG_STRUCTURE_PREFIX.len() + 1 + raw_protected.len() + raw_payload_tlv.len(),
        );
        attestation_tbs.extend_from_slice(COSE_SIG_STRUCTURE_PREFIX);
        attestation_tbs.extend_from_slice(raw_protected);
        attestation_tbs.push(CBOR_EMPTY_BYTE_STRING);
        attestation_tbs.extend_from_slice(raw_payload_tlv);

        Ok(ParsedCoseSign1 {
            attestation_tbs,
            payload: attestation[payload.content_start..payload.end].to_vec(),
            signature: attestation[signature.content_start..signature.end].to_vec(),
        })
    }

    /// Validates raw attestation payload CBOR structure before deserialization.
    ///
    /// Rejects trailing bytes, duplicate known top-level keys, duplicate or out-of-range
    /// PCR indices, and out-of-range `cabundle` / `certificate` sizes.
    pub fn validate_payload_structure(payload: &[u8]) -> Result<()> {
        let root =
            CborItem::read(payload, 0)?.require_major(CBOR_MAJOR_MAP, "attestation payload")?;
        if root.end != payload.len() {
            return Err(VerifierError::CoseParse("trailing data after attestation payload".into()));
        }

        let mut offset = root.content_start;
        let mut item_count = 0u64;
        let mut seen_keys = BTreeSet::new();
        loop {
            if !root.indefinite && item_count == root.value {
                break;
            }
            if root.indefinite {
                if offset >= payload.len() {
                    return Err(VerifierError::CoseParse(
                        "indefinite attestation payload map missing break".into(),
                    ));
                }
                if payload[offset] == CBOR_BREAK {
                    break;
                }
            }

            let key = CborItem::read(payload, offset)?
                .require_major(CBOR_MAJOR_TEXT_STRING, "attestation payload key")?;
            let value = CborItem::read(payload, key.end)?;
            let value_end = value.end;
            let key_text =
                std::str::from_utf8(&payload[key.content_start..key.end]).map_err(|_| {
                    VerifierError::CoseParse("attestation payload key is not UTF-8".into())
                })?;
            if KNOWN_ATTESTATION_KEYS.contains(&key_text) && !seen_keys.insert(key_text) {
                return Err(VerifierError::CoseParse(format!(
                    "duplicate attestation payload key: {key_text}"
                )));
            }

            match key_text {
                "pcrs" => Self::validate_pcrs(payload, value)?,
                "cabundle" => Self::validate_cabundle(payload, value)?,
                "certificate" => {
                    let certificate = value.require_major(CBOR_MAJOR_BYTE_STRING, "certificate")?;
                    let len = certificate.end - certificate.content_start;
                    if len == 0 || len > MAX_CABUNDLE_CERT_BYTES {
                        return Err(VerifierError::CoseParse(format!(
                            "certificate must be between 1 and {MAX_CABUNDLE_CERT_BYTES} bytes, got {len}"
                        )));
                    }
                }
                _ => {}
            }

            offset = value_end;
            item_count += 1;
        }

        if root.indefinite {
            if offset >= payload.len() || payload[offset] != CBOR_BREAK {
                return Err(VerifierError::CoseParse(
                    "indefinite attestation payload map missing break".into(),
                ));
            }
        } else if offset != root.end {
            return Err(VerifierError::CoseParse("attestation payload map length mismatch".into()));
        }

        Ok(())
    }

    fn validate_pcrs(payload: &[u8], pcrs: CborItem) -> Result<()> {
        let pcrs = pcrs.require_major(CBOR_MAJOR_MAP, "pcrs")?;
        if !pcrs.indefinite && pcrs.value > MAX_PCRS as u64 {
            return Err(VerifierError::CoseParse(format!(
                "PCR count {} out of range (must be at most {MAX_PCRS})",
                pcrs.value
            )));
        }

        let mut seen = BTreeSet::new();
        let mut offset = pcrs.content_start;
        let mut count = 0u64;
        loop {
            if Self::container_done(payload, pcrs, offset, count, "pcrs")? {
                break;
            }
            if count >= MAX_PCRS as u64 {
                return Err(VerifierError::CoseParse(format!(
                    "attestation pcrs has more than {MAX_PCRS} entries"
                )));
            }
            let key = CborItem::read(payload, offset)?.require_major(CBOR_MAJOR_UINT, "pcr key")?;
            if key.value >= MAX_PCRS as u64 {
                return Err(VerifierError::CoseParse(format!(
                    "PCR index {} out of range (must be 0-{})",
                    key.value,
                    MAX_PCRS - 1
                )));
            }
            if !seen.insert(key.value) {
                return Err(VerifierError::CoseParse(format!("duplicate PCR index {}", key.value)));
            }
            let value = CborItem::read(payload, key.end)?
                .require_major(CBOR_MAJOR_BYTE_STRING, "pcr value")?;
            offset = value.end;
            count += 1;
        }
        Ok(())
    }

    fn validate_cabundle(payload: &[u8], cabundle: CborItem) -> Result<()> {
        let cabundle = cabundle.require_major(CBOR_MAJOR_ARRAY, "cabundle")?;
        if !cabundle.indefinite && cabundle.value > MAX_CABUNDLE_CERTS as u64 {
            return Err(VerifierError::CoseParse(format!(
                "cabundle has {} certificates, must be at most {MAX_CABUNDLE_CERTS}",
                cabundle.value
            )));
        }

        let mut offset = cabundle.content_start;
        let mut count = 0u64;
        loop {
            if Self::container_done(payload, cabundle, offset, count, "cabundle")? {
                break;
            }
            if count >= MAX_CABUNDLE_CERTS as u64 {
                return Err(VerifierError::CoseParse(format!(
                    "cabundle has more than {MAX_CABUNDLE_CERTS} certificates"
                )));
            }
            let item = CborItem::read(payload, offset)?
                .require_major(CBOR_MAJOR_BYTE_STRING, "cabundle certificate")?;
            let len = item.end - item.content_start;
            if len == 0 || len > MAX_CABUNDLE_CERT_BYTES {
                return Err(VerifierError::CoseParse(format!(
                    "cabundle[{count}] must be between 1 and {MAX_CABUNDLE_CERT_BYTES} bytes, got {len}"
                )));
            }
            offset = item.end;
            count += 1;
        }
        if count == 0 {
            return Err(VerifierError::CoseParse(
                "cabundle must contain at least one certificate".into(),
            ));
        }
        Ok(())
    }

    fn container_done(
        bytes: &[u8],
        container: CborItem,
        offset: usize,
        item_count: u64,
        label: &str,
    ) -> Result<bool> {
        if !container.indefinite {
            return Ok(item_count == container.value);
        }
        if offset >= bytes.len() {
            return Err(VerifierError::CoseParse(format!("indefinite {label} missing break")));
        }
        Ok(bytes[offset] == CBOR_BREAK)
    }
}
