//! Metrics for the builder RPC handler.

base_metrics::define_metrics! {
    txpool.builder_rpc
    #[describe("Transactions the mempool holds after an insert")]
    txs_inserted: counter,
    #[describe("Transactions refused for carrying more validity predicates than allowed")]
    extension_errors: counter,
    #[describe("Transactions the mempool refused, by verdict")]
    #[label(reason)]
    txs_rejected: counter,
    #[describe("Time the mempool takes to answer an insert batch")]
    insert_duration: histogram,
}
