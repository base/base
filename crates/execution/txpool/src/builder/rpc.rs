use std::{
    marker::PhantomData,
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};

use alloy_consensus::{BlockHeader, Transaction as _};
use alloy_primitives::{Address, TxHash};
use base_bundles::MeterBundleResponse;
use base_observability_events::{
    TransactionEventProducer, TransactionEventType, transaction_event,
};
use jsonrpsee::{
    core::RpcResult,
    proc_macros::rpc,
    types::{ErrorCode, ErrorObjectOwned},
};
use moka::sync::Cache;
use reth_primitives_traits::transaction::error::InvalidTransactionError;
use reth_storage_api::BlockReaderIdExt;
use reth_transaction_pool::{
    AddedTransactionOutcome, PoolResult, PoolTransaction, PriceBumpConfig, TransactionOrigin,
    TransactionPool,
    error::{InvalidPoolTransactionError, PoolError, PoolErrorKind},
};
use serde_json::{Map, json};
use tracing::debug;

use super::metrics::Metrics as BuilderApiMetrics;
use crate::{
    BasePooledTransaction, BasePooledTx, BaseTxPoolError, LimitRejection, NoExtensions,
    PoolRejectionLabel, ValidatedTransaction, ValidatedTransactionExtensions,
    ValidityPoolFullReason, ValidityPredicate, ValidityPredicateError, ValiditySignatureMetrics,
    ValiditySignatureMode,
};

/// Host name of this builder, part of the validated-insert event ID.
///
/// Every mempool node forwards each transaction to all builders, so without it the events from
/// different builders share an ID and the archive keeps only one of them. Empty if the host name
/// cannot be read.
static BUILDER_HOST: LazyLock<String> = LazyLock::new(|| {
    hostname::get().ok().and_then(|name| name.into_string().ok()).unwrap_or_default()
});

/// Most transactions one `base_insertValidatedTransactions` call may carry.
///
/// Equal to the forwarder's cap on an unlimited batch size; forwarders send larger batches as
/// individual calls.
pub const MAX_VALIDATED_INSERT_BATCH: usize = 1024;

/// Maximum time a builder remembers a pool rejection across periodic mempool resends.
///
/// Without [`BuilderApiImpl::with_price_bumps`], replacements go through normal pool admission.
/// Otherwise, the builder replays an underpriced replacement rejection only if the incumbent's
/// hash still matches the recorded hash and the replacement still fails the configured price
/// bump check. Otherwise, the builder retries admission on that resend without waiting for expiry.
pub const REJECTED_INSERT_TTL: Duration = Duration::from_secs(30);

/// Most rejected transactions a builder remembers; see [`REJECTED_INSERT_TTL`].
pub const REJECTED_INSERT_CAPACITY: u64 = 50_000;

/// Writes inbound `insertValidatedTransaction` metering into the builder cache.
pub trait InsertMetering: core::fmt::Debug + Send + Sync + 'static {
    /// Stores metering for `tx_hash`.
    fn insert_metering(&self, tx_hash: TxHash, metering: MeterBundleResponse);
}

/// Builder-local build target used to revalidate validity block bounds.
///
/// Forwarded validity transactions are revalidated against the builder's own
/// head, not the forwarder's, so the builder does not trust a stale or
/// unreachable view of the chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuilderBuildTarget {
    /// Block number the builder's next block would carry.
    pub block_number: u64,
}

impl BuilderBuildTarget {
    /// Creates a build target for the next block at `block_number`.
    pub const fn new(block_number: u64) -> Self {
        Self { block_number }
    }
}

/// Error returned when the builder head cannot be resolved.
#[derive(Debug, thiserror::Error)]
pub enum BuilderHeadError {
    /// Reading the builder's canonical header failed.
    #[error("failed to resolve builder head: {0}")]
    Provider(#[from] reth_errors::ProviderError),
    /// The builder has no canonical header yet.
    #[error("canonical head is unavailable")]
    Unavailable,
}

/// Source of the builder's own canonical head for validity block-bound checks.
#[cfg_attr(test, mockall::automock)]
pub trait BuilderHead: core::fmt::Debug + Send + Sync + 'static {
    /// Returns the builder's next block target.
    fn build_target(&self) -> Result<BuilderBuildTarget, BuilderHeadError>;
}

/// [`BuilderHead`] backed by the node's canonical header provider.
#[derive(Debug, Clone)]
pub struct CanonicalBuilderHead<P> {
    provider: P,
}

impl<P> CanonicalBuilderHead<P> {
    /// Creates a builder head reading the latest canonical header from `provider`.
    pub const fn new(provider: P) -> Self {
        Self { provider }
    }
}

impl<P> BuilderHead for CanonicalBuilderHead<P>
where
    P: BlockReaderIdExt + core::fmt::Debug + Send + Sync + 'static,
{
    fn build_target(&self) -> Result<BuilderBuildTarget, BuilderHeadError> {
        let header = self.provider.latest_header()?.ok_or(BuilderHeadError::Unavailable)?;
        Ok(BuilderBuildTarget::new(header.number().saturating_add(1)))
    }
}

/// RPC interface for submitting pre-validated transactions to a block builder.
///
/// `E` is the wire extension payload; see [`ValidatedTransactionExtensions`].
#[rpc(server, namespace = "base")]
pub trait BuilderApi<E> {
    /// Inserts a single pre-validated transaction into the builder's pool.
    ///
    /// The transaction is EIP-2718 encoded with its sender address pre-recovered,
    /// allowing the builder to skip signature verification.
    ///
    /// Returns an error if decoding or pool insertion fails.
    #[method(name = "insertValidatedTransaction")]
    async fn insert_validated_transaction(&self, tx: ValidatedTransaction<E>) -> RpcResult<()>;

    /// Inserts up to [`MAX_VALIDATED_INSERT_BATCH`] pre-validated transactions in order, as one
    /// pool batch.
    ///
    /// Returns one entry per transaction, in order: `null` where
    /// `base_insertValidatedTransaction` would have succeeded, otherwise the error it would have
    /// returned. Fails as a whole for an oversized batch, or when any entry does not deserialize
    /// as a `ValidatedTransaction`.
    #[method(name = "insertValidatedTransactions")]
    async fn insert_validated_transactions(
        &self,
        txs: Vec<ValidatedTransaction<E>>,
    ) -> RpcResult<Vec<Option<ErrorObjectOwned>>>;
}

/// Server implementation of [`BuilderApi`] backed by a transaction pool.
///
/// This handler decodes incoming pre-validated transactions and inserts them
/// directly into the pool without re-validating signatures, since the sender
/// addresses are trusted from the forwarding mempool node.
#[derive(Debug)]
pub struct BuilderApiImpl<P, E = NoExtensions> {
    pool: P,
    accept_extensions: bool,
    max_extension_items: usize,
    validity_signature_mode: ValiditySignatureMode,
    builder_head: Option<Arc<dyn BuilderHead>>,
    metering_cache: Option<Arc<dyn InsertMetering>>,
    price_bumps: Option<PriceBumpConfig>,
    /// Recent pool rejections of extension-free transactions, with their metric label and, for an
    /// underpriced replacement, the hash occupying the slot when the verdict was recorded.
    rejected: Cache<TxHash, (&'static str, ErrorObjectOwned, Option<TxHash>)>,
    _extensions: PhantomData<E>,
}

impl<P> BuilderApiImpl<P, NoExtensions> {
    /// Creates a new handler backed by the given transaction pool.
    ///
    /// This constructor is defined only for [`NoExtensions`] so that
    /// `BuilderApiImpl::new(pool)` resolves without a type annotation. A single
    /// constructor on the generic impl would leave `E` unconstrained at every
    /// call site (`E0282`), because type-parameter defaults do not participate
    /// in inference for associated-function calls.
    pub fn new(pool: P) -> Self {
        Self::with_extensions(pool, false, 0)
    }
}

impl<P, E> BuilderApiImpl<P, E> {
    /// Creates a new handler carrying the wire extension payload `E`.
    ///
    /// Non-empty extension payloads are rejected unless `accept_extensions` is
    /// explicitly enabled. Extension payloads validate `max_extension_items`
    /// according to their own item semantics.
    pub fn with_extensions(pool: P, accept_extensions: bool, max_extension_items: usize) -> Self {
        Self {
            pool,
            accept_extensions,
            max_extension_items,
            validity_signature_mode: ValiditySignatureMode::Off,
            builder_head: None,
            metering_cache: None,
            price_bumps: None,
            rejected: Cache::builder()
                .max_capacity(REJECTED_INSERT_CAPACITY)
                .time_to_live(REJECTED_INSERT_TTL)
                .build(),
            _extensions: PhantomData,
        }
    }

    /// Enables replacement rejection caching with the pool's configured price bumps.
    /// Without this policy, replacements always go through normal pool admission.
    #[must_use]
    pub const fn with_price_bumps(mut self, price_bumps: PriceBumpConfig) -> Self {
        self.price_bumps = Some(price_bumps);
        self
    }

    /// Sets the shared staged validity-signature rollout policy (default: off).
    #[must_use]
    pub const fn with_validity_signature_mode(mut self, mode: ValiditySignatureMode) -> Self {
        self.validity_signature_mode = mode;
        self
    }

    /// Sets the builder-local head that revalidates forwarded block-number validity bounds.
    #[must_use]
    pub fn with_builder_head(mut self, head: Arc<dyn BuilderHead>) -> Self {
        self.builder_head = Some(head);
        self
    }

    /// Writes inbound metering into the builder cache after the pool accepts the tx.
    #[must_use]
    pub fn with_metering_cache(mut self, cache: Arc<dyn InsertMetering>) -> Self {
        self.metering_cache = Some(cache);
        self
    }

    /// Replaces the remembered-rejection bounds, so tests can observe expiry and eviction.
    #[cfg(test)]
    #[must_use]
    pub fn with_rejected_insert_limits(mut self, capacity: u64, ttl: Duration) -> Self {
        self.rejected = Cache::builder().max_capacity(capacity).time_to_live(ttl).build();
        self
    }

    /// Applies pending evictions to the remembered rejections, which the cache otherwise runs
    /// lazily.
    #[cfg(test)]
    pub fn run_rejected_insert_maintenance(&self) {
        self.rejected.run_pending_tasks();
    }
}

#[async_trait::async_trait]
impl<P, E> BuilderApiServer<E> for BuilderApiImpl<P, E>
where
    P: TransactionPool<Transaction = BasePooledTransaction> + Send + Sync + 'static,
    E: ValidatedTransactionExtensions<BasePooledTransaction>,
{
    async fn insert_validated_transaction(&self, tx: ValidatedTransaction<E>) -> RpcResult<()> {
        debug!(sender = %tx.sender, "rpc::insert_validated_transaction");
        let (origin, pool_tx, metering) = self.prepare_insert(tx)?;
        let (tx_hash, encoded_len) = (*pool_tx.hash(), pool_tx.encoded_length());
        if let Some(result) = self.already_pooled(tx_hash) {
            return self.finish_insert(tx_hash, origin, None, encoded_len, metering, result);
        }
        self.validate_validity_block_expiry(&pool_tx)?;
        if let Some(error) = self.recently_rejected(&pool_tx, origin) {
            return Err(error);
        }
        let slot = Self::protocol_slot(&pool_tx);
        let start = Instant::now();
        let result = self.pool.add_transaction(origin, pool_tx).await;
        BuilderApiMetrics::insert_duration().record(start.elapsed().as_secs_f64());
        self.finish_insert(tx_hash, origin, slot, encoded_len, metering, result)
    }

    async fn insert_validated_transactions(
        &self,
        txs: Vec<ValidatedTransaction<E>>,
    ) -> RpcResult<Vec<Option<ErrorObjectOwned>>> {
        debug!(txs = txs.len(), "rpc::insert_validated_transactions");
        Self::check_batch_size(txs.len())?;
        let mut results = vec![None; txs.len()];
        let mut admitted = Vec::with_capacity(txs.len());
        let mut batch = Vec::with_capacity(txs.len());
        let mut build_target: Option<Result<BuilderBuildTarget, ErrorObjectOwned>> = None;
        for (index, tx) in txs.into_iter().enumerate() {
            match self.prepare_insert(tx) {
                Ok((origin, pool_tx, metering)) => {
                    let (tx_hash, encoded_len) = (*pool_tx.hash(), pool_tx.encoded_length());
                    if let Some(result) = self.already_pooled(tx_hash) {
                        results[index] = self
                            .finish_insert(tx_hash, origin, None, encoded_len, metering, result)
                            .err();
                        continue;
                    }
                    if !pool_tx.validity_conditions().is_empty() {
                        let target = match &build_target {
                            Some(target) => target.clone(),
                            None => {
                                let resolved = self.resolve_builder_build_target();
                                build_target = Some(resolved.clone());
                                resolved
                            }
                        };
                        let target = match target {
                            Ok(target) => target,
                            Err(error) => {
                                results[index] = Some(error);
                                continue;
                            }
                        };
                        if let Err(error) = Self::validate_block_expiry(&pool_tx, target) {
                            results[index] = Some(error);
                            continue;
                        }
                    }
                    if let Some(error) = self.recently_rejected(&pool_tx, origin) {
                        results[index] = Some(error);
                        continue;
                    }
                    let slot = Self::protocol_slot(&pool_tx);
                    admitted.push((index, tx_hash, origin, slot, encoded_len, metering));
                    batch.push((origin, pool_tx));
                }
                Err(error) => results[index] = Some(error),
            }
        }
        let start = Instant::now();
        let outcomes = self.pool.add_transactions_with_origins(batch).await;
        // Each transaction waited for the whole pool batch, as a single insert waits for its own.
        let elapsed = start.elapsed().as_secs_f64();
        for ((index, tx_hash, origin, slot, encoded_len, metering), result) in
            admitted.into_iter().zip(outcomes)
        {
            BuilderApiMetrics::insert_duration().record(elapsed);
            results[index] =
                self.finish_insert(tx_hash, origin, slot, encoded_len, metering, result).err();
        }
        Ok(results)
    }
}

impl<P, E> BuilderApiImpl<P, E>
where
    P: TransactionPool<Transaction = BasePooledTransaction>,
{
    /// Returns the pool's already-imported verdict for a transaction it already holds.
    ///
    /// Every mempool node forwards each transaction to every builder, so most inserts a builder
    /// receives are duplicates. The pool validates a transaction against state before it checks
    /// whether it holds the hash, so answering duplicates here skips that validation and the pool
    /// write lock. A pooled duplicate is reported as already imported even when validation would
    /// now reject it.
    fn already_pooled(&self, tx_hash: TxHash) -> Option<PoolResult<AddedTransactionOutcome>> {
        self.pool
            .contains(&tx_hash)
            .then(|| Err(PoolError::new(tx_hash, PoolErrorKind::AlreadyImported)))
    }

    /// Returns the rejection the pool gave this transaction within the last
    /// [`REJECTED_INSERT_TTL`], counting it as a rejection again.
    ///
    /// Remembered rejections are keyed by transaction hash, which does not cover extensions, so
    /// only extension-free (`External`) inserts are answered from or recorded in them. An
    /// underpriced replacement must still be underpriced against the recorded slot occupant.
    fn recently_rejected(
        &self,
        pool_tx: &BasePooledTransaction,
        origin: TransactionOrigin,
    ) -> Option<ErrorObjectOwned> {
        if origin != TransactionOrigin::External {
            return None;
        }
        let (label, error, incumbent) = self.rejected.get(pool_tx.hash())?;
        if let Some(incumbent) = incumbent {
            // The slot can change between admission and recording the verdict, so even a
            // matching hash is not proof that this transaction was priced against it.
            let current =
                self.pool.get_transaction_by_sender_and_nonce(pool_tx.sender(), pool_tx.nonce())?;
            if *current.hash() != incumbent
                || !current
                    .transaction
                    .is_replacement_underpriced(pool_tx, self.price_bumps.as_ref()?)
            {
                return None;
            }
        }
        BuilderApiMetrics::txs_rejected(label).increment(1);
        Some(error)
    }
}

impl<P, E> BuilderApiImpl<P, E>
where
    P: TransactionPool<Transaction = BasePooledTransaction>,
    E: ValidatedTransactionExtensions<BasePooledTransaction>,
{
    /// Returns the protocol nonce slot `tx` would replace a transaction in, or `None` for a Base
    /// sidecar transaction, which replaces within its nonce channel or replay slot instead.
    fn protocol_slot(tx: &BasePooledTransaction) -> Option<(Address, u64)> {
        (!tx.is_base_tx_sidecar_transaction()).then(|| (tx.sender(), tx.nonce()))
    }

    /// Revalidates a forwarded transaction's validity block bounds against the builder's own
    /// next block target before pool admission. Pool admission also rechecks the bound against
    /// the live canonical head under the admission lock, so a transaction expired by head is
    /// rejected before it can enter the pool or evict a pooled transaction.
    fn validate_validity_block_expiry(&self, pool_tx: &BasePooledTransaction) -> RpcResult<()> {
        if pool_tx.validity_conditions().is_empty() {
            return Ok(());
        }
        let target = self.resolve_builder_build_target()?;
        Self::validate_block_expiry(pool_tx, target)
    }

    /// Returns the builder's next block target from its canonical head.
    fn resolve_builder_build_target(&self) -> RpcResult<BuilderBuildTarget> {
        let Some(head) = &self.builder_head else {
            return Err(ErrorObjectOwned::owned(
                ErrorCode::InternalError.code(),
                "builder head is unavailable to validate validity block expiry",
                None::<()>,
            ));
        };
        head.build_target().map_err(|error| {
            ErrorObjectOwned::owned(ErrorCode::InternalError.code(), error.to_string(), None::<()>)
        })
    }

    /// Checks that a validity-bearing transaction's block bound has not expired at `target`.
    fn validate_block_expiry(
        pool_tx: &BasePooledTransaction,
        target: BuilderBuildTarget,
    ) -> RpcResult<()> {
        ValidityPredicate::validate_block_expiry_floor(
            pool_tx.validity_predicates(),
            target.block_number,
        )
        .map_err(|error| {
            debug!(error = ?error, "rejected validity transaction block expiry at builder insert");
            let class = InsertRejectionClass::from_block_expiry_error(&error);
            ErrorObjectOwned::owned(
                ErrorCode::InvalidParams.code(),
                error.to_string(),
                Some(class.as_str()),
            )
        })
    }

    /// Rejects a `base_insertValidatedTransactions` call carrying more than
    /// [`MAX_VALIDATED_INSERT_BATCH`] transactions, before any of them is processed.
    pub fn check_batch_size(len: usize) -> RpcResult<()> {
        if len > MAX_VALIDATED_INSERT_BATCH {
            return Err(ErrorObjectOwned::owned(
                ErrorCode::InvalidParams.code(),
                format!(
                    "batch of {len} transactions exceeds the limit of {MAX_VALIDATED_INSERT_BATCH}"
                ),
                None::<()>,
            ));
        }
        Ok(())
    }

    /// Checks and decodes one wire transaction into the pool transaction and origin it is
    /// inserted with, plus its metering for [`Self::finish_insert`].
    fn prepare_insert(
        &self,
        tx: ValidatedTransaction<E>,
    ) -> RpcResult<(TransactionOrigin, BasePooledTransaction, Option<MeterBundleResponse>)> {
        let sender = tx.sender;
        let has_extensions = !tx.extensions.is_empty();

        if has_extensions && !self.accept_extensions {
            BuilderApiMetrics::extension_errors().increment(1);
            return Err(ErrorObjectOwned::owned(
                ErrorCode::InvalidParams.code(),
                "transaction extensions are disabled",
                None::<()>,
            ));
        }

        tx.extensions.validate(self.max_extension_items).map_err(|e| {
            BuilderApiMetrics::extension_errors().increment(1);
            ErrorObjectOwned::owned(ErrorCode::InvalidParams.code(), e.to_string(), None::<()>)
        })?;

        // Decode the EIP-2718 bytes, keeping them as the pool transaction's cached encoding so
        // validation and block building do not re-encode the transaction.
        let mut pool_tx =
            BasePooledTransaction::decode_2718_with_sender(tx.raw, sender).map_err(|e| {
                BuilderApiMetrics::decode_errors().increment(1);
                ErrorObjectOwned::owned(
                    ErrorCode::InvalidParams.code(),
                    format!("failed to decode transaction: {e}"),
                    None::<()>,
                )
            })?;
        let metering = tx.metering;
        if let Some(ref metering) = metering {
            pool_tx = pool_tx.with_metering(metering.clone());
        }
        // Attach any extension data carried on the wire. This is a no-op for
        // `NoExtensions`, the default payload.
        // Forwarding mempool nodes are trusted to authorize sidecars at raw ingress.
        let pool_tx = tx.extensions.apply(pool_tx).map_err(|error| {
            BuilderApiMetrics::extension_errors().increment(1);
            ErrorObjectOwned::owned(ErrorCode::InvalidParams.code(), error.to_string(), None::<()>)
        })?;
        // Every extension implementation must obey this builder's local rollout policy.
        let has_validity_predicates = !pool_tx.validity_conditions().is_empty();
        self.validity_signature_mode
            .check(has_validity_predicates, pool_tx.validity_signature().as_ref())
            .map_err(|error| {
                ValiditySignatureMetrics::rejected("builder", error.as_label()).increment(1);
                ErrorObjectOwned::owned(
                    ErrorCode::InvalidParams.code(),
                    error.to_string(),
                    Some(error.as_label()),
                )
            })?;
        if has_validity_predicates {
            ValiditySignatureMetrics::accepted(
                "builder",
                if pool_tx.validity_signature().is_some() { "signed" } else { "unsigned" },
            )
            .increment(1);
        }

        // Extension-bearing transactions remain private so normal P2P gossip
        // cannot propagate the raw transaction without its extension metadata.
        let origin =
            if has_extensions { TransactionOrigin::Private } else { TransactionOrigin::External };
        Ok((origin, pool_tx, metering))
    }

    /// Completes a real pool insert after a test has changed the sender's nonce slot.
    #[cfg(test)]
    pub fn finish_external_insert(
        &self,
        tx: &BasePooledTransaction,
        result: PoolResult<AddedTransactionOutcome>,
    ) -> RpcResult<()> {
        self.finish_insert(
            *tx.hash(),
            TransactionOrigin::External,
            Self::protocol_slot(tx),
            tx.encoded_length(),
            None,
            result,
        )
    }

    /// Records the pool's verdict on one prepared transaction and maps it to the RPC result.
    ///
    /// A capacity discard ([`PoolErrorKind::DiscardedOnInsert`]) is counted in `txs_rejected` but
    /// not journaled: a full pool discards on most inserts, and pool occupancy is read from the
    /// aggregate metrics, not from a row per transaction.
    fn finish_insert(
        &self,
        tx_hash: TxHash,
        origin: TransactionOrigin,
        slot: Option<(Address, u64)>,
        encoded_len: usize,
        metering: Option<MeterBundleResponse>,
        result: PoolResult<AddedTransactionOutcome>,
    ) -> RpcResult<()> {
        match result {
            Ok(_) => {
                if let Some(metering) = metering
                    && let Some(cache) = &self.metering_cache
                {
                    cache.insert_metering(tx_hash, metering);
                }
                self.emit_validated_insert_event(
                    TransactionEventType::TxpoolValidatedInsertAccepted,
                    tx_hash,
                    || Map::from_iter([("encoded_len".to_string(), json!(encoded_len))]),
                );
                debug!(tx_hash = %tx_hash, "inserted validated transaction");
                BuilderApiMetrics::txs_inserted().increment(1);
                Ok(())
            }
            Err(e) => {
                if !matches!(e.kind, PoolErrorKind::DiscardedOnInsert) {
                    self.emit_validated_insert_event(
                        TransactionEventType::TxpoolValidatedInsertRejected,
                        tx_hash,
                        || {
                            Map::from_iter([
                                ("rejection_stage".to_string(), json!("pool_insert")),
                                ("encoded_len".to_string(), json!(encoded_len)),
                                ("error".to_string(), json!(e.to_string())),
                            ])
                        },
                    );
                }
                debug!(tx_hash = %tx_hash, error = %e, "pool rejected transaction");
                let label = PoolRejectionLabel::from_error(&e);
                BuilderApiMetrics::txs_rejected(label).increment(1);
                let class = InsertRejectionClass::from_pool_error(&e);
                let error = ErrorObjectOwned::owned(
                    ErrorCode::InternalError.code(),
                    format!("pool rejected transaction: {e}"),
                    Some(class.as_str()),
                );
                // Only verdicts that hold while the transaction in the sender's slot stays: an
                // underpriced replacement, remembered with that incumbent, and a fee cap below
                // the protocol floor. Validation errors are not remembered: mempool nodes run the
                // same validation, so a lasting disagreement with them is rare, and many such
                // errors depend on state or the head block (funds, nonces, fork activation, gas
                // limit, failed reads). Neither are rejections that depend on what the pool
                // holds, such as slot limits, nor internal errors, discards, or duplicates.
                let incumbent = match e.kind {
                    PoolErrorKind::ReplacementUnderpriced if self.price_bumps.is_some() => slot
                        .and_then(|(sender, nonce)| {
                            self.pool.get_transaction_by_sender_and_nonce(sender, nonce)
                        })
                        .map(|incumbent| Some(*incumbent.hash())),
                    PoolErrorKind::FeeCapBelowMinimumProtocolFeeCap(_) => Some(None),
                    _ => None,
                };
                if origin == TransactionOrigin::External
                    && let Some(incumbent) = incumbent
                {
                    self.rejected.insert(tx_hash, (label, error.clone(), incumbent));
                }
                Err(error)
            }
        }
    }
}

/// End of the message a builder's insert RPC returns for a transaction its pool already holds:
/// the `Display` of [`PoolErrorKind::AlreadyImported`], which the rejection message ends with.
const ALREADY_IMPORTED: &str = "already imported";

/// Returns `true` if `error` is a builder insert rejection for a transaction the builder's pool
/// already holds, which delivered it as surely as an accepted insert.
///
/// The insert RPC reports every pool rejection with the same code, so this matches the end of the
/// message. Tests pin [`ALREADY_IMPORTED`] to the pool error's `Display` and run a real rejection
/// through this check, so a change on either side fails them.
pub fn is_already_imported_rejection(error: &ErrorObjectOwned) -> bool {
    InsertRejectionClass::from_rpc_error(error) == InsertRejectionClass::AlreadyImported
}

/// Structured classification of a builder validated-insert rejection, carried in the JSON-RPC
/// error `data` field.
///
/// Forwarding mempool nodes use this to distinguish delivered duplicates, terminal rejections,
/// capacity/fee-floor discards, head-skew rejections, and transient errors without amplifying
/// rejected validity transactions into a resend storm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InsertRejectionClass {
    /// Destination pool already holds the transaction (equivalent to delivered).
    AlreadyImported,
    /// Same-nonce replacement did not meet the required fee bump (terminal for this hash).
    ReplacementUnderpriced,
    /// Destination pool rejected the transaction due to capacity or fee floor.
    DiscardedOnInsert,
    /// Deterministic transaction invalidity that will not change across blocks.
    PermanentInvalid,
    /// State- or head-dependent rejection that may succeed once the destination catches up.
    HeadDependentInvalid,
    /// Transient provider, rate-limit, or unclassified error.
    Transient,
}

impl InsertRejectionClass {
    /// Static wire label carried in the JSON-RPC error `data` field.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AlreadyImported => "already_imported",
            Self::ReplacementUnderpriced => "replacement_underpriced",
            Self::DiscardedOnInsert => "discarded_on_insert",
            Self::PermanentInvalid => "permanent_invalid",
            Self::HeadDependentInvalid => "head_dependent_invalid",
            Self::Transient => "transient",
        }
    }

    /// Parses a wire label produced by [`Self::as_str`].
    pub fn parse_str(label: &str) -> Option<Self> {
        match label {
            "already_imported" => Some(Self::AlreadyImported),
            "replacement_underpriced" => Some(Self::ReplacementUnderpriced),
            "discarded_on_insert" => Some(Self::DiscardedOnInsert),
            "permanent_invalid" => Some(Self::PermanentInvalid),
            "head_dependent_invalid" => Some(Self::HeadDependentInvalid),
            "transient" => Some(Self::Transient),
            _ => None,
        }
    }

    /// Classifies a pool insertion error.
    pub fn from_pool_error(error: &PoolError) -> Self {
        Self::from_pool_error_kind(&error.kind)
    }

    /// Classifies a [`PoolErrorKind`] for forwarding retry policy.
    pub fn from_pool_error_kind(kind: &PoolErrorKind) -> Self {
        match kind {
            PoolErrorKind::AlreadyImported => Self::AlreadyImported,
            PoolErrorKind::ReplacementUnderpriced
            | PoolErrorKind::ExistingConflictingTransactionType(_, _) => {
                Self::ReplacementUnderpriced
            }
            PoolErrorKind::DiscardedOnInsert | PoolErrorKind::SpammerExceededCapacity(_) => {
                Self::DiscardedOnInsert
            }
            PoolErrorKind::FeeCapBelowMinimumProtocolFeeCap(_) => Self::PermanentInvalid,
            PoolErrorKind::Other(source) => {
                if source.downcast_ref::<ValidityPoolFullReason>().is_some() {
                    return Self::DiscardedOnInsert;
                }
                if let Some(rejection) = source.downcast_ref::<LimitRejection>() {
                    return match rejection {
                        LimitRejection::PaymentLimit => Self::DiscardedOnInsert,
                        LimitRejection::PayerBalance => Self::HeadDependentInvalid,
                    };
                }
                match source.to_string().as_str() {
                    "payer Base transaction payment limit reached" => Self::DiscardedOnInsert,
                    "payer cannot fund another Base transaction" => Self::HeadDependentInvalid,
                    // The readmission guard refuses a remembered hash until the transaction's
                    // last includable block, so resending the same payload cannot succeed.
                    "validity transaction resubmission refused"
                    | "validity transaction resubmission requires a sender signature" => {
                        Self::PermanentInvalid
                    }
                    _ => Self::Transient,
                }
            }
            PoolErrorKind::InvalidTransaction(invalid) => match invalid {
                InvalidPoolTransactionError::MaxTxGasLimitExceeded(_, _)
                | InvalidPoolTransactionError::ExceedsFeeCap { .. }
                | InvalidPoolTransactionError::ExceedsMaxInitCodeSize(_, _)
                | InvalidPoolTransactionError::OversizedData { .. }
                | InvalidPoolTransactionError::Eip2681
                | InvalidPoolTransactionError::Eip4844(_)
                | InvalidPoolTransactionError::IntrinsicGasTooLow => Self::PermanentInvalid,
                InvalidPoolTransactionError::Underpriced
                | InvalidPoolTransactionError::PriorityFeeBelowMinimum { .. } => {
                    Self::DiscardedOnInsert
                }
                InvalidPoolTransactionError::ExceedsGasLimit(_, _)
                | InvalidPoolTransactionError::Overdraft { .. }
                | InvalidPoolTransactionError::Eip7702(_) => Self::HeadDependentInvalid,
                InvalidPoolTransactionError::Other(error) => {
                    match error.as_any().downcast_ref::<BaseTxPoolError>() {
                        Some(
                            BaseTxPoolError::DelegatedValidityTransaction
                            | BaseTxPoolError::DaFootprintExceedsBlockGasLimit { .. }
                            // A reorg that lowers the head can make the bound live again.
                            | BaseTxPoolError::TxBaseValidation {
                                reason: "validity transaction block expiry passed before admission",
                            },
                        ) => Self::HeadDependentInvalid,
                        _ => Self::Transient,
                    }
                }
                InvalidPoolTransactionError::Consensus(consensus) => match consensus {
                    InvalidTransactionError::ChainIdMismatch
                    | InvalidTransactionError::OldLegacyChainId
                    | InvalidTransactionError::GasTooLow
                    | InvalidTransactionError::SignerAccountHasBytecode => Self::PermanentInvalid,
                    InvalidTransactionError::NonceNotConsistent { tx, state } if tx < state => {
                        Self::PermanentInvalid
                    }
                    _ => Self::HeadDependentInvalid,
                },
            },
        }
    }

    /// Classifies a builder-side validity block-expiry rejection.
    ///
    /// An expired bound is head-dependent: a reorg that lowers the builder's head can make it
    /// live again. A missing bound is structural and never changes.
    pub const fn from_block_expiry_error(error: &ValidityPredicateError) -> Self {
        match error {
            ValidityPredicateError::ExpiredBlockBound { .. } => Self::HeadDependentInvalid,
            _ => Self::PermanentInvalid,
        }
    }

    /// Classifies a JSON-RPC error returned by `base_insertValidatedTransaction(s)`.
    ///
    /// Prefers the structured `data` label when emitted by upgraded builders and falls back to
    /// exact legacy `PoolErrorKind` `Display` suffixes for backwards compatibility during rollouts.
    pub fn from_rpc_error(error: &ErrorObjectOwned) -> Self {
        if let Some(raw) = error.data()
            && let Ok(label) = serde_json::from_str::<&str>(raw.get())
            && let Some(class) = Self::parse_str(label)
        {
            return class;
        }
        let msg = error.message();
        if error.code() == ErrorCode::InvalidParams.code()
            && msg.starts_with("failed to decode transaction:")
        {
            return Self::PermanentInvalid;
        }
        if msg.ends_with(ALREADY_IMPORTED) {
            return Self::AlreadyImported;
        }
        if msg.ends_with("insufficient gas price to replace existing transaction")
            || msg.ends_with("replacement transaction underpriced")
        {
            return Self::ReplacementUnderpriced;
        }
        if msg.ends_with("transaction discarded outright due to pool size constraints")
            || msg.ends_with("discarded on insert")
            || msg.contains("txpool is full:")
            || msg.contains("being identified as a spammer")
            || msg.contains("payer Base transaction payment limit reached")
            || msg.contains("payer payment limit reached")
        {
            return Self::DiscardedOnInsert;
        }
        if let Some((_, rest)) = msg.split_once("next nonce ")
            && let Some((state_str, tx_rest)) = rest.split_once(", tx nonce ")
            && let (Ok(state), Ok(tx)) = (
                state_str.parse::<u64>(),
                tx_rest.split(|c: char| !c.is_ascii_digit()).next().unwrap_or("").parse::<u64>(),
            )
        {
            return if tx < state { Self::PermanentInvalid } else { Self::HeadDependentInvalid };
        }
        if msg.contains("below chain minimum")
            || msg.contains("fee cap below minimum")
            || msg.contains("nonce too low")
            || msg.contains("validity transaction resubmission")
            || msg.contains("require a block-number predicate with an upper bound")
        {
            return Self::PermanentInvalid;
        }
        if msg.contains("insufficient funds")
            || msg.contains("overdraws from account")
            || msg.contains("nonce is not consistent")
            || msg.contains("exceeds block gas limit")
            || msg.contains("gas too high")
            || msg.contains("payer cannot fund another Base transaction")
            || msg.contains("payer balance is insufficient for reservation")
            || msg.contains("validity predicates are not allowed on EIP-7702")
            || msg.contains("validity transaction block expiry passed before admission")
            || msg.contains("already expired: last satisfiable block")
        {
            return Self::HeadDependentInvalid;
        }
        Self::Transient
    }
}

impl<P, E> BuilderApiImpl<P, E> {
    /// Emits a validated-insert event, calling `data` for its fields only when an event writer is
    /// configured. Every forwarded transaction reaches here, most of them as rejected duplicates,
    /// and builders with transaction events disabled have no writer.
    fn emit_validated_insert_event(
        &self,
        event_type: TransactionEventType,
        tx_hash: TxHash,
        data: impl FnOnce() -> Map<String, serde_json::Value>,
    ) {
        let _ = transaction_event!(
            producer: TransactionEventProducer::BaseBuilder,
            event_type: event_type,
            tx_hash: tx_hash,
            id: {
                "builder_host" => BUILDER_HOST.as_str(),
                "tx_hash" => format!("{tx_hash:#x}"),
            },
            data: {
                let mut data = data();
                data.entry("rpc_method".to_string())
                    .or_insert_with(|| json!("base_insertValidatedTransaction"));
                data
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use alloy_consensus::{SignableTransaction, TxEip1559};
    use alloy_eips::eip2718::Encodable2718;
    use alloy_primitives::{Address, Bytes, Signature, TxHash, TxKind, U256, keccak256};
    use alloy_signer::SignerSync;
    use alloy_signer_local::PrivateKeySigner;
    use base_bundles::MeterBundleResponse;
    use base_common_consensus::{
        BasePrimitives, BaseTransactionSigned, BaseTypedTransaction, TxDeposit,
    };
    use reth_transaction_pool::{
        error::{Eip7702PoolTransactionError, InvalidPoolTransactionError},
        noop::NoopTransactionPool,
    };

    use super::*;
    use crate::{
        BasePooledTransaction, BaseTxPoolError, DEFAULT_MAX_VALIDITY_PREDICATES, NoExtensions,
        TransactionValidity, ValidatedTransaction, ValidityAuthorization, ValidityOperator,
        ValidityPredicate,
    };

    fn fixed_head(block_number: u64) -> Arc<dyn BuilderHead> {
        let mut head = MockBuilderHead::new();
        head.expect_build_target().returning(move || Ok(BuilderBuildTarget::new(block_number)));
        Arc::new(head)
    }

    fn signed_validity_transaction() -> ValidatedTransaction<TransactionValidity> {
        let signer = PrivateKeySigner::random();
        let tx = TxEip1559 { chain_id: 8453, gas_limit: 21_000, ..Default::default() };
        let signature = signer.sign_hash_sync(&tx.signature_hash()).unwrap();
        let signed =
            BaseTransactionSigned::new_unhashed(BaseTypedTransaction::Eip1559(tx), signature);
        let validity = vec![ValidityPredicate::BlockNumber {
            op: ValidityOperator::LessThanOrEqual,
            value: U256::from(31),
        }];
        let signature = signer
            .sign_hash_sync(&ValidityAuthorization::signing_hash(8453, *signed.hash(), &validity))
            .unwrap();
        ValidatedTransaction {
            sender: signer.address(),
            raw: signed.encoded_2718().into(),
            metering: None,
            extensions: TransactionValidity { validity, validity_signature: Some(signature) },
        }
    }

    #[tokio::test]
    async fn batch_insert_rejects_more_than_the_batch_limit() {
        let handler = BuilderApiImpl::new(NoopTransactionPool::<BasePooledTransaction>::new());
        let tx = ValidatedTransaction {
            sender: Address::ZERO,
            raw: Bytes::from_static(&[0x02]),
            metering: None,
            extensions: NoExtensions::default(),
        };

        let error = handler
            .insert_validated_transactions(vec![tx.clone(); MAX_VALIDATED_INSERT_BATCH + 1])
            .await
            .unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidParams.code());

        let results =
            handler.insert_validated_transactions(vec![tx; MAX_VALIDATED_INSERT_BATCH]).await;
        assert_eq!(results.unwrap().len(), MAX_VALIDATED_INSERT_BATCH);
    }

    #[tokio::test]
    async fn validity_insert_fails_closed_without_builder_head() {
        let handler = BuilderApiImpl::<_, TransactionValidity>::with_extensions(
            NoopTransactionPool::<BasePooledTransaction>::new(),
            true,
            DEFAULT_MAX_VALIDITY_PREDICATES,
        )
        .with_validity_signature_mode(ValiditySignatureMode::Required);
        let tx = signed_validity_transaction();

        let error = handler.insert_validated_transaction(tx.clone()).await.unwrap_err();
        assert_eq!(error.code(), ErrorCode::InternalError.code());
        assert!(error.message().contains("builder head is unavailable"));

        let results = handler.insert_validated_transactions(vec![tx]).await.unwrap();
        let error = results[0].as_ref().expect("validity entry must fail closed");
        assert_eq!(error.code(), ErrorCode::InternalError.code());
        assert!(error.message().contains("builder head is unavailable"));
    }

    #[test]
    fn canonical_builder_head_returns_next_block_number_and_preserves_provider_errors() {
        let provider = reth_provider::test_utils::MockEthProvider::<BasePrimitives>::new();
        let head = CanonicalBuilderHead::new(provider);
        let error = head.build_target().expect_err("an empty provider has no canonical head");
        assert!(
            matches!(
                &error,
                BuilderHeadError::Provider(reth_errors::ProviderError::BestBlockNotFound)
            ),
            "unexpected error: {error:?}"
        );
        assert!(std::error::Error::source(&error).is_some());

        let provider = reth_provider::test_utils::MockEthProvider::<BasePrimitives>::new()
            .with_genesis_block();
        let head = CanonicalBuilderHead::new(provider);
        assert_eq!(head.build_target().unwrap(), BuilderBuildTarget::new(1));
    }

    #[tokio::test]
    async fn signed_validity_builder_enforces_flag_and_preserves_ordinary_transactions() {
        let handler = BuilderApiImpl::<_, TransactionValidity>::with_extensions(
            NoopTransactionPool::<BasePooledTransaction>::new(),
            true,
            DEFAULT_MAX_VALIDITY_PREDICATES,
        )
        .with_validity_signature_mode(ValiditySignatureMode::Required)
        .with_builder_head(fixed_head(1));
        let tx = signed_validity_transaction();
        let error = handler.insert_validated_transaction(tx.clone()).await.unwrap_err();
        assert!(
            error.message().starts_with("pool rejected transaction:"),
            "authorized predicates should reach pool insertion: {error}"
        );
        let mut unsigned = tx.clone();
        unsigned.extensions.validity_signature = None;
        let error = handler.insert_validated_transaction(unsigned).await.unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidParams.code());
        assert_eq!(error.data().unwrap().get(), r#""missing""#);
        let mut ordinary = tx;
        ordinary.extensions = TransactionValidity::default();
        let error = handler.insert_validated_transaction(ordinary).await.unwrap_err();
        assert!(error.message().starts_with("pool rejected transaction:"));
    }

    #[rstest::rstest]
    #[case::off(ValiditySignatureMode::Off)]
    #[case::optional(ValiditySignatureMode::VerifyIfPresent)]
    #[case::required(ValiditySignatureMode::Required)]
    #[tokio::test]
    async fn signed_validity_builder_trusts_forwarded_authorization(
        #[case] mode: ValiditySignatureMode,
        #[values("predicates", "sender", "transaction", "signature")] altered_field: &str,
    ) {
        let handler = BuilderApiImpl::<_, TransactionValidity>::with_extensions(
            NoopTransactionPool::<BasePooledTransaction>::new(),
            true,
            DEFAULT_MAX_VALIDITY_PREDICATES,
        )
        .with_validity_signature_mode(mode)
        .with_builder_head(fixed_head(1));
        let mut tx = signed_validity_transaction();
        match altered_field {
            "predicates" => tx.extensions.validity.push(ValidityPredicate::Balance {
                address: Address::repeat_byte(0x11),
                op: ValidityOperator::Equal,
                value: U256::ZERO,
            }),
            "sender" => tx.sender = Address::ZERO,
            "transaction" => tx.raw = signed_validity_transaction().raw,
            "signature" => {
                tx.extensions.validity_signature =
                    Some(Signature::new(U256::ZERO, U256::ZERO, false));
            }
            _ => unreachable!(),
        }
        let error = handler.insert_validated_transaction(tx).await.unwrap_err();
        assert!(
            error.message().starts_with("pool rejected transaction:"),
            "trusted insert must not re-verify envelope or sidecar signatures: {error}"
        );
    }

    #[rstest::rstest]
    #[case::missing(ValiditySignatureMode::Required, "missing")]
    #[case::unexpected(ValiditySignatureMode::Required, "unexpected")]
    #[case::optional_unexpected(ValiditySignatureMode::VerifyIfPresent, "unexpected")]
    #[tokio::test]
    async fn signature_rejections_have_dedicated_builder_metrics(
        #[case] mode: ValiditySignatureMode,
        #[case] reason: &str,
    ) {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let handler = BuilderApiImpl::<_, TransactionValidity>::with_extensions(
            NoopTransactionPool::<BasePooledTransaction>::new(),
            true,
            DEFAULT_MAX_VALIDITY_PREDICATES,
        )
        .with_validity_signature_mode(mode)
        .with_builder_head(fixed_head(1));
        let mut tx = signed_validity_transaction();
        match reason {
            "missing" => tx.extensions.validity_signature = None,
            "unexpected" => tx.extensions.validity.clear(),
            _ => unreachable!(),
        }
        let error = handler.insert_validated_transaction(tx).await.unwrap_err();
        assert_eq!(serde_json::from_str::<String>(error.data().unwrap().get()).unwrap(), reason);
        let snapshot = snapshotter.snapshot().into_vec();
        assert!(snapshot.iter().any(|(key, _, _, value)| {
            key.key().name() == "txpool.validity_signature.rejected"
                && key.key().labels().any(|l| l.key() == "site" && l.value() == "builder")
                && key.key().labels().any(|l| l.key() == "reason" && l.value() == reason)
                && matches!(value, metrics_util::debugging::DebugValue::Counter(1))
        }));
        assert!(!snapshot.iter().any(|(key, _, _, value)| {
            key.key().name() == "txpool.builder_rpc.extension_errors"
                && matches!(value, metrics_util::debugging::DebugValue::Counter(n) if *n > 0)
        }));
    }

    // ==========================================================================
    // Helper functions for creating test transactions
    // ==========================================================================

    /// Creates a valid EIP-2718 encoded deposit transaction.
    fn create_deposit_tx() -> (Address, Bytes) {
        let sender = Address::repeat_byte(0x42);
        let deposit_tx = TxDeposit {
            source_hash: Default::default(),
            from: sender,
            to: TxKind::Create,
            mint: 0,
            value: U256::ZERO,
            gas_limit: 21000,
            is_system_transaction: false,
            input: Default::default(),
        };
        let signed_tx: BaseTransactionSigned = deposit_tx.into();
        let encoded = signed_tx.encoded_2718();
        (sender, Bytes::from(encoded))
    }

    /// Creates a valid EIP-1559 transaction with a fake signature.
    fn create_eip1559_tx() -> (Address, Bytes) {
        let sender = Address::repeat_byte(0xAB);
        let tx = TxEip1559 {
            chain_id: 1,
            nonce: 0,
            gas_limit: 21000,
            max_fee_per_gas: 100,
            max_priority_fee_per_gas: 10,
            to: TxKind::Call(Address::repeat_byte(0x01)),
            value: U256::from(1000),
            access_list: Default::default(),
            input: Default::default(),
        };
        let sig = Signature::new(U256::from(1), U256::from(2), false);
        let signed = BaseTransactionSigned::new_unhashed(BaseTypedTransaction::Eip1559(tx), sig);
        let encoded = signed.encoded_2718();
        (sender, Bytes::from(encoded))
    }

    fn handler() -> BuilderApiImpl<NoopTransactionPool<BasePooledTransaction>> {
        BuilderApiImpl::new(NoopTransactionPool::<BasePooledTransaction>::new())
    }

    fn validated_transaction<E>(
        sender: Address,
        raw: Bytes,
        extensions: E,
    ) -> ValidatedTransaction<E> {
        ValidatedTransaction { sender, raw, metering: None, extensions }
    }

    // ==========================================================================
    // Wire extension tests
    // ==========================================================================

    /// Extension payload that records whether `apply` ran, and can be told to
    /// fail so the handler's error mapping is observable.
    #[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
    struct TestExtensions {
        #[serde(skip_serializing_if = "Option::is_none", default)]
        reject: Option<bool>,
    }

    impl ValidatedTransactionExtensions<BasePooledTransaction> for TestExtensions {
        fn is_empty(&self) -> bool {
            self.reject.is_none()
        }

        fn extract(
            _tx: &reth_transaction_pool::ValidPoolTransaction<BasePooledTransaction>,
        ) -> Self {
            Self::default()
        }

        fn apply(
            self,
            tx: BasePooledTransaction,
        ) -> Result<BasePooledTransaction, crate::ExtensionError> {
            if self.reject == Some(true) {
                return Err(crate::ExtensionError("rejected by test extension".to_string()));
            }
            Ok(tx)
        }
    }

    fn extension_handler(
        accept_extensions: bool,
    ) -> BuilderApiImpl<NoopTransactionPool<BasePooledTransaction>, TestExtensions> {
        BuilderApiImpl::<_, TestExtensions>::with_extensions(
            NoopTransactionPool::<BasePooledTransaction>::new(),
            accept_extensions,
            usize::MAX,
        )
    }

    #[tokio::test]
    async fn extension_apply_failure_returns_invalid_params() {
        let handler = extension_handler(true);
        let (sender, raw) = create_eip1559_tx();

        let tx = validated_transaction(sender, raw, TestExtensions { reject: Some(true) });

        let err = handler.insert_validated_transaction(tx).await.unwrap_err();
        assert_eq!(
            err.code(),
            ErrorCode::InvalidParams.code(),
            "a failing extension must surface as InvalidParams, not reach the pool"
        );
        assert!(
            err.message().contains("rejected by test extension"),
            "extension error should be propagated: {}",
            err.message()
        );
    }

    #[tokio::test]
    async fn extension_apply_success_reaches_the_pool() {
        let handler = extension_handler(true);
        let (sender, raw) = create_eip1559_tx();

        let tx = validated_transaction(sender, raw, TestExtensions { reject: None });

        let err = handler.insert_validated_transaction(tx).await.unwrap_err();
        // The extension passed, so the request got as far as the noop pool,
        // which rejects everything with an internal error.
        assert_eq!(
            err.code(),
            ErrorCode::InternalError.code(),
            "a passing extension must fall through to pool insertion"
        );
    }

    #[tokio::test]
    async fn disabled_extensions_reject_non_empty_payloads() {
        let handler = extension_handler(false);
        let (sender, raw) = create_eip1559_tx();
        let tx = validated_transaction(sender, raw, TestExtensions { reject: Some(false) });

        let err = handler.insert_validated_transaction(tx).await.unwrap_err();

        assert_eq!(err.code(), ErrorCode::InvalidParams.code());
        assert_eq!(err.message(), "transaction extensions are disabled");
    }

    #[tokio::test]
    async fn disabled_extensions_allow_empty_payloads() {
        let handler = extension_handler(false);
        let (sender, raw) = create_eip1559_tx();
        let tx = validated_transaction(sender, raw, TestExtensions::default());

        let err = handler.insert_validated_transaction(tx).await.unwrap_err();

        assert_eq!(err.code(), ErrorCode::InternalError.code());
    }

    #[tokio::test]
    async fn metering_does_not_require_extension_opt_in() {
        let handler = handler();
        let (sender, raw) = create_eip1559_tx();
        let mut tx = validated_transaction(sender, raw, NoExtensions {});
        tx.metering = Some(MeterBundleResponse::default());

        let err = handler.insert_validated_transaction(tx).await.unwrap_err();

        assert_eq!(
            err.code(),
            ErrorCode::InternalError.code(),
            "metering must not be gated on experimental validity extensions"
        );
    }

    #[derive(Debug, Default)]
    struct RecordingMetering {
        inserted: Mutex<Vec<(TxHash, MeterBundleResponse)>>,
    }

    impl InsertMetering for RecordingMetering {
        fn insert_metering(&self, tx_hash: TxHash, metering: MeterBundleResponse) {
            self.inserted.lock().expect("recording lock").push((tx_hash, metering));
        }
    }

    #[tokio::test]
    async fn rejected_insert_does_not_write_metering_to_the_builder_cache() {
        let cache = Arc::new(RecordingMetering::default());
        let handler = handler().with_metering_cache(Arc::clone(&cache) as Arc<dyn InsertMetering>);
        let (sender, raw) = create_eip1559_tx();
        let mut tx = validated_transaction(sender, raw, NoExtensions {});
        tx.metering = Some(MeterBundleResponse {
            total_gas_used: 21_000,
            total_execution_time_us: 500,
            ..MeterBundleResponse::default()
        });

        let err = handler.insert_validated_transaction(tx).await.unwrap_err();

        assert_eq!(err.code(), ErrorCode::InternalError.code());
        assert!(
            cache.inserted.lock().expect("recording lock").is_empty(),
            "rejected pool inserts must not pollute the builder metering cache"
        );
    }

    #[test]
    fn both_monomorphizations_build_rpc_modules() {
        // The stock call-site shape must keep working untouched...
        let _stock = handler().into_rpc();
        // ...and a custom extension payload must also produce a module.
        let _custom = extension_handler(true).into_rpc();
    }

    // ==========================================================================
    // Decode error tests
    // ==========================================================================

    #[tokio::test]
    async fn decode_invalid_bytes_returns_invalid_params() {
        let handler = handler();

        let tx = validated_transaction(
            Address::repeat_byte(0x01),
            Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef]),
            NoExtensions {},
        );

        let result = handler.insert_validated_transaction(tx).await;
        assert!(result.is_err(), "expected decode error for invalid bytes");

        let err = result.unwrap_err();
        assert_eq!(
            err.code(),
            ErrorCode::InvalidParams.code(),
            "expected InvalidParams error code (-32602)"
        );
        assert!(
            err.message().contains("failed to decode"),
            "error message should mention decode failure: {}",
            err.message()
        );
    }

    #[tokio::test]
    async fn decode_empty_bytes_returns_invalid_params() {
        let handler = handler();

        let tx = validated_transaction(Address::ZERO, Bytes::new(), NoExtensions {});

        let result = handler.insert_validated_transaction(tx).await;
        assert!(result.is_err(), "expected decode error for empty bytes");

        let err = result.unwrap_err();
        assert_eq!(
            err.code(),
            ErrorCode::InvalidParams.code(),
            "expected InvalidParams for empty input"
        );
    }

    #[tokio::test]
    async fn decode_truncated_tx_returns_invalid_params() {
        let handler = handler();

        // Create valid tx then truncate it
        let (sender, full_raw) = create_deposit_tx();
        let truncated = Bytes::from(full_raw[..full_raw.len() / 2].to_vec());

        let tx = validated_transaction(sender, truncated, NoExtensions {});

        let result = handler.insert_validated_transaction(tx).await;
        assert!(result.is_err(), "expected decode error for truncated tx");

        let err = result.unwrap_err();
        assert_eq!(
            err.code(),
            ErrorCode::InvalidParams.code(),
            "truncated tx should fail decoding"
        );
    }

    #[tokio::test]
    async fn decode_invalid_type_byte_returns_invalid_params() {
        let handler = handler();

        // Type byte 0xFF is not a valid EIP-2718 tx type
        let tx = validated_transaction(
            Address::repeat_byte(0x01),
            Bytes::from_static(&[0xFF, 0x01, 0x02, 0x03]),
            NoExtensions {},
        );

        let result = handler.insert_validated_transaction(tx).await;
        assert!(result.is_err(), "expected decode error for invalid type byte");

        let err = result.unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidParams.code());
    }

    #[tokio::test]
    async fn decode_single_byte_returns_invalid_params() {
        let handler = handler();

        // Just the type byte, without a payload.
        let tx = validated_transaction(Address::ZERO, Bytes::from_static(&[0x02]), NoExtensions {});

        let result = handler.insert_validated_transaction(tx).await;
        assert!(result.is_err());

        let err = result.unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidParams.code());
    }

    #[tokio::test]
    async fn decode_legacy_tx_type_byte_returns_invalid_params() {
        let handler = handler();

        // Legacy tx (type 0x00) followed by invalid RLP
        let tx = validated_transaction(
            Address::ZERO,
            Bytes::from_static(&[0x00, 0x01, 0x02]),
            NoExtensions {},
        );

        let result = handler.insert_validated_transaction(tx).await;
        let err = result.unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidParams.code());
    }

    #[tokio::test]
    async fn decode_valid_eip1559_tx() {
        let handler = handler();

        let (sender, raw) = create_eip1559_tx();
        let tx = validated_transaction(sender, raw, NoExtensions {});

        let result = handler.insert_validated_transaction(tx).await;
        let err = result.unwrap_err();
        // Decode should succeed, but the txpool is a noop so it will reject the tx
        // This error code should be InternalError
        assert_eq!(err.code(), ErrorCode::InternalError.code());
    }

    /// A validation error is not remembered, whether it reflects a failed state read, what the
    /// pool holds for the sender, or the head block, so both resends reach the pool. The no-op
    /// pool answers each with an internal pool error, which is not remembered either.
    #[rstest::rstest]
    #[case::failed_state_read(InvalidPoolTransactionError::other(
        BaseTxPoolError::TxBaseValidation { reason: "sender account read failed" }
    ))]
    #[case::delegated_in_flight_limit(InvalidPoolTransactionError::Eip7702(
        Eip7702PoolTransactionError::InflightTxLimitReached
    ))]
    #[case::block_gas_limit(InvalidPoolTransactionError::ExceedsGasLimit(2, 1))]
    #[tokio::test]
    async fn validation_errors_are_not_replayed_to_resends(
        #[case] earlier: InvalidPoolTransactionError,
    ) {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let handler = handler();
        let (sender, raw) = create_eip1559_tx();
        let hash = keccak256(&raw);
        let tx = validated_transaction(sender, raw, NoExtensions {});
        let result = Err(PoolError::new(hash, PoolErrorKind::InvalidTransaction(earlier)));
        handler
            .finish_insert(hash, TransactionOrigin::External, None, 0, None, result)
            .unwrap_err();

        handler.insert_validated_transaction(tx.clone()).await.unwrap_err();
        handler.insert_validated_transaction(tx).await.unwrap_err();

        let pool_inserts = snapshotter.snapshot().into_vec().into_iter().find_map(
            |(key, _, _, value)| match value {
                metrics_util::debugging::DebugValue::Histogram(samples)
                    if key.key().name() == "txpool.builder_rpc.insert_duration" =>
                {
                    Some(samples.len())
                }
                _ => None,
            },
        );
        assert_eq!(pool_inserts, Some(2));
    }

    #[test]
    fn already_imported_matches_the_pool_error_display() {
        assert_eq!(ALREADY_IMPORTED, PoolErrorKind::AlreadyImported.to_string());
    }

    /// A duplicate's rejection is recognised as already imported; any other rejection is not.
    #[test]
    fn insert_rejections_are_classified_by_is_already_imported_rejection() {
        let handler = BuilderApiImpl::new(NoopTransactionPool::<BasePooledTransaction>::new());
        let hash = TxHash::repeat_byte(0x11);
        let reject = |kind| {
            handler.finish_insert(
                hash,
                TransactionOrigin::External,
                None,
                0,
                None,
                Err(PoolError::new(hash, kind)),
            )
        };

        let duplicate = reject(PoolErrorKind::AlreadyImported).unwrap_err();
        assert!(is_already_imported_rejection(&duplicate), "{duplicate:?}");
        let underpriced = reject(PoolErrorKind::ReplacementUnderpriced).unwrap_err();
        assert!(!is_already_imported_rejection(&underpriced), "{underpriced:?}");
    }

    #[test]
    fn insert_rejection_class_roundtrips_through_rpc_error_data_and_legacy_fallback() {
        let handler = BuilderApiImpl::new(NoopTransactionPool::<BasePooledTransaction>::new());
        let hash = TxHash::repeat_byte(0x22);
        let reject = |kind| {
            handler
                .finish_insert(
                    hash,
                    TransactionOrigin::External,
                    None,
                    0,
                    None,
                    Err(PoolError::new(hash, kind)),
                )
                .unwrap_err()
        };

        assert_eq!(
            InsertRejectionClass::from_rpc_error(&reject(PoolErrorKind::AlreadyImported)),
            InsertRejectionClass::AlreadyImported
        );
        assert_eq!(
            InsertRejectionClass::from_rpc_error(&reject(PoolErrorKind::ReplacementUnderpriced)),
            InsertRejectionClass::ReplacementUnderpriced
        );
        assert_eq!(
            InsertRejectionClass::from_rpc_error(&reject(PoolErrorKind::DiscardedOnInsert)),
            InsertRejectionClass::DiscardedOnInsert
        );
        assert_eq!(
            InsertRejectionClass::from_rpc_error(&reject(PoolErrorKind::InvalidTransaction(
                InvalidPoolTransactionError::ExceedsGasLimit(30_000_000, 10_000_000)
            ))),
            InsertRejectionClass::HeadDependentInvalid
        );
        assert_eq!(
            InsertRejectionClass::from_rpc_error(&reject(PoolErrorKind::SpammerExceededCapacity(
                Address::ZERO
            ))),
            InsertRejectionClass::DiscardedOnInsert
        );
        assert_eq!(
            InsertRejectionClass::from_rpc_error(&reject(PoolErrorKind::Other(Box::new(
                ValidityPoolFullReason::InsufficientCapacity
            )))),
            InsertRejectionClass::DiscardedOnInsert
        );
        assert_eq!(
            InsertRejectionClass::from_rpc_error(&reject(PoolErrorKind::Other(Box::new(
                LimitRejection::PaymentLimit
            )))),
            InsertRejectionClass::DiscardedOnInsert
        );
        assert_eq!(
            InsertRejectionClass::from_rpc_error(&reject(PoolErrorKind::Other(Box::new(
                LimitRejection::PayerBalance
            )))),
            InsertRejectionClass::HeadDependentInvalid
        );
        assert_eq!(
            InsertRejectionClass::from_rpc_error(&reject(PoolErrorKind::Other(Box::new(
                std::io::Error::other("payer Base transaction payment limit reached")
            )))),
            InsertRejectionClass::DiscardedOnInsert
        );
        assert_eq!(
            InsertRejectionClass::from_rpc_error(&reject(PoolErrorKind::Other(Box::new(
                std::io::Error::other("payer cannot fund another Base transaction")
            )))),
            InsertRejectionClass::HeadDependentInvalid
        );
        assert_eq!(
            InsertRejectionClass::from_rpc_error(&reject(PoolErrorKind::InvalidTransaction(
                InvalidPoolTransactionError::other(BaseTxPoolError::DelegatedValidityTransaction)
            ))),
            InsertRejectionClass::HeadDependentInvalid
        );
        assert_eq!(
            InsertRejectionClass::from_rpc_error(&reject(PoolErrorKind::InvalidTransaction(
                InvalidPoolTransactionError::other(
                    BaseTxPoolError::DaFootprintExceedsBlockGasLimit {
                        transaction_da_footprint: 20_000_000,
                        block_gas_limit: 10_000_000,
                    }
                )
            ))),
            InsertRejectionClass::HeadDependentInvalid
        );
        assert_eq!(
            InsertRejectionClass::from_rpc_error(&reject(PoolErrorKind::InvalidTransaction(
                InvalidPoolTransactionError::Consensus(InvalidTransactionError::GasTooHigh)
            ))),
            InsertRejectionClass::HeadDependentInvalid
        );
        assert_eq!(
            InsertRejectionClass::from_rpc_error(&reject(PoolErrorKind::InvalidTransaction(
                InvalidPoolTransactionError::Consensus(InvalidTransactionError::TxTypeNotSupported)
            ))),
            InsertRejectionClass::HeadDependentInvalid
        );
        assert_eq!(
            InsertRejectionClass::from_rpc_error(&reject(
                PoolErrorKind::FeeCapBelowMinimumProtocolFeeCap(1)
            )),
            InsertRejectionClass::PermanentInvalid
        );
        assert_eq!(
            InsertRejectionClass::from_rpc_error(&reject(PoolErrorKind::InvalidTransaction(
                InvalidPoolTransactionError::Overdraft {
                    cost: alloy_primitives::U256::from(100),
                    balance: alloy_primitives::U256::from(10),
                }
            ))),
            InsertRejectionClass::HeadDependentInvalid
        );
        assert_eq!(
            InsertRejectionClass::from_rpc_error(&reject(PoolErrorKind::Other(Box::new(
                std::io::Error::other("transient db error")
            )))),
            InsertRejectionClass::Transient
        );

        for kind in [
            PoolErrorKind::AlreadyImported,
            PoolErrorKind::ReplacementUnderpriced,
            PoolErrorKind::DiscardedOnInsert,
            PoolErrorKind::SpammerExceededCapacity(Address::ZERO),
            PoolErrorKind::Other(Box::new(ValidityPoolFullReason::InsufficientCapacity)),
            PoolErrorKind::Other(Box::new(LimitRejection::PaymentLimit)),
            PoolErrorKind::Other(Box::new(LimitRejection::PayerBalance)),
            PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::other(
                BaseTxPoolError::DelegatedValidityTransaction,
            )),
            PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::other(
                BaseTxPoolError::DaFootprintExceedsBlockGasLimit {
                    transaction_da_footprint: 20_000_000,
                    block_gas_limit: 10_000_000,
                },
            )),
            PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::Consensus(
                InvalidTransactionError::GasTooHigh,
            )),
            PoolErrorKind::FeeCapBelowMinimumProtocolFeeCap(1),
            PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::Consensus(
                InvalidTransactionError::NonceNotConsistent { tx: 1, state: 2 },
            )),
            PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::Consensus(
                InvalidTransactionError::NonceNotConsistent { tx: 5, state: 2 },
            )),
            PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::Overdraft {
                cost: alloy_primitives::U256::from(100),
                balance: alloy_primitives::U256::from(10),
            }),
            PoolErrorKind::Other(Box::new(std::io::Error::other(
                "validity transaction resubmission refused",
            ))),
            PoolErrorKind::Other(Box::new(std::io::Error::other(
                "validity transaction resubmission requires a sender signature",
            ))),
            PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::other(
                BaseTxPoolError::TxBaseValidation {
                    reason: "validity transaction block expiry passed before admission",
                },
            )),
        ] {
            let structured = InsertRejectionClass::from_pool_error_kind(&kind);
            let legacy = ErrorObjectOwned::owned(
                ErrorCode::InternalError.code(),
                format!("pool rejected transaction: {kind}"),
                None::<()>,
            );
            assert_eq!(
                InsertRejectionClass::from_rpc_error(&legacy),
                structured,
                "legacy fallback diverged from structured classification for {kind}"
            );
        }

        let rollout_config_err = ErrorObjectOwned::owned(
            ErrorCode::InvalidParams.code(),
            "transaction extensions are disabled",
            None::<()>,
        );
        assert_eq!(
            InsertRejectionClass::from_rpc_error(&rollout_config_err),
            InsertRejectionClass::Transient
        );

        let decode_err = ErrorObjectOwned::owned(
            ErrorCode::InvalidParams.code(),
            "failed to decode transaction: unexpected eof",
            None::<()>,
        );
        assert_eq!(
            InsertRejectionClass::from_rpc_error(&decode_err),
            InsertRejectionClass::PermanentInvalid
        );
    }

    #[test]
    fn validity_readmission_and_expiry_rejections_have_bounded_retry_classes() {
        for (kind, expected) in [
            (
                PoolErrorKind::Other(Box::new(std::io::Error::other(
                    "validity transaction resubmission refused",
                ))),
                InsertRejectionClass::PermanentInvalid,
            ),
            (
                PoolErrorKind::Other(Box::new(std::io::Error::other(
                    "validity transaction resubmission requires a sender signature",
                ))),
                InsertRejectionClass::PermanentInvalid,
            ),
            (
                PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::other(
                    BaseTxPoolError::TxBaseValidation {
                        reason: "validity transaction block expiry passed before admission",
                    },
                )),
                InsertRejectionClass::HeadDependentInvalid,
            ),
            (
                PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::other(
                    BaseTxPoolError::TxBaseValidation {
                        reason: "canonical head unavailable to validate validity block expiry",
                    },
                )),
                InsertRejectionClass::Transient,
            ),
        ] {
            assert_eq!(InsertRejectionClass::from_pool_error_kind(&kind), expected, "{kind}");
        }
    }

    #[tokio::test]
    async fn builder_block_expiry_rejection_carries_its_retry_class() {
        let handler = BuilderApiImpl::<_, TransactionValidity>::with_extensions(
            NoopTransactionPool::<BasePooledTransaction>::new(),
            true,
            DEFAULT_MAX_VALIDITY_PREDICATES,
        )
        .with_validity_signature_mode(ValiditySignatureMode::Required)
        .with_builder_head(fixed_head(32));
        let tx = signed_validity_transaction();

        let single = handler.insert_validated_transaction(tx.clone()).await.unwrap_err();
        let batch = handler.insert_validated_transactions(vec![tx]).await.unwrap();
        let batched = batch[0].clone().expect("expired validity entry must be rejected");
        for error in [single, batched] {
            assert_eq!(error.code(), ErrorCode::InvalidParams.code());
            assert_eq!(
                InsertRejectionClass::from_rpc_error(&error),
                InsertRejectionClass::HeadDependentInvalid
            );
            let legacy = ErrorObjectOwned::owned(error.code(), error.message(), None::<()>);
            assert_eq!(
                InsertRejectionClass::from_rpc_error(&legacy),
                InsertRejectionClass::HeadDependentInvalid
            );
        }

        let missing = ValidityPredicateError::MissingBlockExpiry;
        assert_eq!(
            InsertRejectionClass::from_block_expiry_error(&missing),
            InsertRejectionClass::PermanentInvalid
        );
        let legacy = ErrorObjectOwned::owned(
            ErrorCode::InvalidParams.code(),
            missing.to_string(),
            None::<()>,
        );
        assert_eq!(
            InsertRejectionClass::from_rpc_error(&legacy),
            InsertRejectionClass::PermanentInvalid
        );
    }
}
