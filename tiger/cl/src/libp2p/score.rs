//! Gossipsub peer scoring as base-consensus runs it: rust-libp2p gossipsub 0.49's
//! `PeerScore`, with the parameters of base-consensus's `PeerScoreLevel::Light`
//! (`crates/consensus/peers/src/score.rs`). Time is passed in, so tests and the diff adapter
//! drive it deterministically.

use std::{
    collections::{HashMap, HashSet},
    net::IpAddr,
    time::{Duration, Instant},
};

use super::{Libp2pPeerId, rpc::Mid};

/// Score thresholds (base-consensus's `DEFAULT_PEER_SCORE_THRESHOLDS`).
pub(super) const GOSSIP_THRESHOLD: f64 = -10.0;
pub(super) const PUBLISH_THRESHOLD: f64 = -40.0;
pub(super) const GRAYLIST_THRESHOLD: f64 = -40.0;
pub(super) const ACCEPT_PX_THRESHOLD: f64 = 20.0;
pub(super) const OPPORTUNISTIC_GRAFT_THRESHOLD: f64 = 0.05;
/// How long delivery records live (rust-libp2p's `TIME_CACHE_DURATION`).
const DELIVERY_RECORD_TTL: Duration = Duration::from_secs(120);

/// Per-topic parameters (base-consensus's `topic_score_params`).
#[derive(Debug, Clone, PartialEq)]
pub(super) struct TopicParams {
    pub(super) topic_weight: f64,
    pub(super) time_in_mesh_weight: f64,
    pub(super) time_in_mesh_quantum: Duration,
    pub(super) time_in_mesh_cap: f64,
    pub(super) first_message_deliveries_weight: f64,
    pub(super) first_message_deliveries_decay: f64,
    pub(super) first_message_deliveries_cap: f64,
    pub(super) mesh_message_deliveries_weight: f64,
    pub(super) mesh_message_deliveries_decay: f64,
    pub(super) mesh_message_deliveries_cap: f64,
    pub(super) mesh_message_deliveries_threshold: f64,
    pub(super) mesh_message_deliveries_window: Duration,
    pub(super) mesh_message_deliveries_activation: Duration,
    pub(super) mesh_failure_penalty_weight: f64,
    pub(super) mesh_failure_penalty_decay: f64,
    pub(super) invalid_message_deliveries_weight: f64,
    pub(super) invalid_message_deliveries_decay: f64,
}

/// Peer score parameters (base-consensus's `PeerScoreLevel::Light::to_params`).
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ScoreParams {
    pub(super) topics: HashMap<String, TopicParams>,
    pub(super) topic_score_cap: f64,
    pub(super) app_specific_weight: f64,
    pub(super) ip_colocation_factor_weight: f64,
    pub(super) ip_colocation_factor_threshold: f64,
    pub(super) behaviour_penalty_weight: f64,
    pub(super) behaviour_penalty_threshold: f64,
    pub(super) behaviour_penalty_decay: f64,
    pub(super) decay_interval: Duration,
    pub(super) decay_to_zero: f64,
    pub(super) retain_score: Duration,
    pub(super) slow_peer_weight: f64,
    pub(super) slow_peer_threshold: f64,
    pub(super) slow_peer_decay: f64,
}

const DECAY_TO_ZERO: f64 = 0.01;
const MESH_WEIGHT: f64 = -0.7;
const MAX_IN_MESH_SCORE: f64 = 10.0;
const DECAY_EPOCH: f64 = 5.0;

/// base-consensus's `score_decay`: `(1 - decay_to_zero) ^ (1 / (duration / slot))`, with the
/// division in whole seconds.
fn score_decay(duration: Duration, slot: Duration) -> f64 {
    let times = duration.as_secs() / slot.as_secs();
    (1.0 - DECAY_TO_ZERO).powf(1.0 / times as f64)
}

impl TopicParams {
    /// base-consensus's `topic_score_params(block_time)`.
    pub(super) fn base(block_time: u64) -> Self {
        let slot = Duration::from_secs(block_time);
        let epoch = slot * 6;
        let invalid_decay_period = 50 * epoch;
        let decay_epoch = Duration::from_secs(DECAY_EPOCH as u64 * epoch.as_secs());
        let in_mesh_cap = 3600.0 / slot.as_secs_f64();
        let per_epoch = (epoch.as_secs() / slot.as_secs()) as f64;
        Self {
            topic_weight: 0.8,
            time_in_mesh_weight: MAX_IN_MESH_SCORE / in_mesh_cap,
            time_in_mesh_quantum: slot,
            time_in_mesh_cap: in_mesh_cap,
            first_message_deliveries_weight: 1.0,
            first_message_deliveries_decay: score_decay(20 * epoch, slot),
            first_message_deliveries_cap: 23.0,
            mesh_message_deliveries_weight: MESH_WEIGHT,
            mesh_message_deliveries_decay: score_decay(decay_epoch, slot),
            mesh_message_deliveries_cap: per_epoch * DECAY_EPOCH,
            mesh_message_deliveries_threshold: per_epoch * DECAY_EPOCH / 10.0,
            mesh_message_deliveries_window: Duration::from_secs(2),
            mesh_message_deliveries_activation: epoch * 4,
            mesh_failure_penalty_weight: MESH_WEIGHT,
            mesh_failure_penalty_decay: score_decay(decay_epoch, slot),
            invalid_message_deliveries_weight: -140.4475,
            invalid_message_deliveries_decay: score_decay(invalid_decay_period, slot),
        }
    }
}

impl ScoreParams {
    /// The light parameters for `block_time` seconds, with topic parameters on `topics` when
    /// topic scoring is enabled.
    pub(super) fn light(block_time: u64, topics: &[String], topic_scoring: bool) -> Self {
        let slot = Duration::from_secs(block_time);
        let epoch = slot * 6;
        Self {
            topics: if topic_scoring {
                topics.iter().map(|t| (t.clone(), TopicParams::base(block_time))).collect()
            } else {
                HashMap::new()
            },
            topic_score_cap: 34.0,
            app_specific_weight: 1.0,
            ip_colocation_factor_weight: -35.0,
            ip_colocation_factor_threshold: 10.0,
            behaviour_penalty_weight: -16.0,
            behaviour_penalty_threshold: 6.0,
            behaviour_penalty_decay: score_decay(epoch * 10, slot),
            decay_interval: slot,
            decay_to_zero: DECAY_TO_ZERO,
            retain_score: epoch * 100,
            slow_peer_weight: -0.2,
            slow_peer_threshold: 0.0,
            slow_peer_decay: 0.2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum MeshStatus {
    Active { graft_time: Instant, mesh_time: Duration },
    Inactive,
}

#[derive(Debug, Clone)]
struct TopicStats {
    mesh_status: MeshStatus,
    first_message_deliveries: f64,
    mesh_message_deliveries_active: bool,
    mesh_message_deliveries: f64,
    mesh_failure_penalty: f64,
    invalid_message_deliveries: f64,
}

impl Default for TopicStats {
    fn default() -> Self {
        Self {
            mesh_status: MeshStatus::Inactive,
            first_message_deliveries: 0.0,
            mesh_message_deliveries_active: false,
            mesh_message_deliveries: 0.0,
            mesh_failure_penalty: 0.0,
            invalid_message_deliveries: 0.0,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct PeerStats {
    /// `Some(expire)` once disconnected.
    disconnected: Option<Instant>,
    topics: HashMap<String, TopicStats>,
    known_ips: HashSet<IpAddr>,
    behaviour_penalty: f64,
    application_score: f64,
    slow_peer_penalty: f64,
}

impl PeerStats {
    fn topic_mut(&mut self, topic: &str, params: &ScoreParams) -> Option<&mut TopicStats> {
        if params.topics.contains_key(topic) {
            Some(self.topics.entry(topic.to_string()).or_default())
        } else {
            self.topics.get_mut(topic)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum DeliveryStatus {
    Unknown,
    Valid(Instant),
    Invalid,
    Ignored,
}

#[derive(Debug)]
struct DeliveryRecord {
    status: DeliveryStatus,
    peers: HashSet<Libp2pPeerId>,
    expires: Instant,
}

/// Why a message was rejected, as the score sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RejectReason {
    /// The application rejected it.
    Failed,
    /// The application ignored it.
    Ignored,
}

/// A score with its parts, for logs and the diff adapter.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct ScoreReport {
    pub(super) score: f64,
    pub(super) topic: f64,
    pub(super) ip_colocation: f64,
    pub(super) behaviour: f64,
    pub(super) slow: f64,
}

/// The peer score table.
#[derive(Debug)]
pub(super) struct PeerScore {
    pub(super) params: ScoreParams,
    peers: HashMap<Libp2pPeerId, PeerStats>,
    peer_ips: HashMap<IpAddr, HashSet<Libp2pPeerId>>,
    deliveries: HashMap<Mid, DeliveryRecord>,
}

impl PeerScore {
    pub(super) fn new(params: ScoreParams) -> Self {
        Self { params, peers: HashMap::new(), peer_ips: HashMap::new(), deliveries: HashMap::new() }
    }

    /// The score of `peer` (0 for an unknown peer).
    pub(super) fn score(&self, peer: &Libp2pPeerId) -> f64 {
        self.report(peer).score
    }

    /// The score of `peer` with its parts.
    pub(super) fn report(&self, peer: &Libp2pPeerId) -> ScoreReport {
        let mut report = ScoreReport::default();
        let Some(stats) = self.peers.get(peer) else { return report };
        for (topic, ts) in &stats.topics {
            let Some(tp) = self.params.topics.get(topic) else { continue };
            let mut topic_score = 0.0;
            if let MeshStatus::Active { mesh_time, .. } = ts.mesh_status {
                let p1 = (mesh_time.as_secs_f64() / tp.time_in_mesh_quantum.as_secs_f64())
                    .min(tp.time_in_mesh_cap);
                topic_score += p1 * tp.time_in_mesh_weight;
            }
            topic_score += ts.first_message_deliveries.min(tp.first_message_deliveries_cap)
                * tp.first_message_deliveries_weight;
            if ts.mesh_message_deliveries_active
                && ts.mesh_message_deliveries < tp.mesh_message_deliveries_threshold
                && tp.mesh_message_deliveries_weight != 0.0
            {
                let deficit = tp.mesh_message_deliveries_threshold - ts.mesh_message_deliveries;
                topic_score += deficit * deficit * tp.mesh_message_deliveries_weight;
            }
            topic_score += ts.mesh_failure_penalty * tp.mesh_failure_penalty_weight;
            topic_score += ts.invalid_message_deliveries
                * ts.invalid_message_deliveries
                * tp.invalid_message_deliveries_weight;
            report.topic += topic_score * tp.topic_weight;
        }
        if self.params.topic_score_cap > 0.0 && report.topic > self.params.topic_score_cap {
            report.topic = self.params.topic_score_cap;
        }
        report.score = report.topic + stats.application_score * self.params.app_specific_weight;
        for ip in &stats.known_ips {
            let peers_in_ip = self.peer_ips.get(ip).map_or(0, HashSet::len) as f64;
            if peers_in_ip > self.params.ip_colocation_factor_threshold
                && self.params.ip_colocation_factor_weight != 0.0
            {
                let surplus = peers_in_ip - self.params.ip_colocation_factor_threshold;
                report.ip_colocation += surplus * surplus * self.params.ip_colocation_factor_weight;
            }
        }
        if stats.behaviour_penalty > self.params.behaviour_penalty_threshold {
            let excess = stats.behaviour_penalty - self.params.behaviour_penalty_threshold;
            report.behaviour = excess * excess * self.params.behaviour_penalty_weight;
        }
        if stats.slow_peer_penalty > self.params.slow_peer_threshold {
            report.slow = (stats.slow_peer_penalty - self.params.slow_peer_threshold)
                * self.params.slow_peer_weight;
        }
        report.score += report.ip_colocation + report.behaviour + report.slow;
        report
    }

    pub(super) fn add_penalty(&mut self, peer: &Libp2pPeerId, count: usize) {
        if let Some(stats) = self.peers.get_mut(peer) {
            stats.behaviour_penalty += count as f64;
        }
    }

    /// One decay interval: decays every counter and forgets expired disconnected peers.
    pub(super) fn refresh(&mut self, now: Instant) {
        let params = &self.params;
        let peer_ips = &mut self.peer_ips;
        self.peers.retain(|peer, stats| {
            if let Some(expire) = stats.disconnected {
                if now > expire {
                    for ip in &stats.known_ips {
                        if let Some(set) = peer_ips.get_mut(ip) {
                            set.remove(peer);
                        }
                    }
                    return false;
                }
                return true;
            }
            for (topic, ts) in &mut stats.topics {
                let Some(tp) = params.topics.get(topic) else { continue };
                let decay = |value: &mut f64, factor: f64| {
                    *value *= factor;
                    if *value < params.decay_to_zero {
                        *value = 0.0;
                    }
                };
                decay(&mut ts.first_message_deliveries, tp.first_message_deliveries_decay);
                decay(&mut ts.mesh_message_deliveries, tp.mesh_message_deliveries_decay);
                decay(&mut ts.mesh_failure_penalty, tp.mesh_failure_penalty_decay);
                decay(&mut ts.invalid_message_deliveries, tp.invalid_message_deliveries_decay);
                if let MeshStatus::Active { graft_time, ref mut mesh_time } = ts.mesh_status {
                    *mesh_time = now.saturating_duration_since(graft_time);
                    if *mesh_time > tp.mesh_message_deliveries_activation {
                        ts.mesh_message_deliveries_active = true;
                    }
                }
            }
            stats.behaviour_penalty *= params.behaviour_penalty_decay;
            if stats.behaviour_penalty < params.decay_to_zero {
                stats.behaviour_penalty = 0.0;
            }
            stats.slow_peer_penalty *= params.slow_peer_decay;
            if stats.slow_peer_penalty < params.decay_to_zero {
                stats.slow_peer_penalty = 0.0;
            }
            true
        });
        self.peer_ips.retain(|_, set| !set.is_empty());
        self.deliveries.retain(|_, record| record.expires > now);
    }

    pub(super) fn add_peer(&mut self, peer: &Libp2pPeerId) {
        self.peers.entry(peer.clone()).or_default().disconnected = None;
    }

    pub(super) fn add_ip(&mut self, peer: &Libp2pPeerId, ip: IpAddr) {
        let stats = self.peers.entry(peer.clone()).or_default();
        stats.disconnected = None;
        stats.known_ips.insert(ip);
        self.peer_ips.entry(ip).or_default().insert(peer.clone());
    }

    pub(super) fn remove_ip(&mut self, peer: &Libp2pPeerId, ip: &IpAddr) {
        if let Some(stats) = self.peers.get_mut(peer) {
            stats.known_ips.remove(ip);
            if let Some(set) = self.peer_ips.get_mut(ip) {
                set.remove(peer);
            }
        }
    }

    pub(super) fn failed_message_slow_peer(&mut self, peer: &Libp2pPeerId) {
        if let Some(stats) = self.peers.get_mut(peer) {
            stats.slow_peer_penalty += 1.0;
        }
    }

    /// The peer disconnected: a peer with a positive score is forgotten, others are retained
    /// (with mesh failure penalties applied) for `retain_score`.
    pub(super) fn remove_peer(&mut self, peer: &Libp2pPeerId, now: Instant) {
        if self.score(peer) > 0.0 {
            if let Some(stats) = self.peers.remove(peer) {
                for ip in &stats.known_ips {
                    if let Some(set) = self.peer_ips.get_mut(ip) {
                        set.remove(peer);
                    }
                }
            }
            return;
        }
        let params = &self.params;
        let Some(stats) = self.peers.get_mut(peer) else { return };
        for (topic, ts) in &mut stats.topics {
            ts.first_message_deliveries = 0.0;
            if let Some(tp) = params.topics.get(topic)
                && matches!(ts.mesh_status, MeshStatus::Active { .. })
                && ts.mesh_message_deliveries_active
                && ts.mesh_message_deliveries < tp.mesh_message_deliveries_threshold
            {
                let deficit = tp.mesh_message_deliveries_threshold - ts.mesh_message_deliveries;
                ts.mesh_failure_penalty += deficit * deficit;
            }
            ts.mesh_status = MeshStatus::Inactive;
            ts.mesh_message_deliveries_active = false;
        }
        stats.disconnected = Some(now + params.retain_score);
    }

    pub(super) fn graft(&mut self, peer: &Libp2pPeerId, topic: &str, now: Instant) {
        let params = &self.params;
        if let Some(ts) = self.peers.get_mut(peer).and_then(|s| s.topic_mut(topic, params)) {
            ts.mesh_status = MeshStatus::Active { graft_time: now, mesh_time: Duration::ZERO };
            ts.mesh_message_deliveries_active = false;
        }
    }

    pub(super) fn prune(&mut self, peer: &Libp2pPeerId, topic: &str) {
        let params = &self.params;
        if let Some(ts) = self.peers.get_mut(peer).and_then(|s| s.topic_mut(topic, params)) {
            let threshold = params.topics[topic].mesh_message_deliveries_threshold;
            if ts.mesh_message_deliveries_active && ts.mesh_message_deliveries < threshold {
                let deficit = threshold - ts.mesh_message_deliveries;
                ts.mesh_failure_penalty += deficit * deficit;
            }
            ts.mesh_message_deliveries_active = false;
            ts.mesh_status = MeshStatus::Inactive;
        }
    }

    fn record(&mut self, id: &Mid, now: Instant) -> &mut DeliveryRecord {
        self.deliveries.entry(id.clone()).or_insert_with(|| DeliveryRecord {
            status: DeliveryStatus::Unknown,
            peers: HashSet::new(),
            expires: now + DELIVERY_RECORD_TTL,
        })
    }

    /// A new message passed gossipsub's own checks and awaits validation.
    pub(super) fn validate_message(&mut self, id: &Mid, now: Instant) {
        self.record(id, now);
    }

    /// The message was accepted; `from` delivered it first.
    pub(super) fn deliver_message(
        &mut self,
        from: &Libp2pPeerId,
        id: &Mid,
        topic: &str,
        now: Instant,
    ) {
        self.mark_first_delivery(from, topic);
        let record = self.record(id, now);
        if record.status != DeliveryStatus::Unknown {
            return;
        }
        record.status = DeliveryStatus::Valid(now);
        let peers: Vec<_> = record.peers.iter().filter(|p| *p != from).cloned().collect();
        for peer in peers {
            self.mark_duplicate_delivery(&peer, topic, None, now);
        }
    }

    /// A message failed gossipsub's own checks (no message id).
    pub(super) fn reject_invalid_message(&mut self, from: &Libp2pPeerId, topic: &str) {
        self.mark_invalid_delivery(from, topic);
    }

    /// The application rejected or ignored a message.
    pub(super) fn reject_message(
        &mut self,
        from: &Libp2pPeerId,
        id: &Mid,
        topic: &str,
        reason: RejectReason,
        now: Instant,
    ) {
        let record = self.record(id, now);
        if record.status != DeliveryStatus::Unknown {
            return;
        }
        if reason == RejectReason::Ignored {
            record.status = DeliveryStatus::Ignored;
            record.peers.clear();
            return;
        }
        record.status = DeliveryStatus::Invalid;
        let peers: Vec<_> = record.peers.drain().collect();
        self.mark_invalid_delivery(from, topic);
        for peer in peers {
            self.mark_invalid_delivery(&peer, topic);
        }
    }

    /// `from` sent a message already seen.
    pub(super) fn duplicated_message(
        &mut self,
        from: &Libp2pPeerId,
        id: &Mid,
        topic: &str,
        now: Instant,
    ) {
        let record = self.record(id, now);
        if record.peers.contains(from) {
            return;
        }
        match record.status {
            DeliveryStatus::Unknown => {
                record.peers.insert(from.clone());
            }
            DeliveryStatus::Valid(validated) => {
                record.peers.insert(from.clone());
                self.mark_duplicate_delivery(from, topic, Some(validated), now);
            }
            DeliveryStatus::Invalid => self.mark_invalid_delivery(from, topic),
            DeliveryStatus::Ignored => {}
        }
    }

    fn mark_invalid_delivery(&mut self, peer: &Libp2pPeerId, topic: &str) {
        let params = &self.params;
        if let Some(ts) = self.peers.get_mut(peer).and_then(|s| s.topic_mut(topic, params)) {
            ts.invalid_message_deliveries += 1.0;
        }
    }

    fn mark_first_delivery(&mut self, peer: &Libp2pPeerId, topic: &str) {
        let params = &self.params;
        if let Some(ts) = self.peers.get_mut(peer).and_then(|s| s.topic_mut(topic, params)) {
            let tp = &params.topics[topic];
            ts.first_message_deliveries =
                (ts.first_message_deliveries + 1.0).min(tp.first_message_deliveries_cap);
            if let MeshStatus::Active { .. } = ts.mesh_status {
                ts.mesh_message_deliveries =
                    (ts.mesh_message_deliveries + 1.0).min(tp.mesh_message_deliveries_cap);
            }
        }
    }

    fn mark_duplicate_delivery(
        &mut self,
        peer: &Libp2pPeerId,
        topic: &str,
        validated: Option<Instant>,
        now: Instant,
    ) {
        let params = &self.params;
        if let Some(ts) = self.peers.get_mut(peer).and_then(|s| s.topic_mut(topic, params))
            && let MeshStatus::Active { .. } = ts.mesh_status
        {
            let tp = &params.topics[topic];
            let in_window = validated.is_none_or(|v| now <= v + tp.mesh_message_deliveries_window);
            if in_window {
                ts.mesh_message_deliveries =
                    (ts.mesh_message_deliveries + 1.0).min(tp.mesh_message_deliveries_cap);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(n: u8) -> Libp2pPeerId {
        Libp2pPeerId(vec![0, 1, n])
    }

    #[test]
    fn light_params_match_base_consensus() {
        // Values computed from base-consensus's formulas for a 2 s block time.
        let params = ScoreParams::light(2, &["t".into()], true);
        assert_eq!(params.decay_interval, Duration::from_secs(2));
        assert_eq!(params.retain_score, Duration::from_secs(1200));
        assert!((params.behaviour_penalty_decay - 0.99f64.powf(1.0 / 60.0)).abs() < 1e-15);
        let t = &params.topics["t"];
        assert_eq!(t.time_in_mesh_cap, 1800.0);
        assert_eq!(t.mesh_message_deliveries_cap, 30.0);
        assert_eq!(t.mesh_message_deliveries_threshold, 3.0);
        assert_eq!(t.mesh_message_deliveries_activation, Duration::from_secs(48));
        assert!((t.invalid_message_deliveries_decay - 0.99f64.powf(1.0 / 300.0)).abs() < 1e-15);
        assert!(ScoreParams::light(2, &["t".into()], false).topics.is_empty());
    }

    #[test]
    fn behaviour_colocation_and_topic_penalties() {
        let now = Instant::now();
        let mut score = PeerScore::new(ScoreParams::light(2, &["t".into()], false));
        let p = peer(1);
        score.add_peer(&p);
        score.add_penalty(&p, 7);
        // (7 - 6)^2 * -16
        assert_eq!(score.score(&p), -16.0);
        score.refresh(now);
        assert!(score.score(&p) > -16.0);
        // Eleven peers on one IP: each gets (11 - 10)^2 * -35.
        let ip: IpAddr = "10.0.0.1".parse().unwrap();
        for n in 10..21 {
            score.add_ip(&peer(n), ip);
        }
        assert_eq!(score.report(&peer(10)).ip_colocation, -35.0);
        // Without topic scoring an invalid message changes nothing.
        score.reject_message(&peer(10), &vec![1], "t", RejectReason::Failed, now);
        assert_eq!(score.report(&peer(10)).topic, 0.0);
        // With it: one invalid delivery is 1 * -140.4475 * 0.8.
        let mut topical = PeerScore::new(ScoreParams::light(2, &["t".into()], true));
        topical.add_peer(&p);
        topical.reject_message(&p, &vec![1], "t", RejectReason::Failed, now);
        assert!((topical.score(&p) - -140.4475 * 0.8).abs() < 1e-9);
        // A disconnected peer with a negative score is retained, then forgotten.
        topical.remove_peer(&p, now);
        assert!(topical.score(&p) < 0.0);
        topical.refresh(now + Duration::from_secs(1201));
        assert_eq!(topical.score(&p), 0.0);
    }
}
