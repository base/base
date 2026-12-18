//! Error types for the gossip networking module.

use std::net::IpAddr;

use derive_more::From;
use libp2p::{Multiaddr, PeerId};
use thiserror::Error;

use crate::BehaviourError;

/// Error encountered when publishing a payload to the gossip network.
///
/// Represents failures in the payload publishing pipeline, including
/// network-level publishing errors and payload encoding issues.
#[derive(Debug, Error)]
pub enum PublishError {
    /// Failed to publish the payload via `GossipSub` protocol.
    ///
    /// This can occur due to network connectivity issues, mesh topology
    /// problems, or protocol-level errors in the libp2p stack.
    #[error("Failed to publish payload: {0}")]
    PublishError(#[from] libp2p::gossipsub::PublishError),

    /// Failed to encode the payload before publishing.
    ///
    /// Indicates an issue with serializing the payload data structure
    /// into the binary format expected by the network protocol.
    #[error("Failed to encode payload: {0}")]
    EncodeError(#[from] HandlerEncodeError),
}

/// Error encountered when encoding payloads in the block handler.
///
/// Represents failures in the payload serialization process, typically
/// occurring when converting Base data structures to network format.
#[derive(Debug, Error)]
pub enum HandlerEncodeError {
    /// A compact block cannot be propagated without all detached signatures.
    #[error("PQ signatures unavailable or oversized")]
    Sidecars,
    /// Failed to encode the Base payload envelope.
    ///
    /// This error indicates issues with serializing the Base network payload
    /// structure, which contains the consensus data being gossiped.
    #[error("Failed to encode payload: {0}")]
    PayloadEncodeError(#[from] base_common_rpc_types_engine::PayloadEnvelopeEncodeError),

    /// Attempted to publish to an unknown or unsubscribed topic.
    ///
    /// This error occurs when trying to publish to a `GossipSub` topic that
    /// is not recognized or that the node is not subscribed to.
    #[error("Unknown topic: {0}")]
    UnknownTopic(libp2p::gossipsub::TopicHash),
}

/// An error type for the [`crate::GossipDriverBuilder`].
#[derive(Debug, Clone, PartialEq, Eq, From, Error)]
pub enum GossipDriverBuilderError {
    /// A TCP error.
    #[error("TCP error")]
    TcpError,
    /// An error when building the gossip behaviour.
    #[error("error building gossip behaviour")]
    BehaviourError(BehaviourError),
}

/// An error type representing reasons why a peer connection cannot be established.
#[derive(Debug, Clone, Error)]
pub enum ConnectionError {
    /// Failed to extract `PeerId` from Multiaddr.
    #[error("Failed to extract PeerId from Multiaddr: {addr}")]
    InvalidMultiaddr {
        /// The multiaddress that failed to be parsed or does not contain a valid `PeerId` component
        addr: Multiaddr,
    },
    /// Already dialing this peer.
    #[error("Already dialing peer: {peer_id}")]
    AlreadyDialing {
        /// The `PeerId` of the peer that is already being dialed
        peer_id: PeerId,
    },
    /// Dial threshold reached for this peer.
    #[error("Dial threshold reached for peer: {addr}")]
    ThresholdReached {
        /// The multiaddress of the peer that has reached the maximum dial attempts
        addr: Multiaddr,
    },
    /// Peer is blocked.
    #[error("Peer is blocked: {peer_id}")]
    PeerBlocked {
        /// The `PeerId` of the peer that is on the blocklist
        peer_id: PeerId,
    },
    /// Failed to extract IP address from Multiaddr.
    #[error("Failed to extract IP address from Multiaddr: {addr}")]
    InvalidIpAddress {
        /// The multiaddress that does not contain a valid IP address component
        addr: Multiaddr,
    },
    /// IP address is blocked.
    #[error("IP address is blocked: {ip}")]
    AddressBlocked {
        /// The IP address that is on the blocklist
        ip: IpAddr,
    },
    /// IP address is in a blocked subnet.
    #[error("IP address {ip} is in a blocked subnet")]
    SubnetBlocked {
        /// The IP address that belongs to a blocked subnet range
        ip: IpAddr,
    },
}

impl ConnectionError {
    /// Metric label for administrative denials only.
    pub const fn block_reason(&self) -> Option<&'static str> {
        match self {
            Self::PeerBlocked { .. } => Some("blocked_peer"),
            Self::AddressBlocked { .. } => Some("blocked_address"),
            Self::SubnetBlocked { .. } => Some("blocked_subnet"),
            _ => None,
        }
    }
}
