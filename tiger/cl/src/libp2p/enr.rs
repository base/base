//! The consensus layer's ENR entry and the admission rule base-consensus applies to
//! discovered records (`crates/consensus/peers/src/enr.rs`): the `opstack` key holds the RLP
//! bytes of `varint(chain_id) || varint(version)`, the version must be 0 and the chain id
//! must be ours.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use base_tiger_net::{Enr, PeerId};
use secp256k1::PublicKey;

use super::{Libp2pPeerId, identity::RemoteKey, protobuf::uvarint};

/// The ENR key.
pub(super) const OPSTACK_KEY: &[u8] = b"opstack";

/// The raw RLP value of the `opstack` entry for `chain_id`, version 0.
pub(super) fn opstack_value(chain_id: u64) -> Vec<u8> {
    let mut payload = Vec::new();
    super::protobuf::put_varint(&mut payload, chain_id);
    payload.push(0);
    let mut out = Vec::with_capacity(payload.len() + 1);
    if payload.len() == 1 && payload[0] < 0x80 {
        out.push(payload[0]);
    } else {
        out.push(0x80 + payload.len() as u8);
        out.extend_from_slice(&payload);
    }
    out
}

/// Decodes an RLP byte string exactly as alloy-rlp's `Bytes::decode` does on a whole item.
fn rlp_bytes(raw: &[u8]) -> Result<&[u8], &'static str> {
    let (&first, rest) = raw.split_first().ok_or("input too short")?;
    match first {
        0..=0x7f => Ok(&raw[..1]),
        0x80..=0xb7 => {
            let len = (first - 0x80) as usize;
            let body = rest.get(..len).ok_or("input too short")?;
            if len == 1 && body[0] < 0x80 {
                return Err("non-canonical single byte");
            }
            Ok(body)
        }
        0xb8..=0xbf => {
            let len_of_len = (first - 0xb7) as usize;
            let len_bytes = rest.get(..len_of_len).ok_or("input too short")?;
            if len_bytes[0] == 0 {
                return Err("leading zero");
            }
            if len_of_len > 8 {
                return Err("overflow");
            }
            let len = len_bytes.iter().fold(0u64, |acc, b| acc << 8 | *b as u64) as usize;
            if len < 56 {
                return Err("non-canonical size");
            }
            rest.get(len_of_len..len_of_len.checked_add(len).ok_or("overflow")?)
                .ok_or("input too short")
        }
        _ => Err("unexpected list"),
    }
}

/// Why a record is not admitted, in base-consensus's `EnrValidation` terms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum EnrRejection {
    /// No `opstack` entry.
    MissingKey,
    /// The entry does not decode.
    Decode(&'static str),
    /// A version other than 0.
    InvalidVersion(u64),
    /// Another chain.
    InvalidChainId(u64),
}

impl std::fmt::Display for EnrRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingKey => f.write_str("Conversion error: Missing Base ENR key"),
            Self::Decode(e) => {
                write!(f, "Conversion error: Failed to decode the Base ENR Value: {e}")
            }
            Self::InvalidVersion(v) => write!(f, "Conversion error: Invalid version: {v}"),
            Self::InvalidChainId(id) => write!(f, "Invalid Chain ID: {id}"),
        }
    }
}

/// base-consensus's `EnrValidation::validate`.
pub(super) fn validate(enr: &Enr, chain_id: u64) -> Result<(), EnrRejection> {
    let chain = opstack_chain_id(enr)?;
    if chain != chain_id {
        return Err(EnrRejection::InvalidChainId(chain));
    }
    Ok(())
}

/// The chain id of the `opstack` entry (base-consensus's `BaseEnr::try_from`: version 0 only).
pub(super) fn opstack_chain_id(enr: &Enr) -> Result<u64, EnrRejection> {
    let raw = enr.get_raw(OPSTACK_KEY).ok_or(EnrRejection::MissingKey)?;
    let bytes = rlp_bytes(raw).map_err(EnrRejection::Decode)?;
    let (chain, used) =
        uvarint(bytes).ok().flatten().ok_or(EnrRejection::Decode("could not decode chain id"))?;
    let (version, _) = uvarint(&bytes[used..])
        .ok()
        .flatten()
        .ok_or(EnrRejection::Decode("could not decode version"))?;
    if version != 0 {
        return Err(EnrRejection::InvalidVersion(version));
    }
    Ok(chain)
}

/// Where to dial an admitted record, as base-consensus's `PeerUtils::enr_to_multiaddr`: its
/// `ip`/`tcp` socket, else its `ip6`/`tcp6` socket, and its libp2p peer id.
pub(super) fn dial_target(enr: &Enr) -> Option<(SocketAddr, Libp2pPeerId)> {
    let socket = |ip: &[u8], port: &[u8]| -> Option<SocketAddr> {
        let port = rlp_u16(enr.get_raw(port)?).ok()?;
        let ip: IpAddr = match rlp_bytes(enr.get_raw(ip)?).ok()? {
            &[a, b, c, d] => Ipv4Addr::new(a, b, c, d).into(),
            bytes => Ipv6Addr::from(<[u8; 16]>::try_from(bytes).ok()?).into(),
        };
        Some(SocketAddr::new(ip, port))
    };
    let addr = socket(b"ip", b"tcp")
        .filter(SocketAddr::is_ipv4)
        .or_else(|| socket(b"ip6", b"tcp6").filter(SocketAddr::is_ipv6))?;
    Some((addr, node_peer_id(&enr.peer_id())?))
}

/// An RLP unsigned integer as alloy-rlp's `u16::decode` reads one.
fn rlp_u16(raw: &[u8]) -> Result<u16, &'static str> {
    let bytes = rlp_bytes(raw)?;
    if bytes.len() > 2 {
        return Err("overflow");
    }
    if bytes.first() == Some(&0) {
        return Err("leading zero");
    }
    Ok(bytes.iter().fold(0u16, |acc, b| acc << 8 | u16::from(*b)))
}

/// The checks the enr crate makes while decoding a record, beyond those `Enr::decode` makes:
/// the ports decode as `u16` and the addresses as 4 and 16 bytes.
fn check_keys(enr: &Enr) -> Result<(), &'static str> {
    for key in [&b"tcp"[..], b"tcp6", b"udp", b"udp6"] {
        if let Some(raw) = enr.get_raw(key) {
            rlp_u16(raw)?;
        }
    }
    for (key, len) in [(&b"ip"[..], 4), (b"ip6", 16)] {
        if let Some(raw) = enr.get_raw(key)
            && rlp_bytes(raw)?.len() != len
        {
            return Err("unexpected length");
        }
    }
    Ok(())
}

/// Parses an ENR's text form as base-consensus does (the enr crate's `Enr::from_str`): the
/// `enr:` prefix is optional, base64 padding is refused, and the per-key checks apply.
pub(super) fn parse_enr(text: &str) -> Result<Enr, String> {
    if text.len() < 4 {
        return Err("Invalid ENR string".to_owned());
    }
    let body = text.strip_prefix("enr:").unwrap_or(text);
    if body.contains('=') {
        return Err("Invalid base64 encoding".to_owned());
    }
    let enr = Enr::from_text(&format!("enr:{body}")).map_err(|e| format!("{e:?}"))?;
    check_admissible(&enr)?;
    Ok(enr)
}

/// [`check_keys`] for a record from discovery or text.
pub(super) fn check_admissible(enr: &Enr) -> Result<(), String> {
    check_keys(enr).map_err(|e| format!("Invalid ENR: {e}"))
}

/// The libp2p peer id of a discovery node id (an uncompressed secp256k1 key without its prefix).
pub(super) fn node_peer_id(id: &PeerId) -> Option<Libp2pPeerId> {
    let mut uncompressed = [4u8; 65];
    uncompressed[1..].copy_from_slice(id.as_slice());
    Some(RemoteKey::Secp256k1(PublicKey::from_slice(&uncompressed).ok()?).peer_id())
}

#[cfg(test)]
mod tests {
    use secp256k1::SecretKey;

    use super::*;

    fn record(value: Option<Vec<u8>>) -> Enr {
        let key = SecretKey::from_byte_array([5; 32]).unwrap();
        let entries: Vec<_> = value.into_iter().map(|v| (OPSTACK_KEY.to_vec(), v)).collect();
        Enr::build_with_entries(&key, 1, Some([10, 0, 0, 1].into()), 9222, 9223, None, &entries)
    }

    #[test]
    fn admits_only_our_chain_at_version_zero() {
        // base-consensus's test vector: Base mainnet encodes as 0x83854200.
        assert_eq!(opstack_value(8453), [0x83, 0x85, 0x42, 0x00]);
        assert_eq!(validate(&record(Some(opstack_value(8453))), 8453), Ok(()));
        assert_eq!(
            validate(&record(Some(opstack_value(84532))), 8453),
            Err(EnrRejection::InvalidChainId(84532))
        );
        assert_eq!(validate(&record(None), 8453), Err(EnrRejection::MissingKey));
        assert_eq!(
            validate(&record(Some(vec![0x83, 0x85, 0x42, 0x01])), 8453),
            Err(EnrRejection::InvalidVersion(1))
        );
        // A missing version, a non-minimal varint and a list do not decode.
        assert!(matches!(
            validate(&record(Some(vec![0x82, 0x85, 0x42])), 8453),
            Err(EnrRejection::Decode(_))
        ));
        assert!(matches!(
            validate(&record(Some(vec![0x84, 0x85, 0xc2, 0x00, 0x00])), 8453),
            Err(EnrRejection::Decode(_))
        ));
        assert!(matches!(validate(&record(Some(vec![0xc0])), 8453), Err(EnrRejection::Decode(_))));
        // A ten-byte chain id loses its bits past 2^64, as unsigned-varint 0.8 decodes it.
        let mut wide = vec![0x8c, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x02, 0x00];
        wide[0] = 0x80 + 11;
        assert_eq!(validate(&record(Some(wide)), 8453), Err(EnrRejection::InvalidChainId(0)));
        let (addr, peer) = dial_target(&record(None)).unwrap();
        assert_eq!(addr, "10.0.0.1:9222".parse().unwrap());
        assert_eq!(&peer.as_bytes()[..2], &[0x00, 0x25]);
    }
}
