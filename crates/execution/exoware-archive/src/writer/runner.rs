//! Standalone [`ArchiveWriter`] sidecar runner and [`ArchiveWriterArgs`] CLI configuration.
//!
//! [`ArchiveWriter`] verifies chain-identity quorum across upstream full nodes before opening or
//! provisioning the `0x00` config row, updates [`ArchiveMetrics::exporter_running`], and delegates
//! idempotent publishing and retention pruning to [`ExowareExporter`] (T7/T10 in
//! `EXOWARE_ARCHIVE_THREAT_MODEL.md`).

use std::{fs, future::Future, path::PathBuf, sync::Arc, time::Duration};

use alloy_primitives::B256;
use base_archive::{ArchiveError, ArchiveMetrics, BlockSource, BlockVerifier, HistoryExporter};
use base_execution_chainspec::BaseChainSpec;
use clap::Parser;
use reqwest::Url;
use tokio::sync::watch;
use tracing::{info, warn};

use super::{
    DEFAULT_EXPORT_CONNECTIONS_PER_NODE, DEFAULT_WRITER_SEGMENT_BLOCKS,
    DEFAULT_WRITER_STORE_CONNECTIONS, ExportHttpClient, MAX_EXPORT_CONNECTIONS_PER_NODE,
    RemoteBlockSource, RemoteBlockSourceOptions,
};
use crate::{
    ArchiveConfig, BearerToken, DEFAULT_EXPORT_BATCH_BLOCKS, DEFAULT_MAX_EXPORT_BLOCKS_PER_REQUEST,
    DEFAULT_MAX_RESPONSE_BYTES, DEFAULT_NAMESPACE, DEFAULT_PRUNE_GRACE_SEGMENTS, EXPORT_TOKEN_ENV,
    ExowareExporter, ExowareStore, MAX_BLOCKS_PER_SEGMENT, MAX_EXPORT_BLOCKS_PER_REQUEST,
    PublisherOptions,
};

/// Standalone single-writer runner publishing finalized segments from a pool of upstream full
/// nodes into an Exoware store via [`ExowareExporter`].
#[derive(Debug)]
pub struct ArchiveWriter {
    /// Connected Exoware store namespace.
    pub store: Arc<ExowareStore>,
    /// Pooled upstream full-node block source.
    pub source: Arc<RemoteBlockSource>,
    /// Canonical block verifier.
    pub verifier: BlockVerifier,
    /// Expected archive configuration.
    pub config: ArchiveConfig,
    /// Publisher batching, retry, and retention options.
    pub options: PublisherOptions,
    /// Whether to provision the config row on startup if absent.
    pub provision: bool,
}

impl ArchiveWriter {
    /// Runs the standalone writer until `shutdown` resolves or a terminal error occurs, first
    /// confirming that at least `quorum` upstreams match `(chain_id, genesis_hash)` before
    /// delegating config provisioning, idempotent marker checks, publishing, and retention
    /// pruning to [`ExowareExporter`].
    pub async fn run_until(
        self,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), ArchiveError> {
        let mut shutdown = Box::pin(shutdown);
        let mut failures = 0usize;
        loop {
            let verified = tokio::select! {
                biased;
                () = &mut shutdown => return Ok(()),
                res = self.source.verify_startup_identity() => res,
            };
            match verified {
                Ok(()) => break,
                Err(err @ ArchiveError::LinkDisabled { .. }) => return Err(err),
                Err(err) => {
                    failures += 1;
                    warn!(
                        error = %err,
                        failures,
                        "upstream chain identity check not ready; writer retrying before opening archive"
                    );
                    tokio::select! {
                        biased;
                        () = &mut shutdown => return Ok(()),
                        () = tokio::time::sleep(self.options.backoff(failures)) => {}
                    }
                }
            }
        }
        let (archived_tx, _archived_rx) = watch::channel(None);
        let exporter: Box<dyn HistoryExporter> = Box::new(ExowareExporter {
            store: self.store,
            verifier: self.verifier,
            config: self.config,
            options: self.options,
            provision: self.provision,
        });
        let source: Arc<dyn BlockSource> = self.source;
        ArchiveMetrics::exporter_running().set(1.0);
        let result = exporter.run(source, Box::new(|_| Ok(())), archived_tx, shutdown).await;
        ArchiveMetrics::exporter_running().set(0.0);
        result
    }
}

/// CLI arguments for the standalone Exoware archive writer sidecar (`base-exoware-archive-writer`).
///
/// Secrets are read exclusively from environment variables (`EXOWARE_API_KEY` for Exoware writes
/// and optional `BASE_ARCHIVE_EXPORT_TOKEN` for upstream full-node export server Bearer auth).
#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(next_help_heading = "Standalone archive writer")]
pub struct ArchiveWriterArgs {
    /// Exoware store URL to write archived segments into.
    #[arg(long = "store-url", value_name = "URL")]
    pub store_url: String,

    /// Key namespace inside Exoware (lowercase letters, digits, and `-`, ending in `/`).
    #[arg(
        long = "namespace",
        default_value = DEFAULT_NAMESPACE,
        value_parser = Self::parse_namespace,
        value_name = "NAMESPACE"
    )]
    pub namespace: String,

    /// Upstream full-node export server URL(s) (`https://...` or loopback `http://...`). Pass
    /// multiple times or comma-separated for automatic failover and rotation.
    #[arg(
        long = "source-url",
        required = true,
        num_args = 1..,
        value_delimiter = ',',
        value_name = "URL"
    )]
    pub source_urls: Vec<String>,

    /// Chain identity (`base` / `mainnet`, `base-sepolia` / `sepolia`, `base-zeronet` / `zeronet`, `dev`).
    #[arg(long = "chain", default_value = "base", value_name = "CHAIN")]
    pub chain: String,

    /// Optional PEM root CA certificate file for verifying private TLS upstream full nodes.
    #[arg(long = "ca-cert", value_name = "PATH")]
    pub ca_cert: Option<PathBuf>,

    /// Allow plaintext `http://` to non-loopback upstream full nodes (only safe over an encrypted
    /// private tunnel). Loopback `http://127.0.0.1` / `http://localhost` is always allowed.
    #[arg(long = "allow-insecure-http", default_value_t = false)]
    pub allow_insecure_http: bool,

    /// Minimum distinct upstream full nodes that must agree on each batch's terminal canonical
    /// block hash before publishing (`1..=source_urls.len()`).
    #[arg(
        long = "quorum",
        default_value_t = 1,
        value_parser = ArchiveConfig::parse_nonzero_usize,
        value_name = "N"
    )]
    pub quorum: usize,

    /// Write the archive config row (`0x00`) at startup if absent. An existing row must match.
    #[arg(long = "provision", default_value_t = false)]
    pub provision: bool,

    /// Blocks per segment (`1..=65536`; default `8192` matches live `base-archive/`).
    #[arg(
        long = "segment-blocks",
        default_value_t = DEFAULT_WRITER_SEGMENT_BLOCKS,
        value_parser = clap::value_parser!(u64).range(1..=MAX_BLOCKS_PER_SEGMENT),
        value_name = "BLOCKS"
    )]
    pub segment_blocks: u64,

    /// First archived block; must be a multiple of `--segment-blocks`.
    #[arg(long = "start-block", default_value_t = 0, value_name = "BLOCK")]
    pub start_block: u64,

    /// Most recent segments to retain in Exoware; older segments are pruned. Unset keeps all.
    #[arg(
        long = "retain-segments",
        value_parser = clap::value_parser!(u64).range(1..),
        value_name = "N"
    )]
    pub retain_segments: Option<u64>,

    /// Grace segments kept below the earliest served segment before physical deletion.
    #[arg(
        long = "prune-grace-segments",
        default_value_t = DEFAULT_PRUNE_GRACE_SEGMENTS,
        value_parser = clap::value_parser!(u64).range(1..),
        value_name = "N"
    )]
    pub prune_grace_segments: u64,

    /// Blocks loaded, verified, encoded, and written per streaming batch.
    #[arg(
        long = "export-batch-blocks",
        default_value_t = DEFAULT_EXPORT_BATCH_BLOCKS,
        value_parser = clap::value_parser!(u64).range(1..=MAX_BLOCKS_PER_SEGMENT),
        value_name = "BLOCKS"
    )]
    pub export_batch_blocks: u64,

    /// Per-call timeout to the Exoware store.
    #[arg(
        long = "store-timeout",
        default_value = "5s",
        value_parser = humantime::parse_duration,
        value_name = "DURATION"
    )]
    pub store_timeout: Duration,

    /// Balanced HTTP/2 connections to the Exoware store; `0` uses the SDK default.
    #[arg(
        long = "store-connections",
        default_value_t = DEFAULT_WRITER_STORE_CONNECTIONS,
        value_name = "N"
    )]
    pub store_connections: usize,

    /// Per-request timeout when querying upstream full-node export servers.
    #[arg(
        long = "source-timeout",
        default_value = "15s",
        value_parser = humantime::parse_duration,
        value_name = "DURATION"
    )]
    pub source_timeout: Duration,

    /// Independent HTTP/2 connections maintained per upstream full node (`1..=16`).
    #[arg(
        long = "source-connections",
        default_value_t = DEFAULT_EXPORT_CONNECTIONS_PER_NODE,
        value_parser = Self::parse_source_connections,
        value_name = "N"
    )]
    pub source_connections: usize,

    /// Hard client-side cap on any single upstream full-node HTTP response body in bytes.
    #[arg(
        long = "max-source-response-bytes",
        default_value_t = DEFAULT_MAX_RESPONSE_BYTES,
        value_parser = ArchiveConfig::parse_nonzero_usize,
        value_name = "BYTES"
    )]
    pub max_source_response_bytes: usize,

    /// Maximum consecutive blocks requested per upstream `/v1/export/blocks` call (`1..=1024`).
    #[arg(
        long = "max-blocks-per-request",
        default_value_t = DEFAULT_MAX_EXPORT_BLOCKS_PER_REQUEST,
        value_parser = clap::value_parser!(u64).range(1..=MAX_EXPORT_BLOCKS_PER_REQUEST),
        value_name = "BLOCKS"
    )]
    pub max_blocks_per_request: u64,

    /// Idle poll interval while waiting for the next segment to finalize.
    #[arg(
        long = "poll-interval",
        default_value = "2s",
        value_parser = humantime::parse_duration,
        value_name = "DURATION"
    )]
    pub poll_interval: Duration,

    /// Cooldown duration applied to an upstream full node after an error or verification failure.
    #[arg(
        long = "upstream-cooldown",
        default_value = "10s",
        value_parser = humantime::parse_duration,
        value_name = "DURATION"
    )]
    pub upstream_cooldown: Duration,
}

impl ArchiveWriterArgs {
    /// Parses `--source-connections` in `1..=MAX_EXPORT_CONNECTIONS_PER_NODE`.
    pub fn parse_source_connections(raw: &str) -> Result<usize, String> {
        let value: usize = raw.parse().map_err(|err| format!("invalid integer {raw:?}: {err}"))?;
        if value == 0 || value > MAX_EXPORT_CONNECTIONS_PER_NODE {
            return Err(format!(
                "source connections must be between 1 and {MAX_EXPORT_CONNECTIONS_PER_NODE}, got {value}"
            ));
        }
        Ok(value)
    }

    /// Parses and validates `--namespace`.
    pub fn parse_namespace(namespace: &str) -> Result<String, ArchiveError> {
        ExowareStore::validate_namespace(namespace)?;
        Ok(namespace.to_string())
    }

    /// Resolves `--chain` into a [`BaseChainSpec`] via [`BaseChainSpec::parse_chain`].
    pub fn chain_spec(&self) -> Result<Arc<BaseChainSpec>, ArchiveError> {
        BaseChainSpec::parse_chain(&self.chain).ok_or_else(|| ArchiveError::InvalidConfig {
            reason: format!(
                "unsupported --chain {:?}; expected base, mainnet, base-sepolia, sepolia, base-zeronet, zeronet, or dev",
                self.chain
            ),
        })
    }

    /// Builds the expected [`ArchiveConfig`] for `chain_id` and `genesis_hash`.
    pub fn archive_config(
        &self,
        chain_id: u64,
        genesis_hash: B256,
    ) -> Result<ArchiveConfig, ArchiveError> {
        if self.segment_blocks == 0 || !self.start_block.is_multiple_of(self.segment_blocks) {
            return Err(ArchiveError::InvalidConfig {
                reason: format!(
                    "--start-block {} is not a multiple of --segment-blocks {}",
                    self.start_block, self.segment_blocks
                ),
            });
        }
        ArchiveConfig::new(
            chain_id,
            genesis_hash,
            self.segment_blocks,
            self.start_block / self.segment_blocks,
            self.retain_segments,
        )
    }

    /// Builds [`PublisherOptions`] from these CLI arguments.
    pub fn publisher_options(&self) -> PublisherOptions {
        PublisherOptions {
            idle_interval: self.poll_interval,
            prune_grace_segments: self.prune_grace_segments,
            export_batch_blocks: self.export_batch_blocks,
            ..PublisherOptions::default()
        }
    }

    /// Builds [`RemoteBlockSourceOptions`] from these CLI arguments and loaded secrets/certs.
    pub const fn source_options(
        &self,
        auth_token: Option<BearerToken>,
        ca_cert_pem: Option<Vec<u8>>,
    ) -> RemoteBlockSourceOptions {
        RemoteBlockSourceOptions {
            timeout: self.source_timeout,
            max_response_bytes: self.max_source_response_bytes,
            max_blocks_per_request: self.max_blocks_per_request,
            connections_per_node: self.source_connections,
            quorum: self.quorum,
            cooldown: self.upstream_cooldown,
            allow_insecure_http: self.allow_insecure_http,
            auth_token,
            ca_cert_pem,
        }
    }

    /// Validates `--store-url` scheme and credentials so `EXOWARE_API_KEY` is never sent in
    /// cleartext to a non-loopback host without `--allow-insecure-http` (T7).
    pub fn validate_store_url(&self) -> Result<(), ArchiveError> {
        let parsed = Url::parse(&self.store_url).map_err(|err| ArchiveError::InvalidConfig {
            reason: format!(
                "invalid --store-url: {}",
                ExowareStore::redact_userinfo(&err.to_string())
            ),
        })?;
        let scheme = parsed.scheme();
        if scheme != "http" && scheme != "https" {
            return Err(ArchiveError::InvalidConfig {
                reason: format!(
                    "unsupported --store-url scheme {scheme:?}; expected http or https"
                ),
            });
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(ArchiveError::InvalidConfig {
                reason: "--store-url must not embed credentials; set EXOWARE_API_KEY instead"
                    .to_string(),
            });
        }
        if scheme == "http" && !ExportHttpClient::is_loopback_host(parsed.host_str()) {
            if !self.allow_insecure_http {
                return Err(ArchiveError::InvalidConfig {
                    reason: "plaintext http:// --store-url is only allowed for loopback hosts; \
                             use https:// or pass --allow-insecure-http for an encrypted private tunnel"
                        .to_string(),
                });
            }
            warn!(
                "connecting over plaintext http:// to a non-loopback Exoware store host; ensure \
                 transport is protected by an encrypted tunnel"
            );
        }
        Ok(())
    }

    /// Connects to Exoware and the upstream full-node pool, running the standalone writer until
    /// `shutdown` resolves.
    ///
    /// Callers (such as `bin/exoware-archive-writer`) own tracing subscriber initialization and OS
    /// signal wiring (`SIGINT` and `SIGTERM`).
    pub async fn run(
        self,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), ArchiveError> {
        self.validate_store_url()?;
        let chain_spec = self.chain_spec()?;
        let chain_id = chain_spec.inner.chain.id();
        let genesis_hash = chain_spec.inner.genesis_hash();
        let config = self.archive_config(chain_id, genesis_hash)?;
        let options = self.publisher_options();
        options.validate()?;
        let auth_token = BearerToken::read_env(EXPORT_TOKEN_ENV)?;
        let auth_enabled = auth_token.is_some();
        let ca_cert_pem = self
            .ca_cert
            .as_ref()
            .map(|path| {
                fs::read(path).map_err(|err| ArchiveError::InvalidConfig {
                    reason: format!("failed to read --ca-cert {}: {err}", path.display()),
                })
            })
            .transpose()?;
        let verifier = BlockVerifier::new(chain_spec);
        let source = Arc::new(RemoteBlockSource::connect(
            &self.source_urls,
            verifier.clone(),
            chain_id,
            genesis_hash,
            self.source_options(auth_token, ca_cert_pem),
        )?);
        let store = Arc::new(ExowareStore::connect_with(
            &self.store_url,
            &self.namespace,
            self.store_timeout,
            self.store_connections,
        )?);
        info!(
            namespace = %self.namespace,
            chain_id,
            upstreams = source.upstreams.len(),
            quorum = self.quorum,
            auth_enabled,
            provision = self.provision,
            "starting standalone Exoware archive writer"
        );
        let writer =
            ArchiveWriter { store, source, verifier, config, options, provision: self.provision };
        writer.run_until(shutdown).await
    }
}

#[cfg(test)]
mod tests {
    use clap::error::ErrorKind::{UnknownArgument, ValueValidation};

    use super::*;
    use crate::test_utils::ChainFixture;

    #[test]
    fn writer_cli_args_enforce_https_quorum_dedup_and_reject_secret_flags() {
        let single = ArchiveWriterArgs::try_parse_from([
            "base-exoware-archive-writer",
            "--store-url",
            "http://127.0.0.1:8080",
            "--source-url",
            "http://127.0.0.1:8561",
            "--chain",
            "base-sepolia",
            "--provision",
        ])
        .expect("single loopback source parses");
        assert_eq!(single.source_urls, vec!["http://127.0.0.1:8561"]);
        assert_eq!(single.chain_spec().unwrap().inner.chain.id(), 84532);
        assert!(single.provision);

        let multi = ArchiveWriterArgs::try_parse_from([
            "base-exoware-archive-writer",
            "--store-url",
            "http://127.0.0.1:8080",
            "--source-url",
            "https://node-a.internal:8561,https://node-b.internal:8561",
            "--source-url",
            "https://node-c.internal:8561",
            "--quorum",
            "2",
            "--segment-blocks",
            "64",
            "--start-block",
            "128",
        ])
        .expect("multi-node comma + repeated source URLs parse");
        assert_eq!(multi.source_urls.len(), 3);
        assert_eq!(multi.quorum, 2);
        assert_eq!(multi.archive_config(8453, B256::ZERO).unwrap().start_segment, 2);

        let base_flags =
            ["--store-url", "http://127.0.0.1:8080", "--source-url", "http://127.0.0.1:8561"];
        for (extra, kind) in [
            (vec!["--token", "secret"], UnknownArgument),
            (vec!["--api-key", "secret"], UnknownArgument),
            (vec!["--export-token", "secret"], UnknownArgument),
            (vec!["--namespace", "bad-ns"], ValueValidation),
            (vec!["--quorum", "0"], ValueValidation),
            (vec!["--source-connections", "0"], ValueValidation),
            (vec!["--source-connections", "17"], ValueValidation),
            (vec!["--max-blocks-per-request", "0"], ValueValidation),
            (vec!["--max-blocks-per-request", "1025"], ValueValidation),
            (vec!["--max-source-response-bytes", "0"], ValueValidation),
        ] {
            let err = ArchiveWriterArgs::try_parse_from(
                ["base-exoware-archive-writer"].into_iter().chain(base_flags).chain(extra),
            )
            .unwrap_err();
            assert_eq!(err.kind(), kind);
        }

        // Unaligned start-block rejected.
        let unaligned = ArchiveWriterArgs::try_parse_from([
            "base-exoware-archive-writer",
            "--store-url",
            "http://127.0.0.1:8080",
            "--source-url",
            "http://127.0.0.1:8561",
            "--segment-blocks",
            "64",
            "--start-block",
            "100",
        ])
        .expect("parses args with unaligned start block");
        assert!(matches!(
            unaligned.archive_config(8453, B256::ZERO),
            Err(ArchiveError::InvalidConfig { .. })
        ));
        assert!(BearerToken::parse_env(EXPORT_TOKEN_ENV, Some(String::new())).is_err());

        // --store-url enforces HTTPS on non-loopback hosts and rejects embedded credentials (T7).
        assert!(unaligned.validate_store_url().is_ok(), "loopback http --store-url allowed");
        let plaintext_store = ArchiveWriterArgs::try_parse_from([
            "base-exoware-archive-writer",
            "--store-url",
            "http://store.internal:8080",
            "--source-url",
            "https://node.internal:8561",
        ])
        .unwrap();
        assert!(matches!(
            plaintext_store.validate_store_url(),
            Err(ArchiveError::InvalidConfig { .. })
        ));
        let plaintext_opt_in = ArchiveWriterArgs::try_parse_from([
            "base-exoware-archive-writer",
            "--store-url",
            "http://store.internal:8080",
            "--source-url",
            "http://node.internal:8561",
            "--allow-insecure-http",
        ])
        .unwrap();
        assert!(plaintext_opt_in.validate_store_url().is_ok());
        let userinfo_store = ArchiveWriterArgs::try_parse_from([
            "base-exoware-archive-writer",
            "--store-url",
            "https://user:secret@store.internal:8080",
            "--source-url",
            "https://node.internal:8561",
        ])
        .unwrap();
        assert!(matches!(
            userinfo_store.validate_store_url(),
            Err(ArchiveError::InvalidConfig { .. })
        ));

        // RemoteBlockSource enforces HTTPS on non-loopback, rejects duplicates & invalid quorum,
        // and redacts auth_token in Debug.
        let verifier = BlockVerifier::new(Arc::new(BaseChainSpec::devnet()));
        assert!(matches!(
            RemoteBlockSource::connect(
                &["http://10.0.0.5:8561".to_string()],
                verifier.clone(),
                1,
                B256::ZERO,
                RemoteBlockSourceOptions::default(),
            ),
            Err(ArchiveError::InvalidConfig { .. })
        ));
        assert!(
            RemoteBlockSource::connect(
                &["http://10.0.0.5:8561".to_string()],
                verifier.clone(),
                1,
                B256::ZERO,
                RemoteBlockSourceOptions {
                    allow_insecure_http: true,
                    ..RemoteBlockSourceOptions::default()
                },
            )
            .is_ok()
        );
        assert!(matches!(
            RemoteBlockSource::connect(
                &[
                    "https://node-a.internal:8561".to_string(),
                    "https://NODE-A.INTERNAL:8561/".to_string(),
                ],
                verifier.clone(),
                1,
                B256::ZERO,
                RemoteBlockSourceOptions { quorum: 2, ..RemoteBlockSourceOptions::default() },
            ),
            Err(ArchiveError::InvalidConfig { .. })
        ));
        assert!(matches!(
            RemoteBlockSource::connect(
                &["https://user:secret@node-a.internal:8561".to_string()],
                verifier.clone(),
                1,
                B256::ZERO,
                RemoteBlockSourceOptions::default(),
            ),
            Err(ArchiveError::InvalidConfig { .. })
        ));
        assert!(matches!(
            RemoteBlockSource::connect(
                &["http://127.0.0.1:8561".to_string()],
                verifier,
                1,
                B256::ZERO,
                RemoteBlockSourceOptions { quorum: 2, ..RemoteBlockSourceOptions::default() },
            ),
            Err(ArchiveError::InvalidConfig { .. })
        ));
        let opts = RemoteBlockSourceOptions {
            auth_token: Some(BearerToken::new("writer-top-secret").unwrap()),
            ..RemoteBlockSourceOptions::default()
        };
        let debug = format!("{opts:?}");
        assert!(!debug.contains("writer-top-secret"), "auth_token must be redacted in Debug");
        assert!(debug.contains("<redacted>"));
    }

    #[cfg(feature = "export-server")]
    mod integration {
        use std::sync::atomic::Ordering;

        use tokio::sync::oneshot;

        use super::*;
        use crate::{
            ArchiveStore, ExowareArchive, ExportServerConfig, SegmentAuditor, StepOutcome,
            test_utils::{
                FaultKind, FaultyStore, FixtureNode, PutFault, PutMatch, TEST_N, TEST_TIMEOUT,
                TestSimulator, dump, fast_options, fixture_config, publisher, spawn_export_server,
            },
        };

        #[tokio::test(flavor = "multi_thread")]
        async fn standalone_writer_matches_in_process_byte_for_byte_and_is_idempotent() {
            tokio::time::timeout(TEST_TIMEOUT, async {
                let sim = TestSimulator::start().await;
                let fixture = Arc::new(ChainFixture::standard());
                let config = fixture_config(&fixture, TEST_N, 0, None);
                let chain_id = fixture.chain_spec.chain.id();
                let genesis_hash = fixture.blocks[0].hash();

                // Baseline: in-process SegmentPublisher over FixtureNode for segments 0..5.
                let baseline = sim.archive("inproc/", &config).await;
                let base_pub = publisher(
                    baseline.clone(),
                    Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                    fixture.verifier(),
                    config,
                    fast_options(),
                )
                .await;
                for seg in 0..5 {
                    base_pub.publish_segment(seg).await.unwrap();
                }

                // Standalone writer against two authenticated ExportServer upstreams with
                // export_batch_blocks = 3 so rotation spans both nodes mid-segment.
                let token = BearerToken::new("writer-e2e-bearer-token").unwrap();
                let srv_cfg = ExportServerConfig {
                    auth_token: Some(token.clone()),
                    ..ExportServerConfig::default()
                };
                let (url_a, hits_a, stop_a, _task_a) = spawn_export_server(
                    Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                    chain_id,
                    genesis_hash,
                    srv_cfg.clone(),
                )
                .await;
                let (url_b, hits_b, stop_b, _task_b) = spawn_export_server(
                    Arc::new(FixtureNode::new(Arc::clone(&fixture))),
                    chain_id,
                    genesis_hash,
                    srv_cfg,
                )
                .await;

                // Wrong Bearer token fails before writing a single row.
                let unauth_archive = sim.archive("unauth/", &config).await;
                let unauth_src = Arc::new(
                    RemoteBlockSource::connect(
                        std::slice::from_ref(&url_a),
                        fixture.verifier(),
                        chain_id,
                        genesis_hash,
                        RemoteBlockSourceOptions {
                            auth_token: Some(BearerToken::new("wrong-token").unwrap()),
                            cooldown: Duration::from_millis(50),
                            ..RemoteBlockSourceOptions::default()
                        },
                    )
                    .unwrap(),
                );
                let unauth_pub = publisher(
                    unauth_archive.clone(),
                    unauth_src,
                    fixture.verifier(),
                    config,
                    fast_options(),
                )
                .await;
                assert!(unauth_pub.step().await.is_err());
                assert_eq!(
                    ExowareArchive::<ExowareStore>::highest_marker(&unauth_archive.store.session())
                        .await
                        .unwrap(),
                    None
                );

                // Authorized writer publishes all 5 segments across both nodes.
                let standalone_archive = sim.archive("standalone/", &config).await;
                let source = Arc::new(
                    RemoteBlockSource::connect(
                        &[url_a.clone(), url_b.clone()],
                        fixture.verifier(),
                        chain_id,
                        genesis_hash,
                        RemoteBlockSourceOptions {
                            auth_token: Some(token.clone()),
                            ..RemoteBlockSourceOptions::default()
                        },
                    )
                    .unwrap(),
                );
                let mut opts = fast_options();
                opts.export_batch_blocks = 3;
                let pub_standalone = publisher(
                    standalone_archive.clone(),
                    source,
                    fixture.verifier(),
                    config,
                    opts,
                )
                .await;
                for _ in 0..5 {
                    assert!(matches!(
                        pub_standalone.step().await.unwrap(),
                        StepOutcome::Advanced { .. }
                    ));
                }
                assert!(hits_a.load(Ordering::Relaxed) > 0, "upstream A served batches");
                assert!(hits_b.load(Ordering::Relaxed) > 0, "upstream B served batches");
                assert_eq!(
                    dump(standalone_archive.store.as_ref()).await,
                    dump(baseline.store.as_ref()).await,
                    "standalone writer store must be byte-identical to in-process exporter"
                );
                let auditor =
                    SegmentAuditor::new(standalone_archive.clone(), config, fixture.verifier());
                for seg in 0..5 {
                    assert!(auditor.audit_segment(seg).await.unwrap().is_clean());
                }

                // Idempotent restart on a switched upstream (Node B only): zero puts, zero fetches!
                let hits_b_before = hits_b.load(Ordering::Relaxed);
                let counting_store =
                    Arc::new(FaultyStore::new(Arc::clone(&standalone_archive.store), vec![]));
                let restart_src = Arc::new(
                    RemoteBlockSource::connect(
                        std::slice::from_ref(&url_b),
                        fixture.verifier(),
                        chain_id,
                        genesis_hash,
                        RemoteBlockSourceOptions {
                            auth_token: Some(token.clone()),
                            ..RemoteBlockSourceOptions::default()
                        },
                    )
                    .unwrap(),
                );
                let restarted = publisher(
                    ExowareArchive::new(Arc::clone(&counting_store)),
                    restart_src,
                    fixture.verifier(),
                    config,
                    opts,
                )
                .await;
            let expected_finalized = Some(fixture.blocks.last().unwrap().number());
                assert!(matches!(
                    restarted.step().await.unwrap(),
                    StepOutcome::Waiting { segment: 5, finalized } if finalized == expected_finalized
                ));
                assert_eq!(counting_store.put_count(), 0, "idempotent restart writes zero rows");
                assert_eq!(
                    hits_b.load(Ordering::Relaxed),
                    hits_b_before,
                    "idempotent restart fetches zero already-published blocks"
                );

                // Mid-segment crash recovery while switching from Node A (then killed) to Node B.
                let crash_archive = sim.archive("crash-recover/", &config).await;
                let faulty = Arc::new(FaultyStore::new(
                    Arc::clone(&crash_archive.store),
                    vec![
                        PutFault { when: PutMatch::Index(2), kind: FaultKind::BeforeWrite },
                        PutFault { when: PutMatch::Index(3), kind: FaultKind::BeforeWrite },
                    ],
                ));
                let mut crash_opts = fast_options();
                crash_opts.max_batch_rows = 4;
                crash_opts.max_put_attempts = 2;
                let src_a = Arc::new(
                    RemoteBlockSource::connect(
                        std::slice::from_ref(&url_a),
                        fixture.verifier(),
                        chain_id,
                        genesis_hash,
                        RemoteBlockSourceOptions {
                            auth_token: Some(token.clone()),
                            ..RemoteBlockSourceOptions::default()
                        },
                    )
                    .unwrap(),
                );
                let pub_crash = publisher(
                    ExowareArchive::new(faulty),
                    src_a,
                    fixture.verifier(),
                    config,
                    crash_opts,
                )
                .await;
                assert!(pub_crash.step().await.is_err(), "mid-segment crash fails step");
                assert_eq!(
                    ExowareArchive::<ExowareStore>::highest_marker(&crash_archive.store.session())
                        .await
                        .unwrap(),
                    None,
                    "no marker committed after partial write"
                );
                // Shut down Node A completely and recover using [Node A (dead), Node B (live)].
                let _ = stop_a.send(());
                let (recover_stop_tx, recover_stop_rx) = oneshot::channel::<()>();
                let recover_src = Arc::new(
                    RemoteBlockSource::connect(
                        &[url_a, url_b],
                        fixture.verifier(),
                        chain_id,
                        genesis_hash,
                        RemoteBlockSourceOptions {
                            auth_token: Some(token),
                            cooldown: Duration::from_secs(5),
                            ..RemoteBlockSourceOptions::default()
                        },
                    )
                    .unwrap(),
                );
                let writer = ArchiveWriter {
                    store: Arc::clone(&crash_archive.store),
                    source: recover_src,
                    verifier: fixture.verifier(),
                    config,
                    options: fast_options(),
                    provision: false,
                };
                let writer_task = tokio::spawn(writer.run_until(async move {
                    let _ = recover_stop_rx.await;
                }));
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        if ExowareArchive::<ExowareStore>::highest_marker(
                            &crash_archive.store.session(),
                        )
                        .await
                        .unwrap()
                        .is_some_and(|h| h.segment >= 4)
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                })
                .await
                .expect("ArchiveWriter recovers cleanly on Node B");
                let _ = recover_stop_tx.send(());
                writer_task.await.unwrap().unwrap();
                assert_eq!(
                    dump(crash_archive.store.as_ref()).await,
                    dump(baseline.store.as_ref()).await,
                    "crash recovery across switched upstream is byte-identical"
                );
                let _ = stop_b.send(());
            })
            .await
            .expect("test timed out");
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn startup_identity_mismatch_halts_before_provisioning_config() {
            tokio::time::timeout(TEST_TIMEOUT, async {
                let sim = TestSimulator::start().await;
                let fixture = Arc::new(ChainFixture::standard());
                let chain_id = fixture.chain_spec.chain.id();
                let genesis_hash = fixture.blocks[0].hash();
                let wrong_chain_id = chain_id + 1;

                let wrong_node1 = Arc::new(FixtureNode::new(Arc::clone(&fixture)));
                let wrong_node2 = Arc::new(FixtureNode::new(Arc::clone(&fixture)));
                let right_node = Arc::new(FixtureNode::new(Arc::clone(&fixture)));

                let (wrong_url1, _hits1, stop_w1, _t1) = spawn_export_server(
                    wrong_node1,
                    wrong_chain_id,
                    genesis_hash,
                    ExportServerConfig::default(),
                )
                .await;
                let (wrong_url2, _hits2, stop_w2, _t2) = spawn_export_server(
                    wrong_node2,
                    wrong_chain_id,
                    genesis_hash,
                    ExportServerConfig::default(),
                )
                .await;
                let (right_url, _hits_r, stop_r, _tr) = spawn_export_server(
                    right_node,
                    chain_id,
                    genesis_hash,
                    ExportServerConfig::default(),
                )
                .await;

                // 1. Single mismatched upstream with --provision halts terminally with
                //    LinkDisabled and leaves the empty Exoware namespace unprovisioned.
                let store1 = sim.store("writer-mismatch-single/");
                let src1 = Arc::new(
                    RemoteBlockSource::connect(
                        std::slice::from_ref(&wrong_url1),
                        fixture.verifier(),
                        chain_id,
                        genesis_hash,
                        RemoteBlockSourceOptions::default(),
                    )
                    .expect("connect source"),
                );
                let writer1 = ArchiveWriter {
                    store: Arc::clone(&store1),
                    source: src1,
                    verifier: fixture.verifier(),
                    config: ArchiveConfig::new(chain_id, genesis_hash, 4, 0, None).unwrap(),
                    options: fast_options(),
                    provision: true,
                };
                let res1 = writer1.run_until(std::future::pending()).await;
                assert!(
                    matches!(res1, Err(ArchiveError::LinkDisabled { .. })),
                    "mismatched upstream must halt terminally with LinkDisabled, got {res1:?}"
                );
                assert_eq!(
                    ExowareArchive::<ExowareStore>::read_config(&store1.session()).await.unwrap(),
                    None,
                    "0x00 config row must not be provisioned when upstream chain mismatches"
                );

                // 2. Quorum=2 with 2 mismatched upstreams and 1 matching upstream cannot reach
                //    quorum, so it also halts terminally before provisioning 0x00.
                let store2 = sim.store("writer-mismatch-quorum/");
                let src2 = Arc::new(
                    RemoteBlockSource::connect(
                        &[wrong_url1, wrong_url2, right_url],
                        fixture.verifier(),
                        chain_id,
                        genesis_hash,
                        RemoteBlockSourceOptions {
                            quorum: 2,
                            ..RemoteBlockSourceOptions::default()
                        },
                    )
                    .expect("connect quorum source"),
                );
                let writer2 = ArchiveWriter {
                    store: Arc::clone(&store2),
                    source: src2,
                    verifier: fixture.verifier(),
                    config: ArchiveConfig::new(chain_id, genesis_hash, 4, 0, None).unwrap(),
                    options: fast_options(),
                    provision: true,
                };
                let res2 = writer2.run_until(std::future::pending()).await;
                assert!(
                    matches!(res2, Err(ArchiveError::LinkDisabled { .. })),
                    "quorum-impossible chain mismatch must halt with LinkDisabled, got {res2:?}"
                );
                assert_eq!(
                    ExowareArchive::<ExowareStore>::read_config(&store2.session()).await.unwrap(),
                    None,
                    "0x00 config row must not be provisioned when quorum cannot match chain"
                );

                let _ = stop_w1.send(());
                let _ = stop_w2.send(());
                let _ = stop_r.send(());
            })
            .await
            .expect("test timed out");
        }
    }
}
