//! Contains the [`BootNode`] type which is used to represent a boot node in the network.

use std::str::FromStr;

use derive_more::{Display, From};
use discv5::{
    Enr,
    multiaddr::{Multiaddr, Protocol},
};
use serde::{Deserialize, Serialize};

use super::utils::{PeerIdConversionError, PeerUtils};
use crate::NodeRecord;

/// Errors that can occur when parsing a bootnode.
#[derive(Debug, thiserror::Error)]
pub enum BootNodeParseError {
    /// Failed to parse ENR.
    #[error("Failed to parse ENR: {0}")]
    Enr(String),
    /// Failed to parse node record.
    #[error("Failed to parse node record: {0}")]
    NodeRecord(String),
    /// Failed to convert peer ID.
    #[error(transparent)]
    PeerIdConversion(#[from] PeerIdConversionError),
}

/// A boot node can be added either as a string in either 'enode' URL scheme or serialized from
/// [`Enr`] type.
#[derive(Clone, Debug, PartialEq, Eq, Hash, From, Display, Serialize, Deserialize)]
pub enum BootNode {
    /// An unsigned node record.
    #[display("{_0}")]
    Enode(Multiaddr),
    /// A signed node record.
    #[display("{_0:?}")]
    Enr(Enr),
}

impl BootNode {
    /// Parses a [`NodeRecord`] and serializes according to CL format. Note: [`discv5`] is
    /// originally a CL library hence needs this format to add the node.
    pub fn from_unsigned(node_record: NodeRecord) -> Result<Self, PeerIdConversionError> {
        let p2p_id = discv5::libp2p_identity::PeerId::from_bytes(
            &PeerUtils::local_id_to_p2p_id(node_record.id)?.to_bytes(),
        )
        .expect("libp2p peer id bytes are valid");
        let multi_address = Multiaddr::from(node_record.address)
            .with(Protocol::Udp(node_record.udp_port))
            .with(Protocol::Tcp(node_record.tcp_port))
            .with(Protocol::P2p(p2p_id));
        Ok(Self::Enode(multi_address))
    }

    /// Converts a [`BootNode`] into a [`Multiaddr`].
    pub fn to_multiaddr(&self) -> Option<Multiaddr> {
        match self {
            Self::Enode(addr) => Some(addr.clone()),
            Self::Enr(enr) => PeerUtils::enr_to_multiaddr(enr)
                .and_then(|addr| Multiaddr::from_str(&addr.to_string()).ok()),
        }
    }

    /// Helper method to parse a bootnode from a string.
    pub fn parse_bootnode(raw: &str) -> Result<Self, BootNodeParseError> {
        // If the string starts with "enr:" it is an ENR record.
        if raw.starts_with("enr:") {
            let enr = Enr::from_str(raw).map_err(BootNodeParseError::Enr)?;
            return Ok(Self::from(enr));
        }
        // Otherwise, attempt to use the Node Record format.
        let record =
            NodeRecord::from_str(raw).map_err(|e| BootNodeParseError::NodeRecord(e.to_string()))?;
        Ok(Self::from_unsigned(record)?)
    }
}

#[cfg(test)]
mod tests {
    use std::{net::Ipv4Addr, str::FromStr};

    use discv5::{
        enr::{CombinedPublicKey, k256},
        handler::NodeContact,
    };
    use rstest::rstest;

    use super::*;
    use crate::PeerUtils;

    #[test]
    fn test_derive_bootnode_enode_multiaddr() {
        let hardcoded_enode = "enode://2bd2e657bb3c8efffb8ff6db9071d9eb7be70d7c6d7d980ff80fc93b2629675c5f750bc0a5ef27cd788c2e491b8795a7e9a4a6e72178c14acc6753c0e5d77ae4@34.65.205.244:30305";
        let node_record = NodeRecord::from_str(hardcoded_enode).unwrap();
        let boot_node = BootNode::from_unsigned(node_record).unwrap();

        // Get the substring from hardcoded_enode between the second / and before the @
        let peer_id = hardcoded_enode
            [hardcoded_enode.find('/').unwrap() + 2..hardcoded_enode.find('@').unwrap()]
            .to_string();

        let peer_id = crate::PeerId::from_str(&peer_id).unwrap();
        let p2p_peer_id = discv5::libp2p_identity::PeerId::from_bytes(
            &PeerUtils::local_id_to_p2p_id(peer_id).unwrap().to_bytes(),
        )
        .unwrap();

        let expected_multiaddr = Multiaddr::empty()
            .with(Protocol::Ip4(Ipv4Addr::new(34, 65, 205, 244)))
            .with(Protocol::Udp(30305))
            .with(Protocol::Tcp(30305))
            .with(Protocol::P2p(p2p_peer_id));

        assert_eq!(boot_node.to_multiaddr(), Some(expected_multiaddr));
    }

    #[test]
    fn test_derive_bootnode_enode_multiaddr_back_and_forth() {
        let hardcoded_enode = "enode://2bd2e657bb3c8efffb8ff6db9071d9eb7be70d7c6d7d980ff80fc93b2629675c5f750bc0a5ef27cd788c2e491b8795a7e9a4a6e72178c14acc6753c0e5d77ae4@34.65.205.244:30305";
        let node_record = NodeRecord::from_str(hardcoded_enode).unwrap();
        let boot_node = BootNode::from_unsigned(node_record).unwrap();
        let multiaddr = boot_node.to_multiaddr().unwrap();

        let node_contact = NodeContact::try_from_multiaddr(multiaddr).unwrap();

        // The public key contained in the NodeContact is used to connect to the
        // bootnode.
        let contact_pkey = node_contact.public_key();

        // We get the expected public key from the enode information.
        let peer_id = hardcoded_enode
            [hardcoded_enode.find('/').unwrap() + 2..hardcoded_enode.find('@').unwrap()]
            .to_string();
        let peer_id = crate::PeerId::from_str(&peer_id).unwrap();

        // The public key from the peer id is using the uncompressed form.
        let pkey_secp256k1 = PeerUtils::peer_id_to_secp256k1_pubkey(peer_id).unwrap();
        let p2p_public_key: discv5::libp2p_identity::secp256k1::PublicKey =
            discv5::libp2p_identity::secp256k1::PublicKey::try_from_bytes(
                &pkey_secp256k1.serialize(),
            )
            .unwrap();

        let expected_pkey: CombinedPublicKey =
            k256::ecdsa::VerifyingKey::from_sec1_bytes(&p2p_public_key.to_bytes()).unwrap().into();

        // These two keys should be equal.
        assert_eq!(contact_pkey, expected_pkey);
    }

    #[derive(Debug, Clone, Copy)]
    enum ParseErrorKind {
        Enr,
        NodeRecord,
        PeerIdConversion,
    }

    #[rstest]
    #[case("enr:invalid", ParseErrorKind::Enr)]
    #[case("enode://invalid@127.0.0.1:30303", ParseErrorKind::NodeRecord)]
    #[case(
        "enode://00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000@127.0.0.1:30303",
        ParseErrorKind::PeerIdConversion
    )]
    fn test_parse_bootnode_error_variants(#[case] raw: &str, #[case] expected: ParseErrorKind) {
        let err = BootNode::parse_bootnode(raw).expect_err("input should fail to parse");
        match (expected, err) {
            (ParseErrorKind::Enr, BootNodeParseError::Enr(_))
            | (ParseErrorKind::NodeRecord, BootNodeParseError::NodeRecord(_))
            | (ParseErrorKind::PeerIdConversion, BootNodeParseError::PeerIdConversion(_)) => {}
            (expected, actual) => {
                panic!("expected {expected:?}, got {actual:?}");
            }
        }
    }
}
