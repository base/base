//! Swarm admission and administrative peer blocks.

use std::{
    collections::HashSet,
    convert::Infallible,
    net::IpAddr,
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
};

use ipnet::IpNet;
use libp2p::{
    Multiaddr, PeerId,
    core::{Endpoint, transport::PortUse},
    swarm::{
        CloseConnection, ConnectionDenied, ConnectionId, FromSwarm, NetworkBehaviour, ToSwarm,
        dummy,
    },
};

use crate::{
    Behaviour, ConnectionError, ConnectionGate, ConnectionGater, GossipDriver, SocketGate,
};

/// Reject blocked sources before reserving a pending slot, and identities before admission.
#[derive(Debug)]
pub struct GateBehaviour {
    sockets: Arc<Mutex<SocketGate>>,
    blocked: HashSet<PeerId>,
    pending_close: Vec<PeerId>,
    waker: Option<Waker>,
}

impl Behaviour {
    /// Peer IDs denied by swarm admission.
    pub const fn blocked_peers(&self) -> &HashSet<PeerId> {
        &self.gate.blocked
    }
}

impl<G: ConnectionGate> GossipDriver<G> {
    /// Stop retries and close pending and established connections on the next swarm poll.
    pub fn block_peer(&mut self, id: PeerId) {
        let behaviour = self.behaviour_mut();
        if behaviour.gate.blocked.insert(id) {
            // Gossipsub retries disconnected explicit peers even when blacklisted.
            behaviour.gossipsub.remove_explicit_peer(&id);
            behaviour.gossipsub.blacklist_peer(&id);
            // Direct disconnect starts an irreversible close while the swarm still reports
            // connected or dialing. An unblock before the next poll must be able to cancel it.
            behaviour.gate.pending_close.push(id);
            if let Some(waker) = behaviour.gate.waker.take() {
                waker.wake();
            }
            debug!(target: "gossip", peer_id = %id, "Blocked peer");
        }
    }

    /// Cancel any unpolled close before restoring configured trusted peers.
    pub fn unblock_peer(&mut self, id: PeerId) {
        let behaviour = self.behaviour_mut();
        if !behaviour.gate.blocked.remove(&id) {
            return;
        }
        behaviour.gate.pending_close.retain(|peer| *peer != id);
        behaviour.gossipsub.remove_blacklisted_peer(&id);
        debug!(target: "gossip", peer_id = %id, "Unblocked peer");
        // A rule may still cover the first configured address. Stop at the first usable one.
        for index in 0..self.trusted_peers.len() {
            let (peer, addr) = &self.trusted_peers[index];
            if *peer == id && self.connect_trusted_peer(id, addr.clone()) {
                break;
            }
        }
    }

    /// Deny an IP address and interrupt matching sockets.
    pub fn block_addr(&mut self, ip: IpAddr) {
        self.connection_gate.block_addr(ip);
        debug!(target: "gossip", %ip, "Blocked IP address");
    }

    /// Lift an exact address rule without changing overlapping subnet rules.
    pub fn unblock_addr(&mut self, ip: IpAddr) {
        self.connection_gate.unblock_addr(ip);
        debug!(target: "gossip", %ip, "Unblocked IP address");
    }

    /// Deny a subnet and interrupt matching sockets.
    pub fn block_subnet(&mut self, subnet: IpNet) {
        self.connection_gate.block_subnet(subnet);
        debug!(target: "gossip", %subnet, "Blocked subnet");
    }

    /// Lift a subnet rule without changing overlapping address rules.
    pub fn unblock_subnet(&mut self, subnet: IpNet) {
        self.connection_gate.unblock_subnet(subnet);
        debug!(target: "gossip", %subnet, "Unblocked subnet");
    }
}

impl GateBehaviour {
    /// Use the same address and subnet rules as the TCP transport.
    pub fn new(sockets: Arc<Mutex<SocketGate>>) -> Self {
        Self { sockets, blocked: HashSet::new(), pending_close: Vec::new(), waker: None }
    }

    fn check_peer(&self, peer_id: PeerId) -> Result<(), ConnectionDenied> {
        if self.blocked.contains(&peer_id) {
            return Err(ConnectionDenied::new(ConnectionError::PeerBlocked { peer_id }));
        }
        Ok(())
    }

    fn check_address(&self, addr: &Multiaddr) -> Result<(), ConnectionDenied> {
        let ip = ConnectionGater::ip_from_addr(addr).ok_or_else(|| {
            ConnectionDenied::new(ConnectionError::InvalidIpAddress { addr: addr.clone() })
        })?;
        SocketGate::lock(&self.sockets).check(ip).map_err(ConnectionDenied::new)
    }
}

impl NetworkBehaviour for GateBehaviour {
    type ConnectionHandler = dummy::ConnectionHandler;
    type ToSwarm = Infallible;

    fn handle_pending_inbound_connection(
        &mut self,
        _: ConnectionId,
        _: &Multiaddr,
        remote: &Multiaddr,
    ) -> Result<(), ConnectionDenied> {
        self.check_address(remote)
    }

    fn handle_established_inbound_connection(
        &mut self,
        _: ConnectionId,
        peer: PeerId,
        _: &Multiaddr,
        remote: &Multiaddr,
    ) -> Result<Self::ConnectionHandler, ConnectionDenied> {
        self.check_peer(peer)?;
        self.check_address(remote)?;
        Ok(dummy::ConnectionHandler)
    }

    fn handle_pending_outbound_connection(
        &mut self,
        _: ConnectionId,
        peer: Option<PeerId>,
        _: &[Multiaddr],
        _: Endpoint,
    ) -> Result<Vec<Multiaddr>, ConnectionDenied> {
        if let Some(peer) = peer {
            self.check_peer(peer)?;
        }
        Ok(Vec::new())
    }

    fn handle_established_outbound_connection(
        &mut self,
        _: ConnectionId,
        peer: PeerId,
        addr: &Multiaddr,
        _: Endpoint,
        _: PortUse,
    ) -> Result<Self::ConnectionHandler, ConnectionDenied> {
        self.check_peer(peer)?;
        if let Some(ip) = ConnectionGater::ip_from_addr(addr) {
            SocketGate::lock(&self.sockets).check(ip).map_err(ConnectionDenied::new)?;
        }
        Ok(dummy::ConnectionHandler)
    }

    fn on_swarm_event(&mut self, _: FromSwarm<'_>) {}

    fn on_connection_handler_event(&mut self, _: PeerId, _: ConnectionId, event: Infallible) {
        match event {}
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<ToSwarm<Infallible, Infallible>> {
        if let Some(peer_id) = self.pending_close.pop() {
            return Poll::Ready(ToSwarm::CloseConnection {
                peer_id,
                connection: CloseConnection::All,
            });
        }
        self.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}
