//! Read-only node export server CLI arguments (`--archive.export-server.*`) and reth
//! [`BlockSource`] adapter with storage-v2 static-file changeset availability checks.

use std::{fmt, net::SocketAddr, time::Duration};

use alloy_consensus::Header;
use alloy_primitives::Address;
use base_archive::{
    AccountChange, ArchiveError, BlockBody, BlockSource, LocalAvailability, StorageChange,
};
use base_common_consensus::BaseReceipt;
use base_exoware_archive::{
    ArchiveConfig, BearerToken, DEFAULT_EXPORT_SERVER_IDLE_TIMEOUT,
    DEFAULT_EXPORT_SERVER_MAX_CONCURRENT_REQUESTS, DEFAULT_EXPORT_SERVER_MAX_CONNECTIONS,
    DEFAULT_EXPORT_SERVER_MAX_CONNECTIONS_PER_IP,
    DEFAULT_EXPORT_SERVER_MAX_IN_FLIGHT_RESPONSE_BYTES, DEFAULT_EXPORT_SERVER_REQUEST_TIMEOUT,
    DEFAULT_MAX_EXPORT_BLOCKS_PER_REQUEST, DEFAULT_MAX_RESPONSE_BYTES, EXPORT_TOKEN_ENV,
    ExportServerConfig, MAX_EXPORT_BLOCKS_PER_REQUEST,
};
use reth_provider::{StaticFileProviderFactory, StaticFileSegment};
use reth_prune_types::{PruneMode, PruneModes, PruneSegment};
use reth_storage_api::DatabaseProviderFactory;

use crate::{
    ArchiveProvider, DEFAULT_MIN_RETENTION_MARGIN, DEFAULT_SEGMENT_BLOCKS, ProviderSource,
};

/// Default `--archive.export-server.min-retention-blocks`, matching one default Exoware segment
/// (`8192`) plus the default finality-lag retention margin (`4096`).
pub const DEFAULT_EXPORT_SERVER_MIN_RETENTION_BLOCKS: u64 =
    DEFAULT_SEGMENT_BLOCKS + DEFAULT_MIN_RETENTION_MARGIN;

/// Read-only HTTP/2 archive export server arguments for upstream full nodes.
///
/// Leaving `--archive.export-server.listen` unset disables the endpoint completely. Enabling it
/// allows a standalone `base-exoware-archive-writer` sidecar to fetch finalized blocks and exact
/// changesets from this node while the node holds no Exoware write credentials and no `ExEx` WAL,
/// and remains compatible with running either `--archive.exoware.url` (reader-only) or
/// `--archive.remote.url` on the same node.
///
/// The optional shared Bearer token is read exclusively from `BASE_ARCHIVE_EXPORT_TOKEN`; there is
/// no CLI flag for it.
#[derive(Clone, PartialEq, Eq, clap::Args)]
#[command(next_help_heading = "Archive export server")]
pub struct ExportServerArgs {
    /// Listen address for the read-only HTTP/2 archive export server (for example
    /// `127.0.0.1:8561`). Unset disables the endpoint.
    #[arg(
        long = "archive.export-server.listen",
        id = "archive_export_server_listen",
        value_name = "ADDR"
    )]
    pub archive_export_server_listen: Option<SocketAddr>,

    /// Per-request deadline enforced on incoming export requests.
    #[arg(
        long = "archive.export-server.request-timeout",
        id = "archive_export_server_request_timeout",
        default_value = "10s",
        value_parser = humantime::parse_duration,
        requires = "archive_export_server_listen"
    )]
    pub archive_export_server_request_timeout: Duration,

    /// Idle timeout before closing an authenticated export connection with zero in-flight
    /// requests.
    #[arg(
        long = "archive.export-server.idle-timeout",
        id = "archive_export_server_idle_timeout",
        default_value = "60s",
        value_parser = humantime::parse_duration,
        requires = "archive_export_server_listen"
    )]
    pub archive_export_server_idle_timeout: Duration,

    /// Maximum concurrent incoming export requests (also caps HTTP/2 concurrent streams).
    #[arg(
        long = "archive.export-server.max-concurrent-requests",
        id = "archive_export_server_max_concurrent_requests",
        default_value_t = DEFAULT_EXPORT_SERVER_MAX_CONCURRENT_REQUESTS,
        value_parser = ArchiveConfig::parse_nonzero_usize,
        requires = "archive_export_server_listen"
    )]
    pub archive_export_server_max_concurrent_requests: usize,

    /// Maximum live TCP connections accepted simultaneously.
    #[arg(
        long = "archive.export-server.max-connections",
        id = "archive_export_server_max_connections",
        default_value_t = DEFAULT_EXPORT_SERVER_MAX_CONNECTIONS,
        value_parser = ArchiveConfig::parse_nonzero_usize,
        requires = "archive_export_server_listen"
    )]
    pub archive_export_server_max_connections: usize,

    /// Maximum live TCP connections accepted simultaneously from one peer IP (`0` disables per-IP
    /// limiting). When omitted, defaults to `0` on loopback listeners (so a colocated TLS reverse
    /// proxy is governed by `--archive.export-server.max-connections`) and `32` on non-loopback
    /// listeners.
    #[arg(
        long = "archive.export-server.max-connections-per-ip",
        id = "archive_export_server_max_connections_per_ip",
        requires = "archive_export_server_listen"
    )]
    pub archive_export_server_max_connections_per_ip: Option<usize>,

    /// Maximum encoded HTTP response body size in bytes.
    #[arg(
        long = "archive.export-server.max-response-bytes",
        id = "archive_export_server_max_response_bytes",
        default_value_t = DEFAULT_MAX_RESPONSE_BYTES,
        value_parser = ArchiveConfig::parse_nonzero_usize,
        requires = "archive_export_server_listen"
    )]
    pub archive_export_server_max_response_bytes: usize,

    /// Global ceiling on total in-flight `/v1/export/blocks` response buffer bytes across
    /// concurrent export requests (`256 MiB` default; floored at
    /// `--archive.export-server.max-response-bytes`).
    #[arg(
        long = "archive.export-server.max-in-flight-response-bytes",
        id = "archive_export_server_max_in_flight_response_bytes",
        default_value_t = DEFAULT_EXPORT_SERVER_MAX_IN_FLIGHT_RESPONSE_BYTES,
        value_parser = ArchiveConfig::parse_nonzero_usize,
        requires = "archive_export_server_listen"
    )]
    pub archive_export_server_max_in_flight_response_bytes: usize,

    /// Explicitly allow binding `--archive.export-server.listen` on a non-loopback address
    /// without `BASE_ARCHIVE_EXPORT_TOKEN` set (for example behind an authenticated private
    /// service mesh or TLS proxy). Loopback listeners allow unauthenticated access by default.
    #[arg(
        long = "archive.export-server.allow-unauthenticated",
        id = "archive_export_server_allow_unauthenticated",
        default_value_t = false,
        requires = "archive_export_server_listen"
    )]
    pub archive_export_server_allow_unauthenticated: bool,

    /// Maximum consecutive finalized blocks served in one `/v1/export/blocks` call (`1..=1024`).
    #[arg(
        long = "archive.export-server.max-blocks-per-request",
        id = "archive_export_server_max_blocks_per_request",
        default_value_t = DEFAULT_MAX_EXPORT_BLOCKS_PER_REQUEST,
        value_parser = clap::value_parser!(u64).range(1..=MAX_EXPORT_BLOCKS_PER_REQUEST),
        requires = "archive_export_server_listen"
    )]
    pub archive_export_server_max_blocks_per_request: u64,

    /// Minimum blocks of local history this export-server node must retain strictly above
    /// (`Distance(d)` requires `d > min_retention_blocks`) so the standalone writer can read whole
    /// finalized segments without hitting local pruning.
    #[arg(
        long = "archive.export-server.min-retention-blocks",
        id = "archive_export_server_min_retention_blocks",
        default_value_t = DEFAULT_EXPORT_SERVER_MIN_RETENTION_BLOCKS,
        requires = "archive_export_server_listen"
    )]
    pub archive_export_server_min_retention_blocks: u64,

    /// Optional programmatic Bearer token override (not exposed as a CLI flag; when `None`,
    /// reads `BASE_ARCHIVE_EXPORT_TOKEN` from the environment).
    #[arg(skip)]
    pub auth_token_override: Option<String>,
}

impl fmt::Debug for ExportServerArgs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExportServerArgs")
            .field("archive_export_server_listen", &self.archive_export_server_listen)
            .field(
                "archive_export_server_request_timeout",
                &self.archive_export_server_request_timeout,
            )
            .field("archive_export_server_idle_timeout", &self.archive_export_server_idle_timeout)
            .field(
                "archive_export_server_max_concurrent_requests",
                &self.archive_export_server_max_concurrent_requests,
            )
            .field(
                "archive_export_server_max_connections",
                &self.archive_export_server_max_connections,
            )
            .field(
                "archive_export_server_max_connections_per_ip",
                &self.archive_export_server_max_connections_per_ip,
            )
            .field(
                "archive_export_server_max_response_bytes",
                &self.archive_export_server_max_response_bytes,
            )
            .field(
                "archive_export_server_max_in_flight_response_bytes",
                &self.archive_export_server_max_in_flight_response_bytes,
            )
            .field(
                "archive_export_server_allow_unauthenticated",
                &self.archive_export_server_allow_unauthenticated,
            )
            .field(
                "archive_export_server_max_blocks_per_request",
                &self.archive_export_server_max_blocks_per_request,
            )
            .field(
                "archive_export_server_min_retention_blocks",
                &self.archive_export_server_min_retention_blocks,
            )
            .field("auth_token_override", &self.auth_token_override.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl Default for ExportServerArgs {
    fn default() -> Self {
        Self {
            archive_export_server_listen: None,
            archive_export_server_request_timeout: DEFAULT_EXPORT_SERVER_REQUEST_TIMEOUT,
            archive_export_server_idle_timeout: DEFAULT_EXPORT_SERVER_IDLE_TIMEOUT,
            archive_export_server_max_concurrent_requests:
                DEFAULT_EXPORT_SERVER_MAX_CONCURRENT_REQUESTS,
            archive_export_server_max_connections: DEFAULT_EXPORT_SERVER_MAX_CONNECTIONS,
            archive_export_server_max_connections_per_ip: None,
            archive_export_server_max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            archive_export_server_max_in_flight_response_bytes:
                DEFAULT_EXPORT_SERVER_MAX_IN_FLIGHT_RESPONSE_BYTES,
            archive_export_server_allow_unauthenticated: false,
            archive_export_server_max_blocks_per_request: DEFAULT_MAX_EXPORT_BLOCKS_PER_REQUEST,
            archive_export_server_min_retention_blocks: DEFAULT_EXPORT_SERVER_MIN_RETENTION_BLOCKS,
            auth_token_override: None,
        }
    }
}

impl ExportServerArgs {
    /// Whether the read-only export server endpoint is enabled at runtime.
    pub const fn enabled(&self) -> bool {
        self.archive_export_server_listen.is_some()
    }

    /// Resolves the Bearer auth token from [`Self::auth_token_override`] or
    /// `BASE_ARCHIVE_EXPORT_TOKEN`.
    pub fn resolve_auth_token(&self) -> Result<Option<String>, ArchiveError> {
        if let Some(token) = &self.auth_token_override {
            return BearerToken::parse_env(EXPORT_TOKEN_ENV, Some(token.clone()));
        }
        BearerToken::read_env(EXPORT_TOKEN_ENV)
    }

    /// Refuses prune modes that make this node unable to serve whole finalized segments and
    /// changesets (`PruneMode::Full`, `PruneMode::Distance(d)` with
    /// `d <= archive_export_server_min_retention_blocks`, or contract-log receipt filtering).
    pub fn validate_pruning(&self, modes: &PruneModes) -> Result<(), ArchiveError> {
        if !modes.receipts_log_filter.is_empty() {
            return Err(ArchiveError::InvalidConfig {
                reason: "receipts are pruned by a contract-log filter \
                         (--prune.receiptslogfilter); archive export server nodes require \
                         un-filtered local receipts"
                    .to_string(),
            });
        }
        let required = self.archive_export_server_min_retention_blocks;
        for (segment, mode) in [
            (PruneSegment::AccountHistory, modes.account_history),
            (PruneSegment::StorageHistory, modes.storage_history),
            (PruneSegment::Bodies, modes.bodies_history),
            (PruneSegment::Receipts, modes.receipts),
        ] {
            let kept = match mode {
                Some(PruneMode::Full) => "fully pruned".to_string(),
                Some(PruneMode::Distance(distance)) if distance <= required => {
                    format!("kept for {distance} blocks")
                }
                None | Some(PruneMode::Before(_) | PruneMode::Distance(_)) => continue,
            };
            return Err(ArchiveError::InvalidConfig {
                reason: format!(
                    "{segment} is {kept}; an archive export server node needs more than \
                     {required} blocks of retained local {segment} history \
                     (--archive.export-server.min-retention-blocks) to serve finalized segments"
                ),
            });
        }
        Ok(())
    }

    /// Refuses binding a non-loopback export listener without `BASE_ARCHIVE_EXPORT_TOKEN` unless
    /// `--archive.export-server.allow-unauthenticated` is explicitly enabled.
    pub fn validate_bind_auth(
        &self,
        listen: SocketAddr,
        auth_token: Option<&str>,
    ) -> Result<(), ArchiveError> {
        if listen.ip().is_loopback()
            || auth_token.is_some()
            || self.archive_export_server_allow_unauthenticated
        {
            return Ok(());
        }
        Err(ArchiveError::InvalidConfig {
            reason: format!(
                "refusing to bind unauthenticated archive export server on non-loopback address \
                 {listen}; set {EXPORT_TOKEN_ENV}, bind a loopback address, or pass \
                 --archive.export-server.allow-unauthenticated when protected by an external \
                 authenticated tunnel"
            ),
        })
    }

    /// Builds [`ExportServerConfig`] for `listen`, applying the loopback-aware default for
    /// `max_connections_per_ip`.
    pub fn server_config(
        &self,
        listen: SocketAddr,
        auth_token: Option<String>,
    ) -> ExportServerConfig {
        let max_connections_per_ip =
            self.archive_export_server_max_connections_per_ip.unwrap_or_else(|| {
                if listen.ip().is_loopback() {
                    0
                } else {
                    DEFAULT_EXPORT_SERVER_MAX_CONNECTIONS_PER_IP
                }
            });
        ExportServerConfig {
            request_timeout: self.archive_export_server_request_timeout,
            idle_timeout: self.archive_export_server_idle_timeout,
            max_concurrent_requests: self.archive_export_server_max_concurrent_requests,
            max_connections: self.archive_export_server_max_connections,
            max_connections_per_ip,
            max_response_bytes: self.archive_export_server_max_response_bytes,
            max_in_flight_response_bytes: self.archive_export_server_max_in_flight_response_bytes,
            max_blocks_per_request: self.archive_export_server_max_blocks_per_request,
            auth_token,
            ..ExportServerConfig::default()
        }
    }
}

/// [`BlockSource`] backing the node's read-only [`base_exoware_archive::ExportServer`].
///
/// Wraps [`ProviderSource::for_export`] (so startup finality requires an exact
/// `ChainState::LastFinalizedBlock` row) and augments [`BlockSource::availability`] with the
/// `+1` pruned-changeset boundary margin and storage-v2 static-file lowest range starts so a
/// pruned node can never serve empty changesets for expired blocks.
#[derive(Debug, Clone)]
pub struct ExportSource<P> {
    /// Underlying export-safe reth provider source.
    pub inner: ProviderSource<P>,
}

impl<P> ExportSource<P>
where
    P: ArchiveProvider + DatabaseProviderFactory + StaticFileProviderFactory,
{
    /// Opens an export-safe source over `provider`, enforcing exact `LastFinalizedBlock` finality.
    pub fn new(provider: P) -> Result<Self, ArchiveError> {
        Ok(Self { inner: ProviderSource::for_export(provider)? })
    }
}

impl<P> BlockSource for ExportSource<P>
where
    P: ArchiveProvider + StaticFileProviderFactory,
{
    fn finalized_block_number(&self) -> Result<Option<u64>, ArchiveError> {
        self.inner.finalized_block_number()
    }

    fn availability(&self) -> Result<LocalAvailability, ArchiveError> {
        let mut availability = self.inner.availability()?;
        for changes in [&mut availability.account_changes, &mut availability.storage_changes] {
            if *changes > 0 {
                *changes = changes.saturating_add(1);
            }
        }
        let files = self.inner.provider.static_file_provider();
        if let Some(lowest) = files.get_lowest_range_start(StaticFileSegment::AccountChangeSets) {
            availability.account_changes = availability.account_changes.max(lowest);
        }
        if let Some(lowest) = files.get_lowest_range_start(StaticFileSegment::StorageChangeSets) {
            availability.storage_changes = availability.storage_changes.max(lowest);
        }
        Ok(availability)
    }

    fn header(&self, number: u64) -> Result<Option<Header>, ArchiveError> {
        self.inner.header(number)
    }

    fn body(&self, number: u64) -> Result<Option<BlockBody>, ArchiveError> {
        self.inner.body(number)
    }

    fn receipts(&self, number: u64) -> Result<Option<Vec<BaseReceipt>>, ArchiveError> {
        self.inner.receipts(number)
    }

    fn senders(&self, number: u64) -> Result<Option<Vec<Address>>, ArchiveError> {
        self.inner.senders(number)
    }

    fn account_changes(&self, number: u64) -> Result<Vec<AccountChange>, ArchiveError> {
        self.inner.account_changes(number)
    }

    fn storage_changes(&self, number: u64) -> Result<Vec<StorageChange>, ArchiveError> {
        self.inner.storage_changes(number)
    }
}

#[cfg(test)]
mod tests {
    use clap::{
        Parser,
        error::ErrorKind::{MissingRequiredArgument, UnknownArgument, ValueValidation},
    };

    use super::*;
    use crate::{ArchiveArgs, ExowareArchiveArgs, RemoteArchiveArgs};

    #[derive(Debug, Parser)]
    struct CommandParser {
        #[command(flatten)]
        args: ExportServerArgs,
    }

    fn parse(flags: &[&str]) -> Result<ExportServerArgs, clap::Error> {
        CommandParser::try_parse_from(["reth"].iter().chain(flags).copied()).map(|c| c.args)
    }

    #[test]
    fn export_server_flags_parse_validate_pruning_and_redact_secrets() {
        let off = parse(&[]).expect("default parses");
        assert_eq!(off, ExportServerArgs::default());
        assert!(!off.enabled());

        let loopback = parse(&[
            "--archive.export-server.listen",
            "127.0.0.1:8561",
            "--archive.export-server.request-timeout",
            "8s",
            "--archive.export-server.idle-timeout",
            "45s",
            "--archive.export-server.max-concurrent-requests",
            "32",
            "--archive.export-server.max-connections",
            "64",
            "--archive.export-server.max-response-bytes",
            "16777216",
            "--archive.export-server.max-blocks-per-request",
            "128",
        ])
        .expect("loopback flags parse");
        assert!(loopback.enabled());
        let listen = loopback.archive_export_server_listen.unwrap();
        let cfg = loopback.server_config(listen, None);
        assert_eq!(
            cfg.max_connections_per_ip, 0,
            "loopback listener disables per-IP cap by default"
        );
        assert_eq!(cfg.max_blocks_per_request, 128);
        assert_eq!(cfg.max_response_bytes, 16_777_216);

        let public = parse(&["--archive.export-server.listen", "0.0.0.0:8561"]).unwrap();
        let public_addr = public.archive_export_server_listen.unwrap();
        let public_cfg = public.server_config(public_addr, None);
        assert_eq!(
            public_cfg.max_connections_per_ip, DEFAULT_EXPORT_SERVER_MAX_CONNECTIONS_PER_IP,
            "non-loopback listener defaults to per-IP cap"
        );
        assert_eq!(
            public_cfg.max_in_flight_response_bytes,
            DEFAULT_EXPORT_SERVER_MAX_IN_FLIGHT_RESPONSE_BYTES
        );
        // Non-loopback binds refuse unauthenticated startup unless explicitly opted in.
        assert!(loopback.validate_bind_auth(listen, None).is_ok());
        assert!(loopback.validate_bind_auth("[::1]:8561".parse().unwrap(), None).is_ok());
        assert!(public.validate_bind_auth(public_addr, None).is_err());
        assert!(public.validate_bind_auth("[::]:8561".parse().unwrap(), None).is_err());
        assert!(public.validate_bind_auth("10.0.0.5:8561".parse().unwrap(), None).is_err());
        assert!(public.validate_bind_auth(public_addr, Some("shared-secret")).is_ok());
        let public_opt_in = parse(&[
            "--archive.export-server.listen",
            "0.0.0.0:8561",
            "--archive.export-server.allow-unauthenticated",
            "--archive.export-server.max-in-flight-response-bytes",
            "134217728",
        ])
        .unwrap();
        assert!(public_opt_in.validate_bind_auth(public_addr, None).is_ok());
        assert_eq!(
            public_opt_in.server_config(public_addr, None).max_in_flight_response_bytes,
            134_217_728
        );

        let listen_flag = ["--archive.export-server.listen", "127.0.0.1:8561"];
        for (flags, kind) in [
            (vec!["--archive.export-server.max-connections", "10"], MissingRequiredArgument),
            (
                vec![
                    listen_flag[0],
                    listen_flag[1],
                    "--archive.export-server.max-connections",
                    "0",
                ],
                ValueValidation,
            ),
            (
                vec![
                    listen_flag[0],
                    listen_flag[1],
                    "--archive.export-server.max-blocks-per-request",
                    "0",
                ],
                ValueValidation,
            ),
            (
                vec![
                    listen_flag[0],
                    listen_flag[1],
                    "--archive.export-server.max-blocks-per-request",
                    "1025",
                ],
                ValueValidation,
            ),
            (
                vec![listen_flag[0], listen_flag[1], "--archive.export-server.token", "secret"],
                UnknownArgument,
            ),
        ] {
            assert_eq!(parse(&flags).unwrap_err().kind(), kind, "flags={flags:?}");
        }

        // Prune validation rejects Full pruning, Distance <= min_retention_blocks, and
        // contract-log receipt filters; accepts Distance strictly above the floor and Full
        // TransactionLookup.
        assert!(loopback.validate_pruning(&PruneModes::default()).is_ok());
        let at_floor = PruneModes {
            account_history: Some(PruneMode::Distance(DEFAULT_EXPORT_SERVER_MIN_RETENTION_BLOCKS)),
            storage_history: Some(PruneMode::Distance(DEFAULT_EXPORT_SERVER_MIN_RETENTION_BLOCKS)),
            bodies_history: Some(PruneMode::Distance(DEFAULT_EXPORT_SERVER_MIN_RETENTION_BLOCKS)),
            receipts: Some(PruneMode::Distance(DEFAULT_EXPORT_SERVER_MIN_RETENTION_BLOCKS)),
            ..Default::default()
        };
        assert!(
            loopback.validate_pruning(&at_floor).is_err(),
            "distance equal to min_retention_blocks must be rejected"
        );
        let too_short =
            PruneModes { receipts: Some(PruneMode::Distance(2_000)), ..Default::default() };
        assert!(
            loopback.validate_pruning(&too_short).is_err(),
            "short receipts prune distance must be rejected"
        );
        let above_floor = PruneModes {
            account_history: Some(PruneMode::Distance(
                DEFAULT_EXPORT_SERVER_MIN_RETENTION_BLOCKS + 1,
            )),
            storage_history: Some(PruneMode::Distance(
                DEFAULT_EXPORT_SERVER_MIN_RETENTION_BLOCKS + 1,
            )),
            bodies_history: Some(PruneMode::Distance(
                DEFAULT_EXPORT_SERVER_MIN_RETENTION_BLOCKS + 1,
            )),
            receipts: Some(PruneMode::Distance(DEFAULT_EXPORT_SERVER_MIN_RETENTION_BLOCKS + 1)),
            transaction_lookup: Some(PruneMode::Full),
            ..Default::default()
        };
        assert!(loopback.validate_pruning(&above_floor).is_ok());
        let custom_floor = parse(&[
            "--archive.export-server.listen",
            "127.0.0.1:8561",
            "--archive.export-server.min-retention-blocks",
            "1000",
        ])
        .unwrap();
        assert_eq!(custom_floor.archive_export_server_min_retention_blocks, 1_000);
        assert!(custom_floor.validate_pruning(&too_short).is_ok());
        let full_storage =
            PruneModes { storage_history: Some(PruneMode::Full), ..Default::default() };
        assert!(loopback.validate_pruning(&full_storage).is_err());
        let mut filtered = PruneModes::default();
        filtered.receipts_log_filter.0.insert(Address::ZERO, PruneMode::Distance(1_000));
        assert!(loopback.validate_pruning(&filtered).is_err());

        // Redacted Debug.
        let with_secret = ExportServerArgs {
            auth_token_override: Some("node-export-secret".to_string()),
            ..ExportServerArgs::default()
        };
        let debug = format!("{with_secret:?}");
        assert!(!debug.contains("node-export-secret"));
        assert!(debug.contains("<redacted>"));
    }

    #[test]
    fn export_server_combines_cleanly_with_remote_or_direct_reader() {
        let with_remote = ArchiveArgs {
            remote: RemoteArchiveArgs {
                archive_remote_url: Some("https://reader.internal:8443".to_string()),
                ..RemoteArchiveArgs::default()
            },
            export_server: ExportServerArgs {
                archive_export_server_listen: Some("127.0.0.1:8561".parse().unwrap()),
                ..ExportServerArgs::default()
            },
            ..ArchiveArgs::default()
        };
        assert!(with_remote.enabled());
        assert_eq!(with_remote.backend().unwrap().unwrap().name(), "remote");
        assert!(with_remote.export_server.enabled());

        let with_direct = ArchiveArgs {
            exoware: ExowareArchiveArgs {
                archive_exoware_url: Some("http://127.0.0.1:9000".to_string()),
                ..ExowareArchiveArgs::default()
            },
            export_server: ExportServerArgs {
                archive_export_server_listen: Some("127.0.0.1:8561".parse().unwrap()),
                ..ExportServerArgs::default()
            },
            ..ArchiveArgs::default()
        };
        assert!(with_direct.enabled());
        assert_eq!(with_direct.backend().unwrap().unwrap().name(), "exoware");
        assert!(with_direct.export_server.enabled());

        let export_only = ArchiveArgs {
            export_server: ExportServerArgs {
                archive_export_server_listen: Some("127.0.0.1:8561".parse().unwrap()),
                ..ExportServerArgs::default()
            },
            ..ArchiveArgs::default()
        };
        assert!(export_only.enabled());
        assert!(export_only.backend().unwrap().is_none());
        assert!(export_only.export_server.enabled());
    }
}
