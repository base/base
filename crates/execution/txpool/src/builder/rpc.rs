use core::{fmt::Display, num::NonZeroUsize, slice};
use std::{
    marker::PhantomData,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use alloy_primitives::{Address, Signature, TxHash, keccak256};
use base_bundles::MeterBundleResponse;
use base_mempool_actor::{Mempool, MempoolMode, ReloadCause, Verdict};
use base_observability_events::{
    TransactionEventProducer, TransactionEventType, transaction_event,
};
use jsonrpsee::{
    core::RpcResult,
    proc_macros::rpc,
    types::{ErrorCode, ErrorObjectOwned},
};
use reth_transaction_pool::{
    AddedTransactionOutcome, PoolResult, PoolTransaction, TransactionOrigin, TransactionPool,
    error::{PoolError, PoolErrorKind},
};
use serde_json::{Map, json};
use tracing::debug;

use super::metrics::Metrics as BuilderApiMetrics;
use crate::{
    BasePooledTransaction, InsertResponse, MempoolSnapshot, NoExtensions, PoolRejectionLabel,
    ShadowBatch, ValidatedTransaction, ValidatedTransactionExtensions, ValiditySignatureMetrics,
    ValiditySignatureMode, WireVerdict,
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

/// Most transactions a `base_mempoolSnapshot` page holds, but for one sender's beyond it (a
/// sender holds at most the pool's `max_account_txs`).
pub const MAX_SNAPSHOT_PAGE: NonZeroUsize = NonZeroUsize::new(1000).unwrap();

/// Most bytes of transaction encodings a `base_mempoolSnapshot` page holds, but for one sender's
/// beyond it. Hex in JSON doubles them, so a page stays far below reth's default cap on an RPC
/// response, 160 MB (`--rpc.max-response-size`), even with a full sender of the largest
/// transactions beyond the budget.
pub const MAX_SNAPSHOT_PAGE_BYTES: usize = 8 * 1024 * 1024;

/// EIP-1474's "resource unavailable": what this node's mempool cannot serve in its state.
const RESOURCE_UNAVAILABLE: i32 = -32002;

/// Writes inbound `insertValidatedTransaction` metering into the builder cache.
pub trait InsertMetering: core::fmt::Debug + Send + Sync + 'static {
    /// Stores metering for `tx_hash`.
    fn insert_metering(&self, tx_hash: TxHash, metering: MeterBundleResponse);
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

    /// Answers up to [`MAX_VALIDATED_INSERT_BATCH`] pre-validated transactions from the mempool:
    /// one verdict per transaction, in order, and whether this copy's sequencer leads. Waits for
    /// room in the mempool's checks rather than answering busy, so a caller keeps few batches in
    /// flight. An empty batch answers only whether it leads.
    ///
    /// `gap` says the caller lost transactions for this copy since its last delivered batch.
    /// The copy then loads its peers' pools again, and so it does when it answers a transaction
    /// `notNow` for a reason of its own (busy, state, head moving), since no caller resends
    /// those to a copy that does not lead.
    ///
    /// Only in `--mempool.mode on`. Fails as a whole otherwise, for an oversized batch, or when
    /// any entry does not deserialize as a `ValidatedTransaction`.
    #[method(name = "insertValidatedTransactionsV2")]
    async fn insert_validated_transactions_v2(
        &self,
        txs: Vec<ValidatedTransaction<E>>,
        gap: bool,
    ) -> RpcResult<InsertResponse>;

    /// A page of the mempool, for a starting copy that loads it: the transactions of the
    /// senders above `after`, by sender, each sender's in admission order, whole senders until
    /// the page holds at least `limit` transactions (at most [`MAX_SNAPSHOT_PAGE`]) or
    /// [`MAX_SNAPSHOT_PAGE_BYTES`] of encodings, and where the next page starts. Refused while
    /// the mempool is off or not loaded yet.
    ///
    /// It hands out the whole pool, like the inserts it trusts: serve this API to the other
    /// copies and their forwarders only, never to the public.
    #[method(name = "mempoolSnapshot")]
    async fn mempool_snapshot(
        &self,
        after: Option<Address>,
        limit: usize,
    ) -> RpcResult<MempoolSnapshot>;
}

/// Server implementation of [`BuilderApi`] backed by a transaction pool.
///
/// This handler decodes incoming pre-validated transactions and inserts them
/// directly into the pool without re-validating signatures, since the sender
/// addresses are trusted from the forwarding mempool node.
///
/// With the new mempool in [`MempoolMode::Shadow`], the pool still answers and the mempool gets
/// every transaction too, on a task of its own, to compare the answers. In [`MempoolMode::On`]
/// the mempool answers instead of the pool.
#[derive(Debug)]
pub struct BuilderApiImpl<P, E = NoExtensions> {
    pool: P,
    accept_extensions: bool,
    max_extension_items: usize,
    validity_signature_mode: ValiditySignatureMode,
    metering_cache: Option<Arc<dyn InsertMetering>>,
    mempool: MempoolMode,
    leader: Arc<AtomicBool>,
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
        Self {
            pool,
            accept_extensions: false,
            max_extension_items: 0,
            validity_signature_mode: ValiditySignatureMode::Off,
            metering_cache: None,
            mempool: MempoolMode::Off,
            leader: Arc::default(),
            _extensions: PhantomData,
        }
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
            metering_cache: None,
            mempool: MempoolMode::Off,
            leader: Arc::default(),
            _extensions: PhantomData,
        }
    }

    /// Sets the shared staged validity-signature rollout policy (default: off).
    #[must_use]
    pub const fn with_validity_signature_mode(mut self, mode: ValiditySignatureMode) -> Self {
        self.validity_signature_mode = mode;
        self
    }

    /// Writes inbound metering into the builder cache after the pool accepts the tx.
    #[must_use]
    pub fn with_metering_cache(mut self, cache: Arc<dyn InsertMetering>) -> Self {
        self.metering_cache = Some(cache);
        self
    }

    /// Sets how the new mempool takes part in inserts (default: off).
    #[must_use]
    pub fn with_mempool(mut self, mempool: MempoolMode) -> Self {
        self.mempool = mempool;
        self
    }

    /// Reads whether this copy's sequencer leads from `leader`, the leadership probe's bit
    /// (default: never leads).
    #[must_use]
    pub fn with_leader(mut self, leader: Arc<AtomicBool>) -> Self {
        self.leader = leader;
        self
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
        let shadow = match &self.mempool {
            MempoolMode::Off => None,
            MempoolMode::Shadow(mempool) => Some(ShadowBatch::new(mempool, slice::from_ref(&tx))),
            MempoolMode::On(mempool) => {
                let answer = self.submit(mempool, vec![tx], false).await.pop();
                return answer.and_then(Self::v1_answer).map_or(Ok(()), Err);
            }
        };
        let result = self.insert_one(tx).await;
        if let Some(shadow) = shadow {
            shadow.compare(vec![result.clone().err()]);
        }
        result
    }

    async fn insert_validated_transactions(
        &self,
        txs: Vec<ValidatedTransaction<E>>,
    ) -> RpcResult<Vec<Option<ErrorObjectOwned>>> {
        debug!(txs = txs.len(), "rpc::insert_validated_transactions");
        Self::check_batch_size(txs.len())?;
        let shadow = match &self.mempool {
            MempoolMode::Off => None,
            MempoolMode::Shadow(mempool) => Some(ShadowBatch::new(mempool, &txs)),
            MempoolMode::On(mempool) => {
                let answers = self.submit(mempool, txs, false).await;
                return Ok(answers.into_iter().map(Self::v1_answer).collect());
            }
        };
        let results = self.insert_many(txs).await;
        if let Some(shadow) = shadow {
            shadow.compare(results.clone());
        }
        Ok(results)
    }

    async fn insert_validated_transactions_v2(
        &self,
        txs: Vec<ValidatedTransaction<E>>,
        gap: bool,
    ) -> RpcResult<InsertResponse> {
        debug!(txs = txs.len(), gap, "rpc::insert_validated_transactions_v2");
        Self::check_batch_size(txs.len())?;
        let MempoolMode::On(mempool) = &self.mempool else {
            return Err(ErrorObjectOwned::owned(
                RESOURCE_UNAVAILABLE,
                "the mempool does not answer on this node",
                None::<()>,
            ));
        };
        let answers = self.submit(mempool, txs, true).await;
        let shed = answers
            .iter()
            .any(|answer| matches!(answer, Ok(Verdict::NotNow(why)) if why.is_local()));
        if gap {
            mempool.ask_reload(ReloadCause::Gap);
        } else if shed && !self.leader.load(Ordering::Relaxed) {
            // A follower's verdicts reach nobody, so what it sheds is lost unless it reloads.
            // The leader's reach users, who retry; a reload would only load it more.
            mempool.ask_reload(ReloadCause::Shed);
        }
        let verdicts = answers
            .into_iter()
            .map(|answer| match answer {
                Ok(verdict) => verdict.into(),
                Err(error) => WireVerdict::Final(error.message().to_owned()),
            })
            .collect();
        Ok(InsertResponse { leader: self.leader.load(Ordering::Relaxed), verdicts })
    }

    async fn mempool_snapshot(
        &self,
        after: Option<Address>,
        limit: usize,
    ) -> RpcResult<MempoolSnapshot> {
        let mempool = match &self.mempool {
            MempoolMode::Shadow(mempool) | MempoolMode::On(mempool) if mempool.is_loaded() => {
                mempool
            }
            _ => {
                return Err(ErrorObjectOwned::owned(
                    RESOURCE_UNAVAILABLE,
                    "the mempool is off or not loaded yet",
                    None::<()>,
                ));
            }
        };
        let limit = NonZeroUsize::new(limit).unwrap_or(NonZeroUsize::MIN).min(MAX_SNAPSHOT_PAGE);
        let (records, next) = mempool.page(after, limit, MAX_SNAPSHOT_PAGE_BYTES);
        let txs = records.iter().map(|record| ValidatedTransaction::from(&*record.tx)).collect();
        Ok(MempoolSnapshot { txs, next })
    }
}

impl<P, E> BuilderApiImpl<P, E>
where
    P: TransactionPool<Transaction = BasePooledTransaction> + Send + Sync + 'static,
    E: ValidatedTransactionExtensions<BasePooledTransaction>,
{
    /// Inserts one transaction into the pool.
    async fn insert_one(&self, tx: ValidatedTransaction<E>) -> RpcResult<()> {
        let (origin, pool_tx, metering) = self.prepare_insert(tx)?;
        let (tx_hash, encoded_len) = (*pool_tx.hash(), pool_tx.encoded_length());
        if let Some(result) = self.already_pooled(tx_hash) {
            return self.finish_insert(tx_hash, encoded_len, metering, result);
        }
        let start = Instant::now();
        let result = self.pool.add_transaction(origin, pool_tx).await;
        BuilderApiMetrics::insert_duration().record(start.elapsed().as_secs_f64());
        self.finish_insert(tx_hash, encoded_len, metering, result)
    }

    /// Inserts `txs` into the pool as one batch.
    async fn insert_many(
        &self,
        txs: Vec<ValidatedTransaction<E>>,
    ) -> Vec<Option<ErrorObjectOwned>> {
        let mut results = vec![None; txs.len()];
        let mut admitted = Vec::with_capacity(txs.len());
        let mut batch = Vec::with_capacity(txs.len());
        for (index, tx) in txs.into_iter().enumerate() {
            match self.prepare_insert(tx) {
                Ok((origin, pool_tx, metering)) => {
                    let (tx_hash, encoded_len) = (*pool_tx.hash(), pool_tx.encoded_length());
                    if let Some(result) = self.already_pooled(tx_hash) {
                        results[index] =
                            self.finish_insert(tx_hash, encoded_len, metering, result).err();
                        continue;
                    }
                    admitted.push((index, tx_hash, encoded_len, metering));
                    batch.push((origin, pool_tx));
                }
                Err(error) => results[index] = Some(error),
            }
        }
        let start = Instant::now();
        let outcomes = self.pool.add_transactions_with_origins(batch).await;
        // Each transaction waited for the whole pool batch, as a single insert waits for its own.
        let elapsed = start.elapsed().as_secs_f64();
        for ((index, tx_hash, encoded_len, metering), result) in admitted.into_iter().zip(outcomes)
        {
            BuilderApiMetrics::insert_duration().record(elapsed);
            results[index] = self.finish_insert(tx_hash, encoded_len, metering, result).err();
        }
        results
    }

    /// Answers `txs` from the mempool, in order, and records each answer: the mempool's verdict,
    /// or the error of a transaction this RPC refuses before the mempool sees it. With `wait`, it
    /// waits for room in the mempool's checks instead of answering busy.
    async fn submit(
        &self,
        mempool: &Mempool,
        txs: Vec<ValidatedTransaction<E>>,
        wait: bool,
    ) -> Vec<Result<Verdict, ErrorObjectOwned>> {
        let mut results = vec![Ok(Verdict::Held); txs.len()];
        let mut admitted = Vec::with_capacity(txs.len());
        let mut submissions = Vec::with_capacity(txs.len());
        for (index, tx) in txs.into_iter().enumerate() {
            let submission = tx.submission();
            let validity = &submission.validity;
            let checked = self.check_extensions(&tx.extensions).and_then(|()| {
                self.check_signature(!validity.predicates.is_empty(), validity.signature.as_ref())
            });
            match checked {
                Ok(()) => {
                    admitted.push((index, keccak256(&tx.raw), tx.raw.len(), tx.metering));
                    submissions.push(submission);
                }
                Err(error) => results[index] = Err(error),
            }
        }
        let start = Instant::now();
        let verdicts = if wait {
            mempool.submit_waiting(submissions).await
        } else {
            mempool.submit(submissions).await
        };
        let elapsed = start.elapsed().as_secs_f64();
        for ((index, tx_hash, encoded_len, metering), verdict) in admitted.into_iter().zip(verdicts)
        {
            BuilderApiMetrics::insert_duration().record(elapsed);
            match &verdict {
                Verdict::Held => self.accepted(tx_hash, encoded_len, metering),
                Verdict::NotNow(why) => {
                    self.record_rejection(tx_hash, encoded_len, "mempool_not_now", why, true);
                }
                Verdict::Final(why) => {
                    self.record_rejection(tx_hash, encoded_len, "mempool_final", why, true);
                }
            }
            results[index] = Ok(verdict);
        }
        results
    }

    /// v1's answer to one transaction: `None` where the mempool holds it, a new one or one it
    /// already held, otherwise the error that gives its reason.
    fn v1_answer(answer: Result<Verdict, ErrorObjectOwned>) -> Option<ErrorObjectOwned> {
        match answer {
            Ok(Verdict::Held) => None,
            Ok(Verdict::NotNow(why)) => Some(Self::pool_rejection(&why)),
            Ok(Verdict::Final(why)) => Some(Self::pool_rejection(&why)),
            Err(error) => Some(error),
        }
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
}

impl<P, E> BuilderApiImpl<P, E>
where
    E: ValidatedTransactionExtensions<BasePooledTransaction>,
{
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

    /// Refuses extension data this builder does not take: any while extensions are disabled, or
    /// more items than allowed.
    fn check_extensions(&self, extensions: &E) -> RpcResult<()> {
        if !extensions.is_empty() && !self.accept_extensions {
            BuilderApiMetrics::extension_errors().increment(1);
            return Err(ErrorObjectOwned::owned(
                ErrorCode::InvalidParams.code(),
                "transaction extensions are disabled",
                None::<()>,
            ));
        }
        extensions.validate(self.max_extension_items).map_err(|e| {
            BuilderApiMetrics::extension_errors().increment(1);
            ErrorObjectOwned::owned(ErrorCode::InvalidParams.code(), e.to_string(), None::<()>)
        })
    }

    /// Holds validity predicates and their signature to this builder's signature rollout
    /// policy, and counts the predicates it accepts.
    fn check_signature(
        &self,
        has_predicates: bool,
        signature: Option<&Signature>,
    ) -> RpcResult<()> {
        self.validity_signature_mode.check(has_predicates, signature).map_err(|error| {
            ValiditySignatureMetrics::rejected("builder", error.as_label()).increment(1);
            ErrorObjectOwned::owned(
                ErrorCode::InvalidParams.code(),
                error.to_string(),
                Some(error.as_label()),
            )
        })?;
        if has_predicates {
            let signed = if signature.is_some() { "signed" } else { "unsigned" };
            ValiditySignatureMetrics::accepted("builder", signed).increment(1);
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
        self.check_extensions(&tx.extensions)?;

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
        self.check_signature(
            !pool_tx.validity_conditions().is_empty(),
            pool_tx.validity_signature().as_ref(),
        )?;

        // Extension-bearing transactions remain private so normal P2P gossip
        // cannot propagate the raw transaction without its extension metadata.
        let origin =
            if has_extensions { TransactionOrigin::Private } else { TransactionOrigin::External };
        Ok((origin, pool_tx, metering))
    }

    /// Records the pool's verdict on one prepared transaction and maps it to the RPC result.
    ///
    /// A capacity discard ([`PoolErrorKind::DiscardedOnInsert`]) is counted in `txs_rejected` but
    /// not journaled: a full pool discards on most inserts, and pool occupancy is read from the
    /// aggregate metrics, not from a row per transaction.
    fn finish_insert(
        &self,
        tx_hash: TxHash,
        encoded_len: usize,
        metering: Option<MeterBundleResponse>,
        result: PoolResult<AddedTransactionOutcome>,
    ) -> RpcResult<()> {
        match result {
            Ok(_) => {
                self.accepted(tx_hash, encoded_len, metering);
                Ok(())
            }
            Err(e) => {
                let journal = !matches!(e.kind, PoolErrorKind::DiscardedOnInsert);
                let label = PoolRejectionLabel::from_error(&e);
                Err(self.rejected(tx_hash, encoded_len, label, &e, journal))
            }
        }
    }

    /// Records an accepted transaction: its metering, its event and its count.
    fn accepted(&self, tx_hash: TxHash, encoded_len: usize, metering: Option<MeterBundleResponse>) {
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
    }

    /// Records a rejected transaction, as [`Self::record_rejection`] does, and returns the error
    /// that answers it.
    fn rejected(
        &self,
        tx_hash: TxHash,
        encoded_len: usize,
        label: &'static str,
        error: &dyn Display,
        journal: bool,
    ) -> ErrorObjectOwned {
        self.record_rejection(tx_hash, encoded_len, label, error, journal);
        Self::pool_rejection(error)
    }

    /// Records a rejected transaction: its count under `label` and, when `journal`, its event.
    fn record_rejection(
        &self,
        tx_hash: TxHash,
        encoded_len: usize,
        label: &'static str,
        error: &dyn Display,
        journal: bool,
    ) {
        if journal {
            self.emit_validated_insert_event(
                TransactionEventType::TxpoolValidatedInsertRejected,
                tx_hash,
                || {
                    Map::from_iter([
                        ("rejection_stage".to_string(), json!("pool_insert")),
                        ("encoded_len".to_string(), json!(encoded_len)),
                        ("error".to_string(), json!(error.to_string())),
                    ])
                },
            );
        }
        debug!(tx_hash = %tx_hash, error = %error, "pool rejected transaction");
        BuilderApiMetrics::txs_rejected(label).increment(1);
    }

    /// The error that answers a transaction the pool rejected for `error`.
    fn pool_rejection(error: &dyn Display) -> ErrorObjectOwned {
        ErrorObjectOwned::owned(
            ErrorCode::InternalError.code(),
            format!("pool rejected transaction: {error}"),
            None::<()>,
        )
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
    error.message().ends_with(ALREADY_IMPORTED)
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
    use core::time::Duration;
    use std::sync::{Arc, Mutex};

    use alloy_consensus::{SignableTransaction, TxEip1559};
    use alloy_eips::eip2718::Encodable2718;
    use alloy_primitives::{Address, Bytes, Signature, TxHash, TxKind, U256};
    use alloy_signer::SignerSync;
    use alloy_signer_local::PrivateKeySigner;
    use base_bundles::MeterBundleResponse;
    use base_common_consensus::{BaseTransactionSigned, BaseTypedTransaction, TxDeposit};
    use base_common_genesis::BaseUpgrade;
    use base_mempool_actor::{
        MempoolConfig,
        test_utils::{CHAIN_ID, GWEI, MemoryChain, signer, transfer},
    };
    use base_mempool_check::test_utils::MemoryState;
    use reth_transaction_pool::noop::NoopTransactionPool;

    use super::*;
    use crate::{
        BasePooledTransaction, DEFAULT_MAX_VALIDITY_PREDICATES, NoExtensions, TransactionValidity,
        ValidatedTransaction, ValidityAuthorization, ValidityOperator, ValidityPredicate,
    };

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
        let error = handler
            .insert_validated_transactions_v2(
                vec![tx.clone(); MAX_VALIDATED_INSERT_BATCH + 1],
                false,
            )
            .await
            .unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidParams.code());

        let results =
            handler.insert_validated_transactions(vec![tx; MAX_VALIDATED_INSERT_BATCH]).await;
        assert_eq!(results.unwrap().len(), MAX_VALIDATED_INSERT_BATCH);
    }

    #[tokio::test]
    async fn the_snapshot_and_v2_are_refused_while_the_mempool_is_off() {
        let error = handler().mempool_snapshot(None, 10).await.unwrap_err();
        assert_eq!(error.code(), RESOURCE_UNAVAILABLE);
        let error = handler().insert_validated_transactions_v2(vec![], false).await.unwrap_err();
        assert_eq!(error.code(), RESOURCE_UNAVAILABLE);
    }

    /// v2 asks the mempool to reload its peers' pools on a reported gap, or when a follower
    /// sheds a transaction for a reason of its own; not for a refusal every copy gives alike,
    /// nor for what the leader sheds.
    #[tokio::test]
    async fn v2_asks_for_a_reload_on_a_gap_or_what_a_follower_sheds() {
        let leader = Arc::new(AtomicBool::new(false));
        let chain = Arc::new(MemoryChain::new(MemoryState::default(), BaseUpgrade::Jovian, &[]));
        let (mempool, threads) = Mempool::start(MempoolConfig::new(CHAIN_ID), chain).unwrap();
        let handler = BuilderApiImpl::<_, TransactionValidity>::with_extensions(
            NoopTransactionPool::<BasePooledTransaction>::new(),
            true,
            DEFAULT_MAX_VALIDITY_PREDICATES,
        )
        .with_mempool(MempoolMode::On(mempool.clone()))
        .with_leader(Arc::clone(&leader));
        let asked = || tokio::time::timeout(Duration::from_millis(100), mempool.reload_asked());
        let alice = signer(0);
        let unfunded = ValidatedTransaction {
            sender: alice.address(),
            raw: transfer(&alice, 0, 2 * GWEI, GWEI).raw,
            metering: None,
            extensions: TransactionValidity::default(),
        };
        let not_now = |response: InsertResponse| {
            let [WireVerdict::NotNow(why)] = &response.verdicts[..] else {
                panic!("one notNow verdict: {response:?}");
            };
            why.clone()
        };

        let response = handler.insert_validated_transactions_v2(vec![unfunded.clone()], false);
        assert!(not_now(response.await.unwrap()).contains("insufficient funds"));
        assert!(asked().await.is_err(), "every copy refuses it alike");
        handler.insert_validated_transactions_v2(Vec::new(), true).await.unwrap();
        assert!(asked().await.is_ok(), "a gap asks");

        mempool.stop();
        threads.join().unwrap();
        let response = handler.insert_validated_transactions_v2(vec![unfunded.clone()], false);
        assert!(not_now(response.await.unwrap()).contains("busy"));
        assert!(asked().await.is_ok(), "a stopped mempool sheds what it gets");
        leader.store(true, Ordering::Relaxed);
        let response = handler.insert_validated_transactions_v2(vec![unfunded], false);
        assert!(not_now(response.await.unwrap()).contains("busy"));
        assert!(asked().await.is_err(), "the leader's users retry what it sheds");
    }

    #[tokio::test]
    async fn signed_validity_builder_enforces_flag_and_preserves_ordinary_transactions() {
        let handler = BuilderApiImpl::<_, TransactionValidity>::with_extensions(
            NoopTransactionPool::<BasePooledTransaction>::new(),
            true,
            DEFAULT_MAX_VALIDITY_PREDICATES,
        )
        .with_validity_signature_mode(ValiditySignatureMode::Required);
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
        .with_validity_signature_mode(mode);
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
        .with_validity_signature_mode(mode);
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

    #[test]
    fn already_imported_matches_the_pool_error_display() {
        assert_eq!(ALREADY_IMPORTED, PoolErrorKind::AlreadyImported.to_string());
    }

    /// A duplicate's rejection is recognised as already imported; any other rejection is not.
    #[test]
    fn insert_rejections_are_classified_by_is_already_imported_rejection() {
        let handler = BuilderApiImpl::new(NoopTransactionPool::<BasePooledTransaction>::new());
        let hash = TxHash::repeat_byte(0x11);
        let reject = |kind| handler.finish_insert(hash, 0, None, Err(PoolError::new(hash, kind)));

        let duplicate = reject(PoolErrorKind::AlreadyImported).unwrap_err();
        assert!(is_already_imported_rejection(&duplicate), "{duplicate:?}");
        let underpriced = reject(PoolErrorKind::ReplacementUnderpriced).unwrap_err();
        assert!(!is_already_imported_rejection(&underpriced), "{underpriced:?}");
    }
}
