//! The ingress's metrics: what users were told, and how each copy keeps up.

base_metrics::define_metrics! {
    ingress,
    struct = IngressMetrics,
    #[describe("Submissions by what the user was told: held, not_now, final, invalid (refused before any copy), timeout (no verdict in time: the leader is behind), no_leader (no copy answered as the leader)")]
    #[label(name = "status", default = ["held", "not_now", "final", "invalid", "timeout", "no_leader"])]
    verdicts_total: counter,
    #[describe("Seconds from a submission to its answer")]
    verdict_seconds: histogram,
    #[describe("Calls to each copy, pings included")]
    #[label(copy)]
    batches_total: counter,
    #[describe("Seconds one call to a copy takes")]
    #[label(copy)]
    batch_seconds: histogram,
    #[describe("Transactions that did not reach a copy, by cause: its outbox was full, the call timed out, or the copy refused it")]
    #[label(copy)]
    #[label(kind)]
    dropped_total: counter,
    #[describe("Calls to a copy that did not deliver, by cause; transport failures are retried")]
    #[label(copy)]
    #[label(kind)]
    failed_total: counter,
    #[describe("Batches delivered with the gap bit, each a reload the copy was asked for")]
    #[label(copy)]
    gaps_total: counter,
    #[describe("1 if the copy's last answer said it leads, else 0")]
    #[label(copy)]
    leader: gauge,
    #[describe("Bytes waiting for the copy, sampled at each batch")]
    #[label(copy)]
    outbox_bytes: gauge,
}
