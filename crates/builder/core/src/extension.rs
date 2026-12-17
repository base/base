//! Replica RPC extension for registering the `base_insertValidatedTransactionsV2` and
//! `base_mempoolPage` endpoints, and, with the new mempool off, the v1
//! `base_insertValidatedTransaction(s)` endpoints of the old pool.

use std::sync::{Arc, OnceLock, atomic::AtomicBool};

use alloy_primitives::TxHash;
use base_bundles::MeterBundleResponse;
use base_execution_txpool::{
    BuilderApiImpl, BuilderApiServer, InsertMetering, TransactionValidity,
};
use base_mempool_actor::{MempoolMode, SharedMempool};
use base_mempool_check::ValiditySignatureMode;
use base_mempool_rpc::{DEFAULT_MAX_VALIDITY_PREDICATES, ReplicaApiImpl, ReplicaApiServer};
use base_node_runner::{BaseNodeExtension, BaseRpcContext, FromExtensionConfig, NodeHooks};

use crate::{NoopMeteringProvider, SharedMeteringProvider};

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
    /// Shared builder metering cache written on `insertValidatedTransaction`, with the new
    /// mempool off.
    pub metering_provider: SharedMeteringProvider,
    /// The new mempool, set by the payload service before the RPC modules are built. Off
    /// unless [`Self::with_mempool`] shares the payload service's slot.
    pub mempool: SharedMempool,
    /// Whether this replica's sequencer leads, as the leadership probe last read it. Never leads
    /// unless [`Self::with_leader`] shares the probe's bit.
    pub leader: Arc<AtomicBool>,
}

impl From<ReplicaApiExtensionConfig> for ReplicaApiExtensionArgs {
    fn from(config: ReplicaApiExtensionConfig) -> Self {
        Self {
            config,
            metering_provider: Arc::new(NoopMeteringProvider),
            mempool: Arc::new(OnceLock::from(MempoolMode::Off)),
            leader: Arc::default(),
        }
    }
}

impl ReplicaApiExtensionArgs {
    /// Writes the metering carried by v1 inserts into `metering_provider`, the build loop's
    /// cache. Only the new mempool `off` serves v1 inserts.
    #[must_use]
    pub fn with_metering_provider(mut self, metering_provider: SharedMeteringProvider) -> Self {
        self.metering_provider = metering_provider;
        self
    }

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
/// new mempool off, the module refuses every call, and the v1 builder insert
/// (`base_insertValidatedTransaction(s)`) feeds the old pool, as forwarding nodes expect until
/// the mainnet cutover.
#[derive(Debug, Clone)]
pub struct ReplicaApiExtension {
    config: ReplicaApiExtensionConfig,
    metering_provider: SharedMeteringProvider,
    mempool: SharedMempool,
    leader: Arc<AtomicBool>,
}

impl BaseNodeExtension for ReplicaApiExtension {
    fn apply(self: Box<Self>, builder: NodeHooks) -> NodeHooks {
        let config = self.config;
        let metering_provider = self.metering_provider;
        let mempool = self.mempool;
        let leader = self.leader;
        builder.add_rpc_module(move |ctx: &mut BaseRpcContext<'_>| {
            let mempool = mempool
                .get()
                .cloned()
                .expect("the payload service sets the mempool before the RPC modules are built");
            if matches!(mempool, MempoolMode::Off) {
                let v1 = BuilderApiImpl::<_, TransactionValidity>::with_extensions(
                    ctx.pool().clone(),
                    true,
                    config.max_validity_predicates,
                )
                .with_price_bumps(ctx.pool().protocol_pool().config().price_bumps)
                .with_validity_signature_mode(config.validity_signature_mode)
                .with_metering_cache(Arc::new(InsertMeteringAdapter(Arc::clone(
                    &metering_provider,
                ))));
                ctx.modules.merge_configured(v1.into_rpc())?;
            }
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
        Self {
            config: args.config,
            metering_provider: args.metering_provider,
            mempool: args.mempool,
            leader: args.leader,
        }
    }
}

/// Adapts [`SharedMeteringProvider`] to the v1 insert-path metering sink.
#[derive(Debug, Clone)]
pub struct InsertMeteringAdapter(pub SharedMeteringProvider);

impl InsertMetering for InsertMeteringAdapter {
    fn insert_metering(&self, tx_hash: TxHash, metering: MeterBundleResponse) {
        self.0.insert(tx_hash, metering);
    }
}
