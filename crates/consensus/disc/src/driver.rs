//! Discovery Module.

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
};

use backon::{ExponentialBuilder, RetryableWithContext};
use base_consensus_peers::{
    BootNode, BootNodes, BootStore, BootStoreFile, EnrValidation, PeerUtils,
};
use derive_more::Debug;
use discv5::{Config, Discv5, Enr, IpMode};
use enr::NodeId;
use libp2p::{Multiaddr, multiaddr::Protocol};
use tokio::{
    sync::mpsc::{Sender, channel, error::TrySendError},
    task::{Id as TaskId, JoinSet},
    time::{Duration, sleep},
};

use crate::{
    AdvertiseTcpPortError, Discv5Builder, Discv5Handler, HandlerRequest, LocalNode, Metrics,
};

/// Attempts to forward an ENR to the gossip service without spawning or parking on backpressure.
fn try_forward_enr(enr_sender: &Sender<Enr>, enr: Enr) -> bool {
    match enr_sender.try_send(enr) {
        Ok(()) => true,
        Err(TrySendError::Full(_)) => {
            Metrics::discovery_dropped("backpressure").increment(1.0);
            debug!(target: "discovery", "dropping enr because receiver is full");
            false
        }
        Err(TrySendError::Closed(_)) => {
            Metrics::discovery_dropped("closed").increment(1.0);
            debug!(target: "discovery", "dropping enr because receiver is closed");
            false
        }
    }
}

/// Default maximum number of concurrent `UnverifiableEnr` verification pings across all peers.
pub const MAX_IN_FLIGHT_VERIFICATION_PINGS: usize = 64;

/// Default maximum number of concurrent `UnverifiableEnr` verification pings per canonical peer IP.
pub const MAX_IN_FLIGHT_VERIFICATION_PINGS_PER_IP: usize = 4;

/// Tracks in-flight verification pings triggered by `discv5::Event::UnverifiableEnr` events.
///
/// Deduplicates by [`NodeId`] and bounds concurrency both per canonical peer IP and globally
/// so an unauthenticated sender cannot accumulate queued `discv5` requests and tasks behind a
/// kept-open `WHOAREYOU` challenge.
#[derive(Debug, Clone)]
pub struct VerificationPingLimiter {
    max_total: usize,
    max_per_ip: usize,
    in_flight_nodes: HashMap<NodeId, IpAddr>,
    in_flight_by_ip: HashMap<IpAddr, usize>,
}

impl Default for VerificationPingLimiter {
    fn default() -> Self {
        Self::new(MAX_IN_FLIGHT_VERIFICATION_PINGS, MAX_IN_FLIGHT_VERIFICATION_PINGS_PER_IP)
    }
}

impl VerificationPingLimiter {
    /// Creates a new [`VerificationPingLimiter`] with explicit global and per-IP caps.
    pub fn new(max_total: usize, max_per_ip: usize) -> Self {
        Self {
            max_total,
            max_per_ip,
            in_flight_nodes: HashMap::new(),
            in_flight_by_ip: HashMap::new(),
        }
    }

    /// Reserves a verification-ping slot for `node_id` at `ip`.
    ///
    /// Returns `false` if a ping for `node_id` is already in flight, or if either the global or
    /// per-IP concurrency cap would be exceeded.
    pub fn try_acquire(&mut self, node_id: NodeId, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        if self.in_flight_nodes.contains_key(&node_id)
            || self.in_flight_nodes.len() >= self.max_total
            || self.in_flight_by_ip.get(&ip).copied().unwrap_or(0) >= self.max_per_ip
        {
            return false;
        }
        self.in_flight_nodes.insert(node_id, ip);
        *self.in_flight_by_ip.entry(ip).or_insert(0) += 1;
        true
    }

    /// Releases the verification-ping slot held by `node_id`, removing empty per-IP entries.
    pub fn release(&mut self, node_id: &NodeId) {
        if let Some(ip) = self.in_flight_nodes.remove(node_id)
            && let Some(count) = self.in_flight_by_ip.get_mut(&ip)
        {
            *count -= 1;
            if *count == 0 {
                self.in_flight_by_ip.remove(&ip);
            }
        }
    }

    /// Returns the number of verification pings currently in flight.
    pub fn len(&self) -> usize {
        self.in_flight_nodes.len()
    }

    /// Returns `true` if no verification pings are currently in flight.
    pub fn is_empty(&self) -> bool {
        self.in_flight_nodes.is_empty()
    }
}

/// The [`Discv5Driver`] drives the discovery service.
///
/// Calling [`Discv5Driver::start`] spawns a new [`Discv5`]
/// discovery service in a new tokio task and returns a
/// [`Discv5Handler`].
///
/// Channels are used to communicate between the [`Discv5Handler`]
/// and the spawned task containing the [`Discv5`] service.
///
/// Message passing gives the driver exclusive access to the discovery service
/// while allowing other tasks to inspect the routing table and ban addresses.
#[derive(Debug)]
pub struct Discv5Driver {
    /// The [`Discv5`] discovery service.
    #[debug(skip)]
    pub disc: Discv5,
    /// The optional [`BootStoreFile`] to use for the bootstore.
    pub bootstore: Option<BootStoreFile>,
    /// Bootnodes used to bootstrap the discovery service.
    pub bootnodes: BootNodes,
    /// The chain ID of the network.
    pub chain_id: u64,
    /// The interval to discovery random nodes.
    pub interval: Duration,
    /// Whether to forward ENRs to the enr receiver on startup.
    pub forward: bool,
    /// The interval at which to store the ENRs in the bootstore.
    /// This is set to 60 seconds by default.
    pub store_interval: Duration,
    /// The frequency at which to remove random nodes from the discovery table.
    /// This is not enabled (`None`) by default.
    pub remove_interval: Option<Duration>,
}

impl Discv5Driver {
    /// Returns a new [`Discv5Builder`] instance.
    pub fn builder(
        local_node: LocalNode,
        chain_id: u64,
        discovery_config: Config,
    ) -> Discv5Builder {
        Discv5Builder::new(local_node, chain_id, discovery_config)
    }

    /// Instantiates a new [`Discv5Driver`].
    pub const fn new(
        disc: Discv5,
        interval: Duration,
        chain_id: u64,
        bootstore: Option<BootStoreFile>,
        bootnodes: BootNodes,
    ) -> Result<Self, std::io::Error> {
        Ok(Self {
            disc,
            chain_id,
            bootnodes,
            interval,
            forward: true,
            remove_interval: None,
            store_interval: Duration::from_secs(60),
            bootstore,
        })
    }

    /// Fills zero TCP ports without copying an arbitrary interface IP from `NewListenAddr`.
    pub fn advertise_gossip_tcp_port(&self, addr: &Multiaddr) -> Result<(), AdvertiseTcpPortError> {
        let enr = self.disc.local_enr();
        for (key, advertised) in [("tcp", enr.tcp4()), ("tcp6", enr.tcp6())] {
            if advertised == Some(0) {
                let port = addr
                    .iter()
                    .find_map(|protocol| match protocol {
                        Protocol::Tcp(port) => Some(port),
                        _ => None,
                    })
                    .ok_or_else(|| AdvertiseTcpPortError::MissingTcpPort(addr.clone()))?;
                self.disc.enr_insert(key, &port)?;
            }
        }
        Ok(())
    }

    /// Whether an unverifiable ENR can be pinged without contacting a different IP.
    ///
    /// Uses the same address-family selection as [`Discv5::send_ping`].
    pub fn should_verify_advertised_socket(
        ip_mode: IpMode,
        enr: &Enr,
        observed: SocketAddr,
    ) -> bool {
        ip_mode.get_contactable_addr(enr).is_some_and(|advertised| {
            advertised.ip().to_canonical() == observed.ip().to_canonical()
        })
    }

    /// Starts the inner [`Discv5`] service.
    async fn init(self) -> Result<Self, discv5::Error> {
        let (s, res) = {
            |mut v: Self| async {
                let res = v.disc.start().await;
                (v, res)
            }
        }
            .retry(ExponentialBuilder::default())
            .context(self)
            .notify(|err: &discv5::Error, dur: Duration| {
                warn!(target: "discovery", error = ?err, duration = ?dur, "Failed to start discovery service");
            })
            .await;
        res.map(|_| s)
    }

    /// Bootstraps the [`Discv5`] table with bootnodes.
    async fn bootstrap_peers(
        bootstore: Option<BootStoreFile>,
        bootnodes: BootNodes,
        chain_id: u64,
        disc: &Discv5,
    ) -> BootStore {
        // Note: if the bootstore file cannot be created, we use a default bootstore.
        let mut store = bootstore
            .map_or_else(BootStore::default, |bootstore| bootstore.try_into().unwrap_or_default());

        let initial_store_length = store.len();

        for bn in bootnodes.0.into_iter().chain(BootNodes::from_chain_id(chain_id).0) {
            let res = match bn {
                BootNode::Enr(enr) => Ok(enr),
                // libp2p and discv5 use different multiaddr versions but share the wire format.
                BootNode::Enode(enode) => disc.request_enr(enode.to_vec()).await,
            };

            let Ok(enr) = res else {
                debug!(target: "discovery::bootstrap", ?res, "Failed to add boot node ENR to discovery table");
                continue;
            };

            let validation = EnrValidation::validate(&enr, chain_id);
            if validation.is_invalid() {
                trace!(target: "discovery::bootstrap", enr = ?enr, validation = ?validation, "Ignoring Invalid Bootnode ENR");
                continue;
            }

            if let Err(e) = disc.add_enr(enr.clone()) {
                debug!(target: "discovery::bootstrap", error = ?e, "Failed to add enr");
                continue;
            }

            store.add_enr(enr);
        }

        let new_store_len = store.len();

        debug!(target: "discovery::bootstrap",
            added=%(new_store_len - initial_store_length),
            total=%new_store_len,
            "Added new ENRs to discv5 bootstore"
        );

        store
    }

    /// Spawns a new [`Discv5`] discovery service in a new tokio task.
    ///
    /// Returns a [`Discv5Handler`] to communicate with the spawned task.
    pub fn start(mut self) -> (Discv5Handler, tokio::sync::mpsc::Receiver<Enr>) {
        let chain_id = self.chain_id;
        let (req_sender, mut req_recv) = channel::<HandlerRequest>(1024);
        let (enr_sender, enr_recv) = channel::<Enr>(1024);

        tokio::spawn(async move {
            let remove = self.remove_interval.is_some();
            let remove_dur = self.remove_interval.unwrap_or(std::time::Duration::from_secs(600));
            let mut removal_interval = tokio::time::interval(remove_dur);
            let mut interval = tokio::time::interval(self.interval);
            let mut store_interval = tokio::time::interval(self.store_interval);
            let mut verification_limiter = VerificationPingLimiter::default();
            let mut verification_pings = JoinSet::<NodeId>::new();
            let mut verification_ping_tasks = HashMap::<TaskId, NodeId>::new();

            // Step 1: Start the discovery service.
            let Ok(s) = self.init().await else {
                error!(target: "discovery", "Failed to start discovery service");
                return;
            };
            self = s;
            trace!(target: "discovery", "Discv5 Initialized");

            // Step 2: Bootstrap the discovery table with bootnodes.
            let mut store =
                Self::bootstrap_peers(self.bootstore, self.bootnodes, chain_id, &self.disc).await;

            let enrs = self.disc.table_entries_enr();
            info!(target: "discovery", count = enrs.len(), "Discv5 Started");

            // Step 3: Forward ENRs in the bootstore to the enr receiver.
            if self.forward {
                for enr in store.valid_peers_with_chain_id(self.chain_id) {
                    try_forward_enr(&enr_sender, enr.clone());
                }
            }

            // Continuously attempt to start the event stream with a retry limit and shutdown
            // signal.
            let mut retries = 0;
            let max_retries = 10; // Maximum number of retries before giving up.
            let mut event_stream = loop {
                if retries >= max_retries {
                    error!(target: "discovery", "Exceeded maximum retries for event stream startup. Aborting...");
                    return; // Exit the task if the retry limit is reached.
                }
                match self.disc.event_stream().await {
                    Ok(event_stream) => {
                        break event_stream;
                    }
                    Err(e) => {
                        warn!(target: "discovery", error = ?e, "Failed to start event stream");
                        retries += 1;
                        sleep(Duration::from_secs(2)).await;
                        info!(target: "discovery", attempt = retries, max = max_retries, "Retrying event stream startup");
                    }
                }
            };

            // Step 4: Run the core driver loop.
            loop {
                tokio::select! {
                    msg = req_recv.recv() => {
                        match msg {
                            Some(msg) => match msg {
                                HandlerRequest::PeerCount(tx) => {
                                    let peers = self.disc.connected_peers();
                                    if let Err(e) = tx.send(peers) {
                                        warn!(target: "discovery", error = ?e, "Failed to send peer count");
                                    }
                                }
                                HandlerRequest::TableSize(tx) => {
                                    let size = self.disc.table_entries_id().len();
                                    if let Err(e) = tx.send(size) {
                                        warn!(target: "discovery", error = ?e, "Failed to send table size");
                                    }
                                }
                                HandlerRequest::LocalEnr(tx) => {
                                    let enr = self.disc.local_enr();
                                    if let Err(e) = tx.send(enr) {
                                        warn!(target: "discovery", error = ?e, "Failed to send local enr");
                                    }
                                }
                                HandlerRequest::TableEnrs(tx) => {
                                    let enrs = self.disc.table_entries_enr();
                                    if let Err(e) = tx.send(enrs) {
                                        warn!(target: "discovery", error = ?e, "Failed to send table enrs");
                                    }
                                },
                                HandlerRequest::TableInfos(tx) => {
                                    let infos = self.disc.table_entries();
                                    if let Err(e) = tx.send(infos) {
                                        warn!(target: "discovery", error = ?e, "Failed to send table infos");
                                    }
                                },
                                HandlerRequest::BanAddrs{addrs_to_ban, ban_duration} => {
                                    let enrs = self.disc.table_entries_enr();

                                    for enr in enrs {
                                        let Some(multi_addr) = PeerUtils::enr_to_multiaddr(&enr) else {
                                            continue;
                                        };

                                        if addrs_to_ban.contains(&multi_addr) {
                                            self.disc.ban_node(&enr.node_id(), Some(ban_duration));
                                        }
                                    }
                                },
                            }
                            None => {
                                info!(target: "discovery", "All discovery handlers dropped, stopping discovery driver");
                                break;
                            }
                        }
                    }
                    event = event_stream.recv() => {
                        let Some(event) = event else {
                            warn!(target: "discovery", "Discv5 event stream ended, stopping discovery driver");
                            break;
                        };
                        match event {
                            discv5::Event::Discovered(enr)
                                if EnrValidation::validate(&enr, chain_id).is_valid() =>
                            {
                                debug!(target: "discovery", enr = ?enr, "Valid ENR discovered, forwarding to swarm");
                                Metrics::discovery_event("discovered").increment(1.0);
                                if try_forward_enr(&enr_sender, enr.clone()) {
                                    store.add_enr(enr);
                                }
                            }
                            discv5::Event::SessionEstablished(enr, addr)
                                if EnrValidation::validate(&enr, chain_id).is_valid() =>
                            {
                                debug!(target: "discovery", addr = ?addr, enr = ?enr, "Session established with valid ENR, forwarding to swarm");
                                Metrics::discovery_event("session_established").increment(1.0);
                                if try_forward_enr(&enr_sender, enr.clone()) {
                                    store.add_enr(enr);
                                }
                            }
                            discv5::Event::UnverifiableEnr { enr, socket, .. }
                                if EnrValidation::validate(&enr, chain_id).is_valid() =>
                            {
                                debug!(target: "discovery", enr = ?enr, "Valid ENR discovered, forwarding to swarm");
                                Metrics::discovery_event("unverifiable_enr").increment(1.0);

                                // discv5 only adds a node to its table after a session whose source
                                // socket matches the node's ENR. Peers behind port-translating NAT
                                // (e.g. K8s pods exposed through a hostPort) fail that check on the
                                // sessions they start, so they are never handed out to other peers.
                                // Ping the advertised socket instead: if it answers, discv5 sets up a
                                // verified session and adds the node to the table.
                                if Self::should_verify_advertised_socket(self.disc.ip_mode(), &enr, socket) {
                                    let node_id = enr.node_id();
                                    if verification_limiter.try_acquire(node_id, socket.ip()) {
                                        let ping = self.disc.send_ping(enr.clone());
                                        let handle = verification_pings.spawn(async move {
                                            match ping.await {
                                                Ok(_) => {
                                                    debug!(target: "discovery", observed = %socket, "Unverifiable ENR answered ping at its advertised socket");
                                                    Metrics::discovery_event("unverifiable_enr_verified").increment(1.0);
                                                }
                                                Err(err) => {
                                                    debug!(target: "discovery", observed = %socket, error = ?err, "Unverifiable ENR did not answer ping at its advertised socket");
                                                }
                                            }
                                            node_id
                                        });
                                        verification_ping_tasks.insert(handle.id(), node_id);
                                    } else {
                                        debug!(
                                            target: "discovery",
                                            %node_id,
                                            observed = %socket,
                                            in_flight = verification_limiter.len(),
                                            "Skipping verification ping for unverifiable ENR: in-flight limit reached"
                                        );
                                    }
                                }

                                if try_forward_enr(&enr_sender, enr.clone()) {
                                    store.add_enr(enr);
                                }
                            }
                            _ => {}
                        }
                    }
                    Some(result) = verification_pings.join_next_with_id(), if !verification_pings.is_empty() => {
                        match result {
                            Ok((task_id, node_id)) => {
                                verification_ping_tasks.remove(&task_id);
                                verification_limiter.release(&node_id);
                            }
                            Err(err) => {
                                if let Some(node_id) = verification_ping_tasks.remove(&err.id()) {
                                    verification_limiter.release(&node_id);
                                }
                                warn!(target: "discovery", error = %err, "Verification ping task failed");
                            }
                        }
                    }
                    _ = interval.tick() => {
                        let id = NodeId::random();
                        trace!(target: "discovery", node_id = %id, "Finding random node");
                        Metrics::find_node_request().increment(1.0);
                        let fut = self.disc.find_node(id);
                        let enr_sender = enr_sender.clone();
                        tokio::spawn(async move {
                            match fut.await {
                                Ok(nodes) => {
                                    let enrs = nodes.into_iter().filter(|node| EnrValidation::validate(node, chain_id).is_valid());
                                    for enr in enrs {
                                        try_forward_enr(&enr_sender, enr);
                                    }
                                }
                                Err(err) => {
                                    info!(target: "discovery", error = ?err, "Failed to find node");
                                }
                            }
                        });
                    }
                    _ = store_interval.tick() => {
                        let start = std::time::Instant::now();
                        let enrs = self.disc.table_entries_enr();
                        store.merge(enrs);

                        if let Err(e) = store.sync() {
                            warn!(target: "discovery", error = ?e, "Failed to sync bootstore");
                        }

                        let elapsed = start.elapsed();
                        debug!(target: "discovery", elapsed = ?elapsed, "Bootstore ENRs stored");
                        Metrics::enr_store_time().record(elapsed.as_secs_f64());
                        Metrics::discovery_peer_count().set(self.disc.connected_peers() as f64);
                    }
                    _ = removal_interval.tick() => {
                        if remove {
                            let enrs = self.disc.table_entries_enr();
                            if enrs.len() > 20 {
                                let mut rng = rand::rng();
                                let index = rand::Rng::random_range(&mut rng, 0..enrs.len());
                                let enr = enrs[index].clone();
                                debug!(target: "removal", enr = ?enr, "Removing random ENR");
                                self.disc.remove_node(&enr.node_id());
                            }
                        }
                    }
                }
            }
        });

        (Discv5Handler::new(chain_id, req_sender), enr_recv)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
        time::Instant,
    };

    use base_common_chains::ChainConfig;
    use base_consensus_peers::{NodeRecord, PeerId};
    use discv5::{ConfigBuilder, NodeContact};
    use enr::{CombinedKey, CombinedPublicKey, EnrPublicKey};
    use tempfile::tempdir;
    use tokio::{net::UdpSocket, sync::mpsc};

    use super::*;
    use crate::LocalNode;

    fn test_enr() -> Enr {
        let key = CombinedKey::generate_secp256k1();
        Enr::builder().build(&key).expect("test enr should build")
    }

    #[test]
    fn try_forward_enr_succeeds_when_channel_has_capacity() {
        let (tx, mut rx) = mpsc::channel(1);
        let enr = test_enr();

        assert!(try_forward_enr(&tx, enr.clone()));

        assert_eq!(rx.try_recv().expect("enr should be forwarded"), enr);
    }

    #[test]
    fn try_forward_enr_drops_when_channel_is_full() {
        let (tx, _rx) = mpsc::channel(1);

        assert!(try_forward_enr(&tx, test_enr()));
        assert!(!try_forward_enr(&tx, test_enr()));
    }

    #[test]
    fn try_forward_enr_drops_when_channel_is_closed() {
        let (tx, rx) = mpsc::channel(1);
        drop(rx);

        assert!(!try_forward_enr(&tx, test_enr()));
    }

    #[test]
    fn gossip_fills_only_zero_tcp_ports_in_both_families() {
        let key = CombinedKey::generate_secp256k1();
        let enr = Enr::builder().tcp4(0).tcp6(0).udp6(9223).build(&key).unwrap();
        let config = ConfigBuilder::new(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)).into()).build();
        let disc = Discv5::new(enr, key, config).unwrap();
        let driver =
            Discv5Driver::new(disc, Duration::from_secs(5), 10, None, BootNodes::default())
                .unwrap();
        let addr = Multiaddr::from(Ipv4Addr::LOCALHOST);
        assert!(matches!(
            driver.advertise_gossip_tcp_port(&addr),
            Err(AdvertiseTcpPortError::MissingTcpPort(_))
        ));
        driver.advertise_gossip_tcp_port(&addr.with(Protocol::Tcp(12345))).unwrap();
        let enr = driver.disc.local_enr();
        assert_eq!((enr.tcp4(), enr.tcp6()), (Some(12345), Some(12345)));
        assert_eq!((enr.ip4(), enr.ip6(), enr.udp4(), enr.udp6()), (None, None, None, Some(9223)));
        driver.advertise_gossip_tcp_port(&"/ip6/::1/tcp/54321".parse().unwrap()).unwrap();
        assert_eq!(driver.disc.local_enr(), enr);
    }

    #[tokio::test]
    async fn test_online_discv5_driver() {
        let CombinedKey::Secp256k1(secret_key) = CombinedKey::generate_secp256k1() else {
            unreachable!()
        };

        let socket = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
        let discovery = Discv5Driver::builder(
            LocalNode::new(secret_key, IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0, 0),
            ChainConfig::sepolia().chain_id,
            ConfigBuilder::new(socket.into()).build(),
        )
        .build()
        .expect("Failed to build discovery service");
        let (handle, _) = discovery.start();
        assert_eq!(handle.chain_id, ChainConfig::sepolia().chain_id);
    }

    #[tokio::test]
    async fn test_online_discv5_driver_bootstrap_testnet() {
        // Use a test file to make sure bootstore
        // doesn't conflict with a local bootstore.
        let file = tempdir().unwrap();
        let file = file.path().join("bootstore.json");

        let socket = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
        let CombinedKey::Secp256k1(secret_key) = CombinedKey::generate_secp256k1() else {
            unreachable!()
        };
        let mut discovery = Discv5Driver::builder(
            LocalNode::new(secret_key, IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0, 0),
            ChainConfig::sepolia().chain_id,
            ConfigBuilder::new(socket.into()).build(),
        )
        .with_bootnodes(BootNodes::testnet())
        .build()
        .expect("Failed to build discovery service");
        discovery.bootstore = Some(BootStoreFile::Custom(file));

        discovery = discovery.init().await.expect("Failed to initialize discovery service");

        // There are no ENRs for Base Sepolia in the bootstore.
        // If an ENR is added, this check will fail.
        Discv5Driver::bootstrap_peers(
            discovery.bootstore,
            discovery.bootnodes,
            ChainConfig::sepolia().chain_id,
            &discovery.disc,
        )
        .await;
        let enrs = discovery.disc.table_entries_enr();
        assert!(enrs.len() >= 2, "Discovery table should have at least 2 ENRs");

        // Filter out testnet ENRs that are not valid.
        let testnet = BootNodes::testnet();
        let testnet: Vec<CombinedPublicKey> = testnet
            .iter()
            .filter_map(|node| match node {
                BootNode::Enr(enr) => {
                    if EnrValidation::validate(enr, ChainConfig::sepolia().chain_id).is_invalid() {
                        return None;
                    }
                    Some(enr.public_key())
                }
                BootNode::Enode(_) => {
                    let addr = node.to_multiaddr().unwrap().to_vec().try_into().unwrap();
                    let node_contact = NodeContact::try_from_multiaddr(addr).unwrap();
                    Some(node_contact.public_key())
                }
            })
            .collect();

        // `BootNodes::testnet()` returns CL bootnodes only — 2 raw ENRs.
        assert_eq!(testnet.len(), 2);

        // Those ENRs should be in the testnet bootnodes.
        for enr in &enrs {
            assert!(
                testnet.iter().any(|pub_key| pub_key == &enr.public_key()),
                "Discovery table does not contain testnet ENR: {enr:?}"
            );
        }
    }

    #[tokio::test]
    async fn test_online_discv5_driver_bootstrap_mainnet() {
        base_cli_utils::init_test_tracing();

        // Use a test file to make sure bootstore
        // doesn't conflict with a local bootstore.
        let file = tempdir().unwrap();
        let file = file.path().join("bootstore.json");

        // Filter out ENRs that are not valid.
        let mainnet = BootNodes::mainnet();
        let mainnet: Vec<CombinedPublicKey> = mainnet
            .iter()
            .filter_map(|node| match node {
                BootNode::Enr(enr) => {
                    if EnrValidation::validate(enr, ChainConfig::mainnet().chain_id).is_invalid() {
                        return None;
                    }
                    Some(enr.public_key())
                }
                BootNode::Enode(_) => {
                    let addr = node.to_multiaddr().unwrap().to_vec().try_into().unwrap();
                    let node_contact = NodeContact::try_from_multiaddr(addr).unwrap();
                    Some(node_contact.public_key())
                }
            })
            .collect();

        // `BootNodes::mainnet()` returns CL bootnodes only — 5 raw ENRs.
        assert_eq!(mainnet.len(), 5);

        let socket = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);

        let CombinedKey::Secp256k1(secret_key) = CombinedKey::generate_secp256k1() else {
            unreachable!()
        };

        let mut discovery = Discv5Driver::builder(
            LocalNode::new(secret_key, IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0, 0),
            ChainConfig::mainnet().chain_id,
            ConfigBuilder::new(socket.into()).build(),
        )
        .with_bootnodes(BootNodes::mainnet())
        .build()
        .expect("Failed to build discovery service");
        discovery.bootstore = Some(BootStoreFile::Custom(file));

        discovery = discovery.init().await.expect("Failed to initialize discovery service");

        // There are no Base mainnet ENRs in the bootstore.
        // If an ENR is added, this check will fail.
        Discv5Driver::bootstrap_peers(
            discovery.bootstore,
            discovery.bootnodes,
            ChainConfig::mainnet().chain_id,
            &discovery.disc,
        )
        .await;
        // All 5 CL ENRs are added directly without I/O — no liveness check needed.
        assert!(
            discovery.disc.table_entries_enr().len() >= 5,
            "Discovery table should have at least 5 ENRs"
        );

        // Those ENRs should be in the mainnet bootnodes.
        let disc_enrs = discovery.disc.table_entries_enr();
        for enr in disc_enrs {
            assert!(
                mainnet.iter().any(|pub_key| pub_key == &enr.public_key()),
                "Discovery table does not contain mainnet ENR: {enr:?}"
            );
        }
    }

    #[test]
    fn verifies_only_the_contactable_advertised_socket() {
        let key = CombinedKey::generate_secp256k1();
        let ipv4 = Ipv4Addr::new(192, 0, 2, 1);
        let ipv6: Ipv6Addr = "2001:db8::1".parse().unwrap();
        let dual = Enr::builder().ip4(ipv4).udp4(9000).ip6(ipv6).udp6(9001).build(&key).unwrap();
        let v4_only = Enr::builder().ip4(ipv4).udp4(9000).build(&key).unwrap();
        let v6_only = Enr::builder().ip6(ipv6).udp6(9001).build(&key).unwrap();
        let mapped = Enr::builder().ip6(ipv4.to_ipv6_mapped()).udp6(9001).build(&key).unwrap();
        let no_socket = test_enr();
        let observed_v4 = SocketAddr::from((ipv4, 5000));
        let observed_v6 = SocketAddr::from((ipv6, 5001));
        let observed_mapped = SocketAddr::from((ipv4.to_ipv6_mapped(), 5000));

        for (mode, enr, observed, expected) in [
            (IpMode::Ip4, &dual, observed_v4, true),
            (IpMode::Ip4, &dual, observed_v6, false),
            (IpMode::Ip6, &dual, observed_v4, false),
            (IpMode::Ip6, &dual, observed_v6, true),
            (IpMode::DualStack, &dual, observed_v4, false),
            (IpMode::DualStack, &dual, observed_v6, true),
            (IpMode::DualStack, &v4_only, observed_mapped, true),
            (IpMode::DualStack, &v6_only, observed_v6, true),
            (IpMode::Ip6, &v4_only, observed_v4, false),
            (IpMode::Ip4, &v6_only, observed_v6, false),
            (IpMode::Ip6, &mapped, observed_mapped, false),
            (IpMode::DualStack, &no_socket, observed_v4, false),
            (IpMode::Ip4, &dual, "198.51.100.1:5000".parse().unwrap(), false),
            (IpMode::Ip6, &dual, "[2001:db8::2]:5001".parse().unwrap(), false),
        ] {
            assert_eq!(
                Discv5Driver::should_verify_advertised_socket(mode, enr, observed),
                expected,
                "mode {mode:?}, observed {observed}, enr {enr:?}"
            );
        }
    }

    /// Reserves a free localhost UDP port.
    fn free_udp_port() -> u16 {
        std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap().port()
    }

    /// Forwards UDP like a K8s hostPort: datagrams sent to the returned address reach `target`
    /// and its replies leave from the returned address, while packets `target` sends on its own
    /// bypass the forwarder and leave from `target`'s socket.
    async fn spawn_port_forward(target: SocketAddr) -> SocketAddr {
        let public = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let inner = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let public_addr = public.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut inbound, mut outbound) = ([0u8; 2048], [0u8; 2048]);
            let mut client = None;
            loop {
                tokio::select! {
                    Ok((len, from)) = public.recv_from(&mut inbound) => {
                        client = Some(from);
                        let _ = inner.send_to(&inbound[..len], target).await;
                    }
                    Ok((len, _)) = inner.recv_from(&mut outbound) => {
                        if let Some(client) = client {
                            let _ = public.send_to(&outbound[..len], client).await;
                        }
                    }
                }
            }
        });
        public_addr
    }

    /// Starts a driver listening on `listen_port` whose ENR advertises `advertised_port`.
    fn start_driver(
        listen_port: u16,
        advertised_port: u16,
        bootnodes: BootNodes,
        bootstore: std::path::PathBuf,
    ) -> Discv5Handler {
        let CombinedKey::Secp256k1(secret_key) = CombinedKey::generate_secp256k1() else {
            unreachable!()
        };
        let localhost = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let listen = SocketAddr::new(localhost, listen_port);
        let (handle, _) = Discv5Driver::builder(
            LocalNode::new(secret_key, localhost, advertised_port, advertised_port),
            TEST_CHAIN_ID,
            ConfigBuilder::new(listen.into()).build(),
        )
        .with_bootnodes(bootnodes)
        .with_bootstore_file(Some(BootStoreFile::Custom(bootstore)))
        .with_interval(Duration::from_millis(500))
        .build()
        .expect("Failed to build discovery service")
        .start();
        handle
    }

    /// Chain ID with no hardcoded bootnodes, so the test never leaves localhost.
    const TEST_CHAIN_ID: u64 = 7_777_777;

    #[tokio::test]
    async fn bootstraps_signed_enr_from_unsigned_enode() {
        let dir = tempdir().unwrap();
        let port = free_udp_port();
        let bootnode = start_driver(port, port, BootNodes::default(), dir.path().join("boot.json"));
        let expected = tokio::time::timeout(Duration::from_secs(5), bootnode.local_enr())
            .await
            .unwrap()
            .unwrap();
        let enode = BootNode::from_unsigned(NodeRecord {
            address: Ipv4Addr::LOCALHOST.into(),
            udp_port: port,
            tcp_port: 30303,
            id: PeerId::from_slice(&expected.public_key().encode_uncompressed()),
        })
        .unwrap();

        let peer_port = free_udp_port();
        let peer = start_driver(
            peer_port,
            peer_port,
            BootNodes(vec![enode]),
            dir.path().join("peer.json"),
        );
        let table = tokio::time::timeout(Duration::from_secs(10), peer.table_enrs())
            .await
            .unwrap()
            .unwrap();
        assert!(table.contains(&expected));
    }

    #[tokio::test]
    async fn admits_peer_whose_packets_leave_from_a_translated_port() {
        let dir = tempdir().unwrap();

        // Observer, e.g. a bootnode, with a plain socket.
        let observer_port = free_udp_port();
        let observer = start_driver(
            observer_port,
            observer_port,
            BootNodes(vec![]),
            dir.path().join("a.json"),
        );
        let observer_enr = observer.local_enr().await.unwrap();

        // Peer behind a hostPort-style forward: it advertises the forwarded port, but the
        // sessions it starts come from its own listen port, so the observer cannot verify
        // its ENR from those sessions.
        let peer_port = free_udp_port();
        let forwarded =
            spawn_port_forward(SocketAddr::from((Ipv4Addr::LOCALHOST, peer_port))).await;
        let peer = start_driver(
            peer_port,
            forwarded.port(),
            BootNodes(vec![BootNode::Enr(observer_enr)]),
            dir.path().join("b.json"),
        );
        let peer_id = peer.local_enr().await.unwrap().node_id();

        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let table = observer.table_enrs().await.unwrap();
            if table.iter().any(|enr| enr.node_id() == peer_id) {
                break;
            }
            assert!(Instant::now() < deadline, "peer never entered the observer's table");
            sleep(Duration::from_millis(200)).await;
        }
    }

    #[test]
    fn verification_limiter_deduplicates_in_flight_node_and_releases() {
        let mut limiter = VerificationPingLimiter::new(4, 2);
        let node = NodeId::random();
        let ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));

        assert!(limiter.try_acquire(node, ip));
        assert!(!limiter.try_acquire(node, ip));
        assert_eq!(limiter.len(), 1);

        limiter.release(&node);
        assert!(limiter.is_empty());
        assert!(limiter.try_acquire(node, ip));
    }

    #[test]
    fn verification_limiter_enforces_per_ip_cap_across_canonical_forms() {
        let mut limiter = VerificationPingLimiter::new(10, 2);
        let ipv4 = Ipv4Addr::new(192, 0, 2, 10);
        let mapped_v6 = IpAddr::V6(ipv4.to_ipv6_mapped());
        let other_ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 11));

        let n1 = NodeId::random();
        let n2 = NodeId::random();
        let n3 = NodeId::random();
        let n4 = NodeId::random();

        assert!(limiter.try_acquire(n1, IpAddr::V4(ipv4)));
        assert!(limiter.try_acquire(n2, mapped_v6));
        assert!(!limiter.try_acquire(n3, IpAddr::V4(ipv4)));
        assert!(limiter.try_acquire(n4, other_ip));

        limiter.release(&n1);
        assert!(limiter.try_acquire(n3, mapped_v6));
    }

    #[test]
    fn verification_limiter_enforces_global_cap() {
        let mut limiter = VerificationPingLimiter::new(2, 4);
        let n1 = NodeId::random();
        let n2 = NodeId::random();
        let n3 = NodeId::random();

        assert!(limiter.try_acquire(n1, IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))));
        assert!(limiter.try_acquire(n2, IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2))));
        assert!(!limiter.try_acquire(n3, IpAddr::V4(Ipv4Addr::new(192, 0, 2, 3))));

        limiter.release(&n1);
        assert!(limiter.try_acquire(n3, IpAddr::V4(Ipv4Addr::new(192, 0, 2, 3))));
    }
}
