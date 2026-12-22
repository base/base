//! Consensus-layer gossipsub driver for Base.

use std::{
    collections::{HashMap, HashSet},
    num::NonZeroUsize,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use alloy_primitives::Address;
use base_common_genesis::RollupConfig;
use base_common_rpc_types_engine::NetworkPayloadEnvelope;
use base_consensus_peers::{EnrValidation, PeerMonitoring, PeerUtils};
use derive_more::Debug;
use discv5::Enr;
use futures::stream::StreamExt;
use libp2p::{
    Multiaddr, PeerId, Swarm, TransportError,
    core::Endpoint,
    gossipsub::{IdentTopic, MessageId},
    swarm::{
        ConnectionId, DialError, ListenError, SwarmEvent,
        dial_opts::{DialOpts, PeerCondition},
    },
};
use libp2p_identity::Keypair;
use lru::LruCache;
#[cfg(test)]
pub use tests::GossipPair;
use tokio::{
    sync::Mutex,
    time::{Instant as TokioInstant, sleep_until},
};

use crate::{
    Behaviour, BlockHandler, ConnectionError, ConnectionGate, ConnectionGater,
    ConnectionLimitsConfig, Direction, Event, GatedTcp, GossipDriverBuilder, Handler,
    HandlerEncodeError, Metrics, PublishError,
};

/// Configuration applied when constructing a [`GossipDriver`].
#[derive(Debug, Clone)]
pub struct GossipDriverConfig {
    /// Maximum number of peers to retain identify metadata for.
    pub max_identify_peerstore_peers: NonZeroUsize,
    /// Peer score monitoring config.
    pub peer_monitoring: Option<PeerMonitoring>,
    /// The configured libp2p connection limits enforced by the swarm.
    pub connection_limits_config: ConnectionLimitsConfig,
    /// Whether outbound TCP connections may reuse the listener port.
    pub reuse_listener_port: bool,
    /// Trusted peer addresses. Each must contain a `/p2p/<peer-id>` component.
    pub trusted_peers: Vec<Multiaddr>,
}

/// A driver for a [`Swarm`] instance.
///
/// Connects the swarm to the given [`Multiaddr`]
/// and handles events using the [`BlockHandler`].
#[derive(Debug)]
pub struct GossipDriver<G: ConnectionGate> {
    /// The [`Swarm`] instance.
    #[debug(skip)]
    pub swarm: Swarm<Behaviour>,
    /// A [`Multiaddr`] to listen on.
    pub addr: Multiaddr,
    /// The [`BlockHandler`].
    pub handler: BlockHandler,
    /// LRU cache of identify metadata keyed by [`PeerId`].
    pub peerstore: LruCache<PeerId, libp2p::identify::Info>,
    /// If set, the gossip layer will monitor peer scores and ban peers that are below a given
    /// threshold.
    pub peer_monitoring: Option<PeerMonitoring>,
    /// Tracks connection start time for peers
    pub peer_connection_start: HashMap<PeerId, Instant>,
    /// Tracks the libp2p connection direction for currently connected peers.
    pub peer_directions: HashMap<PeerId, Direction>,
    /// The connection gate.
    pub connection_gate: G,
    /// Original driver addresses awaiting a dial outcome, distinct from behaviour-initiated dials.
    dial_addresses: HashMap<ConnectionId, Multiaddr>,
    /// The configured libp2p connection limits enforced by the swarm.
    pub connection_limits_config: ConnectionLimitsConfig,
    /// Tracks ping times for peers.
    pub ping: Arc<Mutex<HashMap<PeerId, Duration>>>,
    /// Next check for obsolete block topics. Kept across polls so busy traffic
    /// or cancellation of `next` cannot indefinitely postpone retirement.
    pub next_topic_retirement: TokioInstant,
    /// Whether outbound TCP connections may reuse the listener port.
    pub reuse_listener_port: bool,
    /// Trusted peers: protected, exempt from connection limits, redialed while disconnected,
    /// and pinned as gossipsub explicit peers.
    pub trusted_peers: Vec<(PeerId, Multiaddr)>,
}

impl<G> GossipDriver<G>
where
    G: ConnectionGate,
{
    /// How often to reconcile subscriptions with the configured fork schedule.
    /// The handler enforces retirement before decoding even between checks.
    pub const TOPIC_RETIREMENT_INTERVAL: Duration = Duration::from_secs(5);

    /// Returns the [`GossipDriverBuilder`] that can be used to construct the [`GossipDriver`].
    pub const fn builder(
        rollup_config: RollupConfig,
        signer: Address,
        gossip_addr: Multiaddr,
        keypair: Keypair,
    ) -> GossipDriverBuilder {
        GossipDriverBuilder::new(rollup_config, signer, gossip_addr, keypair)
    }

    /// Creates a new [`GossipDriver`] instance.
    pub fn new(
        swarm: Swarm<Behaviour>,
        addr: Multiaddr,
        handler: BlockHandler,
        gate: G,
        config: GossipDriverConfig,
    ) -> Self {
        let local_peer_id = *swarm.local_peer_id();
        let trusted_peers = config
            .trusted_peers
            .into_iter()
            .filter_map(|addr| {
                let peer_id = ConnectionGater::peer_id_from_addr(&addr)?;
                (peer_id != local_peer_id).then_some((peer_id, addr))
            })
            .collect();
        let driver = Self {
            swarm,
            addr,
            handler,
            peerstore: LruCache::new(config.max_identify_peerstore_peers),
            peer_monitoring: config.peer_monitoring,
            peer_connection_start: Default::default(),
            peer_directions: Default::default(),
            connection_gate: gate,
            dial_addresses: HashMap::new(),
            connection_limits_config: config.connection_limits_config,
            ping: Arc::new(Mutex::new(Default::default())),
            next_topic_retirement: TokioInstant::now(),
            reuse_listener_port: config.reuse_listener_port,
            trusted_peers,
        };
        #[cfg(feature = "metrics")]
        driver.record_block_topic_metrics();
        driver
    }

    /// Publishes an unsafe block to gossip.
    ///
    /// ## Arguments
    ///
    /// * `topic_selector` - A function that selects the topic for the block. This is expected to be
    ///   a closure that takes the [`BlockHandler`] and returns the [`IdentTopic`] for the block.
    /// * `payload` - The payload to be published.
    ///
    /// ## Returns
    ///
    /// Returns the [`MessageId`] of the published message or a [`PublishError`]
    /// if the message could not be published.
    pub fn publish(
        &mut self,
        selector: impl FnOnce(&BlockHandler) -> IdentTopic,
        payload: Option<NetworkPayloadEnvelope>,
    ) -> Result<Option<MessageId>, PublishError> {
        let Some(payload) = payload else {
            return Ok(None);
        };
        let topic = selector(&self.handler);
        let topic_hash = topic.hash();
        // GossipSub can publish to unsubscribed topics. Do not let a retired
        // topic re-enter the publishing path, including after a clock rollback.
        // The handler's clock check additionally enforces the cutoff before
        // the next periodic sweep removes the subscription.
        if !self.swarm.behaviour().gossipsub.topics().any(|topic| *topic == topic_hash) {
            if let Some(version) = self.handler.topic_version(&topic_hash) {
                Metrics::block_topic_blocked_total(version, "outbound").increment(1);
            }
            return Err(HandlerEncodeError::UnknownTopic(topic_hash).into());
        }
        let block_number = payload.payload.block_number();
        let block_hash = payload.payload.block_hash();
        let data = self.handler.encode(topic, payload)?;
        let id = self.swarm.behaviour_mut().gossipsub.publish(topic_hash, data)?;
        self.handler.record_seen(block_number, block_hash);
        Metrics::unsafe_block_published().increment(1.0);
        Ok(Some(id))
    }

    /// Starts the libp2p swarm listening on the configured [`Multiaddr`].
    ///
    /// Waits for the swarm to start listen before returning and connecting to peers.
    pub async fn start(&mut self) -> Result<Multiaddr, TransportError<std::io::Error>> {
        match self.swarm.listen_on(self.addr.clone()) {
            Ok(id) => loop {
                if let SwarmEvent::NewListenAddr { address, listener_id } =
                    self.swarm.select_next_some().await
                    && id == listener_id
                {
                    info!(target: "gossip", address = %address, "Listening on address");

                    self.addr = address.clone();
                    self.init_trusted_peers();

                    return Ok(address);
                }
            },
            Err(err) => {
                error!(target: "gossip", address = %self.addr, error = %err, "Failed to listen on address");
                Err(err)
            }
        }
    }

    /// Protects a peer: the gater exempts it from redial limits, the score monitor never bans it,
    /// and the libp2p connection limits do not apply to it.
    pub fn protect_peer(&mut self, peer_id: PeerId) {
        self.connection_gate.protect_peer(peer_id);
        self.swarm.behaviour_mut().connection_limits.bypass_peer_id(&peer_id);
    }

    /// Reverses [`Self::protect_peer`].
    pub fn unprotect_peer(&mut self, peer_id: PeerId) {
        self.connection_gate.unprotect_peer(peer_id);
        self.swarm.behaviour_mut().connection_limits.remove_peer_id(&peer_id);
    }

    /// Protects and dials every trusted peer, then pins it as a gossipsub explicit peer.
    fn init_trusted_peers(&mut self) {
        for (peer_id, addr) in self.trusted_peers.clone() {
            self.protect_peer(peer_id);
            info!(target: "gossip", peer_id = %peer_id, addr = %addr, "Added trusted peer");
            self.connect_trusted_peer(peer_id, addr);
        }
    }

    /// Dial the configured address first so gossipsub skips its addressless peer ID dial
    /// while our dial is pending, even before Identify has learned any addresses.
    /// Returns whether the peer was pinned.
    pub fn connect_trusted_peer(&mut self, peer_id: PeerId, addr: Multiaddr) -> bool {
        if self.swarm.behaviour().blocked_peers().contains(&peer_id) {
            return false;
        }
        if !self.swarm.is_connected(&peer_id)
            && !self.connection_gate.is_dialing(&peer_id)
            && !self.dial_multiaddr(addr)
        {
            return false;
        }
        self.swarm.behaviour_mut().gossipsub.add_explicit_peer(&peer_id);
        true
    }

    /// Dials every trusted peer that is not connected.
    pub fn redial_trusted_peers(&mut self) {
        for (peer_id, addr) in self.trusted_peers.clone() {
            if !self.swarm.is_connected(&peer_id)
                && !self.connection_gate.is_dialing(&peer_id)
                && !self.swarm.behaviour().blocked_peers().contains(&peer_id)
            {
                debug!(target: "gossip", peer_id = %peer_id, "Redialing disconnected trusted peer");
                self.dial_multiaddr(addr);
            }
        }
    }

    /// Returns the local peer id.
    pub fn local_peer_id(&self) -> &libp2p::PeerId {
        self.swarm.local_peer_id()
    }

    /// Returns a mutable reference to the Swarm's behaviour.
    pub fn behaviour_mut(&mut self) -> &mut Behaviour {
        self.swarm.behaviour_mut()
    }

    /// Attempts to select the next event from the swarm, retiring obsolete block
    /// topics periodically even while the network is idle.
    pub async fn next(&mut self) -> Option<SwarmEvent<Event>> {
        loop {
            if TokioInstant::now() >= self.next_topic_retirement {
                let timestamp = SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                self.retire_block_topics(timestamp);
                self.next_topic_retirement = TokioInstant::now() + Self::TOPIC_RETIREMENT_INTERVAL;
            }

            tokio::select! {
                event = self.swarm.next() => return event,
                _ = sleep_until(self.next_topic_retirement) => {}
            }
        }
    }

    /// Unsubscribes obsolete block topics according to a local Unix timestamp.
    ///
    /// Returns the number of subscriptions removed. Future topics are retained
    /// and removed topics are not rejoined if the local clock moves backwards.
    pub fn retire_block_topics(&mut self, timestamp: u64) -> usize {
        let active_topics = self.handler.topics_at(timestamp);
        let mut retired = 0;
        for (version, topic) in [
            ("v1", &self.handler.blocks_v1_topic),
            ("v2", &self.handler.blocks_v2_topic),
            ("v3", &self.handler.blocks_v3_topic),
        ] {
            if !active_topics.contains(&topic.hash())
                && self.swarm.behaviour_mut().gossipsub.unsubscribe(topic)
            {
                info!(target: "gossip", topic = %topic, "Retired block gossip topic");
                Metrics::block_topic_retirements_total(version).increment(1);
                retired += 1;
            }
        }
        #[cfg(feature = "metrics")]
        self.record_block_topic_metrics();
        retired
    }

    /// Samples actual subscriptions and peer membership, including zeroes for retired topics.
    /// Called at startup and on every retirement check, even when the network is idle.
    #[cfg(feature = "metrics")]
    pub fn record_block_topic_metrics(&self) {
        let gossip = &self.swarm.behaviour().gossipsub;
        for (version, topic) in [
            ("v1", &self.handler.blocks_v1_topic),
            ("v2", &self.handler.blocks_v2_topic),
            ("v3", &self.handler.blocks_v3_topic),
            ("v4", &self.handler.blocks_v4_topic),
        ] {
            let hash = topic.hash();
            let subscribed = gossip.topics().any(|topic| *topic == hash);
            Metrics::block_topic_subscribed(version).set(u8::from(subscribed));
            Metrics::block_topic_mesh_peers(version).set(gossip.mesh_peers(&hash).count() as f64);
            let peers = gossip.all_peers().filter(|(_, topics)| topics.contains(&&hash)).count();
            Metrics::block_topic_peers(version).set(peers as f64);
        }
    }

    /// Returns the number of connected peers.
    pub fn connected_peers(&self) -> usize {
        self.swarm.connected_peers().count()
    }

    /// Aborts pending outbound dials that exceeded the connection gate timeout.
    ///
    /// Established peers are removed from pending bookkeeping but are not disconnected.
    pub fn clear_expired_pending_connections(&mut self) -> usize {
        let expired = self.connection_gate.expired_pending_dials();
        let mut cleared = 0;

        for (peer_id, age) in expired {
            if self.swarm.connected_peers().any(|connected| connected == &peer_id) {
                self.connection_gate.remove_dial(&peer_id);
                debug!(
                    target: "gossip",
                    peer_id = %peer_id,
                    pending_dial_age_seconds = age.as_secs_f64(),
                    "Cleared pending dial bookkeeping for connected peer"
                );
                cleared += 1;
                continue;
            }

            let _ = self.swarm.disconnect_peer_id(peer_id);
            self.connection_gate.remove_dial(&peer_id);
            debug!(
                target: "gossip",
                peer_id = %peer_id,
                pending_dial_age_seconds = age.as_secs_f64(),
                "Aborted expired pending outbound dial"
            );
            cleared += 1;
        }

        cleared
    }

    /// Dials the given [`Enr`].
    pub fn dial(&mut self, enr: Enr) {
        let validation = EnrValidation::validate(&enr, self.handler.rollup_config.l2_chain_id.id());
        if validation.is_invalid() {
            trace!(target: "gossip", chain_id = %self.handler.rollup_config.l2_chain_id.id(), validation = %validation, "Invalid Base ENR");
            return;
        }
        let Some(multiaddr) = PeerUtils::enr_to_multiaddr(&enr) else {
            debug!(target: "gossip", enr = ?enr, "Failed to extract tcp socket from enr");
            Metrics::dial_peer_error("invalid_enr").increment(1.0);
            return;
        };
        self.dial_multiaddr(multiaddr);
    }

    /// Returns whether the swarm started a dial for the given [`Multiaddr`].
    pub fn dial_multiaddr(&mut self, addr: Multiaddr) -> bool {
        // Check if we're allowed to dial the address.
        if let Err(connect_error) = self.connection_gate.can_connect_outbound(&addr) {
            debug!(target: "gossip", ?connect_error, "unable to dial peer");
            if let Some(reason) = connect_error.block_reason() {
                Metrics::record_block(Endpoint::Dialer, reason);
            }
            return false;
        }

        // Extract the peer ID from the address.
        let Some(peer_id) = ConnectionGater::peer_id_from_addr(&addr) else {
            warn!(target: "gossip", peer=?addr, "Failed to extract PeerId from Multiaddr");
            return false;
        };

        if self.swarm.connected_peers().any(|p| p == &peer_id) {
            debug!(target: "gossip", peer=?addr, "Already connected to peer, not dialing");
            Metrics::dial_peer_error("already_connected").increment(1.0);
            return false;
        }

        let dial_opts = DialOpts::peer_id(peer_id)
            .addresses(vec![addr.clone()])
            .condition(PeerCondition::DisconnectedAndNotDialing);
        let dial_opts = if self.reuse_listener_port {
            dial_opts.build()
        } else {
            dial_opts.allocate_new_port().build()
        };

        let connection_id = dial_opts.connection_id();
        match self.swarm.dial(dial_opts) {
            Ok(_) => {
                trace!(target: "gossip", peer=?addr, "Dialed peer");
                self.connection_gate.dialing(&addr);
                self.dial_addresses.insert(connection_id, addr);
                true
            }
            Err(e) => {
                if let Some(reason) = Self::dial_block_reason(&e) {
                    debug!(target: "gossip", %peer_id, %addr, reason, "Dial denied by block rule");
                    Metrics::record_block(Endpoint::Dialer, reason);
                } else {
                    error!(target: "gossip", error = ?e, "Failed to connect to peer");
                    Metrics::dial_peer_error("connection_error").increment(1.0);
                }
                false
            }
        }
    }

    fn dial_block_reason(error: &DialError) -> Option<&'static str> {
        match error {
            DialError::Denied { cause } => cause.downcast_ref::<ConnectionError>()?.block_reason(),
            DialError::Transport(errors) => {
                let mut reason = None;
                for (_, error) in errors {
                    reason = Some(GatedTcp::block_reason(error)?);
                }
                reason
            }
            _ => None,
        }
    }

    fn finish_dial(&mut self, connection_id: ConnectionId, blocked: bool) {
        // A DNS dial can be denied only after resolution. Charge only real attempts.
        if let Some(addr) = self.dial_addresses.remove(&connection_id)
            && !blocked
        {
            self.connection_gate.dialed(&addr);
            Metrics::dial_peer().increment(1.0);
        }
    }

    /// Aborts every outbound connection attempt currently tracked as pending.
    pub fn clear_pending_connections(&mut self) -> usize {
        let pending_dials = self.connection_gate.pending_dials();
        let count = pending_dials.len();

        for peer_id in pending_dials {
            let _ = self.swarm.disconnect_peer_id(peer_id);
            self.connection_gate.remove_dial(&peer_id);
        }

        if count > 0 {
            info!(
                target: "gossip",
                count,
                "Cleared pending outgoing connections"
            );
        }

        count
    }

    fn handle_gossip_event(&mut self, event: Event) -> Option<NetworkPayloadEnvelope> {
        match event {
            Event::Gossipsub(e) => return self.handle_gossipsub_event(*e),
            Event::Ping(libp2p::ping::Event { peer, result, .. }) => {
                trace!(target: "gossip", ?peer, ?result, "Ping received");

                // If the peer is connected to gossip, record the connection duration.
                if let Some(start_time) = self.peer_connection_start.get(&peer) {
                    let _ping_duration = start_time.elapsed();
                    Metrics::gossip_peer_connection_duration_seconds()
                        .record(_ping_duration.as_secs_f64());
                }

                // Record the peer score in the metrics if available.
                if let Some(_peer_score) = self.behaviour_mut().gossipsub.peer_score(&peer) {
                    Metrics::peer_scores().record(_peer_score);
                }

                let pings = Arc::clone(&self.ping);
                tokio::spawn(async move {
                    if let Ok(time) = result {
                        pings.lock().await.insert(peer, time);
                    }
                });
            }
            Event::Identify(e) => self.handle_identify_event(*e),
        };

        None
    }

    fn handle_identify_event(&mut self, event: libp2p::identify::Event) {
        match event {
            libp2p::identify::Event::Received { connection_id, peer_id, info } => {
                debug!(target: "gossip", ?connection_id, peer_id = %peer_id, ?info, "Received identify info from peer");
                self.prune_peerstore_for_new_peer(peer_id);
                self.peerstore.put(peer_id, info);
            }
            libp2p::identify::Event::Sent { connection_id, peer_id } => {
                debug!(target: "gossip", ?connection_id, peer_id = %peer_id, "Sent identify info to peer");
            }
            libp2p::identify::Event::Pushed { connection_id, peer_id, info } => {
                debug!(target: "gossip", ?connection_id, peer_id = %peer_id, ?info, "Pushed identify info to peer");
            }
            libp2p::identify::Event::Error { connection_id, peer_id, error } => {
                error!(target: "gossip", ?connection_id, peer_id = %peer_id, ?error, "Error raised while attempting to identify remote");
            }
        }
    }

    fn prune_peerstore_for_new_peer(&mut self, peer_id: PeerId) {
        if self.peerstore.contains(&peer_id) || self.peerstore.len() < self.peerstore.cap().get() {
            return;
        }

        let connected_peers = self.swarm.connected_peers().copied().collect::<HashSet<_>>();
        let peer_to_remove = peerstore_eviction_candidate(&self.peerstore, &connected_peers)
            .expect("peerstore is non-empty when at capacity");

        self.peerstore.pop(&peer_to_remove);

        // This is a cache-level cap, not Lighthouse's full peer lifecycle model. Lighthouse
        // keeps explicit connection state and evicts excess disconnected, untrusted peers; Base
        // currently only has identify metadata here, so prefer disconnected entries and bound
        // the cache until we model peer lifecycle state directly.
        debug!(
            target: "gossip",
            peer_id = %peer_to_remove,
            peerstore_size = self.peerstore.len(),
            peerstore_limit = self.peerstore.cap().get(),
            "Evicted identify info from peerstore"
        );
    }

    /// Handles a [`libp2p::gossipsub::Event`].
    fn handle_gossipsub_event(
        &mut self,
        event: libp2p::gossipsub::Event,
    ) -> Option<NetworkPayloadEnvelope> {
        match event {
            libp2p::gossipsub::Event::Message {
                propagation_source: src,
                message_id: id,
                message,
            } => {
                trace!(target: "gossip", topic = %message.topic, "Received message");
                Metrics::gossip_event("message").increment(1.0);
                // Subscription state makes retirement irreversible; the handler
                // checks the clock once, before decoding, between sweeps.
                if self.swarm.behaviour().gossipsub.topics().any(|topic| *topic == message.topic) {
                    let (status, payload) = self.handler.handle(message);
                    _ = self
                        .swarm
                        .behaviour_mut()
                        .gossipsub
                        .report_message_validation_result(&id, &src, status);
                    return payload;
                }
                if let Some(version) = self.handler.topic_version(&message.topic) {
                    Metrics::block_topic_blocked_total(version, "inbound").increment(1);
                }
            }
            libp2p::gossipsub::Event::Subscribed { peer_id, topic } => {
                trace!(target: "gossip", peer_id = %peer_id, topic = ?topic, "Peer subscribed");
                Metrics::gossip_event("subscribed").increment(1.0);
            }
            libp2p::gossipsub::Event::Unsubscribed { peer_id, topic } => {
                trace!(target: "gossip", peer_id = %peer_id, topic = ?topic, "Peer unsubscribed");
                Metrics::gossip_event("unsubscribed").increment(1.0);
            }
            libp2p::gossipsub::Event::SlowPeer { peer_id, failed_messages } => {
                debug!(
                    target: "gossip",
                    peer_id = %peer_id,
                    failed_messages = ?failed_messages,
                    "Slow peer"
                );
                Metrics::gossip_event("slow_peer").increment(1.0);
                if !self.connection_gate.is_protected(&peer_id) {
                    let _ = self.swarm.disconnect_peer_id(peer_id);
                }
            }
            libp2p::gossipsub::Event::GossipsubNotSupported { peer_id } => {
                trace!(target: "gossip", peer_id = %peer_id, "Peer does not support gossipsub");
                Metrics::gossip_event("not_supported").increment(1.0);
            }
        }
        None
    }

    /// Handles the [`SwarmEvent<Event>`].
    pub fn handle_event(&mut self, event: SwarmEvent<Event>) -> Option<NetworkPayloadEnvelope> {
        match event {
            SwarmEvent::Behaviour(behavior_event) => {
                return self.handle_gossip_event(behavior_event);
            }
            SwarmEvent::ConnectionEstablished { peer_id, connection_id, endpoint, .. } => {
                self.finish_dial(connection_id, false);
                self.connection_gate.remove_dial(&peer_id);

                // An address block may have deferred pinning at peer unblock. Gossipsub now
                // knows the connection, so restoring trust cannot queue an addressless dial.
                if self.trusted_peers.iter().any(|(id, _)| *id == peer_id)
                    && !self.swarm.behaviour().blocked_peers().contains(&peer_id)
                {
                    self.behaviour_mut().gossipsub.add_explicit_peer(&peer_id);
                }

                let peer_count = self.swarm.connected_peers().count();
                debug!(target: "gossip", peer_id = %peer_id, peer_count, "Connection established");
                Metrics::gossipsub_connection("connected").increment(1.0);
                Metrics::gossip_peer_count().set(peer_count as f64);

                self.peer_connection_start.insert(peer_id, Instant::now());
                let direction =
                    if endpoint.is_listener() { Direction::Inbound } else { Direction::Outbound };
                // Keep the first connection's direction for the peer's connected lifetime; the
                // entry is removed only when the last connection closes.
                self.peer_directions.entry(peer_id).or_insert(direction);
            }
            SwarmEvent::OutgoingConnectionError { peer_id, connection_id, error } => {
                debug!(target: "gossip", error = ?error, "Outgoing connection error");
                // Remove the peer from current_dials so it can be dialed again
                if let Some(peer_id) = peer_id {
                    self.connection_gate.remove_dial(&peer_id);
                }
                let reason = Self::dial_block_reason(&error);
                self.finish_dial(connection_id, reason.is_some());
                if let Some(reason) = reason {
                    Metrics::record_block(Endpoint::Dialer, reason);
                } else {
                    Metrics::gossipsub_connection("outgoing_error").increment(1.0);
                }
            }
            SwarmEvent::IncomingConnectionError {
                error, connection_id: _connection_id, ..
            } => {
                debug!(target: "gossip", error = ?error, "Incoming connection error");
                let reason = match &error {
                    ListenError::Denied { cause } => cause
                        .downcast_ref::<ConnectionError>()
                        .and_then(ConnectionError::block_reason),
                    ListenError::Transport(err) => GatedTcp::block_reason(err),
                    _ => None,
                };
                if let Some(reason) = reason {
                    Metrics::record_block(Endpoint::Listener, reason);
                } else {
                    Metrics::gossipsub_connection("incoming_error").increment(1.0);
                }
            }
            SwarmEvent::ConnectionClosed { peer_id, cause, num_established, .. } => {
                let peer_count = self.swarm.connected_peers().count();
                debug!(target: "gossip", ?peer_id, ?cause, peer_count, "Connection closed");
                Metrics::gossipsub_connection("closed").increment(1.0);
                Metrics::gossip_peer_count().set(peer_count as f64);

                // Record the total connection duration.
                if let Some(start_time) = self.peer_connection_start.remove(&peer_id) {
                    Metrics::gossip_peer_connection_duration_seconds()
                        .record(start_time.elapsed().as_secs_f64());
                }
                if num_established == 0 {
                    self.peer_directions.remove(&peer_id);
                }

                // Record the peer score in the metrics if available.
                if let Some(_peer_score) = self.behaviour_mut().gossipsub.peer_score(&peer_id) {
                    Metrics::peer_scores().record(_peer_score);
                }

                let pings = Arc::clone(&self.ping);
                tokio::spawn(async move {
                    pings.lock().await.remove(&peer_id);
                });

                // If the connection was initiated by us, remove the peer from the current dials
                // set so that we can dial it again.
                self.connection_gate.remove_dial(&peer_id);
            }
            SwarmEvent::NewListenAddr { listener_id, address } => {
                debug!(target: "gossip", reporter_id = ?listener_id, new_address = ?address, "New listen address");
            }
            SwarmEvent::Dialing { peer_id, connection_id } => {
                debug!(target: "gossip", ?peer_id, ?connection_id, "Dialing peer");
            }
            SwarmEvent::NewExternalAddrOfPeer { peer_id, address } => {
                debug!(target: "gossip", ?peer_id, ?address, "New external address of peer");
            }
            _ => {
                debug!(target: "gossip", ?event, "Ignoring non-behaviour in event handler");
            }
        };

        None
    }
}

fn peerstore_eviction_candidate<T>(
    peerstore: &LruCache<PeerId, T>,
    connected_peers: &HashSet<PeerId>,
) -> Option<PeerId> {
    peerstore
        .iter()
        .rev()
        .map(|(peer_id, _)| *peer_id)
        .find(|peer_id| !connected_peers.contains(peer_id))
        .or_else(|| peerstore.iter().next_back().map(|(peer_id, _)| *peer_id))
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "metrics")]
    use std::io;

    use alloy_chains::Chain;
    use alloy_eips::eip7685::EMPTY_REQUESTS_HASH;
    use alloy_primitives::{B256, Signature};
    use alloy_rpc_types_engine::{ExecutionPayloadV2, ExecutionPayloadV3};
    use base_common_genesis::UpgradeConfig;
    use base_common_rpc_types_engine::{BaseExecutionPayload, BaseExecutionPayloadV4, PayloadHash};
    use base_consensus_disc::Discv5Handler;
    use futures::{FutureExt, future::poll_fn};
    use libp2p::{
        SwarmBuilder,
        gossipsub::{
            AllowAllSubscriptionFilter, IdentityTransform, Message, MessageAcceptance,
            MessageAuthenticity,
        },
        multiaddr::Protocol,
        noise,
        swarm::{NetworkBehaviour, ToSwarm},
        tcp, yamux,
    };
    #[cfg(feature = "metrics")]
    use libp2p::{core::transport::timeout::TransportTimeoutError, dns};
    #[cfg(feature = "metrics")]
    use metrics_exporter_prometheus::PrometheusBuilder;

    use super::*;
    use crate::P2pRpcRequest;

    /// A real TCP gossip pair. The second peer retains its original subscriptions
    /// to model a node that has not implemented topic retirement yet.
    #[derive(std::fmt::Debug)]
    pub struct GossipPair {
        /// Peer running the production retirement loop.
        pub retiring: GossipDriver<ConnectionGater>,
        /// Peer retaining the subscriptions established at startup.
        pub legacy: GossipDriver<ConnectionGater>,
    }

    impl GossipPair {
        /// Drives both real swarms and fails if their connection closes.
        pub async fn poll(&mut self) -> Option<NetworkPayloadEnvelope> {
            tokio::select! {
                event = self.retiring.next() => {
                    let event = event.expect("retiring swarm remains open");
                    assert!(!matches!(event, SwarmEvent::ConnectionClosed { .. }), "{event:?}");
                    self.retiring.handle_event(event)
                }
                // Poll the swarm directly so this peer keeps advertising old topics.
                event = self.legacy.swarm.next() => {
                    let event = event.expect("legacy swarm remains open");
                    assert!(!matches!(event, SwarmEvent::ConnectionClosed { .. }), "{event:?}");
                    self.legacy.handle_event(event)
                }
            }
        }

        /// Publishes a fresh V4 payload and waits for its validated delivery.
        pub async fn publish_v4(&mut self) {
            let mut block = crate::v4_valid_block();
            block.header.requests_hash = Some(EMPTY_REQUESTS_HASH);
            let payload = BaseExecutionPayloadV4::from_v3_with_withdrawals_root(
                ExecutionPayloadV3::from_block_slow(&block),
                block.header.withdrawals_root.unwrap(),
            );
            let envelope = NetworkPayloadEnvelope {
                payload: BaseExecutionPayload::V4(payload),
                signature: Signature::test_signature(),
                payload_hash: PayloadHash(B256::ZERO),
                parent_beacon_block_root: block.header.parent_beacon_block_root,
            };
            let decoded =
                NetworkPayloadEnvelope::decode_v4(&envelope.encode_v4().unwrap()).unwrap();
            let signing_hash = decoded
                .payload_hash
                .signature_message(self.retiring.handler.rollup_config.l2_chain_id.id());
            let signer = decoded.signature.recover_address_from_prehash(&signing_hash).unwrap();
            let (_sender, receiver) = tokio::sync::watch::channel(signer);
            self.retiring.handler.signer_recv = receiver;
            let expected_hash = envelope.payload.block_hash();
            self.legacy.publish(|handler| handler.blocks_v4_topic.clone(), Some(envelope)).unwrap();
            loop {
                if let Some(received) = self.poll().await {
                    assert_eq!(received.payload.block_hash(), expected_hash);
                    break;
                }
            }
        }
    }

    #[tokio::test]
    async fn tcp_peer_observes_retirement_without_losing_v4_propagation() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut pair = GossipPair { retiring: test_driver(), legacy: test_driver() };
            let address = pair.retiring.start().await.unwrap();
            pair.legacy.start().await.unwrap();
            pair.legacy.swarm.dial(address).unwrap();
            let v3 = pair.retiring.handler.blocks_v3_topic.hash();
            let v4 = pair.retiring.handler.blocks_v4_topic.hash();

            // Both old and future topic meshes must actually form before retirement.
            while [&pair.retiring, &pair.legacy].iter().any(|driver| {
                let gossip = &driver.swarm.behaviour().gossipsub;
                gossip.mesh_peers(&v3).count() != 1 || gossip.mesh_peers(&v4).count() != 1
            }) {
                pair.poll().await;
            }

            // Activate Isthmus within its grace period, without a wall-clock sleep.
            let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();
            pair.retiring.handler.rollup_config.upgrades.isthmus_time = Some(now);
            pair.legacy.handler.rollup_config.upgrades.isthmus_time = Some(now);
            assert_eq!(pair.retiring.retire_block_topics(now + 59), 0);
            pair.publish_v4().await;

            // Advance the retirement action to the exact boundary. The legacy
            // peer must learn the unsubscribe over the wire, not by shared state.
            assert_eq!(pair.retiring.retire_block_topics(now + 60), 3);
            loop {
                if pair
                    .legacy
                    .swarm
                    .behaviour()
                    .gossipsub
                    .all_peers()
                    .any(|(peer, topics)| peer == pair.retiring.local_peer_id() && topics == [&v4])
                {
                    break;
                }
                pair.poll().await;
            }
            assert_eq!(pair.retiring.retire_block_topics(now), 0, "rollback must not rejoin");
            assert!(pair.retiring.swarm.is_connected(pair.legacy.local_peer_id()));
            assert_eq!(pair.retiring.swarm.behaviour().gossipsub.mesh_peers(&v4).count(), 1);
            assert_eq!(pair.legacy.swarm.behaviour().gossipsub.mesh_peers(&v4).count(), 1);
            pair.publish_v4().await;

            #[cfg(feature = "metrics")]
            {
                let recorder = PrometheusBuilder::new().build_recorder();
                metrics::with_local_recorder(&recorder, || {
                    pair.retiring.record_block_topic_metrics();
                });
                let output = recorder.handle().render();
                // A legacy peer still advertises V3, but is no longer in our V3 mesh.
                assert!(output.contains("base_node_block_topic_subscribed{version=\"v3\"} 0"));
                assert!(output.contains("base_node_block_topic_peers{version=\"v3\"} 1"));
                assert!(output.contains("base_node_block_topic_mesh_peers{version=\"v3\"} 0"));
                assert!(output.contains("base_node_block_topic_subscribed{version=\"v4\"} 1"));
                assert!(output.contains("base_node_block_topic_peers{version=\"v4\"} 1"));
                assert!(output.contains("base_node_block_topic_mesh_peers{version=\"v4\"} 1"));
            }
        })
        .await
        .expect("mesh formation, unsubscribe and V4 delivery must complete");
    }

    #[test]
    #[cfg(feature = "metrics")]
    fn topic_metrics_report_startup_retirement_and_rollback() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            let mut driver = test_driver();
            for version in ["v1", "v2", "v3", "v4"] {
                assert!(handle.render().contains(&format!(
                    "base_node_block_topic_subscribed{{version=\"{version}\"}} 1"
                )));
            }
            driver.handler.rollup_config.upgrades.isthmus_time = Some(100);
            driver.retire_block_topics(160);
            driver.retire_block_topics(160);
            driver.retire_block_topics(0);
            let output = handle.render();
            for version in ["v1", "v2", "v3"] {
                assert!(output.contains(&format!(
                    "base_node_block_topic_subscribed{{version=\"{version}\"}} 0"
                )));
                assert!(output.contains(&format!(
                    "base_node_block_topic_retirements_total{{version=\"{version}\"}} 1"
                )));
            }
            assert!(output.contains("base_node_block_topic_subscribed{version=\"v4\"} 1"));
            assert!(output.contains("base_node_block_topic_mesh_peers{version=\"v3\"} 0"));
            assert!(output.contains("base_node_block_topic_peers{version=\"v4\"} 0"));
        });
    }

    #[test]
    #[cfg(feature = "metrics")]
    fn startup_metrics_distinguish_skipped_topics_from_runtime_retirement() {
        let recorder = PrometheusBuilder::new().build_recorder();
        metrics::with_local_recorder(&recorder, || {
            let config = RollupConfig {
                upgrades: UpgradeConfig { isthmus_time: Some(0), ..Default::default() },
                ..Default::default()
            };
            let (_driver, _signer) = GossipDriver::<ConnectionGater>::builder(
                config,
                Address::ZERO,
                "/ip4/127.0.0.1/tcp/0".parse().unwrap(),
                Keypair::generate_secp256k1(),
            )
            .build()
            .unwrap();
        });
        let output = recorder.handle().render();
        for version in ["v1", "v2", "v3"] {
            assert!(
                output.contains(&format!(
                    "base_node_block_topic_subscribed{{version=\"{version}\"}} 0"
                ))
            );
        }
        assert!(output.contains("base_node_block_topic_subscribed{version=\"v4\"} 1"));
        assert!(!output.contains("base_node_block_topic_retirements_total"));
    }

    fn test_driver_builder() -> GossipDriverBuilder {
        let rollup_config = RollupConfig {
            l2_chain_id: Chain::base_mainnet(),
            block_time: 2,
            ..Default::default()
        };

        GossipDriver::<ConnectionGater>::builder(
            rollup_config,
            Address::repeat_byte(0x11),
            "/ip4/127.0.0.1/tcp/0".parse().unwrap(),
            Keypair::generate_secp256k1(),
        )
    }

    fn test_driver() -> GossipDriver<ConnectionGater> {
        test_driver_builder().build().unwrap().0
    }

    /// Drives both swarms until `done` holds.
    async fn drive_until(
        a: &mut GossipDriver<ConnectionGater>,
        b: &mut GossipDriver<ConnectionGater>,
        done: impl Fn(&GossipDriver<ConnectionGater>, &GossipDriver<ConnectionGater>) -> bool,
    ) {
        while !done(a, b) {
            tokio::select! {
                event = a.next() => { a.handle_event(event.expect("swarm remains open")); }
                event = b.next() => { b.handle_event(event.expect("swarm remains open")); }
            }
        }
    }

    /// Drives both swarms for `duration`.
    async fn drive_for(
        a: &mut GossipDriver<ConnectionGater>,
        b: &mut GossipDriver<ConnectionGater>,
        duration: Duration,
    ) {
        let deadline = sleep_until(TokioInstant::now() + duration);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => return,
                event = a.next() => { a.handle_event(event.expect("swarm remains open")); }
                event = b.next() => { b.handle_event(event.expect("swarm remains open")); }
            }
        }
    }

    #[rstest::rstest]
    #[case::peer(|id| P2pRpcRequest::BlockPeer { id }, true)]
    #[case::address(|_| P2pRpcRequest::BlockAddr { address: "::ffff:127.0.0.1".parse().unwrap() }, true)]
    #[case::subnet(|_| P2pRpcRequest::BlockSubnet { address: "127.0.0.0/24".parse().unwrap() }, false)]
    #[tokio::test]
    async fn rpc_block_disconnects_existing_connection(
        #[case] request: fn(PeerId) -> P2pRpcRequest,
        #[case] inbound: bool,
    ) {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut local = test_driver();
            let mut remote = test_driver();
            let local_id = *local.local_peer_id();
            let remote_id = *remote.local_peer_id();
            if inbound {
                remote.dial_multiaddr(local.start().await.unwrap().with(Protocol::P2p(local_id)));
            } else {
                local.dial_multiaddr(remote.start().await.unwrap().with(Protocol::P2p(remote_id)));
            }
            drive_until(&mut local, &mut remote, |a, b| {
                a.swarm.is_connected(&remote_id) && b.swarm.is_connected(&local_id)
            })
            .await;

            let disc =
                Discv5Handler::new(Chain::base_mainnet().id(), tokio::sync::mpsc::channel(1).0);
            P2pRpcRequest::BlockPeer { id: PeerId::random() }.handle(&mut local, Some(&disc));
            P2pRpcRequest::BlockAddr { address: "127.0.0.2".parse().unwrap() }
                .handle(&mut local, Some(&disc));
            P2pRpcRequest::BlockSubnet { address: "127.0.1.0/24".parse().unwrap() }
                .handle(&mut local, Some(&disc));
            drive_for(&mut local, &mut remote, Duration::from_millis(100)).await;
            assert!(local.swarm.is_connected(&remote_id));

            request(remote_id).handle(&mut local, Some(&disc));
            drive_until(&mut local, &mut remote, |a, b| {
                !a.swarm.is_connected(&remote_id) && !b.swarm.is_connected(&local_id)
            })
            .await;
        })
        .await
        .expect("RPC block must close the live connection");
    }

    #[tokio::test]
    async fn subnet_block_interrupts_pending_dns_handshake() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let peer = PeerId::random();
            let mut driver = test_driver();
            driver.dial_multiaddr(format!("/dns4/localhost/tcp/{port}/p2p/{peer}").parse().unwrap());

            // Wait for the first handshake bytes, then hold the socket open without replying.
            let _socket = tokio::select! {
                socket = async {
                    let (socket, _) = listener.accept().await.unwrap();
                    assert!(socket.peek(&mut [0]).await.unwrap() > 0);
                    socket
                } => socket,
                event = driver.next() => panic!("unexpected event before block: {event:?}"),
            };
            driver.block_subnet("127.0.0.0/24".parse().unwrap());
            let event = driver.next().await.unwrap();
            assert!(matches!(event, SwarmEvent::OutgoingConnectionError { peer_id: Some(id), .. } if id == peer));
            driver.handle_event(event);
            assert!(!driver.swarm.is_connected(&peer));
        }).await.expect("blocking the socket must wake the stalled handshake");
    }

    #[tokio::test]
    async fn peer_blocks_pause_only_configured_explicit_peer_retries() {
        let config = crate::default_config_builder()
            .heartbeat_initial_delay(Duration::from_millis(20))
            .heartbeat_interval(Duration::from_millis(20))
            .check_explicit_peers_ticks(1)
            .build()
            .unwrap();
        let trusted = PeerId::random();
        let control = PeerId::random();
        let protected = PeerId::random();
        let (mut driver, _signer) = GossipDriver::<ConnectionGater>::builder(
            RollupConfig::default(),
            Address::ZERO,
            "/ip4/127.0.0.1/tcp/0".parse().unwrap(),
            Keypair::generate_secp256k1(),
        )
        .with_config(config)
        .with_trusted_peers(
            [trusted, control]
                .into_iter()
                .map(|id| format!("/ip4/127.0.0.1/tcp/1/p2p/{id}").parse().unwrap())
                .collect(),
        )
        .build()
        .unwrap();
        driver.init_trusted_peers();
        driver.protect_peer(protected);
        let disc = Discv5Handler::new(Chain::base_mainnet().id(), tokio::sync::mpsc::channel(1).0);

        // Observe gossipsub's dial requests before the swarm can filter or execute them.
        let dials = |driver: &mut GossipDriver<ConnectionGater>| {
            let gossip = &mut driver.behaviour_mut().gossipsub;
            let mut ids = HashSet::new();
            while let Some(event) = poll_fn(|cx| gossip.poll(cx)).now_or_never() {
                if let ToSwarm::Dial { opts } = event {
                    ids.insert(opts.get_peer_id().unwrap());
                }
            }
            ids
        };
        for id in [trusted, protected] {
            P2pRpcRequest::BlockPeer { id }.handle(&mut driver, Some(&disc));
        }
        // Initialization already queued a dial for each configured peer.
        assert_eq!(dials(&mut driver), HashSet::from([trusted, control]));
        P2pRpcRequest::UnblockPeer { id: protected }.handle(&mut driver, Some(&disc));
        assert!(!driver.connection_gate.pending_dials().contains(&protected));
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut retries = HashSet::new();
            while !retries.contains(&control) {
                tokio::time::sleep(Duration::from_millis(10)).await;
                retries.extend(dials(&mut driver));
            }
            assert_eq!(retries, HashSet::from([control]));
        })
        .await
        .expect("the other trusted peer must still be retried");
        P2pRpcRequest::UnblockPeer { id: trusted }.handle(&mut driver, Some(&disc));
        assert!(dials(&mut driver).contains(&trusted));
    }

    #[rstest::rstest]
    #[case::address(false)]
    #[case::subnet(true)]
    #[tokio::test]
    async fn blocked_sources_leave_pending_slots_free(#[case] subnet: bool) {
        let mut driver = test_driver();
        if subnet {
            driver.block_subnet("192.0.2.0/24".parse().unwrap());
        } else {
            driver.block_addr("192.0.2.7".parse().unwrap());
        }
        let local = "/ip4/127.0.0.1/tcp/9003".parse().unwrap();
        let blocked = "/ip4/192.0.2.7/tcp/1234".parse().unwrap();
        let allowed = "/ip4/192.0.3.7/tcp/1234".parse().unwrap();
        let mut admit = |id, remote: &Multiaddr| {
            driver.behaviour_mut().handle_pending_inbound_connection(
                ConnectionId::new_unchecked(id),
                &local,
                remote,
            )
        };
        let limit = crate::DEFAULT_MAX_PENDING_INCOMING_CONNECTIONS as usize;
        let accepted = (0..limit).filter(|id| admit(*id, &blocked).is_ok()).count();
        assert!(
            admit(limit, &allowed).is_ok(),
            "{accepted} blocked handshakes consumed pending slots"
        );
        assert_eq!(accepted, 0);
        for id in 1..limit {
            admit(limit + id, &allowed).unwrap();
        }
        // Even when the cap is full a blocked source must report the policy denial.
        let denial = admit(2 * limit, &blocked).unwrap_err();
        assert!(denial.downcast_ref::<ConnectionError>().is_some());
        assert!(admit(2 * limit + 1, &allowed).is_err());
    }

    #[rstest::rstest]
    #[case::trusted(true)]
    #[case::manual(false)]
    #[tokio::test]
    async fn consecutive_peer_rpcs_preserve_fresh_or_pending_dial(
        #[case] trusted: bool,
        #[values(false, true)] already_dialing: bool,
    ) {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut local = test_driver();
            let mut remote = test_driver();
            let id = *remote.local_peer_id();
            let address = remote.start().await.unwrap().with(Protocol::P2p(id));
            if trusted {
                // An earlier configured address can still be blocked at peer unblock.
                let blocked = format!("/ip4/192.0.2.1/tcp/9003/p2p/{id}").parse().unwrap();
                local.block_addr("192.0.2.1".parse().unwrap());
                local.trusted_peers = vec![(id, blocked), (id, address.clone())];
                local.protect_peer(id);
            }
            if already_dialing {
                assert!(local.dial_multiaddr(address.clone()));
            }
            let disc =
                Discv5Handler::new(Chain::base_mainnet().id(), tokio::sync::mpsc::channel(1).0);
            P2pRpcRequest::BlockPeer { id }.handle(&mut local, Some(&disc));
            P2pRpcRequest::UnblockPeer { id }.handle(&mut local, Some(&disc));
            if !trusted {
                P2pRpcRequest::ConnectPeer { address }.handle(&mut local, Some(&disc));
            }
            drive_until(&mut local, &mut remote, |a, _| {
                !a.connection_gate.current_dials.contains_key(&id)
            })
            .await;
            assert!(local.swarm.is_connected(&id));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn consecutive_peer_rpcs_keep_established_trusted_connection() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut local = test_driver();
            let mut remote = test_driver();
            let id = *remote.local_peer_id();
            let address = remote.start().await.unwrap().with(Protocol::P2p(id));
            local.trusted_peers = vec![(id, address)];
            local.init_trusted_peers();
            drive_until(&mut local, &mut remote, |a, _| a.swarm.is_connected(&id)).await;
            local.block_peer(id);
            local.unblock_peer(id);
            drive_for(&mut local, &mut remote, Duration::from_millis(150)).await;
            assert!(local.swarm.is_connected(&id));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn pending_and_direct_swarm_dials_recheck_blocked_trusted_peer() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut local = test_driver();
            let mut remote = test_driver();
            let peer = *remote.local_peer_id();
            let addr = remote.start().await.unwrap().with(Protocol::P2p(peer));
            local.trusted_peers = vec![(peer, addr.clone())];
            local.init_trusted_peers();
            let disc =
                Discv5Handler::new(Chain::base_mainnet().id(), tokio::sync::mpsc::channel(1).0);
            P2pRpcRequest::BlockPeer { id: peer }.handle(&mut local, Some(&disc));
            // libp2p cancels pending dials with a known peer ID on disconnect.
            drive_until(&mut local, &mut remote, |a, _| {
                !a.connection_gate.current_dials.contains_key(&peer) && !a.swarm.is_connected(&peer)
            })
            .await;
            // A direct swarm dial bypasses the driver's dial checks.
            assert!(matches!(local.swarm.dial(addr), Err(DialError::Denied { .. })));
            // Identify has never learned this peer's address. No periodic redial runs here.
            P2pRpcRequest::UnblockPeer { id: peer }.handle(&mut local, Some(&disc));
            assert_eq!(local.connection_gate.pending_dials(), vec![peer]);
            drive_until(&mut local, &mut remote, |a, _| a.swarm.is_connected(&peer)).await;
            drive_for(&mut local, &mut remote, Duration::from_millis(100)).await;
            assert!(local.swarm.is_connected(&peer));
        })
        .await
        .expect("blocked trusted peer must stay disconnected until unblocked");
    }

    #[rstest::rstest]
    #[case::inbound(true)]
    #[case::unknown_outbound(false)]
    #[tokio::test]
    async fn blocked_identity_is_denied_before_swarm_admission(#[case] inbound: bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut local = test_driver();
            let mut remote = test_driver();
            let peer = *remote.local_peer_id();
            let disc = Discv5Handler::new(Chain::base_mainnet().id(), tokio::sync::mpsc::channel(1).0);
            P2pRpcRequest::BlockPeer { id: peer }.handle(&mut local, Some(&disc));
            // Omit /p2p so the peer identity is only available after Noise.
            if inbound {
                remote.swarm.dial(local.start().await.unwrap()).unwrap();
            } else {
                local.swarm.dial(remote.start().await.unwrap()).unwrap();
            }
            loop {
                tokio::select! {
                    event = local.next() => {
                        let event = event.unwrap();
                        assert!(!local.swarm.is_connected(&peer), "{event:?}");
                        let denied = matches!(&event,
                            SwarmEvent::IncomingConnectionError { error: ListenError::Denied { cause }, .. } |
                            SwarmEvent::OutgoingConnectionError { error: DialError::Denied { cause }, .. }
                            if matches!(cause.downcast_ref::<ConnectionError>(), Some(ConnectionError::PeerBlocked { peer_id }) if *peer_id == peer));
                        local.handle_event(event);
                        if denied { break; }
                    }
                    event = remote.next() => { remote.handle_event(event.unwrap()); }
                }
            }
        }).await.expect("blocked identity must be denied during admission");
    }

    #[rstest::rstest]
    #[case::direct("ip4/127.0.0.1")]
    #[case::dns("dns4/localhost")]
    #[tokio::test]
    async fn blocked_dials_preserve_the_first_attempt_after_unblock(#[case] host: &str) {
        let mut local = test_driver();
        let mut remote = test_driver();
        let id = *remote.local_peer_id();
        let addr: Multiaddr = remote
            .start()
            .await
            .unwrap()
            .with(Protocol::P2p(id))
            .to_string()
            .replace("ip4/127.0.0.1", host)
            .parse()
            .unwrap();
        let ip = "127.0.0.1".parse().unwrap();
        #[cfg(feature = "metrics")]
        let recorder = PrometheusBuilder::new().build_recorder();
        #[cfg(feature = "metrics")]
        let _guard = metrics::set_default_local_recorder(&recorder);
        tokio::time::timeout(Duration::from_secs(5), async {
            local.block_addr(ip);
            local.dial_multiaddr(addr.clone());
            drive_until(&mut local, &mut remote, |a, _| !a.connection_gate.is_dialing(&id)).await;
            assert!(!local.swarm.is_connected(&id));
            assert!(!local.connection_gate.dial_threshold_reached(&addr));
            #[cfg(feature = "metrics")]
            {
                let output = recorder.handle().render();
                assert_eq!(connection_count(&output, "blocked_outbound"), 1);
                assert_eq!(connection_count(&output, "outgoing_error"), 0);
                assert!(output.contains("base_node_dial_peer_error{type=\"blocked_address\"} 1"));
                assert!(!output.contains("base_node_dial_peer 1"));
            }
            local.unblock_addr(ip);
            assert!(local.dial_multiaddr(addr.clone()));
            drive_until(&mut local, &mut remote, |a, _| a.swarm.is_connected(&id)).await;
            assert!(local.connection_gate.dial_threshold_reached(&addr));
            #[cfg(feature = "metrics")]
            assert!(recorder.handle().render().contains("base_node_dial_peer 1"));
        })
        .await
        .expect("unblocking must permit immediate redial without protection");
    }

    #[rstest::rstest]
    #[case::trusted_address(true, false)]
    #[case::trusted_subnet(true, true)]
    #[case::protected_only(false, false)]
    #[tokio::test]
    async fn inbound_reconnect_before_redial_restores_only_configured_trust(
        #[case] trusted: bool,
        #[case] subnet: bool,
    ) {
        tokio::time::timeout(Duration::from_secs(10), async {
            let heartbeat = Duration::from_millis(20);
            let config = crate::default_config_builder()
                .heartbeat_initial_delay(heartbeat)
                .heartbeat_interval(heartbeat)
                .build()
                .unwrap();
            let mut local = test_driver_builder().with_config(config.clone()).build().unwrap().0;
            let mut remote = test_driver_builder().with_config(config).build().unwrap().0;
            let id = *remote.local_peer_id();
            let local_id = *local.local_peer_id();
            let local_addr = local.start().await.unwrap().with(Protocol::P2p(local_id));
            let remote_addr = remote.start().await.unwrap().with(Protocol::P2p(id));
            remote.reuse_listener_port = false;
            if trusted {
                local.trusted_peers = vec![(id, remote_addr)];
                local.init_trusted_peers();
            } else {
                local.protect_peer(id);
                local.dial_multiaddr(remote_addr);
            }
            drive_until(&mut local, &mut remote, |a, b| {
                a.swarm.is_connected(&id) && b.swarm.is_connected(&local_id)
            })
            .await;

            let ip = "127.0.0.1".parse().unwrap();
            let net = "127.0.0.0/24".parse().unwrap();
            local.block_peer(id);
            if subnet {
                local.block_subnet(net);
            } else {
                local.block_addr(ip);
            }
            drive_until(&mut local, &mut remote, |a, b| {
                !a.swarm.is_connected(&id) && !b.swarm.is_connected(&local_id)
            })
            .await;
            local.unblock_peer(id);
            assert!(!local.connection_gate.is_dialing(&id));
            if subnet {
                local.unblock_subnet(net);
            } else {
                local.unblock_addr(ip);
            }
            // Only the remote dials. No periodic trusted redial runs before or after admission.
            assert!(remote.dial_multiaddr(local_addr));
            let topic = local.handler.blocks_v4_topic.hash();
            drive_until(&mut local, &mut remote, |a, _| {
                a.swarm
                    .behaviour()
                    .gossipsub
                    .all_peers()
                    .any(|(p, topics)| p == &id && topics.contains(&&topic))
            })
            .await;
            drive_for(&mut local, &mut remote, heartbeat * 6).await;
            assert!(local.swarm.is_connected(&id));
            assert_eq!(
                local.swarm.behaviour().gossipsub.mesh_peers(&topic).any(|p| p == &id),
                !trusted
            );
        })
        .await
        .expect("inbound reconnect should exchange subscriptions");
    }

    #[tokio::test]
    async fn trusted_unblock_waits_for_direct_address_before_pinning() {
        let mut driver = test_driver();
        let id = PeerId::random();
        let address = format!("/ip4/127.0.0.1/tcp/9003/p2p/{id}").parse().unwrap();
        driver.trusted_peers = vec![(id, address)];
        driver.protect_peer(id);
        let ip = "127.0.0.1".parse().unwrap();
        driver.block_addr(ip);
        driver.block_peer(id);
        driver.unblock_peer(id);
        assert!(!driver.connection_gate.is_dialing(&id));
        let assert_no_addressless_dial = |driver: &mut GossipDriver<ConnectionGater>| {
            let gossip = &mut driver.behaviour_mut().gossipsub;
            while let Some(event) = poll_fn(|cx| gossip.poll(cx)).now_or_never() {
                assert!(!matches!(event, ToSwarm::Dial { .. }), "unexpected addressless dial");
            }
        };
        assert_no_addressless_dial(&mut driver);
        driver.unblock_addr(ip);
        driver.redial_trusted_peers();
        assert!(driver.connection_gate.is_dialing(&id));
        driver.redial_trusted_peers();
        assert_no_addressless_dial(&mut driver);
    }

    #[rstest::rstest]
    #[case::address(false)]
    #[case::subnet(true)]
    #[tokio::test]
    async fn trusted_dns_retry_is_rejected_before_tcp_connect(
        #[case] subnet: bool,
        #[values(false, true)] unblock: bool,
    ) {
        #[cfg(feature = "metrics")]
        let recorder = PrometheusBuilder::new().build_recorder();
        #[cfg(feature = "metrics")]
        let _guard = metrics::set_default_local_recorder(&recorder);
        let mut driver = test_driver();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let peer = PeerId::random();
        let dns = format!("/dns4/localhost/tcp/{port}/p2p/{peer}").parse().unwrap();
        driver.trusted_peers = vec![(peer, dns)];
        driver.protect_peer(peer);
        if subnet {
            driver.block_subnet("::ffff:127.0.0.7/120".parse().unwrap());
        } else {
            driver.block_addr("127.0.0.1".parse().unwrap());
        }
        let disc = Discv5Handler::new(Chain::base_mainnet().id(), tokio::sync::mpsc::channel(1).0);
        if unblock {
            P2pRpcRequest::BlockPeer { id: peer }.handle(&mut driver, Some(&disc));
            P2pRpcRequest::UnblockPeer { id: peer }.handle(&mut driver, Some(&disc));
        } else {
            driver.redial_trusted_peers();
        }
        assert_eq!(driver.connection_gate.pending_dials(), vec![peer]);
        tokio::select! {
            biased;
            result = listener.accept() => panic!("blocked dial reached TCP: {result:?}"),
            event = driver.next() => {
                let event = event.unwrap();
                assert!(matches!(event, SwarmEvent::OutgoingConnectionError { peer_id: Some(id), .. } if id == peer));
                driver.handle_event(event);
            }
            _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("expected dial rejection"),
        }
        assert!(listener.accept().now_or_never().is_none());
        // The first dial is no longer pending, so deduplication cannot hide another attempt.
        P2pRpcRequest::UnblockPeer { id: peer }.handle(&mut driver, Some(&disc));
        assert!(driver.connection_gate.pending_dials().is_empty());
        assert!(driver.next().now_or_never().is_none());
        #[cfg(feature = "metrics")]
        {
            let output = recorder.handle().render();
            let reason = if subnet { "blocked_subnet" } else { "blocked_address" };
            assert!(
                output.contains(&format!("base_node_dial_peer_error{{type=\"{reason}\"}} 1")),
                "{output}"
            );
            assert_eq!(connection_count(&output, "blocked_outbound"), 1);
            assert_eq!(connection_count(&output, "outgoing_error"), 0);
        }
    }

    #[cfg(feature = "metrics")]
    fn connection_count(output: &str, label: &str) -> u64 {
        let prefix = format!("base_node_gossipsub_connection{{type=\"{label}\"}} ");
        // The local recorder omits untouched series.
        output.lines().find_map(|line| line.strip_prefix(&prefix)).unwrap_or("0").parse().unwrap()
    }

    #[cfg(feature = "metrics")]
    #[rstest::rstest]
    #[case::all_blocked("/dns4/localhost/tcp/9004", "blocked_outbound")]
    #[case::unsupported_transport("/ip4/127.0.0.2/udp/9004", "outgoing_error")]
    #[tokio::test]
    async fn swarm_classifies_multiple_transport_errors_once(
        #[case] second: &str,
        #[case] expected: &str,
    ) {
        let recorder = PrometheusBuilder::new().build_recorder();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let mut driver = test_driver();
        driver.block_addr("127.0.0.1".parse().unwrap());
        let opts = DialOpts::peer_id(PeerId::random())
            .addresses(vec!["/dns4/localhost/tcp/9003".parse().unwrap(), second.parse().unwrap()])
            .build();
        driver.swarm.dial(opts).unwrap();
        let event =
            tokio::time::timeout(Duration::from_secs(5), driver.next()).await.unwrap().unwrap();
        let SwarmEvent::OutgoingConnectionError { error: DialError::Transport(errors), .. } =
            &event
        else {
            panic!("expected a transport failure, got {event:?}");
        };
        assert_eq!(errors.len(), 2);
        for (addr, error) in errors {
            let reason =
                addr.iter().any(|p| matches!(p, Protocol::Dns4(_))).then_some("blocked_address");
            assert_eq!(GatedTcp::block_reason(error), reason, "{addr}: {error:?}");
        }
        driver.handle_event(event);
        let output = recorder.handle().render();
        for label in ["blocked_outbound", "outgoing_error"] {
            assert_eq!(connection_count(&output, label), u64::from(label == expected), "{output}");
        }
    }

    #[cfg(feature = "metrics")]
    #[rstest::rstest]
    #[case::all_blocked(None, "blocked_outbound")]
    #[case::mixed(Some(io::ErrorKind::ConnectionRefused), "outgoing_error")]
    #[case::os_permission_denied(Some(io::ErrorKind::PermissionDenied), "outgoing_error")]
    #[tokio::test]
    async fn dns_failure_counts_one_connection_outcome(
        #[case] failure: Option<io::ErrorKind>,
        #[case] expected: &str,
    ) {
        let recorder = PrometheusBuilder::new().build_recorder();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let mut driver = test_driver();
        let mut gate = crate::SocketGate::default();
        gate.block_subnet("192.0.2.0/24".parse().unwrap());
        let blocked = |ip: &str| gate.admit(ip.parse().unwrap()).unwrap_err();
        // libp2p DNS exposes only the last candidate via Error::source().
        let errors = dns::Error::Dial(vec![
            dns::Error::Transport(
                failure.map(io::Error::from).unwrap_or_else(|| blocked("192.0.2.1")),
            ),
            dns::Error::Transport(blocked("192.0.2.2")),
        ]);
        driver.handle_event(SwarmEvent::OutgoingConnectionError {
            connection_id: ConnectionId::new_unchecked(1),
            peer_id: None,
            error: DialError::Transport(vec![(
                "/dns/example.org/tcp/1234".parse().unwrap(),
                TransportError::Other(io::Error::other(TransportTimeoutError::Other(errors))),
            )]),
        });
        let output = recorder.handle().render();
        for label in ["blocked_outbound", "outgoing_error"] {
            assert_eq!(connection_count(&output, label), u64::from(label == expected), "{output}");
        }
        assert_eq!(
            output.contains("base_node_dial_peer_error{type=\"blocked_subnet\"} 1"),
            failure.is_none(),
            "{output}"
        );
    }

    #[cfg(feature = "metrics")]
    #[rstest::rstest]
    #[case::address(false)]
    #[case::subnet(true)]
    #[tokio::test]
    async fn inbound_socket_rejection_records_block_metrics(
        #[case] subnet: bool,
        #[values(false, true)] after_admission: bool,
    ) {
        let recorder = PrometheusBuilder::new().build_recorder();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let mut driver = test_driver();
        let addr = driver.start().await.unwrap();
        let mut remote = test_driver();
        let block = |driver: &mut GossipDriver<ConnectionGater>| {
            if subnet {
                driver.block_subnet("127.0.0.0/24".parse().unwrap());
            } else {
                driver.block_addr("::ffff:127.0.0.1".parse().unwrap());
            }
        };
        if !after_admission {
            block(&mut driver);
        }
        remote.swarm.dial(addr).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    event = driver.next() => {
                        let event = event.unwrap();
                        match &event {
                            SwarmEvent::IncomingConnection { .. } => {
                                // On this single-threaded runtime the upgrade task cannot run
                                // until we yield, so registration observes the new rule.
                                assert!(after_admission);
                                block(&mut driver);
                            }
                            SwarmEvent::IncomingConnectionError { error, .. } => {
                                assert!(matches!((after_admission, error),
                                    (true, ListenError::Transport(_)) | (false, ListenError::Denied { .. })
                                ), "{error:?}");
                                driver.handle_event(event);
                                break;
                            }
                            _ => { driver.handle_event(event); }
                        }
                    }
                    event = remote.next() => { remote.handle_event(event.unwrap()); }
                }
            }
        })
        .await
        .expect("expected inbound TCP rejection");
        let output = recorder.handle().render();
        let reason = if subnet { "blocked_subnet" } else { "blocked_address" };
        assert!(
            output.contains(&format!("base_node_inbound_connection_error{{type=\"{reason}\"}} 1")),
            "{output}"
        );
        assert_eq!(connection_count(&output, "blocked_inbound"), 1);
        assert_eq!(connection_count(&output, "incoming_error"), 0);
    }

    #[rstest::rstest]
    #[case::address(
        P2pRpcRequest::BlockAddr { address: "127.0.0.1".parse().unwrap() },
        P2pRpcRequest::UnblockAddr { address: "::ffff:127.0.0.1".parse().unwrap() }
    )]
    #[case::subnet(
        P2pRpcRequest::BlockSubnet { address: "::ffff:127.0.0.7/120".parse().unwrap() },
        P2pRpcRequest::UnblockSubnet { address: "127.0.0.0/24".parse().unwrap() }
    )]
    #[tokio::test]
    async fn dns_socket_block_is_selective_and_prevents_reconnect(
        #[case] block: P2pRpcRequest,
        #[case] unblock: P2pRpcRequest,
    ) {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut local = test_driver();
            let mut remote = test_driver();
            let mut other = test_driver();
            // Linux routes all of 127/8 to loopback, even on IPv4-only CI runners.
            // Other platforms may require an alias for a second IPv4 loopback address.
            other.addr = if cfg!(target_os = "linux") {
                "/ip4/127.0.1.1/tcp/0"
            } else {
                "/ip6/::1/tcp/0"
            }.parse().unwrap();
            let other_id = *other.local_peer_id();
            local.dial_multiaddr(other.start().await.unwrap().with(Protocol::P2p(other_id)));
            drive_until(&mut local, &mut other, |a, _| a.swarm.is_connected(&other_id)).await;

            let peer = *remote.local_peer_id();
            let dns = remote.start().await.unwrap()
                .replace(0, |_| Some(Protocol::Dns4("localhost".into()))).unwrap()
                .with(Protocol::P2p(peer));
            local.dial_multiaddr(dns.clone());
            drive_until(&mut local, &mut remote, |a, _| a.swarm.is_connected(&peer)).await;
            let disc = Discv5Handler::new(Chain::base_mainnet().id(), tokio::sync::mpsc::channel(1).0);
            block.handle(&mut local, Some(&disc));
            drive_until(&mut local, &mut remote, |a, _| !a.swarm.is_connected(&peer)).await;

            local.swarm.dial(dns.clone()).unwrap();
            loop {
                tokio::select! {
                    event = local.next() => {
                        let event = event.unwrap();
                        let rejected = matches!(event, SwarmEvent::OutgoingConnectionError { peer_id: Some(id), .. } if id == peer);
                        local.handle_event(event);
                        assert!(!local.swarm.is_connected(&peer));
                        if rejected { break; }
                    }
                    event = remote.next() => { remote.handle_event(event.unwrap()); }
                }
            }
            unblock.handle(&mut local, Some(&disc));
            local.swarm.dial(dns).unwrap();
            drive_until(&mut local, &mut remote, |a, _| a.swarm.is_connected(&peer)).await;
            drive_for(&mut local, &mut other, Duration::from_millis(100)).await;
            assert!(local.swarm.is_connected(&other_id));
            assert!(local.swarm.is_connected(&peer));
        }).await.expect("only the matching DNS socket should be blocked until unblock");
    }

    #[tokio::test]
    async fn peer_subscriptions_outside_block_topics_are_not_retained() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut node = test_driver();
            let address = node.start().await.unwrap();
            let v4 = node.handler.blocks_v4_topic.hash();

            // A plain gossipsub peer without the node's subscription filter.
            let mut peer = SwarmBuilder::with_new_identity()
                .with_tokio()
                .with_tcp(tcp::Config::default(), noise::Config::new, yamux::Config::default)
                .unwrap()
                .with_behaviour(|_| {
                    libp2p::gossipsub::Behaviour::<IdentityTransform, AllowAllSubscriptionFilter>::new(
                        MessageAuthenticity::Anonymous,
                        crate::default_config(),
                    )
                    .unwrap()
                })
                .unwrap()
                .build();
            let peer_id = *peer.local_peer_id();
            let node_id = *node.local_peer_id();
            peer.dial(address).unwrap();

            // Subscribe only once connected: gossipsub then sends one RPC per subscription,
            // in order, so receiving V4 means the earlier subscriptions were processed.
            while !peer.behaviour().all_peers().any(|(id, _)| *id == node_id) {
                tokio::select! {
                    event = node.next() => {
                        node.handle_event(event.expect("node swarm remains open"));
                    }
                    _ = peer.select_next_some() => {}
                }
            }
            // 8 KiB stays below the 16 KiB control-message cap of newer gossipsub releases.
            for topic in [
                IdentTopic::new("t".repeat(8 << 10)),
                IdentTopic::new("/optimism/10/3/blocks"),
                IdentTopic::new(v4.to_string()),
            ] {
                peer.behaviour_mut().subscribe(&topic).unwrap();
            }

            loop {
                let topics = node
                    .swarm
                    .behaviour()
                    .gossipsub
                    .all_peers()
                    .find(|(id, _)| **id == peer_id)
                    .map(|(_, topics)| topics.into_iter().cloned().collect::<Vec<_>>());
                if topics.as_ref().is_some_and(|topics| topics.contains(&v4)) {
                    assert_eq!(topics.unwrap(), [v4]);
                    break;
                }
                tokio::select! {
                    event = node.next() => {
                        node.handle_event(event.expect("node swarm remains open"));
                    }
                    _ = peer.select_next_some() => {}
                }
            }
        })
        .await
        .expect("the node must record the peer's block topic subscription");
    }

    #[tokio::test]
    async fn trusted_peers_are_protected_explicit_and_redialed() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let mut a = test_driver();
            let a_id = *a.local_peer_id();
            let a_addr = a.start().await.unwrap().with(Protocol::P2p(a_id));

            let b_keypair = Keypair::generate_secp256k1();
            let b_id = b_keypair.public().to_peer_id();
            let b_self: Multiaddr = format!("/ip4/127.0.0.1/tcp/1/p2p/{b_id}").parse().unwrap();
            let (mut b, _signer) = GossipDriver::<ConnectionGater>::builder(
                a.handler.rollup_config.clone(),
                Address::repeat_byte(0x11),
                "/ip4/127.0.0.1/tcp/0".parse().unwrap(),
                b_keypair,
            )
            // An immediate redial from the listener port would reuse the closed connection's
            // TCP 4-tuple, still in TIME_WAIT, and fail with EADDRINUSE.
            .with_reuse_listener_port(false)
            .with_trusted_peers(vec![
                a_addr.clone(),
                b_self,
                "/ip4/127.0.0.1/tcp/2".parse().unwrap(),
            ])
            .build()
            .unwrap();
            // Addresses for the local peer, or without a peer id, are dropped.
            assert_eq!(b.trusted_peers, vec![(a_id, a_addr)]);

            // `start` dials and pins `a`. Once connected, `a` trusts `b` back, as operators are
            // told to; trusting earlier would race two dials over reused ports (TCP simultaneous
            // open), which fails both handshakes.
            let b_addr = b.start().await.unwrap().with(Protocol::P2p(b_id));
            drive_until(&mut a, &mut b, |_, b| b.swarm.is_connected(&a_id)).await;
            a.trusted_peers = vec![(b_id, b_addr)];
            a.init_trusted_peers();

            let v4 = a.handler.blocks_v4_topic.hash();
            let knows_topic = |d: &GossipDriver<ConnectionGater>, peer: &PeerId| {
                d.swarm
                    .behaviour()
                    .gossipsub
                    .all_peers()
                    .any(|(p, topics)| p == peer && topics.contains(&&v4))
            };
            drive_until(&mut a, &mut b, |a, b| knows_topic(a, &b_id) && knows_topic(b, &a_id))
                .await;

            // Without trust, one heartbeat (500ms) grafts the pair; explicit peers never join.
            drive_for(&mut a, &mut b, Duration::from_secs(3)).await;
            for (driver, peer) in [(&a, b_id), (&b, a_id)] {
                assert!(driver.swarm.is_connected(&peer));
                assert!(driver.connection_gate.protected_peers.contains(&peer));
                assert_eq!(driver.swarm.behaviour().gossipsub.mesh_peers(&v4).count(), 0);
            }

            b.swarm.disconnect_peer_id(a_id).unwrap();
            drive_until(&mut a, &mut b, |_, b| !b.swarm.is_connected(&a_id)).await;
            b.redial_trusted_peers();
            drive_until(&mut a, &mut b, |_, b| b.swarm.is_connected(&a_id)).await;
        })
        .await
        .expect("trusted peers must connect, stay out of the mesh, and reconnect");
    }

    #[test]
    fn obsolete_topics_leave_the_mesh_after_the_grace_period() {
        let mut driver = test_driver();
        driver.handler.rollup_config.upgrades = UpgradeConfig {
            canyon_time: Some(100),
            ecotone_time: Some(200),
            isthmus_time: Some(300),
            ..Default::default()
        };
        let all = [
            driver.handler.blocks_v1_topic.hash(),
            driver.handler.blocks_v2_topic.hash(),
            driver.handler.blocks_v3_topic.hash(),
            driver.handler.blocks_v4_topic.hash(),
        ];
        for (timestamp, first_topic, removed) in [
            (159, 0, 0),
            (160, 1, 1),
            (160, 1, 0),
            (259, 1, 0),
            (260, 2, 1),
            (359, 2, 0),
            (360, 3, 1),
            (0, 3, 0),
        ] {
            assert_eq!(driver.retire_block_topics(timestamp), removed);
            let mut subscribed =
                driver.swarm.behaviour().gossipsub.topics().cloned().collect::<Vec<_>>();
            subscribed.sort();
            assert_eq!(subscribed, all[first_topic..], "timestamp {timestamp}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn idle_polling_retires_topics_without_an_inbound_message() {
        let mut driver = test_driver();
        // Complete the initial no-op retirement check, then cancel the idle
        // poll. Subsequent checks must still run without a swarm event.
        assert!(tokio::time::timeout(Duration::from_millis(1), driver.next()).await.is_err());
        assert_eq!(driver.swarm.behaviour().gossipsub.topics().count(), 4);

        // Make retirement due after startup without depending on wall-clock
        // sleeps. Tokio's paused clock advances the periodic poll deadline.
        driver.handler.rollup_config.upgrades.isthmus_time = Some(0);
        assert!(
            tokio::time::timeout(
                GossipDriver::<ConnectionGater>::TOPIC_RETIREMENT_INTERVAL * 2,
                driver.next()
            )
            .await
            .is_err()
        );
        assert_eq!(
            driver.swarm.behaviour().gossipsub.topics().cloned().collect::<Vec<_>>(),
            [driver.handler.blocks_v4_topic.hash()]
        );
    }

    #[test]
    fn retired_topics_are_blocked_before_the_subscription_sweep() {
        #[cfg(feature = "metrics")]
        let recorder = PrometheusBuilder::new().build_recorder();
        #[cfg(feature = "metrics")]
        let _metrics_guard = metrics::set_default_local_recorder(&recorder);

        let mut driver = test_driver();
        // Make the clock cutoff due while the startup subscription still exists.
        driver.handler.rollup_config.upgrades.isthmus_time = Some(0);
        let topic = driver.handler.blocks_v2_topic.hash();
        assert!(driver.swarm.behaviour().gossipsub.topics().any(|subscribed| *subscribed == topic));
        let envelope = NetworkPayloadEnvelope {
            payload: BaseExecutionPayload::V2(ExecutionPayloadV2::from_block_slow(
                &crate::v2_valid_block(),
            )),
            signature: Signature::test_signature(),
            payload_hash: PayloadHash(B256::ZERO),
            parent_beacon_block_root: None,
        };
        assert!(matches!(
            driver.publish(|handler| handler.blocks_v2_topic.clone(), Some(envelope)),
            Err(PublishError::EncodeError(HandlerEncodeError::UnknownTopic(_)))
        ));
        let event =
            SwarmEvent::Behaviour(Event::Gossipsub(Box::new(libp2p::gossipsub::Event::Message {
                propagation_source: PeerId::random(),
                message_id: MessageId(vec![1]),
                message: Message { source: None, sequence_number: None, topic, data: vec![0xff] },
            })));
        assert!(driver.handle_event(event).is_none());
        #[cfg(feature = "metrics")]
        {
            let output = recorder.handle().render();
            for direction in ["inbound", "outbound"] {
                assert!(output.contains(&format!(
                    "base_node_block_topic_blocked_total{{version=\"v2\",direction=\"{direction}\"}} 1"
                )), "{output}");
            }
        }
    }

    #[test]
    fn retired_topics_stay_disabled_after_a_clock_rollback() {
        #[cfg(feature = "metrics")]
        let recorder = PrometheusBuilder::new().build_recorder();
        #[cfg(feature = "metrics")]
        let _metrics_guard = metrics::set_default_local_recorder(&recorder);

        let mut driver = test_driver();
        driver.handler.rollup_config.upgrades.isthmus_time = Some(100);
        assert_eq!(driver.retire_block_topics(160), 3);
        // Even if the clock/config subsequently permits an older version,
        // GossipSub's ability to publish without subscribing must not revive it.
        driver.handler.rollup_config.upgrades = UpgradeConfig::default();
        let envelope = NetworkPayloadEnvelope {
            payload: BaseExecutionPayload::V2(ExecutionPayloadV2::from_block_slow(
                &crate::v2_valid_block(),
            )),
            signature: Signature::test_signature(),
            payload_hash: PayloadHash(B256::ZERO),
            parent_beacon_block_root: None,
        };
        let encoded = envelope.encode_v2().unwrap();
        let decoded = NetworkPayloadEnvelope::decode_v2(&encoded).unwrap();
        let signing_hash =
            decoded.payload_hash.signature_message(driver.handler.rollup_config.l2_chain_id.id());
        let signer = decoded.signature.recover_address_from_prehash(&signing_hash).unwrap();
        let (_, receiver) = tokio::sync::watch::channel(signer);
        driver.handler.signer_recv = receiver;
        let message = Message {
            source: None,
            sequence_number: None,
            topic: driver.handler.blocks_v2_topic.hash(),
            data: encoded,
        };
        // The restored policy and signature would otherwise accept this block.
        assert!(matches!(
            driver.handler.clone().handle(message.clone()),
            (MessageAcceptance::Accept, Some(_))
        ));

        assert!(matches!(
            driver.publish(|handler| handler.blocks_v2_topic.clone(), Some(envelope)),
            Err(PublishError::EncodeError(HandlerEncodeError::UnknownTopic(_)))
        ));
        let event =
            SwarmEvent::Behaviour(Event::Gossipsub(Box::new(libp2p::gossipsub::Event::Message {
                propagation_source: PeerId::random(),
                message_id: MessageId(vec![1]),
                message,
            })));
        assert!(driver.handle_event(event).is_none());
        #[cfg(feature = "metrics")]
        {
            let output = recorder.handle().render();
            for direction in ["inbound", "outbound"] {
                assert!(output.contains(&format!(
                    "base_node_block_topic_blocked_total{{version=\"v2\",direction=\"{direction}\"}} 1"
                )), "{output}");
            }
        }
    }

    #[tokio::test]
    async fn clear_pending_connections_aborts_known_peer_dials() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept_task = tokio::spawn(async move {
            if let Ok((_socket, _addr)) = listener.accept().await {
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });

        let peer_id = PeerId::random();
        let addr = format!("/ip4/127.0.0.1/tcp/{port}/p2p/{peer_id}").parse().unwrap();
        let mut driver = test_driver();

        driver.dial_multiaddr(addr);
        assert!(driver.connection_gate.current_dials.contains_key(&peer_id));

        assert_eq!(driver.clear_pending_connections(), 1);
        assert!(!driver.connection_gate.current_dials.contains_key(&peer_id));

        let event = tokio::time::timeout(Duration::from_secs(1), driver.next())
            .await
            .expect("clearing a known-peer dial should emit an event")
            .expect("swarm should emit the aborted dial event");

        match event {
            SwarmEvent::OutgoingConnectionError {
                peer_id: Some(aborted_peer),
                error: libp2p::swarm::DialError::Aborted,
                ..
            } => assert_eq!(aborted_peer, peer_id),
            event => panic!("expected aborted outgoing connection event, got {event:?}"),
        }

        accept_task.abort();
    }

    #[test]
    fn clear_pending_connections_returns_zero_when_empty() {
        let mut driver = test_driver();

        assert_eq!(driver.clear_pending_connections(), 0);
    }

    // Linux routes the entire 127.0.0.0/8 range to loopback without configuring an alias.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn fresh_dial_port_avoids_listener_on_another_interface() {
        for reuse in [true, false] {
            let mut builder = GossipDriverBuilder::new(
                RollupConfig::default(),
                Address::ZERO,
                "/ip4/127.0.0.1/tcp/0".parse().unwrap(),
                Keypair::generate_secp256k1(),
            );
            if !reuse {
                builder = builder.with_reuse_listener_port(false);
            }
            let (mut dialer, _signer) = builder.build().unwrap();
            let mut listen_addr = dialer.start().await.unwrap();
            let Some(libp2p::multiaddr::Protocol::Tcp(port)) = listen_addr.pop() else {
                panic!("expected TCP listen address");
            };
            // Model a sandbox forwarder: same port, different local IP, no SO_REUSEPORT.
            let _forwarder = std::net::TcpListener::bind(("127.0.0.2", port)).unwrap();
            let mut listener = test_driver();
            let mut peer_addr = listener.start().await.unwrap();
            peer_addr.push(libp2p::multiaddr::Protocol::P2p(*listener.local_peer_id()));
            dialer.dial_multiaddr(peer_addr);

            let connected = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    tokio::select! {
                        event = dialer.next() => match event.unwrap() {
                            SwarmEvent::ConnectionEstablished { .. } => break true,
                            SwarmEvent::OutgoingConnectionError { .. } => break false,
                            event => { dialer.handle_event(event); }
                        },
                        event = listener.next() => { listener.handle_event(event.unwrap()); }
                    }
                }
            })
            .await
            .expect("dial must complete");
            assert_eq!(connected, !reuse, "only fresh-port dialing should avoid the conflict");
        }
    }

    #[tokio::test]
    async fn established_connections_are_removed_from_pending_dials() {
        let mut dialer = test_driver();
        let mut listener = test_driver();
        let listener_peer_id = *listener.local_peer_id();
        let mut listener_addr = listener.start().await.unwrap();
        listener_addr.push(libp2p::multiaddr::Protocol::P2p(listener_peer_id));

        dialer.dial_multiaddr(listener_addr);
        assert!(dialer.connection_gate.current_dials.contains_key(&listener_peer_id));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline
            && dialer.connection_gate.current_dials.contains_key(&listener_peer_id)
        {
            tokio::select! {
                event = dialer.next() => {
                    if let Some(event) = event {
                        dialer.handle_event(event);
                    }
                }
                event = listener.next() => {
                    if let Some(event) = event {
                        listener.handle_event(event);
                    }
                }
                _ = tokio::time::sleep_until(deadline) => break,
            }
        }

        assert!(!dialer.connection_gate.current_dials.contains_key(&listener_peer_id));
    }

    #[test]
    fn test_peerstore_eviction_candidate_prefers_disconnected_peer() {
        let connected_peer = PeerId::random();
        let disconnected_peer = PeerId::random();
        let mut peerstore = LruCache::new(NonZeroUsize::new(1024).unwrap());
        peerstore.put(disconnected_peer, ());
        peerstore.put(connected_peer, ());
        let connected_peers = HashSet::from([connected_peer]);

        let candidate = peerstore_eviction_candidate(&peerstore, &connected_peers);

        assert_eq!(candidate, Some(disconnected_peer));
    }

    #[tokio::test]
    async fn publish_records_block_in_seen_hashes() {
        let mut publisher = test_driver();
        let mut receiver = test_driver();
        let receiver_id = *receiver.local_peer_id();
        let mut receiver_addr = receiver.start().await.unwrap();
        receiver_addr.push(libp2p::multiaddr::Protocol::P2p(receiver_id));
        publisher.start().await.unwrap();
        publisher.dial_multiaddr(receiver_addr);

        let v2_hash = publisher.handler.blocks_v2_topic.hash();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !publisher
                .swarm
                .behaviour()
                .gossipsub
                .all_peers()
                .any(|(id, topics)| *id == receiver_id && topics.contains(&&v2_hash))
            {
                tokio::select! {
                    event = publisher.next() => { publisher.handle_event(event.unwrap()); }
                    event = receiver.next() => { receiver.handle_event(event.unwrap()); }
                }
            }
        })
        .await
        .expect("peers should subscribe to v2 topic");

        let envelope = NetworkPayloadEnvelope {
            payload: BaseExecutionPayload::V2(ExecutionPayloadV2::from_block_slow(
                &crate::v2_valid_block(),
            )),
            signature: Signature::test_signature(),
            payload_hash: PayloadHash(B256::ZERO),
            parent_beacon_block_root: None,
        };
        let encoded = envelope.encode_v2().unwrap();
        let decoded = NetworkPayloadEnvelope::decode_v2(&encoded).unwrap();
        let signing_hash = decoded
            .payload_hash
            .signature_message(publisher.handler.rollup_config.l2_chain_id.id());
        let signer = decoded.signature.recover_address_from_prehash(&signing_hash).unwrap();
        let (_, signer_recv) = tokio::sync::watch::channel(signer);
        publisher.handler.signer_recv = signer_recv;

        let block_number = envelope.payload.block_number();
        let block_hash = envelope.payload.block_hash();
        publisher.publish(|handler| handler.blocks_v2_topic.clone(), Some(envelope)).unwrap();

        assert!(
            publisher
                .handler
                .seen_hashes
                .get(&block_number)
                .is_some_and(|hashes| hashes.contains(&block_hash)),
            "published block must be recorded in seen_hashes"
        );

        let echo = Message { source: None, sequence_number: None, topic: v2_hash, data: encoded };
        assert!(matches!(publisher.handler.handle(echo), (MessageAcceptance::Ignore, None)));
    }

    #[tokio::test]
    async fn slow_peer_disconnects_unprotected_peer_and_keeps_protected_peer() {
        let mut a = test_driver();
        let mut b = test_driver();
        let b_id = *b.local_peer_id();
        let mut b_addr = b.start().await.unwrap();
        b_addr.push(libp2p::multiaddr::Protocol::P2p(b_id));
        a.start().await.unwrap();
        a.dial_multiaddr(b_addr);

        tokio::time::timeout(Duration::from_secs(5), async {
            while !a.swarm.is_connected(&b_id) {
                tokio::select! {
                    event = a.next() => { a.handle_event(event.unwrap()); }
                    event = b.next() => { b.handle_event(event.unwrap()); }
                }
            }
        })
        .await
        .expect("peers should connect");

        // Protected peer survives SlowPeer.
        a.protect_peer(b_id);
        let slow_event = || {
            SwarmEvent::Behaviour(Event::Gossipsub(Box::new(libp2p::gossipsub::Event::SlowPeer {
                peer_id: b_id,
                failed_messages: libp2p::gossipsub::FailedMessages { priority: 0, non_priority: 1 },
            })))
        };
        a.handle_event(slow_event());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(a.swarm.is_connected(&b_id), "protected peer must stay connected on SlowPeer");

        // Unprotected peer is disconnected on SlowPeer.
        a.unprotect_peer(b_id);
        a.handle_event(slow_event());
        tokio::time::timeout(Duration::from_secs(5), async {
            while a.swarm.is_connected(&b_id) {
                tokio::select! {
                    event = a.next() => { a.handle_event(event.unwrap()); }
                    event = b.next() => { b.handle_event(event.unwrap()); }
                }
            }
        })
        .await
        .expect("unprotected slow peer must be disconnected");
    }

    #[tokio::test]
    async fn opp2p_peers_reports_nanosecond_latency_libp2p_direction_and_ed25519_peers() {
        let mut node = test_driver();
        let mut node_addr = node.start().await.unwrap();
        let node_id = *node.local_peer_id();
        node_addr.push(libp2p::multiaddr::Protocol::P2p(node_id));

        // Outbound secp256k1 peer: `node` dials `outbound_peer`.
        let mut outbound_peer = test_driver();
        let outbound_id = *outbound_peer.local_peer_id();
        let mut outbound_addr = outbound_peer.start().await.unwrap();
        outbound_addr.push(libp2p::multiaddr::Protocol::P2p(outbound_id));
        node.dial_multiaddr(outbound_addr);

        // Inbound ed25519 peer: `inbound_ed_peer` dials `node`.
        let mut inbound_ed_peer = SwarmBuilder::with_existing_identity(Keypair::generate_ed25519())
            .with_tokio()
            .with_tcp(tcp::Config::default(), noise::Config::new, yamux::Config::default)
            .unwrap()
            .with_behaviour(|_| {
                libp2p::gossipsub::Behaviour::<IdentityTransform, AllowAllSubscriptionFilter>::new(
                    MessageAuthenticity::Anonymous,
                    crate::default_config(),
                )
                .unwrap()
            })
            .unwrap()
            .build();
        let inbound_ed_id = *inbound_ed_peer.local_peer_id();
        inbound_ed_peer.dial(node_addr).unwrap();

        tokio::time::timeout(Duration::from_secs(5), async {
            while !node.swarm.is_connected(&outbound_id) || !node.swarm.is_connected(&inbound_ed_id)
            {
                tokio::select! {
                    event = node.next() => { node.handle_event(event.unwrap()); }
                    event = outbound_peer.next() => { outbound_peer.handle_event(event.unwrap()); }
                    _ = inbound_ed_peer.select_next_some() => {}
                }
            }
        })
        .await
        .expect("both secp256k1 outbound and ed25519 inbound peers should connect");

        {
            let mut pings = node.ping.lock().await;
            pings.insert(outbound_id, Duration::from_millis(42));
            pings.insert(inbound_ed_id, Duration::from_millis(1500));
        }

        let (req_tx, mut req_rx) = tokio::sync::mpsc::channel(4);
        let disc_handler = base_consensus_disc::Discv5Handler::new(8453, req_tx);
        let disc_task = tokio::spawn(async move {
            if let Some(base_consensus_disc::HandlerRequest::TableInfos(reply)) =
                req_rx.recv().await
            {
                let _ = reply.send(Vec::new());
            }
        });

        let (tx, rx) = tokio::sync::oneshot::channel();
        crate::P2pRpcRequest::Peers { out: tx, connected: true }
            .handle(&mut node, Some(&disc_handler));
        let dump = rx.await.expect("opp2p_peers should return PeerDump");
        disc_task.abort();

        assert_eq!(dump.total_connected, 2);
        assert_eq!(dump.peers.len(), 2, "ed25519 peer must not be omitted from peers map");

        let secp_info = dump.peers.get(&outbound_id.to_string()).expect("secp256k1 peer present");
        assert_eq!(secp_info.direction, Direction::Outbound);
        assert_eq!(secp_info.latency, 42_000_000);
        assert!(!secp_info.node_id.is_empty());
        assert_eq!(secp_info.connectedness, crate::Connectedness::Connected);

        let ed_info = dump.peers.get(&inbound_ed_id.to_string()).expect("ed25519 peer present");
        assert_eq!(ed_info.direction, Direction::Inbound);
        assert_eq!(ed_info.latency, 1_500_000_000);
        assert!(ed_info.node_id.is_empty());
        assert_eq!(ed_info.connectedness, crate::Connectedness::Connected);
    }

    #[test]
    fn test_peerstore_eviction_candidate_uses_lru_disconnected_peer() {
        let oldest_disconnected_peer = PeerId::random();
        let newest_disconnected_peer = PeerId::random();
        let connected_peer = PeerId::random();
        let mut peerstore = LruCache::new(NonZeroUsize::new(1024).unwrap());
        peerstore.put(oldest_disconnected_peer, ());
        peerstore.put(newest_disconnected_peer, ());
        peerstore.put(connected_peer, ());
        let connected_peers = HashSet::from([connected_peer]);

        let candidate = peerstore_eviction_candidate(&peerstore, &connected_peers);

        assert_eq!(candidate, Some(oldest_disconnected_peer));
    }

    #[test]
    fn test_peerstore_eviction_candidate_falls_back_to_lru_connected_peer() {
        let least_recent_peer = PeerId::random();
        let most_recent_peer = PeerId::random();
        let mut peerstore = LruCache::new(NonZeroUsize::new(1024).unwrap());
        peerstore.put(least_recent_peer, ());
        peerstore.put(most_recent_peer, ());
        let connected_peers = HashSet::from([least_recent_peer, most_recent_peer]);

        let candidate = peerstore_eviction_candidate(&peerstore, &connected_peers);

        assert_eq!(candidate, Some(least_recent_peer));
    }
}
