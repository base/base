//! The running node: the chain, the Engine API state, and JSON-RPC dispatch.

use std::{
    path::Path,
    sync::{Mutex, OnceLock, RwLock},
};

use base_tiger_evm::ChainSpec;
use serde_json::{Value, json};

use crate::{Chain, Genesis, engine::EngineState};

/// A JSON-RPC error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcError {
    /// The error code.
    pub code: i64,
    /// The message.
    pub message: String,
    /// Extra data (revert output, for example).
    pub data: Option<Value>,
}

impl RpcError {
    /// The code of a state read whose block a reorg dropped after the request resolved it, as
    /// `latest` can name the old head while a forkchoice update replaces it. [`Node::rpc`]
    /// answers such a request again, so the read sees the old or the new head as base-reth's
    /// does, and never sends this code.
    pub const REORGED: i64 = i64::MIN;

    /// An error with `code` and `message`.
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), data: None }
    }

    /// `-32602`.
    pub fn invalid_params(message: String) -> Self {
        Self::new(-32602, message)
    }

    /// jsonrpsee's `-32601` for `method`: `Method not found`, which does not name it.
    pub fn method_not_found(_method: &str) -> Self {
        Self::new(-32601, "Method not found")
    }

    /// `-32603`.
    pub fn internal(message: String) -> Self {
        Self::new(-32603, message)
    }

    /// The JSON error object.
    pub fn to_json(&self) -> Value {
        match &self.data {
            Some(data) => json!({ "code": self.code, "message": self.message, "data": data }),
            None => json!({ "code": self.code, "message": self.message }),
        }
    }
}

/// The node.
#[derive(Debug)]
pub struct Node {
    /// The chain's parameters.
    pub spec: ChainSpec,
    /// The genesis file's `config` section (`debug_chainConfig`, `admin_nodeInfo`).
    pub chain_config: alloy_genesis::ChainConfig,
    /// The block tree and state.
    pub chain: RwLock<Chain>,
    /// Engine API state; its lock also serializes Engine API calls.
    pub engine: Mutex<EngineState>,
    /// The network and sync thread, once started.
    pub sync: OnceLock<crate::sync::Sync>,
    /// JSON-RPC filters installed with `eth_newFilter` and `eth_newBlockFilter`.
    pub filters: crate::RpcFilters,
    /// JSON-RPC options from the command line.
    pub rpc_config: crate::RpcConfig,
    /// Most downloaded blocks a stateless catch-up commits at once
    /// (`--stateless.commit-blocks`).
    pub stateless_commit_blocks: u64,
    /// How many tracing calls may run at once.
    pub trace_permits: crate::TracePermits,
    /// The upstream RPC a stateless node reads witnesses (and RPC answers for state it does not
    /// hold) from.
    pub upstream: Option<crate::Upstream>,
    /// Execution witnesses fetched ahead from the upstream (a stateless node).
    pub witnesses: Option<crate::Witnesses>,
    /// The prewarm queue of a stateless node, once started.
    pub prewarm: OnceLock<crate::Prewarm>,
    /// The persistence thread of a full state, once started.
    pub persistence: crate::Persistence,
    /// Witnesses of recent blocks for the RPC and tp2p peers, when the node keeps them.
    pub witness_cache: Option<crate::WitnessCache>,
    /// tp2p, once started (feature `tp2p`).
    #[cfg(feature = "tp2p")]
    pub tp2p: std::sync::Arc<OnceLock<std::sync::Arc<crate::Tp2p>>>,
}

impl Node {
    /// The default `--stateless.witness-window`.
    pub const WITNESS_WINDOW: usize = 16;
}

/// How long a datadir read is run again while unwinds keep cutting the history it reads.
const UNWIND_RETRY_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);

impl Node {
    /// The body of a thread the node cannot run without, run so that a panic in it exits the
    /// process (TigerStyle: crash, then crash recovery on restart) instead of leaving the node up
    /// without the thread. The panic hook has printed the panic by then.
    pub fn essential(name: &'static str, body: impl FnOnce() + Send + 'static) -> impl FnOnce() + Send + 'static {
        move || {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)).is_err() {
                eprintln!("tiger: fatal: thread {name} panicked; exiting for crash recovery");
                std::process::exit(101);
            }
        }
    }

    /// Whether a panic left the chain, the Engine API state or the filters poisoned: state a
    /// panicking writer may have left half changed, which no later call can trust.
    pub fn poisoned(&self) -> bool {
        self.chain.is_poisoned() || self.engine.is_poisoned() || self.filters.is_poisoned()
    }

    /// Runs `read` again while it fails with an internal error and `db` healed since that run
    /// started, for up to [`UNWIND_RETRY_WINDOW`]. A state view reading history from before an
    /// unwind fails rather than answer from the cut files (`StateView::check_heals`); the next
    /// run reads the unwound datadir. A burst of reorgs below the persisted tip unwinds again and
    /// again, so the retries are bounded by time, not by count.
    pub fn across_unwinds<T>(
        db: &base_tiger_trie::StateDb,
        mut read: impl FnMut() -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        let start = std::time::Instant::now();
        loop {
            let heals = db.datadir.heals();
            match read() {
                Err(error) if error.code == -32603 && start.elapsed() < UNWIND_RETRY_WINDOW && db.datadir.heals() != heals => {}
                result => return result,
            }
        }
    }

    /// Opens the node's datadir. With `upstream`, a new datadir starts stateless at the
    /// upstream's block `start` (a number or tag), and missing state is read from the upstream.
    pub fn open(datadir: &Path, genesis: Genesis, upstream: Option<(crate::Upstream, String)>) -> Result<Self, String> {
        let spec = genesis.chain.clone();
        let chain_config = genesis.config.clone();
        let stateless = upstream.as_ref().map(|(upstream, block)| crate::StatelessStart { upstream, block });
        let chain = Chain::open(datadir, genesis, stateless)?;
        #[cfg(feature = "tp2p")]
        let source = crate::WitnessSource { upstream: upstream.as_ref().map(|(upstream, _)| upstream.clone()), ..Default::default() };
        Ok(Self {
            #[cfg(feature = "tp2p")]
            tp2p: std::sync::Arc::clone(&source.tp2p),
            spec,
            chain_config,
            chain: RwLock::new(chain),
            engine: Mutex::new(EngineState::default()),
            sync: OnceLock::new(),
            filters: crate::RpcFilters::default(),
            rpc_config: crate::RpcConfig::default(),
            stateless_commit_blocks: crate::STATELESS_COMMIT_BLOCKS,
            trace_permits: crate::TracePermits::default(),
            prewarm: OnceLock::new(),
            persistence: crate::Persistence::default(),
            witness_cache: None,
            #[cfg(feature = "tp2p")]
            witnesses: upstream.is_some().then(|| crate::Witnesses::new(&source)),
            #[cfg(not(feature = "tp2p"))]
            witnesses: upstream.as_ref().map(|(upstream, _)| crate::Witnesses::new(upstream)),
            upstream: upstream.map(|(upstream, _)| upstream),
        })
    }

    /// [`Self::call`] serialized, as the server answers it (see [`Self::rpc_raw`]).
    pub fn call_raw(
        &self,
        method: &str,
        params: &Value,
        authenticated: bool,
    ) -> Result<Box<serde_json::value::RawValue>, RpcError> {
        match method.starts_with("engine_") {
            true => self.call(method, params, authenticated)
                .map(|value| serde_json::value::to_raw_value(&value).expect("JSON serializes")),
            false => self.rpc_raw(method, params),
        }
    }

    /// Answers one JSON-RPC call. `authenticated` calls (the auth port) may use `engine_*`.
    pub fn call(&self, method: &str, params: &Value, authenticated: bool) -> Result<Value, RpcError> {
        if !method.starts_with("engine_") {
            self.rpc(method, params)
        } else if authenticated {
            self.engine(method, params)
        } else {
            Err(RpcError::method_not_found(method))
        }
    }
}

/// The embedded consensus layer's view of the node: what the auth port answers, without JWT.
impl base_tiger_cl::Engine for Node {
    fn call(&self, method: &str, params: &Value) -> Result<Value, base_tiger_cl::EngineError> {
        Self::call(self, method, params, true)
            .map_err(|error| base_tiger_cl::EngineError { code: error.code, message: error.message })
    }
}
