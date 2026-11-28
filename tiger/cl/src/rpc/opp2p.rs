//! The `opp2p_*` methods over libp2p, answered from the transport's status snapshot as
//! base-consensus answers them from its gossip driver and discv5 handler
//! (crates/consensus/rpc/src/p2p.rs, crates/consensus/gossip/src/rpc/{request,types}.rs).
//! Peer-dependent values differ between nodes; the shapes, the gate lists and the errors match.

use std::{collections::BTreeMap, net::IpAddr, thread, time::Duration};

use serde::Serialize;

use super::{
    jsonrpc::{INTERNAL_ERROR, INVALID_PARAMS, Params, RpcError},
    methods::{one, to_json},
    p2p::{IpNetParam, Multiaddr, PeerId},
};
use crate::{Libp2p, Libp2pControl, Libp2pPeerId, Libp2pStatus};

/// How long a method waits for the transport's snapshot before failing as base-consensus fails
/// when its gossip driver does not answer.
const STATUS_TIMEOUT: Duration = Duration::from_secs(5);

/// The waits between connected-peer checks after `opp2p_connectPeer` and
/// `opp2p_disconnectPeer`: backon's default exponential backoff (1 s doubling, three retries)
/// within base-consensus's 10 s total.
const PEER_STATE_WAITS: [Duration; 3] = [Duration::from_secs(1), Duration::from_secs(2), Duration::from_secs(4)];

/// The protocols base-consensus reports for itself.
const LOCAL_PROTOCOLS: [&str; 7] = [
    "/ipfs/id/push/1.0.0",
    "/meshsub/1.1.0",
    "/ipfs/ping/1.0.0",
    "/meshsub/1.2.0",
    "/ipfs/id/1.0.0",
    "/meshsub/1.0.0",
    "/floodsub/1.0.0",
];

/// `Connectedness` (serialized as its number).
const CONNECTED: u8 = 1;
const CANNOT_CONNECT: u8 = 3;
const NOT_CONNECTED: u8 = 0;
/// `Direction` (serialized as its number).
const UNKNOWN: u8 = 0;
const INBOUND: u8 = 1;
const OUTBOUND: u8 = 2;

/// base-consensus's `PeerInfo`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PeerInfo {
    #[serde(rename = "peerID")]
    peer_id: String,
    #[serde(rename = "nodeID")]
    node_id: String,
    user_agent: String,
    protocol_version: String,
    #[serde(rename = "ENR", skip_serializing_if = "Option::is_none")]
    enr: Option<String>,
    addresses: Vec<String>,
    protocols: Option<Vec<String>>,
    connectedness: u8,
    direction: u8,
    protected: bool,
    #[serde(rename = "chainID")]
    chain_id: u64,
    latency: u64,
    gossip_blocks: bool,
    scores: PeerScores,
}

/// base-consensus's `PeerScores`: only the gossip total is filled (rust-libp2p does not expose
/// the components).
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct PeerScores {
    gossip: GossipScores,
    req_resp: ReqRespScores,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct GossipScores {
    total: f64,
    blocks: TopicScores,
    #[serde(rename = "IPColocationFactor")]
    ip_colocation_factor: f64,
    behavioral_penalty: f64,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct TopicScores {
    time_in_mesh: f64,
    first_message_deliveries: f64,
    mesh_message_deliveries: f64,
    invalid_message_deliveries: f64,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReqRespScores {
    valid_responses: f64,
    error_responses: f64,
    rejected_payloads: f64,
}

/// base-consensus's `PeerDump`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PeerDump {
    total_connected: u32,
    peers: BTreeMap<String, PeerInfo>,
    banned_peers: Vec<String>,
    #[serde(rename = "bannedIPS")]
    banned_ips: Vec<IpAddr>,
    banned_subnets: Vec<String>,
}

/// base-consensus's `PeerCount`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PeerCount {
    connected_discovery: Option<usize>,
    connected_gossip: usize,
}

/// base-consensus's `PeerStats`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PeerStats {
    connected: usize,
    table: usize,
    #[serde(rename = "blocksTopic")]
    blocks_topic: usize,
    #[serde(rename = "blocksTopicV2")]
    blocks_topic_v2: usize,
    #[serde(rename = "blocksTopicV3")]
    blocks_topic_v3: usize,
    #[serde(rename = "blocksTopicV4")]
    blocks_topic_v4: usize,
    banned: usize,
    known: usize,
    max_peer_count: u32,
}

fn status(libp2p: &Libp2p) -> Result<Libp2pStatus, RpcError> {
    libp2p.status(STATUS_TIMEOUT).ok_or(RpcError::code(INTERNAL_ERROR))
}

fn node_id(id: &alloy_primitives::B256) -> String {
    // discv5's `NodeId` debug form: the whole id in lowercase hex.
    format!("0x{}", alloy_primitives::hex::encode(id))
}

/// A peer id param: libp2p's parse, then the transport's form of it.
fn peer_param(params: Params<'_>) -> Result<Option<Libp2pPeerId>, RpcError> {
    let text = one::<String>(params, "peer")?;
    PeerId::parse(&text).ok_or(RpcError::code(INVALID_PARAMS))?;
    // A SHA-256 peer id parses but names no secp256k1 peer the transport could act on.
    Ok(Libp2pPeerId::from_base58(&text))
}

/// base-consensus's `opp2p_peers` dump of the connected peers, or of the identify peerstore.
fn peer_dump(status: &Libp2pStatus, connected: bool) -> PeerDump {
    let peers = status
        .peers
        .iter()
        .filter(|peer| if connected { peer.connected } else { peer.identify.is_some() })
        .map(|peer| {
            let id = peer.peer_id.to_string();
            let identify = peer.identify.as_ref();
            let connectedness = if peer.connected {
                CONNECTED
            } else if status.blocked_peers.contains(&peer.peer_id) {
                CANNOT_CONNECT
            } else {
                NOT_CONNECTED
            };
            let info = PeerInfo {
                peer_id: id.clone(),
                node_id: node_id(&peer.node_id),
                user_agent: identify.map(|i| i.user_agent.clone()).unwrap_or_default(),
                protocol_version: identify.map(|i| i.protocol_version.clone()).unwrap_or_default(),
                enr: peer.enr.clone(),
                addresses: identify
                    .map(|i| i.listen_addrs.iter().map(|addr| format!("{addr}/p2p/{id}")).collect())
                    .unwrap_or_default(),
                protocols: identify.map(|i| i.protocols.clone()).filter(|protocols| !protocols.is_empty()),
                connectedness,
                direction: match peer.disc_incoming {
                    Some(true) => INBOUND,
                    Some(false) => OUTBOUND,
                    None => UNKNOWN,
                },
                protected: status.protected.contains(&peer.peer_id),
                chain_id: peer.chain_id.unwrap_or(0),
                latency: peer.latency.map_or(0, |latency| latency.as_secs()),
                gossip_blocks: peer.gossip_blocks,
                // base-consensus reads the score only for peers in the peerstore.
                scores: PeerScores {
                    gossip: GossipScores {
                        total: if identify.is_some() { peer.score } else { 0.0 },
                        ..GossipScores::default()
                    },
                    ..PeerScores::default()
                },
            };
            (id, info)
        })
        .collect();
    PeerDump {
        total_connected: status.peers.iter().filter(|peer| peer.connected).count() as u32,
        peers,
        banned_peers: status.blocked_peers.iter().map(ToString::to_string).collect(),
        banned_ips: status.blocked_addrs.clone(),
        banned_subnets: status.blocked_subnets.iter().map(|&(ip, prefix)| IpNetParam(ip, prefix).to_string()).collect(),
    }
}

/// Polls the connected peers until `peer` is (or is no longer) among them, as base-consensus's
/// connect and disconnect methods do; `still` is the error once the waits run out.
fn wait_for_peer(libp2p: &Libp2p, peer: &str, connected: bool, still: &'static str) -> Result<String, RpcError> {
    let mut waits = PEER_STATE_WAITS.iter();
    loop {
        let status = status(libp2p)?;
        if status.peers.iter().any(|p| p.connected && p.peer_id.to_string() == peer) == connected {
            return Ok("null".into());
        }
        match waits.next() {
            Some(wait) => thread::sleep(*wait),
            None => return Err(RpcError::new(INVALID_PARAMS, still)),
        }
    }
}

/// Answers an `opp2p_*` method over libp2p, or `None` when base-consensus does not register it.
pub(super) fn serve(libp2p: &Libp2p, method: &str, params: Params<'_>) -> Option<Result<String, RpcError>> {
    let control = |control: Libp2pControl| {
        libp2p.control(control);
        Ok("null".to_owned())
    };
    Some(match method {
        "opp2p_self" => status(libp2p).and_then(|status| {
            to_json(&PeerInfo {
                peer_id: status.local.peer_id.to_string(),
                node_id: node_id(&status.local.node_id),
                user_agent: "base".into(),
                protocol_version: String::new(),
                enr: status.local.enr,
                addresses: status.local.addresses,
                protocols: Some(LOCAL_PROTOCOLS.iter().map(|p| (*p).to_owned()).collect()),
                connectedness: CONNECTED,
                direction: INBOUND,
                protected: false,
                chain_id: status.local.chain_id,
                latency: 0,
                gossip_blocks: true,
                scores: PeerScores::default(),
            })
        }),
        "opp2p_peerCount" => status(libp2p).and_then(|status| {
            to_json(&PeerCount {
                connected_discovery: Some(status.discovery_connected),
                connected_gossip: status.peers.iter().filter(|peer| peer.connected).count(),
            })
        }),
        "opp2p_peers" => {
            one::<bool>(params, "connected").and_then(|connected| to_json(&peer_dump(&status(libp2p)?, connected)))
        }
        "opp2p_peerStats" => status(libp2p).and_then(|status| {
            let [v1, v2, v3, v4] = status.block_topic_peers;
            to_json(&PeerStats {
                connected: status.peers.iter().filter(|peer| peer.connected).count(),
                table: status.discovery_connected,
                blocks_topic: v1,
                blocks_topic_v2: v2,
                blocks_topic_v3: v3,
                blocks_topic_v4: v4,
                banned: status.blocked_peers.len(),
                known: status.known,
                max_peer_count: status.max_peers,
            })
        }),
        "opp2p_discoveryTable" => status(libp2p).and_then(|status| to_json(&status.discovery_table)),
        "opp2p_listBlockedPeers" => status(libp2p).and_then(|status| {
            to_json(&status.blocked_peers.iter().map(ToString::to_string).collect::<Vec<_>>())
        }),
        "opp2p_listBlockedAddrs" => status(libp2p).and_then(|status| to_json(&status.blocked_addrs)),
        "opp2p_listBlockedSubnets" => status(libp2p).and_then(|status| {
            to_json(&status.blocked_subnets.iter().map(|&(ip, p)| IpNetParam(ip, p).to_string()).collect::<Vec<_>>())
        }),
        "opp2p_blockPeer" | "opp2p_unblockPeer" | "opp2p_protectPeer" | "opp2p_unprotectPeer" => {
            peer_param(params).and_then(|peer| {
                let Some(peer) = peer else { return Ok("null".into()) };
                control(match method {
                    "opp2p_blockPeer" => Libp2pControl::BlockPeer(peer),
                    "opp2p_unblockPeer" => Libp2pControl::UnblockPeer(peer),
                    "opp2p_protectPeer" => Libp2pControl::Protect(peer),
                    _ => Libp2pControl::Unprotect(peer),
                })
            })
        }
        "opp2p_blockAddr" => one::<IpAddr>(params, "ip").and_then(|ip| control(Libp2pControl::BlockAddr(ip))),
        "opp2p_unblockAddr" => one::<IpAddr>(params, "ip").and_then(|ip| control(Libp2pControl::UnblockAddr(ip))),
        "opp2p_blockSubnet" => one::<IpNetParam>(params, "subnet")
            .and_then(|IpNetParam(ip, prefix)| control(Libp2pControl::BlockSubnet(ip, prefix))),
        "opp2p_unblockSubnet" => one::<IpNetParam>(params, "subnet")
            .and_then(|IpNetParam(ip, prefix)| control(Libp2pControl::UnblockSubnet(ip, prefix))),
        "opp2p_connectPeer" => one::<String>(params, "peer").and_then(|text| {
            let address = Multiaddr::parse(&text).ok_or_else(|| RpcError::new(INVALID_PARAMS, "Invalid multiaddr"))?;
            let peer = address
                .peer_id
                .ok_or_else(|| RpcError::new(INVALID_PARAMS, "Impossible to extract peer ID from multiaddr"))?;
            libp2p.control(Libp2pControl::Connect(text));
            wait_for_peer(libp2p, &peer, true, "Peer not connected")
        }),
        "opp2p_disconnectPeer" => one::<String>(params, "peer").and_then(|text| {
            PeerId::parse(&text).ok_or(RpcError::code(INVALID_PARAMS))?;
            if let Some(peer) = Libp2pPeerId::from_base58(&text) {
                libp2p.control(Libp2pControl::Disconnect(peer));
            }
            wait_for_peer(libp2p, &text, false, "Peers are still connected")
        }),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;
    use crate::Libp2pArgs;

    fn node(key: u8) -> Libp2p {
        let mut args = Libp2pArgs::default();
        let mut argv = ["--p2p.listen.ip=127.0.0.1", "--p2p.listen.tcp=0", "--p2p.no-discovery"]
            .map(String::from)
            .into_iter()
            .chain([format!("--p2p.priv.raw={}", alloy_primitives::hex::encode([key; 32]))]);
        while let Some(flag) = argv.next() {
            assert!(args.parse_flag(&flag, &mut argv).unwrap(), "{flag}");
        }
        Libp2p::start(args.config(8453, 2).unwrap(), vec!["/optimism/8453/3/blocks".into()]).unwrap().0
    }

    fn call(libp2p: &Libp2p, method: &str, params: &str) -> Result<Value, RpcError> {
        let result = serve(libp2p, method, Params(Some(params))).expect("registered");
        result.map(|json| serde_json::from_str(&json).unwrap())
    }

    /// Two live nodes: the dump lists the peer as base-consensus fills it, connect and
    /// disconnect wait for the peer's state, a blocked disconnected peer cannot connect, and
    /// subnets come back as ipnet prints them.
    #[test]
    fn answers_from_the_libp2p_transport() {
        let (a, b) = (node(5), node(6));
        let b_id = b.local_peer().to_string();
        let b_addr = format!("/ip4/127.0.0.1/tcp/{}/p2p/{b_id}", b.local_addr().port());
        assert_eq!(call(&a, "opp2p_connectPeer", &format!(r#"["{b_addr}"]"#)).unwrap(), Value::Null);
        // Identify arrives after the connection.
        let mut dump = Value::Null;
        for _ in 0..50 {
            dump = call(&a, "opp2p_peers", "[true]").unwrap();
            if dump["peers"][&b_id]["userAgent"] == "tiger" {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        let peer = &dump["peers"][&b_id];
        assert_eq!(dump["totalConnected"], 1);
        assert_eq!(peer["addresses"], serde_json::json!([b_addr]));
        assert_eq!((&peer["connectedness"], &peer["direction"], &peer["chainID"]), (&1.into(), &0.into(), &0.into()));
        assert!(peer.get("ENR").is_none() && peer["protocols"].is_array());
        assert_eq!(call(&a, "opp2p_self", "[]").unwrap()["peerID"], a.local_peer().to_string());

        assert_eq!(call(&a, "opp2p_blockPeer", &format!(r#"["{b_id}"]"#)).unwrap(), Value::Null);
        assert_eq!(call(&a, "opp2p_disconnectPeer", &format!(r#"["{b_id}"]"#)).unwrap(), Value::Null);
        let dump = call(&a, "opp2p_peers", "[false]").unwrap();
        assert_eq!((&dump["totalConnected"], &dump["peers"][&b_id]["connectedness"]), (&0.into(), &3.into()));
        assert_eq!(dump["bannedPeers"], serde_json::json!([b_id]));
        assert_eq!(call(&a, "opp2p_peerStats", "[]").unwrap()["banned"], 1);
        let refused = call(&a, "opp2p_connectPeer", &format!(r#"["{b_addr}"]"#)).unwrap_err();
        assert_eq!((refused.code, &*refused.message), (INVALID_PARAMS, "Peer not connected"));

        assert_eq!(call(&a, "opp2p_blockSubnet", r#"["010.1.2.3/08"]"#).unwrap(), Value::Null);
        assert_eq!(call(&a, "opp2p_listBlockedSubnets", "[]").unwrap(), serde_json::json!(["10.1.2.3/8"]));
        a.shutdown();
        b.shutdown();
    }
}
