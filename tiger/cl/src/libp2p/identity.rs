//! libp2p identities: the node's secp256k1 key, remote public keys (secp256k1 or Ed25519, the
//! key types base-consensus's libp2p build accepts), their protobuf encoding, peer ids, and
//! the signatures the noise handshake carries.

use ring::{digest, signature};
use secp256k1::{Message, PublicKey, SECP256K1, SecretKey, ecdsa::Signature};

use super::{
    Libp2pPeerId,
    protobuf::{Reader, put_bytes, put_uint},
};

/// libp2p's `KeyType` values.
const KEY_TYPE_ED25519: u32 = 1;
const KEY_TYPE_SECP256K1: u32 = 2;

/// A remote peer's identity key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RemoteKey {
    /// secp256k1 (op-node and base-consensus).
    Secp256k1(PublicKey),
    /// Ed25519, 32 bytes.
    Ed25519([u8; 32]),
}

impl RemoteKey {
    /// Decodes libp2p's protobuf `PublicKey { Type = 1; Data = 2 }`. A missing or unknown type
    /// reads as RSA (protobuf's default), which is not supported, as in base-consensus.
    pub(super) fn decode_protobuf(bytes: &[u8]) -> Result<Self, &'static str> {
        let mut r = Reader::new(bytes);
        let (mut key_type, mut data): (u32, &[u8]) = (0, &[]);
        while !r.is_eof() {
            let tag = r.tag().map_err(|_| "bad public key protobuf")?;
            match tag {
                8 => {
                    // quick-protobuf's enum conversion: unknown values become the default.
                    let value = r.varint32().map_err(|_| "bad public key protobuf")?;
                    key_type = match value {
                        1..=3 => value,
                        _ => 0,
                    };
                }
                18 => data = r.bytes().map_err(|_| "bad public key protobuf")?,
                _ => r.skip(tag).map_err(|_| "bad public key protobuf")?,
            }
        }
        match key_type {
            KEY_TYPE_ED25519 => {
                Ok(Self::Ed25519(data.try_into().map_err(|_| "bad ed25519 public key")?))
            }
            KEY_TYPE_SECP256K1 => {
                // k256's `from_sec1_bytes`: compressed or uncompressed points.
                if data.len() != 33 && data.len() != 65 {
                    return Err("bad secp256k1 public key");
                }
                PublicKey::from_slice(data)
                    .map(Self::Secp256k1)
                    .map_err(|_| "bad secp256k1 public key")
            }
            _ => Err("unsupported key type"),
        }
    }

    /// The canonical protobuf encoding (secp256k1 keys compressed, as libp2p encodes them).
    pub(super) fn encode_protobuf(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(37);
        match self {
            Self::Secp256k1(key) => {
                put_uint(&mut out, 1, KEY_TYPE_SECP256K1 as u64);
                put_bytes(&mut out, 2, &key.serialize());
            }
            Self::Ed25519(key) => {
                put_uint(&mut out, 1, KEY_TYPE_ED25519 as u64);
                put_bytes(&mut out, 2, key);
            }
        }
        out
    }

    /// The peer id of this key.
    pub(super) fn peer_id(&self) -> Libp2pPeerId {
        peer_id_of_protobuf(&self.encode_protobuf())
    }

    /// Verifies `sig` over `msg` as libp2p does: secp256k1 signs SHA-256(msg) with a DER
    /// signature (k256's prehashed verify, which accepts a high S), Ed25519 signs msg itself.
    pub(super) fn verify(&self, msg: &[u8], sig: &[u8]) -> bool {
        match self {
            Self::Secp256k1(key) => {
                let Ok(mut sig) = Signature::from_der(sig) else { return false };
                sig.normalize_s();
                let hash: [u8; 32] =
                    digest::digest(&digest::SHA256, msg).as_ref().try_into().unwrap();
                SECP256K1.verify_ecdsa(Message::from_digest(hash), &sig, key).is_ok()
            }
            Self::Ed25519(key) => {
                signature::UnparsedPublicKey::new(&signature::ED25519, key).verify(msg, sig).is_ok()
            }
        }
    }
}

/// The peer id of a protobuf-encoded public key: the key itself under the identity multihash
/// when it is at most 42 bytes, else its SHA-256 multihash.
pub(super) fn peer_id_of_protobuf(encoded: &[u8]) -> Libp2pPeerId {
    let mut bytes = Vec::with_capacity(2 + encoded.len().max(32));
    if encoded.len() <= 42 {
        bytes.extend_from_slice(&[0x00, encoded.len() as u8]);
        bytes.extend_from_slice(encoded);
    } else {
        bytes.extend_from_slice(&[0x12, 0x20]);
        bytes.extend_from_slice(digest::digest(&digest::SHA256, encoded).as_ref());
    }
    Libp2pPeerId(bytes)
}

/// The node's own identity.
#[derive(Debug, Clone)]
pub(super) struct Keypair {
    pub(super) secret: SecretKey,
    pub(super) public: RemoteKey,
}

impl Keypair {
    pub(super) fn new(secret: SecretKey) -> Self {
        Self { public: RemoteKey::Secp256k1(PublicKey::from_secret_key_global(&secret)), secret }
    }

    /// A DER ECDSA signature over SHA-256(msg), low S (k256's signer).
    pub(super) fn sign(&self, msg: &[u8]) -> Vec<u8> {
        let hash: [u8; 32] = digest::digest(&digest::SHA256, msg).as_ref().try_into().unwrap();
        SECP256K1.sign_ecdsa(Message::from_digest(hash), &self.secret).serialize_der().to_vec()
    }
}

impl Libp2pPeerId {
    /// Parses a peer id's bytes: an identity multihash of a public key or a SHA-256 multihash.
    pub(super) fn from_bytes(bytes: &[u8]) -> Option<Self> {
        match bytes {
            [0x00, len, rest @ ..] if *len as usize == rest.len() && rest.len() <= 42 => {
                Some(Self(bytes.to_vec()))
            }
            [0x12, 0x20, rest @ ..] if rest.len() == 32 => Some(Self(bytes.to_vec())),
            _ => None,
        }
    }

    /// Parses the base58 text form.
    pub(super) fn from_base58(text: &str) -> Option<Self> {
        Self::from_bytes(&base58_decode(text)?)
    }

    /// The public key inside an identity-multihash peer id.
    #[cfg(test)]
    pub(super) fn public_key(&self) -> Option<RemoteKey> {
        match self.0.as_slice() {
            [0x00, _, rest @ ..] => RemoteKey::decode_protobuf(rest).ok(),
            _ => None,
        }
    }
}

const BASE58: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

fn base58_decode(text: &str) -> Option<Vec<u8>> {
    let mut bytes: Vec<u8> = Vec::new();
    for c in text.bytes() {
        let mut carry = BASE58.iter().position(|b| *b == c)? as u32;
        for byte in &mut bytes {
            carry += (*byte as u32) * 58;
            *byte = carry as u8;
            carry >>= 8;
        }
        while carry > 0 {
            bytes.push(carry as u8);
            carry >>= 8;
        }
    }
    let zeros = text.bytes().take_while(|c| *c == b'1').count();
    bytes.extend(std::iter::repeat_n(0, zeros));
    bytes.reverse();
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_id_matches_libp2p() {
        // rust-libp2p: secp256k1 key 0x01..01 has this peer id (identity multihash of
        // 08 02 12 21 || compressed key).
        let key = Keypair::new(SecretKey::from_byte_array([1; 32]).unwrap());
        let id = key.public.peer_id();
        assert_eq!(&id.0[..6], &[0x00, 0x25, 0x08, 0x02, 0x12, 0x21]);
        let text = id.to_string();
        assert!(text.starts_with("16Uiu2"), "{text}");
        assert_eq!(Libp2pPeerId::from_base58(&text), Some(id.clone()));
        assert_eq!(id.public_key(), Some(key.public.clone()));
        let sig = key.sign(b"msg");
        assert!(key.public.verify(b"msg", &sig));
        assert!(!key.public.verify(b"msh", &sig));
        assert_eq!(RemoteKey::decode_protobuf(&key.public.encode_protobuf()), Ok(key.public));
        // A missing type reads as RSA.
        assert!(RemoteKey::decode_protobuf(&[0x12, 0x00]).is_err());
    }
}
