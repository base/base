//! Transaction operation metrics.

use std::fmt::Debug;

base_metrics::define_metrics! {
    base_tx_manager,
    struct = TxManagerMetrics,
    #[describe("Maximum possible transaction fee in gwei")]
    #[label(name)]
    tx_max_fee_gwei: histogram,
    #[describe("Total number of gas bump events")]
    #[label(name)]
    tx_gas_bump_total: counter,
    #[describe("Send-loop latency in milliseconds, by outcome")]
    #[label(name)]
    #[label(name = "outcome")]
    tx_send_latency_ms: histogram,
    #[describe(
        "Time in milliseconds from the start of a send until the L1 block that includes the confirmed transaction"
    )]
    #[label(name)]
    tx_inclusion_latency_ms: histogram,
    #[describe("Current nonce value")]
    #[label(name)]
    current_nonce: gauge,
    #[describe("Total number of transaction publish errors")]
    #[label(name)]
    tx_publish_error_total: counter,
    #[describe("Base fee in gwei")]
    #[label(name)]
    basefee_gwei: gauge,
    #[describe("Tip cap in gwei")]
    #[label(name)]
    tipcap_gwei: gauge,
    #[describe("Blob fee cap in gwei")]
    #[label(name)]
    blob_fee_cap_gwei: gauge,
    #[describe("max_priority_fee_per_gas per blob, in gwei, of each landed blob transaction")]
    #[label(name)]
    blob_tx_max_priority_fee_per_gas_per_blob_gwei: histogram,
    #[describe("Number of published replacements of each landed blob transaction")]
    #[label(name)]
    blob_tx_replacements: histogram,
    #[describe("Total number of RPC errors")]
    #[label(name)]
    rpc_error_total: counter,
    #[describe("Total number of confirmed transactions")]
    #[label(name)]
    tx_confirmed_total: counter,
    #[describe(
        "Total failed send attempts, including timeouts where the transaction may still confirm"
    )]
    #[label(name)]
    tx_failed_total: counter,
    #[describe(
        "Total replacement attempts of a transaction left pending at a send's nonce, by outcome"
    )]
    #[label(name)]
    #[label(name = "outcome")]
    tx_pending_replacement_total: counter,
}

/// How a send loop ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendOutcome {
    /// The transaction reached the required confirmation depth.
    Confirmed,
    /// The send returned an error, including timeouts where the transaction may still confirm.
    Failed,
}

impl SendOutcome {
    /// Returns the metric label value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::Failed => "failed",
        }
    }
}

/// A step in replacing a transaction left pending at a send's nonce, with
/// [`NonceMode::ReplacePending`](crate::NonceMode::ReplacePending).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingTxReplacement {
    /// The first version of a send was priced over the version a timed-out send
    /// left pending at its nonce.
    Priced,
    /// The first version of a send, refused as underpriced for the transaction
    /// pending at its nonce, was repriced.
    Repriced,
    /// No replacement exists within the fee limit. For the version left pending
    /// by a timed-out send, the send publishes once at fresh fees instead, to probe
    /// whether that version is still pending.
    FeeLimit,
    /// The reprices of a send's first version ran out while the node still
    /// refused it as underpriced.
    Exhausted,
}

impl PendingTxReplacement {
    /// Every outcome, to initialize the counters.
    pub const ALL: [Self; 4] = [Self::Priced, Self::Repriced, Self::FeeLimit, Self::Exhausted];

    /// Returns the metric label value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Priced => "priced",
            Self::Repriced => "repriced",
            Self::FeeLimit => "fee_limit",
            Self::Exhausted => "exhausted",
        }
    }
}

/// Trait abstracting metrics collection for the transaction manager.
///
/// Implement this trait to plug in your own metrics backend. A [`BaseTxMetrics`]
/// implementation backed by the [`metrics`] crate is provided for production use.
#[cfg_attr(test, mockall::automock)]
pub trait TxMetrics: Send + Sync + Debug + 'static {
    /// Record the maximum possible transaction fee in gwei (`gas_limit` * `fee_cap`).
    fn record_tx_max_fee(&self, fee_gwei: f64);

    /// Record a gas bump event.
    fn record_gas_bump(&self);

    /// Record the send-loop latency in milliseconds, split by how the send ended.
    fn record_send_latency(&self, latency_ms: u64, outcome: SendOutcome);

    /// Record the time in milliseconds from the start of a confirmed send until
    /// the timestamp of the L1 block that includes the transaction.
    ///
    /// It is recorded together with the confirmed send latency of the same send and
    /// starts at the same moment, so the confirmed send latency minus this one is the
    /// time spent waiting for confirmations.
    fn record_inclusion_latency(&self, latency_ms: u64);

    /// Record the current nonce.
    fn record_current_nonce(&self, nonce: u64);

    /// Record a transaction publish error (transport/RPC failures only, not state errors).
    fn record_publish_error(&self);

    /// Record the base fee in gwei (fractional precision preserved).
    fn record_basefee(&self, basefee_gwei: f64);

    /// Record the tip cap in gwei (fractional precision preserved).
    fn record_tipcap(&self, tipcap_gwei: f64);

    /// Record the blob fee cap in gwei (fractional precision preserved).
    fn record_blob_fee_cap(&self, blob_fee_cap_gwei: f64);

    /// Record a landed blob transaction: the `max_priority_fee_per_gas` per blob, in gwei,
    /// of the version that landed, and the number of replacements published before it
    /// landed.
    fn record_blob_tx_landed(&self, max_priority_fee_per_gas_per_blob_gwei: f64, replacements: u64);

    /// Record an RPC error.
    fn record_rpc_error(&self);

    /// Record a confirmed (successfully mined) transaction.
    fn record_tx_confirmed(&self);

    /// Record a failed send attempt.
    ///
    /// This fires on **any** `send_tx` error path, including `SendTimeout`.
    /// A timeout does not guarantee the transaction will never confirm — the
    /// background `wait_for_tx` task may still be running and the transaction
    /// may already be in the mempool. This counter therefore tracks "send
    /// attempts that did not return a confirmed receipt," not definitive
    /// on-chain failures.
    fn record_tx_failed(&self);

    /// Record a step in replacing a transaction left pending at a send's nonce.
    ///
    /// Does nothing by default, so implementations written before this method
    /// keep compiling.
    fn record_pending_tx_replacement(&self, _outcome: PendingTxReplacement) {}
}

/// No-op [`TxMetrics`] implementation.
///
/// All methods are no-ops — useful for unit tests and environments where
/// metrics collection is not required.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopTxMetrics;

impl TxMetrics for NoopTxMetrics {
    fn record_tx_max_fee(&self, _fee_gwei: f64) {}
    fn record_gas_bump(&self) {}
    fn record_send_latency(&self, _latency_ms: u64, _outcome: SendOutcome) {}
    fn record_inclusion_latency(&self, _latency_ms: u64) {}
    fn record_current_nonce(&self, _nonce: u64) {}
    fn record_publish_error(&self) {}
    fn record_basefee(&self, _basefee_gwei: f64) {}
    fn record_tipcap(&self, _tipcap_gwei: f64) {}
    fn record_blob_fee_cap(&self, _blob_fee_cap_gwei: f64) {}
    fn record_blob_tx_landed(
        &self,
        _max_priority_fee_per_gas_per_blob_gwei: f64,
        _replacements: u64,
    ) {
    }
    fn record_rpc_error(&self) {}
    fn record_tx_confirmed(&self) {}
    fn record_tx_failed(&self) {}
}

/// Production [`TxMetrics`] implementation backed by the [`metrics`] crate.
///
/// Each method delegates to the generated [`TxManagerMetrics`] static accessors.
///
/// The `name` field is attached as a `"name"` label on every metric emission,
/// allowing multiple tx-manager instances (e.g. challenger vs. proposer) to be
/// disambiguated within a shared metrics backend.
#[derive(Debug, Clone)]
pub struct BaseTxMetrics {
    /// Instance name label attached to all metric emissions.
    pub name: &'static str,
}

impl BaseTxMetrics {
    /// Create a new [`BaseTxMetrics`] with the given instance name.
    ///
    /// The `name` is emitted as a `"name"` label on every metric, allowing
    /// multiple tx-manager instances to be distinguished in dashboards.
    ///
    /// All counters and gauges are zero-initialized so they appear
    /// immediately in the metrics endpoint.
    pub fn new(name: &'static str) -> Self {
        let this = Self { name };
        TxManagerMetrics::tx_gas_bump_total(name).absolute(0);
        TxManagerMetrics::current_nonce(name).set(0.0);
        TxManagerMetrics::tx_publish_error_total(name).absolute(0);
        TxManagerMetrics::basefee_gwei(name).set(0.0);
        TxManagerMetrics::tipcap_gwei(name).set(0.0);
        TxManagerMetrics::blob_fee_cap_gwei(name).set(0.0);
        TxManagerMetrics::rpc_error_total(name).absolute(0);
        TxManagerMetrics::tx_confirmed_total(name).absolute(0);
        TxManagerMetrics::tx_failed_total(name).absolute(0);
        for outcome in PendingTxReplacement::ALL {
            TxManagerMetrics::tx_pending_replacement_total(name, outcome.as_str()).absolute(0);
        }
        this
    }
}

impl TxMetrics for BaseTxMetrics {
    fn record_tx_max_fee(&self, fee_gwei: f64) {
        TxManagerMetrics::tx_max_fee_gwei(self.name).record(fee_gwei);
    }

    fn record_gas_bump(&self) {
        TxManagerMetrics::tx_gas_bump_total(self.name).increment(1);
    }

    fn record_send_latency(&self, latency_ms: u64, outcome: SendOutcome) {
        TxManagerMetrics::tx_send_latency_ms(self.name, outcome.as_str()).record(latency_ms as f64);
    }

    fn record_inclusion_latency(&self, latency_ms: u64) {
        TxManagerMetrics::tx_inclusion_latency_ms(self.name).record(latency_ms as f64);
    }

    fn record_current_nonce(&self, nonce: u64) {
        TxManagerMetrics::current_nonce(self.name).set(nonce as f64);
    }

    fn record_publish_error(&self) {
        TxManagerMetrics::tx_publish_error_total(self.name).increment(1);
    }

    fn record_basefee(&self, basefee_gwei: f64) {
        TxManagerMetrics::basefee_gwei(self.name).set(basefee_gwei);
    }

    fn record_tipcap(&self, tipcap_gwei: f64) {
        TxManagerMetrics::tipcap_gwei(self.name).set(tipcap_gwei);
    }

    fn record_blob_fee_cap(&self, blob_fee_cap_gwei: f64) {
        TxManagerMetrics::blob_fee_cap_gwei(self.name).set(blob_fee_cap_gwei);
    }

    fn record_blob_tx_landed(
        &self,
        max_priority_fee_per_gas_per_blob_gwei: f64,
        replacements: u64,
    ) {
        TxManagerMetrics::blob_tx_max_priority_fee_per_gas_per_blob_gwei(self.name)
            .record(max_priority_fee_per_gas_per_blob_gwei);
        TxManagerMetrics::blob_tx_replacements(self.name).record(replacements as f64);
    }

    fn record_rpc_error(&self) {
        TxManagerMetrics::rpc_error_total(self.name).increment(1);
    }

    fn record_tx_confirmed(&self) {
        TxManagerMetrics::tx_confirmed_total(self.name).increment(1);
    }

    fn record_tx_failed(&self) {
        TxManagerMetrics::tx_failed_total(self.name).increment(1);
    }

    fn record_pending_tx_replacement(&self, outcome: PendingTxReplacement) {
        TxManagerMetrics::tx_pending_replacement_total(self.name, outcome.as_str()).increment(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_tx_metrics_can_be_constructed_and_called() {
        let m = BaseTxMetrics::new("test");
        m.record_tx_max_fee(1.5);
        m.record_gas_bump();
        m.record_send_latency(120, SendOutcome::Failed);
        m.record_inclusion_latency(80);
        m.record_current_nonce(42);
        m.record_publish_error();
        m.record_basefee(30.123);
        m.record_tipcap(2.456);
        m.record_blob_fee_cap(1.0);
        m.record_blob_tx_landed(0.02, 1);
        m.record_rpc_error();
        m.record_tx_confirmed();
        m.record_tx_failed();
        for outcome in PendingTxReplacement::ALL {
            m.record_pending_tx_replacement(outcome);
        }
    }
}
