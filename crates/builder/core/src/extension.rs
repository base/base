//! Builder API RPC extension for registering the `base_insertValidatedTransactionsV2` and
//! `base_mempoolSnapshot` endpoints.

use std::sync::{Arc, OnceLock, atomic::AtomicBool};

use base_execution_txpool::{BuilderApiImpl, BuilderApiServer};
pub use base_execution_txpool::{DEFAULT_MAX_VALIDITY_PREDICATES, ValiditySignatureMode};
use base_mempool_actor::{MempoolMode, SharedMempool};
use base_node_runner::{BaseNodeExtension, BaseRpcContext, FromExtensionConfig, NodeHooks};

/// Builder RPC configuration for validity-bearing transactions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuilderApiExtensionConfig {
    /// Maximum number of validity predicates accepted per transaction.
    pub max_validity_predicates: usize,
    /// Signature rollout policy at both builder ingress endpoints.
    pub validity_signature_mode: ValiditySignatureMode,
}

impl BuilderApiExtensionConfig {
    /// Creates a builder RPC configuration.
    pub const fn new(max_validity_predicates: usize) -> Self {
        Self { max_validity_predicates, validity_signature_mode: ValiditySignatureMode::Off }
    }

    /// Sets the default-off staged validity-signature rollout policy.
    pub const fn with_validity_signature_mode(mut self, mode: ValiditySignatureMode) -> Self {
        self.validity_signature_mode = mode;
        self
    }
}

impl Default for BuilderApiExtensionConfig {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_VALIDITY_PREDICATES)
    }
}

/// Install arguments for [`BuilderApiExtension`].
#[derive(Debug, Clone)]
pub struct BuilderApiExtensionArgs {
    /// Validity-predicate RPC settings.
    pub config: BuilderApiExtensionConfig,
    /// The new mempool, set by the payload service before the RPC modules are built. Off
    /// unless [`Self::with_mempool`] shares the payload service's slot.
    pub mempool: SharedMempool,
    /// Whether this copy's sequencer leads, as the leadership probe last read it. Never leads
    /// unless [`Self::with_leader`] shares the probe's bit.
    pub leader: Arc<AtomicBool>,
}

impl From<BuilderApiExtensionConfig> for BuilderApiExtensionArgs {
    fn from(config: BuilderApiExtensionConfig) -> Self {
        Self { config, mempool: Arc::new(OnceLock::from(MempoolMode::Off)), leader: Arc::default() }
    }
}

impl BuilderApiExtensionArgs {
    /// Takes the new mempool from `mempool`, the payload service's slot.
    #[must_use]
    pub fn with_mempool(mut self, mempool: SharedMempool) -> Self {
        self.mempool = mempool;
        self
    }

    /// Takes whether this copy's sequencer leads from `leader`, the leadership probe's bit.
    #[must_use]
    pub fn with_leader(mut self, leader: Arc<AtomicBool>) -> Self {
        self.leader = leader;
        self
    }
}

/// Extension that registers the Builder API RPC module, through which the ingress and the other
/// copies reach the new mempool.
///
/// Its configuration controls predicate limits and validity-signature authorization. With the
/// new mempool off, the module refuses every call.
#[derive(Debug, Clone)]
pub struct BuilderApiExtension {
    config: BuilderApiExtensionConfig,
    mempool: SharedMempool,
    leader: Arc<AtomicBool>,
}

impl BaseNodeExtension for BuilderApiExtension {
    fn apply(self: Box<Self>, builder: NodeHooks) -> NodeHooks {
        let config = self.config;
        let mempool = self.mempool;
        let leader = self.leader;
        builder.add_rpc_module(move |ctx: &mut BaseRpcContext<'_>| {
            let mempool = mempool
                .get()
                .cloned()
                .expect("the payload service sets the mempool before the RPC modules are built");
            let api = BuilderApiImpl::new(mempool)
                .with_max_validity_predicates(config.max_validity_predicates)
                .with_validity_signature_mode(config.validity_signature_mode)
                .with_leader(Arc::clone(&leader));
            ctx.modules.merge_configured(api.into_rpc())?;
            Ok(())
        })
    }
}

impl FromExtensionConfig for BuilderApiExtension {
    type Config = BuilderApiExtensionArgs;

    fn from_config(args: Self::Config) -> Self {
        Self { config: args.config, mempool: args.mempool, leader: args.leader }
    }
}
