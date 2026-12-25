//! Checks that the deadline inspector benchmark's workloads execute successfully.

#[path = "../benches/fixtures/deadline_workloads.rs"]
mod fixture;

#[test]
fn benchmark_workloads_succeed() {
    let tx = fixture::tx();
    for (name, code) in fixture::workloads() {
        let result = fixture::evm(&code).transact(&tx).expect("evm executes").discard();
        assert!(result.status, "{name} failed: {:?}", result.stop);
    }
}
