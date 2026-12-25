//! Builder CLI arguments and config conversion helpers.

use core::time::Duration;
use std::{path::PathBuf, sync::Arc};

use base_builder_core::{
    BuilderApiExtensionConfig, BuilderConfig, DEFAULT_BREAKER_COOLOFF_BUILDS,
    DEFAULT_BREAKER_FAILURES, DEFAULT_DEADLINE_CHECK_INTERVAL_STEPS,
    DEFAULT_DEADLINE_MIN_GAS_LIMIT, DEFAULT_LOOKAHEAD_DEADLINE_MS, DEFAULT_MAX_DROPS_PER_BUILD,
    DEFAULT_MAX_STUCK_WORKERS, DEFAULT_MAX_VALIDITY_PREDICATES,
    DEFAULT_PREDICATE_BUCKET_ORDERED_THRESHOLD,
    DEFAULT_QUEUE_CAPACITY as DEFAULT_LOOKAHEAD_QUEUE_CAPACITY, DEFAULT_STUCK_GRACE_MS,
    LookaheadConfig, LookaheadMode, RejectionCache, ResourceMeteringConfig,
    SequencerLeadershipConfig, SharedMeteringProvider, ValiditySignatureMode,
};
use base_builder_metering::MeteringStore;
use base_execution_cli::ShadowIndexerArgs;
use base_node_core::{HasRollupArgs, RollupArgs};
use base_observability_events::{
    DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_FILES, DEFAULT_QUEUE_CAPACITY, TransactionEventProducer,
    TransactionEventWriterConfig,
};
use eyre::WrapErr;
use tracing::{info, warn};
use url::Url;

/// Dedicated transaction event journal configuration.
#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub struct TransactionEventsArgs {
    /// Enables dedicated transaction event JSONL writes.
    #[arg(
        long = "builder.transaction-events.enabled",
        env = "BUILDER_TRANSACTION_EVENTS_ENABLED",
        default_value = "false"
    )]
    pub enabled: bool,

    /// Dedicated transaction events JSONL file path.
    #[arg(
        long = "builder.transaction-events.file-path",
        env = "BUILDER_TRANSACTION_EVENTS_PATH",
        default_value = "/var/log/transaction-events/base-builder/events.jsonl"
    )]
    pub file_path: PathBuf,

    /// Bounded event queue capacity. Full queues drop events instead of blocking the builder.
    #[arg(long = "builder.transaction-events.queue-capacity", env = "BUILDER_TRANSACTION_EVENTS_QUEUE_CAPACITY", default_value_t = DEFAULT_QUEUE_CAPACITY)]
    pub queue_capacity: usize,

    /// Maximum size of an active transaction event JSONL segment.
    #[arg(long = "builder.transaction-events.max-file-bytes", env = "BUILDER_TRANSACTION_EVENTS_MAX_FILE_BYTES", default_value_t = DEFAULT_MAX_FILE_BYTES)]
    pub max_file_bytes: u64,

    /// Maximum number of transaction event JSONL segments to retain, including the active file.
    #[arg(long = "builder.transaction-events.max-files", env = "BUILDER_TRANSACTION_EVENTS_MAX_FILES", default_value_t = DEFAULT_MAX_FILES)]
    pub max_files: usize,

    /// Fail builder startup if the transaction event writer cannot open.
    #[arg(
        long = "builder.transaction-events.required",
        env = "BUILDER_TRANSACTION_EVENTS_REQUIRED",
        default_value = "false"
    )]
    pub required: bool,

    /// Network label to write into transaction event envelopes.
    #[arg(
        long = "builder.transaction-events.network",
        env = "BUILDER_TRANSACTION_EVENTS_NETWORK",
        default_value = "unknown"
    )]
    pub network: String,

    /// RPC URL of the consensus node whose `admin_sequencerActive` answer decides whether this
    /// builder journals transaction events. Unset, the standalone builder journals regardless of
    /// leadership, while `base sequencer` asks the consensus node running in its own process.
    #[arg(
        long = "builder.transaction-events.consensus-url",
        env = "BUILDER_TRANSACTION_EVENTS_CONSENSUS_URL"
    )]
    pub consensus_url: Option<Url>,

    /// Milliseconds between two `admin_sequencerActive` requests.
    #[arg(
        long = "builder.transaction-events.leader-poll-interval-ms",
        env = "BUILDER_TRANSACTION_EVENTS_LEADER_POLL_INTERVAL_MS",
        default_value_t = SequencerLeadershipConfig::DEFAULT_POLL_INTERVAL.as_millis() as u64,
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    pub leader_poll_interval_ms: u64,
}

impl Default for TransactionEventsArgs {
    fn default() -> Self {
        Self {
            enabled: false,
            file_path: PathBuf::from("/var/log/transaction-events/base-builder/events.jsonl"),
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            max_files: DEFAULT_MAX_FILES,
            required: false,
            network: "unknown".to_string(),
            consensus_url: None,
            leader_poll_interval_ms: SequencerLeadershipConfig::DEFAULT_POLL_INTERVAL.as_millis()
                as u64,
        }
    }
}

impl TransactionEventsArgs {
    /// Converts these args into the shared transaction event writer config.
    pub fn writer_config(&self) -> TransactionEventWriterConfig {
        TransactionEventWriterConfig {
            enabled: self.enabled,
            file_path: self.file_path.clone(),
            queue_capacity: self.queue_capacity,
            max_file_bytes: self.max_file_bytes,
            max_files: self.max_files,
            required: self.required,
            producer: TransactionEventProducer::BaseBuilder,
            network: self.network.clone(),
        }
    }

    /// Returns the leadership probe config for the configured consensus node URL, or for
    /// `default_consensus_url` when none is configured. A binary that runs the consensus node in
    /// the same process passes that node's own RPC address so the probe needs no configuration.
    pub fn leadership_config(
        &self,
        default_consensus_url: Option<Url>,
    ) -> Option<SequencerLeadershipConfig> {
        self.consensus_url.clone().or(default_consensus_url).map(|consensus_url| {
            SequencerLeadershipConfig {
                poll_interval: Duration::from_millis(self.leader_poll_interval_ms),
                ..SequencerLeadershipConfig::new(consensus_url)
            }
        })
    }
}

/// Parameters for rollup configuration
#[derive(Debug, Clone, clap::Args)]
#[command(next_help_heading = "Rollup")]
pub struct Args {
    /// Rollup configuration
    #[command(flatten)]
    pub rollup_args: RollupArgs,

    /// Enables builder resource metering: the shared metering store (`MeteringStore`) and
    /// native payload resource-metering schedule evaluation
    /// (`--payload.resource-metering-schedule`).
    ///
    /// This is the single on/off switch for builder metering: when disabled, neither runs.
    #[arg(
        long = "builder.enable-resource-metering",
        env = "BUILDER_ENABLE_RESOURCE_METERING",
        default_value = "false"
    )]
    pub enable_resource_metering: bool,

    /// JSON file containing the startup resource-metering schedule.
    ///
    /// Evaluated by the native payload builder when `--builder.enable-resource-metering`
    /// (`BUILDER_ENABLE_RESOURCE_METERING`) is enabled. Each dimension in the
    /// schedule must explicitly set `dryRun` (`true` to observe budgets without
    /// excluding transactions, `false` to enforce).
    ///
    /// Uses the same `--payload.resource-metering-schedule` flag and
    /// `PAYLOAD_RESOURCE_METERING_SCHEDULE` environment variable as the
    /// standalone execution node so operators can share one schedule path.
    #[arg(long = "payload.resource-metering-schedule", env = "PAYLOAD_RESOURCE_METERING_SCHEDULE")]
    pub resource_metering_schedule: Option<PathBuf>,

    /// Maximum validity predicates accepted per validity transaction.
    ///
    /// Capped at [`DEFAULT_MAX_VALIDITY_PREDICATES`], the fixed wire ceiling the
    /// request deserializer enforces. Values above it can never be honored and
    /// are rejected at startup rather than silently truncated.
    #[arg(
        long = "builder.validity-max-predicates",
        default_value_t = DEFAULT_MAX_VALIDITY_PREDICATES,
        value_parser = clap::builder::RangedU64ValueParser::<usize>::new()
            .range(1..=DEFAULT_MAX_VALIDITY_PREDICATES as u64),
    )]
    pub validity_max_predicates: usize,

    /// Staged validity signature rollout policy for raw and forwarded submissions.
    #[arg(long = "validity-signature-mode", default_value_t = ValiditySignatureMode::Off)]
    pub validity_signature_mode: ValiditySignatureMode,

    /// Hard cutoff, in milliseconds, on cumulative validity-transaction work per payload build:
    /// pulling validity candidates from the pool, evaluating and parking them, and waking them at
    /// build start and after each commit. Once the work done reaches the cutoff, the build
    /// considers no more validity-gated transactions; they wait for a later build.
    #[arg(long = "builder.predicate-eval-hard-cutoff-ms", default_value = "10")]
    pub predicate_eval_hard_cutoff_ms: u64,

    /// Parked predicate bucket depth at which state wakeups become threshold-aware.
    #[arg(
        long = "builder.predicate-bucket-ordered-threshold",
        default_value_t = DEFAULT_PREDICATE_BUCKET_ORDERED_THRESHOLD,
        value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..)
    )]
    pub predicate_bucket_ordered_threshold: usize,

    /// Maximum cumulative uncompressed (EIP-2718 encoded) block size in bytes. Unlimited when
    /// unset.
    #[arg(long = "builder.max-uncompressed-block-size")]
    pub max_uncompressed_block_size: Option<u64>,

    /// Buffer size for tx data store (LRU eviction when full)
    #[arg(long = "builder.tx-data-store-buffer-size", default_value = "10000")]
    pub tx_data_store_buffer_size: usize,

    /// TTL in seconds for entries in the metering store cache.
    /// Stale entries are evicted after this duration.
    #[arg(long = "builder.metering-store-ttl-secs", default_value = "30")]
    pub metering_store_ttl_secs: u64,

    /// Maximum number of entries in the rejection cache for permanently rejected transactions
    #[arg(long = "builder.rejection-cache-max-capacity", default_value = "100000")]
    pub rejection_cache_max_capacity: u64,

    /// TTL in seconds for entries in the rejection cache
    #[arg(long = "builder.rejection-cache-ttl-secs", default_value = "1800")]
    pub rejection_cache_ttl_secs: u64,

    /// Whether to drop positively stale Base transactions using their
    /// captured payer and expiry predicates before execution. Disable with
    /// `--builder.base-tx-manifest-precheck=false`.
    #[arg(
        long = "builder.base-tx-manifest-precheck",
        default_value_t = true,
        action = clap::ArgAction::Set
    )]
    pub manifest_precheck_enabled: bool,

    /// Transaction event journal configuration
    #[command(flatten)]
    pub transaction_events: TransactionEventsArgs,

    /// Turns lookahead execution on: a scout thread executes pool transactions ahead of the block
    /// builder and leaves out those over the deadline. Off by default.
    #[arg(long = "builder.lookahead")]
    pub lookahead: bool,

    /// Only count transactions over the lookahead deadline, and still include them.
    #[arg(long = "builder.lookahead-dry-run", requires = "lookahead")]
    pub lookahead_dry_run: bool,

    /// Per-transaction execution deadline in milliseconds for the lookahead scout. A dry run only
    /// counts candidates that exceed it. Zero disables the deadline policy and the stuck-scout
    /// timeout, so a build follows the scout until it finishes or the payload is sealed.
    #[arg(long = "builder.lookahead-deadline-ms", default_value_t = DEFAULT_LOOKAHEAD_DEADLINE_MS)]
    pub lookahead_deadline_ms: u64,

    /// Instrumented interpreter steps (jump targets and state or variable-cost instructions)
    /// between deadline clock checks on the lookahead scout EVM.
    #[arg(
        long = "builder.lookahead-deadline-check-interval-steps",
        default_value_t = DEFAULT_DEADLINE_CHECK_INTERVAL_STEPS,
        value_parser = clap::builder::RangedU64ValueParser::<u32>::new().range(1..)
    )]
    pub lookahead_deadline_check_interval_steps: u32,

    /// Minimum transaction gas limit for interrupting execution at the deadline (`0` covers all).
    /// A dry run never interrupts execution.
    #[arg(
        long = "builder.lookahead-deadline-min-gas-limit",
        default_value_t = DEFAULT_DEADLINE_MIN_GAS_LIMIT
    )]
    pub lookahead_deadline_min_gas_limit: u64,

    /// Grace period in milliseconds past the deadline before the follower treats the scout as
    /// stuck. Has no effect when the deadline is zero.
    #[arg(long = "builder.lookahead-stuck-grace-ms", default_value_t = DEFAULT_STUCK_GRACE_MS)]
    pub lookahead_stuck_grace_ms: u64,

    /// Number of stuck scout workers at which builds stop starting scouts and omit pool transactions
    /// (at least `1`). This is a dispatch threshold: a scout that is already running when it is
    /// reached can also get stuck, so the number of stuck workers can exceed it by one.
    #[arg(
        long = "builder.lookahead-max-stuck-workers",
        default_value_t = DEFAULT_MAX_STUCK_WORKERS,
        value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..)
    )]
    pub lookahead_max_stuck_workers: usize,

    /// Maximum deadline drops per build before the scout stops selecting further candidates.
    /// Must be at least `1` outside a dry run; a dry run never drops candidates.
    #[arg(
        long = "builder.lookahead-max-drops-per-build",
        default_value_t = DEFAULT_MAX_DROPS_PER_BUILD
    )]
    pub lookahead_max_drops_per_build: usize,

    /// Bounded channel capacity of accepted transactions between scout and follower.
    #[arg(
        long = "builder.lookahead-queue-capacity",
        default_value_t = DEFAULT_LOOKAHEAD_QUEUE_CAPACITY,
        value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..)
    )]
    pub lookahead_queue_capacity: usize,

    /// Breaker-eligible worker failures within the rolling window that open the circuit breaker.
    #[arg(
        long = "builder.lookahead-breaker-failures",
        default_value_t = DEFAULT_BREAKER_FAILURES,
        value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..)
    )]
    pub lookahead_breaker_failures: usize,

    /// Direct-mode builds to wait before the circuit breaker allows a probe build.
    #[arg(
        long = "builder.lookahead-breaker-cooloff-builds",
        default_value_t = DEFAULT_BREAKER_COOLOFF_BUILDS
    )]
    pub lookahead_breaker_cooloff_builds: u64,

    /// Shadow indexer `ExEx` configuration
    #[command(flatten)]
    pub shadow_indexer: ShadowIndexerArgs,
}

impl HasRollupArgs for Args {
    fn rollup_args(&self) -> &RollupArgs {
        &self.rollup_args
    }
}

impl Args {
    /// Creates a [`MeteringStore`] from the CLI arguments.
    pub fn build_metering_store(&self) -> MeteringStore {
        MeteringStore::new(
            self.enable_resource_metering,
            self.tx_data_store_buffer_size,
            Duration::from_secs(self.metering_store_ttl_secs),
        )
    }
}

impl Default for Args {
    fn default() -> Self {
        Self {
            rollup_args: RollupArgs::default(),
            enable_resource_metering: false,
            resource_metering_schedule: None,
            validity_max_predicates: DEFAULT_MAX_VALIDITY_PREDICATES,
            validity_signature_mode: ValiditySignatureMode::Off,
            predicate_eval_hard_cutoff_ms: 10,
            predicate_bucket_ordered_threshold: DEFAULT_PREDICATE_BUCKET_ORDERED_THRESHOLD,
            max_uncompressed_block_size: None,
            tx_data_store_buffer_size: 10000,
            metering_store_ttl_secs: 30,
            rejection_cache_max_capacity: 100_000,
            rejection_cache_ttl_secs: 1800,
            manifest_precheck_enabled: true,
            lookahead: false,
            lookahead_dry_run: false,
            lookahead_deadline_ms: DEFAULT_LOOKAHEAD_DEADLINE_MS,
            lookahead_deadline_check_interval_steps: DEFAULT_DEADLINE_CHECK_INTERVAL_STEPS,
            lookahead_deadline_min_gas_limit: DEFAULT_DEADLINE_MIN_GAS_LIMIT,
            lookahead_stuck_grace_ms: DEFAULT_STUCK_GRACE_MS,
            lookahead_max_stuck_workers: DEFAULT_MAX_STUCK_WORKERS,
            lookahead_max_drops_per_build: DEFAULT_MAX_DROPS_PER_BUILD,
            lookahead_queue_capacity: DEFAULT_LOOKAHEAD_QUEUE_CAPACITY,
            lookahead_breaker_failures: DEFAULT_BREAKER_FAILURES,
            lookahead_breaker_cooloff_builds: DEFAULT_BREAKER_COOLOFF_BUILDS,
            transaction_events: TransactionEventsArgs::default(),
            shadow_indexer: ShadowIndexerArgs::default(),
        }
    }
}

impl Args {
    /// Builds configuration for the builder transaction insertion RPC.
    pub const fn builder_api_config(&self) -> BuilderApiExtensionConfig {
        BuilderApiExtensionConfig::new(self.validity_max_predicates)
            .with_validity_signature_mode(self.validity_signature_mode)
    }

    /// Converts these CLI arguments into a [`BuilderConfig`] using the given shared metering
    /// provider. The same provider must also be passed to the RPC extension so that the
    /// building loop and the `base_setMeteringInformation` handler share a single store.
    pub fn into_builder_config(
        self,
        metering_provider: SharedMeteringProvider,
    ) -> eyre::Result<BuilderConfig> {
        if self.enable_resource_metering && self.resource_metering_schedule.is_none() {
            warn!(
                "--builder.enable-resource-metering (BUILDER_ENABLE_RESOURCE_METERING) is enabled without --payload.resource-metering-schedule (PAYLOAD_RESOURCE_METERING_SCHEDULE); native payload resource-metering schedule evaluation is inactive"
            );
        }

        let resource_metering = ResourceMeteringConfig::from_parts(
            self.enable_resource_metering,
            self.resource_metering_schedule.as_deref(),
            Arc::clone(&metering_provider),
        )
        .wrap_err_with(|| {
            self.resource_metering_schedule.as_ref().map_or_else(
                || "failed to configure resource metering".to_string(),
                |path| format!("failed to load resource metering schedule from {}", path.display()),
            )
        })?;
        if let Some(path) = self.resource_metering_schedule.as_deref()
            && resource_metering.is_active()
        {
            info!(
                path = %path.display(),
                dimensions = resource_metering.schedule.dimensions.len(),
                "native resource metering schedule loaded"
            );
        }

        Ok(BuilderConfig {
            state_provider_metrics: false,
            da_config: Default::default(),
            gas_limit_config: Default::default(),
            max_uncompressed_block_size: self.max_uncompressed_block_size,
            predicate_eval_hard_cutoff: Duration::from_millis(self.predicate_eval_hard_cutoff_ms),
            predicate_bucket_ordered_threshold: self.predicate_bucket_ordered_threshold,
            metering_provider,
            resource_metering,
            rejection_cache: RejectionCache::new(
                self.rejection_cache_max_capacity,
                Duration::from_secs(self.rejection_cache_ttl_secs),
            ),
            manifest_precheck_enabled: self.manifest_precheck_enabled,
            lookahead: {
                let cfg = LookaheadConfig {
                    mode: match (self.lookahead, self.lookahead_dry_run) {
                        (false, _) => LookaheadMode::Off,
                        (true, true) => LookaheadMode::Observe,
                        (true, false) => LookaheadMode::Enforce,
                    },
                    deadline: Duration::from_millis(self.lookahead_deadline_ms),
                    deadline_check_interval_steps: self.lookahead_deadline_check_interval_steps,
                    deadline_min_gas_limit: self.lookahead_deadline_min_gas_limit,
                    stuck_grace: Duration::from_millis(self.lookahead_stuck_grace_ms),
                    max_stuck_workers: self.lookahead_max_stuck_workers,
                    max_drops_per_build: self.lookahead_max_drops_per_build,
                    queue_capacity: self.lookahead_queue_capacity,
                    breaker_failures: self.lookahead_breaker_failures,
                    breaker_cooloff_builds: self.lookahead_breaker_cooloff_builds,
                };
                cfg.validate().wrap_err("invalid lookahead configuration")?;
                cfg.is_enabled().then_some(cfg)
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{B256, TxHash, U256};
    use base_builder_core::{LookaheadConfigError, MeteringProvider, NoopMeteringProvider};
    use base_bundles::MeterBundleResponse;
    use clap::{CommandFactory, Parser};
    use rstest::rstest;

    use super::*;

    #[derive(Debug, Parser)]
    struct CommandParser {
        #[command(flatten)]
        args: Args,
    }

    fn convert(args: Args) -> BuilderConfig {
        let metering_provider: SharedMeteringProvider = Arc::new(NoopMeteringProvider);
        args.into_builder_config(metering_provider).expect("conversion should succeed")
    }

    #[test]
    fn consensus_url_enables_the_leadership_probe() {
        let parsed = CommandParser::try_parse_from([
            "builder",
            "--builder.transaction-events.consensus-url",
            "http://localhost:9545",
            "--builder.transaction-events.leader-poll-interval-ms",
            "250",
        ])
        .unwrap();
        let in_process: Url = "http://127.0.0.1:7545".parse().unwrap();
        assert_eq!(
            parsed.args.transaction_events.leadership_config(Some(in_process.clone())),
            Some(SequencerLeadershipConfig {
                poll_interval: Duration::from_millis(250),
                ..SequencerLeadershipConfig::new("http://localhost:9545".parse().unwrap())
            }),
            "an explicit consensus URL wins over the default"
        );

        let unset = CommandParser::try_parse_from(["builder"]).unwrap();
        assert_eq!(unset.args.transaction_events.leadership_config(None), None);
        assert_eq!(
            unset.args.transaction_events.leadership_config(Some(in_process.clone())),
            Some(SequencerLeadershipConfig::new(in_process))
        );

        let zero = CommandParser::try_parse_from([
            "builder",
            "--builder.transaction-events.leader-poll-interval-ms",
            "0",
        ]);
        assert!(zero.is_err(), "a zero poll interval must be rejected at parse time");
    }

    #[test]
    fn builder_args_provides_embedded_rollup_args() {
        let args = Args::default();
        assert!(std::ptr::eq(args.rollup_args(), &args.rollup_args));
    }

    #[test]
    fn default_args_produce_valid_config() {
        let args = Args::default();
        assert_eq!(args.validity_max_predicates, DEFAULT_MAX_VALIDITY_PREDICATES);
        let config = convert(args);
        assert!(config.manifest_precheck_enabled);
    }

    #[test]
    fn validity_max_predicates_rejects_values_above_the_wire_ceiling() {
        // The request deserializer bounds batches at DEFAULT_MAX_VALIDITY_PREDICATES,
        // so a larger configured maximum could never be honored. Reject it at
        // startup instead of silently accepting an unenforceable limit.
        let error = CommandParser::try_parse_from([
            "builder",
            "--builder.validity-max-predicates",
            &(DEFAULT_MAX_VALIDITY_PREDICATES + 1).to_string(),
        ])
        .expect_err("a maximum above the wire ceiling should be rejected");

        assert!(error.to_string().contains("--builder.validity-max-predicates"));
    }

    #[test]
    fn validity_max_predicates_rejects_zero() {
        let error =
            CommandParser::try_parse_from(["builder", "--builder.validity-max-predicates", "0"])
                .expect_err("a maximum of zero should be rejected");

        assert!(error.to_string().contains("--builder.validity-max-predicates"));
    }

    #[rstest]
    #[case::off("off", ValiditySignatureMode::Off)]
    #[case::verify_if_present("verify-if-present", ValiditySignatureMode::VerifyIfPresent)]
    #[case::required("required", ValiditySignatureMode::Required)]
    fn builder_api_config_preserves_validity_settings(
        #[case] mode: &str,
        #[case] expected: ValiditySignatureMode,
    ) {
        let parsed = CommandParser::parse_from([
            "builder",
            "--builder.validity-max-predicates",
            "7",
            "--validity-signature-mode",
            mode,
        ]);
        let config = parsed.args.builder_api_config();

        assert_eq!(config.max_validity_predicates, 7);
        assert_eq!(config.validity_signature_mode, expected);
    }

    #[rstest]
    #[case::enabled(true)]
    #[case::disabled(false)]
    fn manifest_precheck_flag_maps_to_config(#[case] enabled: bool) {
        let args = Args { manifest_precheck_enabled: enabled, ..Default::default() };
        assert_eq!(convert(args).manifest_precheck_enabled, enabled);
    }

    #[test]
    fn max_uncompressed_block_size_flag_maps_to_config() {
        assert_eq!(convert(Args::default()).max_uncompressed_block_size, None);

        let parsed =
            CommandParser::parse_from(["builder", "--builder.max-uncompressed-block-size", "1000"]);
        let config = convert(parsed.args);
        assert_eq!(config.max_uncompressed_block_size, Some(1_000));
        assert_eq!(
            config.payload_builder_config().unwrap().max_uncompressed_block_size,
            Some(1_000)
        );
    }

    #[test]
    fn manifest_precheck_accepts_explicit_false() {
        let parsed =
            CommandParser::parse_from(["test", "--builder.base-tx-manifest-precheck=false"]);
        assert!(!parsed.args.manifest_precheck_enabled);
    }

    #[test]
    fn metering_data_written_to_provider_is_readable_from_config() {
        let metering_provider: SharedMeteringProvider =
            Arc::new(MeteringStore::new(true, 100, Duration::from_secs(30)));
        let args = Args { enable_resource_metering: true, ..Default::default() };
        let config = args
            .into_builder_config(Arc::clone(&metering_provider))
            .expect("conversion should succeed");

        let tx_hash = TxHash::random();
        metering_provider.insert(
            tx_hash,
            MeterBundleResponse {
                bundle_hash: B256::ZERO,
                bundle_gas_price: U256::ZERO,
                coinbase_diff: U256::ZERO,
                eth_sent_to_coinbase: U256::ZERO,
                gas_fees: U256::ZERO,
                results: vec![],
                state_block_number: 0,
                total_gas_used: 21000,
                total_execution_time_us: 500,
            },
        );

        let result = config.metering_provider.get(&tx_hash);
        assert_eq!(result.unwrap().total_execution_time_us, 500);
    }

    #[rstest]
    #[case::default(10, Duration::from_millis(10))]
    #[case::zero(0, Duration::from_millis(0))]
    #[case::custom(25, Duration::from_millis(25))]
    fn predicate_eval_hard_cutoff_maps_correctly(#[case] input: u64, #[case] expected: Duration) {
        let args = Args { predicate_eval_hard_cutoff_ms: input, ..Default::default() };
        let config = convert(args);
        assert_eq!(config.predicate_eval_hard_cutoff, expected);
    }

    #[test]
    fn predicate_bucket_threshold_is_nonzero_and_propagated() {
        let config = convert(Args { predicate_bucket_ordered_threshold: 64, ..Default::default() });
        assert_eq!(config.predicate_bucket_ordered_threshold, 64);
        assert!(
            CommandParser::try_parse_from([
                "builder",
                "--builder.predicate-bucket-ordered-threshold",
                "0",
            ])
            .is_err()
        );
    }

    #[test]
    fn predicate_bucket_threshold_defaults_match_core_default() {
        let parsed = CommandParser::try_parse_from(["builder"]).unwrap();
        for args in [parsed.args, Args::default()] {
            assert_eq!(
                convert(args).predicate_bucket_ordered_threshold,
                DEFAULT_PREDICATE_BUCKET_ORDERED_THRESHOLD
            );
        }
    }

    #[test]
    fn lookahead_flags_default_to_off_and_none() {
        let parsed = CommandParser::try_parse_from(["builder"]).unwrap();
        for args in [parsed.args, Args::default()] {
            assert!(!args.lookahead);
            assert!(!args.lookahead_dry_run);
            assert!(convert(args).lookahead.is_none());
        }
    }

    #[test]
    fn lookahead_flags_map_when_enabled_and_reject_zero_bounds() {
        let parsed = CommandParser::try_parse_from([
            "builder",
            "--builder.lookahead",
            "--builder.lookahead-dry-run",
            "--builder.lookahead-deadline-ms",
            "75",
            "--builder.lookahead-deadline-check-interval-steps",
            "32",
            "--builder.lookahead-deadline-min-gas-limit",
            "100000",
            "--builder.lookahead-stuck-grace-ms",
            "15",
            "--builder.lookahead-max-stuck-workers",
            "3",
            "--builder.lookahead-max-drops-per-build",
            "4",
            "--builder.lookahead-queue-capacity",
            "16",
            "--builder.lookahead-breaker-failures",
            "5",
            "--builder.lookahead-breaker-cooloff-builds",
            "200",
        ])
        .unwrap();
        let cfg = convert(parsed.args).lookahead.expect("enabled lookahead config");
        assert_eq!(cfg.mode, LookaheadMode::Observe);
        assert_eq!(cfg.deadline, Duration::from_millis(75));
        assert_eq!(cfg.deadline_check_interval_steps, 32);
        assert_eq!(cfg.deadline_min_gas_limit, 100_000);
        assert_eq!(cfg.stuck_grace, Duration::from_millis(15));
        assert_eq!(cfg.max_stuck_workers, 3);
        assert_eq!(cfg.max_drops_per_build, 4);
        assert_eq!(cfg.queue_capacity, 16);
        assert_eq!(cfg.breaker_failures, 5);
        assert_eq!(cfg.breaker_cooloff_builds, 200);

        for flag in [
            "--builder.lookahead-deadline-check-interval-steps",
            "--builder.lookahead-max-stuck-workers",
            "--builder.lookahead-queue-capacity",
            "--builder.lookahead-breaker-failures",
        ] {
            assert!(CommandParser::try_parse_from(["builder", flag, "0"]).is_err());
        }
    }

    #[test]
    fn lookahead_dry_run_requires_lookahead() {
        let err = CommandParser::try_parse_from(["builder", "--builder.lookahead-dry-run"])
            .expect_err("dry run alone must be rejected")
            .to_string();
        assert!(err.contains("--builder.lookahead"), "{err}");
    }

    #[test]
    fn lookahead_without_dry_run_requires_nonzero_max_drops() {
        let ok = CommandParser::try_parse_from([
            "builder",
            "--builder.lookahead",
            "--builder.lookahead-max-drops-per-build",
            "1",
        ])
        .unwrap();
        let cfg = ok
            .args
            .into_builder_config(Arc::new(NoopMeteringProvider))
            .unwrap()
            .lookahead
            .expect("enforce config enabled");
        assert_eq!(cfg.mode, LookaheadMode::Enforce);
        assert_eq!(cfg.max_drops_per_build, 1);

        let bad = CommandParser::try_parse_from([
            "builder",
            "--builder.lookahead",
            "--builder.lookahead-max-drops-per-build",
            "0",
        ])
        .unwrap();
        let err = bad
            .args
            .into_builder_config(Arc::new(NoopMeteringProvider))
            .expect_err("enforce mode with zero max drops must be rejected");
        assert_eq!(
            err.downcast_ref::<LookaheadConfigError>(),
            Some(&LookaheadConfigError::ZeroMaxDropsPerBuild)
        );
    }

    #[test]
    fn metering_store_ttl_propagates_to_store() {
        let args = Args {
            metering_store_ttl_secs: 60,
            enable_resource_metering: true,
            ..Default::default()
        };
        let store = args.build_metering_store();
        let tx_hash = TxHash::random();
        store.insert(
            tx_hash,
            MeterBundleResponse {
                bundle_hash: B256::ZERO,
                bundle_gas_price: U256::ZERO,
                coinbase_diff: U256::ZERO,
                eth_sent_to_coinbase: U256::ZERO,
                gas_fees: U256::ZERO,
                results: vec![],
                state_block_number: 0,
                total_gas_used: 21000,
                total_execution_time_us: 0,
            },
        );
        assert!(store.get(&tx_hash).is_some(), "entry should be present within TTL");
    }

    #[test]
    fn metering_store_ttl_defaults_to_30s() {
        let args = Args::default();
        assert_eq!(args.metering_store_ttl_secs, 30);
    }

    const VALID_RESOURCE_METERING_SCHEDULE_JSON: &str = r#"{
        "version": 1,
        "dimensions": [{
            "name": "compute",
            "blockLimit": 1000,
            "transactionLimit": 500,
            "baseGasWeight": 1,
            "operations": [
                {"name": "SSTORE", "gasUsedWeight": 2, "countCost": 10},
                {"name": "STATE_CHANGED_STORAGE_SLOT", "countCost": 25}
            ],
            "dryRun": true
        }]
    }"#;

    #[test]
    fn parses_resource_metering_schedule_flag_and_env() {
        let parsed = CommandParser::try_parse_from([
            "builder",
            "--builder.enable-resource-metering",
            "--payload.resource-metering-schedule",
            "/tmp/resource-metering-schedule.json",
        ])
        .expect("schedule CLI flag should be accepted");

        assert!(parsed.args.enable_resource_metering);
        assert_eq!(
            parsed.args.resource_metering_schedule.as_deref(),
            Some(std::path::Path::new("/tmp/resource-metering-schedule.json"))
        );

        let cmd = CommandParser::command();
        let schedule_arg = cmd
            .get_arguments()
            .find(|arg| arg.get_long() == Some("payload.resource-metering-schedule"))
            .expect("schedule argument should be registered");
        assert_eq!(
            schedule_arg.get_env(),
            Some(std::ffi::OsStr::new("PAYLOAD_RESOURCE_METERING_SCHEDULE"))
        );
    }

    #[test]
    fn default_args_leave_resource_metering_disabled_with_empty_schedule() {
        let config = convert(Args::default());
        assert!(!config.resource_metering.enabled);
        assert!(config.resource_metering.schedule.is_empty());
        assert!(!config.resource_metering.is_active());

        let enabled_without_schedule =
            convert(Args { enable_resource_metering: true, ..Default::default() });
        assert!(enabled_without_schedule.resource_metering.enabled);
        assert!(enabled_without_schedule.resource_metering.schedule.is_empty());
        assert!(!enabled_without_schedule.resource_metering.is_active());

        let dir = tempfile::tempdir().expect("tempdir");
        let schedule_path = dir.path().join("schedule.json");
        std::fs::write(&schedule_path, VALID_RESOURCE_METERING_SCHEDULE_JSON)
            .expect("write schedule");
        let disabled_with_schedule = convert(Args {
            enable_resource_metering: false,
            resource_metering_schedule: Some(schedule_path),
            ..Default::default()
        });
        assert!(!disabled_with_schedule.resource_metering.enabled);
        assert!(disabled_with_schedule.resource_metering.schedule.is_empty());
        assert!(!disabled_with_schedule.resource_metering.is_active());
    }

    #[test]
    fn into_builder_config_loads_schedule_when_resource_metering_is_enabled() {
        let dir = tempfile::tempdir().expect("tempdir");
        let schedule_path = dir.path().join("schedule.json");
        std::fs::write(&schedule_path, VALID_RESOURCE_METERING_SCHEDULE_JSON)
            .expect("write schedule");

        let provider: SharedMeteringProvider =
            Arc::new(MeteringStore::new(true, 100, Duration::from_secs(30)));
        let args = Args {
            enable_resource_metering: true,
            resource_metering_schedule: Some(schedule_path),
            ..Default::default()
        };

        let config =
            args.into_builder_config(Arc::clone(&provider)).expect("valid schedule should convert");
        assert!(config.resource_metering.enabled);
        assert!(config.resource_metering.is_active());
        assert_eq!(config.resource_metering.schedule.dimensions.len(), 1);
        assert_eq!(config.resource_metering.schedule.dimensions[0].name, "compute");
        assert!(Arc::ptr_eq(&config.resource_metering.provider, &provider));
    }

    #[test]
    fn into_builder_config_rejects_invalid_or_missing_schedule_when_enabled() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing_path = dir.path().join("missing.json");
        let missing_display = missing_path.display().to_string();
        let missing_args = Args {
            enable_resource_metering: true,
            resource_metering_schedule: Some(missing_path),
            ..Default::default()
        };
        let missing_err = missing_args
            .into_builder_config(Arc::new(NoopMeteringProvider))
            .expect_err("missing schedule file should fail startup conversion");
        assert!(
            missing_err.to_string().contains(&missing_display),
            "error should name the schedule path: {missing_err:#}"
        );

        let invalid_path = dir.path().join("invalid.json");
        let invalid_display = invalid_path.display().to_string();
        std::fs::write(&invalid_path, "{ not valid json").expect("write invalid json");
        let invalid_args = Args {
            enable_resource_metering: true,
            resource_metering_schedule: Some(invalid_path),
            ..Default::default()
        };
        let invalid_err = invalid_args
            .into_builder_config(Arc::new(NoopMeteringProvider))
            .expect_err("invalid schedule JSON should fail startup conversion");
        assert!(
            invalid_err.to_string().contains(&invalid_display),
            "error should name the schedule path: {invalid_err:#}"
        );

        let empty_path = dir.path().join("empty.json");
        let empty_display = empty_path.display().to_string();
        std::fs::write(&empty_path, r#"{"version": 1, "dimensions": []}"#)
            .expect("write empty schedule");
        let empty_args = Args {
            enable_resource_metering: true,
            resource_metering_schedule: Some(empty_path),
            ..Default::default()
        };
        let empty_err = empty_args
            .into_builder_config(Arc::new(NoopMeteringProvider))
            .expect_err("empty schedule dimensions should fail closed when metering is enabled");
        assert!(
            empty_err.to_string().contains(&empty_display),
            "error should name the schedule path: {empty_err:#}"
        );
    }

    #[test]
    fn enable_resource_metering_is_only_switch_and_supports_env() {
        let cmd = CommandParser::command();
        let enable_arg = cmd
            .get_arguments()
            .find(|arg| arg.get_long() == Some("builder.enable-resource-metering"))
            .expect("enable-resource-metering argument should be registered");
        assert_eq!(
            enable_arg.get_env(),
            Some(std::ffi::OsStr::new("BUILDER_ENABLE_RESOURCE_METERING"))
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let schedule_path = dir.path().join("schedule.json");
        std::fs::write(&schedule_path, VALID_RESOURCE_METERING_SCHEDULE_JSON)
            .expect("write schedule");

        let off_args = Args {
            enable_resource_metering: false,
            resource_metering_schedule: Some(schedule_path.clone()),
            ..Default::default()
        };
        let store = off_args.build_metering_store();
        assert!(
            !store.is_enabled(),
            "MeteringStore must stay disabled when --builder.enable-resource-metering is false"
        );
        let config =
            off_args.into_builder_config(Arc::new(store)).expect("conversion should succeed");
        assert!(!config.resource_metering.enabled);
        assert!(!config.resource_metering.is_active());

        let on_args = Args {
            enable_resource_metering: true,
            resource_metering_schedule: Some(schedule_path),
            ..Default::default()
        };
        let on_store = on_args.build_metering_store();
        assert!(on_store.is_enabled());
        let on_config =
            on_args.into_builder_config(Arc::new(on_store)).expect("conversion should succeed");
        assert!(on_config.resource_metering.enabled);
        assert!(on_config.resource_metering.is_active());
    }

    #[test]
    fn live_enabled_without_schedule_configs_boot_with_warning_metric() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();

        let args = Args {
            enable_resource_metering: true,
            resource_metering_schedule: None,
            ..Default::default()
        };
        let store = args.build_metering_store();
        assert!(store.is_enabled());
        let provider: SharedMeteringProvider = Arc::new(store);
        // `base sequencer` performs `into_builder_config` before Reth installs its
        // recorder during launch; record the counter from the post-install startup
        // hook so it is not lost there.
        let config = args
            .into_builder_config(provider)
            .expect("live enabled-without-schedule config must boot without error");
        metrics::with_local_recorder(&recorder, || {
            config.record_startup_metrics();
        });
        assert!(config.resource_metering.enabled);
        assert!(!config.resource_metering.is_active());
        let rendered = handle.render();
        assert!(rendered.contains("base_builder_resource_metering_schedule_missing_total 1"));
    }
}
