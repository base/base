//! E2E tests for the snapshotter streaming upload flow using `MinIO`.

use std::{
    collections::{BTreeMap, HashMap},
    io::{Read, Write},
    num::NonZeroUsize,
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, Result};
use async_trait::async_trait;
use base_snapshotter::{
    ChunkFilename, ComponentManifest, ContainerManager, DockerContainerManager,
    ManifestGenerationParams, SnapshotGenerator, SnapshotManifest, SnapshotUploader, Snapshotter,
    SnapshotterConfig, StreamingS3ArchiveSink, TipChecker, TipStatus,
};
use bollard::{
    Docker,
    models::ContainerCreateBody,
    query_parameters::{
        CreateContainerOptionsBuilder, CreateImageOptionsBuilder, InspectContainerOptions,
        RemoveContainerOptions, StartContainerOptions, StopContainerOptionsBuilder as StopBuilder,
    },
};
use futures::StreamExt;
use serial_test::serial;
use tokio::time::{Duration, sleep, timeout};

mod common;
use common::TestHarness;

struct MockContainerManager {
    running: AtomicBool,
    stop_called: AtomicBool,
    start_called: AtomicBool,
    stopped_containers: Mutex<Vec<String>>,
    started_containers: Mutex<Vec<String>>,
}

impl MockContainerManager {
    const fn new() -> Self {
        Self {
            running: AtomicBool::new(true),
            stop_called: AtomicBool::new(false),
            start_called: AtomicBool::new(false),
            stopped_containers: Mutex::new(Vec::new()),
            started_containers: Mutex::new(Vec::new()),
        }
    }

    fn was_stopped(&self) -> bool {
        self.stop_called.load(Ordering::Relaxed)
    }

    fn was_started(&self) -> bool {
        self.start_called.load(Ordering::Relaxed)
    }

    fn stopped_container(&self, container_name: &str) -> bool {
        self.stopped_containers
            .lock()
            .expect("lock should not be poisoned")
            .iter()
            .any(|name| name == container_name)
    }

    fn started_container(&self, container_name: &str) -> bool {
        self.started_containers
            .lock()
            .expect("lock should not be poisoned")
            .iter()
            .any(|name| name == container_name)
    }

    fn stopped_container_names(&self) -> Vec<String> {
        self.stopped_containers.lock().expect("lock should not be poisoned").clone()
    }

    fn started_container_names(&self) -> Vec<String> {
        self.started_containers.lock().expect("lock should not be poisoned").clone()
    }
}

#[async_trait]
impl ContainerManager for MockContainerManager {
    async fn stop(&self, container_name: &str) -> Result<()> {
        self.running.store(false, Ordering::Relaxed);
        self.stop_called.store(true, Ordering::Relaxed);
        self.stopped_containers
            .lock()
            .expect("lock should not be poisoned")
            .push(container_name.to_string());
        Ok(())
    }

    async fn start(&self, container_name: &str) -> Result<()> {
        self.running.store(true, Ordering::Relaxed);
        self.start_called.store(true, Ordering::Relaxed);
        self.started_containers
            .lock()
            .expect("lock should not be poisoned")
            .push(container_name.to_string());
        Ok(())
    }

    async fn is_running(&self, _container_name: &str) -> Result<bool> {
        Ok(self.running.load(Ordering::Relaxed))
    }
}

/// Mock tip checker that returns a fixed at-tip status without any RPC calls.
struct MockTipChecker {
    at_tip: bool,
}

impl MockTipChecker {
    const fn new(at_tip: bool) -> Self {
        Self { at_tip }
    }
}

#[async_trait]
impl TipChecker for MockTipChecker {
    async fn check_tip(&self, _threshold: std::time::Duration) -> Result<TipStatus> {
        Ok(TipStatus { block_number: 100, at_tip: self.at_tip })
    }
}

/// Builds a `SnapshotterConfig` for orchestrator tests. `source_datadir` is set
/// to a nonexistent path so `generate_and_upload` fails deterministically.
fn test_config(bucket: &str, tmp: &Path) -> SnapshotterConfig {
    SnapshotterConfig {
        container_name: "fake-el".to_string(),
        consensus_container_name: Some("fake-cl".to_string()),
        el_rpc_url: "http://127.0.0.1:8545".parse().expect("valid test URL"),
        tip_threshold_secs: base_snapshotter::DEFAULT_TIP_THRESHOLD_SECS,
        source_datadir: tmp.join("nonexistent-datadir"),
        bucket: bucket.to_string(),
        prefix: "test".to_string(),
        chain_id: 8453,
        block: None,
        blocks_per_file: Some(500_000),
        snapshot_threads: None,
        // Matches the CLI default.
        max_streaming_archives: NonZeroUsize::new(4)
            .expect("default streaming archive count should be non-zero"),
        max_streaming_part_uploads: NonZeroUsize::new(
            base_snapshotter::DEFAULT_MAX_STREAMING_PART_UPLOADS,
        )
        .expect("default streaming part upload count should be non-zero"),
        retain_runs: NonZeroUsize::new(3).expect("retain runs should be non-zero"),
        docker_socket: "/var/run/docker.sock".to_string(),
        s3_config_type: base_snapshotter::S3ConfigType::Aws,
        s3_endpoint: None,
        s3_region: "us-east-1".to_string(),
        s3_access_key_id: None,
        s3_secret_access_key: None,
        public_base_url: None,
        upload_proofs: false,
    }
}

/// Parses a `manifest.json` written into `output_dir` by `SnapshotGenerator::generate_manifest`.
fn parse_local_manifest(output_dir: &Path) -> Result<SnapshotManifest> {
    let bytes = std::fs::read(output_dir.join("manifest.json"))?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// Minimal `SnapshotManifest` with no components, published by seeded earlier runs.
const fn empty_manifest(block: u64) -> SnapshotManifest {
    SnapshotManifest {
        block,
        chain_id: 8453,
        storage_version: 2,
        timestamp: 0,
        base_url: None,
        reth_version: None,
        components: BTreeMap::new(),
        extensions: BTreeMap::new(),
    }
}

/// Static-file segment names as reth writes them on disk.
const STATIC_FILE_SEGMENTS: &[&str] = &[
    "headers",
    "transactions",
    "transaction-senders",
    "receipts",
    "account-change-sets",
    "storage-change-sets",
];

/// Manifest names of the chunked components, in the same order as [`STATIC_FILE_SEGMENTS`].
const CHUNK_COMPONENTS: &[&str] = &[
    "headers",
    "transactions",
    "transaction_senders",
    "receipts",
    "account_changesets",
    "storage_changesets",
];

/// Number of proofs DB files [`create_datadir`] writes.
const PROOFS_FILE_COUNT: usize = 7;

/// Fill byte for seeded shared objects; a generated zstd archive never consists solely of it.
const PLACEHOLDER_BYTE: u8 = b'o';

/// Writes a reth-like datadir with an mdbx state DB, a `RocksDB` index, a proofs DB, and
/// `num_chunks` 500,000-block static-file ranges for every chunked segment.
///
/// Each static file contains [`static_file_contents`], so rewriting a range is idempotent.
fn create_datadir(dir: &Path, num_chunks: u64) -> Result<()> {
    std::fs::create_dir_all(dir.join("db"))?;
    std::fs::write(dir.join("db/mdbx.dat"), b"state-data")?;

    std::fs::create_dir_all(dir.join("rocksdb"))?;
    std::fs::write(dir.join("rocksdb/CURRENT"), b"rocksdb-current")?;

    let proofs_dir = dir.join("proofs");
    std::fs::create_dir_all(&proofs_dir)?;
    std::fs::write(proofs_dir.join("CURRENT"), b"MANIFEST-000014\n")?;
    std::fs::write(proofs_dir.join("IDENTITY"), b"identity-bytes")?;
    std::fs::write(proofs_dir.join("LOCK"), b"")?;
    std::fs::write(proofs_dir.join("MANIFEST-000014"), b"manifest-data")?;
    std::fs::write(proofs_dir.join("OPTIONS-000007"), b"options-data")?;
    std::fs::write(proofs_dir.join("000060.sst"), b"sst-data")?;
    std::fs::write(proofs_dir.join("000801.log"), b"wal-data")?;

    let static_dir = dir.join("static_files");
    std::fs::create_dir_all(&static_dir)?;
    for segment in STATIC_FILE_SEGMENTS {
        for chunk in 0..num_chunks {
            std::fs::write(
                static_dir.join(static_file_name(segment, chunk)),
                static_file_contents(segment, chunk),
            )?;
        }
    }
    Ok(())
}

/// Returns reth's static-file name for a segment's 500,000-block range.
fn static_file_name(segment: &str, chunk: u64) -> String {
    let start = chunk * 500_000;
    format!("static_file_{segment}_{start}_{}", start + 499_999)
}

/// Returns the contents [`create_datadir`] writes for a segment's range.
fn static_file_contents(segment: &str, chunk: u64) -> Vec<u8> {
    format!("{segment}-chunk-{chunk}").into_bytes()
}

/// Builds an uploader and orchestrator config that snapshot `source_datadir` at `block` into
/// `prefix`, packaging proofs and retaining three completed runs.
fn snapshot_parts(
    harness: &TestHarness,
    prefix: &str,
    public_base_url: Option<&str>,
    source_datadir: &Path,
    block: u64,
) -> (SnapshotUploader, SnapshotterConfig) {
    let uploader = SnapshotUploader::new(
        harness.storage_client.clone(),
        harness.bucket_name.clone(),
        prefix.to_string(),
        public_base_url.map(str::to_owned),
    );
    let mut config = test_config(&harness.bucket_name, source_datadir);
    config.source_datadir = source_datadir.to_path_buf();
    config.prefix = prefix.to_string();
    config.public_base_url = public_base_url.map(str::to_owned);
    config.block = Some(block);
    config.upload_proofs = true;
    (uploader, config)
}

/// Runs the live snapshot pipeline against `MinIO` and returns the published run's timestamp.
///
/// `Snapshotter::run` lists shared static files, fetches the previous manifest, streams every
/// generated archive through `StreamingS3ArchiveSink`, and then calls `publish_streamed_manifest`.
async fn run_snapshot(
    harness: &TestHarness,
    prefix: &str,
    public_base_url: Option<&str>,
    source_datadir: &Path,
    block: u64,
) -> Result<u64> {
    let (uploader, config) =
        snapshot_parts(harness, prefix, public_base_url, source_datadir, block);
    Snapshotter::new(
        MockContainerManager::new(),
        MockTipChecker::new(true),
        uploader.clone(),
        config,
    )
    .run()
    .await?;
    latest_run_timestamp(&uploader).await
}

/// Returns the timestamp of the newest run with a published manifest.
async fn latest_run_timestamp(uploader: &SnapshotUploader) -> Result<u64> {
    uploader
        .list_completed_runs()
        .await?
        .first()
        .map(|run| run.timestamp)
        .context("no completed snapshot run was published")
}

/// Generates archives for `source_datadir` locally and returns the manifest describing them,
/// standing in for the manifest an earlier run published.
fn generate_baseline_manifest(source_datadir: &Path, block: u64) -> Result<SnapshotManifest> {
    let output = tempfile::tempdir()?;
    SnapshotGenerator::generate_manifest(&ManifestGenerationParams {
        source_datadir,
        output_dir: Some(output.path()),
        chain_id: 8453,
        base_url: None,
        block: Some(block),
        blocks_per_file: Some(500_000),
        remote_static_files: &HashMap::new(),
        previous_manifest: None,
        upload_proofs: true,
        reth_version: None,
    })?;
    parse_local_manifest(output.path())
}

/// Publishes `previous` as the manifest of run `1699000000` and uploads, for every finalized
/// chunk it lists, a placeholder object of `PLACEHOLDER_BYTE`s sized to match the manifest.
async fn seed_previous_run(
    harness: &TestHarness,
    prefix: &str,
    previous: &SnapshotManifest,
) -> Result<()> {
    let s3 = &harness.storage_client;
    let bucket = &harness.bucket_name;
    s3.put_object()
        .bucket(bucket)
        .key(format!("{prefix}/1699000000/manifest.json"))
        .body(serde_json::to_vec(previous)?.into())
        .send()
        .await?;

    for (component, archive) in &previous.components {
        let ComponentManifest::Chunked(chunked) = archive else { continue };
        let finalized_chunks = chunked.chunk_sizes.len().saturating_sub(1);
        for (chunk, size) in chunked.chunk_sizes.iter().take(finalized_chunks).enumerate() {
            let start = chunk as u64 * chunked.blocks_per_file;
            let end = start + chunked.blocks_per_file - 1;
            s3.put_object()
                .bucket(bucket)
                .key(format!(
                    "{prefix}/static_files/{}",
                    ChunkFilename::format(component, start, end)
                ))
                .body(vec![PLACEHOLDER_BYTE; usize::try_from(*size)?].into())
                .send()
                .await?;
        }
    }
    Ok(())
}

/// Decodes a `.tar.zst` archive into its entry paths and contents.
fn archive_entries(archive: &[u8]) -> Result<Vec<(String, Vec<u8>)>> {
    let mut entries = Vec::new();
    for entry in tar::Archive::new(zstd::Decoder::new(archive)?).entries()? {
        let mut entry = entry?;
        let path = entry.path()?.to_string_lossy().into_owned();
        let mut contents = Vec::new();
        entry.read_to_end(&mut contents)?;
        entries.push((path, contents));
    }
    Ok(entries)
}

/// Asserts that `key` holds a streamed archive of exactly one static file for `segment`'s range.
async fn assert_static_chunk_archive(
    harness: &TestHarness,
    key: &str,
    segment: &str,
    chunk: u64,
) -> Result<()> {
    let archive = get_object_bytes(&harness.storage_client, &harness.bucket_name, key).await?;
    assert_eq!(
        archive_entries(&archive)?,
        [(
            format!("static_files/{}", static_file_name(segment, chunk)),
            static_file_contents(segment, chunk)
        )],
        "{key} should hold the streamed archive of {segment} range {chunk}"
    );
    Ok(())
}

/// Returns whether `key` exists in the test bucket.
async fn object_exists(harness: &TestHarness, key: &str) -> bool {
    harness.storage_client.head_object().bucket(&harness.bucket_name).key(key).send().await.is_ok()
}

/// Streams a full snapshot and checks object placement and the published manifest: finalized
/// chunks go to shared `static_files/`, while the latest chunk of every component, state,
/// `RocksDB` indices, proofs, and the manifest go to the timestamped run directory.
#[tokio::test]
#[serial]
async fn streams_snapshot_artifacts_to_minio() -> Result<()> {
    let harness = TestHarness::new().await?;
    let source = tempfile::tempdir()?;
    create_datadir(source.path(), 2)?;

    let timestamp = run_snapshot(
        &harness,
        "mainnet",
        Some("https://snapshots.example.com"),
        source.path(),
        1_000_000,
    )
    .await?;
    let s3 = &harness.storage_client;
    let bucket = &harness.bucket_name;
    let run_prefix = format!("mainnet/{timestamp}");

    let state = get_object_bytes(s3, bucket, &format!("{run_prefix}/state.tar.zst")).await?;
    assert_eq!(
        archive_entries(&state)?,
        [("db/mdbx.dat".to_string(), b"state-data".to_vec())],
        "state should be streamed to the run dir"
    );
    let rocksdb =
        get_object_bytes(s3, bucket, &format!("{run_prefix}/rocksdb_indices.tar.zst")).await?;
    assert_eq!(
        archive_entries(&rocksdb)?,
        [("rocksdb/CURRENT".to_string(), b"rocksdb-current".to_vec())],
        "rocksdb indices should be streamed to the run dir"
    );
    let proofs = get_object_bytes(s3, bucket, &format!("{run_prefix}/proofs.tar.zst")).await?;
    let proofs_entries = archive_entries(&proofs)?;
    assert_eq!(proofs_entries.len(), PROOFS_FILE_COUNT, "proofs archive should hold every file");
    assert!(
        proofs_entries
            .iter()
            .any(|(path, contents)| path == "proofs/000060.sst"
                && contents.as_slice() == b"sst-data"),
        "proofs archive should hold the proofs DB files"
    );

    let manifest_body =
        get_object_bytes(s3, bucket, &format!("{run_prefix}/manifest.json")).await?;
    let manifest: serde_json::Value = serde_json::from_slice(&manifest_body)?;
    assert_eq!(manifest["block"], 1_000_000, "manifest block mismatch");
    assert_eq!(manifest["chain_id"], 8453, "manifest chain_id mismatch");
    assert_eq!(
        manifest["base_url"], "https://snapshots.example.com/mainnet",
        "manifest base_url should point at snapshot root"
    );
    assert_eq!(
        manifest["components"]["state"]["file"],
        format!("{timestamp}/state.tar.zst"),
        "manifest should point state at the timestamped run dir"
    );
    assert_eq!(
        manifest["components"]["rocksdb_indices"]["file"],
        format!("{timestamp}/rocksdb_indices.tar.zst"),
        "manifest should point rocksdb indices at the timestamped run dir"
    );
    assert_eq!(
        manifest["components"]["proofs"]["file"], "proofs.tar.zst",
        "proofs must remain a sibling of manifest.json for ProofsDownloader"
    );
    let proofs_output_files = manifest["components"]["proofs"]["output_files"]
        .as_array()
        .expect("proofs output_files should be an array");
    assert_eq!(
        proofs_output_files.len(),
        PROOFS_FILE_COUNT,
        "every proofs DB file should be recorded in the published manifest"
    );
    assert!(
        proofs_output_files
            .iter()
            .all(|file| file["path"].as_str().is_some_and(|path| path.starts_with("proofs/"))),
        "proofs output_files paths should all be under proofs/"
    );
    let components = manifest["components"].as_object().expect("components should be an object");
    assert_eq!(components.len(), 9, "should have all 9 component types");
    assert_eq!(
        manifest["components"]["headers"]["chunk_files"],
        serde_json::json!([
            "static_files/headers-0-499999.tar.zst",
            format!("{timestamp}/headers-500000-999999.tar.zst"),
        ]),
        "headers chunk_files should split finalized and tip paths"
    );

    for (segment, component) in STATIC_FILE_SEGMENTS.iter().zip(CHUNK_COMPONENTS) {
        let finalized_key = format!("mainnet/static_files/{component}-0-499999.tar.zst");
        assert_static_chunk_archive(&harness, &finalized_key, segment, 0).await?;

        let latest_key = format!("{run_prefix}/{component}-500000-999999.tar.zst");
        assert_static_chunk_archive(&harness, &latest_key, segment, 1).await?;

        assert!(
            !object_exists(
                &harness,
                &format!("mainnet/static_files/{component}-500000-999999.tar.zst")
            )
            .await,
            "{component} latest chunk must not be written to static_files/"
        );
    }

    Ok(())
}

/// With an empty prefix, the run directory is the bare timestamp. On a fresh bucket, a
/// single-range component's only chunk is the latest one, so nothing goes to shared storage.
#[tokio::test]
#[serial]
async fn streams_snapshot_with_empty_prefix_on_first_run() -> Result<()> {
    let harness = TestHarness::new().await?;
    let source = tempfile::tempdir()?;
    create_datadir(source.path(), 1)?;

    let timestamp =
        run_snapshot(&harness, "", Some("https://snapshots.example.com"), source.path(), 100)
            .await?;
    let s3 = &harness.storage_client;
    let bucket = &harness.bucket_name;

    for archive in ["state.tar.zst", "rocksdb_indices.tar.zst", "proofs.tar.zst"] {
        assert!(
            object_exists(&harness, &format!("{timestamp}/{archive}")).await,
            "{archive} should be in the bare timestamp dir"
        );
    }

    let manifest_body = get_object_bytes(s3, bucket, &format!("{timestamp}/manifest.json")).await?;
    let manifest: serde_json::Value = serde_json::from_slice(&manifest_body)?;
    assert_eq!(manifest["block"], 100, "manifest should be in the bare timestamp dir");
    assert_eq!(
        manifest["base_url"], "https://snapshots.example.com",
        "manifest base_url should point at snapshot root"
    );
    assert_eq!(
        manifest["components"]["state"]["file"],
        format!("{timestamp}/state.tar.zst"),
        "manifest should point state at the timestamped run dir"
    );
    assert_eq!(
        manifest["components"]["proofs"]["file"], "proofs.tar.zst",
        "proofs must remain a sibling of manifest.json for ProofsDownloader"
    );
    assert_eq!(
        manifest["components"]["headers"]["chunk_files"],
        serde_json::json!([format!("{timestamp}/headers-0-499999.tar.zst")]),
        "single-chunk headers should live under the timestamp directory"
    );

    assert_static_chunk_archive(
        &harness,
        &format!("{timestamp}/headers-0-499999.tar.zst"),
        "headers",
        0,
    )
    .await?;
    assert!(
        !object_exists(&harness, "static_files/headers-0-499999.tar.zst").await,
        "latest headers chunk must not be in static_files/"
    );

    Ok(())
}

/// Finalized chunks whose BLAKE3 hashes and shared object size match the previous manifest are
/// neither regenerated nor re-uploaded, and the published manifest keeps their metadata.
#[tokio::test]
#[serial]
async fn streaming_skips_finalized_chunks_when_blake3_matches() -> Result<()> {
    let harness = TestHarness::new().await?;
    let source = tempfile::tempdir()?;
    create_datadir(source.path(), 2)?;
    let previous = generate_baseline_manifest(source.path(), 1_000_000)?;
    seed_previous_run(&harness, "diff-match", &previous).await?;

    let timestamp = run_snapshot(&harness, "diff-match", None, source.path(), 1_000_000).await?;
    let s3 = &harness.storage_client;
    let bucket = &harness.bucket_name;

    for (segment, component) in STATIC_FILE_SEGMENTS.iter().zip(CHUNK_COMPONENTS) {
        let ComponentManifest::Chunked(previous_chunks) = &previous.components[*component] else {
            unreachable!("static-file components are chunked")
        };
        let finalized_key = format!("diff-match/static_files/{component}-0-499999.tar.zst");
        let finalized = get_object_bytes(s3, bucket, &finalized_key).await?;
        assert!(
            finalized.len() as u64 == previous_chunks.chunk_sizes[0]
                && finalized.iter().all(|byte| *byte == PLACEHOLDER_BYTE),
            "{component} finalized chunk should be skipped when blake3 matches"
        );

        let latest_key = format!("diff-match/{timestamp}/{component}-500000-999999.tar.zst");
        assert_static_chunk_archive(&harness, &latest_key, segment, 1).await?;
    }

    let manifest_body =
        get_object_bytes(s3, bucket, &format!("diff-match/{timestamp}/manifest.json")).await?;
    let manifest: SnapshotManifest = serde_json::from_slice(&manifest_body)?;
    let (ComponentManifest::Chunked(published), ComponentManifest::Chunked(previous)) =
        (&manifest.components["headers"], &previous.components["headers"])
    else {
        unreachable!("headers is chunked")
    };
    assert_eq!(
        published.chunk_output_files[0], previous.chunk_output_files[0],
        "download manifest should preserve output-file metadata for skipped chunks"
    );
    assert_eq!(
        published.chunk_sizes[0], previous.chunk_sizes[0],
        "download manifest should keep the shared object size for skipped chunks"
    );

    Ok(())
}

/// A finalized chunk whose shared object size still matches the previous manifest is regenerated
/// and re-uploaded when its source BLAKE3 hashes differ.
#[tokio::test]
#[serial]
async fn streaming_reuploads_on_blake3_mismatch_even_when_size_matches() -> Result<()> {
    let harness = TestHarness::new().await?;
    let source = tempfile::tempdir()?;
    create_datadir(source.path(), 2)?;
    let mut previous = generate_baseline_manifest(source.path(), 1_000_000)?;
    for archive in previous.components.values_mut() {
        if let ComponentManifest::Chunked(chunked) = archive {
            for file in &mut chunked.chunk_output_files[0] {
                file.blake3 = format!("stale-{}", file.blake3);
            }
        }
    }
    seed_previous_run(&harness, "diff-mismatch", &previous).await?;

    let timestamp = run_snapshot(&harness, "diff-mismatch", None, source.path(), 1_000_000).await?;

    for (segment, component) in STATIC_FILE_SEGMENTS.iter().zip(CHUNK_COMPONENTS) {
        let finalized_key = format!("diff-mismatch/static_files/{component}-0-499999.tar.zst");
        assert_static_chunk_archive(&harness, &finalized_key, segment, 0).await?;

        let latest_key = format!("diff-mismatch/{timestamp}/{component}-500000-999999.tar.zst");
        assert_static_chunk_archive(&harness, &latest_key, segment, 1).await?;
    }

    Ok(())
}

/// Verifies a former tip is uploaded to shared storage after the next range opens.
#[tokio::test]
#[serial]
async fn finalizing_previous_latest_chunk_uploads_it_to_shared_storage() -> Result<()> {
    let harness = TestHarness::new().await?;
    let source = tempfile::tempdir()?;
    create_datadir(source.path(), 1)?;

    let first = run_snapshot(&harness, "finalize-tip", None, source.path(), 500_000).await?;
    assert_static_chunk_archive(
        &harness,
        &format!("finalize-tip/{first}/headers-0-499999.tar.zst"),
        "headers",
        0,
    )
    .await?;
    assert!(
        !object_exists(&harness, "finalize-tip/static_files/headers-0-499999.tar.zst").await,
        "first run should keep its latest chunk out of shared storage"
    );

    // Run directories are named by whole-second timestamps.
    sleep(Duration::from_secs(1)).await;
    create_datadir(source.path(), 2)?;
    let second = run_snapshot(&harness, "finalize-tip", None, source.path(), 1_000_000).await?;
    assert!(second > first, "second run should publish a newer run directory");

    assert_static_chunk_archive(
        &harness,
        "finalize-tip/static_files/headers-0-499999.tar.zst",
        "headers",
        0,
    )
    .await?;
    assert_static_chunk_archive(
        &harness,
        &format!("finalize-tip/{second}/headers-500000-999999.tar.zst"),
        "headers",
        1,
    )
    .await?;

    Ok(())
}

/// Publishing a run writes a fresh run directory, leaves retained runs untouched, prunes completed
/// runs beyond the retention window, and never prunes shared `static_files/`.
#[tokio::test]
#[serial]
async fn publishing_prunes_expired_runs_and_keeps_shared_static_files() -> Result<()> {
    let harness = TestHarness::new().await?;
    let s3 = &harness.storage_client;
    let bucket = &harness.bucket_name;

    let previous_manifest = serde_json::to_vec(&empty_manifest(1_500_000))?;
    for timestamp in 1_699_000_000u64..=1_699_000_002 {
        for (name, body) in [
            ("state.tar.zst", format!("old-state-{timestamp}").into_bytes()),
            ("manifest.json", previous_manifest.clone()),
        ] {
            s3.put_object()
                .bucket(bucket)
                .key(format!("prune/{timestamp}/{name}"))
                .body(body.into())
                .send()
                .await?;
        }
    }
    s3.put_object()
        .bucket(bucket)
        .key("prune/static_files/headers-0-499999.tar.zst")
        .body(b"shared-chunk".to_vec().into())
        .send()
        .await?;

    let source = tempfile::tempdir()?;
    create_datadir(source.path(), 1)?;
    // `test_config` retains three completed runs.
    let timestamp = run_snapshot(&harness, "prune", None, source.path(), 100).await?;

    let state = get_object_bytes(s3, bucket, &format!("prune/{timestamp}/state.tar.zst")).await?;
    assert_eq!(
        archive_entries(&state)?,
        [("db/mdbx.dat".to_string(), b"state-data".to_vec())],
        "fresh state should be in the new run dir"
    );

    for timestamp in [1_699_000_001u64, 1_699_000_002] {
        let old_state =
            get_object_bytes(s3, bucket, &format!("prune/{timestamp}/state.tar.zst")).await?;
        assert_eq!(
            old_state,
            format!("old-state-{timestamp}").into_bytes(),
            "retained run {timestamp} should be untouched"
        );
    }
    for name in ["state.tar.zst", "manifest.json"] {
        assert!(
            !object_exists(&harness, &format!("prune/1699000000/{name}")).await,
            "expired run object {name} should be pruned"
        );
    }
    assert_eq!(
        get_object_bytes(s3, bucket, "prune/static_files/headers-0-499999.tar.zst").await?,
        b"shared-chunk",
        "shared static_files/ must never be pruned"
    );

    Ok(())
}

/// Verifies the synchronous tar/zstd producer can send an archive straight to a multipart S3
/// object. The test intentionally has no local archive path: the only copy of the compressed
/// bytes is the bounded in-memory multipart buffer before `MinIO` acknowledges each part.
#[tokio::test]
#[serial]
async fn streams_tar_zstd_archive_to_minio_multipart_upload() -> Result<()> {
    let harness = TestHarness::new().await?;
    let uploader = SnapshotUploader::new(
        harness.storage_client.clone(),
        harness.bucket_name.clone(),
        "streaming".to_string(),
        None,
    );
    let key = "streaming/state.tar.zst";
    let stream = uploader.start_streaming_multipart_upload(key).await?;

    let (stream, expected_contents) = tokio::task::spawn_blocking(move || -> Result<_> {
        let mut stream = stream;
        let expected_contents = b"snapshot archive content written directly to S3".to_vec();

        {
            let mut encoder = zstd::Encoder::new(&mut stream, 0)?;
            encoder.include_checksum(true)?;
            let mut archive = tar::Builder::new(encoder);
            let mut header = tar::Header::new_gnu();
            header.set_size(expected_contents.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            archive.append_data(&mut header, "db/mdbx.dat", expected_contents.as_slice())?;
            let encoder = archive.into_inner()?;
            encoder.finish()?;
        }

        // This must be after `encoder.finish()`: zstd writes the frame trailer and checksum
        // during finalization, and the multipart consumer only completes after this signal.
        stream.finish()?;
        Ok((stream, expected_contents))
    })
    .await??;

    let compressed_size = stream.bytes_written();
    assert!(compressed_size > 0, "the zstd stream should contain bytes");
    assert_eq!(stream.complete().await?, compressed_size);

    let uploaded = get_object_bytes(&harness.storage_client, &harness.bucket_name, key).await?;
    assert_eq!(uploaded.len() as u64, compressed_size);

    let decoder = zstd::Decoder::new(uploaded.as_slice())?;
    let mut archive = tar::Archive::new(decoder);
    let mut entries = archive.entries()?;
    let mut entry = entries.next().expect("archive should contain its input file")?;
    assert_eq!(entry.path()?.as_ref(), Path::new("db/mdbx.dat"));
    let mut actual_contents = Vec::new();
    entry.read_to_end(&mut actual_contents)?;
    assert_eq!(actual_contents, expected_contents);
    assert!(entries.next().is_none(), "archive should contain exactly one input file");

    Ok(())
}

/// An unfinished archive must never be published. Dropping the writer closes the producer
/// channel, which makes the async consumer abort its S3 multipart upload.
#[tokio::test]
#[serial]
async fn unfinished_stream_aborts_multipart_upload() -> Result<()> {
    let harness = TestHarness::new().await?;
    let uploader = SnapshotUploader::new(
        harness.storage_client.clone(),
        harness.bucket_name.clone(),
        "streaming-abort".to_string(),
        None,
    );
    let key = "streaming-abort/unpublished.tar.zst";
    let mut stream = uploader.start_streaming_multipart_upload(key).await?;
    stream.write_all(b"incomplete zstd frame")?;

    let error = stream.complete().await.expect_err("unfinalized stream must fail");
    assert!(error.to_string().contains("was not finalized"));

    timeout(Duration::from_secs(5), async {
        loop {
            let response = harness
                .storage_client
                .list_multipart_uploads()
                .bucket(&harness.bucket_name)
                .prefix(key)
                .send()
                .await
                .expect("list multipart uploads should succeed");
            if response.uploads().is_empty() {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("unfinalized multipart upload should be aborted");

    assert!(
        harness
            .storage_client
            .head_object()
            .bucket(&harness.bucket_name)
            .key(key)
            .send()
            .await
            .is_err(),
        "unfinalized stream must not publish an object"
    );

    Ok(())
}

/// Exercises Base's selective snapshot generator through the streaming sink. This verifies the
/// generator finalizes tar/zstd before the sink publishes the object and does not require a local
/// archive output directory.
#[tokio::test]
#[serial]
async fn snapshot_generator_streams_archives_to_minio() -> Result<()> {
    let harness = TestHarness::new().await?;
    let uploader = SnapshotUploader::new(
        harness.storage_client.clone(),
        harness.bucket_name.clone(),
        "generator-streaming".to_string(),
        None,
    );
    let sink = StreamingS3ArchiveSink::new(
        uploader,
        tokio::runtime::Handle::current(),
        1,
        |archive_name| Ok(format!("generator-streaming/{archive_name}")),
    )?;

    let source = tempfile::tempdir()?;
    std::fs::create_dir_all(source.path().join("db"))?;
    std::fs::write(source.path().join("db/mdbx.dat"), b"generated-state")?;
    let source_path = source.path().to_owned();
    let remote_static_files = HashMap::new();
    let manifest = tokio::task::spawn_blocking(move || {
        SnapshotGenerator::generate_manifest_with_sink(
            &ManifestGenerationParams {
                source_datadir: &source_path,
                output_dir: None,
                chain_id: 8453,
                base_url: None,
                block: Some(0),
                blocks_per_file: Some(500_000),
                remote_static_files: &remote_static_files,
                previous_manifest: None,
                upload_proofs: false,
                reth_version: None,
            },
            &sink,
        )
    })
    .await??;
    assert!(manifest.components.contains_key("state"));

    let bytes = get_object_bytes(
        &harness.storage_client,
        &harness.bucket_name,
        "generator-streaming/state.tar.zst",
    )
    .await?;
    let decoder = zstd::Decoder::new(bytes.as_slice())?;
    let mut archive = tar::Archive::new(decoder);
    let mut entries = archive.entries()?;
    let mut entry = entries.next().expect("state archive should contain mdbx.dat")?;
    assert_eq!(entry.path()?.as_ref(), Path::new("db/mdbx.dat"));
    let mut contents = Vec::new();
    entry.read_to_end(&mut contents)?;
    assert_eq!(contents, b"generated-state");

    Ok(())
}

/// E2E test: creates a real datadir with mdbx + static files, skips compression
/// for a finalized chunk range, and verifies only the tip chunk is compressed.
#[tokio::test]
#[serial]
async fn selective_compression_skips_finalized_chunks() -> Result<()> {
    // Create a real datadir with mdbx + 4 header chunk ranges.
    // block=1,999,999, bpf=500k → 4 chunks; only chunk 3 remains mutable.
    let source = tempfile::tempdir()?;
    let db_dir = source.path().join("db");
    std::fs::create_dir_all(&db_dir)?;
    std::fs::write(db_dir.join("mdbx.dat"), b"test-state-data")?;

    let sf_dir = source.path().join("static_files");
    std::fs::create_dir_all(&sf_dir)?;
    for component in [
        "headers",
        "transactions",
        "transaction-senders",
        "receipts",
        "account-change-sets",
        "storage-change-sets",
    ] {
        for i in 0..4u64 {
            let start = i * 500_000;
            let end = (i + 1) * 500_000 - 1;
            std::fs::write(sf_dir.join(format!("static_file_{component}_{start}_{end}")), b"data")?;
        }
    }

    let chunk_components = [
        "headers",
        "transactions",
        "transaction_senders",
        "receipts",
        "account_changesets",
        "storage_changesets",
    ];
    let baseline = tempfile::tempdir()?;
    SnapshotGenerator::generate_manifest(&ManifestGenerationParams {
        source_datadir: source.path(),
        output_dir: Some(baseline.path()),
        chain_id: 8453,
        base_url: None,
        block: Some(1_999_999),
        blocks_per_file: Some(500_000),
        remote_static_files: &HashMap::new(),
        previous_manifest: None,
        upload_proofs: false,
        reth_version: None,
    })?;
    let previous_manifest = parse_local_manifest(baseline.path())?;

    // Simulate the first three chunks of every component existing remotely.
    let mut remote: HashMap<String, u64> = HashMap::new();
    for component in chunk_components {
        let ComponentManifest::Chunked(metadata) = &previous_manifest.components[component] else {
            unreachable!("test components are chunked")
        };
        for chunk_idx in 0..3u64 {
            let start = chunk_idx * 500_000;
            let end = start + 499_999;
            let archive = format!("{component}-{start}-{end}.tar.zst");
            remote.insert(archive, metadata.chunk_sizes[chunk_idx as usize]);
        }
    }

    let output = tempfile::tempdir()?;
    let files = SnapshotGenerator::generate_manifest(&ManifestGenerationParams {
        source_datadir: source.path(),
        output_dir: Some(output.path()),
        chain_id: 8453,
        base_url: None,
        block: Some(1_999_999),
        blocks_per_file: Some(500_000),
        remote_static_files: &remote,
        previous_manifest: Some(&previous_manifest),
        upload_proofs: false,
        reth_version: None,
    })?;

    let filenames: Vec<String> = files
        .iter()
        .filter_map(|f| f.file_name().map(|n| n.to_string_lossy().to_string()))
        .collect();

    // Every finalized range should be skipped when its complete component set exists remotely.
    for component in chunk_components {
        for chunk_idx in 0..3u64 {
            let start = chunk_idx * 500_000;
            let end = start + 499_999;
            assert!(
                !filenames.contains(&format!("{component}-{start}-{end}.tar.zst")),
                "{component} finalized range {chunk_idx} should not produce an archive"
            );
        }
    }

    // Only the final chunk should be compressed for every component.
    for component in chunk_components {
        assert!(
            filenames.contains(&format!("{component}-1500000-1999999.tar.zst")),
            "{component} latest chunk should produce an archive"
        );
    }

    // Always-upload: state + manifest.
    assert!(filenames.contains(&"state.tar.zst".to_string()), "state should always be produced");
    assert!(filenames.contains(&"manifest.json".to_string()), "manifest should always be produced");

    // Verify latest archive is a valid compressed file (not empty).
    let tip_path = output.path().join("headers-1500000-1999999.tar.zst");
    assert!(std::fs::metadata(&tip_path)?.len() > 0, "latest archive should not be empty");

    Ok(())
}

#[tokio::test]
#[serial]
async fn mock_container_manager_tracks_calls() -> Result<()> {
    let manager = MockContainerManager::new();

    assert!(!manager.was_stopped(), "should not be stopped initially");
    assert!(!manager.was_started(), "should not be started initially");

    manager.stop("test-container").await?;
    assert!(manager.was_stopped(), "should be stopped after stop()");

    manager.start("test-container").await?;
    assert!(manager.was_started(), "should be started after start()");

    Ok(())
}

#[tokio::test]
#[serial]
async fn orchestrator_always_restarts_on_failure() -> Result<()> {
    let harness = TestHarness::new().await?;
    let manager = std::sync::Arc::new(MockContainerManager::new());
    let uploader = SnapshotUploader::new(
        harness.storage_client.clone(),
        harness.bucket_name.clone(),
        "test".to_string(),
        None,
    );

    let tmp = tempfile::tempdir()?;
    let config = test_config(&harness.bucket_name, tmp.path());

    let snapshotter = Snapshotter::new(
        std::sync::Arc::clone(&manager),
        MockTipChecker::new(true),
        uploader,
        config,
    );

    let result = snapshotter.run().await;
    assert!(result.is_err(), "should fail because source_datadir doesn't exist");
    assert!(manager.was_stopped(), "container should have been stopped");
    assert!(manager.was_started(), "container should always be restarted even on failure");
    assert!(manager.stopped_container("fake-el"), "EL container should have been stopped");
    assert!(manager.stopped_container("fake-cl"), "CL container should have been stopped");
    assert!(manager.started_container("fake-el"), "EL container should have been restarted");
    assert!(manager.started_container("fake-cl"), "CL container should have been restarted");

    Ok(())
}

/// When the EL is not at tip, the run must be skipped entirely: neither container
/// is stopped or started, and `run` returns `Ok`.
#[tokio::test]
#[serial]
async fn orchestrator_skips_when_not_at_tip() -> Result<()> {
    let harness = TestHarness::new().await?;
    let manager = std::sync::Arc::new(MockContainerManager::new());
    let uploader = SnapshotUploader::new(
        harness.storage_client.clone(),
        harness.bucket_name.clone(),
        "test".to_string(),
        None,
    );

    let tmp = tempfile::tempdir()?;
    let config = test_config(&harness.bucket_name, tmp.path());

    let snapshotter = Snapshotter::new(
        std::sync::Arc::clone(&manager),
        MockTipChecker::new(false),
        uploader,
        config,
    );

    let result = snapshotter.run().await;
    assert!(result.is_ok(), "run should return Ok when skipping a not-at-tip node");
    assert!(!manager.was_stopped(), "container must not be stopped when EL is not at tip");
    assert!(!manager.was_started(), "container must not be started when EL is not at tip");

    Ok(())
}

/// When the EL is at tip, the run proceeds to stop the container (and, here,
/// fails downstream on the nonexistent datadir but still restarts).
#[tokio::test]
#[serial]
async fn orchestrator_proceeds_when_at_tip() -> Result<()> {
    let harness = TestHarness::new().await?;
    let manager = std::sync::Arc::new(MockContainerManager::new());
    let uploader = SnapshotUploader::new(
        harness.storage_client.clone(),
        harness.bucket_name.clone(),
        "test".to_string(),
        None,
    );

    let tmp = tempfile::tempdir()?;
    let config = test_config(&harness.bucket_name, tmp.path());

    let snapshotter = Snapshotter::new(
        std::sync::Arc::clone(&manager),
        MockTipChecker::new(true),
        uploader,
        config,
    );

    let result = snapshotter.run().await;
    assert!(result.is_err(), "should fail downstream because source_datadir doesn't exist");
    assert!(manager.was_stopped(), "container should have been stopped when EL is at tip");
    assert!(manager.was_started(), "container should always be restarted");
    assert!(manager.stopped_container("fake-el"), "EL container should have been stopped");
    assert!(manager.stopped_container("fake-cl"), "CL container should have been stopped");
    assert!(manager.started_container("fake-el"), "EL container should have been restarted");
    assert!(manager.started_container("fake-cl"), "CL container should have been restarted");

    Ok(())
}

/// When no CL container is configured, only the EL is stopped and restarted.
#[tokio::test]
#[serial]
async fn orchestrator_skips_cl_when_consensus_container_name_is_none() -> Result<()> {
    let harness = TestHarness::new().await?;
    let manager = std::sync::Arc::new(MockContainerManager::new());
    let uploader = SnapshotUploader::new(
        harness.storage_client.clone(),
        harness.bucket_name.clone(),
        "test".to_string(),
        None,
    );

    let tmp = tempfile::tempdir()?;
    let mut config = test_config(&harness.bucket_name, tmp.path());
    config.consensus_container_name = None;

    let snapshotter = Snapshotter::new(
        std::sync::Arc::clone(&manager),
        MockTipChecker::new(true),
        uploader,
        config,
    );

    let result = snapshotter.run().await;
    assert!(result.is_err(), "should fail because source_datadir doesn't exist");
    assert_eq!(
        manager.stopped_container_names(),
        ["fake-el"],
        "unified snapshot should stop only the EL container"
    );
    assert_eq!(
        manager.started_container_names(),
        ["fake-el"],
        "unified snapshot should start only the EL container"
    );

    Ok(())
}

/// E2E test: spins up a real Docker container and runs the snapshotter against it with the
/// Docker container manager. The run stops the container, streams the snapshot to `MinIO`,
/// and restarts the container, which must be running again with a new start time.
#[tokio::test]
#[serial]
async fn e2e_stop_upload_restart_real_container() -> Result<()> {
    let harness = TestHarness::new().await?;

    // The test client and the snapshotter's container manager must share one daemon. Resolve the
    // socket like bollard's default: a `unix://` `DOCKER_HOST` when set, else the platform socket.
    let socket = std::env::var("DOCKER_HOST")
        .ok()
        .and_then(|host| host.strip_prefix("unix://").map(str::to_owned))
        .unwrap_or_else(|| "/var/run/docker.sock".to_string());
    let docker = Docker::connect_with_socket(&socket, 120, bollard::API_DEFAULT_VERSION)
        .expect("failed to connect to Docker — is Docker running?");

    let pull_opts = CreateImageOptionsBuilder::new().from_image("alpine").tag("latest").build();
    docker.create_image(Some(pull_opts), None, None).collect::<Vec<_>>().await;

    let container_name = format!("snapshotter-e2e-{}", std::process::id());
    let body = ContainerCreateBody {
        image: Some("alpine:latest".to_string()),
        cmd: Some(vec!["sleep".to_string(), "3600".to_string()]),
        ..Default::default()
    };

    let create_opts = CreateContainerOptionsBuilder::new().name(&container_name).build();
    docker.create_container(Some(create_opts), body).await?;

    docker.start_container(&container_name, None::<StartContainerOptions>).await?;

    let container_manager = DockerContainerManager::new(&socket)?;
    assert!(
        container_manager.is_running(&container_name).await?,
        "container should be running before snapshotter"
    );
    let first_started_at = docker
        .inspect_container(&container_name, None::<InspectContainerOptions>)
        .await?
        .state
        .and_then(|state| state.started_at);

    let source = tempfile::tempdir()?;
    create_datadir(source.path(), 1)?;
    let (uploader, mut config) = snapshot_parts(&harness, "e2e-test", None, source.path(), 100);
    config.container_name = container_name.clone();
    config.consensus_container_name = None;
    let result =
        Snapshotter::new(container_manager, MockTipChecker::new(true), uploader.clone(), config)
            .run()
            .await;

    let state_after = docker
        .inspect_container(&container_name, None::<InspectContainerOptions>)
        .await
        .map(|info| info.state.unwrap_or_default());
    docker.stop_container(&container_name, Some(StopBuilder::new().t(5).build())).await.ok();
    docker.remove_container(&container_name, None::<RemoveContainerOptions>).await.ok();

    result?;
    let state_after = state_after?;
    assert_eq!(state_after.running, Some(true), "container should be running after restart");
    assert_ne!(
        state_after.started_at, first_started_at,
        "snapshot run should have restarted the container"
    );

    let timestamp = latest_run_timestamp(&uploader).await?;
    let manifest_body = get_object_bytes(
        &harness.storage_client,
        &harness.bucket_name,
        &format!("e2e-test/{timestamp}/manifest.json"),
    )
    .await?;
    let manifest: serde_json::Value = serde_json::from_slice(&manifest_body)?;
    assert_eq!(manifest["block"], 100, "uploaded manifest should have correct block");

    Ok(())
}

async fn get_object_bytes(client: &aws_sdk_s3::Client, bucket: &str, key: &str) -> Result<Vec<u8>> {
    let resp = client.get_object().bucket(bucket).key(key).send().await?;
    let bytes = resp.body.collect().await?.into_bytes();
    Ok(bytes.to_vec())
}
