//! The libp2p ops of the CL differential fuzz adapter (`tiger cl-diff-adapter`, see
//! `crate::Adapter`), agreed with the CL p2p fuzz harness:
//!
//! - `{"op":"enr","enr":"enr:.."}` → `{"accept":bool,"reason":".."}`: base-consensus's admission
//!   of a discovered record for the chain of the last `reset` (the reasons are
//!   `EnrValidation`'s Display, `invalid record: ..` for a record that does not parse or verify,
//!   and `no tcp socket` for an admitted record the gossip driver would not dial).
//! - `{"op":"peer","peer":"<any id>","event":E,..}` → `{"score","graylisted","banned",
//!   "topic","ip_colocation","behaviour","slow"}`: one event on a peer's score under
//!   base-consensus's parameters, then the peer's state. Events: `connect` (`ip`),
//!   `disconnect`, `graft` and `prune` (`topic`), `graft_in_backoff`
//!   (`within_flood_threshold`), `broken_promises` (`count`), `slow_peer` (`count`), `decay`
//!   (`ticks`: that many decay intervals, the only clock), `deliver`, `duplicate` and
//!   `invalid_message` (`topic`), and `inspect` (base-consensus's ban check).
//!
//! `reset` takes `ban` (bool), `scoring` (`off|light`) and `topic_scoring` (bool), defaulting
//! to base-consensus's flags.

use std::{
    collections::HashMap,
    net::IpAddr,
    time::{Duration, Instant},
};

use base_common_genesis::RollupConfig;
use serde_json::{Value, json};

use super::{
    Libp2pArgs, Libp2pPeerId, ScoreLevel,
    enr::{dial_target, parse_enr, validate},
    score::{GRAYLIST_THRESHOLD, PeerScore, RejectReason, ScoreParams},
};

/// The block topics with topic score parameters when topic scoring is on.
fn block_topics(chain_id: u64) -> Vec<String> {
    (0..crate::BLOCK_TOPICS).map(|n| format!("/optimism/{chain_id}/{n}/blocks")).collect()
}

/// Peer scores and ENR admission for one `reset`.
#[derive(Debug)]
pub struct Libp2pAdapter {
    chain_id: u64,
    block_time: u64,
    score: Option<PeerScore>,
    /// Ban threshold and duration (`--p2p.ban.*`) when bans are on.
    ban: Option<(f64, Duration)>,
    banned: HashMap<Libp2pPeerId, Instant>,
    /// Each peer's connection IPs, removed again on `disconnect` as the router does.
    ips: HashMap<Libp2pPeerId, Vec<IpAddr>>,
    /// The virtual clock, advanced only by `decay`.
    now: Instant,
    next_message: u64,
}

impl Libp2pAdapter {
    /// The state after `{"op":"reset",..}` with `rollup`.
    pub fn reset(rollup: &RollupConfig, request: &Value) -> Result<Self, String> {
        let defaults = Libp2pArgs::default();
        let scoring = match request["scoring"].as_str() {
            None => defaults.scoring,
            Some("off" | "none") => ScoreLevel::Off,
            Some("light") => ScoreLevel::Light,
            Some(other) => return Err(format!("scoring: expected off or light, got {other:?}")),
        };
        let topic_scoring = request["topic_scoring"].as_bool().unwrap_or(defaults.topic_scoring);
        let ban = request["ban"].as_bool().unwrap_or(defaults.ban_peers).then(|| {
            (defaults.ban_threshold as f64, Duration::from_secs(defaults.ban_duration_minutes * 60))
        });
        let chain_id = rollup.l2_chain_id.id();
        let block_time = rollup.block_time.max(1);
        let score = (scoring == ScoreLevel::Light).then(|| {
            PeerScore::new(ScoreParams::light(block_time, &block_topics(chain_id), topic_scoring))
        });
        Ok(Self {
            chain_id,
            block_time,
            score,
            ban,
            banned: HashMap::new(),
            ips: HashMap::new(),
            now: Instant::now(),
            next_message: 0,
        })
    }

    /// Answers an `enr` or `peer` request.
    pub fn handle(&mut self, op: &str, request: &Value) -> Result<Value, String> {
        match op {
            "enr" => Ok(self.enr(request["enr"].as_str().ok_or("missing enr")?)),
            "peer" => self.peer(request),
            _ => Err(format!("unknown op {op:?}")),
        }
    }

    fn enr(&self, text: &str) -> Value {
        let (accept, reason) = match parse_enr(text) {
            Err(error) => (false, format!("invalid record: {error}")),
            Ok(enr) => match validate(&enr, self.chain_id) {
                Err(rejection) => (false, rejection.to_string()),
                Ok(()) if dial_target(&enr).is_none() => (false, "no tcp socket".to_owned()),
                Ok(()) => (true, "Valid ENR".to_owned()),
            },
        };
        json!({ "accept": accept, "reason": reason })
    }

    fn fresh_message(&mut self) -> Vec<u8> {
        self.next_message += 1;
        self.next_message.to_be_bytes().to_vec()
    }

    fn peer(&mut self, request: &Value) -> Result<Value, String> {
        let peer =
            Libp2pPeerId(request["peer"].as_str().ok_or("missing peer")?.as_bytes().to_vec());
        let event = request["event"].as_str().ok_or("missing event")?;
        let topic = || request["topic"].as_str().ok_or_else(|| format!("{event}: missing topic"));
        let count = || request["count"].as_u64().ok_or_else(|| format!("{event}: missing count"));
        let now = self.now;
        if event == "decay" {
            let ticks = request["ticks"].as_u64().ok_or("decay: missing ticks")?;
            for _ in 0..ticks.min(1_000_000) {
                self.now += Duration::from_secs(self.block_time);
                if let Some(score) = &mut self.score {
                    score.refresh(self.now);
                }
            }
            let now = self.now;
            self.banned.retain(|_, until| *until > now);
        } else if event == "inspect" {
            if let Some((threshold, duration)) = self.ban
                && self.score.as_ref().is_some_and(|s| s.score(&peer) < threshold)
            {
                self.banned.insert(peer.clone(), now + duration);
            }
        } else if let Some(score) = &mut self.score {
            match event {
                "connect" => {
                    let ip: IpAddr = request["ip"]
                        .as_str()
                        .ok_or("connect: missing ip")?
                        .parse()
                        .map_err(|e| format!("connect: ip: {e}"))?;
                    score.add_ip(&peer, ip);
                    self.ips.entry(peer.clone()).or_default().push(ip);
                }
                "disconnect" => {
                    for ip in self.ips.remove(&peer).unwrap_or_default() {
                        score.remove_ip(&peer, &ip);
                    }
                    score.remove_peer(&peer, now);
                }
                "graft" => score.graft(&peer, topic()?, now),
                "prune" => score.prune(&peer, topic()?),
                // rust-libp2p's GRAFT during backoff: 1 penalty, 2 within the flood threshold.
                "graft_in_backoff" => {
                    let within = request["within_flood_threshold"].as_bool().unwrap_or(false);
                    score.add_penalty(&peer, if within { 2 } else { 1 });
                }
                "broken_promises" => score.add_penalty(&peer, count()? as usize),
                "slow_peer" => {
                    (0..count()?.min(1_000_000)).for_each(|_| score.failed_message_slow_peer(&peer))
                }
                "deliver" | "duplicate" | "invalid_message" => {
                    let topic = topic()?.to_owned();
                    let id = self.fresh_message();
                    let score = self.score.as_mut().expect("checked above");
                    score.validate_message(&id, now);
                    match event {
                        "deliver" => score.deliver_message(&peer, &id, &topic, now),
                        "invalid_message" => {
                            score.reject_message(&peer, &id, &topic, RejectReason::Failed, now)
                        }
                        _ => {
                            // First delivered by another peer, then repeated by this one.
                            let first = Libp2pPeerId(b"\0first-deliverer".to_vec());
                            score.deliver_message(&first, &id, &topic, now);
                            score.duplicated_message(&peer, &id, &topic, now);
                        }
                    }
                }
                other => return Err(format!("unknown peer event {other:?}")),
            }
        } else if !matches!(
            event,
            "connect"
                | "disconnect"
                | "graft"
                | "prune"
                | "graft_in_backoff"
                | "broken_promises"
                | "slow_peer"
                | "deliver"
                | "duplicate"
                | "invalid_message"
        ) {
            return Err(format!("unknown peer event {event:?}"));
        }
        let report = self.score.as_ref().map(|s| s.report(&peer)).unwrap_or_default();
        Ok(json!({
            "score": report.score,
            "graylisted": self.score.is_some() && report.score < GRAYLIST_THRESHOLD,
            "banned": self.banned.contains_key(&peer),
            "topic": report.topic,
            "ip_colocation": report.ip_colocation,
            "behaviour": report.behaviour,
            "slow": report.slow,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter(reset: Value) -> Libp2pAdapter {
        let rollup: RollupConfig =
            serde_json::from_str(include_str!("../../res/rollup-8453.json")).unwrap();
        Libp2pAdapter::reset(&rollup, &reset).unwrap()
    }

    fn peer(a: &mut Libp2pAdapter, peer: &str, event: Value) -> Value {
        let mut request = event;
        request["peer"] = peer.into();
        a.handle("peer", &request).unwrap()
    }

    /// Eleven peers on one IP pass the colocation threshold of 10 by one: −35 each; six
    /// GRAFTs-in-backoff within the flood threshold (12 penalties) exceed the behaviour
    /// threshold of 6 by 6: −16·36 = −576, graylisted, and banned at inspect only with ban on.
    #[test]
    fn scores_follow_base_consensus_light_params() {
        let mut a = adapter(json!({ "ban": true }));
        for n in 0..11 {
            peer(&mut a, &format!("p{n}"), json!({ "event": "connect", "ip": "10.0.0.1" }));
        }
        let r = peer(&mut a, "p0", json!({ "event": "inspect" }));
        assert_eq!(r["ip_colocation"], -35.0);
        assert_eq!(r["graylisted"], false);
        for _ in 0..6 {
            peer(
                &mut a,
                "p1",
                json!({ "event": "graft_in_backoff", "within_flood_threshold": true }),
            );
        }
        let r = peer(&mut a, "p1", json!({ "event": "inspect" }));
        assert_eq!(r["behaviour"], -576.0);
        assert_eq!(r["score"], -611.0);
        assert_eq!((r["graylisted"].as_bool(), r["banned"].as_bool()), (Some(true), Some(true)));

        let mut no_ban = adapter(json!({}));
        no_ban
            .handle("peer", &json!({ "peer": "x", "event": "connect", "ip": "10.0.0.2" }))
            .unwrap();
        peer(&mut no_ban, "x", json!({ "event": "broken_promises", "count": 20 }));
        let r = peer(&mut no_ban, "x", json!({ "event": "inspect" }));
        assert_eq!(r["banned"], false);
        assert_eq!(r["behaviour"], -16.0 * 14.0 * 14.0);
        // Slow-peer penalties decay by 0.2 per interval.
        peer(&mut no_ban, "x", json!({ "event": "slow_peer", "count": 5 }));
        let r = peer(&mut no_ban, "x", json!({ "event": "decay", "ticks": 1 }));
        assert!((r["slow"].as_f64().unwrap() - -0.2).abs() < 1e-12);
        // With scoring off nothing scores.
        let mut off = adapter(json!({ "scoring": "off" }));
        let r = peer(&mut off, "x", json!({ "event": "broken_promises", "count": 20 }));
        assert_eq!((r["score"].as_f64(), r["graylisted"].as_bool()), (Some(0.0), Some(false)));
    }

    /// A peer retained after disconnecting (score <= 0) no longer counts toward its IP's
    /// colocation, as rust-libp2p removes the IP on connection close.
    #[test]
    fn disconnect_releases_the_peers_ip() {
        let mut a = adapter(json!({}));
        for n in 0..11 {
            peer(&mut a, &format!("p{n}"), json!({ "event": "connect", "ip": "10.0.0.1" }));
        }
        for n in 0..3 {
            peer(&mut a, &format!("p{n}"), json!({ "event": "disconnect" }));
        }
        let r = peer(&mut a, "new", json!({ "event": "connect", "ip": "10.0.0.1" }));
        assert_eq!(r["ip_colocation"], 0.0);
    }

    #[test]
    fn admits_records_of_our_chain_with_a_tcp_socket() {
        let a = adapter(json!({}));
        for enr in super::super::bootnodes::default_bootnodes(8453) {
            assert_eq!(a.enr(enr)["accept"], true, "{enr}");
        }
        for enr in super::super::bootnodes::default_bootnodes(84532) {
            let reply = a.enr(enr);
            assert_eq!(reply["accept"], false);
            assert_eq!(reply["reason"], "Invalid Chain ID: 84532");
        }
        assert!(a.enr("enr:-bad")["reason"].as_str().unwrap().starts_with("invalid record"));
        // An IPv6-only record (ip6 + tcp6) is dialed through its tcp6 socket.
        let ipv6 = "enr:-Kq4QJGBwAmyzZCDiMMBDbvanxR2MvDDfZ1wZnq2-z-DPmJWX7irHysFJ3rBIYdyVD_NixI8JFWPfcPzOk7kB2UfQLOF1OBKp7iCaWSCdjSDaXA2kP0AAAAAAAAAAAAAAAAAAAGHb3BzdGFja4OFQgCJc2VjcDI1NmsxoQPn0hY5fsprMDj-q1LAnQAjoL72gtcIPw0UjJFXR8rbAoR0Y3A2giOMg3VkcIImKQ";
        assert_eq!(a.enr(ipv6), json!({ "accept": true, "reason": "Valid ENR" }));
        // The prefix is optional; base64 padding is refused.
        let bootnode = super::super::bootnodes::default_bootnodes(8453)[0];
        assert_eq!(a.enr(&bootnode[4..])["accept"], true);
        assert!(
            a.enr(&format!("{bootnode}=="))["reason"]
                .as_str()
                .unwrap()
                .starts_with("invalid record")
        );
    }
}
