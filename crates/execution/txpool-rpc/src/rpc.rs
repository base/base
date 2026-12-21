//! RPC implementation for transaction submission, status queries, and pool management.

use std::sync::Arc;

use alloy_consensus::{BlockHeader, Typed2718};
use alloy_primitives::{Address, Bytes, Signature, TxHash, U64, U128, U256};
use alloy_rpc_types_eth::error::EthRpcErrorCode;
use base_common_chains::{BaseFeature, Upgrades};
use base_common_consensus::BASE_TX_TYPE_ID;
use base_common_genesis::RollupConfig;
use base_execution_rpc::SequencerClient;
use base_execution_txpool::{
    BasePooledTransaction, DEFAULT_MAX_VALIDITY_EXPIRY_SECS, DEFAULT_MAX_VALIDITY_PREDICATES,
    TransactionValidity, ValidityAuthorization, ValidityBalanceConfig, ValidityBalanceDelegation,
    ValidityPoolFullReason, ValidityPredicate, ValiditySignatureMetrics, ValiditySignatureMode,
    deserialize_bounded_predicates,
};
use base_observability_events::{
    TransactionEventProducer, TransactionEventType, transaction_event,
};
use jsonrpsee::{
    core::{RpcResult, async_trait, client::ClientT},
    http_client::{HttpClient, HttpClientBuilder},
    proc_macros::rpc,
    rpc_params,
    types::{ErrorCode, ErrorObjectOwned},
};
use reth_chainspec::{ChainSpecProvider, EthChainSpec};
use reth_rpc_eth_types::EthApiError;
use reth_storage_api::{BlockReaderIdExt, StateProviderFactory};
use reth_transaction_pool::{
    BatchTxRequest, PoolTransaction, TransactionOrigin, TransactionPool, error::PoolError,
};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use tracing::{debug, info, warn};

/// Rejection message returned when a Base transaction validity transaction is
/// submitted before the Everest hard fork is active at the latest block.
///
/// Base transaction validity transactions are fork-gated on Everest; other transaction types (e.g.
/// EIP-1559) carry validity predicates without a fork gate.
pub const VALIDITY_TX_PRE_EVEREST_RPC_ERROR: &str = "Base transaction validity transactions are gated behind \
     the Everest hard fork; they are not accepted before Everest is active";

/// Error returned for flashblock-index predicates, which no builder can satisfy.
const FLASHBLOCK_INDEX_UNSUPPORTED_MESSAGE: &str =
    "flashblock_index predicates are not supported: Base no longer builds flashblocks";

/// Legacy full-block cadence used before Denim activates.
const LEGACY_BLOCK_INTERVAL_MILLIS: u64 = 2_000;

/// Maximum in-flight `base_transactionStatus` requests forwarded to the sequencer.
///
/// The forwarding client opens a new upstream connection for every concurrent request that
/// finds no idle one, so this cap also bounds the connections it holds. Calls over the cap fail
/// immediately with a server-busy error rather than queuing without a deadline.
const MAX_CONCURRENT_STATUS_REQUESTS: usize = 64;

/// The status of a transaction.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
pub enum Status {
    /// Transaction is not known to the node.
    Unknown,
    /// Transaction is known to the node (in mempool or confirmed).
    Known,
}

/// Response containing the status of a transaction.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
pub struct TransactionStatusResponse {
    /// The status of the queried transaction.
    pub status: Status,
}

/// Options for `base_sendRawTransactionValidity` accompanying the raw transaction.
///
/// Unknown fields are rejected so a caller cannot pad the request body with
/// irrelevant data, and `validity` is deserialized with a bounded visitor that
/// aborts once the batch exceeds [`DEFAULT_MAX_VALIDITY_PREDICATES`], capping the
/// allocation before the count is enforced by
/// [`ValidityPredicate::validate_batch`].
#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(deny_unknown_fields)]
pub struct SendRawTransactionValidityOptions {
    /// Experimental predicates transported to builders alongside the transaction.
    #[serde(deserialize_with = "deserialize_bounded_predicates")]
    pub validity: Vec<ValidityPredicate>,
    /// EIP-712 signature authorizing these predicates for the signed transaction hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validity_signature: Option<Signature>,
    /// Optional offline EIP-712 proof that a single funding EOA vouches for this sender's balance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balance_delegation: Option<ValidityBalanceDelegation>,
}

/// RPC API for transaction status
#[rpc(server, namespace = "base")]
pub trait TransactionStatusApi {
    /// Gets the status of a transaction
    #[method(name = "transactionStatus")]
    async fn transaction_status(&self, tx_hash: TxHash) -> RpcResult<TransactionStatusResponse>;
}

/// Experimental RPC API for submitting a raw transaction with validity criteria.
#[rpc(server, namespace = "base")]
pub trait SendRawTransactionValidityApi {
    /// Submits a raw transaction with predicates enforced during block construction.
    #[method(name = "sendRawTransactionValidity")]
    async fn send_raw_transaction_validity(
        &self,
        tx: Bytes,
        options: SendRawTransactionValidityOptions,
    ) -> RpcResult<TxHash>;
}

/// Admin RPC API for transaction pool management operations.
///
/// Complements the upstream `admin_clearTxpool` method provided by reth,
/// which removes all transactions from the pool.
#[rpc(server, namespace = "admin")]
pub trait AdminTxPoolApi {
    /// Drops all transactions from a specific sender address.
    #[method(name = "dropSenderTransactions")]
    async fn drop_sender_transactions(&self, sender: Address) -> RpcResult<Vec<TxHash>>;

    /// Drops a single transaction by its hash.
    #[method(name = "dropTransaction")]
    async fn drop_transaction(&self, tx_hash: TxHash) -> RpcResult<bool>;
}

/// Implementation of the Base transaction pool RPC APIs.
#[derive(Debug, Clone)]
pub struct TransactionStatusApiImpl<Pool: TransactionPool> {
    sequencer_client: Option<HttpClient>,
    sequencer_permits: Arc<Semaphore>,
    pool: Pool,
}

/// Structured JSON-RPC `error.data` payload returned with `-32003` when
/// `base_sendRawTransactionValidity` rejects a submission because the validity pool is full.
///
/// The `reason` tag and every field name are camelCase on the wire, and every quantity is a
/// `0x`-prefixed hex string, as in the Ethereum JSON-RPC API.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum ValidityPoolFullData {
    /// Raising `maxPriorityFeePerGas` to at least `min_priority_fee_per_gas` (with a covering
    /// `maxFeePerGas`) would have admitted the transaction.
    PriorityFeeTooLow {
        /// Minimum effective priority fee per gas, in wei, required to outrank the displaced pool
        /// entry (`0x`-prefixed hex quantity).
        min_priority_fee_per_gas: U128,
    },
    /// The transaction's priority fee already met the admission floor, or no priority fee was
    /// needed, but `maxFeePerGas` was too low to pay it above `base_fee_per_gas`.
    FeeCapTooLow {
        /// Minimum `maxFeePerGas`, in wei, required at the current pending base fee.
        min_max_fee_per_gas: U128,
        /// Pending block base fee per gas, in wei.
        base_fee_per_gas: U64,
        /// Effective priority fee per gas, in wei, needed above `base_fee_per_gas`.
        required_priority_fee_per_gas: U128,
    },
    /// The transaction carries a backed coinbase payment whose per-gas value falls below the
    /// pool's admission floor (`maxPriorityFeePerGas` is ignored while a backed coinbase tip is
    /// present).
    CoinbaseTipTooLow {
        /// Minimum coinbase payment, in wei, required at `gas_limit`.
        min_coinbase_tip: U256,
        /// Transaction gas limit over which `min_coinbase_tip` is amortized.
        gas_limit: U64,
        /// Minimum `maxFeePerGas`, in wei, alongside that coinbase payment: the pending base fee.
        min_max_fee_per_gas: U128,
        /// Equivalent priority fee per gas, in wei, if submitted without a coinbase payment.
        required_priority_fee_per_gas: U128,
    },
    /// The sender already occupies `max_account_slots` slots in the validity pool.
    SenderSlotLimitReached {
        /// Configured per-sender transaction slot cap.
        max_account_slots: U64,
    },
    /// The transaction sits behind a missing nonce in its lane and unexecutable transactions are
    /// evicted first.
    NonceGap {
        /// Next missing nonce expected by the sender's lane.
        expected_nonce: U64,
        /// Nonce carried by the rejected transaction.
        tx_nonce: U64,
    },
    /// An earlier transaction in the sender's lane has `maxFeePerGas` below the pending base fee,
    /// keeping the lane unexecutable.
    AncestorFeeCapBelowBaseFee {
        /// Lowest `maxFeePerGas`, in wei, among earlier transactions in the lane.
        ancestor_max_fee_per_gas: U128,
        /// Pending block base fee per gas, in wei.
        base_fee_per_gas: U64,
    },
    /// An earlier transaction in the sender's lane caps the lane's effective priority fee below
    /// the pool's admission floor.
    AncestorUnderpriced {
        /// Effective priority fee per gas, in wei, of the bottleneck ancestor run.
        ancestor_priority_fee_per_gas: U128,
        /// Minimum effective priority fee per gas, in wei, required by the pool.
        required_priority_fee_per_gas: U128,
    },
    /// Evicting every lower-ranked candidate in the pool still would not free enough capacity for
    /// this transaction.
    InsufficientCapacity,
}

impl From<ValidityPoolFullReason> for ValidityPoolFullData {
    fn from(reason: ValidityPoolFullReason) -> Self {
        match reason {
            ValidityPoolFullReason::PriorityFeeTooLow { min_priority_fee_per_gas } => {
                Self::PriorityFeeTooLow {
                    min_priority_fee_per_gas: U128::from(min_priority_fee_per_gas),
                }
            }
            ValidityPoolFullReason::FeeCapTooLow {
                min_max_fee_per_gas,
                base_fee_per_gas,
                required_priority_fee_per_gas,
            } => Self::FeeCapTooLow {
                min_max_fee_per_gas: U128::from(min_max_fee_per_gas),
                base_fee_per_gas: U64::from(base_fee_per_gas),
                required_priority_fee_per_gas: U128::from(required_priority_fee_per_gas),
            },
            ValidityPoolFullReason::CoinbaseTipTooLow {
                min_coinbase_tip,
                gas_limit,
                min_max_fee_per_gas,
                required_priority_fee_per_gas,
            } => Self::CoinbaseTipTooLow {
                min_coinbase_tip,
                gas_limit: U64::from(gas_limit),
                min_max_fee_per_gas: U128::from(min_max_fee_per_gas),
                required_priority_fee_per_gas: U128::from(required_priority_fee_per_gas),
            },
            ValidityPoolFullReason::SenderSlotLimitReached { max_account_slots, .. } => {
                Self::SenderSlotLimitReached { max_account_slots: U64::from(max_account_slots) }
            }
            ValidityPoolFullReason::NonceGap { expected_nonce, tx_nonce } => Self::NonceGap {
                expected_nonce: U64::from(expected_nonce),
                tx_nonce: U64::from(tx_nonce),
            },
            ValidityPoolFullReason::AncestorFeeCapBelowBaseFee {
                ancestor_max_fee_per_gas,
                base_fee_per_gas,
            } => Self::AncestorFeeCapBelowBaseFee {
                ancestor_max_fee_per_gas: U128::from(ancestor_max_fee_per_gas),
                base_fee_per_gas: U64::from(base_fee_per_gas),
            },
            ValidityPoolFullReason::AncestorUnderpriced {
                ancestor_priority_fee_per_gas,
                required_priority_fee_per_gas,
            } => Self::AncestorUnderpriced {
                ancestor_priority_fee_per_gas: U128::from(ancestor_priority_fee_per_gas),
                required_priority_fee_per_gas: U128::from(required_priority_fee_per_gas),
            },
            ValidityPoolFullReason::InsufficientCapacity => Self::InsufficientCapacity,
        }
    }
}

impl ValidityPoolFullData {
    /// Maps the pool's rejection of a validity submission to its JSON-RPC error.
    ///
    /// A diagnosed pool-full rejection keeps the `-32003` code and `txpool is full` message
    /// prefix of the undiagnosed one, and adds the reason to the message and as structured
    /// `error.data`. Every other rejection keeps reth's mapping.
    pub fn rpc_error(error: PoolError) -> ErrorObjectOwned {
        ValidityPoolFullReason::from_pool_error(&error).map_or_else(
            || EthApiError::from(error).into(),
            |reason| {
                ErrorObjectOwned::owned(
                    EthRpcErrorCode::TransactionRejected.code(),
                    reason.to_string(),
                    Some(Self::from(reason)),
                )
            },
        )
    }
}

/// Local mempool-ingress implementation for validity-bearing transactions.
#[derive(Debug, Clone)]
pub struct SendRawTransactionValidityApiImpl<Provider> {
    provider: Provider,
    max_validity_predicates: usize,
    max_validity_expiry_secs: u64,
    validity_signature_mode: ValiditySignatureMode,
    pool_full_diagnosis: bool,
    validity_balance: ValidityBalanceConfig,
    sequencer_client: Option<SequencerClient>,
    transaction_sender: tokio::sync::mpsc::UnboundedSender<BatchTxRequest<BasePooledTransaction>>,
}

impl<Provider> SendRawTransactionValidityApiImpl<Provider> {
    /// Creates a validity transaction ingress backed by the shared pool sender and default limits.
    pub fn new(
        provider: Provider,
        transaction_sender: tokio::sync::mpsc::UnboundedSender<
            BatchTxRequest<BasePooledTransaction>,
        >,
    ) -> Self {
        Self::with_validity_limits(
            provider,
            DEFAULT_MAX_VALIDITY_PREDICATES,
            DEFAULT_MAX_VALIDITY_EXPIRY_SECS,
            transaction_sender,
        )
    }

    /// Creates a validity transaction ingress with a predicate limit and default expiry window.
    pub fn with_max_validity_predicates(
        provider: Provider,
        max_validity_predicates: usize,
        transaction_sender: tokio::sync::mpsc::UnboundedSender<
            BatchTxRequest<BasePooledTransaction>,
        >,
    ) -> Self {
        Self::with_validity_limits(
            provider,
            max_validity_predicates,
            DEFAULT_MAX_VALIDITY_EXPIRY_SECS,
            transaction_sender,
        )
    }

    /// Creates a validity transaction ingress with explicit predicate and expiry limits.
    pub fn with_validity_limits(
        provider: Provider,
        max_validity_predicates: usize,
        max_validity_expiry_secs: u64,
        transaction_sender: tokio::sync::mpsc::UnboundedSender<
            BatchTxRequest<BasePooledTransaction>,
        >,
    ) -> Self {
        Self {
            provider,
            max_validity_predicates,
            max_validity_expiry_secs,
            validity_signature_mode: ValiditySignatureMode::Off,
            pool_full_diagnosis: false,
            validity_balance: ValidityBalanceConfig::default(),
            sequencer_client: None,
            transaction_sender,
        }
    }

    /// Sets the staged validity-signature rollout policy (default: off).
    #[must_use]
    pub const fn with_validity_signature_mode(mut self, mode: ValiditySignatureMode) -> Self {
        self.validity_signature_mode = mode;
        self
    }

    /// Asks the pool to explain why a submission it rejects as full was rejected (default: off).
    ///
    /// The explanation walks the pool's eviction order under the validity pool's read lock, so
    /// writers of that pool wait for it. Only nodes that do not build blocks, such as forwarding
    /// mempool nodes, should enable it.
    #[must_use]
    pub const fn with_pool_full_diagnosis(mut self, enabled: bool) -> Self {
        self.pool_full_diagnosis = enabled;
        self
    }

    /// Sets the minimum ETH/USDC balance gate configuration (default: off).
    #[must_use]
    pub const fn with_validity_balance_config(mut self, config: ValidityBalanceConfig) -> Self {
        self.validity_balance = config;
        self
    }

    /// Proxies validity submissions to the configured sequencer rather than the local pool.
    pub fn with_sequencer_client(mut self, client: SequencerClient) -> Self {
        self.sequencer_client = Some(client);
        self
    }
}

impl<Provider> SendRawTransactionValidityApiImpl<Provider>
where
    Provider: BlockReaderIdExt + ChainSpecProvider<ChainSpec: Upgrades>,
{
    /// Returns the latest committed header's `(number, timestamp)`, or `None` when no canonical
    /// head exists (e.g. before genesis is committed).
    fn latest_block_number_and_timestamp(&self) -> RpcResult<Option<(u64, u64)>> {
        let header = self.provider.latest_header().map_err(|error| {
            ErrorObjectOwned::owned(
                ErrorCode::InternalError.code(),
                format!("failed to resolve latest header: {error}"),
                None::<()>,
            )
        })?;
        Ok(header.map(|header| (header.number(), header.timestamp())))
    }

    /// Returns whether the block being built uses Denim's native 200ms cadence.
    fn builds_subsecond_blocks(&self, latest_timestamp: u64) -> bool {
        // The target build can be the first Denim block even though the latest committed header
        // is pre-Denim. Check both its parent timestamp and the next legacy block timestamp so
        // the transition block counts as a subsecond block.
        let next_legacy_timestamp =
            latest_timestamp.saturating_add(LEGACY_BLOCK_INTERVAL_MILLIS.saturating_div(1_000));
        let chain_spec = self.provider.chain_spec();
        chain_spec.is_feature_active_at_timestamp(BaseFeature::SubsecondBlocks, latest_timestamp)
            || chain_spec
                .is_feature_active_at_timestamp(BaseFeature::SubsecondBlocks, next_legacy_timestamp)
    }

    /// Returns the full-block interval, in milliseconds, of the block being built.
    fn block_interval_millis(&self, latest_timestamp: u64) -> u64 {
        if self.builds_subsecond_blocks(latest_timestamp) {
            RollupConfig::NATIVE_SUBSECOND_BLOCK_INTERVAL_MILLIS
        } else {
            LEGACY_BLOCK_INTERVAL_MILLIS
        }
    }
}

impl<Pool: TransactionPool + 'static> TransactionStatusApiImpl<Pool> {
    /// Creates a new transaction status API instance.
    ///
    /// If `sequencer_url` is provided, transaction status queries are forwarded to the
    /// sequencer. Otherwise, the local transaction pool is used.
    pub fn new(
        sequencer_url: Option<String>,
        pool: Pool,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let sequencer_client = if let Some(ref url) = sequencer_url {
            debug!("fetching transaction status from sequencer");
            Some(HttpClientBuilder::default().build(url)?)
        } else {
            debug!("fetching transaction status from local transaction pool");
            None
        };

        Ok(Self {
            sequencer_client,
            sequencer_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_STATUS_REQUESTS)),
            pool,
        })
    }
}

#[async_trait]
impl<Pool: TransactionPool + 'static> TransactionStatusApiServer
    for TransactionStatusApiImpl<Pool>
{
    async fn transaction_status(&self, tx_hash: TxHash) -> RpcResult<TransactionStatusResponse> {
        let Some(ref sequencer_client) = self.sequencer_client else {
            let status = if self.pool.contains(&tx_hash) { Status::Known } else { Status::Unknown };
            return Ok(TransactionStatusResponse { status });
        };

        let Ok(_permit) = self.sequencer_permits.try_acquire() else {
            return Err(ErrorCode::ServerIsBusy.into());
        };
        sequencer_client
            .request::<TransactionStatusResponse, _>("base_transactionStatus", rpc_params![tx_hash])
            .await
            .map_err(|e| {
                warn!(tx_hash = %tx_hash, error = %e, "failed to fetch transaction status");
                ErrorObjectOwned::owned(
                    ErrorCode::InternalError.code(),
                    format!("failed to fetch transaction status: {e}"),
                    None::<()>,
                )
            })
    }
}

#[async_trait]
impl<Provider> SendRawTransactionValidityApiServer for SendRawTransactionValidityApiImpl<Provider>
where
    Provider:
        BlockReaderIdExt + ChainSpecProvider<ChainSpec: Upgrades> + StateProviderFactory + 'static,
{
    async fn send_raw_transaction_validity(
        &self,
        tx: Bytes,
        options: SendRawTransactionValidityOptions,
    ) -> RpcResult<TxHash> {
        // Reject before forwarding so the submitter gets an error from the first node instead of
        // a hash for a transaction that will never be included.
        if options
            .validity
            .iter()
            .any(|predicate| matches!(predicate, ValidityPredicate::FlashblockIndex { .. }))
        {
            return Err(ErrorObjectOwned::owned(
                ErrorCode::InvalidParams.code(),
                FLASHBLOCK_INDEX_UNSUPPORTED_MESSAGE,
                None::<()>,
            ));
        }

        if let Some(client) = &self.sequencer_client {
            return client
                .request("base_sendRawTransactionValidity", (tx, options))
                .await
                .map_err(ErrorObjectOwned::from);
        }

        let latest = self.latest_block_number_and_timestamp()?;

        ValidityPredicate::validate_batch(&options.validity, self.max_validity_predicates)
            .map_err(|error| {
                ErrorObjectOwned::owned(
                    ErrorCode::InvalidParams.code(),
                    error.to_string(),
                    None::<()>,
                )
            })?;

        // Every validity transaction must carry a finite `block_number` expiry. When a canonical
        // head exists, also reject bounds already in the past and bounds outside the configured
        // wall-clock window. This validates the submission without injecting or rewriting a
        // predicate.
        let expiry_validation = match latest {
            Some((latest_block, latest_timestamp)) => {
                ValidityPredicate::validate_block_expiry_bounds(
                    &options.validity,
                    latest_block.saturating_add(1),
                    self.max_validity_expiry_secs,
                    self.block_interval_millis(latest_timestamp),
                )
            }
            // Before genesis is committed there is no build target from which to measure the
            // window, but a finite expiry is still mandatory.
            None => ValidityPredicate::validate_has_block_expiry(&options.validity),
        };
        expiry_validation.map_err(|error| {
            // The returned message omits the local head; keep it in the log for diagnosing
            // ingress latency.
            debug!(error = ?error, "rejected validity transaction block expiry");
            ErrorObjectOwned::owned(ErrorCode::InvalidParams.code(), error.to_string(), None::<()>)
        })?;

        let transaction =
            BasePooledTransaction::recover_raw_transaction(tx.as_ref()).map_err(|error| {
                ErrorObjectOwned::owned(
                    ErrorCode::InvalidParams.code(),
                    format!("failed to decode transaction: {error}"),
                    None::<()>,
                )
            })?;

        // Base transaction validity transactions are fork-gated on Everest. Other
        // transaction types (e.g. EIP-1559) carry validity predicates without a fork gate and are
        // accepted before Everest activates.
        let base_tx_active = latest.is_some_and(|(_, timestamp)| {
            self.provider
                .chain_spec()
                .is_feature_active_at_timestamp(BaseFeature::TxBase, timestamp)
        });
        if transaction.ty() == BASE_TX_TYPE_ID && !base_tx_active {
            return Err(ErrorObjectOwned::owned(
                ErrorCode::InvalidParams.code(),
                VALIDITY_TX_PRE_EVEREST_RPC_ERROR,
                None::<()>,
            ));
        }

        let signed = options.validity_signature.is_some();
        let validity = ValidityAuthorization::validate_recovered(
            &transaction,
            TransactionValidity {
                validity: options.validity,
                validity_signature: options.validity_signature,
            },
            self.validity_signature_mode,
        )
        .map_err(|error| {
            ValiditySignatureMetrics::rejected("ingress", error.as_label()).increment(1);
            ErrorObjectOwned::owned(
                ErrorCode::InvalidParams.code(),
                error.to_string(),
                Some(error.as_label()),
            )
        })?;
        ValiditySignatureMetrics::accepted("ingress", if signed { "signed" } else { "unsigned" })
            .increment(1);

        self.validity_balance
            .check(
                &self.provider,
                self.provider.chain_spec().chain().id(),
                transaction.sender(),
                options.balance_delegation.as_ref(),
                latest.map_or(0, |(_, timestamp)| timestamp),
            )
            .map_err(|error| {
                let data = error.rejection_label();
                let code = if data.is_some() {
                    ErrorCode::InvalidParams.code()
                } else {
                    ErrorCode::InternalError.code()
                };
                ErrorObjectOwned::owned(code, error.to_string(), data)
            })?;

        let tx_hash = *transaction.hash();
        let _ = transaction_event!(
            producer: TransactionEventProducer::BaseRethNode,
            event_type: TransactionEventType::TxpoolSendRawTransactionValidity,
            tx_hash: tx_hash,
            data: {
                "rpc_method" => "base_sendRawTransactionValidity",
                "validity_predicates" => &validity.validity,
            },
        );

        // Retain predicates and their authorization for canonical forwarding to builders, and,
        // where enabled, ask the pool to explain a pool-full rejection so the submitter learns
        // what would admit it.
        let mut transaction = transaction.with_validity(validity);
        if self.pool_full_diagnosis {
            transaction = transaction.with_pool_full_diagnosis();
        }
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        self.transaction_sender
            .send(BatchTxRequest::new(TransactionOrigin::Private, transaction, response_tx))
            .map_err(|_| ErrorObjectOwned::from(EthApiError::BatchTxSendError))?;
        response_rx
            .await
            .map_err(|error| ErrorObjectOwned::from(EthApiError::from(error)))?
            .map_err(ValidityPoolFullData::rpc_error)?;

        Ok(tx_hash)
    }
}

/// Implementation of the admin transaction pool management RPC API.
#[derive(Debug)]
pub struct AdminTxPoolApiImpl<Pool: TransactionPool> {
    pool: Pool,
}

impl<Pool: TransactionPool + 'static> AdminTxPoolApiImpl<Pool> {
    /// Creates a new admin transaction pool management API instance.
    pub const fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl<Pool: TransactionPool + 'static> AdminTxPoolApiServer for AdminTxPoolApiImpl<Pool> {
    async fn drop_sender_transactions(&self, sender: Address) -> RpcResult<Vec<TxHash>> {
        let removed = self.pool.remove_transactions_by_sender(sender);
        let hashes: Vec<TxHash> = removed.iter().map(|tx| *tx.hash()).collect();
        info!(sender = %sender, count = hashes.len(), "dropped transactions by sender");
        Ok(hashes)
    }

    async fn drop_transaction(&self, tx_hash: TxHash) -> RpcResult<bool> {
        let removed = self.pool.remove_transactions(vec![tx_hash]);
        let was_removed = !removed.is_empty();
        info!(tx_hash = %tx_hash, removed = was_removed, "dropped transaction");
        Ok(was_removed)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use alloy_consensus::{BlockBody, Header, SignableTransaction, TxEip1559};
    use alloy_eips::eip2718::Encodable2718;
    use alloy_primitives::{Address, B256, Bytes, TxHash, TxKind, U256};
    use alloy_signer::SignerSync;
    use alloy_signer_local::PrivateKeySigner;
    use base_common_chains::ChainConfig;
    use base_common_consensus::{
        BaseBlock, BasePooledTransaction as ConsensusPooledTransaction, BasePrimitives, TxBase,
        TxBaseSigned,
    };
    use base_common_genesis::BaseUpgrade;
    use base_execution_chainspec::{BaseChainSpec, BaseChainSpecBuilder};
    use base_execution_evm::BaseEvmConfig;
    use base_execution_txpool::{
        BASE_MAINNET_USDC_ADDRESS, BaseL1BlockInfo, BaseOrdering, BaseTransactionPool,
        BaseTransactionValidator, ValidityBalanceMode, ValidityPoolLimits,
    };
    use base_observability_events::{
        TransactionEventBuilder, TransactionEventCapture, TransactionEventProducer,
        TransactionEventType,
    };
    use base_test_utils::build_test_genesis_everest;
    use httpmock::prelude::*;
    use jsonrpsee::{
        RpcModule,
        server::{Server, ServerConfig, ServerHandle},
    };
    use reth_chainspec::ForkCondition;
    use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
    use reth_tasks::Runtime;
    use reth_transaction_pool::{
        BatchTxProcessor, Pool, PoolConfig, PoolTransaction, TransactionOrigin,
        blobstore::InMemoryBlobStore,
        error::PoolErrorKind,
        noop::NoopTransactionPool,
        test_utils::{MockTransaction, testing_pool},
        validate::EthTransactionValidatorBuilder,
    };
    use serde_json::{self, json};
    use tokio::task::JoinSet;

    use super::*;

    fn signed_validity_request(
        signer: &PrivateKeySigner,
    ) -> (Bytes, SendRawTransactionValidityOptions) {
        let raw = signed_eip1559(signer, 0, 1);
        let tx: BasePooledTransaction =
            BasePooledTransaction::recover_raw_transaction(&raw).unwrap();
        let (_, mut options) = validity_request(raw.clone());
        options.validity_signature = Some(
            signer
                .sign_hash_sync(&ValidityAuthorization::signing_hash(
                    8453,
                    *tx.hash(),
                    &options.validity,
                ))
                .unwrap(),
        );
        (raw, options)
    }

    #[rstest::rstest]
    #[case::off_unsigned(ValiditySignatureMode::Off, false, false, false, None)]
    #[case::off_signed(ValiditySignatureMode::Off, true, false, false, None)]
    #[case::off_tampered(ValiditySignatureMode::Off, true, true, false, None)]
    #[case::off_wrong_key(ValiditySignatureMode::Off, true, false, true, None)]
    #[case::optional_unsigned(ValiditySignatureMode::VerifyIfPresent, false, false, false, None)]
    #[case::optional_signed(ValiditySignatureMode::VerifyIfPresent, true, false, false, None)]
    #[case::optional_tampered(
        ValiditySignatureMode::VerifyIfPresent,
        true,
        true,
        false,
        Some("invalid")
    )]
    #[case::optional_wrong_key(
        ValiditySignatureMode::VerifyIfPresent,
        true,
        false,
        true,
        Some("invalid")
    )]
    #[case::required_missing(ValiditySignatureMode::Required, false, false, false, Some("missing"))]
    #[case::required_signed(ValiditySignatureMode::Required, true, false, false, None)]
    #[case::required_tampered(ValiditySignatureMode::Required, true, true, false, Some("invalid"))]
    #[case::required_wrong_key(ValiditySignatureMode::Required, true, false, true, Some("invalid"))]
    #[tokio::test]
    async fn signature_policy_at_ingress_records_admission_and_rejection(
        #[case] mode: ValiditySignatureMode,
        #[case] sign: bool,
        #[case] tamper: bool,
        #[case] wrong_key: bool,
        #[case] reason: Option<&str>,
    ) {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let signer = PrivateKeySigner::random();
        let (raw, mut options) = signed_validity_request(&signer);
        if !sign {
            options.validity_signature = None;
        }
        if wrong_key {
            let tx: BasePooledTransaction =
                BasePooledTransaction::recover_raw_transaction(&raw).unwrap();
            options.validity_signature = Some(
                PrivateKeySigner::random()
                    .sign_hash_sync(&ValidityAuthorization::signing_hash(
                        8453,
                        *tx.hash(),
                        &options.validity,
                    ))
                    .unwrap(),
            );
        }
        if tamper {
            options.validity.push(ValidityPredicate::Balance {
                address: Address::ZERO,
                op: base_execution_txpool::ValidityOperator::Equal,
                value: U256::ZERO,
            });
        }
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let rpc = SendRawTransactionValidityApiImpl::new(everest_provider(), sender)
            .with_validity_signature_mode(mode);
        let response = rpc.send_raw_transaction_validity(raw, options);
        tokio::pin!(response);
        if let Some(reason) = reason {
            let error = response.await.unwrap_err();
            assert_eq!(error.code(), ErrorCode::InvalidParams.code());
            assert_eq!(
                serde_json::from_str::<String>(error.data().unwrap().get()).unwrap(),
                reason
            );
            assert!(matches!(
                receiver.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ));
        } else {
            let queued = tokio::select! {
                result = &mut response => panic!("valid sidecar failed before pool submission: {result:?}"),
                request = receiver.recv() => request.expect("valid sidecar should be submitted to the pool"),
            };
            drop(queued);
        }
        let snapshot = snapshotter.snapshot().into_vec();
        let expected_name = if reason.is_some() {
            "txpool.validity_signature.rejected"
        } else {
            "txpool.validity_signature.accepted"
        };
        let expected_label = reason.unwrap_or(if sign { "signed" } else { "unsigned" });
        let label_name = if reason.is_some() { "reason" } else { "signature" };
        assert!(
            snapshot.iter().any(|(key, _, _, value)| {
                key.key().name() == expected_name
                    && key.key().labels().any(|l| l.key() == "site" && l.value() == "ingress")
                    && key
                        .key()
                        .labels()
                        .any(|l| l.key() == label_name && l.value() == expected_label)
                    && matches!(value, metrics_util::debugging::DebugValue::Counter(1))
            }),
            "signature rollout must be observable through its dedicated metrics"
        );
    }

    #[tokio::test]
    async fn signed_validity_ingress_accepts_eoa_authenticated_base_tx() {
        let signer = PrivateKeySigner::random();
        let raw = signed_base_tx(&signer);
        let tx: BasePooledTransaction =
            BasePooledTransaction::recover_raw_transaction(&raw).unwrap();
        let (_, mut options) = validity_request(raw.clone());
        options.validity_signature = Some(
            signer
                .sign_hash_sync(&ValidityAuthorization::signing_hash(
                    8453,
                    *tx.hash(),
                    &options.validity,
                ))
                .unwrap(),
        );
        let rpc = validity_rpc(everest_provider())
            .with_validity_signature_mode(ValiditySignatureMode::Required);
        let error = rpc.send_raw_transaction_validity(raw, options).await.unwrap_err();
        assert_ne!(error.code(), ErrorCode::InvalidParams.code(), "{error}");
    }

    #[tokio::test]
    async fn signed_validity_ingress_default_off_accepts_signed_sidecars() {
        let (raw, mut options) = signed_validity_request(&PrivateKeySigner::random());
        let rpc = validity_rpc(everest_provider());
        let error =
            rpc.send_raw_transaction_validity(raw.clone(), options.clone()).await.unwrap_err();
        assert_ne!(error.code(), ErrorCode::InvalidParams.code(), "{error}");
        options.validity_signature = None;
        let error = rpc.send_raw_transaction_validity(raw, options).await.unwrap_err();
        assert_ne!(error.code(), ErrorCode::InvalidParams.code(), "{error}");
    }

    #[tokio::test]
    async fn proxy_preserves_signed_validity_even_when_local_enforcement_is_off() {
        let sequencer = MockServer::start();
        let (raw, options) = signed_validity_request(&PrivateKeySigner::random());
        let expected_hash = TxHash::repeat_byte(0x42);
        let mock = sequencer.mock(|when, then| {
            when.method(POST).path("/").json_body(json!({
                "jsonrpc": "2.0", "id": 0, "method": "base_sendRawTransactionValidity",
                "params": [raw, options],
            }));
            then.status(200)
                .header("content-type", "application/json")
                .json_body(json!({"jsonrpc": "2.0", "id": 0, "result": expected_hash}));
        });
        let client = SequencerClient::new_http_with_headers(sequencer.base_url(), vec![]).unwrap();
        let rpc = SendRawTransactionValidityApiImpl::new(
            pre_everest_provider(),
            test_transaction_sender(),
        )
        .with_sequencer_client(client);
        assert_eq!(rpc.send_raw_transaction_validity(raw, options).await.unwrap(), expected_hash);
        mock.assert();
    }

    /// Provider whose latest header sits after Everest activation, so the fork gate is open.
    fn everest_provider() -> MockEthProvider<BasePrimitives, Arc<BaseChainSpec>> {
        let mut genesis = build_test_genesis_everest();
        genesis.config.chain_id = ChainConfig::mainnet().chain_id;
        MockEthProvider::<BasePrimitives>::new()
            .with_chain_spec(Arc::new(BaseChainSpec::from_genesis(genesis)))
            .with_genesis_block()
    }

    /// Provider whose latest header predates Everest activation, so the fork gate is closed.
    fn pre_everest_provider() -> MockEthProvider<BasePrimitives, Arc<BaseChainSpec>> {
        MockEthProvider::<BasePrimitives>::new()
            .with_chain_spec(Arc::new(
                BaseChainSpecBuilder::base_mainnet().cobalt_activated().build(),
            ))
            .with_genesis_block()
    }

    /// Provider with a header index entry but no block, so the latest header resolves to `None`.
    fn provider_without_canonical_header() -> MockEthProvider<BasePrimitives, Arc<BaseChainSpec>> {
        let provider = MockEthProvider::<BasePrimitives>::new()
            .with_chain_spec(Arc::new(BaseChainSpecBuilder::base_mainnet().build()));
        provider.add_header(B256::repeat_byte(0x01), Header::default());
        assert!(provider.latest_header().unwrap().is_none());
        provider
    }

    fn validity_pool() -> NoopTransactionPool<BasePooledTransaction> {
        NoopTransactionPool::<BasePooledTransaction>::new()
    }

    fn test_transaction_sender()
    -> tokio::sync::mpsc::UnboundedSender<BatchTxRequest<BasePooledTransaction>> {
        tokio::sync::mpsc::unbounded_channel().0
    }

    fn validity_rpc<Provider>(provider: Provider) -> SendRawTransactionValidityApiImpl<Provider>
    where
        Provider: BlockReaderIdExt
            + ChainSpecProvider<ChainSpec: Upgrades>
            + StateProviderFactory
            + 'static,
    {
        let (processor, transaction_sender) =
            reth_transaction_pool::BatchTxProcessor::new(validity_pool(), 1);
        tokio::spawn(processor);
        SendRawTransactionValidityApiImpl::new(provider, transaction_sender)
    }

    fn validity_request(tx: Bytes) -> (Bytes, SendRawTransactionValidityOptions) {
        (
            tx,
            SendRawTransactionValidityOptions {
                validity: vec![
                    ValidityPredicate::Storage {
                        address: Address::repeat_byte(0xab),
                        slot: U256::from(1),
                        mask: U256::MAX,
                        op: base_execution_txpool::ValidityOperator::Equal,
                        value: U256::from(0x789),
                    },
                    ValidityPredicate::BlockNumber {
                        op: base_execution_txpool::ValidityOperator::LessThanOrEqual,
                        value: U256::from(31),
                    },
                ],
                validity_signature: None,
                balance_delegation: None,
            },
        )
    }

    /// One of each predicate variant the node admits.
    fn all_predicate_variants() -> Vec<ValidityPredicate> {
        vec![
            ValidityPredicate::Balance {
                address: Address::repeat_byte(0x11),
                op: base_execution_txpool::ValidityOperator::GreaterThanOrEqual,
                value: U256::from(1),
            },
            ValidityPredicate::Nonce {
                address: Address::repeat_byte(0x11),
                op: base_execution_txpool::ValidityOperator::GreaterThanOrEqual,
                value: U256::from(1),
            },
            ValidityPredicate::Storage {
                address: Address::repeat_byte(0xab),
                slot: U256::from(1),
                mask: U256::MAX,
                op: base_execution_txpool::ValidityOperator::Equal,
                value: U256::from(0x789),
            },
            ValidityPredicate::BlockNumber {
                op: base_execution_txpool::ValidityOperator::LessThan,
                value: U256::from(32),
            },
        ]
    }

    #[test]
    fn block_interval_millis_uses_the_active_full_block_cadence() {
        let legacy = SendRawTransactionValidityApiImpl::new(
            pre_everest_provider(),
            test_transaction_sender(),
        );
        assert_eq!(legacy.block_interval_millis(0), LEGACY_BLOCK_INTERVAL_MILLIS);

        let denim_provider = MockEthProvider::<BasePrimitives>::new()
            .with_chain_spec(Arc::new(
                BaseChainSpecBuilder::base_mainnet()
                    .with_fork(BaseUpgrade::Denim, ForkCondition::Timestamp(0))
                    .build(),
            ))
            .with_genesis_block();
        let denim =
            SendRawTransactionValidityApiImpl::new(denim_provider, test_transaction_sender());
        assert_eq!(
            denim.block_interval_millis(0),
            RollupConfig::NATIVE_SUBSECOND_BLOCK_INTERVAL_MILLIS
        );

        let transition_provider = MockEthProvider::<BasePrimitives>::new()
            .with_chain_spec(Arc::new(
                BaseChainSpecBuilder::base_mainnet()
                    .with_fork(BaseUpgrade::Denim, ForkCondition::Timestamp(2))
                    .build(),
            ))
            .with_genesis_block();
        let transition =
            SendRawTransactionValidityApiImpl::new(transition_provider, test_transaction_sender());
        assert_eq!(
            transition.block_interval_millis(0),
            RollupConfig::NATIVE_SUBSECOND_BLOCK_INTERVAL_MILLIS
        );
    }

    fn flashblock_index_request() -> (Bytes, SendRawTransactionValidityOptions) {
        let signer = PrivateKeySigner::random();
        let (raw, mut options) = validity_request(signed_eip1559(&signer, 0, 1));
        options.validity.push(ValidityPredicate::FlashblockIndex {
            op: base_execution_txpool::ValidityOperator::GreaterThanOrEqual,
            value: U256::from(1),
        });
        (raw, options)
    }

    #[tokio::test]
    async fn send_raw_transaction_validity_rejects_flashblock_index_without_denim() {
        // Mainnet's chain spec has not activated Denim at the genesis timestamp.
        let rpc = validity_rpc(pre_everest_provider());
        let (raw, options) = flashblock_index_request();

        let error = rpc
            .send_raw_transaction_validity(raw, options)
            .await
            .expect_err("flashblock-index predicates should be rejected");

        assert_eq!(error.code(), ErrorCode::InvalidParams.code());
        assert_eq!(error.message(), FLASHBLOCK_INDEX_UNSUPPORTED_MESSAGE);
    }

    #[tokio::test]
    async fn forwarding_node_rejects_flashblock_index_without_denim_or_forwarding() {
        let sequencer = MockServer::start();
        let mock = sequencer.mock(|when, then| {
            when.method(POST).path("/");
            then.status(200)
                .header("content-type", "application/json")
                .json_body(json!({"jsonrpc": "2.0", "id": 0, "result": TxHash::ZERO}));
        });
        let client = SequencerClient::new_http_with_headers(sequencer.base_url(), vec![]).unwrap();
        let rpc = SendRawTransactionValidityApiImpl::new(
            pre_everest_provider(),
            test_transaction_sender(),
        )
        .with_sequencer_client(client);
        let (raw, options) = flashblock_index_request();

        let error = rpc
            .send_raw_transaction_validity(raw, options)
            .await
            .expect_err("a forwarding node should reject flashblock-index predicates");

        assert_eq!(error.code(), ErrorCode::InvalidParams.code());
        assert_eq!(error.message(), FLASHBLOCK_INDEX_UNSUPPORTED_MESSAGE);
        mock.assert_calls(0);
    }

    fn signed_eip1559(signer: &PrivateKeySigner, nonce: u64, priority_fee: u128) -> Bytes {
        let tx = TxEip1559 {
            chain_id: 8453,
            nonce,
            gas_limit: 21_000,
            max_fee_per_gas: 1_000_000_000,
            max_priority_fee_per_gas: priority_fee,
            to: TxKind::Call(Address::repeat_byte(0x11)),
            value: U256::ZERO,
            access_list: Default::default(),
            input: Default::default(),
        };
        let signature = signer.sign_hash_sync(&tx.signature_hash()).expect("test signer");
        tx.into_signed(signature).encoded_2718().into()
    }

    /// Builds a raw, EOA-recoverable Base transaction with a k1 sender authenticator.
    fn signed_base_tx(signer: &PrivateKeySigner) -> Bytes {
        let tx = TxBase {
            chain_id: ChainConfig::mainnet().chain_id,
            sender: None,
            nonce_key: U256::ZERO,
            nonce_sequence: 0,
            valid_after: 0,
            valid_before: 0,
            max_priority_fee_per_gas: 0,
            max_fee_per_gas: 1,
            gas_limit: 50_000,
            account_changes: Vec::new(),
            calls: Vec::new(),
            metadata: Bytes::new(),
            payer: None,
        };
        let signature = signer.sign_hash_sync(&tx.sender_signature_hash()).expect("test signer");
        // The EOA sender authenticator is a canonical 65-byte `r || s || v` blob with `v` in
        // Electrum notation (`27`/`28`), which is what recovery requires.
        let mut sender_auth = [0u8; 65];
        sender_auth[..32].copy_from_slice(&signature.r().to_be_bytes::<32>());
        sender_auth[32..64].copy_from_slice(&signature.s().to_be_bytes::<32>());
        sender_auth[64] = 27 + u8::from(signature.v());
        let signed = TxBaseSigned::new(tx, Bytes::from(sender_auth.to_vec()), Bytes::new());
        ConsensusPooledTransaction::Base(signed).encoded_2718().into()
    }

    #[test]
    fn send_raw_transaction_validity_request_uses_positional_params() {
        let (tx, options) = validity_request(Bytes::from_static(&[0x02]));

        // The raw transaction is the leading bare param, serialized as a hex string.
        let tx_value = serde_json::to_value(tx).expect("tx should serialize");
        assert_eq!(tx_value, "0x02");

        // The options object carries only `validity` alongside the transaction.
        let options_value = serde_json::to_value(options).expect("options should serialize");
        assert!(options_value.get("tx").is_none());
        assert_eq!(options_value["validity"][0]["type"], "storage");
        assert_eq!(options_value["validity"][0]["params"]["slot"], "0x1");
    }

    #[test]
    fn send_raw_transaction_validity_options_reject_unknown_fields() {
        // An unknown top-level field must be rejected before any transaction
        // processing, so an attacker cannot pad the request body with
        // irrelevant data that still consumes the request-body budget.
        let json = r#"{"validity":[],"unexpected":"padding"}"#;

        let error = serde_json::from_str::<SendRawTransactionValidityOptions>(json)
            .expect_err("unknown fields must be rejected");
        assert!(
            error.to_string().contains("unexpected"),
            "error should name the unknown field: {error}"
        );
    }

    #[test]
    fn send_raw_transaction_validity_options_accept_known_fields() {
        let json = r#"{"validity":[{"type":"balance","params":{"address":"0x1111111111111111111111111111111111111111","op":">=","value":"0x1"}}]}"#;

        let options: SendRawTransactionValidityOptions =
            serde_json::from_str(json).expect("known fields must deserialize");
        assert_eq!(
            options.validity,
            vec![ValidityPredicate::Balance {
                address: Address::repeat_byte(0x11),
                op: base_execution_txpool::ValidityOperator::GreaterThanOrEqual,
                value: U256::from(1),
            }]
        );
    }

    #[test]
    fn send_raw_transaction_validity_event_data_serializes_all_predicate_variants() {
        assert_eq!(
            serde_json::to_value(all_predicate_variants()).unwrap(),
            json!([
                {
                    "type": "balance",
                    "params": {
                        "address": "0x1111111111111111111111111111111111111111",
                        "op": ">=",
                        "value": "0x1",
                    },
                },
                {
                    "type": "nonce",
                    "params": {
                        "address": "0x1111111111111111111111111111111111111111",
                        "op": ">=",
                        "value": "0x1",
                    },
                },
                {
                    "type": "storage",
                    "params": {
                        "address": "0xabababababababababababababababababababab",
                        "slot": "0x1",
                        "mask": "0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
                        "op": "=",
                        "value": "0x789",
                    },
                },
                {
                    "type": "block_number",
                    "params": {
                        "op": "<",
                        "value": "0x20",
                    },
                },
            ])
        );
    }

    #[test]
    fn send_raw_transaction_validity_event_envelope_joins_on_tx_hash() {
        let tx_hash = TxHash::repeat_byte(0x11);
        let event = TransactionEventBuilder::new(
            TransactionEventProducer::BaseRethNode,
            TransactionEventType::TxpoolSendRawTransactionValidity,
        )
        .tx_hash(tx_hash)
        .data_field("rpc_method", json!("base_sendRawTransactionValidity"))
        .data_field("validity_predicates", json!(all_predicate_variants()))
        .build_with_network("base-devnet");

        event.validate().expect("admission event should be valid");
        assert_eq!(event.event_type.to_string(), "TXPOOL_SEND_RAW_TRANSACTION_VALIDITY");
        assert_eq!(event.tx_hash, Some(tx_hash));
        assert!(event.data.contains_key("validity_predicates"));
    }

    #[tokio::test]
    async fn send_raw_transaction_validity_emits_predicate_list_on_admission() {
        let capture = TransactionEventCapture::install();
        let signer = PrivateKeySigner::random();
        let raw = signed_eip1559(&signer, 0, 1);
        let rpc = validity_rpc(pre_everest_provider());
        let options = SendRawTransactionValidityOptions {
            validity: all_predicate_variants(),
            ..Default::default()
        };

        // Captures are shared across parallel tests; identify this transaction from its
        // envelope, not the first captured event (which may belong to another submission).
        let expected_hash = alloy_primitives::keccak256(&raw);
        let tx_hash =
            rpc.send_raw_transaction_validity(raw, options).await.unwrap_or(expected_hash);

        let events: Vec<_> = capture
            .events()
            .into_iter()
            .filter(|event| {
                event.event_type == TransactionEventType::TxpoolSendRawTransactionValidity
                    && event.tx_hash == Some(tx_hash)
            })
            .collect();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data["rpc_method"], "base_sendRawTransactionValidity");
        assert_eq!(
            events[0].data["validity_predicates"],
            serde_json::to_value(all_predicate_variants()).unwrap()
        );
    }

    #[tokio::test]
    async fn proxies_validity_with_predicates_without_local_submission() {
        let sequencer = MockServer::start();
        let raw = Bytes::from_static(&[0x02]);
        let options = SendRawTransactionValidityOptions {
            validity: all_predicate_variants(),
            ..Default::default()
        };
        let expected_hash = TxHash::repeat_byte(0x42);
        let mock = sequencer.mock(|when, then| {
            when.method(POST).path("/").header("x-demo", "forwarded").json_body(json!({
                "jsonrpc": "2.0", "id": 0, "method": "base_sendRawTransactionValidity",
                "params": [raw, { "validity": options.validity }],
            }));
            then.status(200)
                .header("content-type", "application/json")
                .json_body(json!({"jsonrpc": "2.0", "id": 0, "result": expected_hash}));
        });
        let client = SequencerClient::new_http_with_headers(
            sequencer.base_url(),
            vec!["X-Demo=forwarded".to_string()],
        )
        .unwrap();
        let rpc = SendRawTransactionValidityApiImpl::new(
            pre_everest_provider(),
            test_transaction_sender(),
        )
        .with_sequencer_client(client);
        let hash = rpc.send_raw_transaction_validity(raw, options).await.unwrap();
        assert_eq!(hash, expected_hash);
        mock.assert();
    }

    #[tokio::test]
    async fn proxy_preserves_sequencer_rejection() {
        let sequencer = MockServer::start();
        let raw = Bytes::from_static(&[0x02]);
        let options = SendRawTransactionValidityOptions::default();
        let mock = sequencer.mock(|when, then| {
            when.method(POST).path("/").json_body(json!({
                "jsonrpc": "2.0", "id": 0, "method": "base_sendRawTransactionValidity",
                "params": [raw, { "validity": [] }],
            }));
            then.status(200).header("content-type", "application/json").json_body(
                json!({"jsonrpc": "2.0", "id": 0, "error": {
                    "code": -32602, "message": "upstream validity rejection"
                }}),
            );
        });
        let client = SequencerClient::new_http_with_headers(sequencer.base_url(), vec![]).unwrap();
        let rpc = SendRawTransactionValidityApiImpl::new(
            pre_everest_provider(),
            test_transaction_sender(),
        )
        .with_sequencer_client(client);
        let error = rpc.send_raw_transaction_validity(raw, options).await.unwrap_err();
        assert_eq!(error.code(), -32602);
        assert_eq!(error.message(), "upstream validity rejection");
        mock.assert();
    }

    #[test]
    fn send_raw_transaction_validity_method_is_registered() {
        let rpc =
            SendRawTransactionValidityApiImpl::new(everest_provider(), test_transaction_sender());
        let module = SendRawTransactionValidityApiServer::into_rpc(rpc);

        assert!(module.method_names().any(|name| name == "base_sendRawTransactionValidity"));
    }

    #[tokio::test]
    async fn send_raw_transaction_validity_rejects_base_tx_before_everest() {
        let signer = PrivateKeySigner::random();
        let raw = signed_base_tx(&signer);
        let rpc = SendRawTransactionValidityApiImpl::new(
            pre_everest_provider(),
            test_transaction_sender(),
        );
        let options = SendRawTransactionValidityOptions {
            validity: all_predicate_variants(),
            ..Default::default()
        };

        let error = rpc
            .send_raw_transaction_validity(raw, options)
            .await
            .expect_err("Base transaction validity transactions should be rejected before Everest");

        assert_eq!(error.code(), ErrorCode::InvalidParams.code());
        assert_eq!(error.message(), VALIDITY_TX_PRE_EVEREST_RPC_ERROR);
    }

    #[tokio::test]
    async fn send_raw_transaction_validity_accepts_eip1559_before_everest() {
        // EIP-1559 validity transactions are not gated by Everest, so they clear the fork gate
        // before Everest activates. The admission event fires only once
        // the gate is cleared; the noop pool then rejects insertion.
        let capture = TransactionEventCapture::install();
        let signer = PrivateKeySigner::random();
        let raw = signed_eip1559(&signer, 0, 1);
        let rpc = validity_rpc(pre_everest_provider());
        let options = SendRawTransactionValidityOptions {
            validity: all_predicate_variants(),
            ..Default::default()
        };

        let error = rpc
            .send_raw_transaction_validity(raw, options)
            .await
            .expect_err("the noop pool rejects insertion after the fork gate is cleared");

        assert_ne!(error.message(), VALIDITY_TX_PRE_EVEREST_RPC_ERROR);
        assert!(
            capture
                .events()
                .iter()
                .any(|event| event.event_type
                    == TransactionEventType::TxpoolSendRawTransactionValidity),
            "admission event should fire once the Everest gate is cleared for EIP-1559"
        );
    }

    #[tokio::test]
    async fn send_raw_transaction_validity_rejects_malformed_transaction() {
        let rpc =
            SendRawTransactionValidityApiImpl::new(everest_provider(), test_transaction_sender());

        let (raw, options) = validity_request(Bytes::from_static(&[0xff]));
        let error = rpc
            .send_raw_transaction_validity(raw, options)
            .await
            .expect_err("malformed transaction should be rejected");

        assert_eq!(error.code(), ErrorCode::InvalidParams.code());
        assert!(error.message().contains("failed to decode transaction"));
    }

    #[tokio::test]
    async fn send_raw_transaction_validity_enforces_configured_predicate_limit() {
        let rpc = SendRawTransactionValidityApiImpl::with_max_validity_predicates(
            everest_provider(),
            2,
            test_transaction_sender(),
        );
        let (raw, mut options) = validity_request(Bytes::from_static(&[0x02]));
        options.validity = vec![options.validity[0].clone(); 3];

        let error = rpc
            .send_raw_transaction_validity(raw, options)
            .await
            .expect_err("oversized validity should be rejected before transaction decoding");

        assert_eq!(error.code(), ErrorCode::InvalidParams.code());
        assert!(error.message().contains("too many validity predicates"));
        assert!(error.message().contains("maximum 2"));
    }

    #[tokio::test]
    async fn send_raw_transaction_validity_rejects_empty_predicates() {
        let rpc =
            SendRawTransactionValidityApiImpl::new(everest_provider(), test_transaction_sender());
        let (raw, mut options) = validity_request(Bytes::from_static(&[0x02]));
        options.validity.clear();

        let error = rpc
            .send_raw_transaction_validity(raw, options)
            .await
            .expect_err("empty validity should be rejected before transaction decoding");

        assert_eq!(error.code(), ErrorCode::InvalidParams.code());
        assert!(error.message().contains("must not be empty"));
    }

    #[tokio::test]
    async fn send_raw_transaction_validity_requires_block_number_expiry() {
        let rpc =
            SendRawTransactionValidityApiImpl::new(everest_provider(), test_transaction_sender());
        let (raw, mut options) = validity_request(Bytes::from_static(&[0x02]));
        options.validity = vec![ValidityPredicate::BlockNumber {
            op: base_execution_txpool::ValidityOperator::GreaterThanOrEqual,
            value: U256::ZERO,
        }];

        let error = rpc
            .send_raw_transaction_validity(raw, options)
            .await
            .expect_err("a validity transaction without an upper block bound should be rejected");

        assert_eq!(error.code(), ErrorCode::InvalidParams.code());
        assert!(error.message().contains("require a block-number predicate"));
    }

    #[tokio::test]
    async fn send_raw_transaction_validity_expiry_checks_with_and_without_head() {
        let signer = PrivateKeySigner::random();
        let headerless_provider = provider_without_canonical_header();

        // Without a canonical header, a distant finite bound passes expiry validation and is
        // submitted to the pool.
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let rpc = SendRawTransactionValidityApiImpl::new(headerless_provider.clone(), sender);
        let (raw, mut options) = validity_request(signed_eip1559(&signer, 0, 1));
        options.validity = vec![ValidityPredicate::BlockNumber {
            op: base_execution_txpool::ValidityOperator::LessThanOrEqual,
            value: U256::from(10_000),
        }];
        let response = rpc.send_raw_transaction_validity(raw, options);
        tokio::pin!(response);
        let queued = tokio::select! {
            result = &mut response => {
                panic!("a finite bound should pass without a header: {result:?}")
            }
            request = receiver.recv() => {
                request.expect("validity transaction should be submitted to the pool")
            }
        };
        drop(queued);

        // Without a canonical header, a batch without an upper bound is still rejected.
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let rpc = SendRawTransactionValidityApiImpl::new(headerless_provider, sender);
        let (raw, mut options) = validity_request(signed_eip1559(&signer, 1, 1));
        options.validity = vec![ValidityPredicate::BlockNumber {
            op: base_execution_txpool::ValidityOperator::GreaterThanOrEqual,
            value: U256::ZERO,
        }];
        let error = rpc
            .send_raw_transaction_validity(raw, options)
            .await
            .expect_err("a batch without an upper bound should be rejected");
        assert_eq!(error.code(), ErrorCode::InvalidParams.code());
        assert!(error.message().contains("require a block-number predicate"));
        assert!(matches!(receiver.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Empty)));

        // Once a canonical header exists, the same far-future bound exceeds the window.
        let provider = pre_everest_provider();
        provider.add_block(
            B256::repeat_byte(8),
            BaseBlock {
                header: Header { number: 100, ..Default::default() },
                body: BlockBody::default(),
            },
        );
        let rpc = SendRawTransactionValidityApiImpl::new(provider, test_transaction_sender());
        let (raw, mut options) = validity_request(signed_eip1559(&signer, 2, 1));
        options.validity = vec![ValidityPredicate::BlockNumber {
            op: base_execution_txpool::ValidityOperator::LessThanOrEqual,
            value: U256::from(10_000),
        }];
        let error = rpc
            .send_raw_transaction_validity(raw, options)
            .await
            .expect_err("a bound beyond the window should be rejected once a header exists");
        assert_eq!(error.code(), ErrorCode::InvalidParams.code());
        assert!(error.message().contains("expires too far in the future"));
    }

    #[tokio::test]
    async fn send_raw_transaction_validity_rejects_block_number_bound_outside_window() {
        // Legacy blocks are 2 seconds, so the default 60-second window permits 30 blocks.
        // With the head at 100, the build target is 101 and the maximum bound is 131.
        let provider = pre_everest_provider();
        provider.add_block(
            B256::repeat_byte(8),
            BaseBlock {
                header: Header { number: 100, ..Default::default() },
                body: BlockBody::default(),
            },
        );
        let rpc = SendRawTransactionValidityApiImpl::new(provider, test_transaction_sender());
        let (raw, mut options) = validity_request(Bytes::from_static(&[0x02]));
        options.validity = vec![ValidityPredicate::BlockNumber {
            op: base_execution_txpool::ValidityOperator::LessThanOrEqual,
            value: U256::from(132),
        }];

        let error = rpc
            .send_raw_transaction_validity(raw, options)
            .await
            .expect_err("a block bound beyond the configured window should be rejected");

        assert_eq!(error.code(), ErrorCode::InvalidParams.code());
        assert!(error.message().contains("expires too far in the future"));
        assert!(
            error.message().contains("maximum validity window of 60 seconds"),
            "message should state the window: {error}"
        );
        assert!(
            !error.message().contains("131"),
            "message must not expose the head-derived maximum: {error}"
        );
    }

    #[tokio::test]
    async fn send_raw_transaction_validity_rejects_storage_value_outside_mask() {
        let rpc =
            SendRawTransactionValidityApiImpl::new(everest_provider(), test_transaction_sender());
        let (raw, mut options) = validity_request(Bytes::from_static(&[0x02]));
        options.validity = vec![ValidityPredicate::Storage {
            address: Address::repeat_byte(0xab),
            slot: U256::from(1),
            mask: U256::from(0xff),
            op: base_execution_txpool::ValidityOperator::Equal,
            value: U256::from(0x1ff),
        }];

        let error = rpc
            .send_raw_transaction_validity(raw, options)
            .await
            .expect_err("storage value outside its mask should be rejected");

        assert_eq!(error.code(), ErrorCode::InvalidParams.code());
        assert!(error.message().contains("outside its mask"));
    }

    /// A single storage predicate encoded as JSON, used to build oversized
    /// `validity` arrays cheaply.
    fn storage_predicate_json() -> String {
        r#"{"type":"storage","params":{"address":"0xabababababababababababababababababababab","slot":"0x1","op":"=","value":"0x789"}}"#
            .to_string()
    }

    /// Builds a JSON `SendRawTransactionValidityOptions` body carrying `count`
    /// identical storage predicates.
    fn options_json_with_predicates(count: usize) -> String {
        let predicates = vec![storage_predicate_json(); count].join(",");
        format!(r#"{{"validity":[{predicates}]}}"#)
    }

    #[test]
    fn options_deserialize_accepts_exactly_the_maximum_predicates() {
        let json = options_json_with_predicates(DEFAULT_MAX_VALIDITY_PREDICATES);
        let options: SendRawTransactionValidityOptions =
            serde_json::from_str(&json).expect("a full batch at the limit must decode");
        assert_eq!(options.validity.len(), DEFAULT_MAX_VALIDITY_PREDICATES);
    }

    #[test]
    fn options_deserialize_rejects_predicate_past_the_maximum() {
        // One over the limit must be rejected during decoding, not after.
        let json = options_json_with_predicates(DEFAULT_MAX_VALIDITY_PREDICATES + 1);
        let error = serde_json::from_str::<SendRawTransactionValidityOptions>(&json)
            .expect_err("a batch past the limit must fail to decode");
        assert!(
            error.to_string().contains("too many validity predicates"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn options_deserialize_stops_before_allocating_an_oversized_batch() {
        // A grossly oversized body (the DoS shape) must be rejected without
        // materializing every predicate. The bounded visitor aborts at item
        // 65, so decoding fails regardless of how many follow.
        let json = options_json_with_predicates(100_000);
        let error = serde_json::from_str::<SendRawTransactionValidityOptions>(&json)
            .expect_err("a massively oversized batch must fail to decode");
        assert!(
            error.to_string().contains("too many validity predicates"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn options_deserialize_rejects_unknown_fields() {
        // Padding the options object with unrelated fields must be rejected so a
        // caller cannot inflate the request body with ignored data.
        let predicate = storage_predicate_json();
        let json = format!(r#"{{"validity":[{predicate}],"padding":"junk"}}"#);
        let error = serde_json::from_str::<SendRawTransactionValidityOptions>(&json)
            .expect_err("unknown fields must be rejected");
        assert!(error.to_string().contains("unknown field"), "unexpected error: {error}");
    }

    #[tokio::test]
    async fn send_raw_transaction_validity_rejects_expired_block_number_bound() {
        // The genesis block is the latest committed block, so the block being built is 1.
        // A predicate capping inclusion at block 0 can never be satisfied.
        let rpc =
            SendRawTransactionValidityApiImpl::new(everest_provider(), test_transaction_sender());
        let (raw, mut options) = validity_request(Bytes::from_static(&[0x02]));
        options.validity = vec![ValidityPredicate::BlockNumber {
            op: base_execution_txpool::ValidityOperator::LessThanOrEqual,
            value: U256::ZERO,
        }];

        let error = rpc
            .send_raw_transaction_validity(raw, options)
            .await
            .expect_err("a block bound below the block being built should be rejected");

        assert_eq!(error.code(), ErrorCode::InvalidParams.code());
        assert!(error.message().contains("already expired"), "unexpected message: {error}");
    }

    #[tokio::test]
    async fn send_raw_transaction_validity_rejects_bound_behind_a_later_head() {
        // With the head at block 100, the block being built is 101; `block_number < 101`
        // caps inclusion at block 100, which has already been sealed.
        let provider = everest_provider();
        provider.add_block(
            B256::repeat_byte(7),
            BaseBlock {
                header: Header { number: 100, ..Default::default() },
                body: BlockBody::default(),
            },
        );
        let rpc = SendRawTransactionValidityApiImpl::new(provider, test_transaction_sender());
        let (raw, mut options) = validity_request(Bytes::from_static(&[0x02]));
        options.validity = vec![ValidityPredicate::BlockNumber {
            op: base_execution_txpool::ValidityOperator::LessThan,
            value: U256::from(101),
        }];

        let error = rpc
            .send_raw_transaction_validity(raw, options)
            .await
            .expect_err("a block bound at the sealed head should be rejected");

        assert_eq!(error.code(), ErrorCode::InvalidParams.code());
        assert!(error.message().contains("already expired"), "unexpected message: {error}");
        assert!(
            !error.message().contains("101"),
            "message must not expose the local head: {error}"
        );
    }

    #[tokio::test]
    async fn send_raw_transaction_validity_accepts_bound_on_the_block_being_built() {
        // With the head at block 100, `block_number = 101` targets the block currently
        // being built and may still land in it, so validation passes
        // and submission proceeds to the pool (which the noop pool then rejects).
        let capture = TransactionEventCapture::install();
        let signer = PrivateKeySigner::random();
        let raw = signed_eip1559(&signer, 0, 1);
        let provider = everest_provider();
        provider.add_block(
            B256::repeat_byte(7),
            BaseBlock {
                header: Header { number: 100, ..Default::default() },
                body: BlockBody::default(),
            },
        );
        let rpc = validity_rpc(provider);
        let options = SendRawTransactionValidityOptions {
            validity: vec![ValidityPredicate::BlockNumber {
                op: base_execution_txpool::ValidityOperator::Equal,
                value: U256::from(101),
            }],
            ..Default::default()
        };

        let error = rpc
            .send_raw_transaction_validity(raw, options)
            .await
            .expect_err("the noop pool rejects insertion after expiry validation passes");

        assert!(
            !error.message().contains("already expired"),
            "bound on the block being built should pass expiry validation: {error}"
        );
        assert!(
            capture
                .events()
                .iter()
                .any(|event| event.event_type
                    == TransactionEventType::TxpoolSendRawTransactionValidity),
            "the admission event should fire once expiry validation passes"
        );
    }

    #[tokio::test]
    async fn test_transaction_status() -> eyre::Result<()> {
        let pool = testing_pool();
        let rpc =
            TransactionStatusApiImpl::new(None, pool.clone()).expect("should be able to init rpc");

        let result = rpc
            .transaction_status(TxHash::random())
            .await
            .expect("should be able to fetch status")
            .status;
        assert_eq!(Status::Unknown, result);

        let tx = MockTransaction::eip1559();
        let hash = *tx.hash();

        let before = rpc
            .transaction_status(hash)
            .await
            .expect("should be able to fetch transaction status")
            .status;
        pool.add_transaction(TransactionOrigin::Local, tx)
            .await
            .expect("should be able to add local transaction");
        let after = rpc
            .transaction_status(hash)
            .await
            .expect("should be able to fetch transaction status")
            .status;

        assert_eq!(Status::Unknown, before);
        assert_eq!(Status::Known, after);

        Ok(())
    }

    /// Upstream sequencer stub that holds every status call open until released.
    struct HoldingUpstream {
        in_flight: AtomicUsize,
        release: Semaphore,
        release_failing: Semaphore,
    }

    impl HoldingUpstream {
        /// Calls for this hash wait on `release_failing`, then fail.
        const FAILING_TX: TxHash = TxHash::ZERO;

        async fn start() -> eyre::Result<(Arc<Self>, String, ServerHandle)> {
            let upstream = Arc::new(Self {
                in_flight: AtomicUsize::new(0),
                release: Semaphore::new(0),
                release_failing: Semaphore::new(0),
            });
            let mut module = RpcModule::new(Arc::clone(&upstream));
            module.register_async_method(
                "base_transactionStatus",
                |params, upstream, _| async move {
                    upstream.in_flight.fetch_add(1, Ordering::SeqCst);
                    let failing = params.one::<TxHash>()? == Self::FAILING_TX;
                    let gate = if failing { &upstream.release_failing } else { &upstream.release };
                    let _ = gate.acquire().await;
                    upstream.in_flight.fetch_sub(1, Ordering::SeqCst);
                    if failing {
                        return Err(ErrorObjectOwned::owned(
                            -32000,
                            "upstream failure",
                            None::<()>,
                        ));
                    }
                    RpcResult::Ok(TransactionStatusResponse { status: Status::Unknown })
                },
            )?;
            let server = Server::builder()
                .set_config(ServerConfig::builder().max_connections(1_024).build())
                .build("127.0.0.1:0")
                .await?;
            let url = format!("http://{}", server.local_addr()?);
            Ok((upstream, url, server.start(module)))
        }

        async fn wait_for_in_flight(&self, expected: usize) -> eyre::Result<()> {
            tokio::time::timeout(Duration::from_secs(10), async {
                while self.in_flight.load(Ordering::SeqCst) != expected {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await?;
            Ok(())
        }
    }

    #[tokio::test]
    async fn remote_status_rejects_calls_over_the_upstream_cap() -> eyre::Result<()> {
        let (upstream, url, handle) = HoldingUpstream::start().await?;
        let rpc = TransactionStatusApiImpl::new(Some(url), testing_pool())
            .expect("should be able to init rpc");
        let mut held = JoinSet::new();
        for _ in 0..MAX_CONCURRENT_STATUS_REQUESTS {
            let rpc = rpc.clone();
            held.spawn(async move { rpc.transaction_status(TxHash::random()).await });
        }
        upstream.wait_for_in_flight(MAX_CONCURRENT_STATUS_REQUESTS).await?;

        let rejected =
            tokio::time::timeout(Duration::from_secs(1), rpc.transaction_status(TxHash::random()))
                .await?
                .expect_err("a call over the cap should be rejected");
        assert_eq!(rejected.code(), ErrorCode::ServerIsBusy.code());
        assert_eq!(upstream.in_flight.load(Ordering::SeqCst), MAX_CONCURRENT_STATUS_REQUESTS);

        upstream.release.close();
        while let Some(result) = held.join_next().await {
            assert_eq!(result?.expect("held call should succeed").status, Status::Unknown);
        }
        let after = rpc.transaction_status(TxHash::random()).await?;
        assert_eq!(after.status, Status::Unknown, "permits should be returned after calls finish");

        handle.stop()?;
        Ok(())
    }

    #[tokio::test]
    async fn remote_status_failure_at_capacity_frees_its_slot() -> eyre::Result<()> {
        let (upstream, url, handle) = HoldingUpstream::start().await?;
        let rpc = TransactionStatusApiImpl::new(Some(url), testing_pool())
            .expect("should be able to init rpc");
        let mut held = JoinSet::new();
        for _ in 1..MAX_CONCURRENT_STATUS_REQUESTS {
            let rpc = rpc.clone();
            held.spawn(async move { rpc.transaction_status(TxHash::random()).await });
        }
        let failing = tokio::spawn({
            let rpc = rpc.clone();
            async move { rpc.transaction_status(HoldingUpstream::FAILING_TX).await }
        });
        upstream.wait_for_in_flight(MAX_CONCURRENT_STATUS_REQUESTS).await?;

        upstream.release_failing.close();
        let error = failing.await?.expect_err("upstream failure should surface as an error");
        assert_eq!(error.code(), ErrorCode::InternalError.code());

        // The failed call's slot is free again: one replacement reaches upstream alongside the
        // still-held calls, and the cap is full again after it.
        let rpc_clone = rpc.clone();
        held.spawn(async move { rpc_clone.transaction_status(TxHash::random()).await });
        upstream.wait_for_in_flight(MAX_CONCURRENT_STATUS_REQUESTS).await?;
        let rejected = rpc
            .transaction_status(TxHash::random())
            .await
            .expect_err("the cap should be full again");
        assert_eq!(rejected.code(), ErrorCode::ServerIsBusy.code());

        upstream.release.close();
        while let Some(result) = held.join_next().await {
            assert_eq!(result?.expect("held call should succeed").status, Status::Unknown);
        }
        handle.stop()?;
        Ok(())
    }

    #[tokio::test]
    async fn remote_status_cancelled_call_frees_its_slot() -> eyre::Result<()> {
        let (upstream, url, handle) = HoldingUpstream::start().await?;
        let rpc = TransactionStatusApiImpl::new(Some(url), testing_pool())
            .expect("should be able to init rpc");
        let mut held = JoinSet::new();
        for _ in 1..MAX_CONCURRENT_STATUS_REQUESTS {
            let rpc = rpc.clone();
            held.spawn(async move { rpc.transaction_status(TxHash::random()).await });
        }
        let cancelled = tokio::spawn({
            let rpc = rpc.clone();
            async move { rpc.transaction_status(TxHash::random()).await }
        });
        upstream.wait_for_in_flight(MAX_CONCURRENT_STATUS_REQUESTS).await?;
        let rejected = rpc
            .transaction_status(TxHash::random())
            .await
            .expect_err("a call over the cap should be rejected");
        assert_eq!(rejected.code(), ErrorCode::ServerIsBusy.code());

        cancelled.abort();
        assert!(cancelled.await.expect_err("call should be cancelled").is_cancelled());

        // The cancelled call's slot is free again: a new call is admitted and held upstream
        // instead of being rejected as busy.
        let admitted = tokio::time::timeout(
            Duration::from_millis(500),
            rpc.transaction_status(TxHash::random()),
        )
        .await;
        assert!(admitted.is_err(), "the new call should be held upstream, got {admitted:?}");

        upstream.release.close();
        while let Some(result) = held.join_next().await {
            assert_eq!(result?.expect("held call should succeed").status, Status::Unknown);
        }
        handle.stop()?;
        Ok(())
    }

    #[tokio::test]
    async fn test_remote_status_failures() -> eyre::Result<()> {
        let tx = TxHash::random();

        let sequencer = MockServer::start();
        let mock = sequencer.mock(|when, then| {
            when.method(POST)
                .path("/")
                .json_body(json!({"jsonrpc": "2.0", "id": 0, "method": "base_transactionStatus", "params": [tx]}));
            then.status(500);
        });

        let rpc = TransactionStatusApiImpl::new(Some(sequencer.base_url()), testing_pool())
            .expect("should be able to init rpc");

        let status = rpc.transaction_status(tx).await;
        assert!(status.is_err());

        mock.assert();

        Ok(())
    }

    #[tokio::test]
    async fn test_remote_success() -> eyre::Result<()> {
        let known_tx = TxHash::random();
        let unknown_tx = TxHash::random();

        let sequencer = MockServer::start();
        let rpc = TransactionStatusApiImpl::new(Some(sequencer.base_url()), testing_pool())
            .expect("should be able to init rpc");

        let response = |id: u8, status: Status| {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "status": status
                }
            })
        };

        let known_mock = sequencer.mock(|when, then| {
            when.method(POST)
                .path("/")
                .json_body(json!({"jsonrpc": "2.0", "id": 0, "method": "base_transactionStatus", "params": [known_tx]}));
            then.status(200)
                .header("content-type", "application/json")
                .body(serde_json::to_string(&response(0, Status::Known)).unwrap());
        });

        let status = rpc
            .transaction_status(known_tx)
            .await
            .expect("should be able to fetch transaction status");
        assert_eq!(Status::Known, status.status);
        known_mock.assert();

        let unknown_mock = sequencer.mock(|when, then| {
            when.method(POST)
                .path("/")
                .json_body(json!({"jsonrpc": "2.0", "id": 1, "method": "base_transactionStatus", "params": [unknown_tx]}));
            then.status(200)
                .header("content-type", "application/json")
                .body(serde_json::to_string(&response(1, Status::Unknown)).unwrap());
        });

        let status = rpc
            .transaction_status(unknown_tx)
            .await
            .expect("should be able to fetch transaction status");
        assert_eq!(Status::Unknown, status.status);
        unknown_mock.assert();

        Ok(())
    }

    #[tokio::test]
    async fn test_drop_sender_no_transactions() {
        let pool = testing_pool();
        let rpc = AdminTxPoolApiImpl::new(pool);

        let sender = Address::random();
        let removed = rpc.drop_sender_transactions(sender).await.expect("should succeed");
        assert!(removed.is_empty());
    }

    #[tokio::test]
    async fn test_drop_sender_with_transactions() {
        let pool = testing_pool();

        let sender1 = Address::random();
        let sender2 = Address::random();

        // Add transactions from two different senders (different nonces to avoid replacement)
        let tx1 = MockTransaction::eip1559().with_sender(sender1).with_nonce(0);
        let tx2 = MockTransaction::eip1559().with_sender(sender1).with_nonce(1);
        let tx3 = MockTransaction::eip1559().with_sender(sender2).with_nonce(0);

        let hash1 = *tx1.hash();
        let hash2 = *tx2.hash();
        let hash3 = *tx3.hash();

        pool.add_transaction(TransactionOrigin::Local, tx1).await.expect("should add tx1");
        pool.add_transaction(TransactionOrigin::Local, tx2).await.expect("should add tx2");
        pool.add_transaction(TransactionOrigin::Local, tx3).await.expect("should add tx3");

        let rpc = AdminTxPoolApiImpl::new(pool.clone());

        // Remove sender1's transactions
        let removed = rpc.drop_sender_transactions(sender1).await.expect("should succeed");
        assert_eq!(2, removed.len());
        assert!(removed.contains(&hash1));
        assert!(removed.contains(&hash2));

        // sender2's transaction should still be in pool
        let remaining = pool.all_transaction_hashes();
        assert_eq!(1, remaining.len());
        assert!(remaining.contains(&hash3));
    }

    #[tokio::test]
    async fn test_drop_transaction_not_found() {
        let pool = testing_pool();
        let rpc = AdminTxPoolApiImpl::new(pool);

        let result = rpc.drop_transaction(TxHash::random()).await.expect("should succeed");
        assert!(!result);
    }

    #[tokio::test]
    async fn test_drop_transaction_found() {
        let pool = testing_pool();

        let tx = MockTransaction::eip1559();
        let hash = *tx.hash();

        pool.add_transaction(TransactionOrigin::Local, tx).await.expect("should add tx");

        let rpc = AdminTxPoolApiImpl::new(pool.clone());

        let result = rpc.drop_transaction(hash).await.expect("should succeed");
        assert!(result);

        // Verify tx is gone
        assert!(pool.get(&hash).is_none());
    }

    #[tokio::test]
    async fn test_drop_transaction_idempotent() {
        let pool = testing_pool();

        let tx = MockTransaction::eip1559();
        let hash = *tx.hash();

        pool.add_transaction(TransactionOrigin::Local, tx).await.expect("should add tx");

        let rpc = AdminTxPoolApiImpl::new(pool);

        let first = rpc.drop_transaction(hash).await.expect("should succeed");
        assert!(first);

        // Second removal should return false
        let second = rpc.drop_transaction(hash).await.expect("should succeed");
        assert!(!second);
    }

    #[rstest::rstest]
    #[case::priority_fee_too_low(
        ValidityPoolFullReason::PriorityFeeTooLow { min_priority_fee_per_gas: 1_000_000_001 },
        "txpool is full: minimum priority fee per gas to admit is 1000000001 wei",
        json!({
            "reason": "priorityFeeTooLow",
            "minPriorityFeePerGas": "0x3b9aca01",
        }),
    )]
    #[case::fee_cap_too_low(
        ValidityPoolFullReason::FeeCapTooLow {
            min_max_fee_per_gas: 2_501,
            base_fee_per_gas: 1_500,
            required_priority_fee_per_gas: 1_001,
        },
        "txpool is full: max fee per gas must be at least 2501 wei to pay 1001 wei priority fee at base fee 1500 wei",
        json!({
            "reason": "feeCapTooLow",
            "minMaxFeePerGas": "0x9c5",
            "baseFeePerGas": "0x5dc",
            "requiredPriorityFeePerGas": "0x3e9",
        }),
    )]
    #[case::coinbase_tip_too_low(
        ValidityPoolFullReason::CoinbaseTipTooLow {
            min_coinbase_tip: U256::from(5_000_001u64),
            gas_limit: 50_000,
            min_max_fee_per_gas: 1_500,
            required_priority_fee_per_gas: 101,
        },
        "txpool is full: coinbase tip must be at least 5000001 wei for gas limit 50000, with max fee per gas of at least 1500 wei (or remove coinbase tip and set priority fee per gas to at least 101 wei)",
        json!({
            "reason": "coinbaseTipTooLow",
            "minCoinbaseTip": "0x4c4b41",
            "minMaxFeePerGas": "0x5dc",
            "gasLimit": "0xc350",
            "requiredPriorityFeePerGas": "0x65",
        }),
    )]
    #[case::sender_slot_limit_reached(
        ValidityPoolFullReason::SenderSlotLimitReached {
            sender: Address::repeat_byte(0x22),
            max_account_slots: 16,
        },
        "txpool is full: sender 0x2222222222222222222222222222222222222222 reached the per-account slot limit of 16",
        json!({
            "reason": "senderSlotLimitReached",
            "maxAccountSlots": "0x10",
        }),
    )]
    #[case::nonce_gap(
        ValidityPoolFullReason::NonceGap { expected_nonce: 3, tx_nonce: 5 },
        "txpool is full: transaction has a nonce gap (expected nonce 3, got 5)",
        json!({
            "reason": "nonceGap",
            "expectedNonce": "0x3",
            "txNonce": "0x5",
        }),
    )]
    #[case::ancestor_below_base_fee(
        ValidityPoolFullReason::AncestorFeeCapBelowBaseFee {
            ancestor_max_fee_per_gas: 900,
            base_fee_per_gas: 1_000,
        },
        "txpool is full: earlier transaction in sender lane has max fee per gas (900 wei) below pending base fee (1000 wei)",
        json!({
            "reason": "ancestorFeeCapBelowBaseFee",
            "ancestorMaxFeePerGas": "0x384",
            "baseFeePerGas": "0x3e8",
        }),
    )]
    #[case::ancestor_underpriced(
        ValidityPoolFullReason::AncestorUnderpriced {
            ancestor_priority_fee_per_gas: 500_000_000,
            required_priority_fee_per_gas: 1_000_000_001,
        },
        "txpool is full: earlier transaction in sender lane caps effective priority fee at 500000000 wei (minimum to admit is 1000000001 wei)",
        json!({
            "reason": "ancestorUnderpriced",
            "ancestorPriorityFeePerGas": "0x1dcd6500",
            "requiredPriorityFeePerGas": "0x3b9aca01",
        }),
    )]
    #[case::insufficient_capacity(
        ValidityPoolFullReason::InsufficientCapacity,
        "txpool is full: transaction exceeds available evictable pool capacity",
        json!({
            "reason": "insufficientCapacity",
        }),
    )]
    fn pool_full_rejection_formats_message_and_structured_data(
        #[case] reason: ValidityPoolFullReason,
        #[case] expected_message: &str,
        #[case] expected_data: serde_json::Value,
    ) {
        let error = ValidityPoolFullData::rpc_error(reason.into_pool_error(TxHash::ZERO));

        assert_eq!(error.code(), -32003);
        assert_eq!(error.message(), expected_message);
        let raw_data = error.data().expect("structured -32003 data should be attached").get();
        assert_eq!(serde_json::from_str::<serde_json::Value>(raw_data).unwrap(), expected_data);
        assert_eq!(
            serde_json::from_str::<ValidityPoolFullData>(raw_data).unwrap(),
            ValidityPoolFullData::from(reason)
        );
    }

    #[test]
    fn undiagnosed_pool_rejections_keep_the_standard_rpc_error() {
        let overflow = ValidityPoolFullData::rpc_error(PoolError::new(
            TxHash::ZERO,
            PoolErrorKind::DiscardedOnInsert,
        ));
        assert_eq!(overflow.code(), -32003);
        assert_eq!(overflow.message(), "txpool is full");
        assert!(overflow.data().is_none());

        let known = ValidityPoolFullData::rpc_error(PoolError::new(
            TxHash::ZERO,
            PoolErrorKind::AlreadyImported,
        ));
        assert_eq!(known.code(), EthRpcErrorCode::InvalidInput.code());
        assert_eq!(known.message(), "already known");
        assert!(known.data().is_none());
    }

    #[tokio::test]
    async fn proxy_preserves_sequencer_pool_full_error_and_data() {
        let sequencer = MockServer::start();
        let signer = PrivateKeySigner::random();
        let (raw, options) = validity_request(signed_eip1559(&signer, 0, 1));
        let expected_data = json!({
            "reason": "priorityFeeTooLow",
            "minPriorityFeePerGas": "0x3b9aca01",
        });
        let mock = sequencer.mock(|when, then| {
            when.method(POST).path("/");
            then.status(200).header("content-type", "application/json").json_body(json!({
                "jsonrpc": "2.0",
                "id": 0,
                "error": {
                    "code": -32003,
                    "message": "txpool is full: minimum priority fee per gas to admit is 1000000001 wei",
                    "data": expected_data,
                }
            }));
        });
        let client = SequencerClient::new_http_with_headers(sequencer.base_url(), vec![]).unwrap();
        let rpc = SendRawTransactionValidityApiImpl::new(
            pre_everest_provider(),
            test_transaction_sender(),
        )
        .with_sequencer_client(client);

        let error = rpc.send_raw_transaction_validity(raw, options).await.unwrap_err();
        assert_eq!(error.code(), -32003);
        assert_eq!(
            error.message(),
            "txpool is full: minimum priority fee per gas to admit is 1000000001 wei"
        );
        let data: serde_json::Value =
            serde_json::from_str(error.data().expect("proxied data").get()).unwrap();
        assert_eq!(data, expected_data);
        mock.assert();
    }

    type IngressClient = MockEthProvider<BasePrimitives, Arc<BaseChainSpec>>;
    type IngressPool = BaseTransactionPool<IngressClient, InMemoryBlobStore, BaseEvmConfig>;

    /// A real Base pool whose validity store holds one transaction, over mock Everest state.
    fn single_slot_validity_pool() -> (IngressPool, IngressClient) {
        let client = everest_provider();
        let blob_store = InMemoryBlobStore::default();
        let evm_config = BaseEvmConfig::base(Arc::unwrap_or_clone(client.chain_spec()));
        let validator = EthTransactionValidatorBuilder::new(client.clone(), evm_config)
            .no_shanghai()
            .no_cancun()
            .build_with_tasks(Runtime::test(), blob_store.clone())
            .map(|inner| {
                let validator =
                    BaseTransactionValidator::with_block_info(inner, BaseL1BlockInfo::default());
                let header = Header { timestamp: 1_700_000_000, ..Default::default() };
                validator.update_l1_block_info::<_, TxEip1559>(&header, &[]);
                validator
            });
        let ordering = BaseOrdering::default();
        let pool = Pool::new(validator, ordering.clone(), blob_store, PoolConfig::default());
        let pool = BaseTransactionPool::new(pool, ordering)
            .with_validity_pool_limits(ValidityPoolLimits::inherit().with_max_txs(1));
        (pool, client)
    }

    /// Sends `base_sendRawTransactionValidity` for `raw` through `module` and returns the
    /// JSON-RPC response.
    async fn submit_validity(
        module: &jsonrpsee::RpcModule<SendRawTransactionValidityApiImpl<IngressClient>>,
        raw: Bytes,
    ) -> serde_json::Value {
        let (raw, options) = validity_request(raw);
        let request = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "base_sendRawTransactionValidity",
            "params": [raw, options],
        }))
        .unwrap();
        let (response, _) = module.raw_json_request(&request, 1).await.unwrap();
        serde_json::from_str(response.get()).unwrap()
    }

    /// Submits through `base_sendRawTransactionValidity`, backed by the shared insertion sender,
    /// a validity transaction a full single-slot pool rejects, and returns its JSON-RPC error.
    /// The rejection leaves the incumbent pooled, and the fee in the explanation, when there is
    /// one, admits the same submitter.
    async fn reject_at_full_validity_pool(pool_full_diagnosis: bool) -> serde_json::Value {
        let (pool, client) = single_slot_validity_pool();
        let (processor, transaction_sender) = BatchTxProcessor::new(pool.clone(), 8);
        tokio::spawn(processor);
        let module = SendRawTransactionValidityApiServer::into_rpc(
            SendRawTransactionValidityApiImpl::new(client.clone(), transaction_sender)
                .with_pool_full_diagnosis(pool_full_diagnosis),
        );
        let (incumbent, challenger) = (PrivateKeySigner::random(), PrivateKeySigner::random());
        for signer in [&incumbent, &challenger] {
            client.add_account(
                signer.address(),
                ExtendedAccount::new(0, U256::from(1_000_000_000_000_000_000u64)),
            );
        }

        let admitted = submit_validity(&module, signed_eip1559(&incumbent, 0, 1_000)).await;
        let incumbent_hash: TxHash = serde_json::from_value(admitted["result"].clone()).unwrap();
        assert!(pool.contains(&incumbent_hash));

        let rejected = submit_validity(&module, signed_eip1559(&challenger, 0, 5)).await;
        assert!(pool.contains(&incumbent_hash));

        let outbid = submit_validity(&module, signed_eip1559(&challenger, 0, 1_001)).await;
        let challenger_hash: TxHash = serde_json::from_value(outbid["result"].clone()).unwrap();
        assert!(pool.contains(&challenger_hash));
        assert!(!pool.contains(&incumbent_hash));
        rejected["error"].clone()
    }

    #[tokio::test]
    async fn full_validity_pool_reports_the_admitting_fee_through_the_shared_insertion_sender() {
        assert_eq!(
            reject_at_full_validity_pool(true).await,
            json!({
                "code": -32003,
                "message": "txpool is full: minimum priority fee per gas to admit is 1001 wei",
                "data": { "reason": "priorityFeeTooLow", "minPriorityFeePerGas": "0x3e9" },
            })
        );
    }

    #[tokio::test]
    async fn full_validity_pool_without_diagnosis_returns_the_bare_error() {
        assert_eq!(
            reject_at_full_validity_pool(false).await,
            json!({ "code": -32003, "message": "txpool is full" })
        );
    }

    #[tokio::test]
    async fn balance_gate_enforces_eth_usdc_and_single_eoa_delegation() {
        let min_eth = U256::from(3_000_000_000_000_000_000u128);
        let min_usdc = U256::from(5_000_000_000u64);
        let provider = everest_provider();
        let eth_sender = PrivateKeySigner::random();
        let usdc_funder = PrivateKeySigner::random();
        let unfunded_worker = PrivateKeySigner::random();

        provider.add_account(eth_sender.address(), ExtendedAccount::new(0, min_eth));
        let funder_usdc_slot =
            ValidityBalanceConfig::usdc_balance_storage_key(usdc_funder.address());
        provider.add_account(
            BASE_MAINNET_USDC_ADDRESS,
            ExtendedAccount::new(0, U256::ZERO).extend_storage([(funder_usdc_slot, min_usdc)]),
        );

        let config = ValidityBalanceConfig {
            mode: ValidityBalanceMode::Enforce,
            min_eth_wei: Some(min_eth),
            min_usdc_units: Some(min_usdc),
        };

        // 1. Unfunded worker without delegation is rejected with insufficient_balance.
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let rpc = SendRawTransactionValidityApiImpl::new(provider.clone(), sender)
            .with_validity_balance_config(config);
        let (raw, options) = validity_request(signed_eip1559(&unfunded_worker, 0, 1));
        let error = rpc.send_raw_transaction_validity(raw, options).await.unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidParams.code());
        assert_eq!(
            serde_json::from_str::<String>(error.data().unwrap().get()).unwrap(),
            "insufficient_balance"
        );
        assert!(matches!(receiver.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Empty)));

        // 2. Funded ETH sender passes without delegation and reaches the pool channel.
        let (raw, options) = validity_request(signed_eip1559(&eth_sender, 0, 1));
        let response = rpc.send_raw_transaction_validity(raw, options);
        tokio::pin!(response);
        let queued = tokio::select! {
            result = &mut response => panic!("funded ETH sender failed before pool submit: {result:?}"),
            request = receiver.recv() => request.expect("funded ETH sender should reach pool"),
        };
        drop(queued);

        // 3. Unfunded worker passes with offline EIP-712 delegation from the USDC-funded single EOA.
        let digest =
            ValidityBalanceDelegation::signing_hash(8453, unfunded_worker.address(), 3_600);
        let delegation = ValidityBalanceDelegation {
            funder: usdc_funder.address(),
            valid_until: 3_600,
            signature: usdc_funder.sign_hash_sync(&digest).unwrap(),
        };
        let (raw, mut options) = validity_request(signed_eip1559(&unfunded_worker, 0, 1));
        options.balance_delegation = Some(delegation);
        let response = rpc.send_raw_transaction_validity(raw, options);
        tokio::pin!(response);
        let queued = tokio::select! {
            result = &mut response => panic!("delegated worker failed before pool submit: {result:?}"),
            request = receiver.recv() => request.expect("delegated worker should reach pool"),
        };
        drop(queued);

        // 4. Shadow mode admits unfunded worker without rejecting.
        let (shadow_sender, mut shadow_receiver) = tokio::sync::mpsc::unbounded_channel();
        let shadow_rpc = SendRawTransactionValidityApiImpl::new(provider, shadow_sender)
            .with_validity_balance_config(ValidityBalanceConfig {
                mode: ValidityBalanceMode::Shadow,
                ..config
            });
        let (raw, options) = validity_request(signed_eip1559(&unfunded_worker, 1, 1));
        let response = shadow_rpc.send_raw_transaction_validity(raw, options);
        tokio::pin!(response);
        let queued = tokio::select! {
            result = &mut response => panic!("shadow mode rejected unfunded sender: {result:?}"),
            request = shadow_receiver.recv() => request.expect("shadow mode should admit to pool"),
        };
        drop(queued);
    }

    #[tokio::test]
    async fn proxy_preserves_balance_delegation_unchanged() {
        let sequencer = MockServer::start();
        let funder = PrivateKeySigner::random();
        let worker = PrivateKeySigner::random();
        let raw = signed_eip1559(&worker, 0, 1);
        let digest = ValidityBalanceDelegation::signing_hash(8453, worker.address(), 3_600);
        let signature = funder.sign_hash_sync(&digest).unwrap();
        let (_, mut options) = validity_request(raw.clone());
        options.balance_delegation = Some(ValidityBalanceDelegation {
            funder: funder.address(),
            valid_until: 3_600,
            signature,
        });
        let expected_hash = TxHash::repeat_byte(0x55);
        let mock = sequencer.mock(|when, then| {
            when.method(POST).path("/").json_body(json!({
                "jsonrpc": "2.0",
                "id": 0,
                "method": "base_sendRawTransactionValidity",
                "params": [
                    raw,
                    {
                        "validity": options.validity,
                        "balance_delegation": {
                            "funder": funder.address(),
                            "valid_until": 3_600,
                            "signature": signature,
                        },
                    }
                ],
            }));
            then.status(200)
                .header("content-type", "application/json")
                .json_body(json!({"jsonrpc": "2.0", "id": 0, "result": expected_hash}));
        });
        let client = SequencerClient::new_http_with_headers(sequencer.base_url(), vec![]).unwrap();
        let rpc = SendRawTransactionValidityApiImpl::new(
            pre_everest_provider(),
            test_transaction_sender(),
        )
        .with_sequencer_client(client);
        assert_eq!(rpc.send_raw_transaction_validity(raw, options).await.unwrap(), expected_hash);
        mock.assert();
    }
}
