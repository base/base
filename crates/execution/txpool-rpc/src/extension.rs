//! `TxPool` RPC extension for registering transaction pool management APIs.

use base_execution_rpc::SequencerClient;
pub use base_execution_txpool::{
    DEFAULT_MAX_VALIDITY_EXPIRY_SECS, DEFAULT_MAX_VALIDITY_PREDICATES, ValiditySignatureMode,
};
use base_mempool_actor::{MempoolMode, SharedMempool};
use base_node_runner::{BaseNodeExtension, BaseRpcContext, FromExtensionConfig, NodeHooks};
use reth_rpc_server_types::RethRpcModule;

use crate::{
    AdminTxPoolApiImpl, AdminTxPoolApiServer, MempoolAdmin, MempoolClearTxpoolApiServer,
    MempoolEthApiServer, MempoolReads, SendRawTransactionValidityApiImpl,
    SendRawTransactionValidityApiServer, TransactionStatusApiImpl, TransactionStatusApiServer,
};

/// Configuration for the `TxPool` RPC extension.
#[derive(Debug, Clone, Default)]
pub struct TxPoolRpcConfig {
    /// Sequencer RPC endpoint for transaction status proxying.
    /// If None, queries the local transaction pool. Ignored when the mempool runs `on`: the
    /// status then comes from it.
    pub sequencer_rpc: Option<String>,
    /// The node's mempool. When it runs `on`, the node's own pool is closed, so the pending
    /// reads (`eth_getTransactionCount` at `pending`, `eth_getTransactionByHash` and
    /// `base_transactionStatus`) come from it instead, and the admin pool operations
    /// (`admin_dropTransaction`, `admin_dropSenderTransactions` and `admin_clearTxpool`) act on
    /// it, on the transports that serve the admin module.
    pub mempool: SharedMempool,
}

/// Extension that registers the `TxPool` RPC modules (`AdminTxPoolApi` and `TransactionStatusApi`),
/// and the mempool's pending reads and admin pool operations when it runs `on`.
#[derive(Debug)]
pub struct TxPoolRpcExtension {
    config: TxPoolRpcConfig,
}

impl BaseNodeExtension for TxPoolRpcExtension {
    fn apply(self: Box<Self>, builder: NodeHooks) -> NodeHooks {
        let config = self.config;

        builder.add_rpc_module(move |ctx: &mut BaseRpcContext<'_>| {
            // The payload service set the mode before the RPC modules are built.
            if let Some(MempoolMode::On(mempool)) = config.mempool.get() {
                let reads = MempoolReads::new(ctx.registry.eth_api().clone(), mempool.clone());
                ctx.modules
                    .merge_configured(TransactionStatusApiServer::into_rpc(reads.clone()))?;
                // Overrides reth's methods on every transport.
                ctx.modules.replace_configured(MempoolEthApiServer::into_rpc(reads))?;
                let admin = MempoolAdmin::new(mempool.clone());
                ctx.modules.merge_if_module_configured(
                    RethRpcModule::Admin,
                    AdminTxPoolApiServer::into_rpc(admin.clone()),
                )?;
                // Overrides reth's, which clears the node's closed pool, only where the admin
                // module is served.
                ctx.modules.add_or_replace_if_module_configured(
                    RethRpcModule::Admin,
                    MempoolClearTxpoolApiServer::into_rpc(admin),
                )?;
            } else {
                let status_api =
                    TransactionStatusApiImpl::new(config.sequencer_rpc, ctx.pool().clone())
                        .expect("Failed to create transaction status API");
                ctx.modules.merge_configured(TransactionStatusApiServer::into_rpc(status_api))?;
                let admin_txpool_api = AdminTxPoolApiImpl::new(ctx.pool().clone());
                ctx.modules.merge_if_module_configured(
                    RethRpcModule::Admin,
                    admin_txpool_api.into_rpc(),
                )?;
            }

            Ok(())
        })
    }
}

/// Configuration for local validity-bearing transaction ingress.
#[derive(Debug, Clone)]
pub struct SendRawTransactionValidityConfig {
    /// Maximum number of validity predicates accepted per transaction.
    pub max_validity_predicates: usize,
    /// Maximum validity-transaction lifetime, in seconds.
    pub max_validity_expiry_secs: u64,
    /// Staged sender-signature policy for validity predicates (default: off).
    pub validity_signature_mode: ValiditySignatureMode,
    /// Explain pool-full (`-32003`) rejections in the error (default: off). Enable it only on
    /// nodes that do not build blocks: writers of the validity pool wait for the explanation.
    pub pool_full_diagnosis: bool,
    /// Upstream sequencer RPC for query nodes that proxy rather than build transactions.
    pub sequencer_url: Option<String>,
    /// HTTP headers sent to the upstream sequencer, in `name=value` form.
    pub sequencer_headers: Vec<String>,
}

impl Default for SendRawTransactionValidityConfig {
    fn default() -> Self {
        Self {
            max_validity_predicates: DEFAULT_MAX_VALIDITY_PREDICATES,
            max_validity_expiry_secs: DEFAULT_MAX_VALIDITY_EXPIRY_SECS,
            validity_signature_mode: ValiditySignatureMode::Off,
            pool_full_diagnosis: false,
            sequencer_url: None,
            sequencer_headers: Vec::new(),
        }
    }
}

/// Extension registering local validity-bearing transaction ingress.
#[derive(Debug, Default)]
pub struct SendRawTransactionValidityExtension {
    config: SendRawTransactionValidityConfig,
}

impl BaseNodeExtension for SendRawTransactionValidityExtension {
    fn apply(self: Box<Self>, builder: NodeHooks) -> NodeHooks {
        let config = self.config;
        builder.add_rpc_module(move |ctx: &mut BaseRpcContext<'_>| {
            let transaction_sender = ctx.registry.eth_api().eth_api().tx_batch_sender().clone();
            let mut api = SendRawTransactionValidityApiImpl::with_validity_limits(
                ctx.provider().clone(),
                config.max_validity_predicates,
                config.max_validity_expiry_secs,
                transaction_sender,
            )
            .with_validity_signature_mode(config.validity_signature_mode)
            .with_pool_full_diagnosis(config.pool_full_diagnosis);
            if let Some(url) = &config.sequencer_url {
                api = api.with_sequencer_client(SequencerClient::new_http_with_headers(
                    url,
                    config.sequencer_headers.clone(),
                )?);
            }
            ctx.modules.merge_configured(api.into_rpc())?;
            Ok(())
        })
    }
}

impl FromExtensionConfig for SendRawTransactionValidityExtension {
    type Config = SendRawTransactionValidityConfig;

    fn from_config(config: Self::Config) -> Self {
        Self { config }
    }
}

impl FromExtensionConfig for TxPoolRpcExtension {
    type Config = TxPoolRpcConfig;

    fn from_config(config: Self::Config) -> Self {
        Self { config }
    }
}
