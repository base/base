//! Follows the consensus node's sequencer leadership so leader-only work can be gated on it.
//!
//! Only the active sequencer builds blocks, so its transaction events are the ones worth
//! journaling; every other builder would journal the same forwarded transactions again. And
//! only its mempool's verdicts are the ones users should get. The probe here asks the local
//! consensus node `admin_sequencerActive`, opens the transaction event gate only while the
//! answer is `true`, and sets the mempool's leader bit to it. Leadership is read from the
//! consensus node rather than configured, because it moves between sequencers at runtime
//! without a redeploy.

use core::time::Duration;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use alloy_rpc_client::RpcClient;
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
    /// it counts as failed: the leader bit is never older than two intervals.
    pub poll_interval: Duration,
}

impl SequencerLeadershipConfig {
    /// Default time between two `admin_sequencerActive` requests. Leadership moves rarely, and
    /// the request is answered locally, so this bounds the events leaked or lost around a
    /// transfer to a few blocks.
    pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(500);

    /// Probes `consensus_url` at the default interval.
    pub const fn new(consensus_url: Url) -> Self {
        Self { consensus_url, poll_interval: Self::DEFAULT_POLL_INTERVAL }
    }
}

/// The probe's hold on the mempool's leader bit. It clears the bit when dropped, so a probe
/// whose task ends, whatever the reason, leaves a copy that does not lead.
#[derive(Debug)]
pub struct LeaderBitWriter(pub Arc<AtomicBool>);

impl LeaderBitWriter {
    /// Sets the bit to the consensus node's last answer, `false` when it gave none.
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
/// it, but sets the leader bit to `false`: a sequencer that cannot tell it leads answers as one
/// that does not. The failures are counted in
/// `base_builder_sequencer_leadership_poll_errors_total` and the first one of a streak is
/// logged. Dropping the probe stops polling, leaves the gate as it is, and clears the bit.
#[derive(Debug)]
pub struct SequencerLeadershipProbe {
    task: JoinHandle<()>,
}

impl SequencerLeadershipProbe {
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
        let mut failing = false;
        loop {
            interval.tick().await;
            let request = client.request::<_, bool>("admin_sequencerActive", ());
            let answer = match tokio::time::timeout(config.poll_interval, request).await {
                Ok(Ok(active)) => active,
                Ok(Err(error)) => {
                    leader.set(false);
                    Self::record_failure(&mut failing, &config.consensus_url, &error.to_string());
                    continue;
                }
                Err(_) => {
                    leader.set(false);
                    Self::record_failure(&mut failing, &config.consensus_url, "request timed out");
                    continue;
                }
            };
            leader.set(answer);
            if failing {
                failing = false;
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

    fn record_failure(failing: &mut bool, consensus_url: &Url, error: &str) {
        BuilderMetrics::sequencer_leadership_poll_errors_total().increment(1);
        if !*failing {
            *failing = true;
            warn!(
                consensus_url = %consensus_url,
                error = %error,
                "could not read sequencer leadership; the event gate keeps the last known answer, the mempool is not leader"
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

    /// A consensus node whose `admin_sequencerActive` answer, and how long it takes to give
    /// it, the test controls. `None` answers an error, as a node whose admin API is unavailable
    /// does.
    struct FakeConsensusNode {
        url: Url,
        active: Arc<Mutex<Option<bool>>>,
        delay: Arc<Mutex<Duration>>,
        _server: ServerHandle,
    }

    impl FakeConsensusNode {
        async fn start(active: Option<bool>) -> Self {
            let active = Arc::new(Mutex::new(active));
            let delay = Arc::new(Mutex::new(Duration::ZERO));
            let mut module = jsonrpsee::RpcModule::new((Arc::clone(&active), Arc::clone(&delay)));
            module
                .register_async_method("admin_sequencerActive", |_, node, _| async move {
                    let delay = *node.1.lock().unwrap();
                    tokio::time::sleep(delay).await;
                    let active = *node.0.lock().unwrap();
                    active.ok_or_else(|| {
                        ErrorObjectOwned::owned(-32601, "admin API unavailable", None::<()>)
                    })
                })
                .unwrap();
            let server = Server::builder().build("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", server.local_addr().unwrap()).parse().unwrap();
            Self { url, active, delay, _server: server.start(module) }
        }

        fn answer(&self, active: Option<bool>) {
            *self.active.lock().unwrap() = active;
        }

        fn answer_after(&self, delay: Duration) {
            *self.delay.lock().unwrap() = delay;
        }

        fn config(&self) -> SequencerLeadershipConfig {
            SequencerLeadershipConfig {
                consensus_url: self.url.clone(),
                poll_interval: Duration::from_millis(25),
            }
        }
    }

    async fn wait_for(leader: &AtomicBool, value: bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while leader.load(Ordering::Relaxed) != value {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the leader bit did not become {value}"));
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
    async fn failed_requests_keep_the_last_answer_for_the_gate_only() {
        let node = FakeConsensusNode::start(None).await;
        let gate = TransactionEventGate::default();
        let leader = Arc::new(AtomicBool::new(true));
        let _probe =
            SequencerLeadershipProbe::spawn(node.config(), gate.clone(), Arc::clone(&leader))
                .unwrap();

        // Errors before any answer leave the gate as found, and the mempool not leader.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(gate.is_open());
        assert!(!leader.load(Ordering::Relaxed));

        node.answer(Some(true));
        wait_for(&leader, true).await;

        // Errors after an answer keep that answer for the gate, not for the mempool.
        node.answer(None);
        wait_for(&leader, false).await;
        assert!(gate.is_open());
    }

    /// A read that takes longer than the poll interval counts as failed: the gate keeps its
    /// last answer, the mempool does not lead.
    #[tokio::test]
    async fn a_late_read_clears_the_leader_bit() {
        let node = FakeConsensusNode::start(Some(true)).await;
        let gate = TransactionEventGate::new(false);
        let leader = Arc::new(AtomicBool::new(false));
        let _probe =
            SequencerLeadershipProbe::spawn(node.config(), gate.clone(), Arc::clone(&leader))
                .unwrap();
        wait_for(&leader, true).await;

        node.answer_after(Duration::from_secs(10));
        wait_for(&leader, false).await;
        assert!(gate.is_open(), "the gate keeps the last answer");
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
    async fn dropping_the_probe_stops_polling_and_clears_the_leader_bit() {
        let node = FakeConsensusNode::start(Some(true)).await;
        let gate = TransactionEventGate::new(false);
        let leader = Arc::new(AtomicBool::new(false));
        let probe =
            SequencerLeadershipProbe::spawn(node.config(), gate.clone(), Arc::clone(&leader))
                .unwrap();
        wait_for(&leader, true).await;

        drop(probe);
        node.answer(Some(false));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(gate.is_open(), "a dropped probe must not keep driving the gate");
        assert!(!leader.load(Ordering::Relaxed), "a copy without its probe does not lead");
    }
}
