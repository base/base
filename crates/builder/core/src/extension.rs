//! Replica RPC extension for registering the `base_insertValidatedTransactionsV2` and
//! `base_mempoolPage` endpoints.

use std::sync::{Arc, OnceLock, atomic::AtomicBool};

use base_mempool_actor::{MempoolMode, SharedMempool};
use base_mempool_check::ValiditySignatureMode;
use base_mempool_rpc::{DEFAULT_MAX_VALIDITY_PREDICATES, ReplicaApiImpl, ReplicaApiServer};
use base_node_runner::{BaseNodeExtension, BaseRpcContext, FromExtensionConfig, NodeHooks};

/// Replica RPC configuration for validity-bearing transactions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplicaApiExtensionConfig {
    /// Maximum number of validity predicates accepted per transaction.
    pub max_validity_predicates: usize,
    /// Signature rollout policy at both builder ingress endpoints.
    pub validity_signature_mode: ValiditySignatureMode,
}

impl ReplicaApiExtensionConfig {
    /// Creates a replica RPC configuration.
    pub const fn new(max_validity_predicates: usize) -> Self {
        Self { max_validity_predicates, validity_signature_mode: ValiditySignatureMode::Off }
    }

    /// Sets the default-off staged validity-signature rollout policy.
    pub const fn with_validity_signature_mode(mut self, mode: ValiditySignatureMode) -> Self {
        self.validity_signature_mode = mode;
        self
    }
}

impl Default for ReplicaApiExtensionConfig {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_VALIDITY_PREDICATES)
    }
}

/// Install arguments for [`ReplicaApiExtension`].
#[derive(Debug, Clone)]
pub struct ReplicaApiExtensionArgs {
    /// Validity-predicate RPC settings.
    pub config: ReplicaApiExtensionConfig,
    /// The new mempool, set by the payload service before the RPC modules are built. Off
    /// unless [`Self::with_mempool`] shares the payload service's slot.
    pub mempool: SharedMempool,
    /// Whether this replica's sequencer leads, as the leadership probe last read it. Never leads
    /// unless [`Self::with_leader`] shares the probe's bit.
    pub leader: Arc<AtomicBool>,
}

impl From<ReplicaApiExtensionConfig> for ReplicaApiExtensionArgs {
    fn from(config: ReplicaApiExtensionConfig) -> Self {
        Self { config, mempool: Arc::new(OnceLock::from(MempoolMode::Off)), leader: Arc::default() }
    }
}

impl ReplicaApiExtensionArgs {
    /// Takes the new mempool from `mempool`, the payload service's slot.
    #[must_use]
    pub fn with_mempool(mut self, mempool: SharedMempool) -> Self {
        self.mempool = mempool;
        self
    }

    /// Takes whether this replica's sequencer leads from `leader`, the leadership probe's bit.
    #[must_use]
    pub fn with_leader(mut self, leader: Arc<AtomicBool>) -> Self {
        self.leader = leader;
        self
    }
}

/// Extension that registers the replica RPC module, through which the ingress and the other
/// replicas reach the new mempool.
///
/// Its configuration controls predicate limits and validity-signature authorization. With the
/// new mempool off, the module refuses every call.
#[derive(Debug, Clone)]
pub struct ReplicaApiExtension {
    config: ReplicaApiExtensionConfig,
    mempool: SharedMempool,
    leader: Arc<AtomicBool>,
}

impl BaseNodeExtension for ReplicaApiExtension {
    fn apply(self: Box<Self>, builder: NodeHooks) -> NodeHooks {
        let config = self.config;
        let mempool = self.mempool;
        let leader = self.leader;
        builder.add_rpc_module(move |ctx: &mut BaseRpcContext<'_>| {
            let mempool = mempool
                .get()
                .cloned()
                .expect("the payload service sets the mempool before the RPC modules are built");
            let api = ReplicaApiImpl::new(mempool)
                .with_max_validity_predicates(config.max_validity_predicates)
                .with_validity_signature_mode(config.validity_signature_mode)
                .with_leader(Arc::clone(&leader));
            ctx.modules.merge_configured(api.into_rpc())?;
            Ok(())
        })
    }
}

impl FromExtensionConfig for ReplicaApiExtension {
    type Config = ReplicaApiExtensionArgs;

    fn from_config(args: Self::Config) -> Self {
        Self { config: args.config, mempool: args.mempool, leader: args.leader }
    }
}
