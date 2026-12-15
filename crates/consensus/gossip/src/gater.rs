//! An implementation of the [`ConnectionGate`] trait.

use std::{
    collections::{HashMap, HashSet},
    net::IpAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use ipnet::IpNet;
use libp2p::{Multiaddr, PeerId, core::Endpoint, multiaddr::Protocol};
use tokio::time::Instant;

use crate::{ConnectionError, ConnectionGate, DEFAULT_PENDING_DIAL_TIMEOUT, Metrics, SocketGate};

/// Dial information tracking for peer connection management.
///
/// Tracks connection attempt statistics for rate limiting and connection gating.
/// Used to prevent excessive connection attempts to the same peer within a
/// configured time window.
#[derive(Debug, Clone)]
pub struct DialInfo {
    /// Number of times the peer has been dialed during the current dial period.
    /// This number is reset once the last time the peer was dialed is longer than the dial period.
    pub num_dials: u64,
    /// The last time the peer was dialed.
    pub last_dial: Instant,
}

impl Default for DialInfo {
    fn default() -> Self {
        Self { num_dials: 0, last_dial: Instant::now() }
    }
}

/// Configuration parameters for the connection gater.
///
/// Controls rate limiting, connection management, and peer protection policies
/// to maintain network health and prevent abuse.
#[derive(Debug, Clone)]
pub struct GaterConfig {
    /// Maximum number of connection attempts per dial period for a single peer.
    ///
    /// If set to `None`, redialing is disabled (after one dial, further dials
    /// are blocked until the dial period expires). If set to `Some(0)`,
    /// redialing is unlimited.
    pub peer_redialing: Option<u64>,

    /// Duration of the rate limiting window for peer connections.
    ///
    /// A peer cannot be dialed more than `peer_redialing` times during this
    /// period. The period resets after this duration has elapsed since the
    /// last dial attempt. Default is 1 hour.
    pub dial_period: Duration,

    /// Maximum time an outbound dial may remain pending before it is aborted.
    pub pending_dial_timeout: Duration,
}

impl Default for GaterConfig {
    fn default() -> Self {
        Self {
            peer_redialing: None,
            dial_period: Duration::from_secs(60 * 60),
            pending_dial_timeout: DEFAULT_PENDING_DIAL_TIMEOUT,
        }
    }
}

/// Connection Gater
///
/// A connection gate that regulates peer connections for the libp2p gossip swarm.
///
/// An implementation of the [`ConnectionGate`] trait.
#[derive(Default, Debug, Clone)]
pub struct ConnectionGater {
    /// The configuration for the connection gater.
    config: GaterConfig,
    /// A mapping from [`PeerId`] to the time its outbound dial started.
    pub current_dials: HashMap<PeerId, Instant>,
    /// A mapping from [`Multiaddr`] to the dial info for the peer.
    pub dialed_peers: HashMap<Multiaddr, DialInfo>,
    /// A set of protected peers that cannot be disconnected.
    ///
    /// Protecting a peer prevents the peer from any redial thresholds or peer scoring.
    pub protected_peers: HashSet<PeerId>,
    /// A set of blocked peer ids.
    pub blocked_peers: HashSet<PeerId>,
    /// IP rules shared with the TCP transport.
    pub sockets: Arc<Mutex<SocketGate>>,
}

impl ConnectionGater {
    /// Creates a new instance of the `ConnectionGater`.
    pub fn new(config: GaterConfig) -> Self {
        Self { config, ..Default::default() }
    }

    /// Returns if the given [`Multiaddr`] has been dialed the maximum number of times.
    pub fn dial_threshold_reached(&self, addr: &Multiaddr) -> bool {
        // If the peer has not been dialed yet, the threshold is not reached.
        let Some(dialed) = self.dialed_peers.get(addr) else {
            return false;
        };
        // If the peer has been dialed and the threshold is not set, the threshold is reached.
        let Some(redialing) = self.config.peer_redialing else {
            return true;
        };
        // If the threshold is set to `0`, redial indefinitely.
        if redialing == 0 {
            return false;
        }
        dialed.num_dials >= redialing
    }

    fn dial_period_expired(&self, addr: &Multiaddr) -> bool {
        let Some(dial_info) = self.dialed_peers.get(addr) else {
            return false;
        };
        dial_info.last_dial.elapsed() > self.config.dial_period
    }

    /// Gets the [`PeerId`] from a given [`Multiaddr`].
    pub fn peer_id_from_addr(addr: &Multiaddr) -> Option<PeerId> {
        addr.iter().find_map(|component| match component {
            Protocol::P2p(peer_id) => Some(peer_id),
            _ => None,
        })
    }

    /// Constructs the [`IpAddr`] from the given [`Multiaddr`].
    pub fn ip_from_addr(addr: &Multiaddr) -> Option<IpAddr> {
        addr.iter().find_map(|component| match component {
            Protocol::Ip4(ip) => Some(IpAddr::V4(ip)),
            Protocol::Ip6(ip) => Some(ip.to_canonical()),
            _ => None,
        })
    }

    /// Convert only prefixes wholly within the IPv4-mapped range (`::ffff:0:0/96`).
    pub fn canonical_subnet(subnet: IpNet) -> IpNet {
        let subnet = subnet.trunc();
        if let IpNet::V6(net) = subnet
            && net.prefix_len() >= 96
            && let Some(ip) = net.addr().to_ipv4_mapped()
        {
            return IpNet::new_assert(ip.into(), net.prefix_len() - 96);
        }
        subnet
    }

    /// Checks if a given [`IpAddr`] is within any of the `blocked_subnets`.
    pub fn check_ip_in_blocked_subnets(&self, ip_addr: &IpAddr) -> bool {
        let ip = ip_addr.to_canonical();
        self.sockets
            .lock()
            .expect("socket gate poisoned")
            .subnets
            .iter()
            .any(|net| net.contains(&ip))
    }
}

impl ConnectionGate for ConnectionGater {
    fn check_blocklist(
        &self,
        peer_id: &PeerId,
        addr: &Multiaddr,
        endpoint: Endpoint,
    ) -> Result<(), ConnectionError> {
        if self.blocked_peers.contains(peer_id) {
            return Err(ConnectionError::PeerBlocked { peer_id: *peer_id });
        }

        if let Some(ip) = Self::ip_from_addr(addr) {
            return self.sockets.lock().expect("socket gate poisoned").check(ip);
        }
        if endpoint.is_dialer()
            && addr.iter().any(|p| {
                matches!(
                    p,
                    Protocol::Dns(_) | Protocol::Dns4(_) | Protocol::Dns6(_) | Protocol::Dnsaddr(_)
                )
            })
        {
            return Ok(());
        }
        Err(ConnectionError::InvalidIpAddress { addr: addr.clone() })
    }

    fn can_connect_outbound(&mut self, addr: &Multiaddr) -> Result<(), ConnectionError> {
        // Get the peer id from the given multiaddr.
        let peer_id = Self::peer_id_from_addr(addr).ok_or_else(|| {
            warn!(target: "p2p", peer=?addr, "Failed to extract PeerId from Multiaddr");
            Metrics::dial_peer_error("invalid_multiaddr").increment(1.0);
            ConnectionError::InvalidMultiaddr { addr: addr.clone() }
        })?;

        // Cannot dial a peer that is already being dialed.
        if self.current_dials.contains_key(&peer_id) {
            debug!(target: "gossip", peer=?addr, "Already dialing peer, not dialing");
            Metrics::dial_peer_error("already_dialing").increment(1.0);
            return Err(ConnectionError::AlreadyDialing { peer_id });
        }

        // If the peer is protected, do not apply thresholds.
        let protected = self.protected_peers.contains(&peer_id);

        // If the peer is not protected, its dial threshold is reached and dial period is not
        // expired, do not dial.
        if !protected && self.dial_threshold_reached(addr) && !self.dial_period_expired(addr) {
            debug!(target: "gossip", peer=?addr, "Dial threshold reached, not dialing");
            Metrics::dial_peer_error("threshold_reached").increment(1.0);
            return Err(ConnectionError::ThresholdReached { addr: addr.clone() });
        }

        if let Err(error) = self.check_blocklist(&peer_id, addr, Endpoint::Dialer) {
            match &error {
                ConnectionError::PeerBlocked { .. } => {
                    debug!(target: "gossip", peer=?addr, "Peer is blocked, not dialing");
                    Metrics::dial_peer_error("blocked_peer").increment(1.0);
                }
                ConnectionError::InvalidIpAddress { .. } => {
                    warn!(target: "p2p", peer=?addr, "Failed to extract IpAddr from Multiaddr");
                }
                ConnectionError::AddressBlocked { ip } => {
                    debug!(target: "gossip", peer=?addr, ip = %ip, "Address is blocked, not dialing");
                    Metrics::dial_peer_error("blocked_address").increment(1.0);
                }
                ConnectionError::SubnetBlocked { ip } => {
                    debug!(target: "gossip", ip = %ip, "IP address is in a blocked subnet, not dialing");
                    Metrics::dial_peer_error("blocked_subnet").increment(1.0);
                }
                _ => {}
            }
            return Err(error);
        }

        Ok(())
    }

    fn can_connect_inbound(
        &mut self,
        peer_id: &PeerId,
        addr: &Multiaddr,
    ) -> Result<(), ConnectionError> {
        if let Err(error) = self.check_blocklist(peer_id, addr, Endpoint::Listener) {
            match &error {
                ConnectionError::PeerBlocked { .. } => {
                    debug!(target: "gossip", peer = %peer_id, addr = ?addr, "Inbound peer is blocked");
                    Metrics::inbound_connection_error("blocked_peer").increment(1.0);
                }
                ConnectionError::InvalidIpAddress { .. } => {
                    warn!(target: "p2p", addr = ?addr, peer = %peer_id, "Failed to extract IpAddr from inbound Multiaddr");
                    Metrics::inbound_connection_error("invalid_ip_address").increment(1.0);
                }
                ConnectionError::AddressBlocked { ip } => {
                    debug!(target: "gossip", peer = %peer_id, ip = %ip, "Inbound address is blocked");
                    Metrics::inbound_connection_error("blocked_address").increment(1.0);
                }
                ConnectionError::SubnetBlocked { ip } => {
                    debug!(target: "gossip", peer = %peer_id, ip = %ip, "Inbound address is in a blocked subnet");
                    Metrics::inbound_connection_error("blocked_subnet").increment(1.0);
                }
                _ => {}
            }
            return Err(error);
        }

        Ok(())
    }

    fn list_protected_peers(&self) -> Vec<PeerId> {
        self.protected_peers.iter().copied().collect()
    }

    fn dialing(&mut self, addr: &Multiaddr) {
        if let Some(peer_id) = Self::peer_id_from_addr(addr) {
            self.current_dials.insert(peer_id, Instant::now());
        } else {
            warn!(target: "p2p", peer=?addr, "Failed to extract PeerId from Multiaddr when dialing");
        }
    }

    fn dialed(&mut self, addr: &Multiaddr) {
        let dial_info = self
            .dialed_peers
            .entry(addr.clone())
            .or_insert_with(|| DialInfo { num_dials: 0, last_dial: Instant::now() });

        // If the last dial was longer than the dial period, reset the number of dials.
        if dial_info.last_dial.elapsed() > self.config.dial_period {
            dial_info.num_dials = 0;
        }

        dial_info.num_dials += 1;
        dial_info.last_dial = Instant::now();
        trace!(target: "gossip", peer=?addr, count = dial_info.num_dials, "Dialed peer");
    }

    fn remove_dial(&mut self, peer_id: &PeerId) {
        self.current_dials.remove(peer_id);
    }

    fn pending_dials(&self) -> Vec<PeerId> {
        self.current_dials.keys().copied().collect()
    }

    fn expired_pending_dials(&self) -> Vec<(PeerId, Duration)> {
        self.current_dials
            .iter()
            .filter_map(|(peer_id, started_at)| {
                let elapsed = started_at.elapsed();
                (elapsed > self.config.pending_dial_timeout).then_some((*peer_id, elapsed))
            })
            .collect()
    }

    fn can_disconnect(&self, addr: &Multiaddr) -> bool {
        let Some(peer_id) = Self::peer_id_from_addr(addr) else {
            warn!(target: "p2p", peer=?addr, "Failed to extract PeerId from Multiaddr when checking disconnect");
            // If we cannot extract the PeerId, disconnection is allowed.
            return true;
        };
        // If the peer is protected, do not disconnect.
        !self.protected_peers.contains(&peer_id)
    }

    fn block_peer(&mut self, peer_id: &PeerId) {
        self.blocked_peers.insert(*peer_id);
        debug!(target: "gossip", peer=?peer_id, "Blocked peer");
    }

    fn unblock_peer(&mut self, peer_id: &PeerId) {
        self.blocked_peers.remove(peer_id);
        debug!(target: "gossip", peer=?peer_id, "Unblocked peer");
    }

    fn list_blocked_peers(&self) -> Vec<PeerId> {
        self.blocked_peers.iter().copied().collect()
    }

    fn block_addr(&mut self, ip: IpAddr) {
        let ip = ip.to_canonical();
        let mut gate = self.sockets.lock().expect("socket gate poisoned");
        gate.addresses.insert(ip);
        gate.disconnect(ip.into());
        debug!(target: "gossip", ?ip, "Blocked ip address");
    }

    fn unblock_addr(&mut self, ip: IpAddr) {
        let ip = ip.to_canonical();
        self.sockets.lock().expect("socket gate poisoned").addresses.remove(&ip);
        debug!(target: "gossip", ?ip, "Unblocked ip address");
    }

    fn list_blocked_addrs(&self) -> Vec<IpAddr> {
        self.sockets.lock().expect("socket gate poisoned").addresses.iter().copied().collect()
    }

    fn block_subnet(&mut self, subnet: IpNet) {
        let subnet = Self::canonical_subnet(subnet);
        let mut gate = self.sockets.lock().expect("socket gate poisoned");
        gate.subnets.insert(subnet);
        gate.disconnect(subnet);
        debug!(target: "gossip", ?subnet, "Blocked subnet");
    }

    fn unblock_subnet(&mut self, subnet: IpNet) {
        let subnet = Self::canonical_subnet(subnet);
        self.sockets.lock().expect("socket gate poisoned").subnets.remove(&subnet);
        debug!(target: "gossip", ?subnet, "Unblocked subnet");
    }

    fn list_blocked_subnets(&self) -> Vec<IpNet> {
        self.sockets.lock().expect("socket gate poisoned").subnets.iter().copied().collect()
    }

    fn protect_peer(&mut self, peer_id: PeerId) {
        self.protected_peers.insert(peer_id);
        debug!(target: "gossip", peer=?peer_id, "Protected peer");
    }

    fn unprotect_peer(&mut self, peer_id: PeerId) {
        self.protected_peers.remove(&peer_id);
        debug!(target: "gossip", peer=?peer_id, "Unprotected peer");
    }

    fn prune(&mut self) {
        let period = self.config.dial_period;
        let before = self.dialed_peers.len();
        self.dialed_peers.retain(|_, info| info.last_dial.elapsed() <= period);
        let removed = before - self.dialed_peers.len();
        if removed > 0 {
            trace!(
                target: "gossip",
                removed,
                retained = self.dialed_peers.len(),
                "pruned expired dialed_peers"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;

    #[test]
    fn test_check_ip_in_blocked_subnets_ipv4() {
        let mut gater = ConnectionGater::new(GaterConfig {
            peer_redialing: None,
            dial_period: Duration::from_secs(60 * 60),
            ..GaterConfig::default()
        });
        gater.block_subnet("192.168.1.0/24".parse().unwrap());
        gater.block_subnet("10.0.0.0/8".parse().unwrap());
        gater.block_subnet("172.16.0.0/16".parse().unwrap());

        // IP in blocked subnet
        assert!(gater.check_ip_in_blocked_subnets(&IpAddr::from_str("192.168.1.100").unwrap()));
        assert!(gater.check_ip_in_blocked_subnets(&IpAddr::from_str("10.0.0.5").unwrap()));
        assert!(gater.check_ip_in_blocked_subnets(&IpAddr::from_str("172.16.255.255").unwrap()));

        // IP not in any blocked subnet
        assert!(!gater.check_ip_in_blocked_subnets(&IpAddr::from_str("192.168.2.1").unwrap()));
        assert!(!gater.check_ip_in_blocked_subnets(&IpAddr::from_str("172.17.0.1").unwrap()));
        assert!(!gater.check_ip_in_blocked_subnets(&IpAddr::from_str("8.8.8.8").unwrap()));
    }

    #[test]
    fn test_connection_error_handling() {
        let mut gater = ConnectionGater::new(GaterConfig::default());

        // Test invalid multiaddr (missing peer ID)
        let invalid_addr = Multiaddr::from_str("/ip4/127.0.0.1/tcp/8080").unwrap();
        let result = gater.can_connect_outbound(&invalid_addr);
        assert!(matches!(result, Err(ConnectionError::InvalidMultiaddr { .. })));

        // Test with valid address
        let valid_addr = Multiaddr::from_str(
            "/ip4/127.0.0.1/tcp/8080/p2p/12D3KooWEyoppNCUx8Yx66oV9fJnriXwCcXwDDUA2kj6vnc6iDEp",
        )
        .unwrap();

        // First dial should succeed
        assert!(gater.can_connect_outbound(&valid_addr).is_ok());

        // Mark as dialing
        gater.dialing(&valid_addr);

        // Second dial should fail with AlreadyDialing
        let result = gater.can_connect_outbound(&valid_addr);
        assert!(matches!(result, Err(ConnectionError::AlreadyDialing { .. })));
    }

    #[test]
    fn only_outbound_connections_defer_dns_to_the_transport() {
        let mut gate = ConnectionGater::default();
        let peer = PeerId::random();
        for protocol in ["dns", "dns4", "dns6", "dnsaddr"] {
            let addr = format!("/{protocol}/example.com/tcp/9003/p2p/{peer}").parse().unwrap();
            assert!(gate.can_connect_outbound(&addr).is_ok());
            assert!(matches!(
                gate.can_connect_inbound(&peer, &addr),
                Err(ConnectionError::InvalidIpAddress { .. })
            ));
        }
    }

    #[test]
    fn test_dns_multiaddr_can_connect_outbound() {
        let mut gater = ConnectionGater::new(GaterConfig::default());

        // DNS4 multiaddr should be allowed to dial (IP checks skipped)
        let dns4_addr = Multiaddr::from_str(
            "/dns4/example.com/tcp/9003/p2p/12D3KooWEyoppNCUx8Yx66oV9fJnriXwCcXwDDUA2kj6vnc6iDEp",
        )
        .unwrap();
        assert!(gater.can_connect_outbound(&dns4_addr).is_ok());

        // Real-world DNS multiaddr format (like the one from the issue)
        let real_world_dns = Multiaddr::from_str(
            "/dns4/alfonso-0-opn-reth-a-rpc-1-p2p.primary.infra.dev.oplabs.cloud/tcp/9003/p2p/16Uiu2HAmUSo81N6iNQNKZCiqDAg5Mcmh9gwvPgKmKj1HH6qCR4Kq",
        )
        .unwrap();
        assert!(gater.can_connect_outbound(&real_world_dns).is_ok());

        // DNS multiaddr with blocked peer should still be blocked
        let peer_id = ConnectionGater::peer_id_from_addr(&dns4_addr).unwrap();
        gater.block_peer(&peer_id);
        assert!(gater.can_connect_outbound(&dns4_addr).is_err());
    }

    #[test]
    fn equivalent_subnets_share_one_block_and_unblock() {
        let mut gate = ConnectionGater::default();
        gate.block_subnet("::ffff:192.0.2.7/120".parse().unwrap());
        gate.block_subnet("192.0.2.99/24".parse().unwrap());
        assert_eq!(gate.list_blocked_subnets(), vec!["192.0.2.0/24".parse::<IpNet>().unwrap()]);
        assert!(gate.check_ip_in_blocked_subnets(&"::ffff:192.0.2.255".parse().unwrap()));
        assert!(!gate.check_ip_in_blocked_subnets(&"::ffff:192.0.3.0".parse().unwrap()));
        gate.unblock_subnet("192.0.2.0/24".parse().unwrap());
        assert!(gate.list_blocked_subnets().is_empty());
    }

    #[test]
    fn only_fully_mapped_prefixes_block_ipv4() {
        let mut gate = ConnectionGater::default();
        let ip = "203.0.113.1".parse().unwrap();
        gate.block_subnet("::ffff:192.0.2.7/95".parse().unwrap());
        gate.block_subnet("::/0".parse().unwrap());
        assert!(!gate.check_ip_in_blocked_subnets(&ip));
        gate.block_subnet("::ffff:192.0.2.7/96".parse().unwrap());
        assert!(gate.check_ip_in_blocked_subnets(&ip));
    }

    #[test]
    fn test_inbound_blocked_peer() {
        let mut gater = ConnectionGater::new(GaterConfig::default());
        let addr = Multiaddr::from_str("/ip4/127.0.0.1/tcp/9003").unwrap();
        let peer_id: PeerId =
            "12D3KooWEyoppNCUx8Yx66oV9fJnriXwCcXwDDUA2kj6vnc6iDEp".parse().unwrap();

        gater.block_peer(&peer_id);

        let result = gater.can_connect_inbound(&peer_id, &addr);
        assert!(matches!(result, Err(ConnectionError::PeerBlocked { .. })));
    }

    #[test]
    fn inbound_mapped_ipv4_matches_address_and_subnet_blocks() {
        let mut gater = ConnectionGater::default();
        let peer = PeerId::random();
        let mapped = "/ip6/::ffff:192.0.2.7/tcp/9003".parse().unwrap();
        let ip = "192.0.2.7".parse().unwrap();
        gater.block_addr(ip);
        assert!(matches!(
            gater.can_connect_inbound(&peer, &mapped),
            Err(ConnectionError::AddressBlocked { .. })
        ));
        gater.unblock_addr("::ffff:192.0.2.7".parse().unwrap());
        gater.block_subnet("192.0.2.0/24".parse().unwrap());
        assert!(matches!(
            gater.can_connect_inbound(&peer, &mapped),
            Err(ConnectionError::SubnetBlocked { .. })
        ));
        gater.unblock_subnet("::ffff:192.0.2.0/120".parse().unwrap());
        assert!(gater.can_connect_inbound(&peer, &mapped).is_ok());
    }

    #[test]
    fn test_inbound_blocked_address() {
        let mut gater = ConnectionGater::new(GaterConfig::default());
        let addr = Multiaddr::from_str("/ip4/127.0.0.1/tcp/9003").unwrap();
        let peer_id: PeerId =
            "12D3KooWEyoppNCUx8Yx66oV9fJnriXwCcXwDDUA2kj6vnc6iDEp".parse().unwrap();

        gater.block_addr(IpAddr::from_str("127.0.0.1").unwrap());

        let result = gater.can_connect_inbound(&peer_id, &addr);
        assert!(matches!(result, Err(ConnectionError::AddressBlocked { .. })));
    }

    #[test]
    fn test_inbound_blocked_subnet() {
        let mut gater = ConnectionGater::new(GaterConfig::default());
        let addr = Multiaddr::from_str("/ip4/127.0.0.1/tcp/9003").unwrap();
        let peer_id: PeerId =
            "12D3KooWEyoppNCUx8Yx66oV9fJnriXwCcXwDDUA2kj6vnc6iDEp".parse().unwrap();

        gater.block_subnet("127.0.0.0/8".parse().unwrap());

        let result = gater.can_connect_inbound(&peer_id, &addr);
        assert!(matches!(result, Err(ConnectionError::SubnetBlocked { .. })));
    }

    #[test]
    fn test_peer_redialing_none_disables_redials() {
        let mut gater = ConnectionGater::new(GaterConfig {
            peer_redialing: None,
            dial_period: Duration::from_secs(60 * 60),
            ..GaterConfig::default()
        });
        let addr = Multiaddr::from_str(
            "/ip4/127.0.0.1/tcp/8080/p2p/12D3KooWEyoppNCUx8Yx66oV9fJnriXwCcXwDDUA2kj6vnc6iDEp",
        )
        .unwrap();

        assert!(!gater.dial_threshold_reached(&addr));
        gater.dialed(&addr);
        assert!(gater.dial_threshold_reached(&addr));
    }

    #[test]
    fn test_peer_redialing_zero_allows_unlimited_redials() {
        let mut gater = ConnectionGater::new(GaterConfig {
            peer_redialing: Some(0),
            dial_period: Duration::from_secs(60 * 60),
            ..GaterConfig::default()
        });
        let addr = Multiaddr::from_str(
            "/ip4/127.0.0.1/tcp/8080/p2p/12D3KooWEyoppNCUx8Yx66oV9fJnriXwCcXwDDUA2kj6vnc6iDEp",
        )
        .unwrap();

        gater.dialed(&addr);
        gater.dialed(&addr);
        gater.dialed(&addr);
        assert!(!gater.dial_threshold_reached(&addr));
    }

    #[test]
    fn test_prune_removes_expired_dialed_peers() {
        let mut gater = ConnectionGater::new(GaterConfig {
            dial_period: Duration::from_millis(1),
            ..GaterConfig::default()
        });
        let addr = Multiaddr::from_str(
            "/ip4/127.0.0.1/tcp/8080/p2p/12D3KooWEyoppNCUx8Yx66oV9fJnriXwCcXwDDUA2kj6vnc6iDEp",
        )
        .unwrap();

        gater.dialed(&addr);
        assert_eq!(gater.dialed_peers.len(), 1);

        // Wait for dial_period to expire.
        std::thread::sleep(Duration::from_millis(5));

        gater.prune();
        assert_eq!(gater.dialed_peers.len(), 0, "expired entry should be pruned");
    }

    #[test]
    fn test_prune_retains_fresh_dialed_peers() {
        let mut gater = ConnectionGater::new(GaterConfig {
            dial_period: Duration::from_secs(3600),
            ..GaterConfig::default()
        });
        let addr = Multiaddr::from_str(
            "/ip4/127.0.0.1/tcp/8080/p2p/12D3KooWEyoppNCUx8Yx66oV9fJnriXwCcXwDDUA2kj6vnc6iDEp",
        )
        .unwrap();

        gater.dialed(&addr);
        gater.prune();
        assert_eq!(gater.dialed_peers.len(), 1, "fresh entry should not be pruned");
    }

    #[test]
    fn test_prune_drains_many_expired_entries() {
        let mut gater = ConnectionGater::new(GaterConfig {
            dial_period: Duration::from_millis(1),
            ..GaterConfig::default()
        });

        // Dial 50 unique addresses.
        for i in 0..50u8 {
            let addr = Multiaddr::from_str(&format!(
                "/ip4/10.0.0.{}/tcp/8080/p2p/{}",
                i,
                PeerId::random()
            ))
            .unwrap();
            gater.dialed(&addr);
        }
        assert_eq!(gater.dialed_peers.len(), 50);

        // Wait for dial_period to expire.
        std::thread::sleep(Duration::from_millis(5));

        gater.prune();
        assert_eq!(
            gater.dialed_peers.len(),
            0,
            "all expired dialed_peers entries should be pruned"
        );
    }

    /// Simulates the full lifecycle that the network actor's control loop exercises:
    /// dial → threshold reached → period expires → prune → peer is dialable again.
    #[test]
    fn test_prune_restores_dialability_after_expiry() {
        let mut gater = ConnectionGater::new(GaterConfig {
            peer_redialing: None,
            dial_period: Duration::from_millis(1),
            ..GaterConfig::default()
        });
        let addr = Multiaddr::from_str(
            "/ip4/127.0.0.1/tcp/8080/p2p/12D3KooWEyoppNCUx8Yx66oV9fJnriXwCcXwDDUA2kj6vnc6iDEp",
        )
        .unwrap();

        // First outbound check passes.
        assert!(gater.can_connect_outbound(&addr).is_ok());

        // Simulate successful dial.
        gater.dialing(&addr);
        gater.dialed(&addr);
        gater.remove_dial(&ConnectionGater::peer_id_from_addr(&addr).unwrap());

        // Threshold reached: second outbound check is rejected.
        assert!(
            matches!(
                gater.can_connect_outbound(&addr),
                Err(ConnectionError::ThresholdReached { .. })
            ),
            "dial should be rejected while threshold is reached and period has not expired"
        );

        // Wait for dial_period to expire, then prune.
        std::thread::sleep(Duration::from_millis(5));
        gater.prune();

        // After prune, the peer is dialable again.
        assert!(
            gater.can_connect_outbound(&addr).is_ok(),
            "dial should succeed after prune clears expired dialed_peers entry"
        );
        assert_eq!(gater.dialed_peers.len(), 0, "dialed_peers should be empty after prune");
    }

    #[test]
    fn test_expired_pending_dials_returns_only_timed_out_peers() {
        let mut gater = ConnectionGater::new(GaterConfig {
            pending_dial_timeout: Duration::from_millis(1),
            ..GaterConfig::default()
        });
        let expired_addr =
            Multiaddr::from_str(&format!("/ip4/127.0.0.1/tcp/8080/p2p/{}", PeerId::random()))
                .unwrap();
        let fresh_addr =
            Multiaddr::from_str(&format!("/ip4/127.0.0.2/tcp/8080/p2p/{}", PeerId::random()))
                .unwrap();
        let expired_peer_id = ConnectionGater::peer_id_from_addr(&expired_addr).unwrap();

        gater.dialing(&expired_addr);
        std::thread::sleep(Duration::from_millis(5));
        gater.dialing(&fresh_addr);

        let expired = gater.expired_pending_dials();

        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].0, expired_peer_id);
    }

    #[test]
    fn test_remove_dial_clears_pending_dial() {
        let mut gater = ConnectionGater::new(GaterConfig {
            pending_dial_timeout: Duration::from_millis(1),
            ..GaterConfig::default()
        });
        let addr =
            Multiaddr::from_str(&format!("/ip4/127.0.0.1/tcp/8080/p2p/{}", PeerId::random()))
                .unwrap();
        let peer_id = ConnectionGater::peer_id_from_addr(&addr).unwrap();

        gater.dialing(&addr);
        gater.remove_dial(&peer_id);
        std::thread::sleep(Duration::from_millis(5));

        assert!(gater.expired_pending_dials().is_empty());
    }
}
