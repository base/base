use core::num::NonZeroUsize;
use std::{
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use alloy_primitives::{Address, Signature, TxHash, keccak256};
use base_mempool_actor::{Mempool, MempoolMode, ReloadCause, Verdict};
use base_observability_events::{
    TransactionEventProducer, TransactionEventType, transaction_event,
};
use jsonrpsee::{
    core::RpcResult,
    proc_macros::rpc,
    types::{ErrorCode, ErrorObjectOwned},
};
use serde_json::{Map, json};
use tracing::debug;

use super::metrics::Metrics as BuilderApiMetrics;
use crate::{
    DEFAULT_MAX_VALIDITY_PREDICATES, InsertResponse, MempoolSnapshot, TransactionValidity,
    ValidatedTransaction, ValiditySignatureMetrics, ValiditySignatureMode, WireVerdict,
};

/// Host name of this builder, part of the validated-insert event ID.
///
/// The ingress sends each transaction to every copy, so without it the events from different
/// builders share an ID and the archive keeps only one of them. Empty if the host name cannot be
/// read.
static BUILDER_HOST: LazyLock<String> = LazyLock::new(|| {
    hostname::get().ok().and_then(|name| name.into_string().ok()).unwrap_or_default()
});

/// Most transactions one `base_insertValidatedTransactionsV2` call may carry.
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

/// RPC interface through which the ingress and the other copies reach this copy's mempool.
#[rpc(server, namespace = "base")]
pub trait BuilderApi {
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
        txs: Vec<ValidatedTransaction>,
        gap: bool,
    ) -> RpcResult<InsertResponse>;

    /// A page of the mempool, for a starting copy that loads it: the transactions of the
    /// senders above `after`, by sender, each sender's in admission order, whole senders until
    /// the page holds at least `limit` transactions (at most [`MAX_SNAPSHOT_PAGE`]) or
    /// [`MAX_SNAPSHOT_PAGE_BYTES`] of encodings, and where the next page starts. Refused while
    /// the mempool is off or not loaded yet.
    ///
    /// It hands out the whole pool, like the inserts it trusts: serve this API to the other
    /// copies and the ingress only, never to the public.
    #[method(name = "mempoolSnapshot")]
    async fn mempool_snapshot(
        &self,
        after: Option<Address>,
        limit: usize,
    ) -> RpcResult<MempoolSnapshot>;
}

/// Server implementation of [`BuilderApi`] backed by the new mempool.
///
/// It trusts the sender each transaction carries, which the ingress recovered, and holds the
/// validity predicates to this copy's count limit and signature rollout policy before the
/// mempool checks the transaction. In [`MempoolMode::Off`] it refuses every call.
#[derive(Debug)]
pub struct BuilderApiImpl {
    mempool: MempoolMode,
    max_validity_predicates: usize,
    validity_signature_mode: ValiditySignatureMode,
    leader: Arc<AtomicBool>,
}

impl BuilderApiImpl {
    /// Creates a handler answering from `mempool`, with the default predicate limit, no
    /// signature policy and a sequencer that never leads.
    pub fn new(mempool: MempoolMode) -> Self {
        Self {
            mempool,
            max_validity_predicates: DEFAULT_MAX_VALIDITY_PREDICATES,
            validity_signature_mode: ValiditySignatureMode::Off,
            leader: Arc::default(),
        }
    }

    /// Sets the most validity predicates one transaction may carry.
    #[must_use]
    pub const fn with_max_validity_predicates(mut self, max: usize) -> Self {
        self.max_validity_predicates = max;
        self
    }

    /// Sets the shared staged validity-signature rollout policy (default: off).
    #[must_use]
    pub const fn with_validity_signature_mode(mut self, mode: ValiditySignatureMode) -> Self {
        self.validity_signature_mode = mode;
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
impl BuilderApiServer for BuilderApiImpl {
    async fn insert_validated_transactions_v2(
        &self,
        txs: Vec<ValidatedTransaction>,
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
        let answers = self.submit(mempool, txs).await;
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
            MempoolMode::On(mempool) if mempool.is_loaded() => mempool,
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

impl BuilderApiImpl {
    /// Rejects a call carrying more than [`MAX_VALIDATED_INSERT_BATCH`] transactions, before
    /// any of them is processed.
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

    /// Answers `txs` from the mempool, in order, and records each answer: the mempool's verdict,
    /// or the error of a transaction this RPC refuses before the mempool sees it. It waits for
    /// room in the mempool's checks instead of answering busy.
    async fn submit(
        &self,
        mempool: &Mempool,
        txs: Vec<ValidatedTransaction>,
    ) -> Vec<Result<Verdict, ErrorObjectOwned>> {
        let mut results = vec![Ok(Verdict::Held); txs.len()];
        let mut admitted = Vec::with_capacity(txs.len());
        let mut submissions = Vec::with_capacity(txs.len());
        for (index, tx) in txs.into_iter().enumerate() {
            match self.check_validity(&tx.validity) {
                Ok(()) => {
                    admitted.push((index, keccak256(&tx.raw), tx.raw.len()));
                    submissions.push(tx.submission());
                }
                Err(error) => results[index] = Err(error),
            }
        }
        let start = Instant::now();
        let verdicts = mempool.submit_waiting(submissions).await;
        let elapsed = start.elapsed().as_secs_f64();
        for ((index, tx_hash, encoded_len), verdict) in admitted.into_iter().zip(verdicts) {
            BuilderApiMetrics::insert_duration().record(elapsed);
            match &verdict {
                Verdict::Held => Self::accepted(tx_hash, encoded_len),
                Verdict::NotNow(why) => {
                    Self::rejected(tx_hash, encoded_len, "mempool_not_now", why);
                }
                Verdict::Final(why) => Self::rejected(tx_hash, encoded_len, "mempool_final", why),
            }
            results[index] = Ok(verdict);
        }
        results
    }

    /// Holds a transaction's validity predicates to this copy's count limit and signature
    /// rollout policy, and counts the predicates it accepts.
    fn check_validity(&self, validity: &TransactionValidity) -> RpcResult<()> {
        if validity.validity.len() > self.max_validity_predicates {
            BuilderApiMetrics::extension_errors().increment(1);
            return Err(ErrorObjectOwned::owned(
                ErrorCode::InvalidParams.code(),
                format!(
                    "too many validity predicates: {} (maximum {})",
                    validity.validity.len(),
                    self.max_validity_predicates
                ),
                None::<()>,
            ));
        }
        self.check_signature(!validity.validity.is_empty(), validity.validity_signature.as_ref())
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

    /// Records a transaction the mempool holds: its event and its count.
    fn accepted(tx_hash: TxHash, encoded_len: usize) {
        Self::emit_validated_insert_event(
            TransactionEventType::TxpoolValidatedInsertAccepted,
            tx_hash,
            || Map::from_iter([("encoded_len".to_string(), json!(encoded_len))]),
        );
        debug!(tx_hash = %tx_hash, "inserted validated transaction");
        BuilderApiMetrics::txs_inserted().increment(1);
    }

    /// Records a transaction the mempool refused: its count under `label` and its event.
    fn rejected(
        tx_hash: TxHash,
        encoded_len: usize,
        label: &'static str,
        error: &dyn core::fmt::Display,
    ) {
        Self::emit_validated_insert_event(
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
        debug!(tx_hash = %tx_hash, error = %error, "mempool refused transaction");
        BuilderApiMetrics::txs_rejected(label).increment(1);
    }

    /// Emits a validated-insert event, calling `data` for its fields only when an event writer is
    /// configured: every transaction the ingress sends reaches here, and builders with
    /// transaction events disabled have no writer.
    fn emit_validated_insert_event(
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
                data.insert("rpc_method".to_string(), json!("base_insertValidatedTransactionsV2"));
                data
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use core::time::Duration;

    use alloy_primitives::{Bytes, U256};
    use alloy_signer::SignerSync;
    use base_common_genesis::BaseUpgrade;
    use base_mempool_actor::{
        MempoolConfig, Threads,
        test_utils::{CHAIN_ID, GWEI, MemoryChain, signer, transfer},
    };
    use base_mempool_check::test_utils::MemoryState;
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};

    use super::*;
    use crate::{ValidityAuthorization, ValidityOperator, ValidityPredicate};

    /// A handler over a started mempool on an empty chain, where every sender is unfunded: a
    /// transaction this RPC lets through comes back `notNow` for its funds.
    fn on(mode: ValiditySignatureMode) -> (BuilderApiImpl, Mempool, Threads) {
        let chain = Arc::new(MemoryChain::new(MemoryState::default(), BaseUpgrade::Jovian, &[]));
        let (mempool, threads) = Mempool::start(MempoolConfig::new(CHAIN_ID), chain).unwrap();
        let handler = BuilderApiImpl::new(MempoolMode::On(mempool.clone()))
            .with_max_validity_predicates(2)
            .with_validity_signature_mode(mode);
        (handler, mempool, threads)
    }

    /// A transfer from an unfunded sender, with one predicate its sender signed.
    fn signed_validity_transaction() -> ValidatedTransaction {
        let alice = signer(0);
        let raw = transfer(&alice, 0, 2 * GWEI, GWEI).raw;
        let validity = vec![ValidityPredicate::BlockNumber {
            op: ValidityOperator::LessThanOrEqual,
            value: U256::from(1_000_000),
        }];
        let hash = ValidityAuthorization::signing_hash(CHAIN_ID, keccak256(&raw), &validity);
        let signature = alice.sign_hash_sync(&hash).unwrap();
        ValidatedTransaction {
            sender: alice.address(),
            raw,
            validity: TransactionValidity { validity, validity_signature: Some(signature) },
        }
    }

    async fn verdict(handler: &BuilderApiImpl, tx: ValidatedTransaction) -> WireVerdict {
        let response = handler.insert_validated_transactions_v2(vec![tx], false).await.unwrap();
        let [verdict] = &response.verdicts[..] else { panic!("one verdict: {response:?}") };
        verdict.clone()
    }

    fn reached_the_mempool(verdict: &WireVerdict) -> bool {
        matches!(verdict, WireVerdict::NotNow(why) if why.contains("insufficient funds"))
    }

    #[tokio::test]
    async fn a_batch_over_the_limit_is_refused_whole() {
        let tx = ValidatedTransaction {
            sender: Address::ZERO,
            raw: Bytes::from_static(&[0x02]),
            validity: TransactionValidity::default(),
        };
        let handler = BuilderApiImpl::new(MempoolMode::Off);
        let error = handler
            .insert_validated_transactions_v2(vec![tx; MAX_VALIDATED_INSERT_BATCH + 1], false)
            .await
            .unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidParams.code());
    }

    #[tokio::test]
    async fn the_snapshot_and_v2_are_refused_while_the_mempool_is_off() {
        let handler = BuilderApiImpl::new(MempoolMode::Off);
        let error = handler.mempool_snapshot(None, 10).await.unwrap_err();
        assert_eq!(error.code(), RESOURCE_UNAVAILABLE);
        let error = handler.insert_validated_transactions_v2(vec![], false).await.unwrap_err();
        assert_eq!(error.code(), RESOURCE_UNAVAILABLE);
    }

    /// v2 asks the mempool to reload its peers' pools on a reported gap, or when a follower
    /// sheds a transaction for a reason of its own; not for a refusal every copy gives alike,
    /// nor for what the leader sheds.
    #[tokio::test]
    async fn v2_asks_for_a_reload_on_a_gap_or_what_a_follower_sheds() {
        let leader = Arc::new(AtomicBool::new(false));
        let (handler, mempool, threads) = on(ValiditySignatureMode::Off);
        let handler = handler.with_leader(Arc::clone(&leader));
        let asked = || tokio::time::timeout(Duration::from_millis(100), mempool.reload_asked());
        let alice = signer(0);
        let unfunded = ValidatedTransaction {
            sender: alice.address(),
            raw: transfer(&alice, 0, 2 * GWEI, GWEI).raw,
            validity: TransactionValidity::default(),
        };
        let not_now = |verdict: WireVerdict| {
            let WireVerdict::NotNow(why) = verdict else { panic!("notNow: {verdict:?}") };
            why
        };

        assert!(not_now(verdict(&handler, unfunded.clone()).await).contains("insufficient funds"));
        assert!(asked().await.is_err(), "every copy refuses it alike");
        handler.insert_validated_transactions_v2(Vec::new(), true).await.unwrap();
        assert!(asked().await.is_ok(), "a gap asks");

        mempool.stop();
        threads.join().unwrap();
        assert!(not_now(verdict(&handler, unfunded.clone()).await).contains("busy"));
        assert!(asked().await.is_ok(), "a stopped mempool sheds what it gets");
        leader.store(true, Ordering::Relaxed);
        assert!(not_now(verdict(&handler, unfunded).await).contains("busy"));
        assert!(asked().await.is_err(), "the leader's users retry what it sheds");
    }

    #[tokio::test]
    async fn required_signatures_refuse_unsigned_predicates_and_let_the_rest_through() {
        let (handler, _mempool, _threads) = on(ValiditySignatureMode::Required);
        let tx = signed_validity_transaction();
        assert!(reached_the_mempool(&verdict(&handler, tx.clone()).await));

        let mut unsigned = tx.clone();
        unsigned.validity.validity_signature = None;
        let refused = verdict(&handler, unsigned).await;
        assert!(matches!(&refused, WireVerdict::Final(why) if why.contains("signature")));

        let mut ordinary = tx;
        ordinary.validity = TransactionValidity::default();
        assert!(reached_the_mempool(&verdict(&handler, ordinary).await));
    }

    #[tokio::test]
    async fn more_predicates_than_the_limit_are_final() {
        let (handler, _mempool, _threads) = on(ValiditySignatureMode::Off);
        let mut tx = signed_validity_transaction();
        tx.validity.validity_signature = None;
        tx.validity.validity = vec![tx.validity.validity[0].clone(); 3];
        let refused = verdict(&handler, tx).await;
        assert!(matches!(&refused, WireVerdict::Final(why) if why.contains("too many")));
    }

    /// The ingress verifies signatures; a copy only applies its rollout policy to their
    /// presence, so what was altered after signing still reaches the mempool.
    #[rstest::rstest]
    #[case::off(ValiditySignatureMode::Off)]
    #[case::optional(ValiditySignatureMode::VerifyIfPresent)]
    #[case::required(ValiditySignatureMode::Required)]
    #[tokio::test]
    async fn a_copy_trusts_the_ingress_with_signature_verification(
        #[case] mode: ValiditySignatureMode,
        #[values("predicates", "signature")] altered_field: &str,
    ) {
        let (handler, _mempool, _threads) = on(mode);
        let mut tx = signed_validity_transaction();
        match altered_field {
            "predicates" => tx.validity.validity.push(ValidityPredicate::Balance {
                address: Address::repeat_byte(0x11),
                op: ValidityOperator::Equal,
                value: U256::ZERO,
            }),
            "signature" => {
                tx.validity.validity_signature =
                    Some(Signature::new(U256::ZERO, U256::ZERO, false));
            }
            _ => unreachable!(),
        }
        assert!(reached_the_mempool(&verdict(&handler, tx).await));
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
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let (handler, _mempool, _threads) = on(mode);
        let mut tx = signed_validity_transaction();
        match reason {
            "missing" => tx.validity.validity_signature = None,
            "unexpected" => tx.validity.validity.clear(),
            _ => unreachable!(),
        }
        assert!(matches!(verdict(&handler, tx).await, WireVerdict::Final(_)));
        let snapshot = snapshotter.snapshot().into_vec();
        assert!(snapshot.iter().any(|(key, _, _, value)| {
            key.key().name() == "txpool.validity_signature.rejected"
                && key.key().labels().any(|l| l.key() == "site" && l.value() == "builder")
                && key.key().labels().any(|l| l.key() == "reason" && l.value() == reason)
                && matches!(value, DebugValue::Counter(1))
        }));
        assert!(!snapshot.iter().any(|(key, _, _, value)| {
            key.key().name() == "txpool.builder_rpc.extension_errors"
                && matches!(value, DebugValue::Counter(n) if *n > 0)
        }));
    }
}
