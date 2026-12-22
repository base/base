//! Network Builder Module.

use std::{num::NonZeroUsize, time::Duration};

use alloy_primitives::Address;
use base_common_genesis::RollupConfig;
use base_consensus_disc::{Discv5Builder, LocalNode};
use base_consensus_gossip::{ConnectionLimitsConfig, GaterConfig, GossipDriverBuilder};
use base_consensus_peers::{BootNodes, BootStoreFile, PeerMonitoring, PeerScoreLevel};
use base_consensus_sources::BlockSigner;
use discv5::Config as Discv5Config;
use libp2p::{Multiaddr, identity::Keypair};

use crate::{
    NetworkBuilderError,
    actors::network::{NetworkConfig, NetworkDriver},
};

/// Constructs a [`NetworkDriver`] for the Base Consensus Layer.
#[derive(Debug)]
pub struct NetworkBuilder {
    /// The discovery driver.
    pub(super) discovery: Discv5Builder,
    /// Whether to disable Discv5 node discovery.
    pub(super) no_discovery: bool,
    /// The gossip driver.
    pub(super) gossip: GossipDriverBuilder,
    /// A signer for payloads.
    pub(super) signer: Option<BlockSigner>,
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
        .with_no_discovery(config.no_discovery)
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
        .with_max_identify_peerstore_peers(config.max_identify_peerstore_peers)
        .with_trusted_peers(config.trusted_peers);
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
            no_discovery: false,
        }
    }

    /// Sets whether Discv5 node discovery is disabled for the [`NetworkBuilder`].
    pub fn with_no_discovery(self, no_discovery: bool) -> Self {
        Self { no_discovery, ..self }
    }

    /// Sets the configuration for the connection gater.
    pub fn with_gater_config(self, config: GaterConfig) -> Self {
        Self { gossip: self.gossip.with_gater_config(config), ..self }
    }

    /// Sets the trusted peers: multiaddrs with a `/p2p/<peer-id>` component.
    pub fn with_trusted_peers(self, trusted_peers: Vec<Multiaddr>) -> Self {
        Self { gossip: self.gossip.with_trusted_peers(trusted_peers), ..self }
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

    /// Sets the initial bootnodes to add to the bootstore.
    pub fn with_bootnodes(self, bootnodes: BootNodes) -> Self {
        Self { discovery: self.discovery.with_bootnodes(bootnodes), ..self }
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

    /// Sets the discovery interval for the [`Discv5Builder`].
    pub fn with_discovery_interval(self, interval: tokio::time::Duration) -> Self {
        Self { discovery: self.discovery.with_interval(interval), ..self }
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
        let discovery = (!self.no_discovery).then(|| self.discovery.build()).transpose()?;

        Ok(NetworkDriver { gossip, discovery, unsafe_block_signer_sender, signer: self.signer })
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use alloy_chains::Chain;
    use base_consensus_gossip::P2pRpcRequest;
    use discv5::{ConfigBuilder, ListenConfig};
    use enr::CombinedKey;
    use libp2p::gossipsub::IdentTopic;
    use tokio::sync::oneshot;

    use super::*;
    use crate::actors::network::transport::GossipTransport;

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

    #[tokio::test]
    async fn startup_uses_bound_port_in_advertised_family() {
        let CombinedKey::Secp256k1(key) = CombinedKey::generate_secp256k1() else { unreachable!() };
        let advertised = "2001:db8::1".parse().unwrap();
        let driver = network_builder(NetworkBuilderParams::default())
            .with_gossip_address("/ip4/127.0.0.1/tcp/0".parse().unwrap())
            .with_discovery_address(LocalNode::new(key, IpAddr::V6(advertised), 0, 9223))
            .with_discovery_config(NetworkConfig::discv5_config(
                SocketAddr::from((Ipv4Addr::LOCALHOST, 0)).into(),
                true,
            ))
            .build()
            .unwrap();
        let (addr, enr) = tokio::time::timeout(Duration::from_secs(5), async {
            let handler = driver.start().await.unwrap();
            let discovery = handler.discovery.as_ref().expect("discovery should be enabled");
            let enr = discovery.handler.local_enr().await.unwrap();
            (handler.gossip.addr, enr)
        })
        .await
        .unwrap();
        let Some(libp2p::multiaddr::Protocol::Tcp(port)) = addr.iter().last() else {
            panic!("expected a TCP listener");
        };
        assert_ne!(port, 0);
        assert_eq!((enr.ip6(), enr.tcp6()), (Some(advertised), Some(port)));
        assert_eq!((enr.ip4(), enr.tcp4()), (None, None));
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
        assert_eq!(driver.gossip.addr, gossip_addr);
        let discovery = driver.discovery.as_ref().expect("discovery should be enabled");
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

        let discovery = driver.discovery.as_ref().expect("discovery should be enabled");
        assert_eq!(discovery.disc.local_enr().tcp4().unwrap(), 9097);
    }

    #[test]
    fn test_build_network_no_discovery() {
        let driver = network_builder(Default::default()).with_no_discovery(true).build().unwrap();
        assert!(driver.discovery.is_none());
    }

    #[tokio::test]
    async fn test_start_network_no_discovery_handles_rpcs() {
        let gossip = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        let mut gossip_addr = Multiaddr::from(gossip.ip());
        gossip_addr.push(libp2p::multiaddr::Protocol::Tcp(gossip.port()));

        let keypair = Keypair::generate_secp256k1();
        let secp256k1_secret = keypair.clone().try_into_secp256k1().unwrap().secret().to_bytes();
        let signing_key =
            enr::k256::ecdsa::SigningKey::from_bytes(&secp256k1_secret.into()).unwrap();
        let discovery_address = LocalNode::new(signing_key, IpAddr::V4(Ipv4Addr::LOCALHOST), 0, 0);
        let expected_enr = discovery_address.clone().build_enr(8453).unwrap();
        let discovery_config =
            ConfigBuilder::new(ListenConfig::from_ip(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).build();

        let driver = NetworkBuilder::new(
            RollupConfig { l2_chain_id: Chain::base_mainnet(), ..Default::default() },
            Address::random(),
            gossip_addr,
            keypair,
            discovery_address,
            discovery_config,
            None,
        )
        .with_no_discovery(true)
        .build()
        .unwrap();
        assert!(driver.discovery.is_none());

        let mut handler = driver.start().await.unwrap();
        assert!(handler.discovery.is_none());

        let (tx, rx) = oneshot::channel();
        handler.handle_p2p_rpc(P2pRpcRequest::DiscoveryTable(tx));
        assert!(rx.await.unwrap().is_empty());

        let (tx, rx) = oneshot::channel();
        handler.handle_p2p_rpc(P2pRpcRequest::PeerCount(tx));
        assert_eq!(rx.await.unwrap(), (None, 0));

        let (tx, rx) = oneshot::channel();
        handler.handle_p2p_rpc(P2pRpcRequest::PeerStats(tx));
        let stats = rx.await.unwrap();
        assert_eq!(stats.table, 0);
        assert_eq!(stats.connected, 0);

        let (tx, rx) = oneshot::channel();
        handler.handle_p2p_rpc(P2pRpcRequest::Peers { out: tx, connected: false });
        let dump = rx.await.unwrap();
        assert_eq!(dump.total_connected, 0);
        assert!(dump.peers.is_empty());

        let (tx, rx) = oneshot::channel();
        handler.handle_p2p_rpc(P2pRpcRequest::PeerInfo(tx));
        let info = rx.await.unwrap();
        assert_eq!(info.chain_id, 8453);
        assert!(info.enr.is_none());
        assert_eq!(info.node_id, format!("{:?}", expected_enr.node_id()));
    }
}
