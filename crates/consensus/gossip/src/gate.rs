//! Connection Gate for the libp2p Gossip Swarm.

use std::{net::IpAddr, time::Duration};

use ipnet::IpNet;
use libp2p::{Multiaddr, PeerId, core::Endpoint};

use crate::ConnectionError;

/// Connection Gate
///
/// The connection gate is used to isolate and abstract the
/// logic for which peers are allowed to connect to the
/// gossip swarm.
pub trait ConnectionGate {
    /// Checks if an outbound peer is allowed to connect to the gossip swarm.
    /// Returns Ok(()) if the peer can be dialed, or Err(ConnectionError) with the reason why not.
    fn can_connect_outbound(&mut self, addr: &Multiaddr) -> Result<(), ConnectionError>;

    /// Check blocklists without applying dial rate limits. DNS dials defer IP checks to TCP.
    fn check_blocklist(
        &self,
        peer_id: &PeerId,
        addr: &Multiaddr,
        endpoint: Endpoint,
    ) -> Result<(), ConnectionError>;

    /// Checks if an inbound peer is allowed to connect to the gossip swarm.
    /// Returns Ok(()) if the peer can be accepted, or Err(ConnectionError) with the reason why not.
    fn can_connect_inbound(
        &mut self,
        peer_id: &PeerId,
        addr: &Multiaddr,
    ) -> Result<(), ConnectionError>;

    /// Marks an address as currently being dialed.
    fn dialing(&mut self, addr: &Multiaddr);

    /// Marks an address as dialed.
    fn dialed(&mut self, addr: &Multiaddr);

    /// Removes a peer id from the current dials set.
    fn remove_dial(&mut self, peer: &PeerId);

    /// Lists peer ids with outbound dials currently in progress.
    fn pending_dials(&self) -> Vec<PeerId>;

    /// Returns pending outbound dials that exceeded their configured timeout.
    ///
    /// The returned duration is how long the dial has been pending.
    fn expired_pending_dials(&self) -> Vec<(PeerId, Duration)> {
        Vec::new()
    }

    /// Checks if a peer can be removed from the gossip swarm.
    ///
    /// Since peers can be protected from disconnection, this method
    /// checks if the peer is protected or not.
    fn can_disconnect(&self, peer_id: &Multiaddr) -> bool;

    /// Blocks a given peer id.
    fn block_peer(&mut self, peer_id: &PeerId);

    /// Unblocks a given peer id, returning whether it was previously blocked.
    fn unblock_peer(&mut self, peer_id: &PeerId) -> bool;

    /// Lists the blocked peers.
    fn list_blocked_peers(&self) -> Vec<PeerId>;

    /// Blocks a given ip address from connecting to the gossip swarm.
    fn block_addr(&mut self, ip: IpAddr);

    /// Unblocks a given ip address, allowing it to connect to the gossip swarm.
    fn unblock_addr(&mut self, ip: IpAddr);

    /// Lists all blocked ip addresses.
    fn list_blocked_addrs(&self) -> Vec<IpAddr>;

    /// Blocks a subnet from connecting to the gossip swarm.
    fn block_subnet(&mut self, subnet: IpNet);

    /// Unblocks a subnet, allowing it to connect to the gossip swarm.
    fn unblock_subnet(&mut self, subnet: IpNet);

    /// Lists all blocked subnets.
    fn list_blocked_subnets(&self) -> Vec<IpNet>;

    /// Protects a peer from being disconnected.
    fn protect_peer(&mut self, peer_id: PeerId);

    /// Unprotects a peer, allowing it to be disconnected.
    fn unprotect_peer(&mut self, peer_id: PeerId);

    /// Lists all protected peers.
    fn list_protected_peers(&self) -> Vec<PeerId>;

    /// Periodic housekeeping. Called by the network actor on a fixed cadence.
    /// Default impl is a no-op for gates that hold no expiring state.
    fn prune(&mut self) {}
}
