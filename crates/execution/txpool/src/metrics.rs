//! Metrics for transaction validation and validity pool admission.
//!
//! All labels are low-cardinality static categories; addresses and transaction
//! hashes are never used as label values.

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
    #[describe("End-to-end mempool validation wall time")]
    validate_seconds: histogram,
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
