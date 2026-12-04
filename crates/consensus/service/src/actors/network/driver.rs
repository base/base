use std::{
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use alloy_primitives::Address;
use base_consensus_disc::Discv5Driver;
use base_consensus_gossip::{
    ConnectionGater, GATER_PRUNE_INTERVAL, GossipDriver, PEER_SCORE_INSPECT_FREQUENCY,
    PENDING_DIAL_PRUNE_INTERVAL,
};
use base_consensus_sources::{BlockSigner, BlockSignerStartError};
use discv5::multiaddr::Protocol;
use futures::future::OptionFuture;
use libp2p::{Multiaddr, TransportError};
use tokio::sync::watch;

use crate::actors::network::handler::NetworkHandler;

/// A network driver. This is the driver that is used to start the network.
#[derive(Debug)]
pub struct NetworkDriver {
    /// The gossip driver.
    pub gossip: GossipDriver<ConnectionGater>,
    /// The discovery driver, or `None` if discovery is disabled.
    pub discovery: Option<Discv5Driver>,
    /// Peers dialed once the libp2p Swarm is started and redialed every
    /// [`Self::static_peer_dial_interval`]. Only set when discovery is disabled.
    pub static_peers: Vec<Multiaddr>,
    /// The interval at which [`Self::static_peers`] are redialed.
    pub static_peer_dial_interval: Duration,
    /// Whether to update the ENR socket after the libp2p Swarm is started.
    /// This is set to true by default.
    /// This may be set to false if the node is configured to use a static advertised address (when
    /// used with a nat for example).
    pub enr_update: bool,
    /// The unsafe block signer sender.
    pub unsafe_block_signer_sender: watch::Sender<Address>,
    /// A block signer. This is optional and should be set if the node is configured to sign blocks
    pub signer: Option<BlockSigner>,
}

/// An error from the [`NetworkDriver`].
#[derive(Debug, thiserror::Error)]
pub enum NetworkDriverError {
    /// An error occurred starting the libp2p Swarm.
    #[error("error starting libp2p Swarm")]
    GossipStartError(#[from] TransportError<std::io::Error>),
    /// An error occurred starting the block signer client.
    #[error("error starting block signer client: {0}")]
    BlockSignerStartError(#[from] BlockSignerStartError),
    /// An error occurred parsing the gossip listen address.
    #[error("error parsing gossip listen address: {0}")]
    InvalidGossipListenAddr(Multiaddr),
}

impl NetworkDriver {
    /// Starts the network.
    pub async fn start(mut self) -> Result<NetworkHandler, NetworkDriverError> {
        // Start the libp2p Swarm
        let gossip_listen_addr = self.gossip.start().await?;

        if self.enr_update
            && let Some(discovery) = &self.discovery
        {
            // Update the local ENR socket to the gossip listen address.
            // Parse the multiaddr to a socket address.
            let ip_address = gossip_listen_addr
                .iter()
                .find_map(|p| match p {
                    Protocol::Ip4(ip) => Some(IpAddr::V4(ip)),
                    Protocol::Ip6(ip) => Some(IpAddr::V6(ip)),
                    _ => None,
                })
                .ok_or_else(|| {
                    NetworkDriverError::InvalidGossipListenAddr(gossip_listen_addr.clone())
                })?;
            let port = gossip_listen_addr
                .iter()
                .find_map(|p| match p {
                    Protocol::Tcp(port) => Some(port),
                    _ => None,
                })
                .ok_or_else(|| {
                    NetworkDriverError::InvalidGossipListenAddr(gossip_listen_addr.clone())
                })?;

            discovery.disc.update_local_enr_socket(SocketAddr::new(ip_address, port), true);
        }

        let (discovery, enr_receiver) = self.discovery.map(Discv5Driver::start).unzip();
        if discovery.is_none() {
            info!(
                target: "network",
                static_peers = self.static_peers.len(),
                "Discovery disabled"
            );
        }

        // The first tick fires immediately, so static peers are dialed right away.
        let mut static_peer_dialer = tokio::time::interval(self.static_peer_dial_interval);
        static_peer_dialer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        // We are checking the peer scores every [`PEER_SCORE_INSPECT_FREQUENCY`] seconds.
        let peer_score_inspector = tokio::time::interval(PEER_SCORE_INSPECT_FREQUENCY);

        let mut gater_pruner = tokio::time::interval(GATER_PRUNE_INTERVAL);
        gater_pruner.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let mut pending_dial_pruner = tokio::time::interval(PENDING_DIAL_PRUNE_INTERVAL);
        pending_dial_pruner.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        // Start the block signer if it is configured.
        let signer =
            OptionFuture::from(self.signer.map(async |s| s.start().await)).await.transpose()?;

        Ok(NetworkHandler {
            gossip: self.gossip,
            discovery,
            enr_receiver,
            static_peers: self.static_peers,
            static_peer_dialer,
            unsafe_block_signer_sender: self.unsafe_block_signer_sender,
            peer_score_inspector,
            gater_pruner,
            pending_dial_pruner,
            signer,
        })
    }
}
