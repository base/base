//! Metrics for the builder RPC and the validity signature checks at each admission boundary.

base_metrics::define_metrics! {
    txpool.builder_rpc,
    struct = ReplicaApiMetrics,
    #[describe("Transactions the mempool holds after an insert")]
    txs_inserted: counter,
    #[describe("Transactions refused, by reason: more validity predicates than allowed, or the mempool's verdict")]
    #[label(reason)]
    txs_rejected: counter,
    #[describe("Time the mempool takes to answer an insert batch")]
    insert_duration: histogram,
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
