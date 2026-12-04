//! Network Builder Module.

use std::{num::NonZeroUsize, time::Duration};

use alloy_primitives::Address;
use base_common_genesis::RollupConfig;
use base_consensus_disc::{Discv5Builder, LocalNode};
use base_consensus_gossip::{ConnectionLimitsConfig, GaterConfig, GossipDriverBuilder};
use base_consensus_peers::{BootNodes, BootStoreFile, PeerMonitoring, PeerScoreLevel};
use base_consensus_sources::BlockSigner;
use discv5::Config as Discv5Config;
use libp2p::{Multiaddr, identity::Keypair, multiaddr::Protocol};

use crate::{
    NetworkBuilderError,
    actors::network::{NetworkConfig, NetworkDriver},
};

/// Constructs a [`NetworkDriver`] for the Base Consensus Layer.
#[derive(Debug)]
pub struct NetworkBuilder {
    /// The discovery driver.
    pub(super) discovery: Discv5Builder,
    /// The gossip driver.
    pub(super) gossip: GossipDriverBuilder,
    /// A signer for payloads.
    pub(super) signer: Option<BlockSigner>,
    /// Whether to update the ENR socket after the libp2p Swarm is started.
    /// This is set to true by default.
    /// This may be set to false if the node is configured to use a static advertised address (when
    /// used with a nat for example).
    pub(super) enr_update: bool,
    /// Whether to run discv5 peer discovery.
    pub(super) discovery_enabled: bool,
    /// Bootnodes added to the discovery table, or dialed directly when discovery is disabled.
    pub(super) bootnodes: BootNodes,
    /// The interval between discovery lookups, or between redials of the bootnodes when discovery
    /// is disabled.
    pub(super) discovery_interval: Duration,
}

impl From<NetworkConfig> for NetworkBuilder {
    fn from(config: NetworkConfig) -> Self {
        let mut builder = Self::new(
            config.rollup_config,
            config.unsafe_block_signer,
            config.gossip_address,
            config.keypair,
            config.discovery_address,
            config.discovery_config,
            config.gossip_signer,
        )
        .with_enr_update(config.enr_update)
        .with_discovery_enabled(config.discovery_enabled)
        .with_discovery_randomize(config.discovery_randomize)
        .with_bootstore(config.bootstore)
        .with_bootnodes(config.bootnodes)
        .with_discovery_interval(config.discovery_interval)
        .with_gossip_config(config.gossip_config)
        .with_peer_scoring(config.scoring)
        .with_peer_monitoring(config.monitor_peers)
        .with_topic_scoring(config.topic_scoring)
        .with_gater_config(config.gater_config)
        .with_connection_limits_config(config.connection_limits_config)
        .with_max_identify_peerstore_peers(config.max_identify_peerstore_peers);
        builder.gossip = builder.gossip.with_reuse_listener_port(config.reuse_listener_port);
        builder
    }
}

impl NetworkBuilder {
    /// Creates a new [`NetworkBuilder`].
    pub fn new(
        rollup_config: RollupConfig,
        unsafe_block_signer: Address,
        gossip_addr: Multiaddr,
        keypair: Keypair,
        discovery_address: LocalNode,
        discovery_config: discv5::Config,
        signer: Option<BlockSigner>,
    ) -> Self {
        Self {
            discovery: Discv5Builder::new(
                discovery_address,
                rollup_config.l2_chain_id.id(),
                discovery_config,
            ),
            gossip: GossipDriverBuilder::new(
                rollup_config,
                unsafe_block_signer,
                gossip_addr,
                keypair,
            ),
            signer,
            enr_update: true,
            discovery_enabled: true,
            bootnodes: BootNodes::default(),
            discovery_interval: NetworkConfig::DEFAULT_DISCOVERY_INTERVAL,
        }
    }

    /// Sets the ENR update flag for the [`NetworkBuilder`].
    pub fn with_enr_update(self, enr_update: bool) -> Self {
        Self { enr_update, ..self }
    }

    /// Enables or disables discv5 peer discovery.
    pub fn with_discovery_enabled(self, discovery_enabled: bool) -> Self {
        Self { discovery_enabled, ..self }
    }

    /// Sets the configuration for the connection gater.
    pub fn with_gater_config(self, config: GaterConfig) -> Self {
        Self { gossip: self.gossip.with_gater_config(config), ..self }
    }

    /// Sets the connection limits enforced by the libp2p swarm.
    pub fn with_connection_limits_config(self, config: ConnectionLimitsConfig) -> Self {
        Self { gossip: self.gossip.with_connection_limits_config(config), ..self }
    }

    /// Sets the maximum number of peers to retain identify metadata for.
    pub fn with_max_identify_peerstore_peers(self, max_peers: NonZeroUsize) -> Self {
        Self { gossip: self.gossip.with_max_identify_peerstore_peers(max_peers), ..self }
    }

    /// Sets the bootstore path for the [`Discv5Builder`].
    pub fn with_bootstore(self, bootstore: Option<BootStoreFile>) -> Self {
        Self { discovery: self.discovery.with_bootstore_file(bootstore), ..self }
    }

    /// Sets the interval at which to randomize discovery peers.
    pub fn with_discovery_randomize(self, randomize: Option<Duration>) -> Self {
        Self { discovery: self.discovery.with_discovery_randomize(randomize), ..self }
    }

    /// Sets the bootnodes. With discovery enabled they seed the discovery table; without it they
    /// are the only peers the node dials.
    pub fn with_bootnodes(self, bootnodes: BootNodes) -> Self {
        Self { bootnodes, ..self }
    }

    /// Sets the peer scoring based on the given [`PeerScoreLevel`].
    pub fn with_peer_scoring(self, level: PeerScoreLevel) -> Self {
        Self { gossip: self.gossip.with_peer_scoring(level), ..self }
    }

    /// Sets topic scoring for the [`GossipDriverBuilder`].
    pub fn with_topic_scoring(self, topic_scoring: bool) -> Self {
        Self { gossip: self.gossip.with_topic_scoring(topic_scoring), ..self }
    }

    /// Sets the peer monitoring for the [`GossipDriverBuilder`].
    pub fn with_peer_monitoring(self, peer_monitoring: Option<PeerMonitoring>) -> Self {
        Self { gossip: self.gossip.with_peer_monitoring(peer_monitoring), ..self }
    }

    /// Sets the discovery interval. Without discovery, the bootnodes are redialed at this interval.
    pub fn with_discovery_interval(self, discovery_interval: Duration) -> Self {
        Self { discovery_interval, ..self }
    }

    /// Sets the address for the [`Discv5Builder`].
    pub fn with_discovery_address(self, address: LocalNode) -> Self {
        Self { discovery: self.discovery.with_local_node(address), ..self }
    }

    /// Sets the gossipsub config for the [`GossipDriverBuilder`].
    pub fn with_gossip_config(self, config: libp2p::gossipsub::Config) -> Self {
        Self { gossip: self.gossip.with_config(config), ..self }
    }

    /// Sets the [`Discv5Config`] for the [`Discv5Builder`].
    pub fn with_discovery_config(self, config: Discv5Config) -> Self {
        Self { discovery: self.discovery.with_discovery_config(config), ..self }
    }

    /// Sets the gossip address for the [`GossipDriverBuilder`].
    pub fn with_gossip_address(self, addr: Multiaddr) -> Self {
        Self { gossip: self.gossip.with_address(addr), ..self }
    }

    /// Builds the [`NetworkDriver`].
    pub fn build(self) -> Result<NetworkDriver, NetworkBuilderError> {
        let (gossip, unsafe_block_signer_sender) = self.gossip.build()?;
        // Building discv5 binds its UDP socket, so skip it entirely when discovery is disabled.
        let (discovery, static_peers) = if self.discovery_enabled {
            let discovery = self
                .discovery
                .with_bootnodes(self.bootnodes)
                .with_interval(self.discovery_interval);
            (Some(discovery.build()?), Vec::new())
        } else {
            (None, Self::bootnode_dial_addrs(&self.bootnodes))
        };

        Ok(NetworkDriver {
            gossip,
            discovery,
            static_peers,
            static_peer_dial_interval: self.discovery_interval,
            unsafe_block_signer_sender,
            signer: self.signer,
            enr_update: self.enr_update,
        })
    }

    /// Returns the libp2p dial addresses of the given bootnodes, skipping any without a non-zero
    /// TCP port.
    ///
    /// Enode bootnodes carry their discovery UDP port, which the TCP transport rejects, so it is
    /// stripped.
    pub fn bootnode_dial_addrs(bootnodes: &BootNodes) -> Vec<Multiaddr> {
        bootnodes
            .iter()
            .filter_map(|bootnode| {
                let addr = bootnode
                    .to_multiaddr()
                    .map(|addr| {
                        addr.into_iter().filter(|p| !matches!(p, Protocol::Udp(_))).collect()
                    })
                    .filter(|addr: &Multiaddr| {
                        addr.iter().any(|p| matches!(p, Protocol::Tcp(port) if port != 0))
                    });
                if addr.is_none() {
                    warn!(target: "network", bootnode = %bootnode, "Bootnode has no TCP address, not dialing it");
                }
                addr
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use alloy_chains::Chain;
    use base_consensus_peers::BootNode;
    use discv5::{ConfigBuilder, ListenConfig, enr::CombinedKey};
    use libp2p::gossipsub::IdentTopic;

    use super::*;

    #[derive(Debug)]
    struct NetworkBuilderParams {
        rollup_config: RollupConfig,
        signer: Address,
    }

    impl Default for NetworkBuilderParams {
        fn default() -> Self {
            Self { rollup_config: RollupConfig::default(), signer: Address::random() }
        }
    }

    fn network_builder(params: NetworkBuilderParams) -> NetworkBuilder {
        let keypair = Keypair::generate_secp256k1();
        let signer = params.signer;
        let gossip = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 9099);
        let mut gossip_addr = Multiaddr::from(gossip.ip());
        gossip_addr.push(libp2p::multiaddr::Protocol::Tcp(gossip.port()));

        let CombinedKey::Secp256k1(secret_key) = CombinedKey::generate_secp256k1() else {
            unreachable!()
        };

        let discovery_address =
            LocalNode::new(secret_key, IpAddr::V4(Ipv4Addr::UNSPECIFIED), 9098, 9098);

        let discovery_config =
            ConfigBuilder::new(ListenConfig::from_ip(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 9098))
                .build();

        NetworkBuilder::new(
            params.rollup_config,
            signer,
            gossip_addr,
            keypair,
            discovery_address,
            discovery_config,
            None,
        )
    }

    #[test]
    fn test_build_simple_succeeds() {
        let signer = Address::random();
        let CombinedKey::Secp256k1(secret_key) = CombinedKey::generate_secp256k1() else {
            unreachable!()
        };
        let disc_listen = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 9097);
        let disc_enr = LocalNode::new(secret_key, IpAddr::V4(Ipv4Addr::UNSPECIFIED), 9098, 9098);
        let gossip = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 9099);
        let mut gossip_addr = Multiaddr::from(gossip.ip());
        gossip_addr.push(libp2p::multiaddr::Protocol::Tcp(gossip.port()));

        let driver = network_builder(NetworkBuilderParams {
            rollup_config: RollupConfig {
                l2_chain_id: Chain::base_mainnet(),
                ..Default::default()
            },
            signer,
        })
        .with_gossip_address(gossip_addr.clone())
        .with_discovery_address(disc_enr)
        .with_discovery_config(ConfigBuilder::new(disc_listen.into()).build())
        .build()
        .unwrap();

        // Driver Assertions
        let id = 8453;
        let discovery = driver.discovery.as_ref().expect("discovery is enabled by default");
        assert_eq!(driver.gossip.addr, gossip_addr);
        assert_eq!(discovery.chain_id, id);
        assert_eq!(discovery.disc.local_enr().tcp4().unwrap(), 9098);

        // Block Handler Assertions
        assert_eq!(driver.gossip.handler.rollup_config.l2_chain_id, id);
        let v1 = IdentTopic::new(format!("/optimism/{id}/0/blocks"));
        assert_eq!(driver.gossip.handler.blocks_v1_topic.hash(), v1.hash());
        let v2 = IdentTopic::new(format!("/optimism/{id}/1/blocks"));
        assert_eq!(driver.gossip.handler.blocks_v2_topic.hash(), v2.hash());
        let v3 = IdentTopic::new(format!("/optimism/{id}/2/blocks"));
        assert_eq!(driver.gossip.handler.blocks_v3_topic.hash(), v3.hash());
        let v4 = IdentTopic::new(format!("/optimism/{id}/3/blocks"));
        assert_eq!(driver.gossip.handler.blocks_v4_topic.hash(), v4.hash());
    }

    #[test]
    fn test_build_network_custom_configs() {
        let gossip = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 9099);
        let mut gossip_addr = Multiaddr::from(gossip.ip());
        gossip_addr.push(libp2p::multiaddr::Protocol::Tcp(gossip.port()));

        let CombinedKey::Secp256k1(secret_key) = CombinedKey::generate_secp256k1() else {
            unreachable!()
        };

        let disc = LocalNode::new(secret_key, IpAddr::V4(Ipv4Addr::UNSPECIFIED), 9097, 9097);
        let discovery_config =
            ConfigBuilder::new(ListenConfig::from_ip(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 9098))
                .build();
        let driver = network_builder(Default::default())
            .with_gossip_address(gossip_addr)
            .with_discovery_address(disc)
            .with_discovery_config(discovery_config)
            .build()
            .unwrap();

        assert_eq!(driver.discovery.unwrap().disc.local_enr().tcp4().unwrap(), 9097);
    }

    #[test]
    fn test_build_without_discovery_dials_bootnodes_over_tcp() {
        let enode = "enode://2bd2e657bb3c8efffb8ff6db9071d9eb7be70d7c6d7d980ff80fc93b2629675c5f750bc0a5ef27cd788c2e491b8795a7e9a4a6e72178c14acc6753c0e5d77ae4@34.65.205.244:30305?discport=30306";
        let bootnode = BootNode::parse_bootnode(enode).unwrap();
        let Some(Protocol::P2p(peer_id)) = bootnode.to_multiaddr().unwrap().iter().last() else {
            unreachable!()
        };
        let expected: Multiaddr =
            format!("/ip4/34.65.205.244/tcp/30305/p2p/{peer_id}").parse().unwrap();
        let no_tcp = "enode://6f8a80d14311c39f35f516fa664deaaaa13e85b2f7493f37f6144d86991ec012937307647bd3b9a82abe2974e1407241d54947bbb39763a4cac9f77166ad92a0@10.3.58.6:0?discport=30301";
        let no_tcp = BootNode::parse_bootnode(no_tcp).unwrap();

        let driver = network_builder(Default::default())
            .with_bootnodes(vec![bootnode, no_tcp].into())
            .with_discovery_enabled(false)
            .build()
            .unwrap();

        assert!(driver.discovery.is_none());
        assert_eq!(driver.static_peers, vec![expected]);
    }
}
