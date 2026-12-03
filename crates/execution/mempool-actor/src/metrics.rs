//! The mempool's metrics: its health and size, what decides whether it can build blocks.

base_metrics::define_metrics! {
    mempool,
    struct = MempoolMetrics,
    #[describe("Alerts to look at: a builder failure the next block did not explain, or a value or code hash the pool tracks that differs from the chain")]
    #[label(name = "kind", default = ["unexplained", "diverged", "code_diverged"])]
    alerts: counter,
    #[describe("Times the pool lost track of the chain and restarted at the new head")]
    resyncs: counter,
    #[describe("Blocks the pool rewound to follow a reorg")]
    rewinds: counter,
    #[describe("Builds on a parent the node no longer holds, which get no pool transactions")]
    build_parent_unknown: counter,
    #[describe("Pooled transactions, by status")]
    #[label(name = "status", default = ["ready", "parked"])]
    txs: gauge,
    #[describe("Submitted transactions answered busy because the check queue was full")]
    busy: counter,
    #[describe("Seconds the pool takes to offer a transaction to builds: from its submission to its admission as Ready. Parked transactions are left out: they wait on the chain")]
    ready_latency: histogram,
    #[describe("Seconds a build waits for the mempool's transactions: the full round trip of a build request")]
    build_seconds: histogram,
    #[describe("Pool transactions the live block included in shadow mode, by whether the mempool offered them as Ready")]
    #[label(name = "ready", default = ["true", "false"])]
    shadow_included: counter,
    #[describe("Shadow builds dropped because the shadow thread was busy with an earlier one")]
    shadow_dropped: counter,
    #[describe("Builder submissions in shadow mode, by the answer of the node's own pool and the mempool's")]
    #[label(name = "old", default = ["accepted", "rejected"])]
    #[label(name = "new", default = ["held", "not_now", "final"])]
    shadow_verdicts: counter,
}
