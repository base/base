use alloc::vec::Vec;
use core::fmt;

use crate::{CryptoError, SchemeId};

/// Versioned wire envelope pairing an explicit [`SchemeId`] discriminator with opaque payload bytes.
///
/// Serialized layout: `[scheme_id: 1 byte][payload: N bytes]`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SchemeTagged {
    scheme: SchemeId,
    payload: Vec<u8>,
}

impl SchemeTagged {
    /// Creates a new scheme-tagged envelope.
    pub const fn new(scheme: SchemeId, payload: Vec<u8>) -> Self {
        Self { scheme, payload }
    }

    /// Returns the explicit signature scheme discriminator.
    pub const fn scheme(&self) -> SchemeId {
        self.scheme
    }

    /// Borrows the untagged scheme payload bytes.
    pub fn payload(&self) -> &[u8] {
        &self.payload
    }

    /// Consumes the envelope and returns the untagged payload bytes.
    pub fn into_payload(self) -> Vec<u8> {
        self.payload
    }

    /// Encodes this envelope into `[scheme_id || payload]`.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(1 + self.payload.len());
        out.push(self.scheme.as_u8());
        out.extend_from_slice(&self.payload);
        out
    }

    /// Decodes a `[scheme_id || payload]` byte slice, rejecting empty or unknown scheme bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, CryptoError> {
        let (&tag, rest) =
            bytes.split_first().ok_or(CryptoError::InvalidEncoding { expected: 1, actual: 0 })?;
        let scheme = SchemeId::from_u8(tag).ok_or(CryptoError::UnsupportedScheme(tag))?;
        Ok(Self { scheme, payload: rest.to_vec() })
    }
}

/// Fixed `20`-byte authenticator prefix compatible with `TxBase` (`0x79`) `sender_auth`/`payer_auth`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AuthenticatorId([u8; Self::LEN]);

impl AuthenticatorId {
    /// Byte length of an authenticator address/prefix (`20` bytes).
    pub const LEN: usize = 20;

    /// Creates an authenticator identifier from a `20`-byte array.
    pub const fn new(bytes: [u8; Self::LEN]) -> Self {
        Self(bytes)
    }

    /// Parses an authenticator identifier from a `20`-byte slice.
    pub fn try_from_slice(slice: &[u8]) -> Result<Self, CryptoError> {
        let bytes: [u8; Self::LEN] = slice.try_into().map_err(|_| {
            CryptoError::InvalidEncoding { expected: Self::LEN, actual: slice.len() }
        })?;
        Ok(Self(bytes))
    }

    /// Borrows the underlying `20`-byte array.
    pub const fn as_bytes(&self) -> &[u8; Self::LEN] {
        &self.0
    }
}

impl fmt::Debug for AuthenticatorId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AuthenticatorId(0x")?;
        for byte in &self.0 {
            write!(f, "{byte:02x}")?;
        }
        f.write_str(")")
    }
}

/// Decoded `TxBase` (`0x79`) authorization payload for **named** senders and **named** payers.
///
/// Represents the authenticator-prefixed layout `[authenticator_id (20 bytes) || data]` (such as
/// `K1_AUTHENTICATOR || sig`). Do not pass unprefixed `65`-byte recovered-sender or open-payer
/// signatures to [`Self::decode`]; callers must check the transaction's sender/payer mode first.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NamedAuthPayload {
    /// Target authenticator contract or precompile identifier.
    pub authenticator: AuthenticatorId,
    /// Scheme-specific authorization bytes forwarded to the authenticator.
    pub data: Vec<u8>,
}

impl NamedAuthPayload {
    /// Creates a new authorization payload.
    pub const fn new(authenticator: AuthenticatorId, data: Vec<u8>) -> Self {
        Self { authenticator, data }
    }

    /// Encodes this payload into `[authenticator_id (20 bytes) || data]`.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(AuthenticatorId::LEN + self.data.len());
        out.extend_from_slice(self.authenticator.as_bytes());
        out.extend_from_slice(&self.data);
        out
    }

    /// Decodes a named-account authorization payload, rejecting slices shorter than `20` bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, CryptoError> {
        if bytes.len() < AuthenticatorId::LEN {
            return Err(CryptoError::InvalidEncoding {
                expected: AuthenticatorId::LEN,
                actual: bytes.len(),
            });
        }
        let (prefix, rest) = bytes.split_at(AuthenticatorId::LEN);
        let authenticator = AuthenticatorId::try_from_slice(prefix)?;
        Ok(Self { authenticator, data: rest.to_vec() })
    }
}

/// Transport-layer `P2P` identity key type, using libp2p `KeyType` protobuf discriminators.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PeerKeyKind {
    /// `Ed25519` `libp2p` transport identity key (`KeyType::Ed25519 = 1`).
    Ed25519 = 0x01,
    /// `secp256k1` `discv5`/`libp2p` transport identity key (`KeyType::Secp256k1 = 2`).
    Secp256k1 = 0x02,
}

impl PeerKeyKind {
    /// Returns the wire discriminator byte for this peer key kind.
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Decodes a peer key kind from its wire byte.
    pub const fn from_u8(byte: u8) -> Option<Self> {
        match byte {
            0x01 => Some(Self::Ed25519),
            0x02 => Some(Self::Secp256k1),
            _ => None,
        }
    }
}

/// Unvalidated transport-layer peer identity public key decoupled from protocol signing keys.
///
/// Holding a `PeerIdentityKey` does not guarantee curve/point validity on its own; consumers such
/// as [`PeerIdentityCodec::encode_peer_id`] must validate the key bytes before encoding.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PeerIdentityKey {
    kind: PeerKeyKind,
    bytes: Vec<u8>,
}

impl PeerIdentityKey {
    /// Wraps raw encoded transport public-key bytes without performing cryptographic validation.
    pub const fn new(kind: PeerKeyKind, bytes: Vec<u8>) -> Self {
        Self { kind, bytes }
    }

    /// Returns the transport key algorithm kind.
    pub const fn kind(&self) -> PeerKeyKind {
        self.kind
    }

    /// Borrows the encoded public-key bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// Codec translating transport [`PeerIdentityKey`] values to and from `PeerId` / `ENR` encodings.
pub trait PeerIdentityCodec: Send + Sync {
    /// Validates `key` and encodes it into its network `PeerId` byte representation.
    fn encode_peer_id(&self, key: &PeerIdentityKey) -> Result<Vec<u8>, CryptoError>;

    /// Validates and wraps raw public-key bytes for `kind`.
    fn decode_public_key(
        &self,
        kind: PeerKeyKind,
        raw: &[u8],
    ) -> Result<PeerIdentityKey, CryptoError>;
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    #[test]
    fn scheme_tagged_roundtrip_and_invalid_inputs() {
        let env = SchemeTagged::new(SchemeId::Ed25519, vec![1, 2, 3, 4]);
        let raw = env.encode();
        assert_eq!(raw, vec![0x04, 1, 2, 3, 4]);
        assert_eq!(SchemeTagged::decode(&raw), Ok(env));

        assert_eq!(
            SchemeTagged::decode(&[]),
            Err(CryptoError::InvalidEncoding { expected: 1, actual: 0 }),
        );
        assert_eq!(SchemeTagged::decode(&[0xfe, 1, 2]), Err(CryptoError::UnsupportedScheme(0xfe)));
    }

    #[test]
    fn auth_payload_splits_twenty_byte_authenticator_prefix() {
        let id = AuthenticatorId::new([0x11; 20]);
        let payload = NamedAuthPayload::new(id, vec![0xaa, 0xbb]);
        let encoded = payload.encode();
        assert_eq!(encoded.len(), 22);
        assert_eq!(NamedAuthPayload::decode(&encoded), Ok(payload));

        assert_eq!(
            NamedAuthPayload::decode(&[0u8; 19]),
            Err(CryptoError::InvalidEncoding { expected: 20, actual: 19 }),
        );
    }

    const _: fn(&dyn PeerIdentityCodec) = |_| {};

    #[test]
    fn peer_key_kind_roundtrips_and_rejects_unknown_bytes() {
        for (kind, byte) in [(PeerKeyKind::Ed25519, 0x01), (PeerKeyKind::Secp256k1, 0x02)] {
            assert_eq!(kind.as_u8(), byte);
            assert_eq!(PeerKeyKind::from_u8(byte), Some(kind));
        }
        assert_eq!(PeerKeyKind::from_u8(0x00), None);
        assert_eq!(PeerKeyKind::from_u8(0xff), None);
        let key = PeerIdentityKey::new(PeerKeyKind::Ed25519, vec![7; 32]);
        assert_eq!(key.kind(), PeerKeyKind::Ed25519);
        assert_eq!(key.as_bytes().len(), 32);
    }
}
