//! Lightweight `enode://` and EIP-778 `enr:` bootnode parser for `basectl`.
//!
//! Uses [`base_consensus_peer_types::NodeRecord`] for unsigned `enode://` records and the pure-Rust
//! `enr` crate (`k256` backend) for signed EIP-778 `enr:` records, avoiding `libp2p`, `discv5`,
//! and C `secp256k1-sys` in the CLI binary.

use std::str::FromStr;

use base_consensus_peer_types::NodeRecord;
use enr::{Enr, k256::ecdsa::SigningKey};

/// A signed secp256k1 EIP-778 Ethereum Node Record.
pub type EnrRecord = Enr<SigningKey>;

/// Errors returned while parsing a [`BootNode`].
#[derive(Debug, thiserror::Error)]
pub enum BootNodeParseError {
    /// Failed to parse ENR.
    #[error("Failed to parse ENR: {0}")]
    Enr(String),
    /// Failed to parse node record.
    #[error("Failed to parse node record: {0}")]
    NodeRecord(String),
    /// The enode peer ID is not a valid uncompressed secp256k1 public key.
    #[error("Invalid peer id: {0}")]
    InvalidPeerId(String),
}

/// A parsed bootnode in either `enode://` or signed `enr:` form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BootNode {
    /// An unsigned `enode://` record.
    Enode(NodeRecord),
    /// A signed EIP-778 `enr:` record.
    Enr(EnrRecord),
}

impl BootNode {
    /// Parses a bootnode string (`enr:...` or `enode://...`).
    pub fn parse_bootnode(raw: &str) -> Result<Self, BootNodeParseError> {
        if raw.starts_with("enr:") {
            let enr = EnrRecord::from_str(raw).map_err(BootNodeParseError::Enr)?;
            return Ok(Self::Enr(enr));
        }

        let record =
            NodeRecord::from_str(raw).map_err(|e| BootNodeParseError::NodeRecord(e.to_string()))?;
        let mut uncompressed = [0u8; 65];
        uncompressed[0] = 0x04;
        uncompressed[1..].copy_from_slice(record.id.as_slice());
        k256::PublicKey::from_sec1_bytes(&uncompressed)
            .map_err(|e| BootNodeParseError::InvalidPeerId(e.to_string()))?;
        Ok(Self::Enode(record))
    }

    /// Formats an ENR bootnode as a libp2p multiaddr string (matching
    /// `base_consensus_peers::PeerUtils::enr_to_multiaddr`). Returns `None` for `enode://` records.
    pub fn to_multiaddr_string(&self) -> Option<String> {
        let Self::Enr(enr) = self else {
            return None;
        };
        let (ip_proto, ip, port) = if let Some(socket) = enr.tcp4_socket() {
            ("ip4", socket.ip().to_string(), socket.port())
        } else if let Some(socket) = enr.tcp6_socket() {
            ("ip6", socket.ip().to_string(), socket.port())
        } else {
            return None;
        };
        let compressed = enr.public_key().to_encoded_point(true);
        let peer_id = secp256k1_compressed_to_libp2p_peer_id(compressed.as_bytes())?;
        Some(format!("/{ip_proto}/{ip}/tcp/{port}/p2p/{peer_id}"))
    }
}

/// Encodes a 33-byte compressed secp256k1 public key as a base58btc libp2p `PeerId`.
///
/// Per the libp2p peer-id specification, a 33-byte secp256k1 key is serialized as the protobuf
/// message `PublicKey { Type = Secp256k1 (2), Data = <33 bytes> }` (37 bytes total) and wrapped
/// in an identity multihash (`code = 0x00`, `length = 0x25` = 37) since `37 <= 42`.
fn secp256k1_compressed_to_libp2p_peer_id(compressed: &[u8]) -> Option<String> {
    if compressed.len() != 33 {
        return None;
    }
    let mut multihash = [0u8; 39];
    multihash[0] = 0x00; // multihash: identity
    multihash[1] = 0x25; // length: 37 bytes
    multihash[2] = 0x08; // field 1 (KeyType), varint
    multihash[3] = 0x02; // KeyType::Secp256k1
    multihash[4] = 0x12; // field 2 (Data), length-delimited
    multihash[5] = 0x21; // length: 33 bytes
    multihash[6..].copy_from_slice(compressed);
    Some(bs58::encode(multihash).into_string())
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use super::*;

    #[test]
    fn rejects_tampered_enr_signature_and_content() {
        let raw = base_common_chains::ChainConfig::mainnet().bootnodes.consensus[0];
        assert!(BootNode::parse_bootnode(raw).is_ok());
        let mut chars: Vec<char> = raw.chars().collect();
        // Flip a character in the signature region (near the start of the base64url payload).
        let sig_idx = 10;
        chars[sig_idx] = if chars[sig_idx] == 'A' { 'B' } else { 'A' };
        let tampered_sig: String = chars.iter().collect();
        assert!(BootNode::parse_bootnode(&tampered_sig).is_err());
        // Flip a character in the content region (near the end of the payload).
        let mut content_chars: Vec<char> = raw.chars().collect();
        let content_idx = content_chars.len() - 4;
        content_chars[content_idx] = if content_chars[content_idx] == 'A' { 'B' } else { 'A' };
        let tampered_content: String = content_chars.iter().collect();
        assert!(BootNode::parse_bootnode(&tampered_content).is_err());
    }

    #[test]
    fn parses_valid_signed_enr_and_derives_multiaddr() {
        let raw = base_common_chains::ChainConfig::mainnet()
            .bootnodes
            .consensus
            .iter()
            .copied()
            .find(|b| b.starts_with("enr:"))
            .expect("mainnet config should contain at least one ENR bootnode");
        let bootnode = BootNode::parse_bootnode(raw).expect("mainnet CL bootnode should parse");
        let BootNode::Enr(ref enr) = bootnode else {
            panic!("expected ENR bootnode");
        };
        assert!(enr.ip4().is_some() || enr.ip6().is_some());
        let multiaddr = bootnode.to_multiaddr_string().expect("expected multiaddr");
        assert_eq!(
            multiaddr,
            "/ip4/3.231.138.188/tcp/9222/p2p/16Uiu2HAm4wN4epAyuj82ix2QC1Uc2vQd833szwvsNpLqhubPz8xa"
        );
    }

    #[test]
    fn rejects_invalid_enr() {
        assert!(BootNode::parse_bootnode("enr:!!!").is_err());
        assert!(BootNode::parse_bootnode("enr:-cl-record").is_err());
    }

    #[test]
    fn parses_enode_bootnode() {
        let raw = "enode://2bd2e657bb3c8efffb8ff6db9071d9eb7be70d7c6d7d980ff80fc93b2629675c5f750bc0a5ef27cd788c2e491b8795a7e9a4a6e72178c14acc6753c0e5d77ae4@34.65.205.244:30305";
        let record = NodeRecord::from_str(raw).unwrap();
        assert_eq!(record.address, IpAddr::V4(Ipv4Addr::new(34, 65, 205, 244)));
        assert_eq!(record.tcp_port, 30305);
        assert_eq!(record.udp_port, 30305);
        let bootnode = BootNode::parse_bootnode(raw).unwrap();
        assert!(matches!(bootnode, BootNode::Enode(_)));
        assert_eq!(bootnode.to_multiaddr_string(), None);
    }
}
