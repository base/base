//! Libp2p connection-limits behaviour that prunes per-peer tracking on disconnect.
//!
//! `libp2p-connection-limits` 0.7.0 removes closing connection IDs via
//! `established_per_peer.entry(peer_id).or_default().remove(&connection_id)`, leaving an empty
//! `HashSet` in the map for every distinct peer that ever connected until process restart
//! (fixed upstream in `rust-libp2p` PR #6709, unreleased in 0.7.0).
//!
//! This behaviour enforces the same [`ConnectionLimitsConfig`] caps and trusted-peer bypasses
//! while removing the `PeerId` entry as soon as its last connection closes.

use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    convert::Infallible,
    fmt,
    task::{Context, Poll},
};

use libp2p::{
    Multiaddr, PeerId,
    core::{Endpoint, transport::PortUse},
    swarm::{
        ConnectionClosed, ConnectionDenied, ConnectionId, FromSwarm, NetworkBehaviour, THandler,
        THandlerInEvent, THandlerOutEvent, ToSwarm,
        behaviour::{ConnectionEstablished, DialFailure, ListenFailure},
        dummy,
    },
};

use crate::ConnectionLimitsConfig;

/// The specific connection limit that was exceeded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionLimitKind {
    /// Concurrent pending inbound connections.
    PendingIncoming,
    /// Concurrent pending outbound connections.
    PendingOutgoing,
    /// Concurrent established inbound connections.
    EstablishedIncoming,
    /// Concurrent established outbound connections.
    EstablishedOutgoing,
    /// Concurrent established connections to a single peer.
    EstablishedPerPeer,
    /// Concurrent established connections across all peers and directions.
    EstablishedTotal,
}

impl fmt::Display for ConnectionLimitKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PendingIncoming => write!(f, "pending incoming connections"),
            Self::PendingOutgoing => write!(f, "pending outgoing connections"),
            Self::EstablishedIncoming => write!(f, "established incoming connections"),
            Self::EstablishedOutgoing => write!(f, "established outgoing connections"),
            Self::EstablishedPerPeer => write!(f, "established connections per peer"),
            Self::EstablishedTotal => write!(f, "established connections"),
        }
    }
}

/// Error returned when a connection is rejected by [`ConnectionLimitsBehaviour`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionLimitExceeded {
    limit: u32,
    kind: ConnectionLimitKind,
}

impl ConnectionLimitExceeded {
    /// Returns the configured cap that was exceeded.
    pub const fn limit(&self) -> u32 {
        self.limit
    }

    /// Returns which limit category was exceeded.
    pub const fn kind(&self) -> ConnectionLimitKind {
        self.kind
    }
}

impl fmt::Display for ConnectionLimitExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "connection limit exceeded: at most {} {} are allowed", self.limit, self.kind)
    }
}

impl std::error::Error for ConnectionLimitExceeded {}

/// Enforces hard caps on pending and established libp2p connections while pruning
/// `established_per_peer` entries when a peer's last connection closes.
#[derive(Debug)]
pub struct ConnectionLimitsBehaviour {
    limits: ConnectionLimitsConfig,
    bypass_peer_id: HashSet<PeerId>,
    pending_inbound_connections: HashSet<ConnectionId>,
    pending_outbound_connections: HashSet<ConnectionId>,
    established_inbound_connections: HashSet<ConnectionId>,
    established_outbound_connections: HashSet<ConnectionId>,
    established_per_peer: HashMap<PeerId, HashSet<ConnectionId>>,
}

impl ConnectionLimitsBehaviour {
    /// Creates a new [`ConnectionLimitsBehaviour`] with the given limits.
    pub fn new(limits: ConnectionLimitsConfig) -> Self {
        Self {
            limits,
            bypass_peer_id: HashSet::new(),
            pending_inbound_connections: HashSet::new(),
            pending_outbound_connections: HashSet::new(),
            established_inbound_connections: HashSet::new(),
            established_outbound_connections: HashSet::new(),
            established_per_peer: HashMap::new(),
        }
    }

    /// Adds a peer ID that bypasses established and pending-outbound connection limits.
    pub fn bypass_peer_id(&mut self, peer_id: &PeerId) {
        self.bypass_peer_id.insert(*peer_id);
    }

    /// Removes a peer ID from the connection-limit bypass list.
    pub fn remove_peer_id(&mut self, peer_id: &PeerId) {
        self.bypass_peer_id.remove(peer_id);
    }

    /// Returns whether `remote_peer` currently bypasses connection limits.
    pub fn is_bypassed(&self, remote_peer: &PeerId) -> bool {
        self.bypass_peer_id.contains(remote_peer)
    }

    /// Returns the number of peers currently tracked in the established-per-peer map.
    pub fn tracked_peer_count(&self) -> usize {
        self.established_per_peer.len()
    }

    fn check_limit(
        limit: u32,
        current: usize,
        kind: ConnectionLimitKind,
    ) -> Result<(), ConnectionDenied> {
        if current >= limit as usize {
            return Err(ConnectionDenied::new(ConnectionLimitExceeded { limit, kind }));
        }
        Ok(())
    }
}

impl NetworkBehaviour for ConnectionLimitsBehaviour {
    type ConnectionHandler = dummy::ConnectionHandler;
    type ToSwarm = Infallible;

    fn handle_pending_inbound_connection(
        &mut self,
        connection_id: ConnectionId,
        _: &Multiaddr,
        _: &Multiaddr,
    ) -> Result<(), ConnectionDenied> {
        Self::check_limit(
            self.limits.max_pending_incoming,
            self.pending_inbound_connections.len(),
            ConnectionLimitKind::PendingIncoming,
        )?;
        self.pending_inbound_connections.insert(connection_id);
        Ok(())
    }

    fn handle_established_inbound_connection(
        &mut self,
        connection_id: ConnectionId,
        peer: PeerId,
        _: &Multiaddr,
        _: &Multiaddr,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        self.pending_inbound_connections.remove(&connection_id);
        if self.is_bypassed(&peer) {
            return Ok(dummy::ConnectionHandler);
        }
        Self::check_limit(
            self.limits.max_established_incoming,
            self.established_inbound_connections.len(),
            ConnectionLimitKind::EstablishedIncoming,
        )?;
        Self::check_limit(
            self.limits.max_established_per_peer,
            self.established_per_peer.get(&peer).map_or(0, HashSet::len),
            ConnectionLimitKind::EstablishedPerPeer,
        )?;
        Self::check_limit(
            self.limits.max_established,
            self.established_inbound_connections.len()
                + self.established_outbound_connections.len(),
            ConnectionLimitKind::EstablishedTotal,
        )?;
        Ok(dummy::ConnectionHandler)
    }

    fn handle_pending_outbound_connection(
        &mut self,
        connection_id: ConnectionId,
        maybe_peer: Option<PeerId>,
        _: &[Multiaddr],
        _: Endpoint,
    ) -> Result<Vec<Multiaddr>, ConnectionDenied> {
        if maybe_peer.is_some_and(|peer| self.is_bypassed(&peer)) {
            return Ok(Vec::new());
        }
        Self::check_limit(
            self.limits.max_pending_outgoing,
            self.pending_outbound_connections.len(),
            ConnectionLimitKind::PendingOutgoing,
        )?;
        self.pending_outbound_connections.insert(connection_id);
        Ok(Vec::new())
    }

    fn handle_established_outbound_connection(
        &mut self,
        connection_id: ConnectionId,
        peer: PeerId,
        _: &Multiaddr,
        _: Endpoint,
        _: PortUse,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        self.pending_outbound_connections.remove(&connection_id);
        if self.is_bypassed(&peer) {
            return Ok(dummy::ConnectionHandler);
        }
        Self::check_limit(
            self.limits.max_established_outgoing,
            self.established_outbound_connections.len(),
            ConnectionLimitKind::EstablishedOutgoing,
        )?;
        Self::check_limit(
            self.limits.max_established_per_peer,
            self.established_per_peer.get(&peer).map_or(0, HashSet::len),
            ConnectionLimitKind::EstablishedPerPeer,
        )?;
        Self::check_limit(
            self.limits.max_established,
            self.established_inbound_connections.len()
                + self.established_outbound_connections.len(),
            ConnectionLimitKind::EstablishedTotal,
        )?;
        Ok(dummy::ConnectionHandler)
    }

    fn on_swarm_event(&mut self, event: FromSwarm<'_>) {
        match event {
            FromSwarm::ConnectionClosed(ConnectionClosed { peer_id, connection_id, .. }) => {
                self.established_inbound_connections.remove(&connection_id);
                self.established_outbound_connections.remove(&connection_id);
                if let Entry::Occupied(mut entry) = self.established_per_peer.entry(peer_id) {
                    entry.get_mut().remove(&connection_id);
                    if entry.get().is_empty() {
                        entry.remove();
                    }
                }
            }
            FromSwarm::ConnectionEstablished(ConnectionEstablished {
                peer_id,
                endpoint,
                connection_id,
                ..
            }) => {
                match endpoint {
                    libp2p::core::ConnectedPoint::Listener { .. } => {
                        self.established_inbound_connections.insert(connection_id);
                    }
                    libp2p::core::ConnectedPoint::Dialer { .. } => {
                        self.established_outbound_connections.insert(connection_id);
                    }
                }
                self.established_per_peer.entry(peer_id).or_default().insert(connection_id);
            }
            FromSwarm::DialFailure(DialFailure { connection_id, .. }) => {
                self.pending_outbound_connections.remove(&connection_id);
            }
            FromSwarm::ListenFailure(ListenFailure { connection_id, .. }) => {
                self.pending_inbound_connections.remove(&connection_id);
            }
            _ => {}
        }
    }

    fn on_connection_handler_event(
        &mut self,
        _id: PeerId,
        _connection_id: ConnectionId,
        event: THandlerOutEvent<Self>,
    ) {
        match event {}
    }

    fn poll(&mut self, _: &mut Context<'_>) -> Poll<ToSwarm<Self::ToSwarm, THandlerInEvent<Self>>> {
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use libp2p::{core::ConnectedPoint, multiaddr::Protocol};

    use super::*;

    fn test_addr() -> Multiaddr {
        let mut addr = Multiaddr::empty();
        addr.push(Protocol::Ip4(std::net::Ipv4Addr::LOCALHOST));
        addr.push(Protocol::Tcp(9000));
        addr
    }

    fn inbound_endpoint() -> ConnectedPoint {
        ConnectedPoint::Listener { local_addr: test_addr(), send_back_addr: test_addr() }
    }

    #[test]
    fn prunes_peer_entry_when_last_connection_closes() {
        let mut behaviour = ConnectionLimitsBehaviour::new(ConnectionLimitsConfig::default());
        let endpoint = inbound_endpoint();

        for i in 1..=1_000usize {
            let peer_id = PeerId::random();
            let connection_id = ConnectionId::new_unchecked(i);

            behaviour.on_swarm_event(FromSwarm::ConnectionEstablished(ConnectionEstablished {
                peer_id,
                connection_id,
                endpoint: &endpoint,
                failed_addresses: &[],
                other_established: 0,
            }));
            assert_eq!(behaviour.tracked_peer_count(), 1);

            behaviour.on_swarm_event(FromSwarm::ConnectionClosed(ConnectionClosed {
                peer_id,
                connection_id,
                endpoint: &endpoint,
                remaining_established: 0,
                cause: None,
            }));
            assert_eq!(behaviour.tracked_peer_count(), 0);
        }
    }

    #[test]
    fn keeps_peer_entry_until_all_connections_for_peer_close() {
        let mut behaviour = ConnectionLimitsBehaviour::new(ConnectionLimitsConfig {
            max_established_per_peer: 2,
            ..ConnectionLimitsConfig::default()
        });
        let endpoint = inbound_endpoint();
        let peer_id = PeerId::random();
        let conn1 = ConnectionId::new_unchecked(1);
        let conn2 = ConnectionId::new_unchecked(2);

        behaviour.on_swarm_event(FromSwarm::ConnectionEstablished(ConnectionEstablished {
            peer_id,
            connection_id: conn1,
            endpoint: &endpoint,
            failed_addresses: &[],
            other_established: 0,
        }));
        behaviour.on_swarm_event(FromSwarm::ConnectionEstablished(ConnectionEstablished {
            peer_id,
            connection_id: conn2,
            endpoint: &endpoint,
            failed_addresses: &[],
            other_established: 1,
        }));
        assert_eq!(behaviour.tracked_peer_count(), 1);

        behaviour.on_swarm_event(FromSwarm::ConnectionClosed(ConnectionClosed {
            peer_id,
            connection_id: conn1,
            endpoint: &endpoint,
            remaining_established: 1,
            cause: None,
        }));
        assert_eq!(behaviour.tracked_peer_count(), 1);

        behaviour.on_swarm_event(FromSwarm::ConnectionClosed(ConnectionClosed {
            peer_id,
            connection_id: conn2,
            endpoint: &endpoint,
            remaining_established: 0,
            cause: None,
        }));
        assert_eq!(behaviour.tracked_peer_count(), 0);
    }

    #[test]
    fn enforces_limits_and_respects_bypass_peers() {
        let mut behaviour = ConnectionLimitsBehaviour::new(ConnectionLimitsConfig {
            max_pending_incoming: 1,
            max_established_incoming: 1,
            max_established: 1,
            max_established_per_peer: 1,
            ..ConnectionLimitsConfig::default()
        });
        let addr = test_addr();
        let endpoint = inbound_endpoint();
        let peer1 = PeerId::random();
        let peer2 = PeerId::random();
        let trusted = PeerId::random();
        behaviour.bypass_peer_id(&trusted);

        let c1 = ConnectionId::new_unchecked(1);
        let c2 = ConnectionId::new_unchecked(2);
        let c3 = ConnectionId::new_unchecked(3);

        assert!(behaviour.handle_pending_inbound_connection(c1, &addr, &addr).is_ok());
        assert!(behaviour.handle_pending_inbound_connection(c2, &addr, &addr).is_err());
        assert!(behaviour.handle_established_inbound_connection(c1, peer1, &addr, &addr).is_ok());
        behaviour.on_swarm_event(FromSwarm::ConnectionEstablished(ConnectionEstablished {
            peer_id: peer1,
            connection_id: c1,
            endpoint: &endpoint,
            failed_addresses: &[],
            other_established: 0,
        }));

        // Non-bypass peer is rejected at the established cap.
        assert!(behaviour.handle_pending_inbound_connection(c2, &addr, &addr).is_ok());
        assert!(behaviour.handle_established_inbound_connection(c2, peer2, &addr, &addr).is_err());

        // Bypass peer is allowed even at capacity.
        assert!(behaviour.handle_pending_inbound_connection(c3, &addr, &addr).is_ok());
        assert!(behaviour.handle_established_inbound_connection(c3, trusted, &addr, &addr).is_ok());

        // Removing bypass restores enforcement.
        behaviour.remove_peer_id(&trusted);
        assert!(!behaviour.is_bypassed(&trusted));
    }
}
