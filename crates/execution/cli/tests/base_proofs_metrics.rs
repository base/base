//! Keep this test in its own process: tracing and the metrics recorder are global.

use alloy_primitives::B256;
use base_execution_cli::Cli;
use base_execution_trie::{BaseProofsInitialStateStore, BaseProofsStorage, InMemoryProofsStorage};
use reth_node_metrics::recorder::PrometheusRecorder;

#[test]
fn proofs_init_preserves_the_recorder_and_skips_per_item_histograms() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let datadir = dir.path().to_str().unwrap();
    Cli::try_parse_args_from(["base-reth", "init", "--chain", "dev", "--datadir", datadir])?
        .command
        .split_node()
        .unwrap_err()
        .run_with_default_runner()?;

    let init = |backend: &str, name: &str| {
        let path = dir.path().join(name);
        Cli::try_parse_args_from([
            "base-reth",
            "proofs",
            "init",
            "--chain",
            "dev",
            "--datadir",
            datadir,
            "--proofs.db",
            backend,
            "--proofs.storage-path",
            path.to_str().unwrap(),
            "--log.file.max-files",
            "0",
        ])
    };

    init("mdbx", "standalone")?.run(|_, _| async { unreachable!() })?;
    // Installation only succeeds if CliApp::run left the global recorder unset.
    let recorder = PrometheusRecorder::install()?;

    // `base --metrics.enabled proofs init` runs maintenance with a recorder already installed.
    for backend in ["mdbx", "rocksdb"] {
        init(backend, &format!("proofs-{backend}"))?
            .command
            .split_node()
            .unwrap_err()
            .run_with_default_runner()?;
        assert!(
            !recorder.handle().render().contains("_count{operation=\"store_"),
            "{backend} init recorded per-item storage samples"
        );
    }

    // The same recorder must still see per-item samples from the node's wrapped store.
    let store = BaseProofsStorage::new(InMemoryProofsStorage::new());
    store.store_hashed_accounts(vec![(B256::ZERO, None), (B256::repeat_byte(1), None)])?;
    assert!(
        recorder
            .handle()
            .render()
            .lines()
            .any(|line| line.ends_with("_count{operation=\"store_hashed_account\"} 2"))
    );
    Ok(())
}
