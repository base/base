use std::collections::BTreeMap;

use serde::Deserialize;
use serde_bytes::{ByteArray, ByteBuf};

/// A parsed AWS Nitro Enclave attestation document.
///
/// Deserialized from the CBOR payload inside a `CoseSign1` envelope.
/// See: <https://docs.aws.amazon.com/enclaves/latest/user/verify-root.html>
#[derive(Debug, Deserialize)]
pub struct AttestationDocument {
    /// AWS Nitro Enclave module identifier.
    pub module_id: String,
    /// Attestation timestamp (Unix timestamp in milliseconds).
    pub timestamp: u64,
    /// Digest algorithm used (expected: `"SHA384"`).
    pub digest: String,
    /// Platform Configuration Registers — integrity measurements.
    pub pcrs: BTreeMap<u64, ByteArray<48>>,
    /// DER-encoded leaf certificate for the enclave.
    pub certificate: ByteBuf,
    /// DER-encoded CA bundle (root → intermediate chain).
    pub cabundle: Vec<ByteBuf>,
    /// Optional public key embedded in the attestation.
    pub public_key: Option<ByteBuf>,
    /// Optional user-defined data.
    pub user_data: Option<ByteBuf>,
    /// Optional nonce for replay protection.
    pub nonce: Option<ByteBuf>,
}
