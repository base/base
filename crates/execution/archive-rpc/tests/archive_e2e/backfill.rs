//! Offline read-only datadir backfill e2e tests, including storage-v2 child-process opening,
//! resume/verify parity, and missing interior changeset file / `.csoff` refusal.

use std::{sync::Arc, time::Duration};

use alloy_primitives::{B256, U256};
use base_archive::BlockSource;
use base_archive_rpc::{
    ArchiveArgs, ArchiveBackfill, ArchiveBackfillArgs, BackfillError, ExowareArchiveArgs,
    PersistedHead, ProviderSource,
};
use base_execution_base_tx_rpc_node::TxBaseRpcExtension;
use base_execution_chainspec::BaseChainSpec;
use base_exoware_archive::ExowareStore;
use base_node_runner::test_utils::{LocalNodeRetention, TestHarness};
use base_test_utils::build_test_genesis;
use clap::Parser;
use reth_node_core::args::{PruningArgs, StaticFilesArgs};
use reth_provider::{
    StaticFileProviderFactory, StaticFileSegment, StorageSettingsCache, providers::ReadOnlyConfig,
};
use reth_prune_types::PruneSegment;
use reth_storage_api::{
    BlockReader, ChangeSetReader, DatabaseProviderFactory, PruneCheckpointReader,
    StorageChangeSetReader,
};
use serde_json::json;

use crate::helpers::{
    ACTIVE_BLOCKS, BLOCKS_PER_SEGMENT, E2E_TIMEOUT, NAMESPACE, PRUNED_HISTORY, TIP, archive_args,
    archive_builder, archive_node, base_time_deposit, build_active_blocks, call, contract_call,
    hash_requests, l1_info_deposit, number_requests, short_retention, stored_markers,
};

const BACKFILL_CHILD_DATADIR: &str = "BASE_ARCHIVE_BACKFILL_TEST_DATADIR";
const BACKFILL_CHILD_ARGS: &str = "BASE_ARCHIVE_BACKFILL_TEST_ARGS";

#[derive(Debug, Parser)]
struct BackfillChildCommand {
    #[command(flatten)]
    args: ArchiveBackfillArgs,
}

/// Child entry point invoked by [`run_backfill_process`] so `archive-backfill` opens the live
/// source datadir read-only in a separate OS process (MDBX + static files + `RocksDB` secondary).
#[test]
#[ignore = "started as a child process by backfill_from_datadir_serves_a_pruned_reader"]
fn backfill_child_process() {
    let (Ok(datadir), Ok(flags)) =
        (std::env::var(BACKFILL_CHILD_DATADIR), std::env::var(BACKFILL_CHILD_ARGS))
    else {
        return;
    };
    let datadir = std::path::PathBuf::from(datadir);
    let args = BackfillChildCommand::try_parse_from(
        std::iter::once("archive-backfill").chain(flags.split_whitespace()),
    )
    .expect("archive-backfill flags parse")
    .args;
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("rt");
    runtime.block_on(async {
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let (factory, provider) = ArchiveBackfill::open_source(
            Arc::clone(&chain_spec),
            ReadOnlyConfig::from_dirs(
                &datadir,
                datadir.join("static_files"),
                datadir.join("rocksdb"),
            ),
            reth_tasks::Runtime::test(),
        )
        .expect("datadir opens read-only");
        println!("storage_v2={}", factory.cached_storage_settings().is_v2());
        let job = ArchiveBackfill { args, chain_spec };
        let outcome = job.run(&factory, provider, std::future::pending()).await;
        println!("outcome={outcome:?}");
        outcome.expect("backfill runs");
    });
}

async fn run_backfill_process(datadir: &std::path::Path, flags: String) -> String {
    let mut command = std::process::Command::new(std::env::current_exe().expect("test binary"));
    command
        .args([
            "--ignored",
            "--exact",
            "backfill::backfill_child_process",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(BACKFILL_CHILD_DATADIR, datadir)
        .env(BACKFILL_CHILD_ARGS, flags);
    let output = tokio::task::spawn_blocking(move || command.output())
        .await
        .expect("child joins")
        .expect("child starts");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "archive-backfill process failed: {stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

async fn wait_for_persisted_finality<F, Fut>(
    harness: &TestHarness,
    block: u64,
    advance: F,
) -> PersistedHead
where
    F: Fn(u64) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let provider = harness.blockchain_provider();
    for _ in 0..20 {
        for _ in 0..50 {
            let ro = provider.database_provider_ro().expect("read-only provider");
            if let Ok(head) = PersistedHead::read(&ro)
                && head.finalized >= block
                && head.best >= block
            {
                return head;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        advance(1).await;
    }
    panic!("persisted finality never reached block {block}");
}

fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) {
    std::fs::create_dir_all(dst).expect("create dst dir");
    for entry in std::fs::read_dir(src).expect("read src dir") {
        let entry = entry.expect("dir entry");
        let path = entry.path();
        let target = dst.join(entry.file_name());
        let Ok(file_type) = entry.file_type() else { continue };
        if file_type.is_dir() {
            copy_dir_recursive(&path, &target);
        } else if let Err(err) = std::fs::copy(&path, &target) {
            assert_eq!(
                err.kind(),
                std::io::ErrorKind::NotFound,
                "copy file {}: {err}",
                path.display()
            );
        }
    }
}

/// Archive backfill end to end: backfills from a live storage-v2 source datadir in a separate
/// read-only process with non-boundary `--to-block` caps, resumes with `--concurrency 3` and
/// `--verify-existing`, and verifies exact JSON parity from a pruned reader node.
#[tokio::test(flavor = "multi_thread")]
async fn backfill_from_datadir_serves_a_pruned_reader() {
    const RESUMED_BLOCK: u64 = 20;

    tokio::time::timeout(E2E_TIMEOUT, async {
        let (simulator, url) = exoware_simulator::open_temp().await.expect("simulator starts");
        let store = ExowareStore::connect(&url, NAMESPACE, Duration::from_secs(5)).expect("store");
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let source = archive_builder(Arc::clone(&chain_spec), LocalNodeRetention::default())
            .with_ext::<TxBaseRpcExtension>(())
            .build()
            .await
            .expect("source starts");
        let reader =
            archive_node(Arc::clone(&chain_spec), short_retention(), archive_args(&url)).await;
        let advance = |n: u64| {
            let (source, reader) = (&source, &reader);
            async move {
                for _ in 0..n {
                    source.advance_chain(1).await.expect("source advances");
                    reader.advance_chain(1).await.expect("reader advances");
                }
                let (a, b) = (source.latest_block(), reader.latest_block());
                assert_eq!(
                    (a.number, a.hash()),
                    (b.number, b.hash()),
                    "both nodes hold the same chain"
                );
            }
        };
        let (contract, mut tx_hashes) = build_active_blocks(&source).await;
        assert_eq!(
            build_active_blocks(&reader).await,
            (contract, tx_hashes.clone()),
            "both nodes get the same active blocks"
        );
        advance(RESUMED_BLOCK - 1 - ACTIVE_BLOCKS).await;
        let (resumed_call, resumed_hash) = contract_call(contract, 777, 2 * ACTIVE_BLOCKS);
        let resumed_txs =
            vec![l1_info_deposit(RESUMED_BLOCK), base_time_deposit(RESUMED_BLOCK), resumed_call];
        for node in [&source, &reader] {
            node.build_block_from_transactions(resumed_txs.clone()).await.expect("resumed block");
        }
        tx_hashes.push(resumed_hash);
        advance(3 * BLOCKS_PER_SEGMENT + 2 - RESUMED_BLOCK).await;
        let provider = source.blockchain_provider();
        for block in [ACTIVE_BLOCKS, RESUMED_BLOCK] {
            let accounts = provider.account_block_changeset(block).expect("account changes").len();
            let slots = provider.storage_changeset(block).expect("storage changes").len();
            assert!(
                accounts > 0 && slots > 0,
                "block {block} changes accounts and storage, got {accounts} and {slots}"
            );
        }

        let flags = |extra: &str| {
            format!(
                "--archive.exoware.url {url} --archive.exoware.namespace {NAMESPACE} \
                 --archive.exoware.segment-blocks {BLOCKS_PER_SEGMENT} --archive.exoware.provision \
                 {extra}"
            )
        };
        wait_for_persisted_finality(&source, 3 * BLOCKS_PER_SEGMENT, advance).await;
        let stdout = run_backfill_process(source.datadir(), flags("--to-block 22")).await;
        assert!(stdout.contains("storage_v2=true"), "the source uses storage v2: {stdout}");
        assert!(
            stdout.contains("outcome=Ok(Completed { segments: 2, "),
            "the first run publishes segments 0 and 1 below the cap: {stdout}"
        );
        assert_eq!(stored_markers(&store).await, vec![0, 1], "markers exactly 0..=1");

        let blocks: Vec<(u64, B256)> = (1..=ACTIVE_BLOCKS + 2)
            .chain([RESUMED_BLOCK])
            .map(|n| {
                let block = provider.block_by_number(n).expect("read").expect("block exists");
                (n, block.header.hash_slow())
            })
            .collect();
        let resumed_tag = format!("0x{RESUMED_BLOCK:x}");
        let resumed_block_hash = blocks.last().expect("resumed block").1;
        let resumed_requests = vec![
            ("eth_getBlockByNumber", json!([resumed_tag, true])),
            ("eth_getBlockReceipts", json!([resumed_tag])),
            ("eth_getLogs", json!([{ "blockHash": resumed_block_hash }])),
            ("eth_getStorageAt", json!([contract, "0x0", resumed_tag])),
        ];
        let requests: Vec<_> = number_requests(&blocks, contract, true)
            .into_iter()
            .chain(hash_requests(&blocks, &tx_hashes))
            .chain(resumed_requests.clone())
            .collect();
        let source_client = source.rpc_client().expect("source rpc client");
        let mut expected = Vec::with_capacity(requests.len());
        for (method, params) in &requests {
            let value = call(&source_client, method, params.clone()).await;
            assert!(
                value.get("code").is_none() && value.get("transport").is_none() && !value.is_null(),
                "{method} {params} must succeed on the unpruned source, got {value}"
            );
            expected.push(value);
        }
        assert_eq!(
            call(&source_client, "eth_getStorageAt", json!([contract, "0x0", resumed_tag])).await,
            json!(B256::from(U256::from(777))),
            "the resumed block stores 777"
        );

        while source.latest_block().number < TIP {
            advance(BLOCKS_PER_SEGMENT).await;
        }
        let reader_provider = reader.blockchain_provider();
        let reader_checkpoint = |segment| {
            reader_provider
                .get_prune_checkpoint(segment)
                .expect("checkpoint read")
                .and_then(|c| c.block_number)
        };
        for segment in [
            PruneSegment::Bodies,
            PruneSegment::Receipts,
            PruneSegment::AccountHistory,
            PruneSegment::StorageHistory,
        ] {
            let mut extra = 0;
            while reader_checkpoint(segment).is_none_or(|c| c < RESUMED_BLOCK)
                && extra < BLOCKS_PER_SEGMENT
            {
                advance(1).await;
                extra += 1;
            }
            let checkpoint = reader_checkpoint(segment);
            assert!(
                checkpoint.is_some_and(|c| c >= RESUMED_BLOCK),
                "the reader pruned {segment} through every compared block within \
                 {BLOCKS_PER_SEGMENT} extra blocks, got {checkpoint:?}"
            );
        }
        let reader_client = reader.rpc_client().expect("reader rpc client");
        for (method, params) in [&resumed_requests[0], &resumed_requests[3]] {
            let value = call(&reader_client, method, params.clone()).await;
            assert_eq!(
                value["code"],
                json!(PRUNED_HISTORY),
                "before the resume the reader can answer {method} {params} neither locally nor \
                 from the archive, got {value}"
            );
        }
        wait_for_persisted_finality(&source, 11 * BLOCKS_PER_SEGMENT - 1, advance).await;
        let stdout = run_backfill_process(
            source.datadir(),
            flags("--concurrency 3 --verify-existing --from-segment 0 --to-block 77"),
        )
        .await;
        assert!(
            stdout.contains("outcome=Ok(Completed { segments: 7, "),
            "the resumed run publishes segments 2..=8 below the cap: {stdout}"
        );
        assert_eq!(stored_markers(&store).await, (0..=8).collect::<Vec<_>>(), "markers 0..=8");

        for ((method, params), want) in requests.iter().zip(&expected) {
            assert_eq!(
                &call(&reader_client, method, params.clone()).await,
                want,
                "the pruned reader answers {method} {params} from the backfilled archive"
            );
        }
        simulator.abort();
    })
    .await
    .expect("test timed out");
}

/// Fix #14: a missing interior changeset static file (with intact outer files at both ends of
/// `first..=last`) must be rejected by both `SourceEligibility::check` (publishing zero markers)
/// and per-block `ProviderSource` reads, while genuinely empty blocks in intact jars still return
/// `Ok(Vec::new())`.
#[tokio::test(flavor = "multi_thread")]
async fn backfill_refuses_missing_interior_changeset_file_without_publishing() {
    tokio::time::timeout(E2E_TIMEOUT, async {
        let (simulator, url) = exoware_simulator::open_temp().await.expect("simulator starts");
        let store = ExowareStore::connect(&url, NAMESPACE, Duration::from_secs(5)).expect("store");
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let retention = LocalNodeRetention {
            pruning: PruningArgs::default(),
            static_files: StaticFilesArgs {
                blocks_per_file_account_change_sets: Some(BLOCKS_PER_SEGMENT),
                blocks_per_file_storage_change_sets: Some(BLOCKS_PER_SEGMENT),
                ..Default::default()
            },
        };
        let source = archive_builder(Arc::clone(&chain_spec), retention)
            .with_ext::<TxBaseRpcExtension>(())
            .build()
            .await
            .expect("source starts");
        build_active_blocks(&source).await;
        source.advance_chain(3 * BLOCKS_PER_SEGMENT + 2 - ACTIVE_BLOCKS).await.expect("advance");
        wait_for_persisted_finality(&source, 3 * BLOCKS_PER_SEGMENT, |n| {
            let source = &source;
            async move {
                source.advance_chain(n).await.expect("advance");
            }
        })
        .await;

        let datadir = source.datadir().to_path_buf();
        let damaged = tempfile::tempdir().expect("tempdir");
        copy_dir_recursive(&datadir, damaged.path());
        let csoff_damaged = tempfile::tempdir().expect("tempdir");
        copy_dir_recursive(&datadir, csoff_damaged.path());
        drop(source);

        // Remove only the interior 8..=15 account-change-sets files.
        let sf_dir = damaged.path().join("static_files");
        let mut removed = 0usize;
        for entry in std::fs::read_dir(&sf_dir).expect("read static_files") {
            let entry = entry.expect("entry");
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("static_file_account-change-sets_8_15") {
                std::fs::remove_file(entry.path()).expect("remove interior jar file");
                removed += 1;
            }
        }
        assert!(removed > 0, "interior 8..=15 account-change-sets static files must exist");

        let (factory, provider) = ArchiveBackfill::open_source(
            Arc::clone(&chain_spec),
            ReadOnlyConfig::from_dirs(
                damaged.path(),
                damaged.path().join("static_files"),
                damaged.path().join("rocksdb"),
            ),
            reth_tasks::Runtime::test(),
        )
        .expect("damaged datadir opens read-only");
        assert!(factory.cached_storage_settings().is_v2(), "datadir must use storage v2");
        let files = factory.static_file_provider();
        assert_eq!(
            files.get_lowest_range_start(StaticFileSegment::AccountChangeSets),
            Some(0),
            "lowest static file still starts at block 0"
        );
        assert!(
            files.get_highest_static_file_block(StaticFileSegment::AccountChangeSets)
                >= Some(3 * BLOCKS_PER_SEGMENT - 1),
            "highest static file still covers segment 2"
        );

        // Preflight rejects the interior gap and leaves the store completely empty.
        let args = ArchiveArgs {
            exoware: ExowareArchiveArgs {
                archive_exoware_url: Some(url.clone()),
                archive_exoware_namespace: NAMESPACE.to_string(),
                archive_exoware_provision: true,
                archive_exoware_segment_blocks: BLOCKS_PER_SEGMENT,
                archive_exoware_timeout: Duration::from_secs(2),
                ..ExowareArchiveArgs::default()
            },
            ..ArchiveArgs::default()
        };
        let job = ArchiveBackfill {
            args: ArchiveBackfillArgs {
                archive: args,
                from_segment: Some(0),
                to_block: Some(3 * BLOCKS_PER_SEGMENT - 1),
                concurrency: 1,
                verify_existing: false,
            },
            chain_spec: Arc::clone(&chain_spec),
        };
        let err = job
            .run(&factory, provider.clone(), std::future::pending())
            .await
            .expect_err("backfill must refuse missing interior account-change-sets jar");
        assert!(
            matches!(
                err,
                BackfillError::SourceIneligible { block: 8, family: "account changesets", .. }
            ),
            "refusal must name block 8 and account changesets, got {err:?}"
        );
        assert_eq!(
            stored_markers(&store).await,
            Vec::<u64>::new(),
            "no marker may be published when an interior changeset file is missing"
        );

        // Even bypassing preflight, per-block reads must fail on the missing interior jar rather
        // than returning a silent empty changeset, while genuinely empty blocks in intact jars
        // still return Ok(Vec::new()).
        let block_source = ProviderSource::new(provider);
        assert!(
            block_source.account_changes(10).is_err(),
            "per-block account_changes read in missing interior jar must error, not return empty"
        );
        assert_eq!(
            block_source.storage_changes(17).expect("intact empty block storage changes"),
            Vec::new(),
            "genuinely empty block in intact jar must still return Ok(empty)"
        );

        // Removing only the `.csoff` sidecar for an interior storage-change-sets jar must also
        // fail both preflight and per-block reads.
        let csoff_path =
            csoff_damaged.path().join("static_files/static_file_storage-change-sets_8_15.csoff");
        assert!(csoff_path.exists(), "storage-change-sets 8..=15 .csoff sidecar must exist");
        std::fs::remove_file(&csoff_path).expect("remove .csoff sidecar");
        let (factory2, provider2) = ArchiveBackfill::open_source(
            Arc::clone(&chain_spec),
            ReadOnlyConfig::from_dirs(
                csoff_damaged.path(),
                csoff_damaged.path().join("static_files"),
                csoff_damaged.path().join("rocksdb"),
            ),
            reth_tasks::Runtime::test(),
        )
        .expect("csoff-damaged datadir opens read-only");
        let err = job
            .run(&factory2, provider2.clone(), std::future::pending())
            .await
            .expect_err("backfill must refuse missing .csoff sidecar");
        assert!(
            matches!(
                err,
                BackfillError::SourceIneligible { block: 8, family: "storage changesets", .. }
            ),
            "refusal must name block 8 and storage changesets, got {err:?}"
        );
        assert_eq!(stored_markers(&store).await, Vec::<u64>::new(), "still no marker published");
        assert!(
            ProviderSource::new(provider2).storage_changes(10).is_err(),
            "per-block storage_changes read without .csoff sidecar must error"
        );

        simulator.abort();
    })
    .await
    .expect("test timed out");
}
