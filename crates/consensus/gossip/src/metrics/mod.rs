//! Metrics for the Gossip stack.

use std::{error::Error, io};

use libp2p::{TransportError, core::Endpoint, dns};

use crate::ConnectionError;

base_metrics::define_metrics! {
    base_node

    #[describe("Events received by the gossip protocol")]
    #[label(name = "type", default = ["message", "subscribed", "unsubscribed", "slow_peer", "not_supported"])]
    gossip_event: gauge,

    #[describe("Events received by the libp2p gossipsub Swarm")]
    #[label(
        name = "type",
        default = [
            "subscribed",
            "unsubscribed",
            "gossipsub_not_supported",
            "slow_peer",
            "message_received"
        ]
    )]
    gossipsub_event: gauge,

    #[describe("Connections made to the libp2p Swarm")]
    #[label(
        name = "type",
        default = [
            "connected",
            "outgoing_error",
            "incoming_error",
            "closed",
            "blocked_inbound",
            "blocked_outbound"
        ]
    )]
    gossipsub_connection: gauge,

    #[describe("Number of NetworkPayloadEnvelope gossipped out through the libp2p Swarm")]
    unsafe_block_published: gauge,

    #[describe("Number of peers connected to the libp2p gossip Swarm")]
    gossip_peer_count: gauge,

    #[describe("Whether the local node is subscribed to a block topic (0 or 1)")]
    #[label(name = "version", default = ["v1", "v2", "v3", "v4"])]
    block_topic_subscribed: gauge,

    #[describe("Number of connected peers advertising a block topic")]
    #[label(name = "version", default = ["v1", "v2", "v3", "v4"])]
    block_topic_peers: gauge,

    #[describe("Number of peers in the local block topic mesh")]
    #[label(name = "version", default = ["v1", "v2", "v3", "v4"])]
    block_topic_mesh_peers: gauge,

    #[describe("Block topic subscriptions removed at runtime after their fork grace period")]
    #[label(name = "version", default = ["v1", "v2", "v3"])]
    block_topic_retirements_total: counter,

    #[describe("Block messages blocked by topic retirement or a removed subscription")]
    #[label(name = "version", default = ["v1", "v2", "v3", "v4"])]
    #[label(name = "direction", default = ["inbound", "outbound"])]
    block_topic_blocked_total: counter,

    #[describe("Number of peers dialed by the libp2p Swarm")]
    dial_peer: gauge,

    #[describe("Number of errors when dialing peers")]
    #[label(
        name = "type",
        default = [
            "invalid_enr",
            "already_connected",
            "connection_error",
            "invalid_multiaddr",
            "already_dialing",
            "threshold_reached",
            "blocked_peer",
            "blocked_address",
            "blocked_subnet"
        ]
    )]
    dial_peer_error: gauge,

    #[describe("Number of inbound connection rejections by the connection gate")]
    #[label(
        name = "type",
        default = ["blocked_peer", "blocked_address", "blocked_subnet", "invalid_ip_address"]
    )]
    inbound_connection_error: gauge,

    #[describe("Calls made to the Gossip RPC module")]
    #[label(
        name = "method",
        default = [
            "opp2p_self",
            "opp2p_peerCount",
            "opp2p_peers",
            "opp2p_peerStats",
            "opp2p_discoveryTable",
            "opp2p_blockPeer",
            "opp2p_listBlockedPeers",
            "opp2p_blockAddr",
            "opp2p_unblockAddr",
            "opp2p_listBlockedAddrs",
            "opp2p_blockSubnet",
            "opp2p_unblockSubnet",
            "opp2p_listBlockedSubnets",
            "opp2p_protectPeer",
            "opp2p_unprotectPeer",
            "opp2p_connectPeer",
            "opp2p_disconnectPeer"
        ]
    )]
    rpc_calls: gauge,

    #[describe("Number of peers banned by the gossip stack")]
    banned_peers: gauge,

    #[describe("Observations of peer scores in the gossipsub mesh")]
    peer_scores: histogram,

    #[describe("Duration of peer connections in seconds")]
    gossip_peer_connection_duration_seconds: histogram,

    #[describe("Total number of block validation attempts")]
    block_validation_total: counter,

    #[describe("Number of successful block validations")]
    block_validation_success: counter,

    #[describe("Number of failed block validations by reason")]
    #[label(
        name = "reason",
        default = [
            "timestamp_future",
            "timestamp_past",
            "invalid_hash",
            "invalid_signature",
            "invalid_signer",
            "too_many_blocks",
            "block_seen",
            "invalid_block",
            "parent_beacon_root",
            "blob_gas_used",
            "excess_blob_gas",
            "withdrawals_root"
        ]
    )]
    block_validation_failed: counter,

    #[describe("Duration of block validation in seconds")]
    block_validation_duration_seconds: histogram,

    #[describe("Distribution of block versions")]
    #[label(name = "version", default = ["v1", "v2", "v3", "v4"])]
    block_version: counter,
}

impl Metrics {
    /// Count individual denials separately from the swarm's final connection outcome.
    pub fn record_block_reason(endpoint: Endpoint, reason: &'static str) {
        match endpoint {
            Endpoint::Listener => Self::inbound_connection_error(reason).increment(1.0),
            Endpoint::Dialer => Self::dial_peer_error(reason).increment(1.0),
        }
    }

    /// A genuine failure on any resolved candidate makes this a transport error.
    pub fn transport_blocked(error: &TransportError<io::Error>) -> bool {
        let TransportError::Other(error) = error else { return false };
        let Some(inner) = error.get_ref() else { return false };
        let mut source: &(dyn Error + 'static) = inner;
        loop {
            if let Some(dns) = source.downcast_ref::<dns::Error<io::Error>>() {
                return Self::dns_blocked(dns);
            }
            let Some(next) = source.source() else { return false };
            source = next;
        }
    }

    fn dns_blocked(error: &dns::Error<io::Error>) -> bool {
        match error {
            dns::Error::Dial(errors) => !errors.is_empty() && errors.iter().all(Self::dns_blocked),
            dns::Error::Transport(error) => matches!(
                error.get_ref().and_then(|e| e.downcast_ref::<ConnectionError>()),
                Some(
                    ConnectionError::AddressBlocked { .. } | ConnectionError::SubnetBlocked { .. }
                )
            ),
            _ => false,
        }
    }
}
