use alloy_primitives::Address;
use base_consensus_disc::{AdvertiseTcpPortError, Discv5Driver};
use base_consensus_gossip::{
    ConnectionGater, GATER_PRUNE_INTERVAL, GossipDriver, PEER_SCORE_INSPECT_FREQUENCY,
    PENDING_DIAL_PRUNE_INTERVAL, TRUSTED_PEER_REDIAL_INTERVAL,
};
use base_consensus_sources::{BlockSigner, BlockSignerStartError};
use futures::future::OptionFuture;
use libp2p::TransportError;
use tokio::sync::watch;

use crate::actors::network::handler::{NetworkDiscovery, NetworkHandler};

/// A network driver. This is the driver that is used to start the network.
#[derive(Debug)]
pub struct NetworkDriver {
    /// The gossip driver.
    pub gossip: GossipDriver<ConnectionGater>,
    /// The discovery driver, or `None` when discovery is disabled.
    pub discovery: Option<Discv5Driver>,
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
    /// The bound TCP port could not be recorded in the local ENR.
    #[error("failed to advertise gossip TCP port: {0}")]
    AdvertiseTcpPort(#[from] AdvertiseTcpPortError),
}

impl NetworkDriver {
    /// Starts the network.
    pub async fn start(mut self) -> Result<NetworkHandler, NetworkDriverError> {
        let gossip_listen_addr = self.gossip.start().await?;
        if let Some(discovery) = &self.discovery {
            discovery.advertise_gossip_tcp_port(&gossip_listen_addr)?;
        }

        // Start the discovery service if enabled.
        let discovery = self.discovery.map(|disc| {
            let (handler, enr_receiver) = disc.start();
            NetworkDiscovery { handler, enr_receiver }
        });

        // We are checking the peer scores every [`PEER_SCORE_INSPECT_FREQUENCY`] seconds.
        let peer_score_inspector = tokio::time::interval(PEER_SCORE_INSPECT_FREQUENCY);

        let mut gater_pruner = tokio::time::interval(GATER_PRUNE_INTERVAL);
        gater_pruner.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let mut pending_dial_pruner = tokio::time::interval(PENDING_DIAL_PRUNE_INTERVAL);
        pending_dial_pruner.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        // Trusted peers were dialed when the swarm started; the first redial is one interval later.
        let mut trusted_peer_redialer = tokio::time::interval_at(
            tokio::time::Instant::now() + TRUSTED_PEER_REDIAL_INTERVAL,
            TRUSTED_PEER_REDIAL_INTERVAL,
        );
        trusted_peer_redialer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        // Start the block signer if it is configured.
        let signer =
            OptionFuture::from(self.signer.map(async |s| s.start().await)).await.transpose()?;

        Ok(NetworkHandler {
            gossip: self.gossip,
            discovery,
            unsafe_block_signer_sender: self.unsafe_block_signer_sender,
            peer_score_inspector,
            gater_pruner,
            pending_dial_pruner,
            signer,
            trusted_peer_redialer,
        })
    }
}
