//! The gossipsub router: a sans-IO port of rust-libp2p gossipsub 0.49's `Behaviour` as
//! base-consensus configures it (`crates/consensus/gossip/src/config.rs`): anonymous
//! messages, `ValidationMode::None`, application validation, base-consensus's message ids,
//! mesh D=8/6/12, D_lazy 6, 500 ms heartbeats, 12 heartbeats of history (3 gossiped),
//! 120 s of duplicate cache, flood publishing off, floodsub support, no peer exchange.
//!
//! The driver feeds it connections, decoded RPCs, verdicts and timer ticks, and sends what
//! [`Router::take_outputs`] returns. Each outbound RPC carries one action, as rust-libp2p
//! sends them.

use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    net::IpAddr,
    time::{Duration, Instant},
};

use super::{
    Libp2pPeerId,
    rpc::{Control, Mid, RawMessage, Rpc},
    score::{
        ACCEPT_PX_THRESHOLD, GOSSIP_THRESHOLD, GRAYLIST_THRESHOLD, OPPORTUNISTIC_GRAFT_THRESHOLD,
        PUBLISH_THRESHOLD, PeerScore, RejectReason,
    },
};
use crate::{Verdict, gossipsub_message_id};

/// Router parameters: rust-libp2p's defaults with base-consensus's overrides.
#[derive(Debug, Clone)]
pub(super) struct RouterConfig {
    pub(super) mesh_n: usize,
    pub(super) mesh_n_low: usize,
    pub(super) mesh_n_high: usize,
    pub(super) mesh_outbound_min: usize,
    pub(super) retain_scores: usize,
    pub(super) gossip_lazy: usize,
    pub(super) gossip_factor: f64,
    pub(super) history_length: usize,
    pub(super) history_gossip: usize,
    pub(super) fanout_ttl: Duration,
    pub(super) duplicate_cache_time: Duration,
    pub(super) prune_backoff: Duration,
    pub(super) unsubscribe_backoff: Duration,
    pub(super) backoff_slack: u32,
    pub(super) heartbeat_interval: Duration,
    pub(super) flood_publish: bool,
    pub(super) graft_flood_threshold: Duration,
    pub(super) opportunistic_graft_ticks: u64,
    pub(super) opportunistic_graft_peers: usize,
    pub(super) gossip_retransmission: u32,
    pub(super) max_ihave_length: usize,
    pub(super) max_ihave_messages: usize,
    pub(super) iwant_followup_time: Duration,
    pub(super) published_message_ids_cache_time: Duration,
    pub(super) idontwant_message_size_threshold: usize,
    pub(super) max_transmit_size: usize,
}

impl RouterConfig {
    /// base-consensus's `default_config_builder` with the given mesh degrees.
    pub(super) fn base(
        mesh_n: usize,
        mesh_n_low: usize,
        mesh_n_high: usize,
        gossip_lazy: usize,
        flood_publish: bool,
    ) -> Self {
        Self {
            mesh_n,
            mesh_n_low,
            mesh_n_high,
            mesh_outbound_min: 2,
            retain_scores: 4,
            gossip_lazy,
            gossip_factor: 0.25,
            history_length: 12,
            history_gossip: 3,
            fanout_ttl: Duration::from_secs(60),
            duplicate_cache_time: Duration::from_secs(120),
            prune_backoff: Duration::from_secs(60),
            unsubscribe_backoff: Duration::from_secs(10),
            backoff_slack: 1,
            heartbeat_interval: Duration::from_millis(500),
            flood_publish,
            graft_flood_threshold: Duration::from_secs(10),
            opportunistic_graft_ticks: 60,
            opportunistic_graft_peers: 2,
            gossip_retransmission: 3,
            max_ihave_length: 5000,
            max_ihave_messages: 10,
            iwant_followup_time: Duration::from_secs(3),
            published_message_ids_cache_time: Duration::from_secs(10),
            idontwant_message_size_threshold: 1000,
            max_transmit_size: crate::MAX_GOSSIP_SIZE,
        }
    }
}

/// The protocol a peer speaks, from the stream it negotiated (rust-libp2p's `PeerKind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PeerKind {
    Floodsub,
    Gossipsub,
    Gossipsubv1_1,
    Gossipsubv1_2,
    NotSupported,
}

impl PeerKind {
    fn is_gossipsub(self) -> bool {
        matches!(self, Self::Gossipsub | Self::Gossipsubv1_1 | Self::Gossipsubv1_2)
    }
}

/// How an outbound RPC is queued (rust-libp2p's queues): publishes and forwards may be dropped
/// when the peer's queue is full, gossip too, control messages never.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Class {
    Publish,
    Forward,
    Gossip,
    Control,
}

/// What the router asks the driver to do.
#[derive(Debug)]
pub(super) enum Output {
    /// Send `rpc` to `peer`.
    Send(Libp2pPeerId, Rpc, Class),
    /// Hand a new message to the application for validation.
    Deliver { id: Mid, topic: String, data: Vec<u8>, from: Libp2pPeerId },
}

/// Why a publish failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PublishError {
    Duplicate,
    TooLarge,
    NoPeers,
}

#[derive(Debug)]
struct Peer {
    kind: PeerKind,
    outbound: bool,
    topics: BTreeSet<String>,
    dont_send: VecDeque<(Mid, Instant)>,
    dont_send_set: HashSet<Mid>,
}

/// rust-libp2p's IDONTWANT bounds.
const IDONTWANT_CAP: usize = 10_000;
const IDONTWANT_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_REMOTE_PRUNE_BACKOFF_SECONDS: u64 = 3600;
/// Topics remembered per peer (rust-libp2p has no bound; this one only stops memory abuse).
const MAX_PEER_TOPICS: usize = 1024;

/// A set with expiry in insertion order (rust-libp2p's `TimeCache`).
#[derive(Debug, Default)]
struct TimeCache {
    map: HashMap<Mid, Instant>,
    list: VecDeque<(Mid, Instant)>,
}

impl TimeCache {
    fn expire(&mut self, now: Instant) {
        while let Some((key, expires)) = self.list.front() {
            if *expires > now {
                break;
            }
            if self.map.get(key).is_some_and(|e| *e <= now) {
                self.map.remove(key);
            }
            self.list.pop_front();
        }
    }

    /// Inserts `key`; false when already present.
    fn insert(&mut self, key: Mid, ttl: Duration, now: Instant) -> bool {
        self.expire(now);
        if self.map.contains_key(&key) {
            return false;
        }
        self.map.insert(key.clone(), now + ttl);
        self.list.push_back((key, now + ttl));
        true
    }

    fn contains(&self, key: &Mid) -> bool {
        self.map.contains_key(key)
    }
}

#[derive(Debug)]
struct CachedMessage {
    message: RawMessage,
    validated: bool,
    /// Peers that sent it while it awaited validation.
    originating: HashSet<Libp2pPeerId>,
    /// The peer that sent it first (rust-libp2p's `propagation_source` of the event).
    source: Option<Libp2pPeerId>,
}

/// The message cache (rust-libp2p's `MessageCache`).
#[derive(Debug)]
struct MessageCache {
    msgs: HashMap<Mid, CachedMessage>,
    iwant_counts: HashMap<Mid, HashMap<Libp2pPeerId, u32>>,
    history: VecDeque<Vec<(Mid, String)>>,
    gossip: usize,
}

impl MessageCache {
    fn new(gossip: usize, history: usize) -> Self {
        Self {
            msgs: HashMap::new(),
            iwant_counts: HashMap::new(),
            history: (0..history).map(|_| Vec::new()).collect(),
            gossip,
        }
    }

    fn put(
        &mut self,
        id: &Mid,
        message: RawMessage,
        source: Option<Libp2pPeerId>,
        validated: bool,
    ) {
        if self.msgs.contains_key(id) {
            return;
        }
        self.history[0].push((id.clone(), message.topic.clone()));
        self.msgs.insert(
            id.clone(),
            CachedMessage { message, validated, originating: HashSet::new(), source },
        );
    }

    fn shift(&mut self) {
        for (id, _) in self.history.pop_back().unwrap_or_default() {
            self.msgs.remove(&id);
            self.iwant_counts.remove(&id);
        }
        self.history.push_front(Vec::new());
    }

    fn gossip_ids(&self, topic: &str) -> Vec<Mid> {
        self.history
            .iter()
            .take(self.gossip)
            .flatten()
            .filter(|(id, t)| t == topic && self.msgs.get(id).is_some_and(|m| m.validated))
            .map(|(id, _)| id.clone())
            .collect()
    }
}

/// A tiny xorshift generator for the router's random peer choices.
#[derive(Debug)]
pub(super) struct Rng(u64);

impl Rng {
    pub(super) fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// Moves `n` random elements to the front (rand's `partial_shuffle`).
    fn partial_shuffle<T>(&mut self, items: &mut [T], n: usize) {
        for i in 0..n.min(items.len()) {
            let j = i + (self.next() % (items.len() - i) as u64) as usize;
            items.swap(i, j);
        }
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        self.partial_shuffle(items, items.len());
    }
}

/// The gossipsub router state.
#[derive(Debug)]
pub(super) struct Router {
    config: RouterConfig,
    pub(super) score: Option<PeerScore>,
    peers: HashMap<Libp2pPeerId, Peer>,
    pub(super) mesh: HashMap<String, BTreeSet<Libp2pPeerId>>,
    fanout: HashMap<String, BTreeSet<Libp2pPeerId>>,
    fanout_last_pub: HashMap<String, Instant>,
    backoffs: HashMap<(String, Libp2pPeerId), Instant>,
    duplicate_cache: TimeCache,
    published_ids: TimeCache,
    mcache: MessageCache,
    promises: HashMap<Mid, HashMap<Libp2pPeerId, Instant>>,
    count_received_ihave: HashMap<Libp2pPeerId, usize>,
    count_sent_iwant: HashMap<Libp2pPeerId, usize>,
    explicit: HashSet<Libp2pPeerId>,
    /// Peers whose messages and subscriptions are dropped (rust-libp2p's blacklist).
    blacklist: HashSet<Libp2pPeerId>,
    heartbeat_ticks: u64,
    outputs: Vec<Output>,
    rng: Rng,
}

impl Router {
    pub(super) fn new(config: RouterConfig, score: Option<PeerScore>, seed: u64) -> Self {
        let mcache = MessageCache::new(config.history_gossip, config.history_length);
        Self {
            config,
            score,
            peers: HashMap::new(),
            mesh: HashMap::new(),
            fanout: HashMap::new(),
            fanout_last_pub: HashMap::new(),
            backoffs: HashMap::new(),
            duplicate_cache: TimeCache::default(),
            published_ids: TimeCache::default(),
            mcache,
            promises: HashMap::new(),
            count_received_ihave: HashMap::new(),
            count_sent_iwant: HashMap::new(),
            explicit: HashSet::new(),
            blacklist: HashSet::new(),
            heartbeat_ticks: 0,
            outputs: Vec::new(),
            rng: Rng::new(seed),
        }
    }

    /// Takes what the driver must do.
    pub(super) fn take_outputs(&mut self) -> Vec<Output> {
        std::mem::take(&mut self.outputs)
    }

    /// The score of `peer` (0 when scoring is off).
    pub(super) fn peer_score(&self, peer: &Libp2pPeerId) -> f64 {
        self.score.as_ref().map_or(0.0, |s| s.score(peer))
    }

    fn below(&self, peer: &Libp2pPeerId, threshold: f64) -> bool {
        self.score.as_ref().is_some_and(|s| s.score(peer) < threshold)
    }

    /// Marks `peer` explicit (a trusted peer): never in the mesh, always sent every message.
    /// Adds `peer` to the blacklist, or removes it.
    pub(super) fn set_blacklisted(&mut self, peer: &Libp2pPeerId, blacklisted: bool) {
        if blacklisted {
            self.blacklist.insert(peer.clone());
        } else {
            self.blacklist.remove(peer);
        }
    }

    /// The topics `peer` is subscribed to.
    pub(super) fn peer_topics(&self, peer: &Libp2pPeerId) -> Option<&BTreeSet<String>> {
        self.peers.get(peer).map(|p| &p.topics)
    }

    pub(super) fn add_explicit(&mut self, peer: Libp2pPeerId) {
        self.explicit.insert(peer);
    }

    fn send(&mut self, peer: &Libp2pPeerId, rpc: Rpc, class: Class) -> bool {
        let Some(details) = self.peers.get(peer) else { return false };
        if details.kind != PeerKind::Gossipsubv1_2
            && matches!(rpc.control.first(), Some(Control::IDontWant(_)))
        {
            return false;
        }
        self.outputs.push(Output::Send(peer.clone(), rpc, class));
        true
    }

    fn send_control(&mut self, peer: &Libp2pPeerId, action: Control, class: Class) {
        self.send(peer, Rpc { control: vec![action], ..Rpc::default() }, class);
    }

    fn send_message(&mut self, peer: &Libp2pPeerId, message: RawMessage, class: Class) -> bool {
        self.send(peer, Rpc { messages: vec![message], ..Rpc::default() }, class)
    }

    /// Peers on `topic` passing `f`, gossipsub peers only, at most `n` at random.
    fn random_peers(
        &mut self,
        topic: &str,
        n: usize,
        f: impl Fn(&Self, &Libp2pPeerId) -> bool,
    ) -> BTreeSet<Libp2pPeerId> {
        self.random_peers_dynamic(topic, |_| n, f)
    }

    fn random_peers_dynamic(
        &mut self,
        topic: &str,
        n_map: impl Fn(usize) -> usize,
        f: impl Fn(&Self, &Libp2pPeerId) -> bool,
    ) -> BTreeSet<Libp2pPeerId> {
        let mut peers: Vec<Libp2pPeerId> = self
            .peers
            .iter()
            .filter(|(id, p)| p.topics.contains(topic) && f(self, id) && p.kind.is_gossipsub())
            .map(|(id, _)| id.clone())
            .collect();
        let n = n_map(peers.len());
        if peers.len() > n {
            self.rng.partial_shuffle(&mut peers, n);
            peers.truncate(n);
        }
        peers.into_iter().collect()
    }

    fn in_backoff(&self, topic: &str, peer: &Libp2pPeerId) -> bool {
        self.backoffs.contains_key(&(topic.to_string(), peer.clone()))
    }

    fn update_backoff(&mut self, topic: &str, peer: &Libp2pPeerId, time: Duration, now: Instant) {
        let until = now + time;
        let entry = self.backoffs.entry((topic.to_string(), peer.clone())).or_insert(until);
        if *entry < until {
            *entry = until;
        }
    }

    /// Subscribes to `topic`: tells every peer and builds the mesh (rust-libp2p's `join`).
    pub(super) fn subscribe(&mut self, topic: &str, now: Instant) -> bool {
        if self.mesh.contains_key(topic) {
            return false;
        }
        let peers: Vec<_> = self.peers.keys().cloned().collect();
        for peer in &peers {
            self.send(
                peer,
                Rpc { subscriptions: vec![(true, topic.to_string())], ..Rpc::default() },
                Class::Control,
            );
        }
        let mesh_n = self.config.mesh_n;
        let mut added = BTreeSet::new();
        if let Some(mut fanout) = self.fanout.remove(topic) {
            fanout.retain(|p| {
                !self.explicit.contains(p) && !self.below(p, 0.0) && !self.in_backoff(topic, p)
            });
            added.extend(fanout.into_iter().take(mesh_n));
            self.fanout_last_pub.remove(topic);
        }
        if added.len() < mesh_n {
            let more = self.random_peers(topic, mesh_n - added.len(), |r, p| {
                !added.contains(p)
                    && !r.explicit.contains(p)
                    && !r.below(p, 0.0)
                    && !r.in_backoff(topic, p)
            });
            added.extend(more);
        }
        self.mesh.insert(topic.to_string(), added.clone());
        for peer in &added {
            if let Some(score) = &mut self.score {
                score.graft(peer, topic, now);
            }
            self.send_control(peer, Control::Graft(topic.to_string()), Class::Control);
        }
        true
    }

    /// Unsubscribes from `topic`, pruning the mesh (rust-libp2p's `leave`).
    pub(super) fn unsubscribe(&mut self, topic: &str, now: Instant) -> bool {
        if !self.mesh.contains_key(topic) {
            return false;
        }
        let peers: Vec<_> = self.peers.keys().cloned().collect();
        for peer in &peers {
            self.send(
                peer,
                Rpc { subscriptions: vec![(false, topic.to_string())], ..Rpc::default() },
                Class::Control,
            );
        }
        for peer in self.mesh.remove(topic).unwrap_or_default() {
            let prune = self.make_prune(topic, &peer, true, now);
            self.send_control(&peer, prune, Class::Control);
        }
        true
    }

    fn make_prune(
        &mut self,
        topic: &str,
        peer: &Libp2pPeerId,
        on_unsubscribe: bool,
        now: Instant,
    ) -> Control {
        if let Some(score) = &mut self.score {
            score.prune(peer, topic);
        }
        if self.peers.get(peer).is_some_and(|p| p.kind == PeerKind::Gossipsub) {
            return Control::Prune(topic.to_string(), Vec::new(), None);
        }
        let backoff = if on_unsubscribe {
            self.config.unsubscribe_backoff
        } else {
            self.config.prune_backoff
        };
        self.update_backoff(topic, peer, backoff, now);
        Control::Prune(topic.to_string(), Vec::new(), Some(backoff.as_secs()))
    }

    /// A connection to `peer` is established (one connection per peer).
    pub(super) fn connected(&mut self, peer: &Libp2pPeerId, ip: Option<IpAddr>, outbound: bool) {
        if let Some(score) = &mut self.score {
            if let Some(ip) = ip {
                score.add_ip(peer, ip);
            }
            score.add_peer(peer);
        }
        self.peers.entry(peer.clone()).or_insert(Peer {
            kind: PeerKind::Floodsub,
            outbound,
            topics: BTreeSet::new(),
            dont_send: VecDeque::new(),
            dont_send_set: HashSet::new(),
        });
        let topics: Vec<String> = self.mesh.keys().cloned().collect();
        for topic in topics {
            self.send(
                peer,
                Rpc { subscriptions: vec![(true, topic)], ..Rpc::default() },
                Class::Control,
            );
        }
    }

    /// The protocol `peer` negotiated (the first gossipsub stream either side opened).
    pub(super) fn peer_kind(&mut self, peer: &Libp2pPeerId, kind: PeerKind) {
        if let Some(p) = self.peers.get_mut(peer)
            && p.kind == PeerKind::Floodsub
        {
            p.kind = kind;
        }
    }

    /// The connection to `peer` closed.
    pub(super) fn disconnected(&mut self, peer: &Libp2pPeerId, ip: Option<IpAddr>, now: Instant) {
        if let (Some(score), Some(ip)) = (&mut self.score, ip) {
            score.remove_ip(peer, &ip);
        }
        let Some(details) = self.peers.remove(peer) else { return };
        for topic in &details.topics {
            if let Some(mesh) = self.mesh.get_mut(topic) {
                mesh.remove(peer);
            }
            if let Some(fanout) = self.fanout.get_mut(topic) {
                fanout.remove(peer);
            }
        }
        if let Some(score) = &mut self.score {
            score.remove_peer(peer, now);
        }
    }

    /// The writer dropped a message for `peer` (queue full or too old).
    pub(super) fn slow_peer(&mut self, peer: &Libp2pPeerId) {
        if let Some(score) = &mut self.score {
            score.failed_message_slow_peer(peer);
        }
    }

    /// Handles one RPC from `peer` (rust-libp2p's `on_connection_handler_event`).
    pub(super) fn handle_rpc(&mut self, peer: &Libp2pPeerId, mut rpc: Rpc, now: Instant) {
        if self.blacklist.contains(peer) {
            rpc.subscriptions.clear();
            rpc.messages.clear();
        }
        if !rpc.subscriptions.is_empty() {
            self.handle_subscriptions(peer, &rpc.subscriptions, now);
        }
        if self.below(peer, GRAYLIST_THRESHOLD) {
            return;
        }
        for message in rpc.messages {
            self.handle_message(peer, message, now);
        }
        let (mut ihave, mut graft, mut prune) = (Vec::new(), Vec::new(), Vec::new());
        for action in rpc.control {
            match action {
                Control::IHave(topic, ids) => ihave.push((topic, ids)),
                Control::IWant(ids) => self.handle_iwant(peer, ids),
                Control::Graft(topic) => graft.push(topic),
                Control::Prune(topic, px, backoff) => prune.push((topic, px, backoff)),
                Control::IDontWant(ids) => {
                    let Some(p) = self.peers.get_mut(peer) else { continue };
                    for id in ids {
                        if p.dont_send_set.insert(id.clone()) {
                            p.dont_send.push_back((id, now));
                        }
                        if p.dont_send.len() > IDONTWANT_CAP
                            && let Some((old, _)) = p.dont_send.pop_front()
                        {
                            p.dont_send_set.remove(&old);
                        }
                    }
                }
            }
        }
        if !ihave.is_empty() {
            self.handle_ihave(peer, ihave, now);
        }
        if !graft.is_empty() {
            self.handle_graft(peer, graft, now);
        }
        if !prune.is_empty() {
            self.handle_prune(peer, prune, now);
        }
    }

    fn handle_subscriptions(
        &mut self,
        peer: &Libp2pPeerId,
        subscriptions: &[(bool, String)],
        now: Instant,
    ) {
        // The default subscription filter: a topic subscribed and unsubscribed in one RPC
        // cancels out.
        let mut filtered: HashMap<&str, bool> = HashMap::new();
        for (subscribe, topic) in subscriptions {
            match filtered.get(topic.as_str()) {
                Some(action) if action != subscribe => {
                    filtered.remove(topic.as_str());
                }
                Some(_) => {}
                None => {
                    filtered.insert(topic, *subscribe);
                }
            }
        }
        let mut unsubscribed = Vec::new();
        let mut to_graft = Vec::new();
        for (topic, subscribe) in filtered {
            let kind_ok = self.peers.get(peer).is_some_and(|p| p.kind.is_gossipsub());
            let eligible = !self.explicit.contains(peer)
                && kind_ok
                && !self.below(peer, 0.0)
                && !self.in_backoff(topic, peer);
            let Some(details) = self.peers.get_mut(peer) else { return };
            if subscribe {
                if details.topics.len() < MAX_PEER_TOPICS {
                    details.topics.insert(topic.to_string());
                }
                if eligible
                    && let Some(mesh) = self.mesh.get_mut(topic)
                    && mesh.len() < self.config.mesh_n_low
                    && mesh.insert(peer.clone())
                {
                    if let Some(score) = &mut self.score {
                        score.graft(peer, topic, now);
                    }
                    to_graft.push(topic.to_string());
                }
            } else {
                details.topics.remove(topic);
                unsubscribed.push(topic.to_string());
            }
        }
        for topic in unsubscribed {
            if let Some(fanout) = self.fanout.get_mut(&topic) {
                fanout.remove(peer);
            }
            self.remove_peer_from_mesh(peer, &topic, None, false, now);
        }
        for topic in to_graft {
            self.send_control(peer, Control::Graft(topic), Class::Control);
        }
    }

    fn handle_message(&mut self, from: &Libp2pPeerId, message: RawMessage, now: Instant) {
        let id = gossipsub_message_id(&message.topic, &message.data).to_vec();
        if message.protobuf_len() > self.config.idontwant_message_size_threshold {
            let mut recipients: Vec<Libp2pPeerId> =
                self.mesh.get(&message.topic).into_iter().flatten().cloned().collect();
            recipients.extend(self.promises.get(&id).into_iter().flat_map(|p| p.keys().cloned()));
            for peer in recipients.into_iter().filter(|p| p != from) {
                self.send_control(&peer, Control::IDontWant(vec![id.clone()]), Class::Gossip);
            }
        }
        // Anonymous publishing: a message we published ourselves coming back is invalid.
        if self.published_ids.contains(&id) {
            self.promises.remove(&id);
            if let Some(score) = &mut self.score {
                score.reject_invalid_message(from, &message.topic);
            }
            return;
        }
        if !self.duplicate_cache.insert(id.clone(), self.config.duplicate_cache_time, now) {
            if let Some(score) = &mut self.score {
                score.duplicated_message(from, &id, &message.topic, now);
            }
            if let Some(cached) = self.mcache.msgs.get_mut(&id)
                && !cached.validated
            {
                cached.originating.insert(from.clone());
            }
            return;
        }
        self.promises.remove(&id);
        if let Some(score) = &mut self.score {
            score.validate_message(&id, now);
        }
        let topic = message.topic.clone();
        let data = message.data.clone();
        self.mcache.put(&id, message, Some(from.clone()), false);
        if self.mesh.contains_key(&topic) {
            self.outputs.push(Output::Deliver { id, topic, data, from: from.clone() });
        }
    }

    /// The application's verdict on a delivered message.
    pub(super) fn validated(&mut self, id: &Mid, verdict: Verdict, now: Instant) -> bool {
        match verdict {
            Verdict::Accept => {
                let Some(cached) = self.mcache.msgs.get_mut(id) else { return false };
                cached.validated = true;
                let originating = std::mem::take(&mut cached.originating);
                let (message, source) = (cached.message.clone(), cached.source.clone());
                self.forward(id, message, source.as_ref(), originating, now);
                true
            }
            Verdict::Reject | Verdict::Ignore => {
                let reason = if verdict == Verdict::Reject {
                    RejectReason::Failed
                } else {
                    RejectReason::Ignored
                };
                self.mcache.iwant_counts.remove(id);
                let Some(cached) = self.mcache.msgs.remove(id) else { return false };
                if let Some(score) = &mut self.score {
                    if let Some(source) = &cached.source {
                        score.reject_message(source, id, &cached.message.topic, reason, now);
                    }
                    for peer in &cached.originating {
                        score.reject_message(peer, id, &cached.message.topic, reason, now);
                    }
                }
                true
            }
        }
    }

    fn forward(
        &mut self,
        id: &Mid,
        message: RawMessage,
        source: Option<&Libp2pPeerId>,
        originating: HashSet<Libp2pPeerId>,
        now: Instant,
    ) {
        if let (Some(score), Some(source)) = (&mut self.score, source) {
            score.deliver_message(source, id, &message.topic, now);
        }
        let excluded = |p: &Libp2pPeerId| Some(p) == source || originating.contains(p);
        let mut recipients: BTreeSet<Libp2pPeerId> = self
            .peers
            .iter()
            .filter(|(p, d)| {
                !excluded(p)
                    && d.topics.contains(&message.topic)
                    && (self.explicit.contains(*p)
                        || (d.kind == PeerKind::Floodsub && !self.below(p, PUBLISH_THRESHOLD)))
            })
            .map(|(p, _)| p.clone())
            .collect();
        recipients.extend(
            self.mesh.get(&message.topic).into_iter().flatten().filter(|p| !excluded(p)).cloned(),
        );
        for peer in recipients {
            if self.peers.get(&peer).is_some_and(|p| p.dont_send_set.contains(id)) {
                continue;
            }
            self.send_message(&peer, message.clone(), Class::Forward);
        }
    }

    /// Publishes `data` on `topic` (rust-libp2p's `publish`, anonymous, flood publishing per
    /// config).
    pub(super) fn publish(
        &mut self,
        topic: &str,
        data: Vec<u8>,
        now: Instant,
    ) -> Result<Mid, PublishError> {
        let message = RawMessage { data, topic: topic.to_string(), signature: None, key: None };
        if message.data.len() > self.config.max_transmit_size {
            return Err(PublishError::TooLarge);
        }
        let id = gossipsub_message_id(topic, &message.data).to_vec();
        if self.duplicate_cache.contains(&id) {
            return Err(PublishError::Duplicate);
        }
        let on_topic: Vec<Libp2pPeerId> = self
            .peers
            .iter()
            .filter(|(_, p)| p.topics.contains(topic))
            .map(|(id, _)| id.clone())
            .collect();
        if on_topic.is_empty() {
            return Err(PublishError::NoPeers);
        }
        let mut recipients = BTreeSet::new();
        let mesh_n = self.config.mesh_n;
        if self.config.flood_publish {
            recipients.extend(
                on_topic
                    .iter()
                    .filter(|p| self.explicit.contains(*p) || !self.below(p, PUBLISH_THRESHOLD))
                    .cloned(),
            );
        } else {
            if let Some(mesh) = self.mesh.get(topic).cloned() {
                let needed = mesh_n.saturating_sub(mesh.len());
                if needed > 0 {
                    let extra = self.random_peers(topic, needed, |r, p| {
                        !mesh.contains(p)
                            && !r.explicit.contains(p)
                            && !r.below(p, PUBLISH_THRESHOLD)
                    });
                    recipients.extend(extra);
                }
                recipients.extend(mesh);
            } else {
                match self.fanout.get(topic).filter(|f| !f.is_empty()) {
                    Some(fanout) => recipients.extend(fanout.iter().cloned()),
                    None => {
                        let peers = self.random_peers(topic, mesh_n, |r, p| {
                            !r.explicit.contains(p) && !r.below(p, PUBLISH_THRESHOLD)
                        });
                        self.fanout.insert(topic.to_string(), peers.clone());
                        recipients.extend(peers);
                    }
                }
                self.fanout_last_pub.insert(topic.to_string(), now);
            }
            recipients.extend(on_topic.iter().filter(|p| self.explicit.contains(*p)).cloned());
            for (peer, details) in &self.peers {
                if details.kind == PeerKind::Floodsub
                    && details.topics.contains(topic)
                    && !self.below(peer, PUBLISH_THRESHOLD)
                {
                    recipients.insert(peer.clone());
                }
            }
        }
        self.duplicate_cache.insert(id.clone(), self.config.duplicate_cache_time, now);
        self.mcache.put(&id, message.clone(), None, true);
        self.promises.remove(&id);
        self.published_ids.insert(id.clone(), self.config.published_message_ids_cache_time, now);
        if recipients.is_empty() {
            return Err(PublishError::NoPeers);
        }
        for peer in &recipients {
            self.send_message(peer, message.clone(), Class::Publish);
        }
        Ok(id)
    }

    fn handle_ihave(&mut self, peer: &Libp2pPeerId, ihave: Vec<(String, Vec<Mid>)>, now: Instant) {
        if self.below(peer, GOSSIP_THRESHOLD) {
            return;
        }
        let have = self.count_received_ihave.entry(peer.clone()).or_insert(0);
        *have += 1;
        if *have > self.config.max_ihave_messages {
            return;
        }
        if self
            .count_sent_iwant
            .get(peer)
            .is_some_and(|asked| *asked >= self.config.max_ihave_length)
        {
            return;
        }
        let mut want = HashSet::new();
        let mut want_order = Vec::new();
        for (topic, ids) in ihave {
            if !self.mesh.contains_key(&topic) {
                continue;
            }
            for id in ids {
                if !self.duplicate_cache.contains(&id)
                    && !self.promises.contains_key(&id)
                    && want.insert(id.clone())
                {
                    want_order.push(id);
                }
            }
        }
        if want_order.is_empty() {
            return;
        }
        let asked = self.count_sent_iwant.entry(peer.clone()).or_insert(0);
        let ask = want_order.len().min(self.config.max_ihave_length.saturating_sub(*asked));
        *asked += ask;
        self.rng.partial_shuffle(&mut want_order, ask);
        want_order.truncate(ask);
        let expires = now + self.config.iwant_followup_time;
        for id in &want_order {
            self.promises.entry(id.clone()).or_default().entry(peer.clone()).or_insert(expires);
        }
        self.send_control(peer, Control::IWant(want_order), Class::Gossip);
    }

    fn handle_iwant(&mut self, peer: &Libp2pPeerId, ids: Vec<Mid>) {
        if self.below(peer, GOSSIP_THRESHOLD) {
            return;
        }
        for id in ids {
            let Some(cached) = self.mcache.msgs.get(&id).filter(|m| m.validated) else { continue };
            let message = cached.message.clone();
            let count = self
                .mcache
                .iwant_counts
                .entry(id.clone())
                .or_default()
                .entry(peer.clone())
                .or_default();
            *count += 1;
            if *count > self.config.gossip_retransmission {
                continue;
            }
            if self.peers.get(peer).is_some_and(|p| p.dont_send_set.contains(&id)) {
                continue;
            }
            self.send_message(peer, message, Class::Forward);
        }
    }

    fn handle_graft(&mut self, peer: &Libp2pPeerId, topics: Vec<String>, now: Instant) {
        let Some(details) = self.peers.get(peer) else { return };
        let outbound = details.outbound;
        let mut to_prune: BTreeSet<String> = BTreeSet::new();
        if self.explicit.contains(peer) {
            to_prune.extend(topics);
        } else {
            let below_zero = self.below(peer, 0.0);
            for topic in topics {
                let Some(mesh) = self.mesh.get(&topic) else { continue };
                if mesh.contains(peer) {
                    continue;
                }
                if let Some(&backoff) = self.backoffs.get(&(topic.clone(), peer.clone()))
                    && backoff > now
                {
                    let extra = match self
                        .config
                        .prune_backoff
                        .checked_sub(self.config.graft_flood_threshold)
                    {
                        Some(required) => backoff.saturating_duration_since(now) > required,
                        None => true,
                    };
                    if let Some(score) = &mut self.score {
                        score.add_penalty(peer, if extra { 2 } else { 1 });
                    }
                    to_prune.insert(topic);
                    continue;
                }
                if below_zero {
                    to_prune.insert(topic);
                    continue;
                }
                if !self.peers.get(peer).is_some_and(|p| p.topics.contains(&topic)) {
                    continue;
                }
                if mesh.len() >= self.config.mesh_n_high && !outbound {
                    to_prune.insert(topic);
                    continue;
                }
                self.mesh.get_mut(&topic).expect("checked above").insert(peer.clone());
                if let Some(score) = &mut self.score {
                    score.graft(peer, &topic, now);
                }
            }
        }
        for topic in to_prune {
            let prune = self.make_prune(&topic, peer, false, now);
            self.send_control(peer, prune, Class::Control);
        }
    }

    fn remove_peer_from_mesh(
        &mut self,
        peer: &Libp2pPeerId,
        topic: &str,
        backoff: Option<u64>,
        always_backoff: bool,
        now: Instant,
    ) -> bool {
        let removed = self.mesh.get_mut(topic).is_some_and(|m| m.remove(peer));
        if removed && let Some(score) = &mut self.score {
            score.prune(peer, topic);
        }
        if always_backoff || removed {
            let time = backoff.map_or(self.config.prune_backoff, |b| {
                Duration::from_secs(b.min(MAX_REMOTE_PRUNE_BACKOFF_SECONDS))
            });
            self.update_backoff(topic, peer, time, now);
        }
        removed
    }

    fn handle_prune(
        &mut self,
        peer: &Libp2pPeerId,
        prunes: Vec<(String, Vec<Libp2pPeerId>, Option<u64>)>,
        now: Instant,
    ) {
        // PX needs `prune_peers > 0`, which base-consensus leaves at 0, so PX peers are never
        // dialed; the threshold check stays for parity.
        let _accept_px = !self.below(peer, ACCEPT_PX_THRESHOLD);
        for (topic, _px, backoff) in prunes {
            self.remove_peer_from_mesh(peer, &topic, backoff, true, now);
        }
    }

    /// One heartbeat (rust-libp2p's `heartbeat`).
    pub(super) fn heartbeat(&mut self, now: Instant) {
        self.heartbeat_ticks += 1;
        let slack = self.config.heartbeat_interval * self.config.backoff_slack;
        self.backoffs.retain(|_, until| *until + slack > now);
        self.count_sent_iwant.clear();
        self.count_received_ihave.clear();
        // Broken IWANT promises.
        let mut broken: HashMap<Libp2pPeerId, usize> = HashMap::new();
        self.promises.retain(|_, peers| {
            peers.retain(|peer, expires| {
                if *expires < now {
                    *broken.entry(peer.clone()).or_default() += 1;
                    false
                } else {
                    true
                }
            });
            !peers.is_empty()
        });
        if let Some(score) = &mut self.score {
            for (peer, count) in &broken {
                score.add_penalty(peer, *count);
            }
        }
        let scores: HashMap<Libp2pPeerId, f64> =
            self.peers.keys().map(|p| (p.clone(), self.peer_score(p))).collect();
        let score_of = |p: &Libp2pPeerId| scores.get(p).copied().unwrap_or(0.0);
        let mut to_graft: HashMap<Libp2pPeerId, Vec<String>> = HashMap::new();
        let mut to_prune: HashMap<Libp2pPeerId, Vec<String>> = HashMap::new();
        let topics: Vec<String> = self.mesh.keys().cloned().collect();
        let c = self.config.clone();
        for topic in &topics {
            let mut peers = self.mesh.remove(topic).unwrap_or_default();
            let negative: Vec<_> = peers.iter().filter(|p| score_of(p) < 0.0).cloned().collect();
            for p in negative {
                peers.remove(&p);
                to_prune.entry(p).or_default().push(topic.clone());
            }
            if peers.len() < c.mesh_n_low {
                let needed = c.mesh_n - peers.len();
                let list = self.random_peers(topic, needed, |r, p| {
                    !peers.contains(p)
                        && !r.explicit.contains(p)
                        && !r.in_backoff(topic, p)
                        && score_of(p) >= 0.0
                });
                for p in &list {
                    to_graft.entry(p.clone()).or_default().push(topic.clone());
                }
                peers.extend(list);
            }
            if peers.len() > c.mesh_n_high {
                let excess = peers.len() - c.mesh_n;
                let mut shuffled: Vec<_> = peers.iter().cloned().collect();
                self.rng.shuffle(&mut shuffled);
                shuffled.sort_by(|a, b| {
                    score_of(a).partial_cmp(&score_of(b)).unwrap_or(std::cmp::Ordering::Equal)
                });
                let keep_best = shuffled.len() - c.retain_scores;
                self.rng.shuffle(&mut shuffled[..keep_best]);
                let is_outbound =
                    |r: &Self, p: &Libp2pPeerId| r.peers.get(p).is_some_and(|d| d.outbound);
                let mut outbound = shuffled.iter().filter(|p| is_outbound(self, p)).count();
                let mut removed = 0;
                for p in shuffled {
                    if removed == excess {
                        break;
                    }
                    if is_outbound(self, &p) {
                        if outbound <= c.mesh_outbound_min {
                            continue;
                        }
                        outbound -= 1;
                    }
                    peers.remove(&p);
                    to_prune.entry(p).or_default().push(topic.clone());
                    removed += 1;
                }
            }
            if peers.len() >= c.mesh_n_low {
                let outbound =
                    peers.iter().filter(|p| self.peers.get(*p).is_some_and(|d| d.outbound)).count();
                if outbound < c.mesh_outbound_min {
                    let list = self.random_peers(topic, c.mesh_outbound_min - outbound, |r, p| {
                        !peers.contains(p)
                            && !r.explicit.contains(p)
                            && !r.in_backoff(topic, p)
                            && score_of(p) >= 0.0
                            && r.peers.get(p).is_some_and(|d| d.outbound)
                    });
                    for p in &list {
                        to_graft.entry(p.clone()).or_default().push(topic.clone());
                    }
                    peers.extend(list);
                }
            }
            if self.score.is_some()
                && self.heartbeat_ticks.is_multiple_of(c.opportunistic_graft_ticks)
                && peers.len() > 1
            {
                let mut by_score: Vec<f64> = peers.iter().map(score_of).collect();
                by_score.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                let middle = by_score.len() / 2;
                let median = if by_score.len().is_multiple_of(2) {
                    (by_score[middle - 1] + by_score[middle]) * 0.5
                } else {
                    by_score[middle]
                };
                if median < OPPORTUNISTIC_GRAFT_THRESHOLD {
                    let list = self.random_peers(topic, c.opportunistic_graft_peers, |r, p| {
                        !peers.contains(p)
                            && !r.explicit.contains(p)
                            && !r.in_backoff(topic, p)
                            && score_of(p) > median
                    });
                    for p in &list {
                        to_graft.entry(p.clone()).or_default().push(topic.clone());
                    }
                    peers.extend(list);
                }
            }
            self.mesh.insert(topic.clone(), peers);
        }
        // Fanout: expire, then top up.
        let expired: Vec<String> = self
            .fanout_last_pub
            .iter()
            .filter(|(_, last)| c.fanout_ttl < now.saturating_duration_since(**last))
            .map(|(t, _)| t.clone())
            .collect();
        for topic in expired {
            self.fanout.remove(&topic);
            self.fanout_last_pub.remove(&topic);
        }
        let publish_threshold = if self.score.is_some() { PUBLISH_THRESHOLD } else { 0.0 };
        let fanout_topics: Vec<String> = self.fanout.keys().cloned().collect();
        for topic in fanout_topics {
            let mut peers = self.fanout.remove(&topic).unwrap_or_default();
            peers.retain(|p| {
                self.peers.get(p).is_some_and(|d| d.topics.contains(&topic))
                    && score_of(p) >= publish_threshold
            });
            if peers.len() < c.mesh_n {
                let list = self.random_peers(&topic, c.mesh_n - peers.len(), |r, p| {
                    !peers.contains(p) && !r.explicit.contains(p) && !r.below(p, PUBLISH_THRESHOLD)
                });
                peers.extend(list);
            }
            self.fanout.insert(topic, peers);
        }
        self.emit_gossip();
        self.send_graft_prune(to_graft, to_prune, now);
        self.mcache.shift();
        for p in self.peers.values_mut() {
            while let Some((id, at)) = p.dont_send.front() {
                if now.saturating_duration_since(*at) <= IDONTWANT_TIMEOUT {
                    break;
                }
                p.dont_send_set.remove(id);
                p.dont_send.pop_front();
            }
        }
    }

    fn emit_gossip(&mut self) {
        let mut messages = Vec::new();
        let lists: Vec<(String, BTreeSet<Libp2pPeerId>)> = self
            .mesh
            .iter()
            .chain(self.fanout.iter())
            .map(|(t, p)| (t.clone(), p.clone()))
            .collect();
        for (topic, peers) in lists {
            let mut ids = self.mcache.gossip_ids(&topic);
            if ids.is_empty() {
                continue;
            }
            if ids.len() <= self.config.max_ihave_length {
                self.rng.shuffle(&mut ids);
            }
            let (lazy, factor, max) =
                (self.config.gossip_lazy, self.config.gossip_factor, self.config.max_ihave_length);
            let targets = self.random_peers_dynamic(
                &topic,
                |m| lazy.max((factor * m as f64) as usize),
                |r, p| {
                    !peers.contains(p) && !r.explicit.contains(p) && !r.below(p, GOSSIP_THRESHOLD)
                },
            );
            for peer in targets {
                let mut list = ids.clone();
                if list.len() > max {
                    self.rng.partial_shuffle(&mut list, max);
                    list.truncate(max);
                }
                messages.push((peer, Control::IHave(topic.clone(), list)));
            }
        }
        for (peer, action) in messages {
            self.send_control(&peer, action, Class::Gossip);
        }
    }

    fn send_graft_prune(
        &mut self,
        to_graft: HashMap<Libp2pPeerId, Vec<String>>,
        mut to_prune: HashMap<Libp2pPeerId, Vec<String>>,
        now: Instant,
    ) {
        for (peer, topics) in to_graft {
            for topic in &topics {
                if let Some(score) = &mut self.score {
                    score.graft(&peer, topic, now);
                }
            }
            for topic in topics {
                self.send_control(&peer, Control::Graft(topic), Class::Control);
            }
            for topic in to_prune.remove(&peer).unwrap_or_default() {
                let prune = self.make_prune(&topic, &peer, false, now);
                self.send_control(&peer, prune, Class::Control);
            }
        }
        for (peer, topics) in to_prune {
            for topic in topics {
                let prune = self.make_prune(&topic, &peer, false, now);
                self.send_control(&peer, prune, Class::Control);
            }
        }
    }

    /// A refresh of the scores, every decay interval.
    pub(super) fn refresh_scores(&mut self, now: Instant) {
        if let Some(score) = &mut self.score {
            score.refresh(now);
        }
    }

    /// Mesh sizes per topic, for logs.
    pub(super) fn mesh_sizes(&self) -> Vec<(String, usize)> {
        self.mesh.iter().map(|(t, p)| (t.clone(), p.len())).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::libp2p::score::ScoreParams;

    const TOPIC: &str = "/optimism/8453/3/blocks";

    fn peer(n: u8) -> Libp2pPeerId {
        Libp2pPeerId(vec![0, 1, n])
    }

    fn router() -> Router {
        let score = PeerScore::new(ScoreParams::light(2, &[TOPIC.into()], false));
        let mut r = Router::new(RouterConfig::base(8, 6, 12, 6, false), Some(score), 7);
        r.subscribe(TOPIC, Instant::now());
        r
    }

    fn join(r: &mut Router, n: u8, now: Instant) -> Libp2pPeerId {
        let p = peer(n);
        r.connected(&p, Some(IpAddr::from([10, 0, 0, n])), false);
        r.peer_kind(&p, PeerKind::Gossipsubv1_2);
        r.handle_rpc(&p, Rpc { subscriptions: vec![(true, TOPIC.into())], ..Rpc::default() }, now);
        p
    }

    fn sent(outputs: &[Output], to: &Libp2pPeerId) -> Vec<Rpc> {
        outputs
            .iter()
            .filter_map(|o| match o {
                Output::Send(p, rpc, _) if p == to => Some(rpc.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn delivers_once_and_forwards_only_after_accept() {
        let now = Instant::now();
        let mut r = router();
        let a = join(&mut r, 1, now);
        let b = join(&mut r, 2, now);
        // Both joined below D_lo, so both were grafted on subscribe.
        assert_eq!(r.mesh[TOPIC].len(), 2);
        r.take_outputs();
        let message =
            RawMessage { data: vec![0xff; 10], topic: TOPIC.into(), signature: None, key: None };
        r.handle_rpc(&a, Rpc { messages: vec![message.clone()], ..Rpc::default() }, now);
        r.handle_rpc(&b, Rpc { messages: vec![message.clone()], ..Rpc::default() }, now);
        let out = r.take_outputs();
        let delivered: Vec<_> = out
            .iter()
            .filter_map(|o| match o {
                Output::Deliver { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(delivered.len(), 1);
        assert!(sent(&out, &b).iter().all(|rpc| rpc.messages.is_empty()));
        // Accept forwards to neither: a sent it first and b sent it while it waited.
        assert!(r.validated(&delivered[0], Verdict::Accept, now));
        assert!(r.take_outputs().is_empty());
        // Gossip about it goes out on the heartbeat only to non-mesh peers; IWANT is served.
        let c = peer(3);
        r.connected(&c, None, false);
        r.peer_kind(&c, PeerKind::Gossipsubv1_1);
        r.handle_rpc(
            &c,
            Rpc { control: vec![Control::IWant(vec![delivered[0].clone()])], ..Rpc::default() },
            now,
        );
        let out = r.take_outputs();
        assert_eq!(
            sent(&out, &c).iter().filter(|rpc| rpc.messages == vec![message.clone()]).count(),
            1
        );
    }

    #[test]
    fn graft_during_backoff_is_penalized_and_pruned() {
        let now = Instant::now();
        let mut r = router();
        let a = join(&mut r, 1, now);
        r.handle_rpc(
            &a,
            Rpc { control: vec![Control::Prune(TOPIC.into(), vec![], Some(60))], ..Rpc::default() },
            now,
        );
        assert!(!r.mesh[TOPIC].contains(&a));
        r.take_outputs();
        // Immediately: remaining backoff 60 s > 50 s, so 2 penalties.
        for _ in 0..4 {
            r.handle_rpc(
                &a,
                Rpc { control: vec![Control::Graft(TOPIC.into())], ..Rpc::default() },
                now,
            );
        }
        // Penalty 8: (8 - 6)^2 * -16.
        assert_eq!(r.score.as_ref().unwrap().report(&a).behaviour, -64.0);
        let prunes = sent(&r.take_outputs(), &a);
        assert_eq!(prunes.len(), 4);
        assert!(matches!(&prunes[0].control[0], Control::Prune(_, _, Some(60))));
        // Graylisted now (-64 < -40): its messages are dropped.
        r.handle_rpc(
            &a,
            Rpc {
                messages: vec![RawMessage {
                    data: vec![1],
                    topic: TOPIC.into(),
                    ..RawMessage::default()
                }],
                ..Rpc::default()
            },
            now,
        );
        assert!(r.take_outputs().is_empty());
    }

    #[test]
    fn broken_iwant_promises_cost_one_penalty_each() {
        let now = Instant::now();
        let mut r = router();
        let a = join(&mut r, 1, now);
        r.handle_rpc(
            &a,
            Rpc { control: vec![Control::Prune(TOPIC.into(), vec![], Some(1))], ..Rpc::default() },
            now,
        );
        r.take_outputs();
        let ids: Vec<Mid> = (0..7u8).map(|i| vec![i; 20]).collect();
        r.handle_rpc(
            &a,
            Rpc { control: vec![Control::IHave(TOPIC.into(), ids.clone())], ..Rpc::default() },
            now,
        );
        let iwant = sent(&r.take_outputs(), &a);
        assert!(matches!(&iwant[0].control[0], Control::IWant(asked) if asked.len() == 7));
        r.heartbeat(now + Duration::from_secs(4));
        // Seven broken promises: (7 - 6)^2 * -16.
        assert_eq!(r.score.as_ref().unwrap().report(&a).behaviour, -16.0);
    }

    #[test]
    fn heartbeat_keeps_the_mesh_between_lo_and_hi() {
        let now = Instant::now();
        let mut r = router();
        for n in 1..=20 {
            let p = peer(n);
            r.connected(&p, None, false);
            r.peer_kind(&p, PeerKind::Gossipsubv1_2);
            r.handle_rpc(
                &p,
                Rpc { subscriptions: vec![(true, TOPIC.into())], ..Rpc::default() },
                now,
            );
        }
        assert_eq!(r.mesh[TOPIC].len(), 6);
        r.heartbeat(now);
        assert_eq!(r.mesh[TOPIC].len(), 6);
        for n in 1..=20 {
            r.handle_rpc(
                &peer(n),
                Rpc { control: vec![Control::Graft(TOPIC.into())], ..Rpc::default() },
                now,
            );
        }
        assert_eq!(r.mesh[TOPIC].len(), 12);
        // A full mesh still takes an outbound peer's GRAFT; the heartbeat then trims to D.
        let out = peer(21);
        r.connected(&out, None, true);
        r.peer_kind(&out, PeerKind::Gossipsubv1_2);
        r.handle_rpc(
            &out,
            Rpc {
                subscriptions: vec![(true, TOPIC.into())],
                control: vec![Control::Graft(TOPIC.into())],
                ..Rpc::default()
            },
            now,
        );
        assert_eq!(r.mesh[TOPIC].len(), 13);
        r.heartbeat(now);
        assert_eq!(r.mesh[TOPIC].len(), 8);
        assert!(r.mesh[TOPIC].contains(&out), "the only outbound peer stays (D_out)");
    }
}
