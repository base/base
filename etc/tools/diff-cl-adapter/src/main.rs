//! `base-diff-cl-adapter`: base-consensus behind the CL diff protocol (see
//! `etc/tools/diff-cl/PROTOCOL.md`). It wires the node's own validator stack the way
//! `RollupNode` does (`OnlinePipeline`, `DerivationActor`, the validator engine actor and
//! `BaseEngineClient`) against the harness's L1, beacon and mock EL servers, and stands in for the
//! L1 watcher and gossip with the protocol's ops.

use std::{
    collections::VecDeque,
    io::{BufRead, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use alloy_genesis::ChainConfig;
use alloy_primitives::B256;
use alloy_provider::RootProvider;
use alloy_rpc_types_engine::JwtSecret;
use async_trait::async_trait;
use base_common_genesis::{RollupConfig, SystemConfig};
use base_common_network::Base;
use base_common_rpc_types_engine::BaseExecutionPayloadEnvelope;
use base_consensus_derive::{
    OriginProvider, Pipeline, PipelineErrorKind, PipelineResult, Signal, SignalReceiver, StepResult,
};
use base_consensus_engine::{Engine, EngineClientBuilder, EngineEndpoint, EngineState};
use base_consensus_node::{
    DerivationActor, DerivationActorRequest, EngineActor, EngineActorRequest, EngineProcessor,
    NodeActor, QueuedDerivationEngineClient, QueuedEngineDerivationClient,
    ValidatorEngineRequestHandler,
};
use base_consensus_providers::{
    AlloyChainProvider, AlloyL2ChainProvider, OnlineBeaconClient, OnlineBlobProvider,
    OnlinePipeline,
};
use base_consensus_safedb::DisabledSafeDB;
use base_protocol::{AttributesWithParent, BlockInfo, L2BlockInfo};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use tracing::{Event, Level, Subscriber, field::Field};
use tracing_subscriber::{Layer, layer::Context, prelude::*};

/// Cache size the node gives its derivation providers.
const DERIVATION_PROVIDER_CACHE_SIZE: usize = 1024;
/// How long the stack must be silent (no log events, no actor messages, no requests to the
/// harness) to count as settled.
const QUIET: Duration = Duration::from_millis(50);
/// Longest quiet period [`QUIET`] stretches to on a loaded machine.
const MAX_QUIET: Duration = Duration::from_secs(1);
/// How often settling samples the stack.
const POLL: Duration = Duration::from_millis(5);
/// Harness endpoint, on the L1 RPC server, that counts the case's L1 and EL requests.
const ACTIVITY_PATH: &str = "/__activity";
/// Longest an op may take to settle.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Targets whose warnings report dropped batches, channels and frames.
const DROP_TARGETS: &[&str] = &[
    "batch_queue",
    "batch_validator",
    "batch_span",
    "batch_single",
    "batch_stream",
    "channel_reader",
    "channel_bank",
    "channel_assembler",
    "frame_queue",
    "l1_retrieval",
];

/// What the engine actor logs at the end of every drain, right before it waits for its next
/// request: whether it sent derivation a new safe head.
const ENGINE_DRAINED: [&str; 2] = ["Safe head unchanged", "Attempted L2 Safe Head Update"];
/// What a reset logs right before it sends derivation the reset safe head, logging the second
/// [`ENGINE_DRAINED`] message midway through a drain.
const ENGINE_RESET_SIGNALLED: &str = "Sent reset signal to derivation actor";

/// How many of an op's last log lines the triage list keeps.
const TRIAGE_LOGS: usize = 40;

/// HTTP client targets, and `log`, which the log bridge gives every `log` record (reqwest logs
/// that way). Their events do not count as activity: settling polls the harness over HTTP, and
/// the harness counts in-flight requests instead.
const HTTP_TARGETS: &[&str] = &["hyper", "reqwest", "rustls", "h2", "log"];

/// What the tracing layer saw.
#[derive(Debug, Default)]
struct Observed {
    events: AtomicU64,
    busy: AtomicI64,
    drops: Mutex<Vec<Value>>,
    /// Errors, warnings and the actors' info logs, reported for triage but not compared.
    errors: Mutex<VecDeque<Value>>,
    /// The worst wakeup lag the last settle saw, in microseconds.
    settle_lag_us: AtomicU64,
    /// A request went to the engine actor, which has not finished draining since. The engine
    /// handles a request and its follow-up work (a reset walk, say) before it logs one of
    /// [`ENGINE_DRAINED`] and waits for the next one; no log or request marks the gaps between.
    engine_pending: AtomicBool,
    /// The engine logged [`ENGINE_RESET_SIGNALLED`] and has not yet logged the safe-head send
    /// that follows it.
    engine_reset_signalled: AtomicBool,
    /// The engine actor's request channel, to tell whether a drain left requests queued.
    engine_tx: Mutex<Option<mpsc::WeakSender<EngineActorRequest>>>,
}

impl Observed {
    /// Marks a request on its way to the engine actor.
    fn to_engine(&self) {
        self.engine_pending.store(true, Ordering::SeqCst);
    }

    /// The engine actor finished a drain: it is idle unless requests wait in its channel.
    fn engine_drained(&self) {
        let queued = self
            .engine_tx
            .lock()
            .expect("engine tx")
            .as_ref()
            .and_then(mpsc::WeakSender::upgrade)
            .is_some_and(|tx| tx.capacity() < tx.max_capacity());
        if !queued {
            self.engine_pending.store(false, Ordering::SeqCst);
        }
    }
}

struct ObserveLayer(Arc<Observed>);

#[derive(Default)]
struct Fields {
    message: String,
    reason: Option<String>,
    /// Other fields as `name=value`, cut short.
    rest: String,
}

impl tracing::field::Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        match field.name() {
            "message" => self.message = format!("{value:?}"),
            "reason" => self.reason = Some(format!("{value:?}")),
            name if self.rest.len() < 300 => {
                self.rest.push_str(&format!("{name}={value:?} "));
            }
            _ => {}
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "message" => self.message = value.to_string(),
            "reason" => self.reason = Some(value.to_string()),
            _ => {}
        }
    }
}

impl<S: Subscriber> Layer<S> for ObserveLayer {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let meta = event.metadata();
        if HTTP_TARGETS.iter().any(|t| meta.target().starts_with(t)) {
            return;
        }
        self.0.events.fetch_add(1, Ordering::Relaxed);
        if *meta.level() == Level::INFO && meta.target() == "engine" {
            let mut fields = Fields::default();
            event.record(&mut fields);
            if fields.message == ENGINE_RESET_SIGNALLED {
                self.0.engine_reset_signalled.store(true, Ordering::SeqCst);
            } else if ENGINE_DRAINED.contains(&fields.message.as_str())
                && !self.0.engine_reset_signalled.swap(false, Ordering::SeqCst)
            {
                self.0.engine_drained();
            }
        }
        let actor_info = *meta.level() <= Level::DEBUG
            && (meta.target().starts_with("engine")
                || matches!(meta.target(), "derivation" | "sync_start"));
        if (actor_info || *meta.level() <= Level::WARN) && !DROP_TARGETS.contains(&meta.target()) {
            let mut fields = Fields::default();
            event.record(&mut fields);
            let mut errors = self.0.errors.lock().expect("errors");
            if errors.len() == TRIAGE_LOGS {
                errors.pop_front();
            }
            errors.push_back(json!({
                "ms": now_ms(),
                "level": meta.level().as_str(),
                "target": meta.target(),
                "message": fields.message,
                "fields": fields.rest,
            }));
        }
        if *meta.level() == Level::WARN && DROP_TARGETS.contains(&meta.target()) {
            let mut fields = Fields::default();
            event.record(&mut fields);
            self.0.drops.lock().expect("drops").push(json!({
                "target": meta.target(),
                "message": fields.message,
                "reason": fields.reason,
            }));
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StartOp {
    rollup_config: RollupConfig,
    l1_chain_config: ChainConfig,
    l1_rpc: String,
    beacon: String,
    l2: String,
    #[serde(default)]
    verifier_l1_confs: u64,
}

/// The node's pipeline, marking the adapter busy while it steps or takes a signal. Steps can
/// compute for a long time without logging (the first KZG check loads the trusted setup).
#[derive(Debug)]
struct ObservedPipeline {
    inner: OnlinePipeline,
    observed: Arc<Observed>,
}

impl ObservedPipeline {
    fn enter(&self) {
        self.observed.busy.fetch_add(1, Ordering::SeqCst);
    }

    fn exit(&self) {
        self.observed.events.fetch_add(1, Ordering::Relaxed);
        self.observed.busy.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Iterator for ObservedPipeline {
    type Item = AttributesWithParent;

    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next()
    }
}

impl OriginProvider for ObservedPipeline {
    fn origin(&self) -> Option<BlockInfo> {
        self.inner.origin()
    }
}

#[async_trait]
impl SignalReceiver for ObservedPipeline {
    async fn signal(&mut self, signal: Signal) -> PipelineResult<()> {
        self.enter();
        let result = self.inner.signal(signal).await;
        self.exit();
        result
    }
}

#[async_trait]
impl Pipeline for ObservedPipeline {
    fn peek(&self) -> Option<&AttributesWithParent> {
        self.inner.peek()
    }

    async fn step(&mut self, cursor: L2BlockInfo) -> StepResult {
        self.enter();
        let result = self.inner.step(cursor).await;
        self.exit();
        result
    }

    fn rollup_config(&self) -> &RollupConfig {
        self.inner.rollup_config()
    }

    async fn system_config_by_l2_hash(
        &mut self,
        hash: B256,
    ) -> Result<SystemConfig, PipelineErrorKind> {
        self.enter();
        let result = self.inner.system_config_by_l2_hash(hash).await;
        self.exit();
        result
    }
}

/// Everything shared between the actors' proxies and the op loop.
#[derive(Debug, Default)]
struct Shared {
    resets: Mutex<Vec<L2BlockInfo>>,
    failure: Mutex<Option<String>>,
}

/// One running CL.
struct Node {
    cancel: CancellationToken,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    derivation_tx: mpsc::Sender<DerivationActorRequest>,
    engine_tx: mpsc::Sender<EngineActorRequest>,
    /// The proxies' inputs, whose queued requests are in flight too.
    proxy_derivation_tx: mpsc::Sender<DerivationActorRequest>,
    proxy_engine_tx: mpsc::Sender<EngineActorRequest>,
    engine_state: watch::Receiver<EngineState>,
    origin: watch::Receiver<Option<BlockInfo>>,
    l1_head_number: Arc<AtomicU64>,
    activity_url: String,
}

impl Drop for Node {
    fn drop(&mut self) {
        self.cancel.cancel();
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl Node {
    async fn start(
        op: &StartOp,
        shared: &Arc<Shared>,
        observed: &Arc<Observed>,
    ) -> eyre::Result<Self> {
        let cfg = Arc::new(op.rollup_config.clone());
        let l1_cfg = Arc::new(op.l1_chain_config.clone());
        let l1_url: url::Url = op.l1_rpc.parse()?;
        let l2_url: url::Url = op.l2.parse()?;
        let l1_head_number = Arc::new(AtomicU64::new(0));

        let pipeline = OnlinePipeline::new_polled_with_da_batcher_sender_override(
            Arc::clone(&cfg),
            Arc::clone(&l1_cfg),
            OnlineBlobProvider::init(OnlineBeaconClient::new_http(op.beacon.clone())).await,
            AlloyChainProvider::new_with_trust(
                RootProvider::new_http(l1_url.clone()),
                DERIVATION_PROVIDER_CACHE_SIZE,
                true,
            ),
            AlloyL2ChainProvider::new_with_trust(
                RootProvider::<Base>::new_http(l2_url.clone()),
                Arc::clone(&cfg),
                DERIVATION_PROVIDER_CACHE_SIZE,
                true,
            ),
            Arc::clone(&l1_head_number),
            op.verifier_l1_confs,
            None,
        );
        let engine_client = EngineClientBuilder {
            l2: EngineEndpoint::Url(l2_url),
            l2_jwt: JwtSecret::random(),
            l1_rpc: l1_url,
            l1_rpc_timeout: Duration::from_secs(30),
            cfg: Arc::clone(&cfg),
        }
        .build()
        .await?;

        let cancel = CancellationToken::new();
        let (derivation_tx, derivation_rx) = mpsc::channel(1024);
        let (engine_tx, engine_rx) = mpsc::channel(1024);
        // Proxies between the actors, so the adapter sees the resets the engine signals.
        let (to_derivation_tx, mut to_derivation_rx) =
            mpsc::channel::<DerivationActorRequest>(1024);
        let (to_engine_tx, mut to_engine_rx) = mpsc::channel::<EngineActorRequest>(1024);
        let mut tasks = vec![];
        {
            let derivation_tx = derivation_tx.clone();
            let shared = Arc::clone(shared);
            let observed = Arc::clone(observed);
            tasks.push(tokio::spawn(async move {
                while let Some(request) = to_derivation_rx.recv().await {
                    observed.events.fetch_add(1, Ordering::Relaxed);
                    // Busy until the request is in the derivation actor's channel.
                    observed.busy.fetch_add(1, Ordering::SeqCst);
                    if let DerivationActorRequest::ProcessEngineSignalRequest(signal) = &request
                        && let Signal::Reset(reset) = **signal
                    {
                        shared.resets.lock().expect("resets").push(reset.l2_safe_head);
                    }
                    let sent = derivation_tx.send(request).await;
                    observed.busy.fetch_sub(1, Ordering::SeqCst);
                    if sent.is_err() {
                        break;
                    }
                }
            }));
        }
        {
            let engine_tx = engine_tx.clone();
            let observed = Arc::clone(observed);
            tasks.push(tokio::spawn(async move {
                while let Some(request) = to_engine_rx.recv().await {
                    observed.events.fetch_add(1, Ordering::Relaxed);
                    observed.to_engine();
                    if engine_tx.send(request).await.is_err() {
                        break;
                    }
                }
            }));
        }

        let initial = EngineState::default();
        let (engine_state_tx, engine_state) = watch::channel(initial);
        let (queue_tx, _) = watch::channel(0usize);
        let engine = Engine::new(initial, engine_state_tx, queue_tx);
        let processor = EngineProcessor::new(
            Arc::new(engine_client),
            Arc::clone(&cfg),
            QueuedEngineDerivationClient::new(to_derivation_tx.clone()),
            engine,
        );
        let engine_actor = EngineActor::new(
            cancel.clone(),
            engine_rx,
            ValidatorEngineRequestHandler::new(processor),
        );
        let (origin_tx, origin) = watch::channel(None);
        let derivation_actor = DerivationActor::new(
            QueuedDerivationEngineClient { engine_actor_request_tx: to_engine_tx.clone() },
            cancel.clone(),
            derivation_rx,
            ObservedPipeline { inner: pipeline, observed: Arc::clone(observed) },
            Arc::new(DisabledSafeDB),
            origin_tx,
        );
        {
            let shared = Arc::clone(shared);
            tasks.push(tokio::spawn(async move {
                if let Err(e) = engine_actor.start(()).await {
                    shared
                        .failure
                        .lock()
                        .expect("failure")
                        .get_or_insert(format!("engine actor: {e:?}"));
                }
            }));
        }
        {
            let shared = Arc::clone(shared);
            tasks.push(tokio::spawn(async move {
                if let Err(e) = derivation_actor.start(()).await {
                    shared
                        .failure
                        .lock()
                        .expect("failure")
                        .get_or_insert(format!("derivation actor: {e:?}"));
                }
            }));
        }
        let activity_url = format!("{}{ACTIVITY_PATH}", op.l1_rpc.trim_end_matches('/'));
        *observed.engine_tx.lock().expect("engine tx") = Some(engine_tx.downgrade());
        Ok(Self {
            cancel,
            tasks,
            derivation_tx,
            engine_tx,
            proxy_derivation_tx: to_derivation_tx,
            proxy_engine_tx: to_engine_tx,
            engine_state,
            origin,
            l1_head_number,
            activity_url,
        })
    }
}

struct Adapter {
    rt: tokio::runtime::Runtime,
    observed: Arc<Observed>,
    shared: Arc<Shared>,
    start: Option<StartOp>,
    node: Option<Node>,
}

fn block_info(op: &Value) -> eyre::Result<BlockInfo> {
    let field = |name: &str| op.get(name).cloned().unwrap_or(Value::Null);
    Ok(BlockInfo {
        hash: serde_json::from_value(field("hash"))?,
        number: serde_json::from_value(field("number"))?,
        parent_hash: serde_json::from_value::<Option<B256>>(field("parentHash"))?
            .unwrap_or_default(),
        timestamp: serde_json::from_value::<Option<u64>>(field("timestamp"))?.unwrap_or_default(),
    })
}

impl Adapter {
    /// The harness's request counters, or `None` when it does not serve them.
    async fn activity(client: &reqwest::Client, url: &str) -> Option<(u64, u64)> {
        let body: Value = client.get(url).send().await.ok()?.json().await.ok()?;
        Some((body.get("started")?.as_u64()?, body.get("finished")?.as_u64()?))
    }

    /// Waits until neither actor logs, passes messages nor talks to the harness for [`QUIET`].
    /// Under load the actors can wait on an L1 or EL response for longer than [`QUIET`] without
    /// logging, so in-flight requests count as activity.
    async fn settle(observed: &Observed, shared: &Shared, node: &Node) -> eyre::Result<()> {
        let started = Instant::now();
        let client = reqwest::Client::new();
        let mut last = observed.events.load(Ordering::Relaxed);
        let mut last_activity = Self::activity(&client, &node.activity_url).await;
        let mut quiet_since = Instant::now();
        // A loaded machine delays wakeups, including the actors' own timers and channel
        // handoffs; wait longer in proportion to the worst delay this settle has seen.
        let mut lag = Duration::ZERO;
        loop {
            let tick = Instant::now();
            tokio::time::sleep(POLL).await;
            lag = lag.max(tick.elapsed().saturating_sub(POLL));
            if let Some(failure) = shared.failure.lock().expect("failure").clone() {
                eyre::bail!(failure);
            }
            let now = observed.events.load(Ordering::Relaxed);
            let queued = node.derivation_tx.max_capacity() - node.derivation_tx.capacity()
                + node.engine_tx.max_capacity()
                - node.engine_tx.capacity()
                + node.proxy_derivation_tx.max_capacity()
                - node.proxy_derivation_tx.capacity()
                + node.proxy_engine_tx.max_capacity()
                - node.proxy_engine_tx.capacity();
            let activity = Self::activity(&client, &node.activity_url).await;
            let requesting = activity.is_some_and(|(s, f)| s != f) || activity != last_activity;
            if now != last
                || queued > 0
                || requesting
                || observed.busy.load(Ordering::SeqCst) > 0
                || observed.engine_pending.load(Ordering::SeqCst)
            {
                last = now;
                last_activity = activity;
                quiet_since = Instant::now();
            } else if quiet_since.elapsed() >= (QUIET + lag * 4).min(MAX_QUIET) {
                observed.settle_lag_us.store(lag.as_micros() as u64, Ordering::Relaxed);
                return Ok(());
            }
            eyre::ensure!(
                started.elapsed() < SETTLE_TIMEOUT,
                "did not settle within {SETTLE_TIMEOUT:?}"
            );
        }
    }

    fn report(&self) -> Value {
        let node = self.node.as_ref().expect("running");
        let state = *node.engine_state.borrow();
        let resets = std::mem::take(&mut *self.shared.resets.lock().expect("resets"));
        let drops = std::mem::take(&mut *self.observed.drops.lock().expect("drops"));
        let errors = std::mem::take(&mut *self.observed.errors.lock().expect("errors"));
        json!({
            "safe": state.sync_state.safe_head(),
            "finalized": state.sync_state.finalized_head(),
            "unsafe": state.sync_state.unsafe_head(),
            "origin": *node.origin.borrow(),
            "resets": resets.iter().map(|r| json!({"safeHead": r})).collect::<Vec<_>>(),
            "drops": drops,
            "errors": errors,
            "settledMs": now_ms(),
            "settleLagUs": self.observed.settle_lag_us.load(Ordering::Relaxed),
        })
    }

    fn handle(&mut self, request: &Value) -> eyre::Result<Value> {
        let op = request.get("op").and_then(Value::as_str).unwrap_or_default();
        let observed = Arc::clone(&self.observed);
        let shared = Arc::clone(&self.shared);
        match op {
            "start" | "restart" => {
                if op == "start" {
                    self.start = Some(serde_json::from_value(request.clone())?);
                }
                self.node = None;
                // What the previous node logged while shutting down is not this op's.
                self.shared.resets.lock().expect("resets").clear();
                self.observed.drops.lock().expect("drops").clear();
                self.observed.errors.lock().expect("errors").clear();
                self.observed.engine_pending.store(false, Ordering::SeqCst);
                self.observed.engine_reset_signalled.store(false, Ordering::SeqCst);
                let start =
                    self.start.as_ref().ok_or_else(|| eyre::eyre!("restart before start"))?;
                *shared.failure.lock().expect("failure") = None;
                let node = self.rt.block_on(Node::start(start, &shared, &observed))?;
                self.node = Some(node);
            }
            "l1Head" => {
                let block = block_info(request)?;
                let node = self.node.as_ref().ok_or_else(|| eyre::eyre!("not started"))?;
                node.l1_head_number.store(block.number, Ordering::Relaxed);
                let tx = node.derivation_tx.clone();
                self.rt
                    .block_on(
                        tx.send(DerivationActorRequest::ProcessL1HeadUpdateRequest(Box::new(
                            block,
                        ))),
                    )
                    .map_err(|_| eyre::eyre!("derivation actor gone"))?;
            }
            "l1Finalized" => {
                let block = block_info(request)?;
                let node = self.node.as_ref().ok_or_else(|| eyre::eyre!("not started"))?;
                let tx = node.derivation_tx.clone();
                self.rt
                    .block_on(
                        tx.send(DerivationActorRequest::ProcessFinalizedL1Block(Box::new(block))),
                    )
                    .map_err(|_| eyre::eyre!("derivation actor gone"))?;
            }
            "unsafe" => {
                let envelope: BaseExecutionPayloadEnvelope = serde_json::from_value(
                    request.get("envelope").cloned().unwrap_or(Value::Null),
                )?;
                let node = self.node.as_ref().ok_or_else(|| eyre::eyre!("not started"))?;
                let tx = node.engine_tx.clone();
                observed.to_engine();
                self.rt
                    .block_on(
                        tx.send(EngineActorRequest::ProcessUnsafeL2BlockRequest(Box::new(
                            envelope,
                        ))),
                    )
                    .map_err(|_| eyre::eyre!("engine actor gone"))?;
            }
            "stop" => {
                self.node = None;
                return Ok(json!({}));
            }
            op => eyre::bail!("unknown op {op:?}"),
        }
        let node = self.node.as_ref().expect("running");
        self.rt.block_on(Self::settle(&observed, &shared, node))?;
        Ok(self.report())
    }
}

/// Wall-clock milliseconds, modulo 10^6, to line triage logs up with the settle decision.
fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() % 1_000_000)
}

fn main() -> eyre::Result<()> {
    let observed = Arc::new(Observed::default());
    let filter = std::env::var("BASE_DIFF_CL_LOG").unwrap_or_else(|_| "trace".into());
    let log_to_stderr = std::env::var("BASE_DIFF_CL_STDERR").is_ok();
    tracing_subscriber::registry()
        .with(ObserveLayer(Arc::clone(&observed)))
        .with(log_to_stderr.then(|| {
            tracing_subscriber::fmt::layer().with_writer(std::io::stderr).with_ansi(false)
        }))
        .with(tracing_subscriber::filter::EnvFilter::new(filter))
        .init();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build()?;
    let mut adapter =
        Adapter { rt, observed, shared: Arc::new(Shared::default()), start: None, node: None };
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let request: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                writeln!(stdout, "{}", json!({"ok": false, "error": format!("bad request: {e}")}))?;
                stdout.flush()?;
                continue;
            }
        };
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let response = match adapter.handle(&request) {
            Ok(report) => json!({"id": id, "ok": true, "report": report}),
            Err(e) => {
                adapter.node = None;
                json!({"id": id, "ok": false, "error": format!("{e:#}")})
            }
        };
        writeln!(stdout, "{response}")?;
        stdout.flush()?;
    }
    Ok(())
}
