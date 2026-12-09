//! The builder's block-build metrics and the process's usage, for the tests that build from a
//! full pool. Not part of `common`, which every mempool test includes, as only these tests read
//! them.

use std::process::Command;

use crate::common::series;

/// The builder's histogram of whole block builds, state root included, in seconds.
pub(crate) const BUILD_SECONDS: &str = "reth_base_builder_native_payload_build_duration";
/// The builder's histogram of block execution, pre-execution changes and transactions, in
/// seconds.
pub(crate) const EXECUTION_SECONDS: &str = "reth_base_builder_native_payload_execution_duration";

/// The sum and count of the node's histogram `name`.
pub(crate) fn histogram(name: &str) -> (f64, f64) {
    let series = series(name);
    let value = |suffix| series.get(&format!("{name}_{suffix}")).copied().unwrap_or_default();
    (value("sum"), value("count"))
}

/// This process's resident memory in kibibytes and CPU time in seconds, from `ps`.
pub(crate) fn usage() -> (u64, f64) {
    let pid = std::process::id().to_string();
    let out = Command::new("ps").args(["-o", "rss=,time=", "-p", &pid]).output().expect("ps runs");
    let text = String::from_utf8_lossy(&out.stdout);
    let mut fields = text.split_whitespace();
    let rss = fields.next().and_then(|rss| rss.parse().ok()).unwrap_or_default();
    // `[[hours:]minutes:]seconds`.
    let cpu = fields.next().map_or(0.0, |time| {
        time.split(':').fold(0.0, |total, part| total * 60.0 + part.parse::<f64>().unwrap_or(0.0))
    });
    (rss, cpu)
}
