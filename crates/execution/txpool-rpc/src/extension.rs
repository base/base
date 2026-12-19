//! `TxPool` RPC extension for registering transaction pool management APIs.

use base_execution_rpc::SequencerClient;
pub use base_execution_txpool::{
    DEFAULT_MAX_VALIDITY_EXPIRY_SECS, DEFAULT_MAX_VALIDITY_PREDICATES, ValidityBalanceConfig,
    ValidityBalanceMode, ValiditySignatureMode,
};
use base_node_runner::{BaseNodeExtension, BaseRpcContext, FromExtensionConfig, NodeHooks};
use reth_chainspec::{ChainSpecProvider, EthChainSpec};
use reth_rpc_server_types::RethRpcModule;

use crate::{
    AdminTxPoolApiImpl, AdminTxPoolApiServer, SendRawTransactionValidityApiImpl,
    SendRawTransactionValidityApiServer, TransactionStatusApiImpl, TransactionStatusApiServer,
};

/// Configuration for the `TxPool` RPC extension.
#[derive(Debug, Clone, Default)]
pub struct TxPoolRpcConfig {
    /// Sequencer RPC endpoint for transaction status proxying.
    /// If None, queries the local transaction pool.
    pub sequencer_rpc: Option<String>,
}

/// Extension that registers the `TxPool` RPC modules (`AdminTxPoolApi` and `TransactionStatusApi`).
#[derive(Debug)]
pub struct TxPoolRpcExtension {
    config: TxPoolRpcConfig,
}

impl BaseNodeExtension for TxPoolRpcExtension {
    fn apply(self: Box<Self>, builder: NodeHooks) -> NodeHooks {
        let sequencer_rpc = self.config.sequencer_rpc;

        builder.add_rpc_module(move |ctx: &mut BaseRpcContext<'_>| {
            // Register Base transaction pool APIs.
            let status_api = TransactionStatusApiImpl::new(sequencer_rpc, ctx.pool().clone())
                .expect("Failed to create transaction status API");
            ctx.modules.merge_configured(TransactionStatusApiServer::into_rpc(status_api))?;

            // Register AdminTxPoolApi
            let admin_txpool_api = AdminTxPoolApiImpl::new(ctx.pool().clone());
            ctx.modules
                .merge_if_module_configured(RethRpcModule::Admin, admin_txpool_api.into_rpc())?;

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
    /// Minimum ETH/USDC balance gate policy at raw ingress (default: off).
    pub validity_balance: ValidityBalanceConfig,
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
            validity_balance: ValidityBalanceConfig::default(),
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
            config
                .validity_balance
                .validate_for_node(
                    ctx.provider().chain_spec().chain().id(),
                    config.sequencer_url.is_some(),
                )
                .map_err(|msg| eyre::eyre!(msg))?;
            let transaction_sender = ctx.registry.eth_api().eth_api().tx_batch_sender().clone();
            let mut api = SendRawTransactionValidityApiImpl::with_validity_limits(
                ctx.provider().clone(),
                config.max_validity_predicates,
                config.max_validity_expiry_secs,
                transaction_sender,
            )
            .with_validity_signature_mode(config.validity_signature_mode)
            .with_pool_full_diagnosis(config.pool_full_diagnosis)
            .with_validity_balance_config(config.validity_balance);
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
