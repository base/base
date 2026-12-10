//! Remote standalone archive reader adapter and `--archive.remote.*` CLI arguments.

use std::{fmt, fs, path::PathBuf, sync::Arc, time::Duration};

use base_archive::{BlockVerifier, HistoryExporter, HistoryReader, NodeState};
use base_execution_chainspec::BaseChainSpec;
use base_exoware_archive::{
    DEFAULT_MAX_RESPONSE_BYTES, DEFAULT_PREFETCH_BLOCKS, DEFAULT_PREFETCH_BYTES,
    DEFAULT_REMOTE_CONNECTIONS, DEFAULT_STORE_TIMEOUT, MAX_REMOTE_CONNECTIONS, READER_TOKEN_ENV,
    RemoteHistoryReader, RemoteReaderOptions,
};
use reth_chainspec::EthChainSpec;
use tracing::info;

use crate::{
    ArchiveBackend, DEFAULT_CALL_BUDGET, DEFAULT_MIN_RETENTION_MARGIN, DEFAULT_SEGMENT_BLOCKS,
    DEFAULT_SPECULATIVE_PASSES, DEFAULT_SPECULATIVE_READS, DEFAULT_TRACE_BUDGET, ExecutionBudgets,
    RetentionRequirements, SpeculationConfig,
};

/// Default `--archive.remote.min-retention-blocks`, matching one default Exoware segment (`8192`)
/// plus the default finality-lag retention margin (`4096`).
pub const DEFAULT_REMOTE_MIN_RETENTION_BLOCKS: u64 =
    DEFAULT_SEGMENT_BLOCKS + DEFAULT_MIN_RETENTION_MARGIN;

/// Remote standalone archive reader arguments.
///
/// Leaving `--archive.remote.url` unset disables the remote reader backend. The optional shared
/// Bearer token is read exclusively from `BASE_ARCHIVE_READER_TOKEN`; there is no CLI flag for it.
#[derive(Clone, PartialEq, Eq, clap::Args)]
#[command(next_help_heading = "Remote archive reader")]
pub struct RemoteArchiveArgs {
    /// Standalone archive reader URL (`https://...` or loopback `http://...`). Unset disables the
    /// remote reader backend.
    #[arg(long = "archive.remote.url", id = "archive_remote_url", value_name = "URL")]
    pub archive_remote_url: Option<String>,

    /// Timeout of one remote request and budget of one non-execution archive read.
    #[arg(
        long = "archive.remote.timeout",
        id = "archive_remote_timeout",
        default_value = "5s",
        value_parser = humantime::parse_duration,
        requires = "archive_remote_url"
    )]
    pub archive_remote_timeout: Duration,

    /// Whole-execution time budget for `eth_call` and `eth_simulateV1` over archived state.
    #[arg(
        long = "archive.remote.call-budget",
        id = "archive_remote_call_budget",
        default_value = "5s",
        value_parser = humantime::parse_duration,
        requires = "archive_remote_url"
    )]
    pub archive_remote_call_budget: Duration,

    /// Whole-execution time budget for `trace_*`, `debug_trace*`, and `eth_callMany` over archived
    /// state.
    #[arg(
        long = "archive.remote.trace-budget",
        id = "archive_remote_trace_budget",
        default_value = "10s",
        value_parser = humantime::parse_duration,
        requires = "archive_remote_url"
    )]
    pub archive_remote_trace_budget: Duration,

    /// Blocks of local history this reader-only node must retain so the archive head stays
    /// anchored locally.
    #[arg(
        long = "archive.remote.min-retention-blocks",
        id = "archive_remote_min_retention_blocks",
        default_value_t = DEFAULT_REMOTE_MIN_RETENTION_BLOCKS,
        requires = "archive_remote_url"
    )]
    pub archive_remote_min_retention_blocks: u64,

    /// Bytes of changesets prefetched per execution over archived state; `0` disables prefetch.
    #[arg(
        long = "archive.remote.prefetch-bytes",
        id = "archive_remote_prefetch_bytes",
        default_value_t = DEFAULT_PREFETCH_BYTES,
        requires = "archive_remote_url"
    )]
    pub archive_remote_prefetch_bytes: usize,

    /// Blocks after an execution's base block whose changesets are prefetched.
    #[arg(
        long = "archive.remote.prefetch-blocks",
        id = "archive_remote_prefetch_blocks",
        default_value_t = DEFAULT_PREFETCH_BLOCKS,
        requires = "archive_remote_url"
    )]
    pub archive_remote_prefetch_blocks: u64,

    /// Maximum speculative passes per execution over archived state; `0` disables speculation.
    #[arg(
        long = "archive.remote.speculative-passes",
        id = "archive_remote_speculative_passes",
        default_value_t = DEFAULT_SPECULATIVE_PASSES,
        requires = "archive_remote_url"
    )]
    pub archive_remote_speculative_passes: usize,

    /// Maximum speculative remote reads in flight across the node; `0` disables speculation.
    #[arg(
        long = "archive.remote.speculative-reads",
        id = "archive_remote_speculative_reads",
        default_value_t = DEFAULT_SPECULATIVE_READS,
        requires = "archive_remote_url"
    )]
    pub archive_remote_speculative_reads: usize,

    /// Independent HTTP/2 connections to the standalone reader (`1..=64`).
    #[arg(
        long = "archive.remote.connections",
        id = "archive_remote_connections",
        default_value_t = DEFAULT_REMOTE_CONNECTIONS,
        value_parser = Self::parse_connections,
        requires = "archive_remote_url"
    )]
    pub archive_remote_connections: usize,

    /// Hard cap on any single remote HTTP response body in bytes.
    #[arg(
        long = "archive.remote.max-response-bytes",
        id = "archive_remote_max_response_bytes",
        default_value_t = DEFAULT_MAX_RESPONSE_BYTES,
        value_parser = Self::parse_max_response_bytes,
        requires = "archive_remote_url"
    )]
    pub archive_remote_max_response_bytes: usize,

    /// Optional PEM root CA certificate file for verifying a private TLS standalone reader.
    #[arg(
        long = "archive.remote.ca-cert",
        id = "archive_remote_ca_cert",
        value_name = "PATH",
        requires = "archive_remote_url"
    )]
    pub archive_remote_ca_cert: Option<PathBuf>,

    /// Allow plaintext `http://` to non-loopback hosts (only safe over an encrypted private
    /// tunnel). Defaults to `false`, requiring `https://` for all non-loopback URLs.
    #[arg(
        long = "archive.remote.allow-insecure-http",
        id = "archive_remote_allow_insecure_http",
        default_value_t = false,
        requires = "archive_remote_url"
    )]
    pub archive_remote_allow_insecure_http: bool,

    /// Optional programmatic Bearer token override (not exposed as a CLI flag; when `None`,
    /// `build_reader` reads [`READER_TOKEN_ENV`]).
    #[arg(skip)]
    pub auth_token_override: Option<String>,
}

impl fmt::Debug for RemoteArchiveArgs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteArchiveArgs")
            .field("archive_remote_url", &self.archive_remote_url)
            .field("archive_remote_timeout", &self.archive_remote_timeout)
            .field("archive_remote_call_budget", &self.archive_remote_call_budget)
            .field("archive_remote_trace_budget", &self.archive_remote_trace_budget)
            .field("archive_remote_min_retention_blocks", &self.archive_remote_min_retention_blocks)
            .field("archive_remote_prefetch_bytes", &self.archive_remote_prefetch_bytes)
            .field("archive_remote_prefetch_blocks", &self.archive_remote_prefetch_blocks)
            .field("archive_remote_speculative_passes", &self.archive_remote_speculative_passes)
            .field("archive_remote_speculative_reads", &self.archive_remote_speculative_reads)
            .field("archive_remote_connections", &self.archive_remote_connections)
            .field("archive_remote_max_response_bytes", &self.archive_remote_max_response_bytes)
            .field("archive_remote_ca_cert", &self.archive_remote_ca_cert)
            .field("archive_remote_allow_insecure_http", &self.archive_remote_allow_insecure_http)
            .field("auth_token_override", &self.auth_token_override.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl Default for RemoteArchiveArgs {
    fn default() -> Self {
        Self {
            archive_remote_url: None,
            archive_remote_timeout: DEFAULT_STORE_TIMEOUT,
            archive_remote_call_budget: DEFAULT_CALL_BUDGET,
            archive_remote_trace_budget: DEFAULT_TRACE_BUDGET,
            archive_remote_min_retention_blocks: DEFAULT_REMOTE_MIN_RETENTION_BLOCKS,
            archive_remote_prefetch_bytes: DEFAULT_PREFETCH_BYTES,
            archive_remote_prefetch_blocks: DEFAULT_PREFETCH_BLOCKS,
            archive_remote_speculative_passes: DEFAULT_SPECULATIVE_PASSES,
            archive_remote_speculative_reads: DEFAULT_SPECULATIVE_READS,
            archive_remote_connections: DEFAULT_REMOTE_CONNECTIONS,
            archive_remote_max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            archive_remote_ca_cert: None,
            archive_remote_allow_insecure_http: false,
            auth_token_override: None,
        }
    }
}

impl RemoteArchiveArgs {
    /// Parses `--archive.remote.connections` in `1..=MAX_REMOTE_CONNECTIONS`.
    pub fn parse_connections(raw: &str) -> Result<usize, String> {
        let value: usize = raw.parse().map_err(|err| format!("invalid connection count: {err}"))?;
        if value == 0 || value > MAX_REMOTE_CONNECTIONS {
            return Err(format!(
                "connection count must be between 1 and {MAX_REMOTE_CONNECTIONS}, got {value}"
            ));
        }
        Ok(value)
    }

    /// Parses `--archive.remote.max-response-bytes` as a positive byte cap.
    pub fn parse_max_response_bytes(raw: &str) -> Result<usize, String> {
        let value: usize = raw.parse().map_err(|err| format!("invalid byte limit: {err}"))?;
        if value == 0 {
            return Err("max response bytes must be greater than 0".to_string());
        }
        Ok(value)
    }

    /// Whether the remote standalone archive reader backend is enabled at runtime.
    pub const fn enabled(&self) -> bool {
        self.archive_remote_url.is_some()
    }

    fn resolve_auth_token(&self) -> eyre::Result<Option<String>> {
        if let Some(token) = &self.auth_token_override {
            return Ok(Some(token.clone()));
        }
        match std::env::var(READER_TOKEN_ENV) {
            Ok(token) => Ok(Some(token)),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(std::env::VarError::NotUnicode(_)) => {
                Err(eyre::eyre!("{READER_TOKEN_ENV} must be valid UTF-8"))
            }
        }
    }
}

impl ArchiveBackend for RemoteArchiveArgs {
    fn name(&self) -> &'static str {
        "remote"
    }

    fn exex_id(&self) -> &'static str {
        "remote-archive"
    }

    fn retention(&self) -> RetentionRequirements {
        RetentionRequirements {
            export: false,
            required_blocks: self.archive_remote_min_retention_blocks,
        }
    }

    fn execution_budgets(&self) -> ExecutionBudgets {
        ExecutionBudgets {
            call: self.archive_remote_call_budget,
            trace: self.archive_remote_trace_budget,
        }
    }

    fn speculation(&self) -> SpeculationConfig {
        SpeculationConfig {
            passes: self.archive_remote_speculative_passes,
            reads: self.archive_remote_speculative_reads,
        }
    }

    fn build_reader(
        &self,
        node: Arc<dyn NodeState>,
        chain_spec: Arc<BaseChainSpec>,
        retry_after: Duration,
    ) -> eyre::Result<Arc<dyn HistoryReader>> {
        let url = self
            .archive_remote_url
            .as_deref()
            .ok_or_else(|| eyre::eyre!("--archive.remote.url is not set"))?;
        let auth_token = self.resolve_auth_token()?;
        let ca_cert_pem = self
            .archive_remote_ca_cert
            .as_ref()
            .map(|path| {
                fs::read(path).map_err(|err| {
                    eyre::eyre!("failed to read --archive.remote.ca-cert {}: {err}", path.display())
                })
            })
            .transpose()?;
        let options = RemoteReaderOptions {
            budget: self.archive_remote_timeout,
            retry_after,
            prefetch_bytes: self.archive_remote_prefetch_bytes,
            prefetch_blocks: self.archive_remote_prefetch_blocks,
            max_response_bytes: self.archive_remote_max_response_bytes,
            connections: self.archive_remote_connections,
            min_retention_blocks: Some(self.archive_remote_min_retention_blocks),
            allow_insecure_http: self.archive_remote_allow_insecure_http,
            auth_token,
            ca_cert_pem,
        };
        let reader = RemoteHistoryReader::connect(
            url,
            node,
            BlockVerifier::new(Arc::clone(&chain_spec)),
            chain_spec.chain().id(),
            chain_spec.genesis_hash(),
            options,
        )?;
        info!(
            timeout = ?self.archive_remote_timeout,
            connections = self.archive_remote_connections,
            max_response_bytes = self.archive_remote_max_response_bytes,
            custom_ca = self.archive_remote_ca_cert.is_some(),
            auth_enabled = reader.client.auth_header.is_some(),
            "starting remote standalone archive reader"
        );
        Ok(Arc::new(reader))
    }

    fn build_exporter(
        &self,
        _chain_spec: Arc<BaseChainSpec>,
    ) -> eyre::Result<Option<Box<dyn HistoryExporter>>> {
        Ok(None)
    }

    fn validate_backfill(&self) -> Result<(), String> {
        Err("--archive.remote.url connects to a read-only standalone archive reader and is not accepted by archive-backfill"
            .to_string())
    }
}

#[cfg(test)]
mod tests {
    use clap::{
        Parser,
        error::ErrorKind::{MissingRequiredArgument, UnknownArgument, ValueValidation},
    };

    use super::*;
    use crate::{ArchiveArgs, ExowareArchiveArgs};

    #[derive(Debug, Parser)]
    struct CommandParser {
        #[command(flatten)]
        args: RemoteArchiveArgs,
    }

    fn parse(flags: &[&str]) -> Result<RemoteArchiveArgs, clap::Error> {
        CommandParser::try_parse_from(["reth"].iter().chain(flags).copied()).map(|c| c.args)
    }

    #[test]
    fn remote_flags_parse_and_refuse_invalid_or_secret_args() {
        let off = parse(&[]).expect("default parses");
        assert_eq!(off, RemoteArchiveArgs::default());
        assert!(!off.enabled());

        let args = parse(&[
            "--archive.remote.url",
            "https://archive-reader.internal:8443",
            "--archive.remote.timeout",
            "3s",
            "--archive.remote.call-budget",
            "4s",
            "--archive.remote.trace-budget",
            "15s",
            "--archive.remote.min-retention-blocks",
            "256",
            "--archive.remote.prefetch-bytes",
            "8192",
            "--archive.remote.prefetch-blocks",
            "16",
            "--archive.remote.speculative-passes",
            "2",
            "--archive.remote.speculative-reads",
            "12",
            "--archive.remote.connections",
            "4",
            "--archive.remote.max-response-bytes",
            "1048576",
            "--archive.remote.ca-cert",
            "/etc/ssl/archive-ca.pem",
        ])
        .expect("valid remote flags parse");
        assert!(args.enabled());
        assert_eq!(args.archive_remote_timeout, Duration::from_secs(3));
        assert_eq!(args.archive_remote_call_budget, Duration::from_secs(4));
        assert_eq!(args.archive_remote_trace_budget, Duration::from_secs(15));
        assert_eq!(args.archive_remote_min_retention_blocks, 256);
        assert_eq!(args.archive_remote_prefetch_bytes, 8192);
        assert_eq!(args.archive_remote_prefetch_blocks, 16);
        assert_eq!(args.archive_remote_speculative_passes, 2);
        assert_eq!(args.archive_remote_speculative_reads, 12);
        assert_eq!(args.archive_remote_connections, 4);
        assert_eq!(args.archive_remote_max_response_bytes, 1_048_576);
        assert_eq!(args.archive_remote_ca_cert, Some(PathBuf::from("/etc/ssl/archive-ca.pem")));
        assert!(args.validate_backfill().is_err());

        let url = ["--archive.remote.url", "https://reader.internal"];
        for (flags, kind) in [
            (vec!["--archive.remote.timeout", "3s"], MissingRequiredArgument),
            (vec!["--archive.remote.connections", "4"], MissingRequiredArgument),
            (vec![url[0], url[1], "--archive.remote.connections", "0"], ValueValidation),
            (vec![url[0], url[1], "--archive.remote.connections", "65"], ValueValidation),
            (vec![url[0], url[1], "--archive.remote.max-response-bytes", "0"], ValueValidation),
            (vec![url[0], url[1], "--archive.remote.token", "secret"], UnknownArgument),
            (vec![url[0], url[1], "--archive.remote.api-key", "secret"], UnknownArgument),
        ] {
            assert_eq!(parse(&flags).unwrap_err().kind(), kind, "flags={flags:?}");
        }

        let with_secret = RemoteArchiveArgs {
            auth_token_override: Some("super-secret-bearer".to_string()),
            ..RemoteArchiveArgs::default()
        };
        let debug = format!("{with_secret:?}");
        assert!(!debug.contains("super-secret-bearer"), "debug output must redact token");
        assert!(debug.contains("<redacted>"));
    }

    #[test]
    fn archive_args_rejects_exoware_and_remote_together() {
        let both = ArchiveArgs {
            exoware: ExowareArchiveArgs {
                archive_exoware_url: Some("http://127.0.0.1:9000".to_string()),
                ..ExowareArchiveArgs::default()
            },
            remote: RemoteArchiveArgs {
                archive_remote_url: Some("https://reader.internal:8443".to_string()),
                ..RemoteArchiveArgs::default()
            },
            ..ArchiveArgs::default()
        };
        assert!(both.enabled());
        assert!(matches!(both.backend(), Err(base_archive::ArchiveError::InvalidConfig { .. })));

        let remote_only = ArchiveArgs {
            remote: RemoteArchiveArgs {
                archive_remote_url: Some("https://reader.internal:8443".to_string()),
                ..RemoteArchiveArgs::default()
            },
            ..ArchiveArgs::default()
        };
        assert!(remote_only.enabled());
        let backend = remote_only.backend().expect("resolves").expect("some");
        assert_eq!(backend.name(), "remote");
    }
}
