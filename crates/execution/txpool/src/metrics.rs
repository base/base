//! Metrics for Base transaction admission, invalidation, builder prechecks, and
//! transaction validation.
//!
//! All labels are low-cardinality static categories; addresses and transaction
//! hashes are never used as label values.

base_metrics::define_metrics! {
    txpool.guard,
    struct = GuardMetrics,
    #[describe("Base transactions rejected at admission by payment limits")]
    #[label(name = "reason", default = ["payment", "payer_balance"])]
    admission_rejected: counter,
    #[describe("Base transactions invalidated and evicted ahead of the builder")]
    #[label(
        name = "cause",
        default = [
            "state_diff",
            "balance_update",
            "expiry",
            "block_expiry",
            "reorg",
            "feed_gap",
            "reconcile"
        ]
    )]
    invalidated: counter,
    #[describe("Distinct expiry deadlines fired on canonical state updates")]
    expiry_buckets_fired: counter,
    #[describe("Transactions currently tracked by the admission/invalidation guard")]
    tracked: gauge,
    #[describe("Base transaction drop events from the builder's stateless manifest precheck")]
    #[label(name = "cause", default = ["payer_balance", "expiry"])]
    builder_precheck_dropped: counter,
}

impl GuardMetrics {
    /// Static label for the `admission_rejected` reason.
    pub const fn rejection_reason(rejection: crate::LimitRejection) -> &'static str {
        match rejection {
            crate::LimitRejection::PaymentLimit => "payment",
            crate::LimitRejection::PayerBalance => "payer_balance",
        }
    }

    /// Records invalidations attributed to a committed-block state diff.
    pub fn record_state_diff_invalidations(count: usize) {
        if count > 0 {
            Self::invalidated("state_diff").increment(count as u64);
        }
    }

    /// Records invalidations attributed to reth's balance-update path.
    pub fn record_balance_update_invalidations(count: usize) {
        if count > 0 {
            Self::invalidated("balance_update").increment(count as u64);
        }
    }

    /// Records invalidations attributed to expiry deadlines passing.
    pub fn record_expiry_invalidations(count: usize) {
        if count > 0 {
            Self::invalidated("expiry").increment(count as u64);
        }
    }

    /// Records validity-predicate transactions evicted once the chain advanced
    /// past their last valid block.
    pub fn record_block_expiry_invalidations(count: usize) {
        if count > 0 {
            Self::invalidated("block_expiry").increment(count as u64);
        }
    }

    /// Records bulk invalidations that flush every guarded transaction, labeled
    /// by cause so a common reorg is distinguishable from a rare feed gap.
    pub fn record_bulk_invalidations(count: usize, cause: crate::InvalidationCause) {
        if count > 0 {
            Self::invalidated(cause.as_label()).increment(count as u64);
        }
    }

    /// Records stale admission records reclaimed by reconciliation against the stores.
    pub fn record_reconcile_releases(count: usize) {
        if count > 0 {
            Self::invalidated("reconcile").increment(count as u64);
        }
    }

    /// Records a builder precheck drop by its positively observed stale cause.
    pub fn record_builder_precheck_drop(stale: &crate::ManifestStale) {
        Self::builder_precheck_dropped(stale.cause()).increment(1);
    }
}

base_metrics::define_metrics! {
    txpool.validity,
    struct = ValidityPoolMetrics,
    #[describe("Validity transactions admitted to the pool, labeled by whether the admission replaced an existing same-sender/nonce transaction or added a new pool entry")]
    #[label(name = "outcome", default = ["added", "replaced"])]
    admitted: counter,
    #[describe("Validity predicates carried by each validity transaction admitted to the pool")]
    predicates_per_tx: histogram,
    #[describe("Validity transactions evicted by the validity pool's own count or size cap")]
    evicted: counter,
    #[describe("Same-slot replacements that crossed between the validity pool and a standard store, labeled by the direction a validity transaction moved")]
    #[label(name = "direction", default = ["into_validity", "out_of_validity"])]
    cross_store_replaced: counter,
    #[describe("Transactions currently held by the validity pool")]
    pool_transactions: gauge,
    #[describe("Summed size of transactions currently held by the validity pool, in bytes")]
    pool_bytes: gauge,
    #[describe("Validity transactions kept out of the native build's snapshot as dormant, as of the last seal or discard")]
    dormant_transactions: gauge,
    #[describe("Times the validity pool discarded a non-empty dormancy index, making every dormant transaction ready")]
    dormancy_discards: counter,
    #[describe("Wall time a seal spent waking the dormant transactions its block may have satisfied, in seconds; not recorded for a seal that found the dormancy index empty")]
    dormancy_settle_seconds: histogram,
    #[describe("Dormant transactions a seal woke because its block may have satisfied them; not recorded for a seal that found the dormancy index empty")]
    dormancy_settle_wakes: histogram,
    #[describe("Validity transactions a classification pass made dormant, labeled by whether the owning build had taken its snapshot, which then still offers them")]
    #[label(name = "snapshot", default = ["before", "after"])]
    dormancy_classified: counter,
    #[describe("Time a build starting waited for the previous build's parks to be merged into the dormancy index, in seconds")]
    dormancy_merge_wait: histogram,
    #[describe("Dormant validity transactions the canary found runnable on top of the tip, each a wake the index missed")]
    false_dormancy: counter,
}

impl ValidityPoolMetrics {
    /// Records a validity-transaction admission, distinguishing a replacement
    /// (an existing pooled transaction for the same sender/nonce was evicted by
    /// a fee bump or cancellation) from a net-new pool entry. Together the two
    /// series decompose lane churn: their sum is total validity admissions and
    /// `replaced` over that sum is the replacement rate.
    ///
    /// Also records how many validity predicates the admitted transaction carries.
    pub fn record_admission(replaced: bool, predicates: usize) {
        Self::admitted(if replaced { "replaced" } else { "added" }).increment(1);
        Self::predicates_per_tx().record(predicates as f64);
    }

    /// Records validity transactions evicted by the validity pool's capacity cap.
    pub fn record_evictions(count: usize) {
        if count > 0 {
            Self::evicted().increment(count as u64);
        }
    }

    /// Records a same-slot replacement whose old and new transaction live in
    /// different stores. `into_validity` means a validity transaction replaced
    /// a standard one; `out_of_validity` the reverse.
    pub fn record_cross_store_replacement(into_validity: bool) {
        Self::cross_store_replaced(if into_validity { "into_validity" } else { "out_of_validity" })
            .increment(1);
    }

    /// Records `count` transactions one classification install made dormant,
    /// `after_snapshot` when the owning build had already taken its snapshot.
    pub fn record_dormancy_classified(count: usize, after_snapshot: bool) {
        if count > 0 {
            Self::dormancy_classified(if after_snapshot { "after" } else { "before" })
                .increment(count as u64);
        }
    }

    /// Publishes the validity pool's current occupancy.
    pub fn record_occupancy(transactions: usize, bytes: usize) {
        Self::pool_transactions().set(transactions as f64);
        Self::pool_bytes().set(bytes as f64);
    }
}

base_metrics::define_metrics! {
    txpool.validity_signature,
    struct = ValiditySignatureMetrics,
    #[describe("Validity sidecars rejected by signature policy or authorization at an admission boundary")]
    #[label(name = "site", default = ["ingress", "builder"])]
    #[label(name = "reason", default = ["missing", "unexpected", "missing_chain_id", "invalid"])]
    rejected: counter,
    #[describe("Policy-validated validity sidecars by signature presence, for staged rollout readiness")]
    #[label(name = "site", default = ["ingress", "builder"])]
    #[label(name = "signature", default = ["signed", "unsigned"])]
    accepted: counter,
}

base_metrics::define_metrics! {
    txpool.validator,
    struct = ValidatorMetrics,
    #[describe("End-to-end mempool validation wall time by transaction kind")]
    #[label(name = "kind", default = ["base_tx", "standard"])]
    validate_seconds: histogram,
    #[describe("Base transaction authorization wall time")]
    auth_seconds: histogram,
}

base_metrics::define_metrics! {
    txpool.validity_guard,
    struct = ValidityGuardMetrics,
    #[describe("Validity readmission guard entries evicted or demoted after a tier cap overflow")]
    #[label(
        name = "tier",
        default = [
            "mined",
            "unverified_jump",
            "abandoned",
            "pending_mined_race",
            "tier2_unmined"
        ]
    )]
    overflow: counter,
}

impl ValidityGuardMetrics {
    /// Records `count` entries evicted or demoted from an overflowing tier.
    pub fn record_overflow(tier: &'static str, count: u64) {
        if count > 0 {
            Self::overflow(tier).increment(count);
        }
    }
}

#[cfg(test)]
mod tests {
    use metrics_util::{
        MetricKind,
        debugging::{DebugValue, DebuggingRecorder},
    };

    use super::*;

    type Snapshot = Vec<(
        metrics_util::CompositeKey,
        Option<metrics::Unit>,
        Option<metrics::SharedString>,
        DebugValue,
    )>;

    /// Reads the `txpool.validity.admitted` counter value for a given outcome
    /// label out of a materialized snapshot, or `None` when absent.
    fn admitted_count(snapshot: &Snapshot, outcome: &str) -> Option<u64> {
        snapshot.iter().find_map(|(ck, _, _, value)| {
            let key = ck.key();
            let matches = ck.kind() == MetricKind::Counter
                && key.name() == "txpool.validity.admitted"
                && key.labels().any(|label| label.key() == "outcome" && label.value() == outcome);
            match (matches, value) {
                (true, DebugValue::Counter(value)) => Some(*value),
                _ => None,
            }
        })
    }

    #[test]
    fn record_admission_splits_added_and_replaced_and_counts_predicates() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            ValidityPoolMetrics::record_admission(false, 1);
            ValidityPoolMetrics::record_admission(false, 2);
            ValidityPoolMetrics::record_admission(true, 6);
        });

        // `snapshot()` drains, so materialize once and query the vec.
        let snapshot = snapshotter.snapshot().into_vec();
        assert_eq!(admitted_count(&snapshot, "added"), Some(2));
        assert_eq!(admitted_count(&snapshot, "replaced"), Some(1));

        let predicates = snapshot
            .iter()
            .find_map(|(ck, _, _, value)| match value {
                DebugValue::Histogram(values)
                    if ck.kind() == MetricKind::Histogram
                        && ck.key().name() == "txpool.validity.predicates_per_tx" =>
                {
                    Some(values.iter().map(|value| value.into_inner()).collect::<Vec<_>>())
                }
                _ => None,
            })
            .expect("predicates_per_tx histogram recorded");
        assert_eq!(predicates, vec![1.0, 2.0, 6.0]);
    }
}
