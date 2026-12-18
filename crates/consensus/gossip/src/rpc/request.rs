//! Contains the p2p RPC request type.

use std::{net::IpAddr, num::TryFromIntError, sync::Arc};

use alloy_primitives::map::{HashMap, HashSet};
use base_consensus_disc::Discv5Handler;
use base_consensus_peers::BaseEnr;
use discv5::enr::{NodeId, k256::ecdsa};
use ipnet::IpNet;
use libp2p::{Multiaddr, PeerId, gossipsub::TopicHash, multiaddr::Protocol};
use tokio::sync::oneshot::Sender;

use super::{
    PeerDump, PeerStats,
    types::{Connectedness, Direction, PeerInfo, PeerScores},
};
use crate::{ConnectionGate, GossipDriver, GossipScores, Metrics};

/// A p2p RPC Request.
#[derive(Debug)]
pub enum P2pRpcRequest {
    /// Returns [`PeerInfo`] for the p2p network.
    PeerInfo(Sender<PeerInfo>),
    /// Dumps the node's discovery table from the [`base_consensus_disc::Discv5Driver`].
    DiscoveryTable(Sender<Vec<String>>),
    /// Returns the current peer count for both the
    /// - Discovery Service ([`base_consensus_disc::Discv5Driver`])
    /// - Gossip Service ([`crate::GossipDriver`])
    PeerCount(Sender<(Option<usize>, usize)>),
    /// Returns a [`PeerDump`] containing detailed information about connected peers.
    /// If `connected` is true, only returns connected peers.
    Peers {
        /// The output channel to send the [`PeerDump`] to.
        out: Sender<PeerDump>,
        /// Whether to only return connected peers.
        connected: bool,
    },
    /// Request to block a peer by its [`PeerId`].
    BlockPeer {
        /// The [`PeerId`] of the peer to block.
        id: PeerId,
    },
    /// Request to unblock a peer by its [`PeerId`].
    UnblockPeer {
        /// The [`PeerId`] of the peer to unblock.
        id: PeerId,
    },
    /// Request to list all blocked peers.
    ListBlockedPeers(Sender<Vec<PeerId>>),
    /// Request to block a given IP Address.
    BlockAddr {
        /// The IP address to block.
        address: IpAddr,
    },
    /// Request to unblock a given IP Address.
    UnblockAddr {
        /// The IP address to unblock.
        address: IpAddr,
    },
    /// Request to list all blocked IP Addresses.
    ListBlockedAddrs(Sender<Vec<IpAddr>>),
    /// Request to block a given Subnet.
    BlockSubnet {
        /// The Subnet to block.
        address: IpNet,
    },
    /// Request to unblock a given Subnet.
    UnblockSubnet {
        /// The Subnet to unblock.
        address: IpNet,
    },

    /// Request to connect to a given peer.
    ConnectPeer {
        /// The [`Multiaddr`] of the peer to connect to.
        address: Multiaddr,
    },
    /// Request to disconnect the specified peer.
    DisconnectPeer {
        /// The peer id to disconnect.
        peer_id: PeerId,
    },
    /// Protects a given peer from disconnection and exempts it from the libp2p connection limits.
    ProtectPeer {
        /// The id of the peer.
        peer_id: PeerId,
    },
    /// Unprotects a given peer.
    UnprotectPeer {
        /// The id of the peer.
        peer_id: PeerId,
    },
    /// Request to list all blocked Subnets.
    ListBlockedSubnets(Sender<Vec<IpNet>>),
    /// Returns the current peer stats for both the
    /// - Discovery Service ([`base_consensus_disc::Discv5Driver`])
    /// - Gossip Service ([`crate::GossipDriver`])
    ///
    /// This information can be used to briefly monitor the current state of the p2p network for a
    /// given peer.
    PeerStats(Sender<PeerStats>),
}

impl P2pRpcRequest {
    /// Handles the peer count request.
    pub fn handle<G: ConnectionGate>(
        self,
        gossip: &mut GossipDriver<G>,
        disc: Option<&Discv5Handler>,
    ) {
        match self {
            Self::PeerCount(s) => Self::handle_peer_count(s, gossip, disc),
            Self::DiscoveryTable(s) => Self::handle_discovery_table(s, disc),
            Self::PeerInfo(s) => Self::handle_peer_info(s, gossip, disc),
            Self::Peers { out, connected } => Self::handle_peers(out, connected, gossip, disc),
            Self::DisconnectPeer { peer_id } => Self::disconnect_peer(peer_id, gossip),
            Self::PeerStats(s) => Self::handle_peer_stats(s, gossip, disc),
            Self::ConnectPeer { address } => gossip.dial_multiaddr(address),
            Self::BlockPeer { id } => Self::block_peer(id, gossip),
            Self::UnblockPeer { id } => Self::unblock_peer(id, gossip),
            Self::ListBlockedPeers(s) => Self::list_blocked_peers(s, gossip),
            Self::BlockAddr { address } => gossip.connection_gate.block_addr(address),
            Self::UnblockAddr { address } => gossip.connection_gate.unblock_addr(address),
            Self::ListBlockedAddrs(s) => Self::list_blocked_addrs(s, gossip),
            Self::ProtectPeer { peer_id } => gossip.protect_peer(peer_id),
            Self::UnprotectPeer { peer_id } => gossip.unprotect_peer(peer_id),
            Self::BlockSubnet { address } => gossip.connection_gate.block_subnet(address),
            Self::UnblockSubnet { address } => gossip.connection_gate.unblock_subnet(address),
            Self::ListBlockedSubnets(s) => Self::list_blocked_subnets(s, gossip),
        }
    }

    fn list_blocked_addrs<G: ConnectionGate>(s: Sender<Vec<IpAddr>>, gossip: &GossipDriver<G>) {
        let blocked_addrs = gossip.connection_gate.list_blocked_addrs();
        if let Err(e) = s.send(blocked_addrs) {
            warn!(target: "p2p::rpc", error = ?e, "Failed to send blocked addresses through response channel");
        }
    }

    fn block_peer<G: ConnectionGate>(id: PeerId, gossip: &mut GossipDriver<G>) {
        gossip.connection_gate.block_peer(&id);
        gossip.swarm.behaviour_mut().gossipsub.blacklist_peer(&id);
    }

    fn unblock_peer<G: ConnectionGate>(id: PeerId, gossip: &mut GossipDriver<G>) {
        gossip.connection_gate.unblock_peer(&id);
        gossip.swarm.behaviour_mut().gossipsub.remove_blacklisted_peer(&id);
    }

    fn list_blocked_peers<G: ConnectionGate>(s: Sender<Vec<PeerId>>, gossip: &GossipDriver<G>) {
        let blocked_peers = gossip.connection_gate.list_blocked_peers();
        if let Err(e) = s.send(blocked_peers) {
            warn!(target: "p2p::rpc", error = ?e, "Failed to send blocked peers through response channel");
        }
    }

    fn disconnect_peer<G: ConnectionGate>(peer_id: PeerId, gossip: &mut GossipDriver<G>) {
        if let Err(e) = gossip.swarm.disconnect_peer_id(peer_id) {
            warn!(target: "p2p::rpc", peer_id = %peer_id, error = ?e, "Failed to disconnect peer");
        } else {
            info!(target: "p2p::rpc", peer_id = %peer_id, "Disconnected peer");
            // Record the duration of the peer connection.
            if let Some(start_time) = gossip.peer_connection_start.remove(&peer_id) {
                let peer_duration = start_time.elapsed();
                Metrics::gossip_peer_connection_duration_seconds()
                    .record(peer_duration.as_secs_f64());
            }
        }
    }

    fn list_blocked_subnets<G: ConnectionGate>(s: Sender<Vec<IpNet>>, gossip: &GossipDriver<G>) {
        let blocked_subnets = gossip.connection_gate.list_blocked_subnets();
        if let Err(e) = s.send(blocked_subnets) {
            warn!(target: "p2p::rpc", error = ?e, "Failed to send blocked subnets through response channel");
        }
    }

    fn handle_discovery_table(sender: Sender<Vec<String>>, disc: Option<&Discv5Handler>) {
        let Some(disc) = disc else {
            if let Err(e) = sender.send(Vec::new()) {
                warn!(target: "p2p_rpc", error = ?e, "Failed to send discovery table through response channel");
            }
            return;
        };
        let enrs = disc.table_enrs();
        tokio::spawn(async move {
            let dt = match enrs.await {
                Ok(dt) => dt.into_iter().map(|e| e.to_string()).collect(),

                Err(e) => {
                    warn!(target: "p2p_rpc", error = ?e, "Failed to receive discovery table");
                    return;
                }
            };

            if let Err(e) = sender.send(dt) {
                warn!(target: "p2p_rpc", error = ?e, "Failed to send discovery table through response channel");
            }
        });
    }

    fn handle_peers<G: ConnectionGate>(
        sender: Sender<PeerDump>,
        connected: bool,
        gossip: &GossipDriver<G>,
        disc: Option<&Discv5Handler>,
    ) {
        let Ok(total_connected) = gossip.swarm.network_info().num_peers().try_into() else {
            error!(target: "p2p::rpc", "Failed to get total connected peers. The number of connected peers is too large and overflows u32.");
            return;
        };

        let peer_ids: Vec<PeerId> = if connected {
            gossip.swarm.connected_peers().copied().collect()
        } else {
            gossip.peerstore.iter().map(|(peer_id, _)| *peer_id).collect()
        };

        // Get the set of actually connected peers from the swarm for accurate connectedness
        // reporting.
        let actually_connected: HashSet<PeerId> = gossip.swarm.connected_peers().copied().collect();

        // Get connection gate information.
        let banned_subnets = gossip.connection_gate.list_blocked_subnets();
        let banned_ips = gossip.connection_gate.list_blocked_addrs();
        let banned_peers = gossip.connection_gate.list_blocked_peers();
        let protected_peers = gossip.connection_gate.list_protected_peers();

        // For each peer id, determine connectedness based on actual swarm connection state.
        // This fixes the issue where the connection gate's internal state could be stale,
        // especially for inbound connections or after connections close.
        let connectedness = peer_ids
            .iter()
            .copied()
            .map(|id| {
                if actually_connected.contains(&id) {
                    (id, Connectedness::Connected)
                } else if banned_peers.contains(&id) {
                    (id, Connectedness::CannotConnect)
                } else {
                    (id, Connectedness::NotConnected)
                }
            })
            .collect::<HashMap<PeerId, Connectedness>>();

        // Clone the ping map
        let pings = Arc::clone(&gossip.ping);

        #[derive(Default)]
        struct PeerMetadata {
            protocols: Option<Vec<String>>,
            addresses: Vec<String>,
            user_agent: String,
            protocol_version: String,
            score: f64,
        }

        // Build a map of peer ids to their supported protocols and addresses.
        let mut peer_metadata: HashMap<PeerId, PeerMetadata> = gossip
            .peerstore
            .iter()
            .map(|(id, info)| {
                let protocols = if info.protocols.is_empty() {
                    None
                } else {
                    Some(
                        info.protocols
                            .iter()
                            .map(|protocol| protocol.to_string())
                            .collect::<Vec<String>>(),
                    )
                };
                let addresses = info
                    .listen_addrs
                    .iter()
                    .map(|addr| {
                        let mut addr = addr.clone();
                        addr.push(Protocol::P2p(*id));
                        addr.to_string()
                    })
                    .collect::<Vec<String>>();

                let score = gossip.swarm.behaviour().gossipsub.peer_score(id).unwrap_or_default();

                (
                    *id,
                    PeerMetadata {
                        protocols,
                        addresses,
                        user_agent: info.agent_version.clone(),
                        protocol_version: info.protocol_version.clone(),
                        score,
                    },
                )
            })
            .collect();

        // We consider that base-nodes are gossiping blocks if their peers are subscribed to any of
        // the blocks topics.
        // This is the same heuristic as the one used in the reference node (`<https://github.com/ethereum-optimism/optimism/blob/6a8b2349c29c2a14f948fcb8aefb90526130acec/op-node/p2p/rpc_server.go#L179-L183>`).
        let peer_gossip_info = gossip
            .swarm
            .behaviour()
            .gossipsub
            .all_peers()
            .filter_map(|(peer_id, topics)| {
                let supported_topics = HashSet::from([
                    gossip.handler.blocks_v1_topic.hash(),
                    gossip.handler.blocks_v2_topic.hash(),
                    gossip.handler.blocks_v3_topic.hash(),
                    gossip.handler.blocks_v4_topic.hash(),
                ]);

                if topics.iter().any(|topic| supported_topics.contains(topic)) {
                    Some(*peer_id)
                } else {
                    None
                }
            })
            .collect::<HashSet<_>>();

        let disc_table_infos = disc.map(Discv5Handler::table_infos);

        tokio::spawn(async move {
            let table_infos = match disc_table_infos {
                Some(rx) => match rx.await {
                    Ok(infos) => infos,
                    Err(_) => {
                        error!(target: "p2p::rpc", "Failed to get table infos. The connection to the gossip driver is closed.");
                        return;
                    }
                },
                None => Vec::new(),
            };

            let pings = { pings.lock().await.clone() };

            let node_to_peer_id: HashMap<NodeId, PeerId> = peer_ids
                .into_iter()
                .filter_map(|id| {
                    let Some(node_id) = Self::peer_id_to_node_id(&id) else {
                        error!(
                            target: "p2p::rpc",
                            peer_id = %id,
                            "Failed to derive node id from peer id. This is a bug as all peer ids should come from secp256k1 public keys."
                        );
                        return None;
                    };
                    Some((node_id, id))
                })
                .collect();

            // Filter out peers that are not in the gossip network.
            let node_to_table_infos = table_infos
                .into_iter()
                .filter(|(id, _, _)| node_to_peer_id.contains_key(id))
                .map(|(id, enr, status)| (id, (enr, status)))
                .collect::<HashMap<_, _>>();

            // Build the peer info map.
            let infos: HashMap<String, PeerInfo> = node_to_peer_id
                .iter()
                .map(|(id, peer_id)| {
                    let (maybe_enr, maybe_status) = node_to_table_infos.get(id).cloned().unzip();

                    let base_enr = maybe_enr.clone().and_then(|enr| BaseEnr::try_from(&enr).ok());

                    let direction = maybe_status
                        .map(|status| {
                            if status.is_incoming() {
                                Direction::Inbound
                            } else {
                                Direction::Outbound
                            }
                        })
                        .unwrap_or_default();

                    let PeerMetadata { protocols, addresses, user_agent, protocol_version, score } =
                        peer_metadata.remove(peer_id).unwrap_or_default();

                    let peer_connectedness =
                        connectedness.get(peer_id).copied().unwrap_or(Connectedness::NotConnected);

                    let latency = pings.get(peer_id).map(|d| d.as_secs()).unwrap_or(0);

                    let node_id = format!("{:?}", &id);
                    (
                        peer_id.to_string(),
                        PeerInfo {
                            peer_id: peer_id.to_string(),
                            node_id,
                            user_agent,
                            protocol_version,
                            enr: maybe_enr.map(|enr| enr.to_string()),
                            addresses,
                            protocols,
                            connectedness: peer_connectedness,
                            direction,
                            // Note: we use the chain id from the ENR if it exists, otherwise we
                            // use 0 to be consistent with the reference node's behavior (`<https://github.com/ethereum-optimism/optimism/blob/6a8b2349c29c2a14f948fcb8aefb90526130acec/op-service/apis/p2p.go#L55>`).
                            chain_id: base_enr.map(|enr| enr.chain_id).unwrap_or(0),
                            gossip_blocks: peer_gossip_info.contains(peer_id),
                            protected: protected_peers.contains(peer_id),
                            latency,
                            peer_scores: PeerScores {
                                gossip: GossipScores {
                                    total: score,
                                    // Note(@theochap): we don't compute the topic scores
                                    // because we don't
                                    // `rust-libp2p` doesn't expose that information to the
                                    // user-facing API.
                                    // See `<https://github.com/libp2p/rust-libp2p/issues/6058>`
                                    blocks: Default::default(),
                                    // Note(@theochap): We can't compute the ip colocation
                                    // factor because
                                    // `rust-libp2p` doesn't expose that information to the
                                    // user-facing API
                                    // See `<https://github.com/libp2p/rust-libp2p/issues/6058>`
                                    ip_colocation_factor: Default::default(),
                                    // Note(@theochap): We can't compute the behavioral penalty
                                    // because
                                    // `rust-libp2p` doesn't expose that information to the
                                    // user-facing API
                                    // See `<https://github.com/libp2p/rust-libp2p/issues/6058>`
                                    behavioral_penalty: Default::default(),
                                },
                                // Retained for RPC compatibility. Base does not support
                                // the legacy request/response sync protocol.
                                req_resp: Default::default(),
                            },
                        },
                    )
                })
                .collect();

            if let Err(e) = sender.send(PeerDump {
                total_connected,
                peers: infos,
                banned_peers: banned_peers.into_iter().map(|p| p.to_string()).collect(),
                banned_ips,
                banned_subnets,
            }) {
                warn!(target: "p2p::rpc", error = ?e, "Failed to send peer dump through response channel");
            }
        });
    }

    /// Handles a peer info request by spawning a task.
    fn handle_peer_info<G: ConnectionGate>(
        sender: Sender<PeerInfo>,
        gossip: &GossipDriver<G>,
        disc: Option<&Discv5Handler>,
    ) {
        let peer_id = *gossip.local_peer_id();
        let chain_id = gossip.handler.rollup_config.l2_chain_id.id();
        let local_enr = disc.map(Discv5Handler::local_enr);
        let mut addresses = gossip
            .swarm
            .listeners()
            .map(|a| {
                let mut addr = a.clone();
                addr.push(Protocol::P2p(peer_id));
                addr.to_string()
            })
            .collect::<Vec<String>>();

        addresses.append(
            &mut gossip.swarm.external_addresses().map(|a| a.to_string()).collect::<Vec<String>>(),
        );

        tokio::spawn(async move {
            let (node_id, enr) = match local_enr {
                Some(rx) => match rx.await {
                    Ok(enr) => (format!("{:?}", enr.node_id()), Some(enr.to_string())),
                    Err(e) => {
                        warn!(target: "p2p::rpc", error = ?e, "Failed to receive local ENR");
                        return;
                    }
                },
                None => (
                    Self::peer_id_to_node_id(&peer_id)
                        .map(|id| format!("{id:?}"))
                        .unwrap_or_default(),
                    None,
                ),
            };

            // We need to add the local multiaddr to the list of known addresses.
            let peer_info = PeerInfo {
                peer_id: peer_id.to_string(),
                node_id,
                user_agent: "base".to_string(),
                protocol_version: String::new(),
                enr,
                addresses,
                protocols: Some(vec![
                    "/ipfs/id/push/1.0.0".to_string(),
                    "/meshsub/1.1.0".to_string(),
                    "/ipfs/ping/1.0.0".to_string(),
                    "/meshsub/1.2.0".to_string(),
                    "/ipfs/id/1.0.0".to_string(),
                    "/meshsub/1.0.0".to_string(),
                ]),
                connectedness: Connectedness::Connected,
                direction: Direction::Inbound,
                protected: false,
                chain_id,
                latency: 0,
                gossip_blocks: true,
                peer_scores: PeerScores::default(),
            };
            if let Err(e) = sender.send(peer_info) {
                warn!(target: "p2p_rpc", error = ?e, "Failed to send peer info through response channel");
            }
        });
    }

    fn handle_peer_stats<G: ConnectionGate>(
        sender: Sender<PeerStats>,
        gossip: &GossipDriver<G>,
        disc: Option<&Discv5Handler>,
    ) {
        let peers_known = gossip.peerstore.len();
        let gossip_network_info = gossip.swarm.network_info();
        let table_info = disc.map(Discv5Handler::table_size);

        let banned_peers = gossip.connection_gate.list_blocked_peers().len();
        let max_peer_count = gossip.connection_limits_config.max_established;

        let topics = gossip.swarm.behaviour().gossipsub.topics().collect::<HashSet<_>>();

        let topics = topics
            .into_iter()
            .map(|hash| {
                (
                    hash.clone(),
                    gossip
                        .swarm
                        .behaviour()
                        .gossipsub
                        .all_peers()
                        .filter(|(_, topics)| topics.contains(&hash))
                        .count(),
                )
            })
            .collect::<HashMap<_, _>>();

        let v1_topic_hash = gossip.handler.blocks_v1_topic.hash();
        let v2_topic_hash = gossip.handler.blocks_v2_topic.hash();
        let v3_topic_hash = gossip.handler.blocks_v3_topic.hash();
        let v4_topic_hash = gossip.handler.blocks_v4_topic.hash();

        tokio::spawn(async move {
            let table = match table_info {
                Some(rx) => match rx.await {
                    Ok(table) => table,
                    Err(_) => {
                        error!(target: "p2p::rpc", "failed to get discovery table size. The sender has been dropped. The discv5 service may not be running anymore.");
                        return;
                    }
                },
                None => 0,
            };

            let Ok(table) = table.try_into() else {
                error!(target: "p2p::rpc", "failed to get discovery table size. Integer overflow. Please ensure that the number of peers in the discovery table fits in a u32.");
                return;
            };

            let Ok(connected) = gossip_network_info.num_peers().try_into() else {
                error!(target: "p2p::rpc", "failed to get number of connected peers. Integer overflow. Please ensure that the number of connected peers fits in a u32.");
                return;
            };

            let Ok(known) = peers_known.try_into() else {
                error!(target: "p2p::rpc", "failed to get number of known peers. Integer overflow. Please ensure that the number of known peers fits in a u32.");
                return;
            };

            // Given a topic hash, this method:
            // - gets the number of peers in the mesh for that topic
            // - returns an error if the number of peers in the mesh overflows a u32
            // - returns 0 if there are no peers in the mesh for that topic
            let get_topic = |topic: &TopicHash| {
                Ok::<u32, TryFromIntError>(
                    topics
                        .get(topic)
                        .copied()
                        .map(|v| v.try_into())
                        .transpose()?
                        .unwrap_or_default(),
                )
            };

            let Ok(block_topics) = vec![
                get_topic(&v1_topic_hash),
                get_topic(&v2_topic_hash),
                get_topic(&v3_topic_hash),
                get_topic(&v4_topic_hash),
            ]
            .into_iter()
            .collect::<Result<Vec<_>, _>>() else {
                error!(target: "p2p::rpc", "failed to get blocks topic. Some topic count overflowed. Make sure that the number of peers for a given topic fits in a u32.");
                return;
            };

            let stats = PeerStats {
                connected,
                table,
                blocks_topic: block_topics[0],
                blocks_topic_v2: block_topics[1],
                blocks_topic_v3: block_topics[2],
                blocks_topic_v4: block_topics[3],
                banned: banned_peers as u32,
                known,
                max_peer_count: Some(max_peer_count),
            };

            if let Err(e) = sender.send(stats) {
                warn!(target: "p2p_rpc", error = ?e, "Failed to send peer stats through response channel");
            };
        });
    }

    /// Handles a peer count request by spawning a task.
    fn handle_peer_count<G: ConnectionGate>(
        sender: Sender<(Option<usize>, usize)>,
        gossip: &GossipDriver<G>,
        disc: Option<&Discv5Handler>,
    ) {
        let gossip_pc = gossip.connected_peers();
        let Some(disc) = disc else {
            if let Err(e) = sender.send((None, gossip_pc)) {
                warn!(target: "p2p_rpc", error = ?e, "Failed to send peer count through response channel");
            }
            return;
        };
        let pc_req = disc.peer_count();
        tokio::spawn(async move {
            let pc = match pc_req.await {
                Ok(pc) => Some(pc),
                Err(e) => {
                    warn!(target: "p2p_rpc", error = ?e, "Failed to receive peer count");
                    None
                }
            };
            if let Err(e) = sender.send((pc, gossip_pc)) {
                warn!(target: "p2p_rpc", error = ?e, "Failed to send peer count through response channel");
            }
        });
    }

    /// Derives a Discv5 [`NodeId`] from a secp256k1 [`PeerId`].
    fn peer_id_to_node_id(peer_id: &PeerId) -> Option<NodeId> {
        let bytes = peer_id.to_bytes();
        // Secp256k1 peer IDs use the identity multihash (code 0x00, 1-byte length prefix).
        if *bytes.first()? != 0x00 || usize::from(*bytes.get(1)?) != bytes.len().checked_sub(2)? {
            return None;
        }
        let pubkey = libp2p_identity::PublicKey::try_decode_protobuf(bytes.get(2..)?).ok()?;
        let secp = pubkey.try_into_secp256k1().ok()?;
        let key = ecdsa::VerifyingKey::from_sec1_bytes(secp.to_bytes().as_slice()).ok()?;
        Some(NodeId::from(key))
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use alloy_primitives::Address;
    use base_common_genesis::RollupConfig;
    use base_consensus_disc::{Discv5Driver, LocalNode};
    use base_consensus_peers::{BootNode, BootNodes};
    use discv5::{ConfigBuilder, Enr, enr::CombinedKey};
    use libp2p::{Multiaddr, identity::Keypair};
    use tokio::sync::oneshot;

    use super::*;

    fn offline_bootnode(chain_id: u64, port: u16) -> BootNode {
        let CombinedKey::Secp256k1(secret_key) = CombinedKey::generate_secp256k1() else {
            unreachable!()
        };
        let enr = LocalNode::new(secret_key, IpAddr::V4(Ipv4Addr::LOCALHOST), port, port)
            .build_enr(chain_id)
            .expect("valid offline ENR");
        BootNode::Enr(enr)
    }

    #[tokio::test]
    async fn peer_stats_table_matches_discovery_table_size_with_offline_entries() {
        let chain_id = 999_999;
        let CombinedKey::Secp256k1(secret_key) = CombinedKey::generate_secp256k1() else {
            unreachable!()
        };
        let listen = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        let disc = Discv5Driver::builder(
            LocalNode::new(secret_key, IpAddr::V4(Ipv4Addr::LOCALHOST), 0, 0),
            chain_id,
            ConfigBuilder::new(listen.into()).build(),
        )
        .with_bootnodes(BootNodes(vec![
            offline_bootnode(chain_id, 19_001),
            offline_bootnode(chain_id, 19_002),
        ]))
        .with_bootstore_file(None)
        .build()
        .expect("discovery driver should build");
        let (disc_handler, _enr_rx) = disc.start();

        let rollup_config = RollupConfig { l2_chain_id: chain_id.into(), ..Default::default() };
        let listen_addr: Multiaddr = "/ip4/127.0.0.1/tcp/0".parse().expect("valid multiaddr");
        let (mut gossip, _event_tx) = crate::GossipDriverBuilder::new(
            rollup_config,
            Address::ZERO,
            listen_addr,
            Keypair::generate_secp256k1(),
        )
        .build()
        .expect("gossip driver should build");

        let (table_tx, table_rx) = oneshot::channel();
        P2pRpcRequest::DiscoveryTable(table_tx).handle(&mut gossip, Some(&disc_handler));
        let discovery_table = table_rx.await.expect("discovery table response");
        assert_eq!(discovery_table.len(), 2);

        let (stats_tx, stats_rx) = oneshot::channel();
        P2pRpcRequest::PeerStats(stats_tx).handle(&mut gossip, Some(&disc_handler));
        let peer_stats = stats_rx.await.expect("peer stats response");
        assert_eq!(peer_stats.table as usize, discovery_table.len());

        let (count_tx, count_rx) = oneshot::channel();
        P2pRpcRequest::PeerCount(count_tx).handle(&mut gossip, Some(&disc_handler));
        let (connected_discovery, _connected_gossip) = count_rx.await.expect("peer count response");
        assert_eq!(connected_discovery, Some(0));
    }

    #[test]
    fn test_peer_id_to_node_id_matches_enr_node_id() {
        let keypair = Keypair::generate_secp256k1();
        let peer_id = keypair.public().to_peer_id();
        let secret = keypair.try_into_secp256k1().unwrap().secret().to_bytes();
        let signing_key = ecdsa::SigningKey::from_bytes(&secret.into()).unwrap();
        let enr = Enr::builder().build(&signing_key.into()).unwrap();

        assert_eq!(P2pRpcRequest::peer_id_to_node_id(&peer_id), Some(enr.node_id()));
    }

    #[test]
    fn test_peer_id_to_node_id_rejects_non_identity_peer_id() {
        assert_eq!(P2pRpcRequest::peer_id_to_node_id(&PeerId::random()), None);
    }
}
