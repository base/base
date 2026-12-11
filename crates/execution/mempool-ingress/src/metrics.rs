//! The ingress's metrics: what users were told, and how each replica keeps up.

base_metrics::define_metrics! {
    ingress,
    struct = IngressMetrics,
    #[describe("Submissions by what the user was told: held, not_now, final (by the leader), final_at_ingress (by the ingress, before any replica saw it), no_leader (unknown: no replica answered as the leader)")]
    #[label(name = "status", default = ["held", "not_now", "final", "final_at_ingress", "no_leader"])]
    verdicts_total: counter,
    #[describe("Seconds from a submission to its answer")]
    verdict_seconds: histogram,
    #[describe("Calls to each replica, pings included")]
    #[label(copy)]
    batches_total: counter,
    #[describe("Seconds one call to a replica takes")]
    #[label(copy)]
    batch_seconds: histogram,
    #[describe("Transactions that did not reach a replica, by cause: its outbox was full, the replica could not be reached, the call timed out, or the replica refused it")]
    #[label(copy)]
    #[label(kind)]
    dropped_total: counter,
    #[describe("Calls to a replica that did not deliver, by cause")]
    #[label(copy)]
    #[label(kind)]
    failed_total: counter,
    #[describe("Batches delivered with the gap bit, each a reload the replica was asked for")]
    #[label(copy)]
    gaps_total: counter,
    #[describe("1 if the replica's last answer said it leads, else 0")]
    #[label(copy)]
    leader: gauge,
    #[describe("Bytes waiting for the replica, sampled at each batch")]
    #[label(copy)]
    outbox_bytes: gauge,
}
