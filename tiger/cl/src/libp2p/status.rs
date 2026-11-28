//! A read-only snapshot of the transport for the node RPC's `opp2p_*` methods
//! ([`super::Libp2p::status`]), with the pieces the core thread gathers for it: the peers'
//! identify messages and multiaddrs in text form.

use std::{net::IpAddr, time::Duration};

use alloy_primitives::{B256, keccak256};

use super::{
    Libp2pPeerId, base58_encode,
    identity::RemoteKey,
    protobuf::{ProtoError, Reader, uvarint},
};

/// The transport as the `opp2p_*` methods report it, shaped after base-consensus's
/// `crates/consensus/gossip/src/rpc/request.rs`.
#[derive(Debug, Clone)]
pub struct Libp2pStatus {
    /// This node.
    pub local: Libp2pLocal,
    /// The connected peers and the identify peerstore's peers, each once; only peers whose id
    /// holds a secp256k1 key, as base-consensus lists.
    pub peers: Vec<Libp2pPeer>,
    /// The identify peerstore's size (at most [`PEERSTORE_SIZE`]).
    pub known: usize,
    /// The connection gate: peers, addresses and subnets blocked through the RPC.
    pub blocked_peers: Vec<Libp2pPeerId>,
    /// Blocked IP addresses.
    pub blocked_addrs: Vec<IpAddr>,
    /// Blocked subnets as address and prefix length, as given.
    pub blocked_subnets: Vec<(IpAddr, u8)>,
    /// Protected peers: the RPC's and the trusted peers.
    pub protected: Vec<Libp2pPeerId>,
    /// The discv5 routing table's ENRs in text form (empty without discovery).
    pub discovery_table: Vec<String>,
    /// Routing table nodes with a live discv5 session.
    pub discovery_connected: usize,
    /// Peers subscribed to each block topic, v1 to v4.
    pub block_topic_peers: [usize; 4],
    /// The established connection cap (`--p2p.peers.hi`).
    pub max_peers: u32,
}

/// This node.
#[derive(Debug, Clone)]
pub struct Libp2pLocal {
    /// Its libp2p peer id.
    pub peer_id: Libp2pPeerId,
    /// Its discv5 node id.
    pub node_id: B256,
    /// Its ENR in text form; `None` without discovery.
    pub enr: Option<String>,
    /// Its bound listen multiaddr with `/p2p/<id>`.
    pub addresses: Vec<String>,
    /// The L2 chain id.
    pub chain_id: u64,
}

/// One peer.
#[derive(Debug, Clone)]
pub struct Libp2pPeer {
    /// Its libp2p peer id.
    pub peer_id: Libp2pPeerId,
    /// Its discv5 node id.
    pub node_id: B256,
    /// Its ENR, when it is in the discv5 routing table.
    pub enr: Option<String>,
    /// The chain id of its ENR's `opstack` entry (version 0 only).
    pub chain_id: Option<u64>,
    /// Whether its discv5 session was initiated by it; `None` when it is not in the routing
    /// table or has no session.
    pub disc_incoming: Option<bool>,
    /// Whether it is connected now.
    pub connected: bool,
    /// Whether it is protected (RPC or trusted).
    pub protected: bool,
    /// Its identify message, when it is in the peerstore.
    pub identify: Option<Identify>,
    /// The last yamux ping round trip.
    pub latency: Option<Duration>,
    /// Whether it is subscribed to a block topic.
    pub gossip_blocks: bool,
    /// Its peer score.
    pub score: f64,
    /// The score's IP colocation component.
    pub ip_colocation: f64,
    /// The score's behaviour penalty component.
    pub behaviour: f64,
    /// The score's topic component.
    pub topic: f64,
}

/// A change to the connection gate or the connections, from the RPC (base-consensus's
/// `P2pRpcRequest` mutations); applied by the core thread, fire and forget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Libp2pControl {
    /// Dial a multiaddr `/ip4|ip6|dns4|dns/<host>/tcp/<port>/p2p/<id>` unless the gate blocks it.
    Connect(String),
    /// Close the connection to a peer.
    Disconnect(Libp2pPeerId),
    /// Refuse a peer's future inbound connections and dials, and drop its messages and
    /// subscriptions (gossipsub's blacklist); an existing connection stays.
    BlockPeer(Libp2pPeerId),
    /// Reverses [`Self::BlockPeer`].
    UnblockPeer(Libp2pPeerId),
    /// Refuse future connections with an IP.
    BlockAddr(IpAddr),
    /// Reverses [`Self::BlockAddr`].
    UnblockAddr(IpAddr),
    /// Refuse future connections within a subnet (address and prefix length).
    BlockSubnet(IpAddr, u8),
    /// Reverses [`Self::BlockSubnet`].
    UnblockSubnet(IpAddr, u8),
    /// Exempt a peer from the connection cap and score bans.
    Protect(Libp2pPeerId),
    /// Reverses [`Self::Protect`] (trusted peers stay protected).
    Unprotect(Libp2pPeerId),
}

/// Peers known by identify, connected or not (base-consensus's identify peerstore size).
pub(super) const PEERSTORE_SIZE: usize = 1024;

/// A peer's identify message (`/ipfs/id/1.0.0`), the fields the RPC reports.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identify {
    /// `agentVersion`.
    pub user_agent: String,
    /// `protocolVersion`.
    pub protocol_version: String,
    /// The protocols it lists.
    pub protocols: Vec<String>,
    /// Its listen multiaddrs in text form (ones with protocols not read here are left out),
    /// without `/p2p/<id>`.
    pub listen_addrs: Vec<String>,
}

impl Identify {
    /// Decodes a length-prefixed identify message.
    pub(super) fn decode(framed: &[u8]) -> Result<Self, ProtoError> {
        let (len, used) = uvarint(framed).ok().flatten().ok_or(ProtoError::Eof)?;
        let body = framed.get(used..used + len as usize).ok_or(ProtoError::Eof)?;
        let mut r = Reader::new(body);
        let mut out = Self::default();
        while !r.is_eof() {
            match r.tag()? {
                18 => out.listen_addrs.extend(multiaddr_text(r.bytes()?)),
                26 => out.protocols.push(r.string()?.to_owned()),
                42 => out.protocol_version = r.string()?.to_owned(),
                50 => out.user_agent = r.string()?.to_owned(),
                tag => r.skip(tag)?,
            }
        }
        Ok(out)
    }
}

/// The discv5 node id of a secp256k1 key: keccak256 of its uncompressed point.
pub(super) fn node_id(key: &RemoteKey) -> Option<B256> {
    match key {
        RemoteKey::Secp256k1(key) => Some(keccak256(&key.serialize_uncompressed()[1..])),
        _ => None,
    }
}

/// The text form of a binary multiaddr, for the protocols peers advertise; `None` for one with
/// a protocol not read here or malformed.
pub(super) fn multiaddr_text(mut bytes: &[u8]) -> Option<String> {
    let mut out = String::new();
    let take = |n: usize, bytes: &mut &[u8]| -> Option<Vec<u8>> {
        let (head, rest) = (bytes.get(..n)?.to_vec(), bytes.get(n..)?);
        *bytes = rest;
        Some(head)
    };
    while !bytes.is_empty() {
        let (code, used) = uvarint(bytes).ok().flatten()?;
        bytes = &bytes[used..];
        let sized = |bytes: &mut &[u8]| -> Option<usize> {
            let (len, used) = uvarint(bytes).ok().flatten()?;
            *bytes = &bytes[used..];
            Some(len as usize)
        };
        match code {
            4 => {
                let ip: [u8; 4] = take(4, &mut bytes)?.try_into().ok()?;
                out += &format!("/ip4/{}", std::net::Ipv4Addr::from(ip));
            }
            41 => {
                let ip: [u8; 16] = take(16, &mut bytes)?.try_into().ok()?;
                out += &format!("/ip6/{}", std::net::Ipv6Addr::from(ip));
            }
            6 | 273 => {
                let port = u16::from_be_bytes(take(2, &mut bytes)?.try_into().ok()?);
                out += &format!("/{}/{port}", if code == 6 { "tcp" } else { "udp" });
            }
            53..=56 => {
                let len = sized(&mut bytes)?;
                let name = String::from_utf8(take(len, &mut bytes)?).ok()?;
                let proto = ["dns", "dns4", "dns6", "dnsaddr"][(code - 53) as usize];
                out += &format!("/{proto}/{name}");
            }
            421 => {
                let len = sized(&mut bytes)?;
                out += &format!("/p2p/{}", base58_encode(&take(len, &mut bytes)?));
            }
            460 => out += "/quic",
            461 => out += "/quic-v1",
            477 => out += "/ws",
            478 => out += "/wss",
            _ => return None,
        }
    }
    Some(out)
}

/// Whether `ip` is in the subnet `net/prefix` (same family, equal leading `prefix` bits).
pub(super) fn in_subnet(ip: IpAddr, net: IpAddr, prefix: u8) -> bool {
    let (ip, net, bits): (u128, u128, u32) = match (ip, net) {
        (IpAddr::V4(a), IpAddr::V4(b)) => (u32::from(a).into(), u32::from(b).into(), 32),
        (IpAddr::V6(a), IpAddr::V6(b)) => (a.into(), b.into(), 128),
        _ => return false,
    };
    let prefix = u32::from(prefix).min(bits);
    let shift = bits - prefix;
    shift >= bits || (ip >> shift) == (net >> shift)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::libp2p::protobuf::{put_bytes, put_varint};

    #[test]
    fn decodes_identify_and_multiaddrs() {
        // /ip4/1.2.3.4/tcp/9222, /ip6/::1/udp/9223/quic-v1, /dns4/a.b/tcp/1, and one with an
        // unknown protocol (code 999), which is left out.
        let addrs: [&[u8]; 4] = [
            &[4, 1, 2, 3, 4, 6, 0x24, 0x06],
            &[
                41, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0x91, 0x02, 0x24, 0x07, 0xcd,
                0x03,
            ],
            &[54, 3, b'a', b'.', b'b', 6, 0, 1],
            &[0xe7, 0x07, 0],
        ];
        let mut body = Vec::new();
        put_bytes(&mut body, 1, b"key");
        for a in addrs {
            put_bytes(&mut body, 2, a);
        }
        put_bytes(&mut body, 3, b"/meshsub/1.2.0");
        put_bytes(&mut body, 3, b"/ipfs/ping/1.0.0");
        put_bytes(&mut body, 4, &[4, 9, 9, 9, 9, 6, 0, 1]);
        put_bytes(&mut body, 5, b"ipfs/0.1.0");
        put_bytes(&mut body, 6, b"base");
        let mut framed = Vec::new();
        put_varint(&mut framed, body.len() as u64);
        framed.extend_from_slice(&body);
        let identify = Identify::decode(&framed).unwrap();
        assert_eq!(identify.user_agent, "base");
        assert_eq!(identify.protocol_version, "ipfs/0.1.0");
        assert_eq!(identify.protocols, ["/meshsub/1.2.0", "/ipfs/ping/1.0.0"]);
        assert_eq!(
            identify.listen_addrs,
            ["/ip4/1.2.3.4/tcp/9222", "/ip6/::1/udp/9223/quic-v1", "/dns4/a.b/tcp/1"]
        );
        assert!(Identify::decode(&framed[..framed.len() - 1]).is_err());
    }
}
