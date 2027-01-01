//! Core transaction manager implementation.
//!
//! [`SimpleTxManager`] takes a [`TxCandidate`] through the full construction
//! pipeline: gas price estimation via [`suggest_gas_price_caps`], optional fee
//! override enforcement, fee limit checks via [`FeeCalculator::check_limits`]
//! (or [`FeeCalculator::check_hard_limit`] with [`NonceMode::ReplacePending`]),
//! gas estimation or validation against the provider, nonce assignment via
//! [`NonceManager`], and signing via alloy's [`NetworkWallet`] trait.
//!
//! The outer [`prepare`] method wraps [`craft_tx`] in a `backon` retry loop
//! (up to 30 attempts, 2-second fixed delay) that retries only on transient
//! errors and exits immediately on shutdown. Both methods accept optional fee
//! overrides and return a [`PreparedTx`] containing the raw transaction bytes
//! and the actual fees that were applied, eliminating the need for callers to
//! re-query gas prices after transaction construction.
//!
//! Blob transactions are priced by [`BlobFeePolicy`] instead of the provider's
//! suggested priority fee, and skip the fee limit check: the policy's upper bound
//! limits their priority fee instead.
//!
//! The [`send_tx`] method drives a signed transaction from publication through
//! mempool to onchain confirmation via a `tokio::select!` event loop that
//! coordinates fee bumping, receipt polling, and critical error detection.
//! The `select!` block only determines which event fired; fee bump logic
//! runs to completion outside the `select!` block so a concurrent tick or
//! receipt check does not cancel an in-progress replacement.
//!
//! All transaction fields are set manually on [`TransactionRequest`] — no
//! alloy fillers or `PendingTransactionBuilder` are used.
//!
//! [`TxCandidate`]: crate::TxCandidate
//! [`BlobFeePolicy`]: crate::BlobFeePolicy
//! [`suggest_gas_price_caps`]: SimpleTxManager::suggest_gas_price_caps
//! [`FeeCalculator::check_limits`]: crate::FeeCalculator::check_limits
//! [`FeeCalculator::check_hard_limit`]: crate::FeeCalculator::check_hard_limit
//! [`NonceManager`]: crate::NonceManager
//! [`NetworkWallet`]: alloy_network::NetworkWallet
//! [`prepare`]: SimpleTxManager::prepare
//! [`craft_tx`]: SimpleTxManager::craft_tx
//! [`send_tx`]: SimpleTxManager::send_tx
//! [`TransactionRequest`]: alloy_rpc_types_eth::TransactionRequest

use std::{
    fmt::Debug,
    sync::{Arc, Mutex},
    time::Duration,
};

use alloy_consensus::TxEnvelope;
use alloy_eips::{
    BlockId, BlockNumberOrTag, Decodable2718, Encodable2718, eip7594::BlobTransactionSidecarEip7594,
};
use alloy_network::{
    Ethereum, EthereumWallet, Network, NetworkTransactionBuilder, NetworkWallet,
    TransactionBuilder, TransactionBuilderError,
};
use alloy_primitives::{Address, B256, Bytes, keccak256};
use alloy_provider::Provider;
use alloy_rpc_types_eth::{Block, TransactionReceipt, TransactionRequest};
use alloy_transport::TransportError;
use backon::{ConstantBuilder, Retryable};
use base_runtime::{Runtime, RuntimeTimeout, TokioRuntime};
use futures::StreamExt;
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::{
    BlobFeePolicy, BumpedFees, FeeCalculator, FeeOverride, GasPriceCaps, NonceLease, NonceManager,
    PendingTxReplacement, RpcErrorClassifier, SendHandle, SendOutcome, SendResponse, SendState,
    SignerConfig, TxCandidate, TxManager, TxManagerConfig, TxManagerError, TxManagerResult,
    TxMetrics,
};

/// Number of wei in one gwei (10^9), as `f64` for fractional-precision
/// metric conversions that must not truncate sub-gwei values.
///
/// `u128 as f64` is lossless for values up to 2^53 (~9 × 10^15 wei, or
/// ~9 million gwei). Realistic per-gas fee values (tip cap, base fee) are
/// well under this threshold, so the conversion preserves full precision.
const WEI_PER_GWEI: f64 = 1_000_000_000.0;

/// A signed transaction together with the fee values that were applied
/// during construction.
///
/// Returned by [`SimpleTxManager::prepare`] and
/// [`SimpleTxManager::craft_tx`] so that callers can track the actual
/// on-wire fees without a redundant gas price query.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct PreparedTx {
    /// Canonical EIP-2718 transaction hash (excluding any EIP-4844 blob sidecar).
    pub tx_hash: B256,
    /// RLP-encoded signed transaction bytes.
    pub raw_tx: Bytes,
    /// Maximum priority fee per gas (tip) used in the signed transaction.
    pub gas_tip_cap: u128,
    /// Maximum total fee per gas used in the signed transaction.
    pub gas_fee_cap: u128,
    /// Blob fee cap used in the signed transaction. `None` for non-blob txs.
    pub blob_fee_cap: Option<u128>,
    /// Gas limit used in the signed transaction.
    pub gas_limit: u64,
    /// Nonce assigned to the signed transaction.
    pub nonce: u64,
    /// Cached blob sidecar from transaction construction. `None` for non-blob txs.
    ///
    /// Wrapped in `Arc` so cloning across fee-bump iterations is a pointer
    /// copy rather than a deep clone (~800 KB per blob). One deep clone per
    /// `craft_tx` call is unavoidable because alloy's
    /// `TransactionRequest::sidecar` requires an owned value.
    pub sidecar: Option<Arc<BlobTransactionSidecarEip7594>>,
}

impl PreparedTx {
    /// Decodes the signed transaction bytes into a [`TxEnvelope`].
    pub fn to_envelope(&self) -> Result<TxEnvelope, alloy_eips::eip2718::Eip2718Error> {
        TxEnvelope::decode_2718(&mut self.raw_tx.as_ref())
    }
}

/// A receipt confirmed to the required depth, with the timestamp of the canonical
/// block that includes it.
///
/// The receipt poller already reads that block to check the receipt is canonical, so
/// the send loop gets the inclusion time without another RPC call.
#[derive(Debug)]
pub struct ConfirmedTx {
    /// The confirmed receipt.
    pub receipt: TransactionReceipt,
    /// Unix timestamp, in seconds, of the block that includes the transaction.
    pub block_timestamp: u64,
}

/// Mutable fee-bump state tracked across iterations in the send loop.
///
/// Groups the values that [`SimpleTxManager::try_fee_bump`] updates on each
/// successful fee bump so they can be passed as a single argument.
#[derive(Debug)]
struct BumpState {
    /// Most recently published transaction, whose fees the next bump starts from.
    prepared: PreparedTx,
    /// Hash and `max_priority_fee_per_gas` of every published version, any of
    /// which may land.
    published: Vec<(B256, u128)>,
}

impl BumpState {
    /// Constructs a [`BumpState`] from the first published version.
    fn new(prepared: PreparedTx) -> Self {
        Self { published: vec![(prepared.tx_hash, prepared.gas_tip_cap)], prepared }
    }

    /// Records a published replacement.
    fn replace(&mut self, prepared: PreparedTx) {
        self.published.push((prepared.tx_hash, prepared.gas_tip_cap));
        self.prepared = prepared;
    }
}

/// Guards an in-flight `eth_sendRawTransaction` RPC.
///
/// Takes the unpublished [`NonceLease`] before awaiting the broadcast. If the
/// future is dropped mid-flight, [`Drop`] commits the lease and records a
/// publish on [`SendState`] so the nonce is never reused and `SendTimeout` sees
/// a post-publish state.
#[derive(Debug)]
struct PublishGuard<'a> {
    send_state: &'a SendState,
    lease: Option<NonceLease>,
    armed: bool,
}

impl<'a> PublishGuard<'a> {
    const fn new(send_state: &'a SendState, lease: Option<NonceLease>) -> Self {
        Self { send_state, lease, armed: true }
    }

    /// Disarms the guard and restores the held lease to `slot` after a
    /// definitive rejection that proves the node did not accept or already hold
    /// a transaction for this nonce.
    fn restore(mut self, slot: &mut Option<NonceLease>) {
        self.armed = false;
        *slot = self.lease.take();
    }

    /// Disarms the guard and commits the held lease without recording a publish.
    fn commit_lease(mut self) {
        self.armed = false;
        if let Some(lease) = self.lease.take() {
            lease.commit();
        }
    }

    /// Commits the held lease and records a publish on [`SendState`].
    fn commit_published(self) {
        // `Drop` performs both actions while armed.
        drop(self);
    }
}

impl Drop for PublishGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            if let Some(lease) = self.lease.take() {
                lease.commit();
            }
            self.send_state.record_publish();
        }
    }
}

/// How the sends of a [`SimpleTxManager`] pick the nonce of a new transaction, and
/// whether they replace a transaction left pending at it.
///
/// Set with [`SimpleTxManager::with_nonce_mode`]. It is configuration of a manager
/// handle: clones copy it, and setting it affects only the returned manager.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NonceMode {
    /// Fetches the nonce with the `latest` block tag, counting confirmed
    /// transactions only. A send then reuses the nonce of a transaction left
    /// pending by a send that timed out, and a node refusal of its fees is
    /// returned to the caller.
    #[default]
    Latest,
    /// Fetches the nonce with the `pending` block tag, counting confirmed and
    /// mempool transactions, so a send queues behind a pending transaction
    /// instead of reusing its nonce. See [`NonceManager::with_pending_tag`].
    Pending,
    /// Fetches the nonce like [`Latest`](Self::Latest), and a send prices its first
    /// version to replace a transaction the manager left pending at that nonce. See
    /// [`SimpleTxManager::with_nonce_mode`].
    ReplacePending,
}

/// Default transaction manager implementation.
///
/// Constructs, signs, and submits EIP-1559 transactions. All RPC fields
/// (nonce, gas, fees) are set manually on [`TransactionRequest`] without
/// alloy fillers or `PendingTransactionBuilder`.
#[derive(Debug, Clone)]
pub struct SimpleTxManager<P, R = TokioRuntime> {
    /// RPC provider for chain queries and transaction submission.
    provider: P,
    /// Runtime used for timers and spawned background tasks.
    runtime: R,
    /// Wallet used for signing transactions.
    wallet: EthereumWallet,
    /// Validated runtime configuration.
    config: TxManagerConfig,
    /// Nonce manager for sequential nonce allocation.
    nonce_manager: NonceManager<P, R>,
    /// Chain ID for transaction construction.
    chain_id: u64,
    /// Shutdown signal shared by clones of the manager and its spawned
    /// background tasks: [`close`](Self::close) cancels it, which both sets
    /// the flag read by [`is_closed`](Self::is_closed) and wakes in-flight
    /// sends, including those spawned via [`send_async`](Self::send_async)
    /// and [`wait_for_tx`](Self::wait_for_tx).
    closed: CancellationToken,
    /// Metrics collector for transaction lifecycle events.
    metrics: Arc<dyn TxMetrics>,
    /// Prices blob transactions. Shared by clones of the manager, so each blob
    /// transaction starts from the fees of the previous ones.
    blob_fee_policy: BlobFeePolicy,
    /// How sends pick their nonce, see [`with_nonce_mode`](Self::with_nonce_mode).
    /// Copied by clones.
    nonce_mode: NonceMode,
    /// With [`NonceMode::ReplacePending`], the last version published by a
    /// [`send`](TxManager::send) of a regular transaction that has not confirmed, such
    /// as one that timed out. Shared by clones of the manager, like the nonce manager,
    /// so the next send at its nonce prices its first version over it whichever handle
    /// sends it. See [`with_nonce_mode`](Self::with_nonce_mode). Holds only what
    /// pricing the replacement reads: `(nonce, gas_tip_cap, gas_fee_cap)`.
    last_published_tx: Arc<Mutex<Option<(u64, u128, u128)>>>,
    /// Held, without waiting, by a send that may replace a pending transaction, see
    /// [`replaces_pending_tx`](Self::replaces_pending_tx), for its whole duration.
    /// Shared by clones of the manager, like `last_published_tx`, so an overlapping
    /// such send fails with [`TxManagerError::ConcurrentSend`] instead of clobbering
    /// the record or rewinding the shared nonce cache.
    replacing_send: Arc<AsyncMutex<()>>,
}

impl<P> SimpleTxManager<P, TokioRuntime>
where
    P: Provider + Clone + Debug + Send + Sync + 'static,
{
    /// Creates a new [`SimpleTxManager`] from a [`SignerConfig`].
    ///
    /// Builds the [`EthereumWallet`] from `signer_config`, then delegates
    /// to [`from_wallet`](Self::from_wallet).
    ///
    /// # Errors
    ///
    /// Returns [`TxManagerError::WalletConstruction`] if the wallet cannot
    /// be built. See [`from_wallet`](Self::from_wallet) for other error
    /// conditions.
    pub async fn new(
        provider: P,
        signer_config: SignerConfig,
        config: TxManagerConfig,
        chain_id: u64,
        metrics: Arc<dyn TxMetrics>,
    ) -> TxManagerResult<Self> {
        let wallet = signer_config.build_wallet()?;
        Self::from_wallet(provider, wallet, config, chain_id, metrics).await
    }

    /// Creates a new [`SimpleTxManager`] from a pre-built [`EthereumWallet`].
    ///
    /// This is the primary constructor used by tests and callers that need
    /// custom signers (e.g. `FailingSigner`). Internally creates a
    /// [`NonceManager`] using the wallet's default signer address and the
    /// config's `network_timeout`. Fetches the chain ID from the provider
    /// and validates it against the supplied `chain_id` to prevent
    /// constructing transactions with the wrong chain ID.
    ///
    /// # Errors
    ///
    /// Returns [`TxManagerError::InvalidConfig`] if config validation
    /// fails or the chain ID does not match the provider. Returns
    /// [`TxManagerError::Rpc`] if the provider is unreachable.
    pub async fn from_wallet(
        provider: P,
        wallet: EthereumWallet,
        config: TxManagerConfig,
        chain_id: u64,
        metrics: Arc<dyn TxMetrics>,
    ) -> TxManagerResult<Self> {
        Self::from_wallet_with_runtime(
            TokioRuntime::new(),
            provider,
            wallet,
            config,
            chain_id,
            metrics,
        )
        .await
    }
}

impl<P, R> SimpleTxManager<P, R>
where
    P: Provider + Clone + Debug + Send + Sync + 'static,
    R: Runtime,
{
    /// Maximum number of retry attempts for [`Self::prepare`].
    pub const PREPARE_MAX_RETRIES: usize = 30;

    /// Fixed delay between retry attempts in [`Self::prepare`].
    pub const PREPARE_RETRY_DELAY: Duration = Duration::from_secs(2);

    /// Maximum number of times [`Self::publish_version`] raises the fees of the first
    /// version of a regular transaction refused as
    /// [`TxManagerError::ReplacementUnderpriced`].
    ///
    /// Such a refusal means a transaction of an earlier send that timed out is still
    /// pending at the same nonce, possibly after several fee bumps. Each raise is at
    /// least the 10% replacement bump of [`FeeCalculator::calc_threshold_value`], so 16
    /// raises reach about 4.6 times the first fees. The raises are bumps of
    /// [`increase_gas_price`](Self::increase_gas_price), so they also stop at the fee
    /// ceiling of [`NonceMode::ReplacePending`], see
    /// [`FeeCalculator::check_hard_limit`].
    const MAX_INITIAL_REPRICES: usize = 16;

    /// Creates a new [`SimpleTxManager`] with an injected runtime.
    ///
    /// This mirrors [`Self::new`] but lets deterministic tests control
    /// timers and spawned tasks through `base-runtime`.
    pub async fn new_with_runtime(
        runtime: R,
        provider: P,
        signer_config: SignerConfig,
        config: TxManagerConfig,
        chain_id: u64,
        metrics: Arc<dyn TxMetrics>,
    ) -> TxManagerResult<Self> {
        let wallet = signer_config.build_wallet()?;
        Self::from_wallet_with_runtime(runtime, provider, wallet, config, chain_id, metrics).await
    }

    /// Creates a new [`SimpleTxManager`] from a pre-built wallet and runtime.
    ///
    /// See [`Self::from_wallet`] for the production Tokio-backed constructor.
    pub async fn from_wallet_with_runtime(
        runtime: R,
        provider: P,
        wallet: EthereumWallet,
        config: TxManagerConfig,
        chain_id: u64,
        metrics: Arc<dyn TxMetrics>,
    ) -> TxManagerResult<Self> {
        config.validate().map_err(|e| TxManagerError::InvalidConfig(e.to_string()))?;

        // Cross-validate chain_id against the provider to catch
        // misconfiguration early rather than failing at tx submission.
        let provider_chain_id =
            RuntimeTimeout::run(&runtime, config.network_timeout, provider.get_chain_id())
                .await
                .map_err(|_| TxManagerError::Rpc("get_chain_id timed out".into()))?
                .map_err(|e| RpcErrorClassifier::classify_rpc_error(&e))?;

        if chain_id != provider_chain_id {
            return Err(TxManagerError::InvalidConfig(format!(
                "chain_id mismatch: supplied {chain_id}, provider returned {provider_chain_id}"
            )));
        }

        let address = <EthereumWallet as NetworkWallet<Ethereum>>::default_signer_address(&wallet);
        let nonce_manager = NonceManager::with_runtime(
            runtime.clone(),
            provider.clone(),
            address,
            config.network_timeout,
        );
        let blob_fee_policy = BlobFeePolicy::new(
            config.max_priority_fee_per_gas_per_blob_lower_bound,
            config.max_priority_fee_per_gas_per_blob_upper_bound,
            config.max_priority_fee_per_gas_per_blob_decay_percent,
        );
        Ok(Self {
            provider,
            runtime,
            wallet,
            config,
            nonce_manager,
            chain_id,
            closed: CancellationToken::new(),
            metrics,
            blob_fee_policy,
            nonce_mode: NonceMode::Latest,
            last_published_tx: Arc::new(Mutex::new(None)),
            replacing_send: Arc::new(AsyncMutex::new(())),
        })
    }

    /// Uses the `pending` block tag for nonce initialization and after nonce resets:
    /// sets [`NonceMode::Pending`], see [`with_nonce_mode`](Self::with_nonce_mode).
    pub fn with_pending_nonce(self) -> Self {
        self.with_nonce_mode(NonceMode::Pending)
    }

    /// Returns this manager with sends that pick their nonce, and replace a transaction
    /// left pending at it, according to `mode`.
    ///
    /// The mode is configuration of this handle: it affects only the returned manager,
    /// and clones copy it. Set it before cloning the manager, so every handle sharing
    /// the nonce sequence uses the same mode. The mode alone decides the nonce manager's
    /// block tag: `pending` for [`NonceMode::Pending`], `latest` otherwise, whatever
    /// mode was set before.
    ///
    /// With [`NonceMode::ReplacePending`], a [`send`](TxManager::send) of a regular
    /// transaction replaces a transaction left pending at its nonce:
    ///
    /// * Each published version of such a send that has not confirmed is recorded for
    ///   this manager and its clones. The next send that gets the same nonce, such as
    ///   one after a send that timed out, prices its first version over those fees with
    ///   [`FeeCalculator::update_fees`], so its first publish replaces the pending
    ///   transaction. If the nonce differs, the record is dropped and the send is priced
    ///   from fresh fees. Only [`send`](TxManager::send) reads the record:
    ///   [`craft_tx`](Self::craft_tx) and [`prepare`](Self::prepare) price from fresh
    ///   fees.
    /// * If that replacement exceeds the fee ceiling below, the send publishes once at
    ///   fresh fees and keeps the record, since the recorded version may never have
    ///   reached the node or may have left the mempool. If the node refuses that
    ///   publish as [`TxManagerError::ReplacementUnderpriced`], the recorded version is
    ///   still pending, and the send fails with [`TxManagerError::FeeLimitExceeded`]
    ///   without repricing.
    /// * Otherwise, a first version the node refuses as
    ///   [`TxManagerError::ReplacementUnderpriced`], which also covers a transaction
    ///   left pending before a restart, is repriced after `publish_retry_delay`, at most
    ///   `MAX_INITIAL_REPRICES` (16) times.
    /// * Every fee check uses the ceiling of [`FeeCalculator::check_hard_limit`],
    ///   `max(fee_limit_threshold, fee_limit_multiplier × suggested)`, which also
    ///   applies below `fee_limit_threshold`, so prices carried from send to send
    ///   cannot grow without bound.
    /// * A send that fails without publishing resets the nonce manager instead of
    ///   returning its nonce, since a pending transaction at that nonce may have been
    ///   mined meanwhile.
    ///
    /// A send that runs with a nonce reserved in advance, such as one of
    /// [`send_async`](TxManager::send_async), and blob transactions never replace a
    /// pending transaction.
    ///
    /// Use [`NonceMode::ReplacePending`] only when sends never run concurrently, across
    /// this manager and its clones. With concurrent sends, a nonce reset after a
    /// timeout can hand a new send the nonce of another send still in flight, and
    /// repricing would replace that send's transaction. A send that may replace a
    /// pending transaction while another one is in flight, through any clone, fails at
    /// once with [`TxManagerError::ConcurrentSend`] without waiting.
    pub fn with_nonce_mode(mut self, mode: NonceMode) -> Self {
        self.nonce_mode = mode;
        self.nonce_manager = if mode == NonceMode::Pending {
            self.nonce_manager.with_pending_tag()
        } else {
            self.nonce_manager.without_pending_tag()
        };
        self
    }

    /// Returns a reference to the RPC provider.
    pub const fn provider(&self) -> &P {
        &self.provider
    }

    /// Returns a reference to the wallet.
    pub const fn wallet(&self) -> &EthereumWallet {
        &self.wallet
    }

    /// Returns a reference to the configuration.
    pub const fn config(&self) -> &TxManagerConfig {
        &self.config
    }

    /// Returns a reference to the nonce manager.
    pub const fn nonce_manager(&self) -> &NonceManager<P, R> {
        &self.nonce_manager
    }

    /// Returns the chain ID.
    pub const fn chain_id(&self) -> u64 {
        self.chain_id
    }

    /// Returns a reference to the metrics collector.
    pub fn metrics(&self) -> &dyn TxMetrics {
        self.metrics.as_ref()
    }

    /// Signals the manager to stop accepting new transactions.
    ///
    /// After calling `close()`, any subsequent call to [`prepare`](Self::prepare)
    /// will immediately return `Err(TxManagerError::ChannelClosed)`.
    /// In-flight sends waiting for a receipt, the next fee bump or a reprice return
    /// `Err(TxManagerError::ChannelClosed)` immediately; a fee bump already in
    /// progress finishes its current iteration before exiting the loop. A
    /// transaction that was already published may still
    /// be mined after the send returns.
    /// Background tasks spawned by [`send_async`](Self::send_async) and
    /// receipt polling tasks will also observe the shutdown and exit
    /// gracefully, since they share the manager's cancellation token.
    pub fn close(&self) {
        self.closed.cancel();
    }

    /// Returns `true` if the manager has been closed via [`close`](Self::close).
    pub fn is_closed(&self) -> bool {
        self.closed.is_cancelled()
    }

    /// Records an RPC error metric and returns a [`TxManagerError::Rpc`].
    fn rpc_error(&self, msg: &str) -> TxManagerError {
        self.metrics.record_rpc_error();
        TxManagerError::Rpc(msg.into())
    }

    /// Classifies a [`TransportError`] and records an RPC error metric when
    /// the error is an unrecognised transport failure ([`TxManagerError::Rpc`]).
    /// Recognised state errors (e.g. `NonceTooLow`, `ExecutionReverted`) are
    /// returned without inflating the RPC error counter.
    fn classify_and_record_rpc(&self, error: &TransportError) -> TxManagerError {
        let err = RpcErrorClassifier::classify_rpc_error(error);
        if err.is_rpc_error() {
            self.metrics.record_rpc_error();
        }
        err
    }

    /// Checks that `fee` does not exceed the configured ceiling relative to
    /// `suggested` (the raw provider estimate before enforced minimums).
    ///
    /// With [`NonceMode::ReplacePending`], the ceiling of
    /// [`FeeCalculator::check_hard_limit`] applies instead, at any suggested fee.
    fn check_fee_limit(&self, fee: u128, suggested: u128) -> TxManagerResult<()> {
        let check = if self.nonce_mode == NonceMode::ReplacePending {
            FeeCalculator::check_hard_limit
        } else {
            FeeCalculator::check_limits
        };
        check(fee, suggested, self.config.fee_limit_multiplier, self.config.fee_limit_threshold)
    }

    /// Constructs and signs a transaction, retrying on transient errors.
    ///
    /// Wraps [`craft_tx`](Self::craft_tx) in a retry loop with up to
    /// [`Self::PREPARE_MAX_RETRIES`] attempts and a [`Self::PREPARE_RETRY_DELAY`]
    /// fixed delay between retries. Only errors where
    /// [`TxManagerError::is_retryable`] returns `true` trigger a retry.
    ///
    /// When `fee_overrides` is `Some`, the provided [`FeeOverride`] values
    /// are used as a floor — `craft_tx` takes `max(network_fee, override)`
    /// so the resulting transaction is guaranteed to meet the override
    /// thresholds. Pass `None` for the initial send; pass the bumped fees
    /// during fee-bump iterations to ensure replacement transactions
    /// satisfy geth's replacement rules. For a blob transaction, the network
    /// fees are those of [`BlobFeePolicy::fees`].
    ///
    /// # Cancellation safety
    ///
    /// Dropping this future mid-signing releases the [`NonceLease`](crate::NonceLease)
    /// synchronously so cancelled preparations never leave nonce gaps. Once this
    /// future resolves to `Ok(PreparedTx)`, the nonce is committed for the
    /// returned signed transaction.
    ///
    /// # Errors
    ///
    /// Returns immediately with [`TxManagerError::ChannelClosed`] if the
    /// manager is closed. Otherwise returns the first non-retryable error,
    /// or the last retryable error after exhausting all retry attempts.
    pub async fn prepare(
        &self,
        candidate: &TxCandidate,
        fee_overrides: Option<FeeOverride>,
    ) -> TxManagerResult<PreparedTx> {
        let (prepared, lease) = self
            .prepare_with_initial_caps(candidate, fee_overrides, None, None, None, None)
            .await?;
        if let Some(lease) = lease {
            lease.commit();
        }
        Ok(prepared)
    }

    /// Internal variant of [`prepare`](Self::prepare) that optionally reuses
    /// caller-supplied fee caps on the first attempt only.
    ///
    /// This is used by the fee-bump path to avoid a redundant
    /// `suggest_gas_price_caps()` round-trip after it has already fetched caps
    /// to compute bump thresholds. Retries intentionally fall back to fresh fee
    /// estimation so transient failures do not pin stale network conditions.
    ///
    /// When `nonce_override` is `Some(n)`, the same pre-assigned nonce is
    /// forwarded to every retry attempt (the nonce was already consumed from
    /// the nonce manager, so it must be reused on retries). When `gas_limit` is
    /// `Some`, it is used as it is, without estimating gas.
    async fn prepare_with_initial_caps(
        &self,
        candidate: &TxCandidate,
        fee_overrides: Option<FeeOverride>,
        mut initial_caps: Option<GasPriceCaps>,
        nonce_override: Option<u64>,
        cached_sidecar: Option<Arc<BlobTransactionSidecarEip7594>>,
        gas_limit: Option<u64>,
    ) -> TxManagerResult<(PreparedTx, Option<NonceLease>)> {
        (|| {
            let caps = initial_caps.take();
            let sidecar = cached_sidecar.clone();
            async move {
                // Re-check closed flag on each retry attempt to avoid wasted
                // RPC calls after shutdown. ChannelClosed is non-retryable,
                // so backon exits the loop immediately.
                if self.is_closed() {
                    return Err(TxManagerError::ChannelClosed);
                }
                self.craft_tx_with_caps(
                    candidate,
                    fee_overrides,
                    caps,
                    nonce_override,
                    sidecar,
                    gas_limit,
                )
                .await
            }
        })
        .retry(
            ConstantBuilder::default()
                .with_delay(Self::PREPARE_RETRY_DELAY)
                .with_max_times(Self::PREPARE_MAX_RETRIES),
        )
        .when(|e: &TxManagerError| e.is_retryable())
        .notify(|err, dur| {
            warn!(error = %err, delay = ?dur, "retrying craft_tx");
        })
        .await
    }

    /// Queries the provider for current gas price estimates of a regular
    /// (non-blob) transaction.
    ///
    /// Returns a [`GasPriceCaps`] containing:
    /// - `gas_tip_cap`: maximum priority fee (enforced >= `config.min_tip_cap`)
    /// - `gas_fee_cap`: `tip + 2 * base_fee` via [`FeeCalculator::calc_gas_fee_cap`],
    ///   with the base fee enforced >= `config.min_basefee`
    /// - `raw_gas_fee_cap`: fee cap from the raw provider values before
    ///   enforcing minimums, used as the `suggested` baseline in
    ///   [`FeeCalculator::check_limits`], or [`FeeCalculator::check_hard_limit`]
    ///   with [`NonceMode::ReplacePending`]
    ///
    /// Blob transactions are priced by [`BlobFeePolicy`] instead, inside
    /// [`craft_tx`](Self::craft_tx) and [`prepare`](Self::prepare).
    ///
    /// # Errors
    ///
    /// Returns [`TxManagerError::Rpc`] if any provider call fails.
    pub async fn suggest_gas_price_caps(&self) -> TxManagerResult<GasPriceCaps> {
        // Query tip cap and latest block concurrently.
        let (tip_result, block_result) = tokio::join!(
            RuntimeTimeout::run(
                &self.runtime,
                self.config.network_timeout,
                self.provider.get_max_priority_fee_per_gas(),
            ),
            self.latest_block(),
        );

        let raw_tip_cap = tip_result
            .map_err(|_| self.rpc_error("get_max_priority_fee_per_gas timed out"))?
            .map_err(|e| self.classify_and_record_rpc(&e))?;
        let raw_base_fee = self.base_fee(block_result?)?;

        // Compute raw gas fee cap from provider values before enforcing minimums.
        let raw_gas_fee_cap = FeeCalculator::calc_gas_fee_cap(raw_base_fee, raw_tip_cap);

        // Enforce minimum tip cap and base fee.
        let tip_cap = raw_tip_cap.max(self.config.min_tip_cap);
        let base_fee = raw_base_fee.max(self.config.min_basefee);

        // Compute gas fee cap with enforced minimums.
        let gas_fee_cap = FeeCalculator::calc_gas_fee_cap(base_fee, tip_cap);

        // Record fee metrics (converted from wei to gwei with fractional precision).
        self.metrics.record_basefee(base_fee as f64 / WEI_PER_GWEI);
        self.metrics.record_tipcap(tip_cap as f64 / WEI_PER_GWEI);

        Ok(GasPriceCaps { gas_tip_cap: tip_cap, gas_fee_cap, raw_gas_fee_cap })
    }

    /// Queries the provider for the base fee and the blob base fee that
    /// [`BlobFeePolicy`] prices blob transactions from.
    ///
    /// # Errors
    ///
    /// Returns [`TxManagerError::Rpc`] if any provider call fails.
    async fn blob_base_fees(&self) -> TxManagerResult<(u128, u128)> {
        let (block_result, blob_base_fee_result) = tokio::join!(
            self.latest_block(),
            RuntimeTimeout::run(
                &self.runtime,
                self.config.network_timeout,
                self.provider.get_blob_base_fee(),
            ),
        );
        let base_fee = self.base_fee(block_result?)?;
        let blob_base_fee = blob_base_fee_result
            .map_err(|_| self.rpc_error("get_blob_base_fee timed out"))?
            .map_err(|e| self.classify_and_record_rpc(&e))?;
        self.metrics.record_basefee(base_fee as f64 / WEI_PER_GWEI);
        Ok((base_fee, blob_base_fee))
    }

    /// Fetches the latest block.
    async fn latest_block(&self) -> TxManagerResult<Option<Block>> {
        RuntimeTimeout::run(
            &self.runtime,
            self.config.network_timeout,
            self.provider.get_block_by_number(BlockNumberOrTag::Latest),
        )
        .await
        .map_err(|_| self.rpc_error("get_block_by_number timed out"))?
        .map_err(|e| self.classify_and_record_rpc(&e))
    }

    /// Estimates the gas of `tx_request` on the state after `block`.
    async fn estimate_gas(
        &self,
        tx_request: &TransactionRequest,
        block: BlockId,
    ) -> TxManagerResult<u64> {
        RuntimeTimeout::run(
            &self.runtime,
            self.config.network_timeout,
            self.provider.estimate_gas(tx_request.clone()).block(block),
        )
        .await
        .map_err(|_| self.rpc_error("estimate_gas timed out"))?
        .map_err(|e| self.classify_and_record_rpc(&e))
    }

    /// Returns the base fee of the latest block.
    fn base_fee(&self, latest_block: Option<Block>) -> TxManagerResult<u128> {
        latest_block
            .ok_or_else(|| self.rpc_error("latest block not found"))?
            .header
            .base_fee_per_gas
            .map(u128::from)
            .ok_or_else(|| self.rpc_error("base fee not available"))
    }

    /// Computes bumped fee parameters for a replacement of a regular (non-blob)
    /// transaction.
    ///
    /// Given the previous on-wire fees, applies
    /// [`FeeCalculator::update_fees`] to satisfy geth's tx-replacement
    /// rules and enforces the configured fee ceiling via
    /// [`FeeCalculator::check_limits`], or [`FeeCalculator::check_hard_limit`]
    /// with [`NonceMode::ReplacePending`]. Blob transactions are replaced with
    /// [`BlobFeePolicy::replacement`] instead.
    ///
    /// The returned [`BumpedFees`] carries the fresh [`GasPriceCaps`] so
    /// callers can forward them to the internal preparation path without a
    /// redundant provider round-trip. Gas estimation is
    /// intentionally **not** performed here — callers should rely on
    /// [`craft_tx`](Self::craft_tx), which estimates gas as part of
    /// transaction construction.
    ///
    /// # Errors
    ///
    /// Returns [`TxManagerError::FeeLimitExceeded`] when the bumped fee
    /// cap exceeds the configured ceiling, or an RPC error if fee
    /// estimation fails.
    pub async fn increase_gas_price(
        &self,
        old_tip: u128,
        old_fee_cap: u128,
    ) -> TxManagerResult<BumpedFees> {
        // Step 1: Fetch fresh network fees.
        let caps = self.suggest_gas_price_caps().await?;

        // Step 2: Derive effective base fee from the caps.
        let new_base_fee = FeeCalculator::base_fee_from_caps(caps.gas_fee_cap, caps.gas_tip_cap);

        // Step 3: Compute bumped tip and fee cap.
        let (bumped_tip, bumped_fee_cap) =
            FeeCalculator::update_fees(old_tip, old_fee_cap, caps.gas_tip_cap, new_base_fee, false);

        // Step 4: Enforce the fee ceiling.
        self.check_fee_limit(bumped_fee_cap, caps.raw_gas_fee_cap)?;

        info!(%old_tip, %old_fee_cap, %bumped_tip, %bumped_fee_cap, "gas price increase computed");

        Ok(BumpedFees { gas_tip_cap: bumped_tip, gas_fee_cap: bumped_fee_cap, caps })
    }

    /// Constructs and signs a single transaction from a [`TxCandidate`].
    ///
    /// Steps:
    /// 1. Query gas price caps via [`suggest_gas_price_caps`](Self::suggest_gas_price_caps)
    /// 2. Apply fee overrides as a floor (`max(network_fee, override)`)
    /// 3. Check fee limits via [`FeeCalculator::check_limits`], or
    ///    [`FeeCalculator::check_hard_limit`] with [`NonceMode::ReplacePending`]
    ///
    ///    A blob transaction is priced by [`BlobFeePolicy::fees`] from the
    ///    current base fee and blob base fee instead, with the fee overrides
    ///    as a floor up to the policy's upper bound.
    /// 4. Build a [`TransactionRequest`] with all fields set manually
    /// 5. Estimate gas on the pending block, add the candidate's margin, and use
    ///    `max(estimate, candidate.gas_limit)` as floor. A replacement whose
    ///    estimate reverts there is estimated on the latest block instead
    /// 6. Assign nonce via [`NonceManager::next_nonce`]
    /// 7. Sign and RLP-encode to raw transaction bytes
    ///
    /// When `fee_overrides` is `Some`, the provided [`FeeOverride`] values
    /// are used as a floor — the transaction will use
    /// `max(network_fee, override)` for each component. This ensures that
    /// replacement transactions always meet the bumped fee thresholds
    /// required by geth's tx-replacement rules, even if network fees have
    /// dropped since the bump was calculated.
    ///
    /// # Cancellation safety
    ///
    /// Dropping this future mid-signing (step 7) releases the
    /// [`NonceLease`](crate::NonceLease) synchronously so cancelled calls never
    /// leave nonce gaps. Once this future resolves to `Ok(PreparedTx)`, the
    /// nonce is committed for the returned signed transaction.
    ///
    /// # Errors
    ///
    /// Returns classified RPC errors, [`TxManagerError::FeeLimitExceeded`],
    /// nonce errors, or signing errors.
    pub async fn craft_tx(
        &self,
        candidate: &TxCandidate,
        fee_overrides: Option<FeeOverride>,
    ) -> TxManagerResult<PreparedTx> {
        let (prepared, lease) =
            self.craft_tx_with_caps(candidate, fee_overrides, None, None, None, None).await?;
        if let Some(lease) = lease {
            lease.commit();
        }
        Ok(prepared)
    }

    /// Internal variant of [`craft_tx`](Self::craft_tx) that optionally uses
    /// pre-fetched fee caps instead of querying the provider again.
    ///
    /// When `nonce_override` is `Some(n)`, the provided nonce is used directly
    /// without acquiring one from the [`NonceManager`]. This is used by
    /// [`send_async`] to honour pre-assigned nonces for call-order guarantees.
    ///
    /// When `gas_limit` is `Some`, it is used as it is instead of estimating gas.
    async fn craft_tx_with_caps(
        &self,
        candidate: &TxCandidate,
        fee_overrides: Option<FeeOverride>,
        caps: Option<GasPriceCaps>,
        nonce_override: Option<u64>,
        cached_sidecar: Option<Arc<BlobTransactionSidecarEip7594>>,
        gas_limit: Option<u64>,
    ) -> TxManagerResult<(PreparedTx, Option<NonceLease>)> {
        let is_blob = candidate.is_blob();

        // Blob transactions must have a recipient address (no contract creation).
        if is_blob && candidate.to.is_none() {
            return Err(TxManagerError::Unsupported(
                "blob transactions must have a recipient address".to_string(),
            ));
        }

        // Reject blob transactions that exceed the per-transaction blob limit.
        if is_blob && candidate.blobs.len() > crate::MAX_BLOBS_PER_TX {
            return Err(TxManagerError::Unsupported(format!(
                "blob count {} exceeds maximum {} per transaction",
                candidate.blobs.len(),
                crate::MAX_BLOBS_PER_TX,
            )));
        }

        #[cfg(not(feature = "kzg"))]
        if is_blob {
            let _ = cached_sidecar;
            return Err(TxManagerError::Unsupported(
                "blob transactions require the `kzg` feature on base-tx-manager".to_string(),
            ));
        }

        let (tip_cap, fee_cap, blob_fee_cap) = if is_blob {
            // Blob transactions: the policy's fees, with the overrides as a floor,
            // such as the replacement fees the send loop computed. The policy's
            // upper bound limits their `max_priority_fee_per_gas` instead of the
            // fee limit.
            let (base_fee, blob_base_fee) = self.blob_base_fees().await?;
            let fees = self.blob_fee_policy.fees(
                candidate.blobs.len() as u128,
                base_fee,
                blob_base_fee,
                fee_overrides.unwrap_or_default(),
            )?;
            self.metrics.record_tipcap(fees.gas_tip_cap as f64 / WEI_PER_GWEI);
            self.metrics
                .record_blob_fee_cap(fees.blob_fee_cap.unwrap_or_default() as f64 / WEI_PER_GWEI);
            (fees.gas_tip_cap, fees.gas_fee_cap, fees.blob_fee_cap)
        } else {
            // Step 1: Get fee estimates.
            let caps = match caps {
                Some(caps) => caps,
                None => self.suggest_gas_price_caps().await?,
            };

            // Step 2: Apply fee overrides as a floor.
            //
            // During fee bumps the caller passes the bumped (tip, fee_cap)
            // as overrides. We take the max of the fresh network estimate
            // and the override so the replacement transaction is guaranteed
            // to satisfy geth's replacement rules even if network fees have
            // dropped since the bump was calculated.
            let (tip_cap, fee_cap) =
                fee_overrides.as_ref().map_or((caps.gas_tip_cap, caps.gas_fee_cap), |fo| {
                    (caps.gas_tip_cap.max(fo.gas_tip_cap), caps.gas_fee_cap.max(fo.gas_fee_cap))
                });

            // Step 3: Check fee limits.
            //
            // The `suggested` parameter is the raw gas_fee_cap computed from
            // the provider's values before enforcing our configured minimums
            // (`min_tip_cap`, `min_basefee`). This detects when enforced
            // minimums or fee overrides inflate the fee cap beyond
            // `fee_limit_multiplier × raw_provider_fee_cap`.
            self.check_fee_limit(fee_cap, caps.raw_gas_fee_cap)?;
            (tip_cap, fee_cap, None)
        };

        // Step 4: Build TransactionRequest.
        let from =
            <EthereumWallet as NetworkWallet<Ethereum>>::default_signer_address(&self.wallet);
        let mut tx_request = TransactionRequest::default()
            .with_max_fee_per_gas(fee_cap)
            .with_max_priority_fee_per_gas(tip_cap)
            .with_value(candidate.value)
            .with_chain_id(self.chain_id);
        tx_request.input = Some(candidate.tx_data.clone()).into();

        tx_request.set_from(from);

        match candidate.to {
            Some(to) => tx_request.set_to(to),
            None => tx_request = tx_request.into_create(),
        }

        // Step 4b: Attach blob sidecar and blob-specific fields.
        //
        // Reuse a cached sidecar when available (fee bump iterations) to
        // avoid recomputing KZG proofs from the same blob data.
        #[cfg(feature = "kzg")]
        let built_sidecar = if is_blob {
            let sidecar = match cached_sidecar {
                Some(cached) => cached,
                None => Arc::new(crate::BlobTxBuilder::build_sidecar(&candidate.blobs)?),
            };
            tx_request.sidecar = Some((*sidecar).clone().into());
            tx_request.populate_blob_hashes();
            tx_request.max_fee_per_blob_gas = blob_fee_cap;
            Some(sidecar)
        } else {
            None
        };
        #[cfg(not(feature = "kzg"))]
        let built_sidecar: Option<Arc<BlobTransactionSidecarEip7594>> = None;

        // Step 5: Gas estimation.
        //
        // Always call estimate_gas to enforce intrinsic gas checks (e.g.
        // the 21,000 minimum for plain value transfers). When the caller
        // supplies an explicit gas_limit, it is used as a floor via max()
        // so the transaction never under-provisions gas.
        //
        // Strip the blob sidecar for the estimation call — some nodes
        // reject sidecar data in `eth_estimateGas`. Versioned hashes and
        // `max_fee_per_blob_gas` remain so intrinsic-gas accounting is
        // correct.
        let gas_limit = match gas_limit {
            Some(gas_limit) => gas_limit,
            None => {
                let gas_floor = fee_overrides.as_ref().map_or(0, |fo| fo.gas_limit_floor);
                let sidecar_stash = tx_request.sidecar.take();
                let estimated = match self.estimate_gas(&tx_request, BlockId::pending()).await {
                    // Only a replacement has a gas limit floor. The pending block can hold the
                    // version it replaces, and a call that can succeed only once reverts after
                    // that version. On the latest block it reverts only if it was mined.
                    Err(TxManagerError::ExecutionReverted { .. }) if gas_floor > 0 => {
                        self.estimate_gas(&tx_request, BlockId::latest()).await?
                    }
                    estimated => estimated?,
                };
                tx_request.sidecar = sidecar_stash;
                let estimated = estimated.saturating_add(
                    estimated.saturating_mul(candidate.gas_estimate_margin_percent) / 100,
                );
                candidate.gas_limit.max(gas_floor).max(estimated)
            }
        };
        tx_request = tx_request.with_gas_limit(gas_limit);

        // Step 6: Assign nonce.
        //
        // When a nonce was pre-assigned (via `send_async`), use it directly
        // without acquiring the nonce manager lock. Otherwise, acquire a
        // `NonceLease` so the nonce is returned on sign failure or mid-signing drop.
        let (nonce, lease) = match nonce_override {
            Some(n) => (n, None),
            None => {
                let lease = self.nonce_manager.next_nonce().await?;
                let n = lease.nonce();
                (n, Some(lease))
            }
        };
        tx_request = tx_request.with_nonce(nonce);
        self.metrics.record_current_nonce(nonce);

        info!(
            nonce,
            gas_limit = %gas_limit,
            tip_cap = %tip_cap,
            fee_cap = %fee_cap,
            blob_fee_cap = ?blob_fee_cap,
            "transaction crafted",
        );

        // Step 7: Sign and encode.
        let sign_result: Result<
            <Ethereum as Network>::TxEnvelope,
            TransactionBuilderError<Ethereum>,
        > = <TransactionRequest as NetworkTransactionBuilder<Ethereum>>::build(
            tx_request,
            &self.wallet,
        )
        .await;

        match sign_result {
            Ok(envelope) => {
                let raw_tx = Bytes::from(Encodable2718::encoded_2718(&envelope));

                // Record max possible fee metric in gwei. Intentionally recorded on every
                // attempt (initial + fee bumps) to track fee escalation across retries.
                let fee_gwei = gas_limit as f64 * (fee_cap as f64 / WEI_PER_GWEI);
                self.metrics.record_tx_max_fee(fee_gwei);

                Ok((
                    PreparedTx {
                        tx_hash: *envelope.tx_hash(),
                        raw_tx,
                        gas_tip_cap: tip_cap,
                        gas_fee_cap: fee_cap,
                        blob_fee_cap,
                        gas_limit,
                        nonce,
                        sidecar: built_sidecar,
                    },
                    lease,
                ))
            }
            // Dropping `lease` returns the unused nonce synchronously.
            Err(e) => Err(TxManagerError::Sign(e.to_string())),
        }
    }

    /// Signs the first version of a send that may replace a version this manager left
    /// pending, see [`with_nonce_mode`](Self::with_nonce_mode).
    ///
    /// Without a recorded version, the first version is prepared as any other, with
    /// [`prepare_with_initial_caps`](Self::prepare_with_initial_caps). Otherwise
    /// [`prepare_over_last_published`](Self::prepare_over_last_published) prices it
    /// over the recorded version. Only once it is signed:
    ///
    /// * a record at another nonce is dropped, since the nonce moved past it or was
    ///   fetched again lower;
    /// * pricing over the record is counted as [`PendingTxReplacement::Priced`];
    /// * a replacement over the fee ceiling is counted as
    ///   [`PendingTxReplacement::FeeLimit`], and its fee limit error is returned with
    ///   the version, priced from fresh fees. The record is kept: the version is a
    ///   single probe of whether the recorded one is still pending, see
    ///   [`send_event_loop`](Self::send_event_loop).
    ///
    /// The version is returned with the unpublished [`NonceLease`] of its nonce when
    /// the manager assigned it, so dropping the send before publication returns the
    /// nonce.
    async fn prepare_first_version(
        &self,
        candidate: &TxCandidate,
        nonce_override: Option<u64>,
        replaces_pending_tx: bool,
    ) -> TxManagerResult<(PreparedTx, Option<NonceLease>, Option<TxManagerError>)> {
        let last_published = if replaces_pending_tx {
            *self.last_published_tx.lock().expect("last published tx mutex poisoned")
        } else {
            None
        };
        let Some(last_published) = last_published else {
            let (prepared, lease) = self
                .prepare_with_initial_caps(candidate, None, None, nonce_override, None, None)
                .await?;
            return Ok((prepared, lease, None));
        };
        let (pending_nonce, pending_tip_cap, pending_fee_cap) = last_published;
        let (prepared, lease, fee_limit) =
            self.prepare_over_last_published(candidate, last_published).await?;
        if prepared.nonce != pending_nonce {
            *self.last_published_tx.lock().expect("last published tx mutex poisoned") = None;
        } else if let Some(error) = &fee_limit {
            warn!(
                error = %error,
                nonce = pending_nonce,
                pending_tip_cap = %pending_tip_cap,
                pending_fee_cap = %pending_fee_cap,
                "replacing the transaction left pending at this nonce exceeds the fee limit, probing at fresh fees",
            );
            self.metrics.record_pending_tx_replacement(PendingTxReplacement::FeeLimit);
        } else {
            info!(
                nonce = pending_nonce,
                pending_tip_cap = %pending_tip_cap,
                pending_fee_cap = %pending_fee_cap,
                "replacing the transaction left pending at this nonce",
            );
            self.metrics.record_pending_tx_replacement(PendingTxReplacement::Priced);
        }
        Ok((prepared, lease, fee_limit))
    }

    /// Signs a regular transaction at the next nonce of the nonce manager, priced to
    /// replace `last_published`, the `(nonce, gas_tip_cap, gas_fee_cap)` of the version
    /// this manager last published, when that is its nonce.
    ///
    /// The replacement fees are those of [`FeeCalculator::update_fees`] over
    /// `last_published` from fresh fees, which keep the base fee headroom of
    /// [`FeeCalculator::calc_gas_fee_cap`]. When they exceed the fee ceiling, the version
    /// is priced from the fresh fees instead and the fee limit error is returned with it.
    /// At another nonce, it is priced from the fresh fees.
    ///
    /// The nonce is leased before pricing, so the [`NonceLease`] is held across gas
    /// estimation and signing, and dropping it returns the nonce if the attempt fails
    /// or is dropped. The lease of the signed version is returned unpublished.
    /// Transient errors are retried like [`prepare`](Self::prepare).
    async fn prepare_over_last_published(
        &self,
        candidate: &TxCandidate,
        last_published: (u64, u128, u128),
    ) -> TxManagerResult<(PreparedTx, Option<NonceLease>, Option<TxManagerError>)> {
        let (pending_nonce, pending_tip_cap, pending_fee_cap) = last_published;
        (|| async {
            if self.is_closed() {
                return Err(TxManagerError::ChannelClosed);
            }
            let caps = self.suggest_gas_price_caps().await?;
            let lease = self.nonce_manager.next_nonce().await?;
            let mut fee_overrides = None;
            let mut fee_limit = None;
            if lease.nonce() == pending_nonce {
                let base_fee =
                    FeeCalculator::base_fee_from_caps(caps.gas_fee_cap, caps.gas_tip_cap);
                let (tip_cap, fee_cap) = FeeCalculator::update_fees(
                    pending_tip_cap,
                    pending_fee_cap,
                    caps.gas_tip_cap,
                    base_fee,
                    false,
                );
                match self.check_fee_limit(fee_cap, caps.raw_gas_fee_cap) {
                    Ok(()) => fee_overrides = Some(FeeOverride::new(tip_cap, fee_cap)),
                    Err(error) => fee_limit = Some(error),
                }
            }
            // The nonce is supplied, so no second lease is returned; a failed attempt
            // drops `lease`, which returns the nonce.
            let (prepared, _) = self
                .craft_tx_with_caps(
                    candidate,
                    fee_overrides,
                    Some(caps),
                    Some(lease.nonce()),
                    None,
                    None,
                )
                .await?;
            Ok((prepared, Some(lease), fee_limit))
        })
        .retry(
            ConstantBuilder::default()
                .with_delay(Self::PREPARE_RETRY_DELAY)
                .with_max_times(Self::PREPARE_MAX_RETRIES),
        )
        .when(|e: &TxManagerError| e.is_retryable())
        .notify(|err, dur| {
            warn!(error = %err, delay = ?dur, "retrying craft_tx");
        })
        .await
    }

    /// Main send event loop that drives a transaction from publication to
    /// onchain confirmation.
    ///
    /// Orchestrates the send lifecycle:
    /// 1. Prepare and sign the initial transaction via [`prepare`](Self::prepare).
    /// 2. Publish the raw transaction via [`publish_tx`](Self::publish_tx).
    /// 3. Spawn a background [`wait_for_tx`](Self::wait_for_tx) task to poll
    ///    for the receipt.
    /// 4. Enter a `tokio::select!` loop that monitors the resubmission timer
    ///    (for fee bumping), the receipt channel, and critical errors.
    ///
    /// # Receipt status
    ///
    /// The returned receipt is **not** inspected for EVM execution status.
    /// A reverted transaction that reaches the required confirmation depth
    /// is returned as `Ok(receipt)`. Callers must check
    /// `receipt.inner.status()` to distinguish successful execution from
    /// reverts.
    ///
    /// # Nonce reset on error
    ///
    /// When `send_tx` exits with an error, the nonce manager may be reset
    /// to prevent stale-counter gaps on the next call:
    ///
    /// * **Pre-publish errors and future drops**: the send's [`NonceLease`] drops
    ///   synchronously, returning any unused nonce without resetting the cache or
    ///   rewinding concurrent sends.
    /// * **`SendTimeout` after publish**: when `nonce_override` is `None`, the
    ///   nonce cache is reset (including when `tx_send_timeout` expires while
    ///   `eth_sendRawTransaction` is in flight) so single-flight callers can
    ///   re-sync from chain after an evicted or unanswered tx. `send_async`
    ///   never resets.
    /// * **[`NonceMode::ReplacePending`]**: a `send()` that never published resets
    ///   the cache, since a transaction left pending at its nonce may have been mined
    ///   meanwhile; see [`with_nonce_mode`](Self::with_nonce_mode).
    /// * **Post-publish errors** (other than timeout): the nonce stays committed
    ///   without resetting because a transaction may still be pending.
    ///
    /// # Errors
    ///
    /// Returns the confirmed [`TransactionReceipt`] on success, or a
    /// [`TxManagerError`] on critical errors, timeout, or manager shutdown.
    async fn send_tx(
        &self,
        candidate: TxCandidate,
        nonce_override: Option<NonceLease>,
    ) -> SendResponse {
        let has_nonce_override = nonce_override.is_some();
        // Read once, so the whole send follows one decision.
        let replaces_pending_tx = self.replaces_pending_tx(&candidate, has_nonce_override);
        // Held until the send returns or is dropped.
        let _replacing_send = if replaces_pending_tx {
            let Ok(guard) = Arc::clone(&self.replacing_send).try_lock_owned() else {
                warn!("another send replacing pending transactions is in flight");
                return Err(TxManagerError::ConcurrentSend);
            };
            Some(guard)
        } else {
            None
        };

        if self.is_closed() {
            return Err(TxManagerError::ChannelClosed);
        }

        let send_state = Arc::new(SendState::new(self.config.safe_abort_nonce_too_low_count)?);

        // Set mempool deadline if configured.
        if !self.config.tx_not_in_mempool_timeout.is_zero() {
            send_state.set_runtime_mempool_deadline(
                self.runtime.now() + self.config.tx_not_in_mempool_timeout,
            );
        }

        let start = self.runtime.now();
        // Inclusion is measured against an L1 block timestamp, which is wall-clock time.
        let start_unix_ms = self.runtime.wall_clock_unix_millis();

        // Wrap the event loop in a send timeout if configured.
        let result = if self.config.tx_send_timeout.is_zero() {
            self.send_event_loop(&candidate, &send_state, nonce_override, replaces_pending_tx).await
        } else {
            RuntimeTimeout::run(
                &self.runtime,
                self.config.tx_send_timeout,
                self.send_event_loop(&candidate, &send_state, nonce_override, replaces_pending_tx),
            )
            .await
            .unwrap_or_else(|_| {
                warn!(
                    timeout = ?self.config.tx_send_timeout,
                    "send timed out",
                );
                Err(TxManagerError::SendTimeout)
            })
        };

        let latency_ms =
            u64::try_from(self.runtime.now().saturating_sub(start).as_millis()).unwrap_or(u64::MAX);

        if let Ok(confirmed) = &result {
            self.metrics.record_send_latency(latency_ms, SendOutcome::Confirmed);
            // Recorded with the send latency, so both series cover the same sends.
            let included_unix_ms = confirmed.block_timestamp.saturating_mul(1_000);
            self.metrics.record_inclusion_latency(included_unix_ms.saturating_sub(start_unix_ms));
            self.metrics.record_tx_confirmed();
        } else {
            self.metrics.record_send_latency(latency_ms, SendOutcome::Failed);
            self.metrics.record_tx_failed();
        }

        if Self::should_reset_nonce_on_send_error(
            &result,
            &send_state,
            has_nonce_override,
            replaces_pending_tx,
        ) {
            // Two policies when `nonce_override` is `None` (see
            // should_reset_nonce_on_send_error):
            // • Post-publish `SendTimeout`: after a full send timeout the tx may
            //   have been evicted, so the next send re-syncs from chain.
            // • A send that may replace a pending transaction
            //   (`NonceMode::ReplacePending`) and published nothing: a pending
            //   transaction at the nonce may have been mined meanwhile; such sends
            //   never run concurrently, so the cache cannot rewind past another
            //   send. Its unpublished lease was already dropped, so a recycled
            //   nonce below the `send_async` high-water mark stays in the reuse
            //   pool across the reset instead of being left as a gap.
            self.nonce_manager.reset();
        }

        result.map(|confirmed| confirmed.receipt)
    }

    fn should_reset_nonce_on_send_error<T>(
        result: &TxManagerResult<T>,
        send_state: &SendState,
        has_nonce_override: bool,
        replaces_pending_tx: bool,
    ) -> bool {
        match result {
            Ok(_) => false,
            // A nonce reserved in advance (`send_async`) never resets the cache:
            // that would corrupt concurrent `send_async` reservations.
            _ if has_nonce_override => false,
            // After a publish, a full send timeout may mean the transaction was
            // evicted or never reached the node, so the next send re-syncs from chain.
            Err(TxManagerError::SendTimeout) if send_state.has_published() => true,
            // A transaction left pending at the nonce may have been mined meanwhile.
            // Sends never run concurrently in this mode, so fetching the nonce again
            // cannot rewind past another send's nonce. Every other pre-publish error
            // only drops the send's lease, which returns the unused nonce.
            Err(_) => replaces_pending_tx && !send_state.has_published(),
        }
    }

    /// Drives a signed transaction from publication through mempool to onchain
    /// confirmation.
    ///
    /// `nonce_override` is forwarded to the **initial**
    /// [`prepare_with_initial_caps`](Self::prepare_with_initial_caps) call.
    /// Fee bump paths reuse the original nonce via their own `nonce_override`
    /// to avoid corrupting concurrent `send_async` reservations.
    ///
    /// When a blob transaction lands, [`BlobFeePolicy`] and the metrics record the
    /// `max_priority_fee_per_gas` of the version that landed.
    ///
    /// `replaces_pending_tx` is [`replaces_pending_tx`](Self::replaces_pending_tx) for
    /// this send.
    async fn send_event_loop(
        &self,
        candidate: &TxCandidate,
        send_state: &Arc<SendState>,
        nonce_override: Option<NonceLease>,
        replaces_pending_tx: bool,
    ) -> TxManagerResult<ConfirmedTx> {
        // Initial transaction preparation runs before entering the select loop.
        // The returned PreparedTx carries the actual on-wire fees, eliminating
        // the need for a separate suggest_gas_price_caps() call.
        // A revert is only an error here. During a fee bump it usually means a published
        // version already executed, and `try_fee_bump` reports it as a warning.
        let override_nonce = nonce_override.as_ref().map(NonceLease::nonce);
        let (prepared, assigned_lease, fee_limit) = self
            .prepare_first_version(candidate, override_nonce, replaces_pending_tx)
            .await
            .inspect_err(|error| {
                if matches!(error, TxManagerError::ExecutionReverted { .. }) {
                    error!(error = %error, "gas estimation reverted");
                }
            })?;
        let mut lease = nonce_override.or(assigned_lease);
        // A version priced from fresh fees because replacing the recorded one exceeds the
        // fee limit is a single probe: a refusal as underpriced means the recorded version
        // is still pending, and repricing could not replace it within the limit.
        let reprices = replaces_pending_tx && fee_limit.is_none();
        let prepared = self
            .publish_version(candidate, send_state, prepared, false, reprices, &mut lease)
            .await
            .map_err(|error| match fee_limit {
                Some(fee_limit) if error == TxManagerError::ReplacementUnderpriced => fee_limit,
                _ => error,
            })?;
        debug_assert!(lease.is_none(), "successful initial publish must consume the nonce lease");
        drop(lease);
        if replaces_pending_tx {
            self.record_last_published(&prepared);
        }
        let mut bump = BumpState::new(prepared);

        // Receipt delivery channel — mpsc because fee bumps may spawn
        // new wait tasks with different tx hashes.
        let (receipt_tx, mut receipt_rx) = mpsc::channel::<ConfirmedTx>(1);

        // Spawn background receipt polling for the initial tx hash.
        self.spawn_wait_for_tx(Arc::clone(send_state), bump.prepared.tx_hash, receipt_tx.clone());

        // Resubmission timer for fee bumping.
        let mut bump_ticker = self.runtime.interval(self.config.resubmission_timeout);
        // Consume the first immediate tick.
        bump_ticker.next().await;

        let confirmed = loop {
            // Check shutdown and critical errors before blocking.
            if self.is_closed() {
                return Err(TxManagerError::ChannelClosed);
            }
            if let Some(err) = send_state.critical_error_at(self.runtime.now()) {
                error!(error = %err, "critical error, aborting send");
                return Err(err);
            }

            // If a receipt is already waiting, return it immediately
            // instead of performing a wasted fee bump.
            if let Ok(confirmed) = receipt_rx.try_recv() {
                break confirmed;
            }

            // Run fee bump work outside the select block so a concurrent tick or
            // receipt check does not cancel an in-progress replacement mid-flight.
            tokio::select! {
                biased;
                result = receipt_rx.recv() => {
                    match result {
                        Some(confirmed) => break confirmed,
                        None => {
                            // All senders dropped — should not happen in normal flow.
                            return Err(TxManagerError::ChannelClosed);
                        }
                    }
                }
                () = self.closed.cancelled() => return Err(TxManagerError::ChannelClosed),
                _ = bump_ticker.next() => {}
            };

            self.try_fee_bump(candidate, send_state, &receipt_tx, &mut bump).await;
            if replaces_pending_tx {
                self.record_last_published(&bump.prepared);
            }
            // Even a failed publication must wait a full interval before another bump.
            bump_ticker = self.runtime.interval(self.config.resubmission_timeout);
            bump_ticker.next().await;
        };

        info!(
            tx_hash = %confirmed.receipt.transaction_hash,
            block = ?confirmed.receipt.block_number,
            status = %confirmed.receipt.inner.status(),
            "transaction receipt received",
        );
        if candidate.is_blob() {
            let blob_count = candidate.blobs.len() as u128;
            let max_priority_fee_per_gas = bump
                .published
                .iter()
                .find(|(tx_hash, _)| *tx_hash == confirmed.receipt.transaction_hash)
                .map_or(bump.prepared.gas_tip_cap, |(_, fee)| *fee);
            self.blob_fee_policy.record_landed(max_priority_fee_per_gas, blob_count);
            self.metrics.record_blob_tx_landed(
                max_priority_fee_per_gas as f64 / blob_count as f64 / WEI_PER_GWEI,
                bump.published.len() as u64 - 1,
            );
        }
        // A confirmed send consumed its nonce and every lower one, so no version
        // published at them can be replaced any more.
        if replaces_pending_tx {
            let mut last_published =
                self.last_published_tx.lock().expect("last published tx mutex poisoned");
            if last_published
                .is_some_and(|(published_nonce, _, _)| published_nonce <= bump.prepared.nonce)
            {
                *last_published = None;
            }
        }
        Ok(confirmed)
    }

    /// Whether a send of `candidate` may replace a version this manager left pending
    /// at its nonce: [`NonceMode::ReplacePending`], a regular transaction, and a nonce
    /// assigned by the manager rather than reserved in advance. A nonce reserved in
    /// advance is never that of a transaction a timed-out send left pending.
    fn replaces_pending_tx(&self, candidate: &TxCandidate, has_nonce_override: bool) -> bool {
        !has_nonce_override && !candidate.is_blob() && self.nonce_mode == NonceMode::ReplacePending
    }

    /// Records `prepared` as the last version published at its nonce, which the next
    /// send at that nonce replaces, see
    /// [`prepare_first_version`](Self::prepare_first_version).
    fn record_last_published(&self, prepared: &PreparedTx) {
        *self.last_published_tx.lock().expect("last published tx mutex poisoned") =
            Some((prepared.nonce, prepared.gas_tip_cap, prepared.gas_fee_cap));
    }

    /// Performs a fee bump attempt and applies the result to the tracked state.
    ///
    /// A failed bump is logged and the send keeps waiting, because a version published
    /// earlier may still be mined. Aborting is left to [`SendState::critical_error_at`].
    ///
    /// When no replacement exists within the fee limit, the last version is sent again as
    /// it is: it may never have reached a mempool (its publish got no answer) or may have
    /// been dropped from it, and nothing else would publish it again.
    async fn try_fee_bump(
        &self,
        candidate: &TxCandidate,
        send_state: &Arc<SendState>,
        receipt_tx: &mpsc::Sender<ConfirmedTx>,
        state: &mut BumpState,
    ) {
        // If a receipt-polling task has already detected a published version
        // on-chain, skip the fee bump entirely. This avoids a race where
        // `estimate_gas` on the replacement tx reverts because the
        // calldata has already executed (e.g. `GameAlreadyExists`),
        // producing a noisy warning even though the proposal will succeed.
        if send_state.is_waiting_for_confirmation() {
            info!("skipping fee bump, a published tx is already mined and awaits confirmation");
            return;
        }

        match self.handle_fee_bump(candidate, send_state, receipt_tx, state).await {
            Ok(prepared) => state.replace(prepared),
            Err(error @ TxManagerError::FeeLimitExceeded { .. }) => {
                warn!(error = %error, tx_hash = %state.prepared.tx_hash, "fee limit reached, resending the last version");
                // `publish_raw_tx` logs and records the outcome; a failure is retried next tick.
                let _ = self
                    .publish_raw_tx(
                        send_state,
                        &state.prepared.raw_tx,
                        state.prepared.tx_hash,
                        &mut None,
                    )
                    .await;
            }
            Err(error) => warn!(error = %error, "fee bump failed, will retry next tick"),
        }
    }

    /// Handles a single fee bump iteration.
    ///
    /// Computes the replacement fees, rebuilds the transaction reusing the same
    /// nonce via `nonce_override`, re-publishes it, and spawns a new receipt
    /// polling task.
    ///
    /// A regular transaction is bumped with
    /// [`increase_gas_price`](Self::increase_gas_price), whose fees are passed
    /// as fee overrides to
    /// [`prepare_with_initial_caps`](Self::prepare_with_initial_caps). There,
    /// each override is used as a floor via `max(network_fee, override)`,
    /// guaranteeing the replacement transaction meets geth's replacement
    /// thresholds even if network fees have dropped since the bump was
    /// calculated. A blob transaction is replaced by
    /// [`replace_blob_tx`](Self::replace_blob_tx).
    ///
    /// Returns the published replacement. Its fee values are the
    /// *actual* on-wire fees (which are guaranteed >= the bumped values), so
    /// that subsequent bump iterations use an accurate baseline.
    async fn handle_fee_bump(
        &self,
        candidate: &TxCandidate,
        send_state: &Arc<SendState>,
        receipt_tx: &mpsc::Sender<ConfirmedTx>,
        old: &BumpState,
    ) -> TxManagerResult<PreparedTx> {
        let old_tx = &old.prepared;
        let prepared = if candidate.is_blob() {
            self.replace_blob_tx(candidate, old_tx).await?
        } else {
            let bumped = self.increase_gas_price(old_tx.gas_tip_cap, old_tx.gas_fee_cap).await?;
            // Estimating gas again lets `try_fee_bump` see that a published version
            // already executed.
            self.replace_regular_tx(candidate, old_tx, &bumped, false).await?
        };

        let prepared =
            self.publish_version(candidate, send_state, prepared, true, false, &mut None).await?;

        // Record the bump and log only after the transaction has been
        // successfully published to avoid inflating the count on failure.
        let bump_count = send_state.record_fee_bump();
        self.metrics.record_gas_bump();
        info!(
            bump_count = %bump_count,
            old_tip = %old_tx.gas_tip_cap,
            new_tip = %prepared.gas_tip_cap,
            old_fee_cap = %old_tx.gas_fee_cap,
            new_fee_cap = %prepared.gas_fee_cap,
            old_blob_fee_cap = ?old_tx.blob_fee_cap,
            new_blob_fee_cap = ?prepared.blob_fee_cap,
            old_gas_limit = %old_tx.gas_limit,
            new_gas_limit = %prepared.gas_limit,
            "fee bump applied",
        );

        // Spawn a new receipt polling task for the bumped tx.
        self.spawn_wait_for_tx(Arc::clone(send_state), prepared.tx_hash, receipt_tx.clone());

        Ok(prepared)
    }

    /// Publishes `prepared`, a version of `candidate`, and returns the version that
    /// was published.
    ///
    /// The first version of a send (`!is_replacement`) is published with
    /// [`publish_tx_with_nonce_retry`](Self::publish_tx_with_nonce_retry), a
    /// replacement with [`publish_raw_tx`](Self::publish_raw_tx). Any version the node
    /// already knows is treated as published under its own hash by
    /// [`publish_raw_tx`](Self::publish_raw_tx).
    ///
    /// A version whose publish got no answer ([`TxManagerError::NoAnswer`]) may have
    /// reached the node, so it is returned as published: the send polls its receipt,
    /// replaces it in the next fee bump, and keeps its nonce.
    ///
    /// When `reprices` is set, which only the first version of a send with a nonce
    /// assigned by the manager and [`NonceMode::ReplacePending`] does, a version of a
    /// regular transaction that the node refuses as
    /// [`TxManagerError::ReplacementUnderpriced`] is replaced by
    /// [`reprice_pending_replacement`](Self::reprice_pending_replacement). This lets a
    /// send replace a transaction left pending at its nonce by an earlier send that
    /// timed out. The replacements stop with [`TxManagerError::FeeLimitExceeded`] once
    /// the bumped fees exceed the fee ceiling, or with the refusal once
    /// [`Self::MAX_INITIAL_REPRICES`] replacements were refused. Other fee refusals
    /// ([`TxManagerError::Underpriced`], [`TxManagerError::FeeTooLow`],
    /// [`TxManagerError::MaxFeePerGasTooLow`]) mean the fees are below a node minimum
    /// or the base fee, not below a pending transaction, so they are returned: the
    /// first version was just priced from fresh node fees, and the caller decides
    /// whether to send again. The publish helpers
    /// already treat an already-known transaction as published, so the send follows
    /// it. Every other error of a regular transaction, except no answer, is returned.
    ///
    /// A blob transaction that the node refuses for its fees is replaced right
    /// away by [`replace_blob_tx`](Self::replace_blob_tx), from the refused fees,
    /// until a version is accepted or no replacement exists within the upper bound
    /// of [`BlobFeePolicy`]. After an RPC error or no answer, such as a network
    /// error, the same signed blob version is sent again every
    /// `publish_retry_delay`, up to `publish_max_retries` times, without raising any
    /// fee. Once a publish of a blob version got no answer, that version may be in a
    /// mempool, so it is not replaced here any more: every later error, a fee refusal
    /// included, returns it as published, and the send polls its receipt. Every other
    /// error is returned. Before each new attempt, a closed manager or a critical error
    /// of `send_state`, such as an expired mempool deadline, ends the publication. Each
    /// published blob replacement raises the fees the next blob transactions start
    /// from.
    async fn publish_version(
        &self,
        candidate: &TxCandidate,
        send_state: &SendState,
        mut prepared: PreparedTx,
        is_replacement: bool,
        reprices: bool,
        nonce_lease: &mut Option<NonceLease>,
    ) -> TxManagerResult<PreparedTx> {
        let mut record_blob_replacement = is_replacement;
        let mut remaining_retries = self.config.publish_max_retries;
        let mut remaining_reprices = Self::MAX_INITIAL_REPRICES;
        let mut is_retry = false;
        // Whether a publish of this blob version got no answer. It may then be in a mempool,
        // so it is no longer replaced here.
        let mut unanswered = false;
        loop {
            if is_retry {
                self.check_send_continues(send_state)?;
            }
            is_retry = true;
            let result = if is_replacement {
                self.publish_raw_tx(send_state, &prepared.raw_tx, prepared.tx_hash, &mut None).await
            } else {
                self.publish_tx_with_nonce_retry(
                    send_state,
                    &prepared.raw_tx,
                    prepared.tx_hash,
                    nonce_lease,
                )
                .await
            };
            if !candidate.is_blob() {
                match result {
                    Ok(_) | Err(TxManagerError::NoAnswer) => return Ok(prepared),
                    Err(TxManagerError::ReplacementUnderpriced) if reprices => {
                        if remaining_reprices == 0 {
                            self.metrics
                                .record_pending_tx_replacement(PendingTxReplacement::Exhausted);
                            return Err(TxManagerError::ReplacementUnderpriced);
                        }
                        remaining_reprices -= 1;
                        prepared = self
                            .reprice_pending_replacement(candidate, send_state, &prepared)
                            .await?;
                        continue;
                    }
                    Err(error) => return Err(error),
                }
            }
            match result {
                Ok(_) => {}
                Err(error) if !unanswered && error.is_fee_rejection() => {
                    info!(error = %error, "blob transaction refused for its fees, replacing it");
                    prepared = self.replace_blob_tx(candidate, &prepared).await?;
                    record_blob_replacement = true;
                    continue;
                }
                Err(error @ (TxManagerError::Rpc(_) | TxManagerError::NoAnswer))
                    if remaining_retries > 0 =>
                {
                    unanswered |= error == TxManagerError::NoAnswer;
                    remaining_retries -= 1;
                    warn!(
                        error = %error,
                        delay = ?self.config.publish_retry_delay,
                        "resending the same blob transaction",
                    );
                    self.runtime.sleep(self.config.publish_retry_delay).await;
                    continue;
                }
                Err(error) if unanswered || error == TxManagerError::NoAnswer => {
                    warn!(
                        error = %error,
                        tx_hash = %prepared.tx_hash,
                        "following a blob transaction whose publication got no answer",
                    );
                }
                Err(error) => return Err(error),
            }
            if record_blob_replacement {
                self.blob_fee_policy
                    .record_replacement(prepared.gas_tip_cap, candidate.blobs.len() as u128);
            }
            return Ok(prepared);
        }
    }

    /// Signs the replacement of `refused`, the first version of the regular transaction
    /// `candidate` that the node refused as [`TxManagerError::ReplacementUnderpriced`],
    /// after waiting `publish_retry_delay`, with the fees of
    /// [`increase_gas_price`](Self::increase_gas_price) over `refused`.
    ///
    /// Before and after the wait, and during it for [`close`](Self::close), a closed
    /// manager or a critical error of `send_state` ends the send without pricing or
    /// signing a replacement.
    ///
    /// # Errors
    ///
    /// Returns [`TxManagerError::FeeLimitExceeded`], counted as
    /// [`PendingTxReplacement::FeeLimit`], when the bumped fees exceed the fee ceiling,
    /// which is that of [`FeeCalculator::check_hard_limit`] with
    /// [`NonceMode::ReplacePending`]; the error that ends the send; or the error of the
    /// preparation. A signed replacement is counted as
    /// [`PendingTxReplacement::Repriced`].
    async fn reprice_pending_replacement(
        &self,
        candidate: &TxCandidate,
        send_state: &SendState,
        refused: &PreparedTx,
    ) -> TxManagerResult<PreparedTx> {
        self.check_send_continues(send_state)?;
        info!(
            delay = ?self.config.publish_retry_delay,
            "transaction underpriced for the one pending at its nonce, raising its fees",
        );
        tokio::select! {
            () = self.runtime.sleep(self.config.publish_retry_delay) => {}
            () = self.closed.cancelled() => return Err(TxManagerError::ChannelClosed),
        }
        self.check_send_continues(send_state)?;
        let bumped = self
            .increase_gas_price(refused.gas_tip_cap, refused.gas_fee_cap)
            .await
            .inspect_err(|error| {
                if matches!(error, TxManagerError::FeeLimitExceeded { .. }) {
                    self.metrics.record_pending_tx_replacement(PendingTxReplacement::FeeLimit);
                }
            })?;
        // The gas limit of `refused`, estimated for this candidate, holds; estimating gas
        // again would revert once the pending transaction is mined, which the node
        // reports as a too-low nonce instead.
        let prepared = self.replace_regular_tx(candidate, refused, &bumped, true).await?;
        self.metrics.record_pending_tx_replacement(PendingTxReplacement::Repriced);
        Ok(prepared)
    }

    /// Returns the error that ends a send before its next publish attempt: the manager
    /// was closed, or `send_state` reports a critical error, such as an expired mempool
    /// deadline.
    fn check_send_continues(&self, send_state: &SendState) -> TxManagerResult<()> {
        if self.is_closed() {
            return Err(TxManagerError::ChannelClosed);
        }
        send_state.critical_error_at(self.runtime.now()).map_or(Ok(()), Err)
    }

    /// Signs the replacement of `old`, a version of the blob transaction
    /// `candidate`, with the fees of [`BlobFeePolicy::replacement`] as a floor over
    /// the policy's fees at the current L1 prices, the same nonce and a gas limit no
    /// lower than `old`'s.
    ///
    /// # Errors
    ///
    /// Returns [`TxManagerError::FeeLimitExceeded`] when no replacement exists within
    /// the upper bound of the policy, or the error of the preparation.
    async fn replace_blob_tx(
        &self,
        candidate: &TxCandidate,
        old: &PreparedTx,
    ) -> TxManagerResult<PreparedTx> {
        let fees = self.blob_fee_policy.replacement(old, candidate.blobs.len() as u128)?;
        self.prepare_with_initial_caps(
            candidate,
            Some(fees.with_gas_limit_floor(old.gas_limit)),
            None,
            Some(old.nonce),
            old.sidecar.clone(),
            None,
        )
        .await
        .map(|(prepared, _)| prepared)
    }

    /// Signs the replacement of `old`, a version of the regular transaction
    /// `candidate`, with `bumped`, the fees of
    /// [`increase_gas_price`](Self::increase_gas_price) for `old`, as a floor and the
    /// same nonce.
    ///
    /// The bumped fees are passed as overrides to
    /// [`prepare_with_initial_caps`](Self::prepare_with_initial_caps) with their fresh
    /// caps, to avoid a redundant provider round-trip. The nonce of `old` is reused
    /// through `nonce_override` rather than by resetting the nonce manager, which
    /// would corrupt nonces pre-reserved by concurrent `send_async` tasks.
    ///
    /// With `reuse_gas_limit`, the gas limit of `old` is reused without estimating
    /// gas. Otherwise gas is estimated again, with the gas limit of `old` as a floor.
    ///
    /// # Errors
    ///
    /// Returns the error of the preparation.
    async fn replace_regular_tx(
        &self,
        candidate: &TxCandidate,
        old: &PreparedTx,
        bumped: &BumpedFees,
        reuse_gas_limit: bool,
    ) -> TxManagerResult<PreparedTx> {
        self.prepare_with_initial_caps(
            candidate,
            Some(bumped.to_fee_override(old.gas_limit)),
            Some(bumped.caps),
            Some(old.nonce),
            None,
            reuse_gas_limit.then_some(old.gas_limit),
        )
        .await
        .map(|(prepared, _)| prepared)
    }

    /// Publishes the initial transaction, retrying a transient nonce gap.
    ///
    /// Concurrent sends reserve nonces in order but may reach different RPC
    /// backends out of order. Retrying the same signed transaction lets the
    /// lower nonce propagate without serializing receipt confirmation or fee
    /// bumping.
    async fn publish_tx_with_nonce_retry(
        &self,
        send_state: &SendState,
        raw_tx: &Bytes,
        local_tx_hash: B256,
        nonce_lease: &mut Option<NonceLease>,
    ) -> TxManagerResult<B256> {
        let mut remaining_retries = self.config.publish_max_retries;
        let mut is_retry = false;
        loop {
            if self.is_closed() {
                return Err(TxManagerError::ChannelClosed);
            }
            if is_retry && let Some(err) = send_state.critical_error_at(self.runtime.now()) {
                return Err(err);
            }

            match self.publish_raw_tx(send_state, raw_tx, local_tx_hash, nonce_lease).await {
                Ok(tx_hash) => return Ok(tx_hash),
                Err(TxManagerError::NonceTooHigh) if remaining_retries > 0 => {
                    remaining_retries -= 1;
                    if let Some(err) = send_state.critical_error_at(self.runtime.now()) {
                        return Err(err);
                    }
                    warn!(
                        error = %TxManagerError::NonceTooHigh,
                        delay = ?self.config.publish_retry_delay,
                        "retrying initial transaction publication"
                    );
                    self.runtime.sleep(self.config.publish_retry_delay).await;
                    is_retry = true;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Broadcasts a raw transaction to the network.
    ///
    /// On success or [`TxManagerError::AlreadyKnown`], records a publish on the
    /// [`SendState`] and returns the locally computed transaction hash so callers do
    /// not need to special-case an already-known mempool entry. Other JSON-RPC error
    /// answers are forwarded to [`SendState::process_send_error`] for state tracking.
    ///
    /// A publish that gets no JSON-RPC answer (see [`TxManagerError::NoAnswer`]) may
    /// still have reached the node, so it is recorded as a publish too, which keeps the
    /// nonce of the send from being reused.
    ///
    /// The returned hash never comes from the RPC. It is the decoded envelope's
    /// [`TxEnvelope::tx_hash`], which excludes any EIP-4844 blob sidecar. If `raw_tx`
    /// does not decode as a known envelope, it falls back to `keccak256(raw_tx)`, the
    /// EIP-2718 hash of any typed transaction whose network encoding equals its
    /// consensus encoding; a well-formed RPC hash is not preferred, because the RPC
    /// reply is advisory. A different or undecodable hash in a valid JSON-RPC success
    /// response only logs a warning; only a transport failure, a timeout, an invalid
    /// response envelope, or a JSON-RPC error response is a publication error.
    ///
    /// # Cancellation safety
    ///
    /// Dropping this future while `eth_sendRawTransaction` is in flight calls
    /// [`SendState::record_publish`] so callers do not reuse a nonce whose
    /// broadcast may already have reached the node.
    ///
    /// # Errors
    ///
    /// Returns [`TxManagerError::NoAnswer`] when the publish timed out or failed in
    /// transport after the request may have reached the node (see
    /// [`RpcErrorClassifier::is_unanswered`]), and the classified error on any other
    /// publication failure.
    pub async fn publish_tx(
        &self,
        send_state: &SendState,
        raw_tx: &Bytes,
    ) -> TxManagerResult<B256> {
        let local_tx_hash = match TxEnvelope::decode_2718_exact(raw_tx) {
            Ok(envelope) => *envelope.tx_hash(),
            Err(error) => {
                // Unknown transaction types must not turn a successful broadcast into an error.
                warn!(%error, "could not decode transaction, hashing raw bytes as a fallback");
                keccak256(raw_tx)
            }
        };
        self.publish_raw_tx(send_state, raw_tx, local_tx_hash, &mut None).await
    }

    /// Broadcasts `raw_tx` using its precomputed `local_tx_hash`.
    ///
    /// Shared implementation of [`publish_tx`](Self::publish_tx) and internal callers
    /// that already hold [`PreparedTx::tx_hash`], avoiding redundant EIP-2718 decoding
    /// of multi-megabyte blob sidecars on publish and retry paths.
    ///
    /// `nonce_lease` is the unpublished [`NonceLease`] of the send, if it still holds
    /// one. It is taken for the broadcast and handed back only after a definitive
    /// rejection that leaves the nonce unoccupied.
    async fn publish_raw_tx(
        &self,
        send_state: &SendState,
        raw_tx: &Bytes,
        local_tx_hash: B256,
        nonce_lease: &mut Option<NonceLease>,
    ) -> TxManagerResult<B256> {
        // Take the lease before awaiting `eth_sendRawTransaction` so dropping
        // this future mid-flight commits the nonce and marks `has_published`.
        let publish_guard = PublishGuard::new(send_state, nonce_lease.take());
        // Decode the result separately so invalid response envelopes remain publication errors.
        let result = RuntimeTimeout::run(
            &self.runtime,
            self.config.network_timeout,
            self.provider
                .client()
                .request::<_, serde_json::Value>("eth_sendRawTransaction", (raw_tx,)),
        )
        .await;

        match result {
            Ok(Ok(response)) => {
                publish_guard.commit_published();
                match serde_json::from_value::<B256>(response) {
                    Ok(rpc_tx_hash) if rpc_tx_hash != local_tx_hash => {
                        warn!(
                            local_tx_hash = %local_tx_hash,
                            rpc_tx_hash = %rpc_tx_hash,
                            "RPC returned a different transaction hash, using locally computed hash"
                        );
                    }
                    Err(_) => {
                        warn!(
                            local_tx_hash = %local_tx_hash,
                            "RPC returned an undecodable transaction hash, treating publication as successful"
                        );
                    }
                    Ok(_) => {}
                }
                info!(tx_hash = %local_tx_hash, "transaction published");
                return Ok(local_tx_hash);
            }
            Ok(Err(e)) if RpcErrorClassifier::is_unanswered(&e) => {
                self.metrics.record_rpc_error();
            }
            Ok(Err(e)) => {
                let classified = self.classify_and_record_rpc(&e);
                // AlreadyKnown means this exact signed transaction is already in the
                // mempool (on an initial send or a resubmission). Treat it as published
                // under its own hash so the send tracks it and never recycles its nonce.
                if classified.is_already_known() {
                    publish_guard.commit_published();
                    info!(tx_hash = %local_tx_hash, "transaction already known in mempool, treating as success");
                    return Ok(local_tx_hash);
                }

                send_state.process_send_error(&classified);
                // Restore the lease only when the rejection proves the nonce is neither
                // already on chain (`NonceTooLow`) nor already occupied in the mempool
                // (`ReplacementUnderpriced`). `AlreadyKnown` was handled above.
                if classified.implies_nonce_occupied() {
                    publish_guard.commit_lease();
                } else {
                    publish_guard.restore(nonce_lease);
                }
                if classified.is_rpc_error() {
                    self.metrics.record_publish_error();
                }

                if classified.is_retryable() {
                    warn!(error = %classified, "publish failed, will retry");
                } else if matches!(classified, TxManagerError::ExecutionReverted { .. }) {
                    error!(error = %classified, "transaction execution reverted");
                } else if matches!(classified, TxManagerError::NonceTooLow)
                    && send_state.has_published()
                {
                    warn!(error = %classified, "nonce too low, a published version may be mined");
                } else {
                    error!(error = %classified, "publish failed with non-retryable error");
                }

                return Err(classified);
            }
            Err(_) => {
                self.metrics.record_rpc_error();
            }
        }

        // Without an answer, the node may have received the transaction. Its nonce
        // must stay with this send, which may still see it mined.
        publish_guard.commit_published();
        self.metrics.record_publish_error();
        warn!(tx_hash = %local_tx_hash, "publish got no answer, the transaction may have reached the node");
        Err(TxManagerError::NoAnswer)
    }

    /// Spawns a background task that polls for a transaction receipt and
    /// sends it through the provided channel once confirmed.
    ///
    /// The task delegates to [`wait_mined`](Self::wait_mined), which polls
    /// internally until the transaction is confirmed or the manager shuts down.
    ///
    /// Returns the [`JoinHandle`](tokio::task::JoinHandle) of the spawned
    /// task so callers can await its completion if needed.
    ///
    /// # Task accumulation
    ///
    /// Each fee bump spawns a new polling task for the replacement tx hash
    /// without cancelling the previous one. This is intentional: any
    /// previously-published variant may still confirm (the original or an
    /// earlier bump), and we want to detect whichever is mined first.
    /// Accumulated tasks are bounded by three mechanisms:
    /// - The `closed` flag causes all pollers to exit on shutdown.
    /// - Each poller exits once it delivers a receipt through the mpsc
    ///   channel, or as soon as the receiver is dropped because the send
    ///   loop returned or was cancelled.
    /// - Polling frequency is governed by `receipt_query_interval`, so
    ///   RPC load is proportional to `bump_count × 1/interval`.
    pub fn wait_for_tx(
        send_state: Arc<SendState>,
        provider: P,
        tx_hash: B256,
        config: TxManagerConfig,
        receipt_tx: mpsc::Sender<TransactionReceipt>,
        closed: CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            debug!(tx_hash = %tx_hash, "starting receipt polling");

            // Stop polling once the receiver is dropped. Nobody can consume the receipt then.
            let polling = Self::wait_mined(&send_state, &provider, tx_hash, &config, &closed);
            let receipt = tokio::select! {
                biased;
                () = receipt_tx.closed() => None,
                receipt = polling => receipt,
            };
            if let Some(receipt) = receipt {
                // Best-effort send — if the receiver is dropped, the
                // send loop has already exited (e.g., another tx confirmed).
                let _ = receipt_tx.send(receipt).await;
            }

            debug!(tx_hash = %tx_hash, "receipt polling ended");
        })
    }

    /// Spawns a task on the configured runtime that polls the receipt of one published
    /// version of the transaction.
    ///
    /// The task runs until the version is confirmed, the send ends or the manager shuts
    /// down.
    fn spawn_wait_for_tx(
        &self,
        send_state: Arc<SendState>,
        tx_hash: B256,
        receipt_tx: mpsc::Sender<ConfirmedTx>,
    ) {
        let manager = self.clone();
        self.runtime.spawn(async move {
            debug!(tx_hash = %tx_hash, "starting receipt polling");

            // Stop polling once the receiver is dropped. Nobody can consume the receipt then.
            let confirmed = tokio::select! {
                biased;
                () = receipt_tx.closed() => None,
                confirmed = Self::wait_mined_using_runtime(&manager.runtime, &send_state, &manager.provider, tx_hash, &manager.config, &manager.closed) => confirmed,
            };
            if let Some(confirmed) = confirmed {
                let _ = receipt_tx.send(confirmed).await;
            }

            debug!(tx_hash = %tx_hash, "receipt polling ended");
        });
    }

    /// Polls for a transaction receipt at `receipt_query_interval` until
    /// the transaction is mined and confirmed to the required depth.
    ///
    /// Returns `Some(receipt)` when the transaction reaches
    /// `num_confirmations` depth, or `None` if the manager is closed. Callers
    /// that need a bound wrap it in a timeout.
    pub async fn wait_mined(
        send_state: &SendState,
        provider: &P,
        tx_hash: B256,
        config: &TxManagerConfig,
        closed: &CancellationToken,
    ) -> Option<TransactionReceipt> {
        Self::wait_mined_using_runtime(
            &TokioRuntime::new(),
            send_state,
            provider,
            tx_hash,
            config,
            closed,
        )
        .await
        .map(|confirmed| confirmed.receipt)
    }

    /// Runtime-backed implementation of [`wait_mined`](Self::wait_mined).
    async fn wait_mined_using_runtime<Rt>(
        runtime: &Rt,
        send_state: &SendState,
        provider: &P,
        tx_hash: B256,
        config: &TxManagerConfig,
        closed: &CancellationToken,
    ) -> Option<ConfirmedTx>
    where
        Rt: Runtime,
    {
        let mut poll_immediately = true;

        loop {
            if poll_immediately {
                poll_immediately = false;
            } else {
                // Keep the previous MissedTickBehavior::Delay semantics:
                // slow receipt queries do not accumulate immediate catch-up ticks.
                runtime.sleep(config.receipt_query_interval).await;
            }

            match Self::query_receipt_using_runtime(
                runtime,
                send_state,
                provider,
                tx_hash,
                config.num_confirmations,
                config.network_timeout,
            )
            .await
            {
                Ok(Some(confirmed)) => return Some(confirmed),
                Ok(None) => {
                    // Not yet confirmed — continue polling.
                }
                Err(e) => {
                    warn!(tx_hash = %tx_hash, error = %e, "receipt query failed");
                }
            }

            // Check shutdown state each iteration to support cancellation.
            if closed.is_cancelled() {
                debug!(tx_hash = %tx_hash, "manager closed, stopping receipt polling");
                return None;
            }
        }
    }

    /// Performs a single receipt check for the given transaction hash.
    ///
    /// - If no receipt is found, calls [`SendState::tx_not_mined`] (reorg
    ///   detection) and returns `Ok(None)`.
    /// - If a receipt is found, calls [`SendState::tx_mined`] and checks
    ///   confirmation depth via the formula:
    ///   `tx_block + num_confirmations <= tip_height + 1`.
    /// - Returns `Ok(Some(receipt))` when sufficiently confirmed, or
    ///   `Ok(None)` when the receipt exists but needs more confirmations.
    ///
    /// # Errors
    ///
    /// Returns [`TxManagerError::Rpc`] if provider calls fail.
    pub async fn query_receipt(
        send_state: &SendState,
        provider: &P,
        tx_hash: B256,
        num_confirmations: u64,
        network_timeout: Duration,
    ) -> TxManagerResult<Option<TransactionReceipt>> {
        Self::query_receipt_using_runtime(
            &TokioRuntime::new(),
            send_state,
            provider,
            tx_hash,
            num_confirmations,
            network_timeout,
        )
        .await
        .map(|confirmed| confirmed.map(|confirmed| confirmed.receipt))
    }

    /// Runtime-backed implementation of [`query_receipt`](Self::query_receipt).
    async fn query_receipt_using_runtime<Rt>(
        runtime: &Rt,
        send_state: &SendState,
        provider: &P,
        tx_hash: B256,
        num_confirmations: u64,
        network_timeout: Duration,
    ) -> TxManagerResult<Option<ConfirmedTx>>
    where
        Rt: Runtime,
    {
        // Fetch tip and receipt in parallel. The canonical block hash check
        // below ensures the receipt is on the canonical chain, so call order
        // no longer matters for reorg safety.
        let (tip_result, receipt_result) = tokio::join!(
            RuntimeTimeout::run(runtime, network_timeout, provider.get_block_number()),
            RuntimeTimeout::run(
                runtime,
                network_timeout,
                provider.get_transaction_receipt(tx_hash)
            ),
        );

        let tip_height = tip_result
            .map_err(|_| TxManagerError::Rpc("get_block_number timed out".into()))?
            .map_err(|e| RpcErrorClassifier::classify_rpc_error(&e))?;

        let receipt_opt = receipt_result
            .map_err(|_| TxManagerError::Rpc("get_transaction_receipt timed out".into()))?
            .map_err(|e| RpcErrorClassifier::classify_rpc_error(&e))?;

        let receipt = match receipt_opt {
            Some(r) => r,
            None => {
                send_state.tx_not_mined(tx_hash);
                debug!(tx_hash = %tx_hash, "receipt not found, possible reorg");
                return Ok(None);
            }
        };

        let tx_block = match receipt.block_number {
            Some(block) => block,
            None => {
                // Receipt without a block number (e.g., pending) — treat as not yet confirmed.
                send_state.tx_not_mined(tx_hash);
                return Ok(None);
            }
        };

        // Verify the receipt is on the canonical chain by comparing its block
        // hash against the canonical block at the same height.
        let receipt_block_hash = match receipt.block_hash {
            Some(hash) => hash,
            None => {
                send_state.tx_not_mined(tx_hash);
                debug!(tx_hash = %tx_hash, "receipt has no block hash, treating as not mined");
                return Ok(None);
            }
        };

        let canonical_block = RuntimeTimeout::run(
            runtime,
            network_timeout,
            provider.get_block_by_number(BlockNumberOrTag::Number(tx_block)),
        )
        .await
        .map_err(|_| TxManagerError::Rpc("get_block_by_number timed out".into()))?
        .map_err(|e| RpcErrorClassifier::classify_rpc_error(&e))?;

        let Some(block) = canonical_block.filter(|block| block.header.hash == receipt_block_hash)
        else {
            send_state.tx_not_mined(tx_hash);
            debug!(
                tx_hash = %tx_hash,
                tx_block = %tx_block,
                receipt_block_hash = %receipt_block_hash,
                "receipt block hash does not match canonical chain",
            );
            return Ok(None);
        };

        // Receipt is on the canonical chain — record as mined.
        send_state.tx_mined(tx_hash);

        // Check confirmation depth: tx_block + num_confirmations <= tip + 1
        if tx_block.saturating_add(num_confirmations) <= tip_height.saturating_add(1) {
            info!(
                tx_hash = %tx_hash,
                tx_block = %tx_block,
                tip_height = %tip_height,
                num_confirmations = %num_confirmations,
                "transaction confirmed to required depth",
            );
            Ok(Some(ConfirmedTx { receipt, block_timestamp: block.header.timestamp }))
        } else {
            debug!(
                tx_hash = %tx_hash,
                tx_block = %tx_block,
                tip_height = %tip_height,
                num_confirmations = %num_confirmations,
                "waiting for more confirmations",
            );
            Ok(None)
        }
    }
}

impl<P, R> TxManager for SimpleTxManager<P, R>
where
    P: Provider + Clone + Debug + Send + Sync + 'static,
    R: Runtime + Debug,
{
    async fn send(&self, candidate: TxCandidate) -> SendResponse {
        self.send_tx(candidate, None).await
    }

    async fn send_async(&self, candidate: TxCandidate) -> SendHandle {
        let (tx, rx) = oneshot::channel();

        if self.is_closed() {
            let _ = tx.send(Err(TxManagerError::ChannelClosed));
            return SendHandle::new(rx);
        }

        // Reserve nonce BEFORE spawning to guarantee call-order assignment.
        // Two sequential `send_async()` calls will receive monotonically
        // increasing nonces regardless of tokio task scheduling order.
        let nonce = match self.nonce_manager.reserve_nonce().await {
            Ok(n) => Some(n),
            Err(e) => {
                let _ = tx.send(Err(e));
                return SendHandle::new(rx);
            }
        };

        // Clone the manager for the spawned task. The `closed` flag is
        // Arc-wrapped, so the spawned task shares the same shutdown signal
        // as the original manager — calling `close()` on the original will
        // be observed by the background task.
        let manager = self.clone();

        self.runtime.spawn(async move {
            let result = manager.send_tx(candidate, nonce).await;
            let _ = tx.send(result);
        });

        SendHandle::new(rx)
    }

    fn sender_address(&self) -> Address {
        <EthereumWallet as NetworkWallet<Ethereum>>::default_signer_address(&self.wallet)
    }
}

#[cfg(test)]
mod tests {
    //! The receipt-checking provider wraps Alloy's concrete RPC builders, which automock
    //! cannot construct, to reject confirmation under an RPC-supplied hash. The
    //! answer-losing and request-hanging transports fail or stall specific RPC calls between
    //! mocked answers, which the mocked client cannot express.

    use std::{
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        task::Poll,
        time::Duration,
    };

    use alloy_consensus::{
        Eip658Value, Receipt, ReceiptEnvelope, ReceiptWithBloom, SignableTransaction,
        Transaction as _, TxEip1559,
    };
    #[cfg(feature = "kzg")]
    use alloy_consensus::{TxEip4844, TxEip4844WithSidecar};
    use alloy_eips::{BlockNumberOrTag, Decodable2718, Encodable2718, eip4844::Blob};
    use alloy_json_rpc::{RequestPacket, ResponsePacket};
    use alloy_network::EthereumWallet;
    use alloy_node_bindings::Anvil;
    use alloy_primitives::{Address, B256, Bloom, Bytes, TxKind, U256, keccak256};
    use alloy_provider::{Provider, ProviderBuilder, ProviderCall, RootProvider};
    use alloy_rpc_client::RpcClient;
    use alloy_rpc_types_eth::{Block, TransactionReceipt, TransactionRequest};
    use alloy_signer::SignerSync;
    use alloy_signer_local::PrivateKeySigner;
    use alloy_transport::{
        TransportError, TransportErrorKind, TransportFut,
        mock::{Asserter, MockTransport},
    };
    use base_runtime::{
        Clock,
        deterministic::{Config, Context, Runner},
    };
    use mockall::predicate::eq;
    use rstest::rstest;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::mpsc,
    };
    use tokio_util::sync::CancellationToken;
    use tracing::{Event, Level, Subscriber};
    use tracing_subscriber::{
        Layer, Registry,
        layer::{Context as LayerContext, SubscriberExt},
    };

    use super::{PreparedTx, SimpleTxManager, TxEnvelope};
    #[cfg(feature = "kzg")]
    use crate::BlobTxBuilder;
    use crate::{
        BlobFeePolicy, FeeCalculator, GasPriceCaps, NonceManager, NonceMode, NoopTxMetrics,
        PendingTxReplacement, SendOutcome, SendState, TxCandidate, TxManager, TxManagerConfig,
        TxManagerError, metrics::MockTxMetrics,
    };

    async fn setup() -> (SimpleTxManager<RootProvider>, alloy_node_bindings::AnvilInstance) {
        let anvil = Anvil::new().spawn();
        let url = anvil.endpoint_url();
        let provider = RootProvider::new_http(url);
        let signer: PrivateKeySigner = anvil.keys()[0].clone().into();
        let wallet = EthereumWallet::from(signer);
        let chain_id = anvil.chain_id();
        let manager = SimpleTxManager::from_wallet(
            provider,
            wallet,
            TxManagerConfig::default(),
            chain_id,
            Arc::new(NoopTxMetrics),
        )
        .await
        .expect("should create manager");
        (manager, anvil)
    }

    #[rstest]
    #[case::latest_by_default(false, 0)]
    #[case::pending_opt_in(true, 1)]
    #[tokio::test]
    async fn nonce_initialization_block_tag(#[case] pending: bool, #[case] expected_nonce: u64) {
        let anvil = Anvil::new().arg("--no-mining").spawn();
        let provider = RootProvider::new_http(anvil.endpoint_url());
        let signer: PrivateKeySigner = anvil.keys()[0].clone().into();
        let _pending = provider
            .send_transaction(
                TransactionRequest::default()
                    .from(signer.address())
                    .to(Address::with_last_byte(0x42))
                    .value(U256::from(1))
                    .gas_limit(21_000),
            )
            .await
            .expect("transaction should enter the mempool");
        let manager = SimpleTxManager::from_wallet(
            provider,
            EthereumWallet::from(signer),
            TxManagerConfig::default(),
            anvil.chain_id(),
            Arc::new(NoopTxMetrics),
        )
        .await
        .unwrap();
        let manager = if pending { manager.with_pending_nonce() } else { manager };

        assert_eq!(manager.nonce_manager().next_nonce().await.unwrap().nonce(), expected_nonce);
    }

    /// Waits until Anvil's pending block holds a transaction to `to`.
    async fn wait_for_pending_tx_to(provider: &RootProvider, to: Address) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let block = provider
                    .get_block_by_number(BlockNumberOrTag::Pending)
                    .full()
                    .await
                    .expect("should fetch the pending block")
                    .expect("anvil serves a pending block");
                if block.transactions.into_transactions().any(|tx| tx.to() == Some(to)) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the transaction should reach the mempool within 10 s");
    }

    // A send that times out after publishing leaves its transaction pending. The
    // next send must reuse that nonce so it can replace the stuck transaction; a
    // `pending` nonce source would skip past it and queue behind it instead.
    #[rstest]
    #[case::latest_reuses_the_stuck_nonce(false, 0)]
    #[case::pending_queues_behind_it(true, 1)]
    #[tokio::test]
    async fn send_after_a_timed_out_publish_reuses_its_nonce(
        #[case] pending: bool,
        #[case] expected_nonce: u64,
    ) {
        let anvil = Anvil::new().arg("--no-mining").spawn();
        let provider = RootProvider::new_http(anvil.endpoint_url());
        let signer: PrivateKeySigner = anvil.keys()[0].clone().into();
        let config = TxManagerConfig {
            tx_send_timeout: Duration::from_secs(2),
            resubmission_timeout: Duration::from_secs(60),
            ..TxManagerConfig::default()
        };
        let manager = SimpleTxManager::from_wallet(
            provider.clone(),
            EthereumWallet::from(signer.clone()),
            config,
            anvil.chain_id(),
            Arc::new(NoopTxMetrics),
        )
        .await
        .unwrap();
        let manager = if pending { manager.with_pending_nonce() } else { manager };

        let candidate = TxCandidate {
            to: Some(Address::with_last_byte(0x42)),
            value: U256::from(1),
            gas_limit: 21_000,
            ..Default::default()
        };
        let error = manager.send(candidate).await.unwrap_err();
        assert!(matches!(error, TxManagerError::SendTimeout), "{error:?}");
        assert_eq!(
            provider.get_transaction_count(signer.address()).pending().await.unwrap(),
            1,
            "the timed-out transaction must still be pending"
        );

        assert_eq!(manager.nonce_manager().next_nonce().await.unwrap().nonce(), expected_nonce);
    }

    // The next send reuses the nonce of a timed-out transaction still pending at the same
    // fees. With `NonceMode::ReplacePending` it signs its first version over the recorded
    // fees of the stuck transaction and replaces it, which then never lands. Without it,
    // the node refuses the send as underpriced and the refusal is returned as before.
    #[rstest]
    #[case::opted_in(true)]
    #[case::default(false)]
    #[tokio::test]
    async fn a_send_replaces_a_timed_out_transaction_pending_at_its_nonce(
        #[case] replaces_pending_tx: bool,
    ) {
        let anvil = Anvil::new().arg("--no-mining").spawn();
        let provider = RootProvider::new_http(anvil.endpoint_url());
        let signer: PrivateKeySigner = anvil.keys()[0].clone().into();
        let config = TxManagerConfig {
            num_confirmations: 1,
            tx_send_timeout: Duration::from_secs(2),
            resubmission_timeout: Duration::from_secs(60),
            receipt_query_interval: Duration::from_millis(100),
            ..TxManagerConfig::default()
        };
        let manager = SimpleTxManager::from_wallet(
            provider.clone(),
            EthereumWallet::from(signer.clone()),
            config,
            anvil.chain_id(),
            Arc::new(NoopTxMetrics),
        )
        .await
        .unwrap();
        let manager = if replaces_pending_tx {
            manager.with_nonce_mode(NonceMode::ReplacePending)
        } else {
            manager
        };
        let candidate = |to: u8| TxCandidate {
            to: Some(Address::with_last_byte(to)),
            value: U256::from(1),
            gas_limit: 21_000,
            ..Default::default()
        };

        let error = manager.send(candidate(0x42)).await.unwrap_err();
        assert!(matches!(error, TxManagerError::SendTimeout), "{error:?}");
        if !replaces_pending_tx {
            let error = manager.send(candidate(0x43)).await.unwrap_err();
            assert_eq!(error, TxManagerError::ReplacementUnderpriced);
            return;
        }

        let replacement = tokio::spawn({
            let manager = manager.clone();
            async move { manager.send(candidate(0x43)).await }
        });
        // Mine only once the replacement is in the mempool.
        wait_for_pending_tx_to(&provider, Address::with_last_byte(0x43)).await;
        provider.raw_request::<_, String>("evm_mine".into(), ()).await.unwrap();

        let receipt = replacement.await.unwrap().expect("the replacement must confirm");
        assert!(receipt.status());
        assert_eq!(receipt.to, Some(Address::with_last_byte(0x43)));
        let landed = provider.get_transaction_by_hash(receipt.transaction_hash).await.unwrap();
        assert_eq!(landed.unwrap().nonce(), 0, "the replacement must take the stuck nonce");
        assert_eq!(
            provider.get_transaction_count(signer.address()).pending().await.unwrap(),
            1,
            "the stuck transaction must be gone from the mempool"
        );
    }

    // A send through a clone with a short deadline times out and leaves its transaction
    // pending; the next send through the original manager reuses that nonce and replaces
    // it in its first publish, from the version the clone recorded.
    #[tokio::test]
    async fn a_timed_out_clone_leaves_its_nonce_to_the_original_manager() {
        let anvil = Anvil::new().arg("--no-mining").spawn();
        let provider = RootProvider::new_http(anvil.endpoint_url());
        let signer: PrivateKeySigner = anvil.keys()[0].clone().into();
        let config = TxManagerConfig {
            num_confirmations: 1,
            tx_send_timeout: Duration::from_secs(600),
            resubmission_timeout: Duration::from_secs(60),
            receipt_query_interval: Duration::from_millis(100),
            ..TxManagerConfig::default()
        };
        let manager = SimpleTxManager::from_wallet(
            provider.clone(),
            EthereumWallet::from(signer.clone()),
            config,
            anvil.chain_id(),
            Arc::new(NoopTxMetrics),
        )
        .await
        .unwrap()
        .with_nonce_mode(NonceMode::ReplacePending);
        let mut short = manager.clone();
        short.config.tx_send_timeout = Duration::from_secs(2);
        let candidate = |to: u8| TxCandidate {
            to: Some(Address::with_last_byte(to)),
            value: U256::from(1),
            gas_limit: 21_000,
            ..Default::default()
        };

        let started = std::time::Instant::now();
        let error = short.send(candidate(0x42)).await.unwrap_err();
        assert!(matches!(error, TxManagerError::SendTimeout), "{error:?}");
        assert!(started.elapsed() < Duration::from_secs(30), "the clone's deadline must apply");
        assert_eq!(
            provider.get_transaction_count(signer.address()).pending().await.unwrap(),
            1,
            "the timed-out transaction must still be pending"
        );

        let next = tokio::spawn({
            let manager = manager.clone();
            async move { manager.send(candidate(0x43)).await }
        });
        wait_for_pending_tx_to(&provider, Address::with_last_byte(0x43)).await;
        provider.raw_request::<_, String>("evm_mine".into(), ()).await.unwrap();

        let receipt = next.await.unwrap().expect("the original manager's send must confirm");
        assert_eq!(receipt.to, Some(Address::with_last_byte(0x43)));
        let landed = provider.get_transaction_by_hash(receipt.transaction_hash).await.unwrap();
        assert_eq!(landed.unwrap().nonce(), 0, "the original must reuse the clone's nonce");
    }

    #[derive(Debug, Clone)]
    struct ReceiptHashProvider {
        inner: RootProvider,
        local_tx_hash: B256,
    }

    impl Provider for ReceiptHashProvider {
        fn root(&self) -> &RootProvider {
            &self.inner
        }

        fn get_transaction_receipt(
            &self,
            hash: B256,
        ) -> ProviderCall<(B256,), Option<TransactionReceipt>> {
            assert_eq!(hash, self.local_tx_hash, "receipt polling must use the local hash");
            self.inner.get_transaction_receipt(hash)
        }
    }

    fn signed_eip1559() -> TxEnvelope {
        let tx = TxEip1559 {
            chain_id: 1,
            gas_limit: 21_000,
            max_fee_per_gas: 2_000_000_000,
            max_priority_fee_per_gas: 1_000_000_000,
            to: TxKind::Call(Address::with_last_byte(0x42)),
            ..Default::default()
        };
        let signature = PrivateKeySigner::random().sign_hash_sync(&tx.signature_hash()).unwrap();
        tx.into_signed(signature).into()
    }

    #[tokio::test]
    async fn publish_tx_confirms_local_hash_when_rpc_hash_differs() {
        let envelope = signed_eip1559();
        let raw_tx = envelope.encoded_2718().into();
        let local_tx_hash = *envelope.tx_hash();
        let rpc_tx_hash = B256::with_last_byte(0x42);
        let (receipt, block) = mined_receipt(local_tx_hash, 10);
        let asserter = Asserter::new();
        asserter.push_success(&1u64);
        asserter.push_success(&rpc_tx_hash);
        asserter.push_success(&10u64);
        asserter.push_success(&Some(&receipt));
        asserter.push_success(&Some(&block));
        let provider = ReceiptHashProvider {
            inner: ProviderBuilder::default().connect_mocked_client(asserter),
            local_tx_hash,
        };
        let manager = SimpleTxManager::from_wallet(
            provider,
            EthereumWallet::from(PrivateKeySigner::random()),
            TxManagerConfig { num_confirmations: 1, ..TxManagerConfig::default() },
            1,
            Arc::new(NoopTxMetrics),
        )
        .await
        .expect("should construct manager");
        let send_state = SendState::new(3).expect("should construct send state");

        let tx_hash = manager
            .publish_tx(&send_state, &raw_tx)
            .await
            .expect("an unexpected RPC hash must not fail publication");
        let confirmed = tokio::time::timeout(
            Duration::from_secs(1),
            SimpleTxManager::<ReceiptHashProvider>::wait_mined(
                &send_state,
                manager.provider(),
                tx_hash,
                manager.config(),
                &CancellationToken::new(),
            ),
        )
        .await
        .expect("local transaction should confirm")
        .expect("should return a confirmed receipt");

        assert_eq!(tx_hash, local_tx_hash);
        assert_eq!(confirmed.transaction_hash, local_tx_hash);
        assert_ne!(confirmed.transaction_hash, rpc_tx_hash);
        assert!(send_state.has_published());
    }

    #[tokio::test]
    async fn publish_tx_succeeds_when_rpc_hash_is_undecodable() {
        let envelope = signed_eip1559();
        let raw_tx = envelope.encoded_2718().into();
        let asserter = Asserter::new();
        asserter.push_success(&1u64);
        asserter.push_success(&"0xnot-a-hash");
        let provider = ProviderBuilder::new().connect_mocked_client(asserter);
        let manager = SimpleTxManager::from_wallet(
            provider,
            EthereumWallet::from(PrivateKeySigner::random()),
            TxManagerConfig::default(),
            1,
            Arc::new(NoopTxMetrics),
        )
        .await
        .expect("should construct manager");
        let send_state = SendState::new(3).expect("should construct send state");

        let tx_hash = manager
            .publish_tx(&send_state, &raw_tx)
            .await
            .expect("an undecodable RPC hash must not fail publication");

        assert_eq!(tx_hash, *envelope.tx_hash());
        assert!(send_state.has_published());
    }

    #[cfg(feature = "kzg")]
    #[rstest]
    #[case::canonical_rpc_hash(false)]
    #[case::mismatched_rpc_hash(true)]
    #[tokio::test]
    async fn publish_tx_tracks_blob_hash_without_sidecar(#[case] mismatched_rpc_hash: bool) {
        let sidecar = BlobTxBuilder::build_sidecar(&[Box::<Blob>::default()]).unwrap();
        let tx = TxEip4844 {
            chain_id: 1,
            gas_limit: 21_000,
            max_fee_per_gas: 2_000_000_000,
            max_priority_fee_per_gas: 1_000_000_000,
            max_fee_per_blob_gas: 1_000_000_000,
            to: Address::with_last_byte(0x42),
            blob_versioned_hashes: sidecar.versioned_hashes().collect(),
            ..Default::default()
        };
        let signature = PrivateKeySigner::random().sign_hash_sync(&tx.signature_hash()).unwrap();
        let tx: TxEip4844WithSidecar =
            TxEip4844WithSidecar::from_tx_and_sidecar(tx, sidecar.into());
        let envelope: TxEnvelope = tx.into_signed(signature).into();
        let raw_tx = Bytes::from(envelope.encoded_2718());
        let canonical_hash = *envelope.tx_hash();
        assert_ne!(canonical_hash, keccak256(&raw_tx));
        let rpc_hash =
            if mismatched_rpc_hash { B256::with_last_byte(0x42) } else { canonical_hash };
        let asserter = Asserter::new();
        asserter.push_success(&1u64);
        asserter.push_success(&rpc_hash);
        let manager = SimpleTxManager::from_wallet(
            ProviderBuilder::new().connect_mocked_client(asserter),
            EthereumWallet::from(PrivateKeySigner::random()),
            TxManagerConfig::default(),
            1,
            Arc::new(NoopTxMetrics),
        )
        .await
        .unwrap();
        let send_state = SendState::new(3).unwrap();

        let tracked_hash = manager.publish_tx(&send_state, &raw_tx).await.unwrap();

        assert_eq!(tracked_hash, canonical_hash);
        assert!(send_state.has_published());
    }

    #[tokio::test]
    async fn publish_tx_does_not_fail_for_an_unknown_transaction_type() {
        let raw_tx = Bytes::from_static(&[0x7f]);
        let expected_hash = keccak256(&raw_tx);
        let asserter = Asserter::new();
        asserter.push_success(&1u64);
        asserter.push_success(&expected_hash);
        let manager = SimpleTxManager::from_wallet(
            ProviderBuilder::new().connect_mocked_client(asserter),
            EthereumWallet::from(PrivateKeySigner::random()),
            TxManagerConfig::default(),
            1,
            Arc::new(NoopTxMetrics),
        )
        .await
        .unwrap();
        let send_state = SendState::new(3).unwrap();

        assert_eq!(manager.publish_tx(&send_state, &raw_tx).await.unwrap(), expected_hash);
        assert!(send_state.has_published());
    }

    #[rstest]
    #[case::initial_publish(false)]
    #[case::after_prior_publish(true)]
    #[tokio::test]
    async fn publish_tx_already_known_returns_local_tx_hash(#[case] already_published: bool) {
        let envelope = signed_eip1559();
        let raw_tx = envelope.encoded_2718().into();
        let local_tx_hash = *envelope.tx_hash();
        let asserter = Asserter::new();
        asserter.push_success(&1u64);
        asserter.push_failure_msg("already known");
        let manager = SimpleTxManager::from_wallet(
            ProviderBuilder::new().connect_mocked_client(asserter),
            EthereumWallet::from(PrivateKeySigner::random()),
            TxManagerConfig::default(),
            1,
            Arc::new(NoopTxMetrics),
        )
        .await
        .expect("should construct manager");
        let send_state = SendState::new(3).expect("should construct send state");
        if already_published {
            send_state.record_publish();
        }

        let tx_hash = manager
            .publish_tx(&send_state, &raw_tx)
            .await
            .expect("already known must be treated as published");

        assert_eq!(tx_hash, local_tx_hash);
        assert!(send_state.has_published());
    }

    /// JSON-RPC answer to the chain ID query made when a manager is built.
    const CHAIN_ID_RESPONSE: &str = r#"{"jsonrpc":"2.0","id":0,"result":"0x1"}"#;

    /// Reads one HTTP request with a JSON body from `stream`.
    async fn read_http_request(stream: &mut TcpStream) {
        let mut request = Vec::with_capacity(1024);
        loop {
            assert_ne!(stream.read_buf(&mut request).await.unwrap(), 0);
            if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n")
                && serde_json::from_slice::<serde_json::Value>(&request[end + 4..]).is_ok()
            {
                return;
            }
        }
    }

    /// Writes an HTTP response with `status` and `body` to `stream`.
    async fn write_http_response(stream: &mut TcpStream, status: &str, body: &str) {
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
    }

    #[rstest]
    #[case::html("<html>rate limited</html>")]
    #[case::empty("")]
    #[case::non_rpc_json(r#"{"message":"rate limited"}"#)]
    #[tokio::test]
    async fn publish_tx_rejects_invalid_response_envelopes(#[case] body: &'static str) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap()).parse().unwrap();
        let server = tokio::spawn(async move {
            tokio::time::timeout(Duration::from_secs(5), async move {
                for body in [CHAIN_ID_RESPONSE, body] {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    read_http_request(&mut stream).await;
                    write_http_response(&mut stream, "200 OK", body).await;
                }
            })
            .await
            .expect("HTTP server should finish");
        });
        let manager = SimpleTxManager::from_wallet(
            RootProvider::new_http(url),
            EthereumWallet::from(PrivateKeySigner::random()),
            TxManagerConfig { network_timeout: Duration::from_secs(1), ..Default::default() },
            1,
            Arc::new(NoopTxMetrics),
        )
        .await
        .unwrap();
        let send_state = SendState::new(3).unwrap();
        send_state.set_runtime_mempool_deadline(Duration::from_secs(1));

        let result = manager.publish_tx(&send_state, &signed_eip1559().encoded_2718().into()).await;

        assert_eq!(result, Err(TxManagerError::Rpc("transport request failed".into())));
        assert!(!send_state.has_published());
        assert_eq!(
            send_state.critical_error_at(Duration::from_secs(1)),
            Some(TxManagerError::MempoolDeadlineExpired)
        );
        server.await.unwrap();
    }

    /// How the HTTP server of [`publish_tx_without_a_json_rpc_answer`] treats the publish.
    #[derive(Debug, Clone, Copy)]
    enum PublishFate {
        /// The server reads the request and closes the connection.
        ConnectionClosed,
        /// The server reads the request and never answers.
        NeverAnswered,
        /// The server answers with this HTTP status and no JSON-RPC body.
        Status(&'static str),
        /// The server stops listening, so the connection is refused.
        ConnectionRefused,
    }

    /// A publish without a JSON-RPC answer that may have reached the node, because the
    /// connection closed, the network timeout expired or a gateway lost the answer, is
    /// recorded as a publish, so the send keeps its nonce and the mempool deadline no
    /// longer applies. A refused connection or an HTTP refusal never reached the node: it
    /// is a plain RPC error.
    #[rstest]
    #[case::connection_closed(PublishFate::ConnectionClosed, true)]
    #[case::timed_out(PublishFate::NeverAnswered, true)]
    #[case::gateway_timeout(PublishFate::Status("504 Gateway Timeout"), true)]
    #[case::unavailable(PublishFate::Status("503 Service Unavailable"), false)]
    #[case::connection_refused(PublishFate::ConnectionRefused, false)]
    #[tokio::test]
    async fn publish_tx_without_a_json_rpc_answer(
        #[case] fate: PublishFate,
        #[case] may_have_reached_the_node: bool,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap()).parse().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_http_request(&mut stream).await;
            write_http_response(&mut stream, "200 OK", CHAIN_ID_RESPONSE).await;
            if matches!(fate, PublishFate::ConnectionRefused) {
                return;
            }
            let (mut stream, _) = listener.accept().await.unwrap();
            read_http_request(&mut stream).await;
            match fate {
                PublishFate::NeverAnswered => std::future::pending::<()>().await,
                PublishFate::Status(status) => write_http_response(&mut stream, status, "").await,
                PublishFate::ConnectionClosed | PublishFate::ConnectionRefused => {}
            }
        });
        let manager = SimpleTxManager::from_wallet(
            RootProvider::new_http(url),
            EthereumWallet::from(PrivateKeySigner::random()),
            TxManagerConfig { network_timeout: Duration::from_millis(500), ..Default::default() },
            1,
            Arc::new(NoopTxMetrics),
        )
        .await
        .unwrap();
        let send_state = SendState::new(3).unwrap();
        send_state.set_runtime_mempool_deadline(Duration::from_secs(1));

        let result = manager.publish_tx(&send_state, &signed_eip1559().encoded_2718().into()).await;

        server.abort();
        if may_have_reached_the_node {
            assert_eq!(result, Err(TxManagerError::NoAnswer));
            assert!(send_state.has_published());
            assert_eq!(send_state.critical_error_at(Duration::from_secs(1)), None);
        } else {
            assert_eq!(result, Err(TxManagerError::Rpc("transport request failed".into())));
            assert!(!send_state.has_published());
            assert_eq!(
                send_state.critical_error_at(Duration::from_secs(1)),
                Some(TxManagerError::MempoolDeadlineExpired)
            );
        }
    }

    #[tokio::test]
    async fn publish_tx_retries_nonce_too_high() {
        let asserter = Asserter::new();
        let envelope = signed_eip1559();
        let raw_tx = envelope.encoded_2718().into();
        let expected_hash = *envelope.tx_hash();
        asserter.push_success(&1u64);
        asserter.push_failure_msg("nonce too high");
        asserter.push_success(&expected_hash);

        let provider = ProviderBuilder::new().connect_mocked_client(asserter);
        let wallet = EthereumWallet::from(PrivateKeySigner::random());
        let config = TxManagerConfig {
            publish_max_retries: 2,
            publish_retry_delay: Duration::from_millis(1),
            ..TxManagerConfig::default()
        };
        let manager =
            SimpleTxManager::from_wallet(provider, wallet, config, 1, Arc::new(NoopTxMetrics))
                .await
                .expect("should construct manager");
        let send_state = SendState::new(3).expect("should construct send state");

        let hash = manager
            .publish_tx_with_nonce_retry(&send_state, &raw_tx, expected_hash, &mut None)
            .await
            .expect("nonce-too-high publication should be retried");

        assert_eq!(hash, expected_hash);
        assert!(send_state.has_published());
        assert!(send_state.critical_error_at(Duration::ZERO).is_none());
    }

    #[tokio::test]
    async fn publish_retry_stops_after_close() {
        let asserter = Asserter::new();
        asserter.push_success(&1u64);
        asserter.push_failure_msg("nonce too high");
        asserter.push_success(&B256::with_last_byte(0x42));

        let provider = ProviderBuilder::new().connect_mocked_client(asserter);
        let wallet = EthereumWallet::from(PrivateKeySigner::random());
        let config = TxManagerConfig {
            publish_max_retries: 2,
            publish_retry_delay: Duration::from_millis(20),
            ..TxManagerConfig::default()
        };
        let manager =
            SimpleTxManager::from_wallet(provider, wallet, config, 1, Arc::new(NoopTxMetrics))
                .await
                .expect("should construct manager");
        let send_state = SendState::new(3).expect("should construct send state");

        let closing = manager.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            closing.close();
        });

        let envelope = signed_eip1559();
        let err = manager
            .publish_tx_with_nonce_retry(
                &send_state,
                &envelope.encoded_2718().into(),
                *envelope.tx_hash(),
                &mut None,
            )
            .await
            .expect_err("closed manager must not retry publication");
        assert_eq!(err, TxManagerError::ChannelClosed);
        assert!(!send_state.has_published());
    }

    #[test]
    fn publish_retry_uses_injected_runtime_sleep() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let asserter = Asserter::new();
            let envelope = signed_eip1559();
            let raw_tx = envelope.encoded_2718().into();
            let expected_hash = *envelope.tx_hash();
            asserter.push_success(&1u64);
            asserter.push_failure_msg("nonce too high");
            asserter.push_success(&expected_hash);

            let provider = ProviderBuilder::new().connect_mocked_client(asserter);
            let wallet = EthereumWallet::from(PrivateKeySigner::random());
            let config = TxManagerConfig {
                publish_max_retries: 2,
                publish_retry_delay: Duration::from_secs(1),
                ..TxManagerConfig::default()
            };
            let manager = SimpleTxManager::from_wallet_with_runtime(
                ctx.clone(),
                provider,
                wallet,
                config,
                1,
                Arc::new(NoopTxMetrics),
            )
            .await
            .expect("should construct manager");
            let send_state = SendState::new(3).expect("should construct send state");

            let hash = manager
                .publish_tx_with_nonce_retry(&send_state, &raw_tx, expected_hash, &mut None)
                .await
                .expect("injected runtime should drive the nonce-too-high retry");

            assert_eq!(hash, expected_hash);
            assert_eq!(ctx.now(), Duration::from_secs(1));
            assert!(send_state.has_published());
        });
    }

    #[test]
    fn publish_retry_honors_mempool_deadline() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            asserter.push_failure_msg("nonce too high");
            asserter.push_success(&B256::with_last_byte(0x42));

            let provider = ProviderBuilder::new().connect_mocked_client(asserter);
            let wallet = EthereumWallet::from(PrivateKeySigner::random());
            let config = TxManagerConfig {
                publish_max_retries: 2,
                publish_retry_delay: Duration::from_secs(2),
                ..TxManagerConfig::default()
            };
            let manager = SimpleTxManager::from_wallet_with_runtime(
                ctx.clone(),
                provider,
                wallet,
                config,
                1,
                Arc::new(NoopTxMetrics),
            )
            .await
            .expect("should construct manager");
            let send_state = SendState::new(3).expect("should construct send state");
            send_state.set_runtime_mempool_deadline(ctx.now() + Duration::from_secs(1));

            let envelope = signed_eip1559();
            let err = manager
                .publish_tx_with_nonce_retry(
                    &send_state,
                    &envelope.encoded_2718().into(),
                    *envelope.tx_hash(),
                    &mut None,
                )
                .await
                .expect_err("retry must not publish after the mempool deadline");

            assert_eq!(err, TxManagerError::MempoolDeadlineExpired);
            assert!(!send_state.has_published());
        });
    }

    fn decode_eip1559(prepared: &PreparedTx) -> TxEip1559 {
        match prepared.to_envelope().expect("should decode as valid TxEnvelope") {
            TxEnvelope::Eip1559(signed) => signed.strip_signature(),
            other => panic!("expected EIP-1559, got {other:?}"),
        }
    }

    /// A poller keeps polling an unmined transaction and delivers it once it is mined.
    #[test]
    fn receipt_polling_waits_for_the_transaction_to_be_mined() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let tx_hash = B256::with_last_byte(1);
            let (receipt, block) = mined_receipt(tx_hash, 10);

            // Report the transaction unmined for 4 polls, then mined and confirmed at 4 s.
            let asserter = Asserter::new();
            for _ in 0..4 {
                asserter.push_success(&1u64);
                asserter.push_success(&Option::<TransactionReceipt>::None);
            }
            asserter.push_success(&14u64);
            asserter.push_success(&Some(&receipt));
            asserter.push_success(&Some(&block));
            let provider = ProviderBuilder::new().connect_mocked_client(asserter);
            let send_state = SendState::new(3).expect("send state should be valid");
            let config = TxManagerConfig {
                num_confirmations: 5,
                receipt_query_interval: Duration::from_secs(1),
                network_timeout: Duration::from_secs(30),
                ..TxManagerConfig::default()
            };
            let wallet = EthereumWallet::from(PrivateKeySigner::random());
            let nonce_manager = NonceManager::with_runtime(
                ctx.clone(),
                provider.clone(),
                Address::ZERO,
                config.network_timeout,
            );
            let manager = SimpleTxManager {
                provider,
                runtime: ctx.clone(),
                wallet,
                config,
                nonce_manager,
                chain_id: 1,
                closed: CancellationToken::new(),
                metrics: Arc::new(NoopTxMetrics),
                blob_fee_policy: BlobFeePolicy::new(1, 1, 90),
                nonce_mode: NonceMode::Latest,
                last_published_tx: Arc::new(Mutex::new(None)),
                replacing_send: Arc::default(),
            };

            let confirmed = SimpleTxManager::<_>::wait_mined_using_runtime(
                &manager.runtime,
                &send_state,
                &manager.provider,
                tx_hash,
                &manager.config,
                &manager.closed,
            )
            .await;

            assert_eq!(
                confirmed.map(|confirmed| confirmed.receipt.transaction_hash),
                Some(tx_hash)
            );
            assert_eq!(ctx.now(), Duration::from_secs(4));
        });
    }

    /// Build a successful receipt for `tx_hash` and the canonical block that contains it.
    fn mined_receipt(tx_hash: B256, block_number: u64) -> (TransactionReceipt, Block) {
        let block_hash = B256::with_last_byte(2);
        let receipt = TransactionReceipt {
            inner: ReceiptEnvelope::Legacy(ReceiptWithBloom {
                receipt: Receipt {
                    status: Eip658Value::Eip658(true),
                    cumulative_gas_used: 21_000,
                    logs: vec![],
                },
                logs_bloom: Bloom::ZERO,
            }),
            transaction_hash: tx_hash,
            transaction_index: Some(0),
            block_hash: Some(block_hash),
            block_number: Some(block_number),
            gas_used: 21_000,
            effective_gas_price: 1,
            blob_gas_used: None,
            blob_gas_price: None,
            from: Address::ZERO,
            to: Some(Address::ZERO),
            contract_address: None,
        };
        let mut block: Block = Block::default();
        block.header.hash = block_hash;

        (receipt, block)
    }

    /// A poller stops querying L1 once the receipt receiver is dropped, as happens when the
    /// send is cancelled, even if its transaction is mined and not yet confirmed.
    #[test]
    fn receipt_polling_stops_once_the_receiver_is_dropped() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let tx_hash = B256::with_last_byte(1);
            let (receipt, block) = mined_receipt(tx_hash, 10);

            // Script a chain tip that never moves, so the mined transaction never reaches the
            // 5 required confirmations.
            let asserter = Asserter::new();
            for _ in 0..8 {
                asserter.push_success(&10u64);
                asserter.push_success(&Some(&receipt));
                asserter.push_success(&Some(&block));
            }
            let provider = ProviderBuilder::new().connect_mocked_client(asserter.clone());

            let config = TxManagerConfig {
                num_confirmations: 5,
                receipt_query_interval: Duration::from_secs(1),
                network_timeout: Duration::from_secs(30),
                ..TxManagerConfig::default()
            };
            let nonce_manager = NonceManager::with_runtime(
                ctx.clone(),
                provider.clone(),
                Address::ZERO,
                config.network_timeout,
            );
            let manager = SimpleTxManager {
                provider,
                runtime: ctx.clone(),
                wallet: EthereumWallet::from(PrivateKeySigner::random()),
                config,
                nonce_manager,
                chain_id: 1,
                closed: CancellationToken::new(),
                metrics: Arc::new(NoopTxMetrics),
                blob_fee_policy: BlobFeePolicy::new(1, 1, 90),
                nonce_mode: NonceMode::Latest,
                last_published_tx: Arc::new(Mutex::new(None)),
                replacing_send: Arc::default(),
            };
            let send_state = Arc::new(SendState::new(3).expect("send state should be valid"));
            let (receipt_tx, receipt_rx) = mpsc::channel(1);

            manager.spawn_wait_for_tx(send_state, tx_hash, receipt_tx);

            // Let the poller see the transaction mined, then drop the receiver.
            ctx.sleep(Duration::from_millis(2500)).await;
            drop(receipt_rx);
            let unused_responses = asserter.read_q().len();

            ctx.sleep(Duration::from_secs(10)).await;
            assert_eq!(asserter.read_q().len(), unused_responses);
        });
    }

    #[rstest]
    #[case::replacement_underpriced("replacement transaction underpriced")]
    #[case::rpc("service unavailable")]
    fn failed_fee_bumps_wait_for_resubmission_timeout(#[case] publish_error: &'static str) {
        Runner::start(Config::seeded(0), move |ctx| async move {
            let resubmission_timeout = Duration::from_secs(10);
            let bump_intervals = 3;
            let rpc_calls_per_bump = 4;
            let asserter = Asserter::new();
            let mut block: Block = Block::default();
            block.header.base_fee_per_gas = Some(1_000_000_000);
            asserter.push_success(&1u64);
            asserter.push_success(&1_000_000_000u128);
            asserter.push_success(&Some(&block));
            asserter.push_success(&21_000u64);
            asserter.push_success(&0u64);
            asserter.push_success(&B256::with_last_byte(1));
            asserter.push_success(&1u64);
            asserter.push_success(&Option::<TransactionReceipt>::None);
            for _ in 0..=bump_intervals {
                asserter.push_success(&1_000_000_000u128);
                asserter.push_success(&Some(&block));
                asserter.push_success(&21_000u64);
                asserter.push_failure_msg(publish_error);
            }
            let provider = ProviderBuilder::new().connect_mocked_client(asserter.clone());
            let config = TxManagerConfig {
                resubmission_timeout,
                receipt_query_interval: Duration::from_secs(60),
                safe_abort_nonce_too_low_count: 10,
                ..TxManagerConfig::default()
            };
            let manager = SimpleTxManager::from_wallet_with_runtime(
                ctx.clone(),
                provider,
                EthereumWallet::from(PrivateKeySigner::random()),
                config,
                1,
                Arc::new(NoopTxMetrics),
            )
            .await
            .expect("should construct manager");
            let candidate =
                TxCandidate { to: Some(Address::with_last_byte(0x42)), ..Default::default() };
            let mut send = Box::pin(manager.send(candidate));
            assert!(futures::poll!(&mut send).is_pending());
            ctx.sleep(Duration::from_nanos(1)).await;
            assert_eq!(asserter.read_q().len(), (bump_intervals + 1) * rpc_calls_per_bump);

            for attempts in 1..=bump_intervals {
                ctx.sleep(resubmission_timeout - Duration::from_nanos(2)).await;
                assert!(futures::poll!(&mut send).is_pending());
                assert_eq!(
                    asserter.read_q().len(),
                    (bump_intervals + 2 - attempts) * rpc_calls_per_bump,
                    "fee-bump RPC calls must not run before a full resubmission timeout"
                );
                ctx.sleep(Duration::from_nanos(1)).await;
                assert!(futures::poll!(&mut send).is_pending());
                assert_eq!(
                    asserter.read_q().len(),
                    (bump_intervals + 1 - attempts) * rpc_calls_per_bump,
                    "fee-bump RPC calls must run at most once per resubmission interval"
                );
                ctx.sleep(Duration::from_nanos(1)).await;
            }
        });
    }

    /// Pushes the responses that sign the first version of a regular transaction with a
    /// 1 gwei tip over a 1 gwei base fee (a 3 gwei fee cap) and nonce 0, then refuses its
    /// publish with `refusal`.
    fn push_refused_first_regular_tx(asserter: &Asserter, block: &Block, refusal: &'static str) {
        asserter.push_success(&1u64);
        asserter.push_success(&1_000_000_000u128);
        asserter.push_success(&Some(block));
        asserter.push_success(&21_000u64);
        asserter.push_success(&0u64);
        asserter.push_failure_msg(refusal);
    }

    /// Pushes the responses of one reprice of a regular transaction at the fees of
    /// [`push_refused_first_regular_tx`], whose publish is refused with `refusal`. A
    /// reprice reuses the gas limit, so it estimates no gas.
    fn push_refused_reprice(asserter: &Asserter, block: &Block, refusal: &'static str) {
        asserter.push_success(&1_000_000_000u128);
        asserter.push_success(&Some(block));
        asserter.push_failure_msg(refusal);
    }

    fn one_gwei_base_fee_block() -> Block {
        let mut block: Block = Block::default();
        block.header.base_fee_per_gas = Some(1_000_000_000);
        block
    }

    // Each reprice of a first regular transaction refused as underpriced for the one
    // pending at its nonce waits `publish_retry_delay`, and the reprice bound ends them
    // before the default fee limit does.
    #[test]
    fn a_first_regular_tx_refused_as_replacement_underpriced_is_repriced_with_backoff() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let asserter = Asserter::new();
            let block = one_gwei_base_fee_block();
            push_refused_first_regular_tx(&asserter, &block, "replacement transaction underpriced");
            for _ in 0..SimpleTxManager::<RootProvider>::MAX_INITIAL_REPRICES {
                push_refused_reprice(&asserter, &block, "replacement transaction underpriced");
            }
            let manager = SimpleTxManager::from_wallet_with_runtime(
                ctx.clone(),
                ProviderBuilder::new().connect_mocked_client(asserter.clone()),
                EthereumWallet::from(PrivateKeySigner::random()),
                TxManagerConfig::default(),
                1,
                Arc::new(NoopTxMetrics),
            )
            .await
            .expect("should construct manager")
            .with_nonce_mode(NonceMode::ReplacePending);

            let result = manager
                .send(TxCandidate { to: Some(Address::with_last_byte(0x42)), ..Default::default() })
                .await;

            assert_eq!(result.unwrap_err(), TxManagerError::ReplacementUnderpriced);
            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
            let reprices = u32::try_from(SimpleTxManager::<RootProvider>::MAX_INITIAL_REPRICES)
                .expect("reprice bound fits in u32");
            assert_eq!(ctx.now(), manager.config.publish_retry_delay * reprices);
        });
    }

    // Reprices respect the fee limit of regular fee bumps: with a 3 gwei suggested fee
    // cap at `fee_limit_threshold` and a multiplier of 2, seven 10% raises stay within
    // 6 gwei and the eighth is never sent.
    #[test]
    fn repricing_a_first_regular_tx_stops_at_the_fee_limit() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let asserter = Asserter::new();
            let block = one_gwei_base_fee_block();
            push_refused_first_regular_tx(&asserter, &block, "replacement transaction underpriced");
            for _ in 0..7 {
                push_refused_reprice(&asserter, &block, "replacement transaction underpriced");
            }
            asserter.push_success(&1_000_000_000u128);
            asserter.push_success(&Some(&block));
            let config = TxManagerConfig {
                fee_limit_multiplier: 2,
                fee_limit_threshold: 3_000_000_000,
                ..TxManagerConfig::default()
            };
            let manager = SimpleTxManager::from_wallet_with_runtime(
                ctx.clone(),
                ProviderBuilder::new().connect_mocked_client(asserter.clone()),
                EthereumWallet::from(PrivateKeySigner::random()),
                config,
                1,
                Arc::new(NoopTxMetrics),
            )
            .await
            .expect("should construct manager")
            .with_nonce_mode(NonceMode::ReplacePending);

            let result = manager
                .send(TxCandidate { to: Some(Address::with_last_byte(0x42)), ..Default::default() })
                .await;

            assert!(
                matches!(
                    result,
                    Err(TxManagerError::FeeLimitExceeded { ceiling: 6_000_000_000, .. })
                ),
                "{result:?}"
            );
            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
        });
    }

    // On a low-fee network, enforced minimums lift the fees far above the suggested fee
    // cap, and on a zero-fee network the suggested fee cap is zero. Below
    // `fee_limit_threshold` the ceiling is `fee_limit_threshold` itself, so the reprice is
    // signed and published instead of failing the fee limit; its refusal here ends the
    // send.
    #[rstest]
    #[case::min_tip_cap_above_raw_fees(10_000_000, 50_000_000, 1_000_000_000)]
    #[case::zero_fee_network(0, 0, 0)]
    fn low_fee_networks_reprice_a_first_regular_tx(
        #[case] raw_tip_cap: u128,
        #[case] raw_base_fee: u64,
        #[case] min_tip_cap: u128,
    ) {
        Runner::start(Config::seeded(0), move |ctx| async move {
            let asserter = Asserter::new();
            let mut block: Block = Block::default();
            block.header.base_fee_per_gas = Some(raw_base_fee);
            asserter.push_success(&1u64);
            asserter.push_success(&raw_tip_cap);
            asserter.push_success(&Some(&block));
            asserter.push_success(&21_000u64);
            asserter.push_success(&0u64);
            asserter.push_failure_msg("replacement transaction underpriced");
            asserter.push_success(&raw_tip_cap);
            asserter.push_success(&Some(&block));
            asserter.push_failure_msg("transaction underpriced");
            let config = TxManagerConfig { min_tip_cap, ..TxManagerConfig::default() };
            let manager = SimpleTxManager::from_wallet_with_runtime(
                ctx.clone(),
                ProviderBuilder::new().connect_mocked_client(asserter.clone()),
                EthereumWallet::from(PrivateKeySigner::random()),
                config,
                1,
                Arc::new(NoopTxMetrics),
            )
            .await
            .expect("should construct manager")
            .with_nonce_mode(NonceMode::ReplacePending);

            let result = manager
                .send(TxCandidate { to: Some(Address::with_last_byte(0x42)), ..Default::default() })
                .await;

            assert_eq!(result.unwrap_err(), TxManagerError::Underpriced);
            assert!(asserter.read_q().is_empty(), "the reprice should be published");
        });
    }

    /// Transport over a mocked client that records the raw transaction of every
    /// `eth_sendRawTransaction` request, so a test can check the fees of each published
    /// version; the mocked client answers requests without exposing them.
    #[derive(Debug, Clone)]
    struct RecordingPublishes {
        inner: MockTransport,
        published: Arc<Mutex<Vec<Bytes>>>,
    }

    impl RecordingPublishes {
        /// A provider over `asserter`, and the raw transactions it publishes.
        fn provider(asserter: &Asserter) -> (RootProvider, Arc<Mutex<Vec<Bytes>>>) {
            let published = Arc::default();
            let transport = Self {
                inner: MockTransport::new(asserter.clone()),
                published: Arc::clone(&published),
            };
            (RootProvider::new(RpcClient::new(transport, true)), published)
        }

        /// The `(max_priority_fee_per_gas, max_fee_per_gas)` of each published version.
        fn fees(published: &Mutex<Vec<Bytes>>) -> Vec<(u128, u128)> {
            published
                .lock()
                .unwrap()
                .iter()
                .map(|raw| {
                    match TxEnvelope::decode_2718(&mut raw.as_ref()).expect("valid envelope") {
                        TxEnvelope::Eip1559(signed) => {
                            (signed.tx().max_priority_fee_per_gas, signed.tx().max_fee_per_gas)
                        }
                        other => panic!("expected EIP-1559, got {other:?}"),
                    }
                })
                .collect()
        }
    }

    impl tower::Service<RequestPacket> for RecordingPublishes {
        type Response = ResponsePacket;
        type Error = TransportError;
        type Future = TransportFut<'static>;

        fn poll_ready(&mut self, cx: &mut std::task::Context<'_>) -> Poll<Result<(), Self::Error>> {
            self.inner.poll_ready(cx)
        }

        fn call(&mut self, request: RequestPacket) -> Self::Future {
            for request in request.requests() {
                if request.method() == "eth_sendRawTransaction" {
                    let params = request.params().expect("a publish has params").get();
                    let (raw,): (Bytes,) =
                        serde_json::from_str(params).expect("a publish sends one raw tx");
                    self.published.lock().unwrap().push(raw);
                }
            }
            self.inner.call(request)
        }
    }

    const GWEI: u128 = 1_000_000_000;

    /// Pushes the responses that sign a send at nonce 0 priced from a 1 gwei tip over
    /// `block`. A send priced over a recorded version (`over_record`) takes its nonce
    /// before estimating gas; any other send takes it after.
    fn push_signing(asserter: &Asserter, block: &Block, over_record: bool) {
        asserter.push_success(&GWEI);
        asserter.push_success(&Some(block));
        if over_record {
            asserter.push_success(&0u64);
            asserter.push_success(&21_000u64);
        } else {
            asserter.push_success(&21_000u64);
            asserter.push_success(&0u64);
        }
    }

    /// Pushes the responses of a send at nonce 0 priced from a 1 gwei tip over `block`,
    /// whose publish is accepted and whose receipt is still missing when it times out.
    fn push_timed_out_send(asserter: &Asserter, block: &Block, over_record: bool) {
        push_signing(asserter, block, over_record);
        asserter.push_success(&B256::with_last_byte(1));
        asserter.push_success(&1u64);
        asserter.push_success(&Option::<TransactionReceipt>::None);
    }

    /// Pushes the responses of a send at nonce 0 priced from a 1 gwei tip over `block`,
    /// whose publish is accepted and confirmed in block 10 at the first receipt poll.
    fn push_confirmed_send(asserter: &Asserter, block: &Block, over_record: bool) {
        let (receipt, mined_block) = mined_receipt(B256::with_last_byte(2), 10);
        push_signing(asserter, block, over_record);
        asserter.push_success(&B256::with_last_byte(2));
        asserter.push_success(&10u64);
        asserter.push_success(&Some(&receipt));
        asserter.push_success(&Some(&mined_block));
    }

    /// Metrics for regular sends that expect `replacements`, in any order, and accept
    /// every other metric.
    fn replacement_metrics(replacements: &[PendingTxReplacement]) -> MockTxMetrics {
        let mut metrics = blob_send_metrics();
        metrics.expect_record_tx_failed().return_const(());
        for outcome in PendingTxReplacement::ALL {
            let times = replacements.iter().filter(|&&r| r == outcome).count();
            if times > 0 {
                metrics
                    .expect_record_pending_tx_replacement()
                    .with(eq(outcome))
                    .times(times)
                    .return_const(());
            }
        }
        metrics
    }

    /// A manager over `provider` that replaces pending transactions, with sends that time
    /// out after 10 s and poll their receipt every 600 s.
    async fn replacing_manager(
        ctx: &Context,
        provider: RootProvider,
        config: TxManagerConfig,
        metrics: MockTxMetrics,
    ) -> SimpleTxManager<RootProvider, Context> {
        SimpleTxManager::from_wallet_with_runtime(
            ctx.clone(),
            provider,
            EthereumWallet::from(PrivateKeySigner::random()),
            TxManagerConfig {
                num_confirmations: 1,
                tx_send_timeout: Duration::from_secs(10),
                resubmission_timeout: Duration::from_secs(600),
                receipt_query_interval: Duration::from_secs(600),
                ..config
            },
            1,
            Arc::new(metrics),
        )
        .await
        .expect("should construct manager")
        .with_nonce_mode(NonceMode::ReplacePending)
    }

    // A send that times out after publishing leaves its version recorded, so the next
    // send at the same nonce signs its first version over it from the fees it already
    // fetched and replaces the pending transaction with a single publish: no second fee
    // fetch, no refusal, no reprice delay and no new gas estimate.
    #[test]
    fn a_send_after_a_timeout_replaces_the_pending_tx_in_one_publish() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let block = one_gwei_base_fee_block();
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            push_timed_out_send(&asserter, &block, false);
            push_confirmed_send(&asserter, &block, true);
            let (provider, published) = RecordingPublishes::provider(&asserter);
            let manager = replacing_manager(
                &ctx,
                provider,
                TxManagerConfig::default(),
                replacement_metrics(&[PendingTxReplacement::Priced]),
            )
            .await;
            let candidate = |to: u8| TxCandidate {
                to: Some(Address::with_last_byte(to)),
                ..Default::default()
            };

            let error = manager.send(candidate(0x42)).await.unwrap_err();
            assert_eq!(error, TxManagerError::SendTimeout);
            let timed_out_at = ctx.now();

            let confirmed = manager.send(candidate(0x43)).await.expect("the send should confirm");

            assert_eq!(confirmed.block_number, Some(10));
            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
            assert_eq!(ctx.now(), timed_out_at, "no reprice backoff should run");
            assert_eq!(
                RecordingPublishes::fees(&published),
                vec![
                    (GWEI, 3 * GWEI),
                    (
                        FeeCalculator::calc_threshold_value(GWEI, false),
                        FeeCalculator::calc_threshold_value(3 * GWEI, false),
                    ),
                ],
                "the replacement must bump over the timed-out version",
            );
        });
    }

    // Each send after a timeout bumps over the version the previous one left pending,
    // but never past `max(fee_limit_threshold, fee_limit_multiplier × suggested)`, even
    // below `fee_limit_threshold`. Once the next bump would exceed it, the send publishes
    // once at fresh fees to probe whether that version is still pending. The node refuses
    // the probe as underpriced, so the send fails at the fee limit at once, without
    // repricing, and keeps the record; the next send probes once again.
    #[test]
    fn consecutive_timeouts_stop_bumping_at_the_fee_ceiling() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let block = one_gwei_base_fee_block();
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            push_timed_out_send(&asserter, &block, false);
            push_timed_out_send(&asserter, &block, true);
            for _ in 0..2 {
                push_signing(&asserter, &block, true);
                asserter.push_failure_msg("replacement transaction underpriced");
            }
            let (provider, published) = RecordingPublishes::provider(&asserter);
            let ceiling = 3_500_000_000;
            let config = TxManagerConfig {
                fee_limit_multiplier: 1,
                fee_limit_threshold: ceiling,
                ..TxManagerConfig::default()
            };
            let manager = replacing_manager(
                &ctx,
                provider,
                config,
                replacement_metrics(&[
                    PendingTxReplacement::Priced,
                    PendingTxReplacement::FeeLimit,
                    PendingTxReplacement::FeeLimit,
                ]),
            )
            .await;
            let candidate =
                TxCandidate { to: Some(Address::with_last_byte(0x42)), ..Default::default() };

            for _ in 0..2 {
                let error = manager.send(candidate.clone()).await.unwrap_err();
                assert_eq!(error, TxManagerError::SendTimeout);
            }
            let probed_at = ctx.now();
            for _ in 0..2 {
                let error = manager.send(candidate.clone()).await.unwrap_err();
                assert_eq!(error, TxManagerError::FeeLimitExceeded { fee: 3_630_000_000, ceiling });
                assert_eq!(
                    *manager.last_published_tx.lock().unwrap(),
                    Some((0, 1_100_000_000, 3_300_000_000)),
                    "the probe must keep the record of the pending version",
                );
            }

            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
            assert_eq!(ctx.now(), probed_at, "no reprice backoff should run");
            let fees = RecordingPublishes::fees(&published);
            assert_eq!(
                fees,
                vec![
                    (GWEI, 3 * GWEI),
                    (1_100_000_000, 3_300_000_000),
                    (GWEI, 3 * GWEI),
                    (GWEI, 3 * GWEI),
                ],
                "each probe must publish exactly once",
            );
            assert!(fees.iter().all(|&(_, fee_cap)| fee_cap <= ceiling));
        });
    }

    // A pending version with a high tip relative to its base fee, replaced after the base
    // fee rose, gets the fee cap of `FeeCalculator::update_fees`: the bumped tip over the
    // fresh base fee with its headroom, not only the replacement bump of the old fee cap.
    #[test]
    fn a_replacement_keeps_base_fee_headroom_over_a_high_tip_pending_tx() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let mut low: Block = Block::default();
            low.header.base_fee_per_gas = Some(GWEI as u64);
            let mut risen: Block = Block::default();
            risen.header.base_fee_per_gas = Some(7 * GWEI as u64);
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            // A 10 gwei tip over a 1 gwei base fee: a 12 gwei fee cap.
            asserter.push_success(&(10 * GWEI));
            asserter.push_success(&Some(&low));
            asserter.push_success(&21_000u64);
            asserter.push_success(&0u64);
            asserter.push_success(&B256::with_last_byte(1));
            asserter.push_success(&1u64);
            asserter.push_success(&Option::<TransactionReceipt>::None);
            // A 1 gwei tip over a 7 gwei base fee, priced over the pending version.
            let (receipt, mined_block) = mined_receipt(B256::with_last_byte(2), 10);
            asserter.push_success(&GWEI);
            asserter.push_success(&Some(&risen));
            asserter.push_success(&0u64);
            asserter.push_success(&21_000u64);
            asserter.push_success(&B256::with_last_byte(2));
            asserter.push_success(&10u64);
            asserter.push_success(&Some(&receipt));
            asserter.push_success(&Some(&mined_block));
            let (provider, published) = RecordingPublishes::provider(&asserter);
            let manager = replacing_manager(
                &ctx,
                provider,
                TxManagerConfig::default(),
                replacement_metrics(&[PendingTxReplacement::Priced]),
            )
            .await;
            let candidate =
                TxCandidate { to: Some(Address::with_last_byte(0x42)), ..Default::default() };

            let error = manager.send(candidate.clone()).await.unwrap_err();
            assert_eq!(error, TxManagerError::SendTimeout);
            manager.send(candidate).await.expect("the send should confirm");

            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
            let expected = FeeCalculator::update_fees(10 * GWEI, 12 * GWEI, GWEI, 7 * GWEI, false);
            assert_eq!(expected, (11 * GWEI, 25 * GWEI));
            assert_eq!(
                RecordingPublishes::fees(&published),
                vec![(10 * GWEI, 12 * GWEI), expected]
            );
        });
    }

    // Only a send prices over the recorded version: `craft_tx` and `prepare` price from
    // fresh fees, keep the record and count no replacement.
    #[test]
    fn craft_tx_and_prepare_ignore_the_recorded_version() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let block = one_gwei_base_fee_block();
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            push_signing(&asserter, &block, false);
            push_signing(&asserter, &block, false);
            let manager = replacing_manager(
                &ctx,
                mocked(&asserter),
                TxManagerConfig::default(),
                replacement_metrics(&[]),
            )
            .await;
            *manager.last_published_tx.lock().unwrap() = Some((0, 5 * GWEI, 20 * GWEI));
            let candidate =
                TxCandidate { to: Some(Address::with_last_byte(0x42)), ..Default::default() };

            let crafted = manager.craft_tx(&candidate, None).await.expect("should craft");
            manager.nonce_manager().reset();
            let prepared = manager.prepare(&candidate, None).await.expect("should prepare");

            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
            for tx in [crafted, prepared] {
                assert_eq!((tx.nonce, tx.gas_tip_cap, tx.gas_fee_cap), (0, GWEI, 3 * GWEI));
            }
            assert_eq!(*manager.last_published_tx.lock().unwrap(), Some((0, 5 * GWEI, 20 * GWEI)));
        });
    }

    // A send that may replace a pending transaction fails at once while another one is in
    // flight through any clone, and a cancelled send lets the next one run.
    #[test]
    fn an_overlapping_replacing_send_fails_until_the_first_is_cancelled() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            push_signing(&asserter, &one_gwei_base_fee_block(), false);
            asserter.push_success(&B256::with_last_byte(1));
            let manager = replacing_manager(
                &ctx,
                mocked(&asserter),
                TxManagerConfig::default(),
                replacement_metrics(&[]),
            )
            .await;
            let candidate =
                TxCandidate { to: Some(Address::with_last_byte(0x42)), ..Default::default() };

            let mut first = Box::pin(manager.send(candidate.clone()));
            assert!(futures::poll!(first.as_mut()).is_pending(), "the send waits for its receipt");
            let clone = manager.clone();
            for handle in [&manager, &clone] {
                let error = handle.send(candidate.clone()).await.unwrap_err();
                assert_eq!(error, TxManagerError::ConcurrentSend);
            }

            drop(first);
            assert!(manager.replacing_send.try_lock().is_ok(), "cancellation must release it");
        });
    }

    // A send that times out after a fee bump left its bumped version pending, so the next
    // send bumps over that version, not over the first one.
    #[test]
    fn a_timeout_after_a_fee_bump_replaces_the_latest_version() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let block = one_gwei_base_fee_block();
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            push_timed_out_send(&asserter, &block, false);
            // The fee bump fetches fees, estimates gas again and publishes; its receipt
            // poller finds nothing before the send times out.
            asserter.push_success(&GWEI);
            asserter.push_success(&Some(&block));
            asserter.push_success(&21_000u64);
            asserter.push_success(&B256::with_last_byte(3));
            asserter.push_success(&1u64);
            asserter.push_success(&Option::<TransactionReceipt>::None);
            push_confirmed_send(&asserter, &block, true);
            let (provider, published) = RecordingPublishes::provider(&asserter);
            let config = TxManagerConfig {
                tx_send_timeout: Duration::from_secs(8),
                resubmission_timeout: Duration::from_secs(5),
                safe_abort_nonce_too_low_count: 200,
                ..TxManagerConfig::default()
            };
            let manager = SimpleTxManager::from_wallet_with_runtime(
                ctx.clone(),
                provider,
                EthereumWallet::from(PrivateKeySigner::random()),
                TxManagerConfig {
                    num_confirmations: 1,
                    receipt_query_interval: Duration::from_secs(600),
                    ..config
                },
                1,
                Arc::new(NoopTxMetrics),
            )
            .await
            .expect("should construct manager")
            .with_nonce_mode(NonceMode::ReplacePending);
            let candidate =
                TxCandidate { to: Some(Address::with_last_byte(0x42)), ..Default::default() };

            let error = manager.send(candidate.clone()).await.unwrap_err();
            assert_eq!(error, TxManagerError::SendTimeout);
            manager.send(candidate).await.expect("the send should confirm");

            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
            assert_eq!(
                RecordingPublishes::fees(&published),
                vec![
                    (GWEI, 3 * GWEI),
                    (1_100_000_000, 3_300_000_000),
                    (1_210_000_000, 3_630_000_000),
                ],
            );
        });
    }

    // A version recorded during a fee spike may never have reached the node or may have
    // left the mempool. Once fees settle, replacing it would exceed the fee ceiling, so
    // the next send probes at fresh fees instead of failing every send at that nonce,
    // and confirms once the node accepts the probe.
    #[test]
    fn a_stale_timed_out_tx_over_the_fee_limit_falls_back_to_fresh_fees() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let mut spike: Block = Block::default();
            spike.header.base_fee_per_gas = Some(100_000_000_000);
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            push_timed_out_send(&asserter, &spike, false);
            push_confirmed_send(&asserter, &one_gwei_base_fee_block(), true);
            let (provider, published) = RecordingPublishes::provider(&asserter);
            let manager = replacing_manager(
                &ctx,
                provider,
                TxManagerConfig::default(),
                replacement_metrics(&[PendingTxReplacement::FeeLimit]),
            )
            .await;
            let candidate =
                TxCandidate { to: Some(Address::with_last_byte(0x42)), ..Default::default() };

            let error = manager.send(candidate.clone()).await.unwrap_err();
            assert_eq!(error, TxManagerError::SendTimeout);
            manager.send(candidate).await.expect("the send should confirm at fresh fees");

            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
            assert_eq!(
                RecordingPublishes::fees(&published),
                vec![(GWEI, 201 * GWEI), (GWEI, 3 * GWEI)],
            );
        });
    }

    // A replacement that fails before publishing may have lost to the pending transaction
    // it tried to replace, mined meanwhile at the same nonce. The nonce is then fetched
    // again instead of being handed to the next send.
    #[rstest]
    #[case::mined_before_the_reprice_publish("nonce too low")]
    #[case::refused_for_another_reason("execution reverted")]
    fn a_failed_reprice_does_not_reuse_its_nonce(#[case] refusal: &'static str) {
        Runner::start(Config::seeded(0), move |ctx| async move {
            let asserter = Asserter::new();
            let block = one_gwei_base_fee_block();
            push_refused_first_regular_tx(&asserter, &block, "replacement transaction underpriced");
            push_refused_reprice(&asserter, &block, refusal);
            asserter.push_success(&1u64);
            let manager = SimpleTxManager::from_wallet_with_runtime(
                ctx.clone(),
                ProviderBuilder::new().connect_mocked_client(asserter.clone()),
                EthereumWallet::from(PrivateKeySigner::random()),
                TxManagerConfig::default(),
                1,
                Arc::new(NoopTxMetrics),
            )
            .await
            .expect("should construct manager")
            .with_nonce_mode(NonceMode::ReplacePending);

            let result = manager
                .send(TxCandidate { to: Some(Address::with_last_byte(0x42)), ..Default::default() })
                .await;

            assert!(result.is_err(), "{result:?}");
            assert_eq!(manager.nonce_manager().next_nonce().await.unwrap().nonce(), 1);
            assert!(asserter.read_q().is_empty(), "the nonce should be fetched from the chain");
        });
    }

    // A replacing send that fails without publishing both resets the nonce manager and
    // returns its nonce. The reset alone would lose a recycled nonce below the high-water
    // mark of `send_async` reservations, leaving a gap no later send fills.
    #[test]
    fn a_failed_replacing_send_returns_a_recycled_nonce_after_the_reset() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            asserter.push_success(&0u64);
            asserter.push_success(&GWEI);
            asserter.push_success(&Some(&one_gwei_base_fee_block()));
            asserter.push_success(&21_000u64);
            asserter.push_failure_msg("transaction underpriced");
            asserter.push_success(&0u64);
            let manager = replacing_manager(
                &ctx,
                mocked(&asserter),
                TxManagerConfig::default(),
                replacement_metrics(&[]),
            )
            .await;
            // A failed `send_async` hands back its reserved nonce, below the high-water mark.
            let reserved = manager.nonce_manager().reserve_nonce().await.unwrap().nonce();

            let error = manager
                .send(TxCandidate { to: Some(Address::with_last_byte(0x42)), ..Default::default() })
                .await
                .unwrap_err();

            assert_eq!(error, TxManagerError::Underpriced);
            assert_eq!(manager.nonce_manager().next_nonce().await.unwrap().nonce(), reserved);
            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
        });
    }

    // Retrying the same candidate after a restart signs the very transaction still pending
    // at its nonce; the node reports it as already known. The send must follow it to its
    // receipt instead of failing.
    #[test]
    fn a_first_regular_tx_already_known_is_followed() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let (receipt, mined_block) = mined_receipt(B256::with_last_byte(1), 10);
            let asserter = Asserter::new();
            push_refused_first_regular_tx(&asserter, &one_gwei_base_fee_block(), "already known");
            asserter.push_success(&10u64);
            asserter.push_success(&Some(&receipt));
            asserter.push_success(&Some(&mined_block));
            let manager = SimpleTxManager::from_wallet_with_runtime(
                ctx.clone(),
                ProviderBuilder::new().connect_mocked_client(asserter.clone()),
                EthereumWallet::from(PrivateKeySigner::random()),
                TxManagerConfig { num_confirmations: 1, ..TxManagerConfig::default() },
                1,
                Arc::new(NoopTxMetrics),
            )
            .await
            .expect("should construct manager")
            .with_nonce_mode(NonceMode::ReplacePending);

            let confirmed = manager
                .send(TxCandidate { to: Some(Address::with_last_byte(0x42)), ..Default::default() })
                .await
                .expect("the send should follow the known transaction");

            assert_eq!(confirmed.block_number, Some(10));
            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
        });
    }

    // A send with a nonce reserved in advance never replaces a pending transaction: a
    // refusal of its fees is returned without a reprice.
    #[test]
    fn a_send_async_refused_as_replacement_underpriced_is_not_repriced() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            asserter.push_success(&0u64);
            asserter.push_success(&1_000_000_000u128);
            asserter.push_success(&Some(&one_gwei_base_fee_block()));
            asserter.push_success(&21_000u64);
            asserter.push_failure_msg("replacement transaction underpriced");
            let manager = SimpleTxManager::from_wallet_with_runtime(
                ctx.clone(),
                ProviderBuilder::new().connect_mocked_client(asserter.clone()),
                EthereumWallet::from(PrivateKeySigner::random()),
                TxManagerConfig::default(),
                1,
                Arc::new(NoopTxMetrics),
            )
            .await
            .expect("should construct manager")
            .with_nonce_mode(NonceMode::ReplacePending);

            let result = manager
                .send_async(TxCandidate {
                    to: Some(Address::with_last_byte(0x42)),
                    ..Default::default()
                })
                .await
                .await;

            assert_eq!(result.unwrap_err(), TxManagerError::ReplacementUnderpriced);
            assert!(asserter.read_q().is_empty(), "no reprice should be requested");
            assert_eq!(ctx.now(), Duration::ZERO, "no reprice backoff should run");
        });
    }

    // The nonce mode is configuration of a manager handle: setting it returns a manager
    // with that mode and leaves clones made before unchanged, while clones made after
    // copy it.
    #[tokio::test]
    async fn the_nonce_mode_applies_to_the_returned_manager_and_later_clones() {
        let asserter = Asserter::new();
        asserter.push_success(&1u64);
        let manager = SimpleTxManager::from_wallet(
            ProviderBuilder::new().connect_mocked_client(asserter),
            EthereumWallet::from(PrivateKeySigner::random()),
            TxManagerConfig::default(),
            1,
            Arc::new(NoopTxMetrics),
        )
        .await
        .expect("should construct manager");
        let earlier = manager.clone();

        let manager = manager.with_nonce_mode(NonceMode::ReplacePending);
        let later = manager.clone();

        assert_eq!(earlier.nonce_mode, NonceMode::Latest);
        assert_eq!(manager.nonce_mode, NonceMode::ReplacePending);
        assert_eq!(later.nonce_mode, NonceMode::ReplacePending);
    }

    // The mode alone decides the nonce block tag: a mode set after `Pending` clears the
    // `pending` tag, so `ReplacePending` reuses the nonce of a stuck transaction.
    #[rstest]
    #[case::latest(NonceMode::Latest, false)]
    #[case::pending(NonceMode::Pending, true)]
    #[case::replace_pending(NonceMode::ReplacePending, false)]
    #[tokio::test]
    async fn the_last_nonce_mode_decides_the_pending_tag(
        #[case] last: NonceMode,
        #[case] uses_pending_tag: bool,
    ) {
        let asserter = Asserter::new();
        asserter.push_success(&1u64);
        let manager = SimpleTxManager::from_wallet(
            ProviderBuilder::new().connect_mocked_client(asserter),
            EthereumWallet::from(PrivateKeySigner::random()),
            TxManagerConfig::default(),
            1,
            Arc::new(NoopTxMetrics),
        )
        .await
        .expect("should construct manager")
        .with_pending_nonce()
        .with_nonce_mode(last);

        assert_eq!(manager.nonce_mode, last);
        assert_eq!(manager.nonce_manager.uses_pending_tag(), uses_pending_tag);
    }

    // Closing the manager while a reprice waits `publish_retry_delay` ends the send right
    // away, without fetching fees or signing the replacement.
    #[test]
    fn close_during_a_reprice_delay_ends_the_send() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let asserter = Asserter::new();
            push_refused_first_regular_tx(
                &asserter,
                &one_gwei_base_fee_block(),
                "replacement transaction underpriced",
            );
            let config = TxManagerConfig {
                publish_retry_delay: Duration::from_secs(10),
                ..TxManagerConfig::default()
            };
            let manager = SimpleTxManager::from_wallet_with_runtime(
                ctx.clone(),
                ProviderBuilder::new().connect_mocked_client(asserter.clone()),
                EthereumWallet::from(PrivateKeySigner::random()),
                config,
                1,
                Arc::new(NoopTxMetrics),
            )
            .await
            .expect("should construct manager")
            .with_nonce_mode(NonceMode::ReplacePending);
            let mut send = Box::pin(manager.send(TxCandidate {
                to: Some(Address::with_last_byte(0x42)),
                ..Default::default()
            }));
            assert!(futures::poll!(&mut send).is_pending());
            ctx.sleep(Duration::from_secs(1)).await;
            assert!(futures::poll!(&mut send).is_pending());
            assert!(asserter.read_q().is_empty(), "the first version should be refused");

            manager.close();

            assert_eq!(futures::poll!(&mut send), Poll::Ready(Err(TxManagerError::ChannelClosed)));
            assert_eq!(ctx.now(), Duration::from_secs(1));
        });
    }

    // A mempool deadline that expires while a reprice waits ends the send once the wait
    // is over, before fetching fees or signing the replacement: the mocked provider has
    // no answer for either.
    #[test]
    fn a_mempool_deadline_expiring_during_a_reprice_delay_ends_the_send() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let asserter = Asserter::new();
            push_refused_first_regular_tx(
                &asserter,
                &one_gwei_base_fee_block(),
                "replacement transaction underpriced",
            );
            let config = TxManagerConfig {
                publish_retry_delay: Duration::from_secs(10),
                tx_not_in_mempool_timeout: Duration::from_secs(5),
                ..TxManagerConfig::default()
            };
            let manager = SimpleTxManager::from_wallet_with_runtime(
                ctx.clone(),
                ProviderBuilder::new().connect_mocked_client(asserter.clone()),
                EthereumWallet::from(PrivateKeySigner::random()),
                config,
                1,
                Arc::new(NoopTxMetrics),
            )
            .await
            .expect("should construct manager")
            .with_nonce_mode(NonceMode::ReplacePending);

            let result = manager
                .send(TxCandidate { to: Some(Address::with_last_byte(0x42)), ..Default::default() })
                .await;

            assert_eq!(result.unwrap_err(), TxManagerError::MempoolDeadlineExpired);
            assert_eq!(ctx.now(), Duration::from_secs(10));
        });
    }

    // Only a refusal against a transaction pending at the same nonce is repriced. A fee
    // below the node minimum or the base fee is returned without any further request.
    #[rstest]
    #[case::fee_too_low("fee too low", TxManagerError::FeeTooLow)]
    #[case::below_base_fee(
        "max fee per gas less than block base fee",
        TxManagerError::MaxFeePerGasTooLow
    )]
    #[case::underpriced("transaction underpriced", TxManagerError::Underpriced)]
    fn other_fee_refusals_of_a_first_regular_tx_are_not_repriced(
        #[case] refusal: &'static str,
        #[case] expected: TxManagerError,
    ) {
        Runner::start(Config::seeded(0), move |ctx| async move {
            let asserter = Asserter::new();
            push_refused_first_regular_tx(&asserter, &one_gwei_base_fee_block(), refusal);
            let manager = SimpleTxManager::from_wallet_with_runtime(
                ctx.clone(),
                ProviderBuilder::new().connect_mocked_client(asserter.clone()),
                EthereumWallet::from(PrivateKeySigner::random()),
                TxManagerConfig::default(),
                1,
                Arc::new(NoopTxMetrics),
            )
            .await
            .expect("should construct manager")
            .with_nonce_mode(NonceMode::ReplacePending);

            let result = manager
                .send(TxCandidate { to: Some(Address::with_last_byte(0x42)), ..Default::default() })
                .await;

            assert_eq!(result.unwrap_err(), expected);
            assert!(asserter.read_q().is_empty(), "no reprice should be requested");
            assert_eq!(ctx.now(), Duration::ZERO, "no reprice backoff should run");
        });
    }

    /// Counts ERROR events, which tracing exporters use to mark the caller's span failed.
    struct ErrorEventCounter(Arc<AtomicUsize>);

    impl<S: Subscriber> Layer<S> for ErrorEventCounter {
        fn on_event(&self, event: &Event<'_>, _ctx: LayerContext<'_, S>) {
            if *event.metadata().level() == Level::ERROR {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Gas estimation that reverts on the initial send fails the send with an ERROR. When
    /// it reverts on a fee bump, because the published version already executed, the send
    /// still confirms that version and logs no ERROR.
    #[rstest]
    #[case::initial_send(false)]
    #[case::fee_bump(true)]
    fn gas_estimation_revert_is_an_error_only_on_the_initial_send(#[case] on_fee_bump: bool) {
        let errors = Arc::new(AtomicUsize::new(0));
        let subscriber = Registry::default().with(ErrorEventCounter(Arc::clone(&errors)));
        let result = tracing::subscriber::with_default(subscriber, || {
            Runner::start(Config::seeded(0), move |ctx| async move {
                let tx_hash = B256::with_last_byte(1);
                let (receipt, block) = mined_receipt(tx_hash, 10);
                let mut latest: Block = Block::default();
                latest.header.base_fee_per_gas = Some(1_000_000_000);
                let asserter = Asserter::new();
                asserter.push_success(&1u64);
                asserter.push_success(&1_000_000_000u128);
                asserter.push_success(&Some(&latest));
                if on_fee_bump {
                    asserter.push_success(&21_000u64);
                    asserter.push_success(&0u64);
                    asserter.push_success(&tx_hash);
                    // The receipt poller misses the transaction before the bump at 10 s.
                    asserter.push_success(&9u64);
                    asserter.push_success(&Option::<TransactionReceipt>::None);
                    asserter.push_success(&1_000_000_000u128);
                    asserter.push_success(&Some(&latest));
                    // On the pending and on the latest block.
                    asserter.push_failure_msg("execution reverted");
                    asserter.push_failure_msg("execution reverted");
                    // It sees the transaction mined on its next poll at 15 s.
                    asserter.push_success(&10u64);
                    asserter.push_success(&Some(&receipt));
                    asserter.push_success(&Some(&block));
                } else {
                    asserter.push_failure_msg("execution reverted");
                }
                let manager = SimpleTxManager::from_wallet_with_runtime(
                    ctx.clone(),
                    ProviderBuilder::new().connect_mocked_client(asserter.clone()),
                    EthereumWallet::from(PrivateKeySigner::random()),
                    TxManagerConfig {
                        num_confirmations: 1,
                        resubmission_timeout: Duration::from_secs(10),
                        receipt_query_interval: Duration::from_secs(15),
                        ..TxManagerConfig::default()
                    },
                    1,
                    Arc::new(NoopTxMetrics),
                )
                .await
                .expect("should construct manager");

                let result = manager
                    .send(TxCandidate {
                        to: Some(Address::with_last_byte(0x42)),
                        ..Default::default()
                    })
                    .await;

                assert!(asserter.read_q().is_empty(), "every mocked response should be used");
                result.map(|receipt| receipt.transaction_hash)
            })
        });

        if on_fee_bump {
            assert_eq!(result, Ok(B256::with_last_byte(1)));
            assert_eq!(errors.load(Ordering::Relaxed), 0, "a bump revert must not log an error");
        } else {
            assert_eq!(result, Err(TxManagerError::ExecutionReverted { reason: None, data: None }));
            assert_eq!(errors.load(Ordering::Relaxed), 1, "an initial revert must log an error");
        }
    }

    /// Closing the manager ends an in-flight send that is waiting for a receipt or the next
    /// fee bump right away, instead of after the resubmission timeout.
    #[test]
    fn close_ends_a_send_waiting_for_its_receipt() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let mut block: Block = Block::default();
            block.header.base_fee_per_gas = Some(1_000_000_000);
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            asserter.push_success(&1_000_000_000u128);
            asserter.push_success(&Some(&block));
            asserter.push_success(&21_000u64);
            asserter.push_success(&0u64);
            asserter.push_success(&B256::with_last_byte(1));
            asserter.push_success(&1u64);
            asserter.push_success(&Option::<TransactionReceipt>::None);
            let config = TxManagerConfig {
                resubmission_timeout: Duration::from_secs(48),
                receipt_query_interval: Duration::from_secs(60),
                ..TxManagerConfig::default()
            };
            let manager = SimpleTxManager::from_wallet_with_runtime(
                ctx.clone(),
                ProviderBuilder::new().connect_mocked_client(asserter),
                EthereumWallet::from(PrivateKeySigner::random()),
                config,
                1,
                Arc::new(NoopTxMetrics),
            )
            .await
            .expect("should construct manager");
            let mut send = Box::pin(manager.send(TxCandidate {
                to: Some(Address::with_last_byte(0x42)),
                ..Default::default()
            }));
            assert!(futures::poll!(&mut send).is_pending());
            ctx.sleep(Duration::from_secs(1)).await;
            assert!(futures::poll!(&mut send).is_pending());

            manager.close();

            assert_eq!(futures::poll!(&mut send), Poll::Ready(Err(TxManagerError::ChannelClosed)));
        });
    }

    /// A confirmed send records its inclusion latency together with its send latency,
    /// from the timestamp of the canonical block the receipt poller already read: the
    /// latency runs from the start of the send, in milliseconds of wall-clock time, to
    /// that timestamp, and no other block is read.
    #[test]
    fn confirmed_send_records_inclusion_latency_with_send_latency() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let tx_hash = B256::with_last_byte(1);
            let (receipt, mut block) = mined_receipt(tx_hash, 10);
            block.header.inner.timestamp = 1_700_000_020;
            let mut latest: Block = Block::default();
            latest.header.base_fee_per_gas = Some(1_000_000_000);
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            asserter.push_success(&1_000_000_000u128);
            asserter.push_success(&Some(&latest));
            asserter.push_success(&21_000u64);
            asserter.push_success(&0u64);
            asserter.push_success(&tx_hash);
            asserter.push_success(&10u64);
            asserter.push_success(&Some(&receipt));
            asserter.push_success(&Some(&block));
            let mut metrics = MockTxMetrics::new();
            metrics
                .expect_record_send_latency()
                .with(eq(0), eq(SendOutcome::Confirmed))
                .times(1)
                .return_const(());
            // The send starts at 1_700_000_000.300 s and the block's timestamp is 1_700_000_020 s.
            metrics.expect_record_inclusion_latency().with(eq(19_700)).times(1).return_const(());
            // The send also records fee, nonce and outcome metrics, which this test does not check.
            metrics.expect_record_basefee().return_const(());
            metrics.expect_record_tipcap().return_const(());
            metrics.expect_record_tx_max_fee().return_const(());
            metrics.expect_record_current_nonce().return_const(());
            metrics.expect_record_tx_confirmed().return_const(());
            let manager = SimpleTxManager::from_wallet_with_runtime(
                ctx.clone(),
                ProviderBuilder::new().connect_mocked_client(asserter.clone()),
                EthereumWallet::from(PrivateKeySigner::random()),
                TxManagerConfig { num_confirmations: 1, ..TxManagerConfig::default() },
                1,
                Arc::new(metrics),
            )
            .await
            .expect("should construct manager");
            ctx.sleep(Duration::from_millis(300)).await;

            let confirmed = manager
                .send(TxCandidate { to: Some(Address::with_last_byte(0x42)), ..Default::default() })
                .await
                .expect("the send should confirm");

            assert_eq!(confirmed.transaction_hash, tx_hash);
            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
        });
    }

    // ── blob fee policy ────────────────────────────────────────────────

    const BLOB_RESUBMISSION_TIMEOUT: Duration = Duration::from_secs(10);

    /// A one-blob candidate.
    fn blob_candidate() -> TxCandidate {
        TxCandidate {
            to: Some(Address::with_last_byte(0x42)),
            blobs: Arc::from(vec![Box::<Blob>::default()]),
            ..Default::default()
        }
    }

    #[cfg(feature = "kzg")]
    /// Pushes the responses that price and sign a blob tx version: its L1 prices (the latest
    /// block, with a 1 gwei base fee, and a 1 gwei blob base fee) and its gas estimate.
    fn push_blob_pricing(asserter: &Asserter) {
        let mut block: Block = Block::default();
        block.header.base_fee_per_gas = Some(1_000_000_000);
        asserter.push_success(&Some(&block));
        asserter.push_success(&1_000_000_000u128);
        asserter.push_success(&21_000u64);
    }

    /// Metrics that accept every record a blob send makes, except the landed blob tx and the
    /// fee bumps, which each test sets.
    fn blob_send_metrics() -> MockTxMetrics {
        let mut metrics = MockTxMetrics::new();
        metrics.expect_record_basefee().return_const(());
        metrics.expect_record_tipcap().return_const(());
        metrics.expect_record_blob_fee_cap().return_const(());
        metrics.expect_record_tx_max_fee().return_const(());
        metrics.expect_record_current_nonce().return_const(());
        metrics.expect_record_publish_error().return_const(());
        metrics.expect_record_rpc_error().return_const(());
        metrics.expect_record_send_latency().return_const(());
        metrics.expect_record_inclusion_latency().return_const(());
        metrics.expect_record_tx_confirmed().return_const(());
        metrics
    }

    /// A mocked provider over `asserter`.
    fn mocked(asserter: &Asserter) -> RootProvider {
        ProviderBuilder::default().connect_mocked_client(asserter.clone())
    }

    #[cfg(not(feature = "kzg"))]
    #[test]
    fn craft_tx_rejects_blob_candidate_when_kzg_feature_disabled() {
        Runner::start(Config::seeded(42), |ctx| async move {
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            let manager = blob_manager(
                &ctx,
                mocked(&asserter),
                (1_000_000_000, 10_000_000_000),
                blob_send_metrics(),
            )
            .await;
            let err = manager
                .craft_tx(&blob_candidate(), None)
                .await
                .expect_err("blob candidate should fail when kzg feature is disabled");
            assert!(
                matches!(&err, TxManagerError::Unsupported(msg) if msg.contains("kzg")),
                "expected Unsupported mentioning kzg, got {err:?}",
            );
            assert!(asserter.read_q().is_empty(), "should reject before making fee/gas RPC calls");
        });
    }

    /// A manager over `provider`, whose first response must be the chain ID, with one
    /// confirmation, a 60 s receipt polling interval, the given blob bounds, in wei, and the
    /// default blob fee decay.
    async fn blob_manager<P: Provider + Clone + std::fmt::Debug + 'static>(
        ctx: &Context,
        provider: P,
        bounds: (u128, u128),
        metrics: MockTxMetrics,
    ) -> SimpleTxManager<P, Context> {
        let decay_percent =
            TxManagerConfig::default().max_priority_fee_per_gas_per_blob_decay_percent;
        blob_manager_with_decay(ctx, provider, bounds, decay_percent, metrics).await
    }

    /// A [`blob_manager`] whose blob fee decays to `decay_percent` of what a landed blob tx
    /// paid.
    async fn blob_manager_with_decay<P: Provider + Clone + std::fmt::Debug + 'static>(
        ctx: &Context,
        provider: P,
        bounds: (u128, u128),
        decay_percent: u8,
        metrics: MockTxMetrics,
    ) -> SimpleTxManager<P, Context> {
        SimpleTxManager::from_wallet_with_runtime(
            ctx.clone(),
            provider,
            EthereumWallet::from(PrivateKeySigner::random()),
            TxManagerConfig {
                num_confirmations: 1,
                resubmission_timeout: BLOB_RESUBMISSION_TIMEOUT,
                receipt_query_interval: Duration::from_secs(60),
                safe_abort_nonce_too_low_count: 10,
                max_priority_fee_per_gas_per_blob_lower_bound: bounds.0,
                max_priority_fee_per_gas_per_blob_upper_bound: bounds.1,
                max_priority_fee_per_gas_per_blob_decay_percent: decay_percent,
                ..TxManagerConfig::default()
            },
            1,
            Arc::new(metrics),
        )
        .await
        .expect("should construct manager")
    }

    /// A provider over a mocked client that answers receipt queries itself, under the hashes
    /// the manager signed: the version published at position `landing` (from 0) is mined at
    /// block 10 once a replacement has been published, and every other version is pending.
    /// Versions are numbered in the order their receipts are first polled, which is the
    /// order they are published in.
    #[derive(Debug, Clone)]
    struct LandingProvider {
        inner: RootProvider,
        landing: usize,
        polled: Arc<Mutex<Vec<B256>>>,
    }

    impl Provider for LandingProvider {
        fn root(&self) -> &RootProvider {
            &self.inner
        }

        fn get_transaction_receipt(
            &self,
            hash: B256,
        ) -> ProviderCall<(B256,), Option<TransactionReceipt>> {
            let mut polled = self.polled.lock().unwrap();
            if !polled.contains(&hash) {
                polled.push(hash);
            }
            let mined = polled.len() > 1 && polled[self.landing] == hash;
            ProviderCall::ready(Ok(mined.then(|| mined_receipt(hash, 10).0)))
        }
    }

    #[cfg(feature = "kzg")]
    /// A blob tx still pending after the resubmission timeout is replaced with doubled fees,
    /// which raises the fees the next blob txs start from. Whichever version lands, the
    /// replacement or the first version, the next blob tx, here with two blobs, is then
    /// signed at the configured decay percent (90 by default) of the
    /// `max_priority_fee_per_gas` per blob that version paid, and the metrics record that
    /// value and the replacement.
    #[rstest]
    #[case::the_replacement_lands(1, 90, 0.02, 18_000_000)]
    #[case::the_first_version_lands(0, 90, 0.01, 10_000_000)]
    #[case::the_replacement_lands_with_a_configured_decay(1, 75, 0.02, 15_000_000)]
    fn a_stuck_blob_tx_is_replaced_on_the_timer_and_the_landed_fees_carry_to_the_next_one(
        #[case] landing: usize,
        #[case] decay_percent: u8,
        #[case] landed_max_priority_fee_per_gas_per_blob_gwei: f64,
        #[case] next_max_priority_fee_per_gas_per_blob: u128,
    ) {
        Runner::start(Config::seeded(0), move |ctx| async move {
            // The receipt of each version is polled when it is published, and again 15 s later.
            let receipt_query_interval = BLOB_RESUBMISSION_TIMEOUT + Duration::from_secs(5);
            let (_, block) = mined_receipt(B256::ZERO, 10);
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            push_blob_pricing(&asserter);
            asserter.push_success(&0u64);
            asserter.push_success(&B256::ZERO);
            asserter.push_success(&1u64);
            // The replacement, signed at the resubmission timeout, and its first poll.
            push_blob_pricing(&asserter);
            asserter.push_success(&B256::ZERO);
            asserter.push_success(&10u64);
            if landing == 0 {
                // The first version, polled again.
                asserter.push_success(&10u64);
            }
            // The canonical block of the landed version.
            asserter.push_success(&Some(&block));
            let mut metrics = blob_send_metrics();
            metrics.expect_record_gas_bump().times(1).return_const(());
            metrics
                .expect_record_blob_tx_landed()
                .with(eq(landed_max_priority_fee_per_gas_per_blob_gwei), eq(1))
                .times(1)
                .return_const(());
            let polled = Arc::new(Mutex::new(Vec::new()));
            let provider =
                LandingProvider { inner: mocked(&asserter), landing, polled: Arc::clone(&polled) };
            let mut manager = blob_manager_with_decay(
                &ctx,
                provider,
                (10_000_000, 10_000_000_000),
                decay_percent,
                metrics,
            )
            .await;
            manager.config.receipt_query_interval = receipt_query_interval;
            let mut send = Box::pin(manager.send(blob_candidate()));
            assert!(futures::poll!(&mut send).is_pending());
            ctx.sleep(BLOB_RESUBMISSION_TIMEOUT - Duration::from_nanos(1)).await;
            assert_eq!(manager.blob_fee_policy.max_priority_fee_per_gas_per_blob(), 10_000_000);
            if landing == 0 {
                // Published, the replacement raises the next blob txs before anything lands.
                ctx.sleep(Duration::from_nanos(2)).await;
                assert!(futures::poll!(&mut send).is_pending());
                assert_eq!(manager.blob_fee_policy.max_priority_fee_per_gas_per_blob(), 20_000_000);
            }

            let confirmed = send.await.expect("the send should confirm");

            let polled = polled.lock().unwrap().clone();
            assert_eq!(polled.len(), 2, "the first version and its replacement are published");
            assert_eq!(confirmed.transaction_hash, polled[landing]);
            assert_eq!(
                ctx.now(),
                if landing == 0 { receipt_query_interval } else { BLOB_RESUBMISSION_TIMEOUT }
            );

            push_blob_pricing(&asserter);
            let next = TxCandidate {
                blobs: Arc::from(vec![Box::<Blob>::default(), Box::<Blob>::default()]),
                ..blob_candidate()
            };
            let next = manager.craft_tx(&next, None).await.expect("should craft the next blob tx");
            let next = next.to_envelope().unwrap();
            let next = next.as_eip4844().expect("should be EIP-4844").tx().tx();
            let next_max_priority_fee_per_gas = 2 * next_max_priority_fee_per_gas_per_blob;
            assert_eq!(next.max_priority_fee_per_gas, next_max_priority_fee_per_gas);
            assert_eq!(next.max_fee_per_gas, next_max_priority_fee_per_gas + 2_000_000_000);
            assert_eq!(next.max_fee_per_blob_gas, 2_000_000_000);
            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
        });
    }

    /// A first blob tx version the node refuses for its fees, as when a version signed
    /// before a restart holds its nonce or its priority fee is below the node's minimum, is
    /// replaced right away instead of failing the send.
    #[rstest]
    #[case::replacement_underpriced("replacement transaction underpriced")]
    #[case::below_minimum_price(
        "transaction gas price below minimum: gas tip cap 10000000, minimum needed 15000000"
    )]
    #[cfg(feature = "kzg")]
    fn a_first_blob_tx_refused_for_its_fees_is_replaced_right_away(
        #[case] rejection: &'static str,
    ) {
        Runner::start(Config::seeded(0), move |ctx| async move {
            let tx_hash = B256::with_last_byte(1);
            let (receipt, block) = mined_receipt(tx_hash, 10);
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            push_blob_pricing(&asserter);
            asserter.push_success(&0u64);
            asserter.push_failure_msg(rejection);
            push_blob_pricing(&asserter);
            asserter.push_success(&tx_hash);
            asserter.push_success(&10u64);
            asserter.push_success(&Some(&receipt));
            asserter.push_success(&Some(&block));
            let mut metrics = blob_send_metrics();
            metrics.expect_record_gas_bump().never();
            metrics.expect_record_blob_tx_landed().with(eq(0.02), eq(0)).times(1).return_const(());
            let manager =
                blob_manager(&ctx, mocked(&asserter), (10_000_000, 10_000_000_000), metrics).await;

            manager.send(blob_candidate()).await.expect("the send should confirm");

            assert_eq!(ctx.now(), Duration::ZERO);
            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
        });
    }

    #[cfg(feature = "kzg")]
    /// A blob tx replacement the node refuses for its fees, as when a version whose
    /// publication got no answer reached the mempool, is replaced right away from the
    /// refused fees.
    #[test]
    fn a_blob_replacement_refused_for_its_fees_is_replaced_right_away() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let tx_hash = B256::with_last_byte(3);
            let (receipt, block) = mined_receipt(tx_hash, 10);
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            push_blob_pricing(&asserter);
            asserter.push_success(&0u64);
            asserter.push_success(&B256::with_last_byte(1));
            asserter.push_success(&1u64);
            asserter.push_success(&Option::<TransactionReceipt>::None);
            // At the resubmission timeout, the replacement is refused and replaced again.
            push_blob_pricing(&asserter);
            asserter.push_failure_msg("replacement transaction underpriced");
            push_blob_pricing(&asserter);
            asserter.push_success(&tx_hash);
            asserter.push_success(&10u64);
            asserter.push_success(&Some(&receipt));
            asserter.push_success(&Some(&block));
            let mut metrics = blob_send_metrics();
            metrics.expect_record_gas_bump().times(1).return_const(());
            metrics.expect_record_blob_tx_landed().with(eq(0.04), eq(1)).times(1).return_const(());
            let manager =
                blob_manager(&ctx, mocked(&asserter), (10_000_000, 10_000_000_000), metrics).await;

            manager.send(blob_candidate()).await.expect("the send should confirm");

            assert_eq!(ctx.now(), BLOB_RESUBMISSION_TIMEOUT);
            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
            assert_eq!(manager.blob_fee_policy.max_priority_fee_per_gas_per_blob(), 36_000_000);
        });
    }

    #[cfg(feature = "kzg")]
    /// A first blob tx version the node already knows, as when the same signed version was
    /// sent before without an answer, is published as it is: no fee is raised.
    #[test]
    fn a_first_blob_tx_already_known_is_published() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let tx_hash = B256::with_last_byte(1);
            let (receipt, block) = mined_receipt(tx_hash, 10);
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            push_blob_pricing(&asserter);
            asserter.push_success(&0u64);
            asserter.push_failure_msg("already known");
            asserter.push_success(&10u64);
            asserter.push_success(&Some(&receipt));
            asserter.push_success(&Some(&block));
            let mut metrics = blob_send_metrics();
            metrics.expect_record_gas_bump().never();
            metrics.expect_record_blob_tx_landed().with(eq(0.01), eq(0)).times(1).return_const(());
            let manager =
                blob_manager(&ctx, mocked(&asserter), (10_000_000, 10_000_000_000), metrics).await;

            manager.send(blob_candidate()).await.expect("the send should confirm");

            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
        });
    }

    #[cfg(feature = "kzg")]
    /// A blob tx version whose publication fails with an RPC error, such as a network error,
    /// is sent again as it is after the publish retry delay: nothing is signed again and no
    /// fee is raised. This holds for a first version and for a version just escalated after a
    /// fee refusal.
    #[rstest]
    #[case::first_version(false, 0.01)]
    #[case::escalated_version(true, 0.02)]
    fn a_blob_tx_publication_failing_on_the_network_resends_the_same_version(
        #[case] escalated: bool,
        #[case] landed_max_priority_fee_per_gas_per_blob_gwei: f64,
    ) {
        Runner::start(Config::seeded(0), move |ctx| async move {
            let tx_hash = B256::with_last_byte(1);
            let (receipt, block) = mined_receipt(tx_hash, 10);
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            push_blob_pricing(&asserter);
            asserter.push_success(&0u64);
            if escalated {
                asserter.push_failure_msg("replacement transaction underpriced");
                push_blob_pricing(&asserter);
            }
            asserter.push_failure_msg("connection reset by peer");
            asserter.push_success(&tx_hash);
            asserter.push_success(&10u64);
            asserter.push_success(&Some(&receipt));
            asserter.push_success(&Some(&block));
            let mut metrics = blob_send_metrics();
            metrics.expect_record_gas_bump().never();
            metrics
                .expect_record_blob_tx_landed()
                .with(eq(landed_max_priority_fee_per_gas_per_blob_gwei), eq(0))
                .times(1)
                .return_const(());
            let manager =
                blob_manager(&ctx, mocked(&asserter), (10_000_000, 10_000_000_000), metrics).await;

            manager.send(blob_candidate()).await.expect("the send should confirm");

            assert_eq!(ctx.now(), manager.config.publish_retry_delay);
            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
        });
    }

    #[cfg(feature = "kzg")]
    /// A blob tx replacement sent again after a network error, which the node then already
    /// knows, is tracked under its own hash, so it is found when it lands.
    #[test]
    fn a_blob_replacement_already_known_on_resend_is_tracked_under_its_own_hash() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let (_, block) = mined_receipt(B256::ZERO, 10);
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            push_blob_pricing(&asserter);
            asserter.push_success(&0u64);
            asserter.push_success(&B256::ZERO);
            asserter.push_success(&1u64);
            // The replacement, signed at the resubmission timeout, reaches the node although
            // its publication fails, and its first poll finds it mined.
            push_blob_pricing(&asserter);
            asserter.push_failure_msg("connection reset by peer");
            asserter.push_failure_msg("already known");
            asserter.push_success(&10u64);
            asserter.push_success(&Some(&block));
            let mut metrics = blob_send_metrics();
            metrics.expect_record_gas_bump().times(1).return_const(());
            metrics.expect_record_blob_tx_landed().with(eq(0.02), eq(1)).times(1).return_const(());
            let polled = Arc::new(Mutex::new(Vec::new()));
            let provider = LandingProvider {
                inner: mocked(&asserter),
                landing: 1,
                polled: Arc::clone(&polled),
            };
            let manager = blob_manager(&ctx, provider, (10_000_000, 10_000_000_000), metrics).await;

            // Polled under the hash of the first version only, the send would never confirm.
            let confirmed = tokio::select! {
                result = manager.send(blob_candidate()) => result.expect("the send should confirm"),
                () = ctx.sleep(3 * BLOB_RESUBMISSION_TIMEOUT) => panic!("the replacement should land"),
            };

            let polled = polled.lock().unwrap().clone();
            assert_eq!(polled.len(), 2, "the replacement is polled under its own hash");
            assert_eq!(confirmed.transaction_hash, polled[1]);
            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
        });
    }

    /// A non-blob tx replacement that the node already knows when resent after a failed bump
    /// is tracked under its own hash, so it is found when it lands.
    #[test]
    fn a_non_blob_replacement_already_known_on_resend_is_tracked_under_its_own_hash() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let resubmission_timeout = Duration::from_secs(10);
            let (_, block) = mined_receipt(B256::ZERO, 10);
            let mut latest: Block = Block::default();
            latest.header.base_fee_per_gas = Some(1_000_000_000);
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            // Initial transaction preparation and publish.
            asserter.push_success(&1_000_000_000u128);
            asserter.push_success(&Some(&latest));
            asserter.push_success(&21_000u64);
            asserter.push_success(&0u64);
            asserter.push_success(&B256::ZERO);
            asserter.push_success(&1u64);
            // First fee bump fails with an RPC error even though the node accepted it.
            asserter.push_success(&1_000_000_000u128);
            asserter.push_success(&Some(&latest));
            asserter.push_success(&21_000u64);
            asserter.push_failure_msg("internal error");
            // Next fee bump re-signs the same replacement and receives "already known".
            asserter.push_success(&1_000_000_000u128);
            asserter.push_success(&Some(&latest));
            asserter.push_success(&21_000u64);
            asserter.push_failure_msg("already known");
            // Receipt poll for the replacement finds it mined.
            asserter.push_success(&10u64);
            asserter.push_success(&Some(&block));
            let polled = Arc::new(Mutex::new(Vec::new()));
            let provider = LandingProvider {
                inner: mocked(&asserter),
                landing: 1,
                polled: Arc::clone(&polled),
            };
            let manager = SimpleTxManager::from_wallet_with_runtime(
                ctx.clone(),
                provider,
                EthereumWallet::from(PrivateKeySigner::random()),
                TxManagerConfig {
                    num_confirmations: 1,
                    resubmission_timeout,
                    receipt_query_interval: Duration::from_secs(60),
                    safe_abort_nonce_too_low_count: 10,
                    ..TxManagerConfig::default()
                },
                1,
                Arc::new(NoopTxMetrics),
            )
            .await
            .expect("should construct manager");

            let candidate =
                TxCandidate { to: Some(Address::with_last_byte(0x42)), ..Default::default() };
            // Polled under the hash of the first version only, the send would never confirm.
            let confirmed = tokio::select! {
                result = manager.send(candidate) => result.expect("the send should confirm"),
                () = ctx.sleep(3 * resubmission_timeout) => panic!("the replacement should land"),
            };

            let polled = polled.lock().unwrap().clone();
            assert_eq!(polled.len(), 2, "the replacement is polled under its own hash");
            assert_eq!(confirmed.transaction_hash, polled[1]);
            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
        });
    }

    /// A first non-blob tx version the node already knows is treated as published: it is polled
    /// under its own hash until confirmed, and its nonce is not recycled.
    #[test]
    fn a_first_non_blob_tx_already_known_confirms_without_recycling_nonce() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let tx_hash = B256::with_last_byte(1);
            let (receipt, block) = mined_receipt(tx_hash, 10);
            let mut latest: Block = Block::default();
            latest.header.base_fee_per_gas = Some(1_000_000_000);
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            asserter.push_success(&1_000_000_000u128);
            asserter.push_success(&Some(&latest));
            asserter.push_success(&21_000u64);
            asserter.push_success(&0u64);
            asserter.push_failure_msg("already known");
            asserter.push_success(&10u64);
            asserter.push_success(&Some(&receipt));
            asserter.push_success(&Some(&block));
            let manager = SimpleTxManager::from_wallet_with_runtime(
                ctx.clone(),
                mocked(&asserter),
                EthereumWallet::from(PrivateKeySigner::random()),
                TxManagerConfig {
                    num_confirmations: 1,
                    receipt_query_interval: Duration::from_secs(60),
                    ..TxManagerConfig::default()
                },
                1,
                Arc::new(NoopTxMetrics),
            )
            .await
            .expect("should construct manager");

            let candidate =
                TxCandidate { to: Some(Address::with_last_byte(0x42)), ..Default::default() };
            let confirmed = manager.send(candidate).await.expect("the send should confirm");

            assert_eq!(confirmed.transaction_hash, tx_hash);
            assert_eq!(
                manager.nonce_manager().next_nonce().await.unwrap().nonce(),
                1,
                "an already-known in-mempool nonce must not be recycled",
            );
            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
        });
    }

    /// Even if a send ends before mining after an initial non-blob `AlreadyKnown`, the in-mempool
    /// nonce is marked published and is not returned to the reuse pool.
    #[test]
    fn a_first_non_blob_tx_already_known_does_not_recycle_nonce_when_aborted() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let mut latest: Block = Block::default();
            latest.header.base_fee_per_gas = Some(1_000_000_000);
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            asserter.push_success(&1_000_000_000u128);
            asserter.push_success(&Some(&latest));
            asserter.push_success(&21_000u64);
            asserter.push_success(&0u64);
            asserter.push_failure_msg("already known");
            asserter.push_success(&1u64);
            asserter.push_success(&Option::<TransactionReceipt>::None);
            let manager = SimpleTxManager::from_wallet_with_runtime(
                ctx.clone(),
                mocked(&asserter),
                EthereumWallet::from(PrivateKeySigner::random()),
                TxManagerConfig {
                    num_confirmations: 1,
                    resubmission_timeout: Duration::from_secs(48),
                    receipt_query_interval: Duration::from_secs(60),
                    ..TxManagerConfig::default()
                },
                1,
                Arc::new(NoopTxMetrics),
            )
            .await
            .expect("should construct manager");
            let candidate =
                TxCandidate { to: Some(Address::with_last_byte(0x42)), ..Default::default() };
            let mut send = Box::pin(manager.send(candidate));
            assert!(futures::poll!(&mut send).is_pending());
            ctx.sleep(Duration::from_secs(1)).await;
            assert!(futures::poll!(&mut send).is_pending());

            manager.close();

            assert_eq!(
                send.await.expect_err("send should abort on close"),
                TxManagerError::ChannelClosed
            );
            assert_eq!(
                manager.nonce_manager().next_nonce().await.unwrap().nonce(),
                1,
                "an already-known in-mempool nonce must not be recycled on abort",
            );
        });
    }

    /// Transport over a mocked client that loses the answers to the publishes at the
    /// positions (from 0) in `lost`, as when the connection breaks after the node got the
    /// transaction: they fail in transport and use no mocked response.
    #[derive(Debug, Clone)]
    struct LosingPublishAnswers {
        inner: MockTransport,
        lost: &'static [usize],
        hang: bool,
        publishes: Arc<AtomicUsize>,
    }

    impl LosingPublishAnswers {
        /// A provider over `asserter` that loses the answers to the publishes in `lost`.
        fn provider(asserter: &Asserter, lost: &'static [usize]) -> RootProvider {
            Self::provider_with_publishes(asserter, lost).0
        }

        /// Like [`Self::provider`], also returning the shared count of `eth_sendRawTransaction`
        /// attempts observed by the transport.
        fn provider_with_publishes(
            asserter: &Asserter,
            lost: &'static [usize],
        ) -> (RootProvider, Arc<AtomicUsize>) {
            let publishes = Arc::default();
            let transport = Self {
                inner: MockTransport::new(asserter.clone()),
                lost,
                hang: false,
                publishes: Arc::clone(&publishes),
            };
            (RootProvider::new(RpcClient::new(transport, true)), publishes)
        }

        /// A provider over `asserter` whose publishes in `lost` hang without answering.
        fn hanging_provider(asserter: &Asserter, lost: &'static [usize]) -> RootProvider {
            let transport = Self {
                inner: MockTransport::new(asserter.clone()),
                lost,
                hang: true,
                publishes: Arc::default(),
            };
            RootProvider::new(RpcClient::new(transport, true))
        }
    }

    impl tower::Service<RequestPacket> for LosingPublishAnswers {
        type Response = ResponsePacket;
        type Error = TransportError;
        type Future = TransportFut<'static>;

        fn poll_ready(&mut self, cx: &mut std::task::Context<'_>) -> Poll<Result<(), Self::Error>> {
            self.inner.poll_ready(cx)
        }

        fn call(&mut self, request: RequestPacket) -> Self::Future {
            if request.method_names().any(|method| method == "eth_sendRawTransaction")
                && self.lost.contains(&self.publishes.fetch_add(1, Ordering::SeqCst))
            {
                if self.hang {
                    return Box::pin(std::future::pending());
                }
                return Box::pin(async { Err(TransportErrorKind::custom_str("connection reset")) });
            }
            self.inner.call(request)
        }
    }

    /// Transport over a mocked client that never answers requests matching `hung_method`,
    /// simulating an RPC call that stays in flight past an outer timeout.
    #[derive(Debug, Clone)]
    struct HangingMethodTransport {
        inner: MockTransport,
        hung_method: &'static str,
    }

    impl HangingMethodTransport {
        /// A provider over `asserter` that stalls requests for `hung_method` forever.
        fn provider(asserter: &Asserter, hung_method: &'static str) -> RootProvider {
            let transport = Self { inner: MockTransport::new(asserter.clone()), hung_method };
            RootProvider::new(RpcClient::new(transport, true))
        }
    }

    impl tower::Service<RequestPacket> for HangingMethodTransport {
        type Response = ResponsePacket;
        type Error = TransportError;
        type Future = TransportFut<'static>;

        fn poll_ready(&mut self, cx: &mut std::task::Context<'_>) -> Poll<Result<(), Self::Error>> {
            self.inner.poll_ready(cx)
        }

        fn call(&mut self, request: RequestPacket) -> Self::Future {
            if request.method_names().any(|method| method == self.hung_method) {
                return Box::pin(std::future::pending());
            }
            self.inner.call(request)
        }
    }

    #[cfg(feature = "kzg")]
    /// A first blob tx version whose publication got no answer is sent again as it is after
    /// the publish retry delay. Whatever the node then answers, the send follows that version,
    /// which may be in a mempool: it confirms when the version lands, and no fee is raised.
    /// A fee refusal, as from a load-balanced backend that never saw the version, does not
    /// replace it, or its receipt would no longer be polled.
    #[rstest]
    #[case::accepted(None)]
    #[case::already_known(Some("already known"))]
    #[case::nonce_too_low(Some("nonce too low"))]
    #[case::refused_for_its_fees(Some("replacement transaction underpriced"))]
    fn a_blob_tx_whose_publication_got_no_answer_is_resent_and_followed(
        #[case] resend_error: Option<&'static str>,
    ) {
        Runner::start(Config::seeded(0), move |ctx| async move {
            let tx_hash = B256::with_last_byte(1);
            let (receipt, block) = mined_receipt(tx_hash, 10);
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            push_blob_pricing(&asserter);
            asserter.push_success(&0u64);
            match resend_error {
                None => asserter.push_success(&tx_hash),
                Some(error) => asserter.push_failure_msg(error),
            }
            asserter.push_success(&10u64);
            asserter.push_success(&Some(&receipt));
            asserter.push_success(&Some(&block));
            let mut metrics = blob_send_metrics();
            metrics.expect_record_gas_bump().never();
            metrics.expect_record_blob_tx_landed().with(eq(0.01), eq(0)).times(1).return_const(());
            let manager = blob_manager(
                &ctx,
                LosingPublishAnswers::provider(&asserter, &[0]),
                (10_000_000, 10_000_000_000),
                metrics,
            )
            .await;

            manager.send(blob_candidate()).await.expect("the send should confirm");

            assert_eq!(ctx.now(), manager.config.publish_retry_delay);
            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
        });
    }

    #[cfg(feature = "kzg")]
    /// A first blob tx version whose publications never get an answer is followed as
    /// published once its resends are used up: the send confirms when it lands.
    #[test]
    fn a_blob_tx_whose_publications_never_get_an_answer_is_followed() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let (receipt, block) = mined_receipt(B256::with_last_byte(1), 10);
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            push_blob_pricing(&asserter);
            asserter.push_success(&0u64);
            asserter.push_success(&10u64);
            asserter.push_success(&Some(&receipt));
            asserter.push_success(&Some(&block));
            let mut metrics = blob_send_metrics();
            metrics.expect_record_gas_bump().never();
            metrics.expect_record_blob_tx_landed().with(eq(0.01), eq(0)).times(1).return_const(());
            let mut manager = blob_manager(
                &ctx,
                LosingPublishAnswers::provider(&asserter, &[0, 1]),
                (10_000_000, 10_000_000_000),
                metrics,
            )
            .await;
            manager.config.publish_max_retries = 1;

            manager.send(blob_candidate()).await.expect("the send should confirm");

            assert_eq!(ctx.now(), manager.config.publish_retry_delay);
            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
        });
    }

    /// A fee bump whose publication got no answer is followed as published: its receipt is
    /// polled under its own hash, so the send confirms when it lands.
    #[test]
    fn a_fee_bump_whose_publication_got_no_answer_is_followed() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let mut block: Block = Block::default();
            block.header.base_fee_per_gas = Some(1_000_000_000);
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            asserter.push_success(&1_000_000_000u128);
            asserter.push_success(&Some(&block));
            asserter.push_success(&21_000u64);
            asserter.push_success(&0u64);
            asserter.push_success(&B256::ZERO);
            asserter.push_success(&1u64);
            // The fee bump, priced at the resubmission timeout, whose answer is lost.
            asserter.push_success(&1_000_000_000u128);
            asserter.push_success(&Some(&block));
            asserter.push_success(&21_000u64);
            asserter.push_success(&10u64);
            // The canonical block of the fee bump.
            asserter.push_success(&Some(&mined_receipt(B256::ZERO, 10).1));
            let mut metrics = blob_send_metrics();
            metrics.expect_record_gas_bump().times(1).return_const(());
            let polled = Arc::new(Mutex::new(Vec::new()));
            let provider = LandingProvider {
                inner: LosingPublishAnswers::provider(&asserter, &[1]),
                landing: 1,
                polled: Arc::clone(&polled),
            };
            let manager = blob_manager(&ctx, provider, (10_000_000, 10_000_000_000), metrics).await;
            let candidate =
                TxCandidate { to: Some(Address::with_last_byte(0x42)), ..Default::default() };

            // Polled under the hash of the first version only, the send would never confirm.
            let confirmed = tokio::select! {
                result = manager.send(candidate) => result.expect("the send should confirm"),
                () = ctx.sleep(3 * BLOB_RESUBMISSION_TIMEOUT) => panic!("the fee bump should land"),
            };

            let polled = polled.lock().unwrap().clone();
            assert_eq!(polled.len(), 2, "the fee bump is polled under its own hash");
            assert_eq!(confirmed.transaction_hash, polled[1]);
            assert_eq!(ctx.now(), BLOB_RESUBMISSION_TIMEOUT);
            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
        });
    }

    #[cfg(feature = "kzg")]
    /// A first blob tx version whose publication fails on the network is not sent again once
    /// the mempool deadline expired during the publish retry delay: the send fails.
    #[test]
    fn a_blob_tx_is_not_resent_after_the_mempool_deadline() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            push_blob_pricing(&asserter);
            asserter.push_success(&0u64);
            asserter.push_failure_msg("connection reset by peer");
            let mut metrics = blob_send_metrics();
            metrics.expect_record_tx_failed().times(1).return_const(());
            let mut manager =
                blob_manager(&ctx, mocked(&asserter), (10_000_000, 10_000_000_000), metrics).await;
            manager.config.tx_not_in_mempool_timeout = Duration::from_secs(1);
            manager.config.publish_retry_delay = Duration::from_secs(2);

            let err = manager.send(blob_candidate()).await.expect_err("the send should fail");

            assert_eq!(err, TxManagerError::MempoolDeadlineExpired);
            assert_eq!(ctx.now(), Duration::from_secs(2));
            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
        });
    }

    #[cfg(feature = "kzg")]
    /// A blob tx version whose publication fails on the network is not sent again once the
    /// manager is closed during the publish retry delay. This holds for a first version and
    /// for a replacement.
    #[rstest]
    #[case::first_version(false)]
    #[case::replacement(true)]
    fn a_blob_tx_is_not_resent_after_the_manager_is_closed(#[case] replacement: bool) {
        Runner::start(Config::seeded(0), move |ctx| async move {
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            push_blob_pricing(&asserter);
            asserter.push_success(&0u64);
            if replacement {
                asserter.push_success(&B256::with_last_byte(1));
                asserter.push_success(&1u64);
                asserter.push_success(&Option::<TransactionReceipt>::None);
                // The replacement, signed at the resubmission timeout.
                push_blob_pricing(&asserter);
            }
            asserter.push_failure_msg("connection reset by peer");
            // The answer a resend would get.
            asserter.push_success(&B256::with_last_byte(2));
            let mut metrics = blob_send_metrics();
            metrics.expect_record_gas_bump().never();
            metrics.expect_record_tx_failed().times(1).return_const(());
            let manager =
                blob_manager(&ctx, mocked(&asserter), (10_000_000, 10_000_000_000), metrics).await;
            let mut send = Box::pin(manager.send(blob_candidate()));
            assert!(futures::poll!(&mut send).is_pending());
            if replacement {
                ctx.sleep(BLOB_RESUBMISSION_TIMEOUT + Duration::from_nanos(1)).await;
                assert!(futures::poll!(&mut send).is_pending());
            }
            assert_eq!(asserter.read_q().len(), 1, "the failed publication should be sent");

            manager.close();

            assert_eq!(
                send.await.expect_err("the send should fail"),
                TxManagerError::ChannelClosed
            );
            assert_eq!(asserter.read_q().len(), 1, "nothing should be sent again");
        });
    }

    #[cfg(feature = "kzg")]
    /// A blob tx whose doubled `max_priority_fee_per_gas` would pass the upper bound is not
    /// replaced: at each resubmission timeout, nothing is read or signed, and the same
    /// version is sent again. Here its publishes get no answer until the endpoint recovers,
    /// as in an outage that outlasts the fee bumps, so the resend is what reaches the node.
    #[test]
    fn a_blob_tx_at_the_upper_bound_is_resent_as_it_is() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            push_blob_pricing(&asserter);
            asserter.push_success(&0u64);
            // The first publish gets no answer, and the send polls its receipt.
            asserter.push_success(&1u64);
            asserter.push_success(&Option::<TransactionReceipt>::None);
            // The resends: the first gets no answer, the second is accepted, the third is known.
            asserter.push_success(&B256::with_last_byte(1));
            asserter.push_failure_msg("already known");
            // What a replacement would read first.
            push_blob_pricing(&asserter);
            let mut metrics = blob_send_metrics();
            metrics.expect_record_gas_bump().never();
            let mut manager = blob_manager(
                &ctx,
                LosingPublishAnswers::provider(&asserter, &[0, 1]),
                (1_000_000_000, 1_000_000_000),
                metrics,
            )
            .await;
            manager.config.publish_max_retries = 0;
            let mut send = Box::pin(manager.send(blob_candidate()));
            assert!(futures::poll!(&mut send).is_pending());

            for _ in 0..3 {
                ctx.sleep(BLOB_RESUBMISSION_TIMEOUT + Duration::from_nanos(1)).await;
                assert!(futures::poll!(&mut send).is_pending());
            }

            assert_eq!(asserter.read_q().len(), 3, "no replacement should be signed");
            assert_eq!(manager.blob_fee_policy.max_priority_fee_per_gas_per_blob(), 1_000_000_000);
        });
    }

    #[cfg(feature = "kzg")]
    /// A first blob tx version the node refuses for its fees, and whose replacement would
    /// pass the upper bound, fails the send: nothing was published, so no receipt can come.
    #[test]
    fn a_first_blob_tx_refused_for_its_fees_at_the_upper_bound_fails_the_send() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            push_blob_pricing(&asserter);
            asserter.push_success(&0u64);
            asserter.push_failure_msg("replacement transaction underpriced");
            let mut metrics = blob_send_metrics();
            metrics.expect_record_gas_bump().never();
            metrics.expect_record_blob_tx_landed().never();
            metrics.expect_record_tx_failed().times(1).return_const(());
            let manager =
                blob_manager(&ctx, mocked(&asserter), (1_000_000_000, 1_000_000_000), metrics)
                    .await;

            let result = manager.send(blob_candidate()).await;

            assert_eq!(
                result.map(|receipt| receipt.transaction_hash),
                Err(TxManagerError::FeeLimitExceeded {
                    fee: 2_000_000_000,
                    ceiling: 1_000_000_000
                })
            );
            assert_eq!(ctx.now(), Duration::ZERO);
            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
        });
    }

    /// A lost tx whose fee-bump gas estimation reverts does not broadcast a doomed reverting
    /// transaction on L1; instead it ends cleanly when `tx_send_timeout` expires.
    #[test]
    fn a_lost_tx_whose_replacement_reverts_does_not_resend_and_stops_at_send_timeout() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let mut latest_block: Block = Block::default();
            latest_block.header.base_fee_per_gas = Some(1_000_000_000);
            let asserter = Asserter::new();
            // Manager init: chain_id.
            asserter.push_success(&1u64);
            // Initial prepare: tip cap, latest block, estimate_gas, nonce.
            asserter.push_success(&1_000_000_000u128);
            asserter.push_success(&Some(&latest_block));
            asserter.push_success(&21_000u64);
            asserter.push_success(&0u64);
            // First publish gets NoAnswer (intercepted by LosingPublishAnswers), then initial
            // receipt poll sees nothing mined yet.
            asserter.push_success(&1u64);
            asserter.push_success(&Option::<TransactionReceipt>::None);
            // Fee bump at 10 s: tip cap, latest block, estimate_gas that reverts on the pending
            // and on the latest block. No resend follows.
            asserter.push_success(&1_000_000_000u128);
            asserter.push_success(&Some(&latest_block));
            asserter.push_failure_msg("execution reverted");
            asserter.push_failure_msg("execution reverted");
            let resubmission_timeout = Duration::from_secs(10);
            let receipt_query_interval = Duration::from_secs(60);
            let tx_send_timeout = Duration::from_secs(15);
            let (provider, publishes) =
                LosingPublishAnswers::provider_with_publishes(&asserter, &[0]);
            let manager = SimpleTxManager::from_wallet_with_runtime(
                ctx.clone(),
                provider,
                EthereumWallet::from(PrivateKeySigner::random()),
                TxManagerConfig {
                    num_confirmations: 1,
                    resubmission_timeout,
                    receipt_query_interval,
                    safe_abort_nonce_too_low_count: 10,
                    tx_send_timeout,
                    ..TxManagerConfig::default()
                },
                1,
                Arc::new(NoopTxMetrics),
            )
            .await
            .expect("should construct manager");

            let err = manager
                .send(TxCandidate { to: Some(Address::with_last_byte(0x42)), ..Default::default() })
                .await
                .expect_err("send should stop at tx_send_timeout without resending reverting tx");

            assert_eq!(err, TxManagerError::SendTimeout);
            assert_eq!(ctx.now(), tx_send_timeout);
            assert_eq!(
                publishes.load(Ordering::SeqCst),
                1,
                "reverting replacement must not resend the transaction",
            );
            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
        });
    }

    // ── should_reset_nonce_on_send_error ───────────────────────────────

    #[rstest]
    #[case::timeout_before_first_publish(
        false,
        Err(TxManagerError::SendTimeout),
        false,
        false,
        false
    )]
    #[case::non_timeout_error_after_publish(
        true,
        Err(TxManagerError::ChannelClosed),
        false,
        false,
        false
    )]
    #[case::timeout_after_publish(true, Err(TxManagerError::SendTimeout), false, false, true)]
    #[case::success(false, Ok(()), false, false, false)]
    #[case::nonce_too_high_no_override(
        false,
        Err(TxManagerError::NonceTooHigh),
        false,
        false,
        false
    )]
    #[case::nonce_too_high_with_override(
        false,
        Err(TxManagerError::NonceTooHigh),
        true,
        false,
        false
    )]
    #[case::nonce_override_timeout(false, Err(TxManagerError::SendTimeout), true, false, false)]
    #[case::nonce_override_pre_publish_error(
        false,
        Err(TxManagerError::ChannelClosed),
        true,
        false,
        false
    )]
    #[case::replace_pending_unpublished(
        false,
        Err(TxManagerError::ReplacementUnderpriced),
        false,
        true,
        true
    )]
    #[case::replace_pending_timeout_before_publish(
        false,
        Err(TxManagerError::SendTimeout),
        false,
        true,
        true
    )]
    #[case::replace_pending_published(true, Err(TxManagerError::ChannelClosed), false, true, false)]
    #[case::replace_pending_success(true, Ok(()), false, true, false)]
    fn should_reset_nonce_on_send_error(
        #[case] has_publish: bool,
        #[case] result: crate::TxManagerResult<()>,
        #[case] has_nonce_override: bool,
        #[case] replaces_pending_tx: bool,
        #[case] expected: bool,
    ) {
        let send_state = crate::SendState::new(3).expect("should create send state");
        if has_publish {
            send_state.record_publish();
        }
        assert_eq!(
            SimpleTxManager::<RootProvider>::should_reset_nonce_on_send_error(
                &result,
                &send_state,
                has_nonce_override,
                replaces_pending_tx,
            ),
            expected,
        );
    }

    /// Rejections proving the nonce is already on chain or in the mempool must
    /// commit the lease instead of returning it for reuse.
    #[rstest]
    #[case::nonce_too_low("nonce too low", TxManagerError::NonceTooLow)]
    #[case::replacement_underpriced(
        "replacement transaction underpriced",
        TxManagerError::ReplacementUnderpriced
    )]
    #[tokio::test]
    async fn occupied_nonce_rejections_commit_lease_without_recycling(
        #[case] rpc_error: &'static str,
        #[case] expected_error: TxManagerError,
    ) {
        let asserter = Asserter::new();
        asserter.push_success(&1u64); // chain_id
        asserter.push_success(&0u64); // get_transaction_count
        asserter.push_failure_msg(rpc_error); // eth_sendRawTransaction
        let provider = ProviderBuilder::new().connect_mocked_client(asserter);
        let wallet = EthereumWallet::from(PrivateKeySigner::random());
        let manager = SimpleTxManager::from_wallet(
            provider,
            wallet,
            TxManagerConfig::default(),
            1,
            Arc::new(NoopTxMetrics),
        )
        .await
        .expect("should construct manager");
        let send_state = SendState::new(3).expect("should construct send state");
        let mut lease = Some(manager.nonce_manager().next_nonce().await.unwrap());
        let envelope = signed_eip1559();
        let raw_tx: Bytes = envelope.encoded_2718().into();

        let err = manager
            .publish_raw_tx(&send_state, &raw_tx, *envelope.tx_hash(), &mut lease)
            .await
            .expect_err("initial publish should fail");
        assert_eq!(err, expected_error);
        assert!(lease.is_none(), "lease must be committed on {expected_error:?}");
        assert!(!send_state.has_published());
        assert_eq!(manager.nonce_manager().next_nonce().await.unwrap().commit(), 1);
    }

    /// Timing out `send()` before publishing returns its nonce without rewinding
    /// concurrent allocations, while timing out `send_async()` during an in-flight
    /// `eth_sendRawTransaction` keeps its reserved nonce committed.
    #[test]
    fn send_timeout_respects_publish_boundary() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let mut block: Block = Block::default();
            block.header.base_fee_per_gas = Some(1_000_000_000);
            let asserter = Asserter::new();
            asserter.push_success(&1u64); // chain_id
            asserter.push_success(&0u64); // send_async reserve_nonce (0)
            asserter.push_success(&1_000_000_000u128); // tip cap
            asserter.push_success(&Some(&block)); // latest block
            asserter.push_success(&21_000u64); // estimate_gas
            asserter.push_success(&1_000_000_000u128); // second send tip cap
            asserter.push_success(&Some(&block)); // second send latest block
            asserter.push_success(&21_000u64); // second send estimate_gas
            asserter.push_failure_msg("nonce too high"); // second send retries until timeout

            let provider = LosingPublishAnswers::hanging_provider(&asserter, &[0]);
            let wallet = EthereumWallet::from(PrivateKeySigner::random());
            let config = TxManagerConfig {
                tx_send_timeout: Duration::from_secs(5),
                network_timeout: Duration::from_secs(60),
                publish_max_retries: 1,
                publish_retry_delay: Duration::from_secs(30),
                ..TxManagerConfig::default()
            };
            let manager = SimpleTxManager::from_wallet_with_runtime(
                ctx.clone(),
                provider,
                wallet,
                config,
                1,
                Arc::new(NoopTxMetrics),
            )
            .await
            .expect("should construct manager");
            let candidate = TxCandidate { to: Some(Address::ZERO), ..Default::default() };

            // send_async hangs in eth_sendRawTransaction and times out: nonce 0 stays committed.
            let handle = manager.send_async(candidate.clone()).await;
            assert_eq!(handle.await, Err(TxManagerError::SendTimeout));
            assert_eq!(manager.nonce_manager().next_nonce().await.unwrap().nonce(), 1);

            // Start a send that gets nonce 1, hits NonceTooHigh, and enters retry sleep.
            let mut timed_out_send = Box::pin(manager.send(candidate));
            tokio::select! {
                biased;
                res = &mut timed_out_send => {
                    panic!("send should sleep on retry before timing out, got {res:?}");
                }
                () = ctx.sleep(Duration::from_secs(1)) => {}
            }
            // Concurrent caller takes nonce 2 while nonce 1 is sleeping.
            let live_2 = manager.nonce_manager().next_nonce().await.unwrap();
            assert_eq!(live_2.nonce(), 2);

            assert_eq!(timed_out_send.await, Err(TxManagerError::SendTimeout));
            assert_eq!(
                manager.nonce_manager().next_nonce().await.unwrap().commit(),
                1,
                "timed-out pre-publish send must return nonce 1",
            );
            assert_eq!(
                manager.nonce_manager().next_nonce().await.unwrap().commit(),
                3,
                "timed-out send must not rewind past concurrent nonce 2",
            );
            live_2.commit();
            assert!(asserter.read_q().is_empty());
        });
    }

    #[test]
    fn send_async_on_closed_manager_skips_nonce_reservation() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let asserter = Asserter::new();
            asserter.push_success(&1u64); // chain_id
            let provider = ProviderBuilder::new().connect_mocked_client(asserter.clone());
            let wallet = EthereumWallet::from(PrivateKeySigner::random());
            let manager = SimpleTxManager::from_wallet_with_runtime(
                ctx,
                provider,
                wallet,
                TxManagerConfig::default(),
                1,
                Arc::new(NoopTxMetrics),
            )
            .await
            .expect("should construct manager");
            manager.close();

            let handle = manager.send_async(TxCandidate::default()).await;
            assert_eq!(handle.await, Err(TxManagerError::ChannelClosed));
            assert!(asserter.read_q().is_empty(), "closed send_async must not query chain nonce");
        });
    }

    /// Dropping an unpolled `send_tx` future carrying a pre-reserved lease must
    /// return its nonce synchronously.
    #[tokio::test]
    async fn dropping_unpolled_send_tx_returns_reserved_lease() {
        let asserter = Asserter::new();
        asserter.push_success(&1u64); // chain_id
        asserter.push_success(&0u64); // reserve_nonce
        let provider = ProviderBuilder::new().connect_mocked_client(asserter);
        let wallet = EthereumWallet::from(PrivateKeySigner::random());
        let manager = SimpleTxManager::from_wallet(
            provider,
            wallet,
            TxManagerConfig::default(),
            1,
            Arc::new(NoopTxMetrics),
        )
        .await
        .expect("should construct manager");

        let lease = manager.nonce_manager().reserve_nonce().await.unwrap();
        assert_eq!(lease.nonce(), 0);
        let unpolled = manager.send_tx(TxCandidate::default(), Some(lease));
        drop(unpolled);

        assert_eq!(manager.nonce_manager().next_nonce().await.unwrap().commit(), 0);
    }

    #[cfg(feature = "kzg")]
    /// Dropping a blob `send()` during a pre-publish retry sleep returns its nonce, whereas
    /// dropping it during a post-`NoAnswer` retry sleep keeps the nonce committed.
    #[rstest]
    #[case::pre_publish_rpc_retry_returns_nonce(false, 0)]
    #[case::post_no_answer_retry_keeps_nonce(true, 1)]
    fn blob_send_drop_during_retry_sleep_respects_publish_ambiguity(
        #[case] lost_answer: bool,
        #[case] expected_next_nonce: u64,
    ) {
        Runner::start(Config::seeded(0), move |ctx| async move {
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            push_blob_pricing(&asserter);
            asserter.push_success(&0u64);
            if !lost_answer {
                asserter.push_failure_msg("temporary rpc failure");
            }
            let mut metrics = blob_send_metrics();
            metrics.expect_record_gas_bump().never();
            metrics.expect_record_blob_tx_landed().never();
            let lost_indices: &[usize] = if lost_answer { &[0] } else { &[] };
            let mut manager = blob_manager(
                &ctx,
                LosingPublishAnswers::provider(&asserter, lost_indices),
                (10_000_000, 10_000_000_000),
                metrics,
            )
            .await;
            manager.config.publish_max_retries = 1;
            manager.config.publish_retry_delay = Duration::from_secs(60);

            tokio::select! {
                biased;
                res = manager.send(blob_candidate()) => {
                    panic!("blob send should sleep on retry before being dropped, got {res:?}")
                }
                () = ctx.sleep(Duration::from_secs(1)) => {}
            }

            let next = manager.nonce_manager().next_nonce().await.expect("should read next nonce");
            assert_eq!(next.nonce(), expected_next_nonce);
            next.commit();
            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
        });
    }

    #[tokio::test]
    async fn send_tx_with_nonce_override_recycles_nonce_when_dropped_before_publish() {
        let anvil = Anvil::new().spawn();
        let url = anvil.endpoint_url();
        let provider = RootProvider::new_http(url);
        let signer: PrivateKeySigner = anvil.keys()[0].clone().into();
        let wallet = EthereumWallet::from(signer);
        let chain_id = anvil.chain_id();

        let manager = SimpleTxManager::from_wallet(
            provider,
            wallet,
            TxManagerConfig::default(),
            chain_id,
            Arc::new(NoopTxMetrics),
        )
        .await
        .expect("should create manager");

        let reserved = manager.nonce_manager().reserve_nonce().await.expect("should reserve nonce");
        assert_eq!(reserved.nonce(), 0);

        let candidate = TxCandidate {
            to: Some(Address::with_last_byte(0x42)),
            value: U256::from(1_000u64),
            ..Default::default()
        };

        // Start send_tx with the pre-reserved nonce and drop it on its first
        // pending await (during fee/gas preparation, well before publish_tx).
        let mut send_fut = Box::pin(manager.send_tx(candidate, Some(reserved)));
        let polled = std::future::poll_fn(|cx| Poll::Ready(send_fut.as_mut().poll(cx))).await;
        assert!(polled.is_pending(), "send_tx should still be preparing before publish");
        drop(send_fut);

        let reused = manager.nonce_manager().next_nonce().await.expect("should reuse nonce");
        assert_eq!(
            reused.nonce(),
            0,
            "pre-reserved nonce must be recycled when send_tx is dropped before publishing"
        );
    }

    #[tokio::test]
    async fn publish_tx_initial_already_known_marks_nonce_non_recyclable() {
        let asserter = Asserter::new();
        asserter.push_success(&1u64); // chain_id
        asserter.push_success(&0u64); // get_transaction_count
        asserter.push_failure_msg("already known"); // eth_sendRawTransaction

        let provider = ProviderBuilder::new().connect_mocked_client(asserter);
        let wallet = EthereumWallet::from(PrivateKeySigner::random());
        let manager = SimpleTxManager::from_wallet(
            provider,
            wallet,
            TxManagerConfig::default(),
            1,
            Arc::new(NoopTxMetrics),
        )
        .await
        .expect("should construct manager");

        let send_state = SendState::new(3).expect("should construct send state");
        let mut lease = Some(manager.nonce_manager().next_nonce().await.unwrap());

        let envelope = signed_eip1559();
        let expected_hash = *envelope.tx_hash();
        let raw_tx: Bytes = envelope.encoded_2718().into();
        let tx_hash = manager
            .publish_raw_tx(&send_state, &raw_tx, expected_hash, &mut lease)
            .await
            .expect("initial already known should treat tx as published");
        assert_eq!(tx_hash, expected_hash);
        assert!(send_state.has_published());
        assert!(
            lease.is_none(),
            "AlreadyKnown confirms the tx is in the mempool, so its nonce must not be recycled"
        );
        assert_eq!(manager.nonce_manager().next_nonce().await.unwrap().commit(), 1);
    }

    #[tokio::test]
    async fn send_tx_when_closed_returns_nonce_override() {
        let (manager, _anvil) = setup().await;
        let reserved = manager.nonce_manager().reserve_nonce().await.expect("should reserve nonce");
        assert_eq!(reserved.nonce(), 0);

        // A concurrent allocation holds the next nonce while the closed send returns its own.
        let held = manager.nonce_manager().next_nonce().await.expect("should lease nonce");
        assert_eq!(held.nonce(), 1);

        manager.close();

        let candidate = TxCandidate {
            to: Some(Address::with_last_byte(0x42)),
            value: U256::from(1_000u64),
            ..Default::default()
        };
        let result = manager.send_tx(candidate, Some(reserved)).await;
        assert_eq!(result, Err(TxManagerError::ChannelClosed));
        drop(held);

        let next = manager.nonce_manager().next_nonce().await.expect("should fetch nonce");
        assert_eq!(next.nonce(), 0, "nonce_override must not be leaked by a closed send_tx");
    }

    #[test]
    fn replacement_underpriced_on_fresh_send_does_not_return_live_nonce() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let asserter = Asserter::new();
            let mut latest_block: Block = Block::default();
            latest_block.header.base_fee_per_gas = Some(1_000_000_000);
            // Chain ID for manager construction.
            asserter.push_success(&1u64);
            // Send 1: pricing, nonce 0, publish succeeds, receipt pending until SendTimeout.
            asserter.push_success(&U256::from(1_000_000_000u64));
            asserter.push_success(&Some(&latest_block));
            asserter.push_success(&21_000u64);
            asserter.push_success(&0u64);
            asserter.push_success(&B256::with_last_byte(1));
            asserter.push_success(&1u64);
            asserter.push_success(&Option::<TransactionReceipt>::None);
            // Send 2 (retry after SendTimeout reset): pricing, refetched nonce 0, occupied error.
            asserter.push_success(&U256::from(1_000_000_000u64));
            asserter.push_success(&Some(&latest_block));
            asserter.push_success(&21_000u64);
            asserter.push_success(&0u64);
            asserter.push_failure_msg("replacement transaction underpriced");

            let config = TxManagerConfig {
                num_confirmations: 1,
                tx_send_timeout: Duration::from_secs(5),
                resubmission_timeout: Duration::from_secs(60),
                receipt_query_interval: Duration::from_secs(60),
                ..TxManagerConfig::default()
            };
            let manager = SimpleTxManager::from_wallet_with_runtime(
                ctx,
                mocked(&asserter),
                EthereumWallet::from(PrivateKeySigner::random()),
                config,
                1,
                Arc::new(NoopTxMetrics),
            )
            .await
            .expect("should construct manager");
            let candidate = TxCandidate {
                to: Some(Address::with_last_byte(0x42)),
                value: U256::from(1),
                gas_limit: 21_000,
                ..Default::default()
            };

            let err = manager.send(candidate.clone()).await.unwrap_err();
            assert_eq!(err, TxManagerError::SendTimeout);

            let err = manager.send(candidate).await.unwrap_err();
            assert_eq!(err, TxManagerError::ReplacementUnderpriced);

            let next = manager.nonce_manager().next_nonce().await.unwrap().nonce();
            assert_eq!(next, 1, "live pending nonce 0 must not be returned to the reuse pool");
            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
        });
    }

    #[rstest]
    #[case::already_known("already known", true, TxManagerError::SendTimeout)]
    #[case::already_imported("already imported", true, TxManagerError::SendTimeout)]
    #[case::replacement_underpriced(
        "replacement transaction underpriced",
        false,
        TxManagerError::ReplacementUnderpriced
    )]
    fn send_async_occupied_nonce_error_does_not_return_live_nonce(
        #[case] rpc_error: &'static str,
        #[case] treated_as_published: bool,
        #[case] expected_err: TxManagerError,
    ) {
        Runner::start(Config::seeded(0), move |ctx| async move {
            let asserter = Asserter::new();
            let mut latest_block: Block = Block::default();
            latest_block.header.base_fee_per_gas = Some(1_000_000_000);
            // Chain ID for manager construction.
            asserter.push_success(&1u64);
            // send_async reserves nonce 0, prepares, and receives an occupied-nonce rejection.
            asserter.push_success(&0u64);
            asserter.push_success(&U256::from(1_000_000_000u64));
            asserter.push_success(&Some(&latest_block));
            asserter.push_success(&21_000u64);
            asserter.push_failure_msg(rpc_error);
            if treated_as_published {
                asserter.push_success(&1u64);
                asserter.push_success(&Option::<TransactionReceipt>::None);
            }

            let manager = SimpleTxManager::from_wallet_with_runtime(
                ctx,
                mocked(&asserter),
                EthereumWallet::from(PrivateKeySigner::random()),
                TxManagerConfig {
                    num_confirmations: 1,
                    tx_send_timeout: Duration::from_secs(5),
                    resubmission_timeout: Duration::from_secs(60),
                    receipt_query_interval: Duration::from_secs(60),
                    ..TxManagerConfig::default()
                },
                1,
                Arc::new(NoopTxMetrics),
            )
            .await
            .expect("should construct manager");
            let candidate = TxCandidate {
                to: Some(Address::with_last_byte(0x42)),
                value: U256::from(1),
                gas_limit: 21_000,
                ..Default::default()
            };

            let err = manager.send_async(candidate).await.await.unwrap_err();
            assert_eq!(err, expected_err);

            let next = manager.nonce_manager().next_nonce().await.unwrap().nonce();
            assert_eq!(next, 1, "live pending nonce 0 must not be returned to the reuse pool");
            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
        });
    }

    #[cfg(feature = "kzg")]
    #[rstest]
    #[case::replacement_underpriced_keeps_nonce("replacement transaction underpriced", 1)]
    #[case::underpriced_returns_nonce("transaction underpriced", 0)]
    fn blob_fee_limit_exceeded_after_initial_rejection_preserves_nonce_occupancy(
        #[case] initial_rejection: &'static str,
        #[case] expected_next_nonce: u64,
    ) {
        Runner::start(Config::seeded(0), move |ctx| async move {
            let asserter = Asserter::new();
            asserter.push_success(&1u64);
            push_blob_pricing(&asserter);
            asserter.push_success(&0u64);
            asserter.push_failure_msg(initial_rejection);
            let mut metrics = blob_send_metrics();
            metrics.expect_record_gas_bump().never();
            metrics.expect_record_blob_tx_landed().never();
            metrics.expect_record_tx_failed().times(1).return_const(());
            let manager =
                blob_manager(&ctx, mocked(&asserter), (1_000_000_000, 1_000_000_000), metrics)
                    .await;

            let result = manager.send(blob_candidate()).await;
            assert_eq!(
                result.map(|receipt| receipt.transaction_hash),
                Err(TxManagerError::FeeLimitExceeded {
                    fee: 2_000_000_000,
                    ceiling: 1_000_000_000,
                }),
            );

            let next = manager.nonce_manager().next_nonce().await.unwrap().nonce();
            assert_eq!(next, expected_next_nonce);
            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
        });
    }

    #[test]
    fn send_timeout_during_in_flight_publish_does_not_return_nonce() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let asserter = Asserter::new();
            let mut latest_block: Block = Block::default();
            latest_block.header.base_fee_per_gas = Some(1_000_000_000);
            // Chain ID for manager construction.
            asserter.push_success(&1u64);
            // send_async reserves nonce 0, prices tx, then hangs inside eth_sendRawTransaction.
            asserter.push_success(&0u64);
            asserter.push_success(&U256::from(1_000_000_000u64));
            asserter.push_success(&Some(&latest_block));
            asserter.push_success(&21_000u64);

            let config = TxManagerConfig {
                tx_send_timeout: Duration::from_secs(5),
                network_timeout: Duration::from_secs(30),
                ..TxManagerConfig::default()
            };
            let manager = SimpleTxManager::from_wallet_with_runtime(
                ctx,
                HangingMethodTransport::provider(&asserter, "eth_sendRawTransaction"),
                EthereumWallet::from(PrivateKeySigner::random()),
                config,
                1,
                Arc::new(NoopTxMetrics),
            )
            .await
            .expect("should construct manager");
            let candidate = TxCandidate {
                to: Some(Address::with_last_byte(0x42)),
                value: U256::from(1),
                gas_limit: 21_000,
                ..Default::default()
            };

            let err = manager.send_async(candidate).await.await.unwrap_err();
            assert_eq!(err, TxManagerError::SendTimeout);

            let next = manager.nonce_manager().next_nonce().await.unwrap().nonce();
            assert_eq!(next, 1, "nonce from a cancelled in-flight publish must not be returned");
            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
        });
    }

    #[test]
    fn send_timeout_before_publish_returns_unused_nonce() {
        Runner::start(Config::seeded(0), |ctx| async move {
            let asserter = Asserter::new();
            let mut latest_block: Block = Block::default();
            latest_block.header.base_fee_per_gas = Some(1_000_000_000);
            // Chain ID for manager construction.
            asserter.push_success(&1u64);
            // send_async reserves nonce 0, gets fee caps, then hangs during eth_estimateGas.
            asserter.push_success(&0u64);
            asserter.push_success(&U256::from(1_000_000_000u64));
            asserter.push_success(&Some(&latest_block));

            let config = TxManagerConfig {
                tx_send_timeout: Duration::from_secs(5),
                network_timeout: Duration::from_secs(30),
                ..TxManagerConfig::default()
            };
            let manager = SimpleTxManager::from_wallet_with_runtime(
                ctx,
                HangingMethodTransport::provider(&asserter, "eth_estimateGas"),
                EthereumWallet::from(PrivateKeySigner::random()),
                config,
                1,
                Arc::new(NoopTxMetrics),
            )
            .await
            .expect("should construct manager");
            let candidate = TxCandidate {
                to: Some(Address::with_last_byte(0x42)),
                value: U256::from(1),
                gas_limit: 21_000,
                ..Default::default()
            };

            let err = manager.send_async(candidate).await.await.unwrap_err();
            assert_eq!(err, TxManagerError::SendTimeout);

            let next = manager.nonce_manager().next_nonce().await.unwrap().nonce();
            assert_eq!(next, 0, "unused nonce timed out before publish should be returned");
            assert!(asserter.read_q().is_empty(), "every mocked response should be used");
        });
    }

    #[tokio::test]
    async fn prepare_with_initial_caps_uses_supplied_caps_on_first_attempt() {
        let (manager, _anvil) = setup().await;
        let candidate = TxCandidate {
            to: Some(Address::with_last_byte(0x42)),
            value: U256::from(1_000u64),
            gas_limit: 0,
            ..Default::default()
        };
        let caps = GasPriceCaps {
            gas_tip_cap: 5_000_000_000_000,
            gas_fee_cap: 15_000_000_000_000,
            raw_gas_fee_cap: 15_000_000_000_000,
        };

        let (prepared, lease) = manager
            .prepare_with_initial_caps(&candidate, None, Some(caps), None, None, None)
            .await
            .expect("should prepare tx using supplied caps");
        if let Some(lease) = lease {
            lease.commit();
        }
        let tx = decode_eip1559(&prepared);

        assert_eq!(tx.to, TxKind::Call(Address::with_last_byte(0x42)));
        assert_eq!(prepared.gas_tip_cap, caps.gas_tip_cap);
        assert_eq!(prepared.gas_fee_cap, caps.gas_fee_cap);
        assert_eq!(tx.max_priority_fee_per_gas, caps.gas_tip_cap);
        assert_eq!(tx.max_fee_per_gas, caps.gas_fee_cap);
        assert!(
            prepared.gas_limit >= 21_000,
            "gas_limit should be >= 21,000 for a value transfer, got {}",
            prepared.gas_limit,
        );
    }

    #[rstest]
    #[case::no_margin(0, 100_000)]
    #[case::twenty_percent_margin(20, 120_000)]
    #[tokio::test]
    async fn prepare_adds_the_candidate_margin_to_the_gas_estimate(
        #[case] gas_estimate_margin_percent: u64,
        #[case] expected_gas_limit: u64,
    ) {
        let asserter = Asserter::new();
        asserter.push_success(&1u64);
        asserter.push_success(&100_000u64);
        let manager = SimpleTxManager::from_wallet(
            mocked(&asserter),
            EthereumWallet::from(PrivateKeySigner::random()),
            TxManagerConfig::default(),
            1,
            Arc::new(NoopTxMetrics),
        )
        .await
        .unwrap();
        let candidate = TxCandidate {
            to: Some(Address::with_last_byte(0x42)),
            gas_estimate_margin_percent,
            ..Default::default()
        };
        let caps = GasPriceCaps { gas_tip_cap: 1, gas_fee_cap: 2, raw_gas_fee_cap: 2 };

        let (prepared, _) = manager
            .prepare_with_initial_caps(&candidate, None, Some(caps), Some(0), None, None)
            .await
            .unwrap();

        assert_eq!(prepared.gas_limit, expected_gas_limit);
        assert_eq!(decode_eip1559(&prepared).gas_limit, expected_gas_limit);
    }
}
