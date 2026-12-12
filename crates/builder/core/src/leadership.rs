//! Follows the consensus node's sequencer leadership so leader-only work can be gated on it.
//!
//! Only the active sequencer builds blocks, so its transaction events are the ones worth
//! journaling; every other builder would journal the same forwarded transactions again. And
//! only its mempool's verdicts are the ones users should get. The probe here asks the local
//! consensus node `admin_sequencerActive`, opens the transaction event gate only while the
//! answer is `true`, and sets the mempool's leader bit to it. Leadership is read from the
//! consensus node rather than configured, because it moves between sequencers at runtime
//! without a redeploy.

use core::{fmt, time::Duration};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use alloy_rpc_client::RpcClient;
use base_mempool_rpc::LEADER_POLL_INTERVAL;
use base_observability_events::TransactionEventGate;
use tokio::{task::JoinHandle, time::MissedTickBehavior};
use tracing::{info, warn};
use url::Url;

use crate::BuilderMetrics;

/// Where and how often to ask the consensus node whether this sequencer is active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SequencerLeadershipConfig {
    /// HTTP RPC endpoint of the consensus node serving `admin_sequencerActive`.
    pub consensus_url: Url,
    /// Time between two `admin_sequencerActive` requests, and the longest one may take before
    /// it counts as failed.
    pub poll_interval: Duration,
}

impl SequencerLeadershipConfig {
    /// Default time between two `admin_sequencerActive` requests: [`LEADER_POLL_INTERVAL`].
    pub const DEFAULT_POLL_INTERVAL: Duration = LEADER_POLL_INTERVAL;

    /// Probes `consensus_url` at the default interval.
    pub const fn new(consensus_url: Url) -> Self {
        Self { consensus_url, poll_interval: Self::DEFAULT_POLL_INTERVAL }
    }
}

/// The probe's hold on the mempool's leader bit. It clears the bit when dropped, so a probe
/// whose task ends, whatever the reason, leaves a replica that does not lead.
#[derive(Debug)]
pub struct LeaderBitWriter(pub Arc<AtomicBool>);

impl LeaderBitWriter {
    /// Sets the bit to the consensus node's last answer, or to `false` when the probe gives up.
    pub fn set(&self, leader: bool) {
        self.0.store(leader, Ordering::Relaxed);
    }
}

impl Drop for LeaderBitWriter {
    fn drop(&mut self) {
        self.set(false);
    }
}

/// Polls `admin_sequencerActive` on the consensus node, opens the transaction event gate only
/// while this sequencer is active, and keeps the mempool's leader bit to the last answer.
///
/// The gate is left as found until the first answer arrives. A request that fails or times out
/// keeps the last answer for the gate, so a consensus node that stops answering does not flip
/// it. The leader bit keeps the last answer until [`Self::MAX_FAILURES`] requests in a row fail,
/// then goes `false`: a sequencer that cannot tell it leads for that long answers as one that
/// does not. The failures are counted in
/// `base_builder_sequencer_leadership_poll_errors_total` and the first one of a streak is
/// logged. Dropping the probe stops polling, leaves the gate as it is, and clears the bit.
#[derive(Debug)]
pub struct SequencerLeadershipProbe {
    task: JoinHandle<()>,
}

impl SequencerLeadershipProbe {
    /// Consecutive failed requests that clear the leader bit: 1 to 1.5 s of silence at the
    /// default interval, from 1 s when requests fail at once to 1.5 s when each times out after
    /// one interval and the next tick, delayed, fires at once. A consensus node that pauses for less keeps its replica leading, as
    /// clearing the bit would make the ingress answer every submission `no_leader` meanwhile.
    /// Holding a stale `true` that long through a real handover costs little: every replica pools
    /// every transaction, and the new leader's replica answers `leader: true` as soon as its own
    /// probe succeeds, so the ingress takes its verdicts too.
    pub const MAX_FAILURES: u32 = 3;

    /// Starts polling on the current Tokio runtime.
    ///
    /// # Errors
    ///
    /// Returns an error when `config.poll_interval` is zero, which would make the probe spin
    /// on the consensus node.
    pub fn spawn(
        config: SequencerLeadershipConfig,
        gate: TransactionEventGate,
        leader: Arc<AtomicBool>,
    ) -> eyre::Result<Self> {
        if config.poll_interval.is_zero() {
            eyre::bail!("sequencer leadership poll interval must not be zero");
        }
        let client = RpcClient::builder().http(config.consensus_url.clone());
        let task = tokio::spawn(Self::run(config, client, gate, LeaderBitWriter(leader)));
        Ok(Self { task })
    }

    async fn run(
        config: SequencerLeadershipConfig,
        client: RpcClient,
        gate: TransactionEventGate,
        leader: LeaderBitWriter,
    ) {
        let mut interval = tokio::time::interval(config.poll_interval);
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut last_answer: Option<bool> = None;
        let mut failures = 0u32;
        loop {
            interval.tick().await;
            let request = client.request::<_, bool>("admin_sequencerActive", ());
            let answer = match tokio::time::timeout(config.poll_interval, request).await {
                Ok(Ok(active)) => active,
                Ok(Err(error)) => {
                    Self::record_failure(&mut failures, &leader, &config, &error);
                    continue;
                }
                Err(_) => {
                    Self::record_failure(&mut failures, &leader, &config, &"request timed out");
                    continue;
                }
            };
            leader.set(answer);
            if failures > 0 {
                failures = 0;
                info!(consensus_url = %config.consensus_url, "sequencer leadership probe recovered");
            }
            if last_answer != Some(answer) {
                info!(
                    active = answer,
                    "sequencer leadership changed; transaction event gate follows"
                );
                gate.set_open(answer);
                BuilderMetrics::sequencer_active().set(f64::from(u8::from(answer)));
                last_answer = Some(answer);
            }
        }
    }

    fn record_failure(
        failures: &mut u32,
        leader: &LeaderBitWriter,
        config: &SequencerLeadershipConfig,
        error: &dyn fmt::Display,
    ) {
        BuilderMetrics::sequencer_leadership_poll_errors_total().increment(1);
        *failures = failures.saturating_add(1);
        if *failures == 1 {
            warn!(
                consensus_url = %config.consensus_url,
                error = %error,
                "could not read sequencer leadership; the event gate and the mempool keep the last known answer"
            );
        }
        if *failures == Self::MAX_FAILURES {
            leader.set(false);
            warn!(
                consensus_url = %config.consensus_url,
                failures = *failures,
                "sequencer leadership unread for too long; the mempool is not leader"
            );
        }
    }
}

impl Drop for SequencerLeadershipProbe {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use jsonrpsee::{
        server::{Server, ServerHandle},
        types::ErrorObjectOwned,
    };

    use super::*;

    /// A consensus node whose `admin_sequencerActive` answer the test controls. `None` answers
    /// an error, as a node whose admin API is unavailable does.
    struct FakeConsensusNode {
        url: Url,
        active: Arc<Mutex<Option<bool>>>,
        _server: ServerHandle,
    }

    impl FakeConsensusNode {
        async fn start(active: Option<bool>) -> Self {
            let active = Arc::new(Mutex::new(active));
            let mut module = jsonrpsee::RpcModule::new(Arc::clone(&active));
            module
                .register_method("admin_sequencerActive", |_, active, _| {
                    active.lock().unwrap().ok_or_else(|| {
                        ErrorObjectOwned::owned(-32601, "admin API unavailable", None::<()>)
                    })
                })
                .unwrap();
            let server = Server::builder().build("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", server.local_addr().unwrap()).parse().unwrap();
            Self { url, active, _server: server.start(module) }
        }

        fn answer(&self, active: Option<bool>) {
            *self.active.lock().unwrap() = active;
        }

        fn config(&self) -> SequencerLeadershipConfig {
            SequencerLeadershipConfig {
                consensus_url: self.url.clone(),
                poll_interval: Duration::from_millis(25),
            }
        }
    }

    async fn wait_until(gate: &TransactionEventGate, open: bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while gate.is_open() != open {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("gate did not become open={open}"));
    }

    #[tokio::test]
    async fn gate_follows_the_consensus_node_answer() {
        let node = FakeConsensusNode::start(Some(false)).await;
        let gate = TransactionEventGate::default();
        let _probe =
            SequencerLeadershipProbe::spawn(node.config(), gate.clone(), Arc::default()).unwrap();

        wait_until(&gate, false).await;

        node.answer(Some(true));
        wait_until(&gate, true).await;

        node.answer(Some(false));
        wait_until(&gate, false).await;
    }

    #[tokio::test]
    async fn failed_requests_keep_the_last_answer() {
        let node = FakeConsensusNode::start(None).await;
        let gate = TransactionEventGate::default();
        let _probe =
            SequencerLeadershipProbe::spawn(node.config(), gate.clone(), Arc::default()).unwrap();

        // Errors before any answer leave the gate as found.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(gate.is_open());

        node.answer(Some(false));
        wait_until(&gate, false).await;

        // Errors after an answer keep that answer.
        node.answer(None);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!gate.is_open());
    }

    #[tokio::test]
    async fn zero_poll_interval_is_rejected() {
        let node = FakeConsensusNode::start(Some(false)).await;
        let gate = TransactionEventGate::default();
        let config = SequencerLeadershipConfig { poll_interval: Duration::ZERO, ..node.config() };

        let error =
            SequencerLeadershipProbe::spawn(config, gate.clone(), Arc::default()).unwrap_err();
        assert!(error.to_string().contains("poll interval"), "{error}");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(gate.is_open(), "a rejected probe must not touch the gate");
    }

    #[tokio::test]
    async fn dropping_the_probe_stops_polling() {
        let node = FakeConsensusNode::start(Some(false)).await;
        let gate = TransactionEventGate::default();
        let probe =
            SequencerLeadershipProbe::spawn(node.config(), gate.clone(), Arc::default()).unwrap();
        wait_until(&gate, false).await;

        drop(probe);
        node.answer(Some(true));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!gate.is_open(), "a dropped probe must not keep driving the gate");
    }
}
