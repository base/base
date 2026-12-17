//! The mempool's metrics: its health and size, what decides whether it can build blocks.

base_metrics::define_metrics! {
    mempool,
    struct = MempoolMetrics,
    #[describe("Alerts to look at: a value or code hash the pool tracks that differs from the chain")]
    #[label(name = "kind", default = ["diverged", "code_diverged"])]
    alerts: counter,
    #[describe("Times the pool lost track of the chain and resynced at the new head")]
    resyncs: counter,
    #[describe("Blocks the pool rewound to follow a reorg")]
    rewinds: counter,
    #[describe("Transactions refused because their check panicked")]
    check_panics: counter,
    #[describe("Builds on a parent the node no longer holds, which get no pool transactions")]
    build_parent_unknown: counter,
    #[describe("Pooled transactions, by status")]
    #[label(name = "status", default = ["ready", "parked"])]
    txs: gauge,
    #[describe("1 once the pool reloaded a replica's pool at start, or found none to reload from; 0 before")]
    reloaded: gauge,
    #[describe("Reloads of the other replicas' pools this pool asked for, after the sending node reported a gap. Asks during a reload or its cooldown make one more reload")]
    reload_requests: counter,
    #[describe("Seconds the pool takes to offer a transaction to builds: from its submission to its admission as Ready. Parked transactions are left out: they wait on the chain")]
    ready_latency: histogram,
    #[describe("Seconds a build waits for the mempool's transactions: the full round trip of a build request")]
    build_seconds: histogram,
}
