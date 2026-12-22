//! Builder Configuration

use core::time::Duration;
use std::sync::Arc;

use base_execution_payload_builder::config::{BaseBuilderConfig, BaseDAConfig, GasLimitConfig};
pub use base_execution_payload_builder::{
    DEFAULT_BREAKER_COOLOFF_BUILDS, DEFAULT_BREAKER_FAILURES,
    DEFAULT_DEADLINE_CHECK_INTERVAL_STEPS, DEFAULT_DEADLINE_MIN_GAS_LIMIT,
    DEFAULT_LOOKAHEAD_DEADLINE_MS, DEFAULT_MAX_DROPS_PER_BUILD, DEFAULT_MAX_STUCK_WORKERS,
    DEFAULT_PREDICATE_BUCKET_ORDERED_THRESHOLD, DEFAULT_QUEUE_CAPACITY, DEFAULT_STUCK_GRACE_MS,
    LookaheadConfig, LookaheadConfigError, LookaheadMode, LookaheadRuntime,
};

use crate::{
    BuilderMetrics, NoopMeteringProvider, RejectionCache, ResourceMeteringConfig,
    SharedMeteringProvider,
};

/// Configuration values for the Base block builder.
#[derive(Clone)]
pub struct BuilderConfig {
    /// Data Availability configuration for the payload builder.
    /// Defines constraints for the maximum size of data availability transactions.
    pub da_config: BaseDAConfig,

    /// Gas limit configuration for the payload builder
    pub gas_limit_config: GasLimitConfig,

    /// Maximum cumulative uncompressed (EIP-2718 encoded) block size in bytes, if any.
    pub max_uncompressed_block_size: Option<u64>,

    /// Hard cutoff on cumulative validity-transaction work per payload build: pulling validity
    /// candidates from the pool, evaluating and parking them, and waking them at build start and
    /// after a commit. Once the work done reaches the cutoff, the build considers no more
    /// validity-gated transactions; they wait for a later build. This is the guardrail backing the
    /// `base_builder_predicate_eval_duration_per_block` metric's P99 SLO.
    pub predicate_eval_hard_cutoff: Duration,

    /// Number of parked predicates that converts one state bucket to ordered wakeups.
    pub predicate_bucket_ordered_threshold: usize,

    /// Resource metering provider
    pub metering_provider: SharedMeteringProvider,
    /// Resource-unit metering used to throttle transactions in the native
    /// payload builder.
    pub resource_metering: ResourceMeteringConfig,

    /// Cache of permanently rejected transaction hashes, shared across blocks.
    /// Transactions in this cache are skipped by the iterator without re-evaluation.
    pub rejection_cache: RejectionCache,

    /// Whether to drop Base transactions whose captured payer and expiry
    /// predicates are positively stale before executing them.
    pub manifest_precheck_enabled: bool,

    /// Whether to record per-call state fetch latency for the build loop.
    ///
    /// Wraps the builder's state provider so account, storage, and code reads are timed and
    /// reported under `sync.state_provider` with a `builder` source label, separating build-loop
    /// IO from the engine's validation-path IO. Adds overhead to every state read, so this is
    /// driven by reth's `--engine.state-provider-metrics` and stays off by default.
    pub state_provider_metrics: bool,

    /// Optional lookahead execution configuration. `None` or [`LookaheadMode::Off`] keeps the
    /// direct build path unchanged.
    pub lookahead: Option<LookaheadConfig>,
}

impl BuilderConfig {
    /// Native payload builder settings derived from this configuration.
    ///
    /// The rejection cache and metering provider are shared by reference so the build loop and
    /// the `meterBundle` and `insertValidatedTransaction` RPC paths observe the same state.
    ///
    /// Fails when the lookahead configuration is invalid.
    pub fn payload_builder_config(&self) -> Result<BaseBuilderConfig, LookaheadConfigError> {
        Ok(BaseBuilderConfig {
            da_config: self.da_config.clone(),
            gas_limit_config: self.gas_limit_config.clone(),
            max_uncompressed_block_size: self.max_uncompressed_block_size,
            manifest_precheck_enabled: self.manifest_precheck_enabled,
            predicate_eval_hard_cutoff: self.predicate_eval_hard_cutoff,
            predicate_bucket_ordered_threshold: self.predicate_bucket_ordered_threshold,
            resource_metering: self.resource_metering.clone(),
            rejection_cache: self.rejection_cache.clone(),
            state_provider_metrics: self.state_provider_metrics,
            lookahead: self
                .lookahead
                .filter(LookaheadConfig::is_enabled)
                .map(LookaheadRuntime::new)
                .transpose()?
                .map(Arc::new),
        })
    }

    /// Records startup resource-metering configuration metrics once the node's
    /// Prometheus recorder is installed.
    pub fn record_startup_metrics(&self) {
        if self.resource_metering.enabled && self.resource_metering.schedule.is_empty() {
            BuilderMetrics::resource_metering_schedule_missing_total().increment(1);
        }
    }
}

impl core::fmt::Debug for BuilderConfig {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Config")
            .field("da_config", &self.da_config)
            .field("gas_limit_config", &self.gas_limit_config)
            .field("max_uncompressed_block_size", &self.max_uncompressed_block_size)
            .field("predicate_eval_hard_cutoff", &self.predicate_eval_hard_cutoff)
            .field("predicate_bucket_ordered_threshold", &self.predicate_bucket_ordered_threshold)
            .field("metering_provider", &self.metering_provider)
            .field("resource_metering", &self.resource_metering)
            .field("rejection_cache_size", &self.rejection_cache.entry_count())
            .field("manifest_precheck_enabled", &self.manifest_precheck_enabled)
            .field("state_provider_metrics", &self.state_provider_metrics)
            .field("lookahead", &self.lookahead)
            .finish()
    }
}

impl Default for BuilderConfig {
    fn default() -> Self {
        let metering_provider: SharedMeteringProvider = Arc::new(NoopMeteringProvider);
        Self {
            da_config: BaseDAConfig::default(),
            gas_limit_config: GasLimitConfig::default(),
            max_uncompressed_block_size: None,
            predicate_eval_hard_cutoff: Duration::from_millis(10),
            predicate_bucket_ordered_threshold: DEFAULT_PREDICATE_BUCKET_ORDERED_THRESHOLD,
            metering_provider: Arc::clone(&metering_provider),
            resource_metering: ResourceMeteringConfig {
                provider: metering_provider,
                ..ResourceMeteringConfig::default()
            },
            rejection_cache: RejectionCache::default(),
            manifest_precheck_enabled: true,
            state_provider_metrics: false,
            lookahead: None,
        }
    }
}

#[cfg(any(test, feature = "test-utils"))]
impl BuilderConfig {
    /// Creates a new [`BuilderConfig`] suitable for testing.
    pub fn for_tests() -> Self {
        Self::default()
    }

    /// Toggles the Base transaction manifest precheck.
    #[must_use]
    pub const fn with_manifest_precheck_enabled(mut self, enabled: bool) -> Self {
        self.manifest_precheck_enabled = enabled;
        self
    }

    /// Sets the validity-predicate work hard cutoff in milliseconds.
    #[must_use]
    pub const fn with_predicate_eval_hard_cutoff_ms(mut self, ms: u64) -> Self {
        self.predicate_eval_hard_cutoff = Duration::from_millis(ms);
        self
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::TxHash;
    use base_execution_payload_builder::ResourceMeteringSchedule;

    use super::*;

    #[test]
    fn payload_builder_config_rejects_invalid_lookahead() {
        for (lookahead, expected) in [
            (
                LookaheadConfig {
                    mode: LookaheadMode::Enforce,
                    max_drops_per_build: 0,
                    ..LookaheadConfig::default()
                },
                LookaheadConfigError::ZeroMaxDropsPerBuild,
            ),
            (
                LookaheadConfig {
                    mode: LookaheadMode::Observe,
                    queue_capacity: 0,
                    ..LookaheadConfig::default()
                },
                LookaheadConfigError::ZeroQueueCapacity,
            ),
        ] {
            let config = BuilderConfig { lookahead: Some(lookahead), ..Default::default() };
            assert_eq!(config.payload_builder_config().unwrap_err(), expected);
        }
    }

    #[test]
    fn payload_builder_config_shares_metering_provider_and_rejection_cache() {
        let builder_config = BuilderConfig::default();
        let hash = TxHash::repeat_byte(0x11);
        builder_config.rejection_cache.insert(hash);
        let provider = Arc::clone(&builder_config.metering_provider);

        let native = builder_config.payload_builder_config().expect("valid config");
        assert!(native.rejection_cache.contains_key(&hash));
        assert!(!native.resource_metering.enabled);
        assert!(native.resource_metering.schedule.is_empty());
        assert!(!native.resource_metering.is_active());
        assert!(Arc::ptr_eq(&native.resource_metering.provider, &provider));
    }

    #[test]
    fn payload_builder_config_propagates_resource_metering_schedule() {
        let schedule = ResourceMeteringSchedule::from_json(
            r#"{
                "version": 1,
                "dimensions": [{
                    "name": "compute",
                    "blockLimit": 1000,
                    "transactionLimit": 500,
                    "baseGasWeight": 1,
                    "operations": [{"name": "SSTORE", "gasUsedWeight": 2, "countCost": 10}],
                    "dryRun": true
                }]
            }"#,
        )
        .expect("valid schedule");

        let mut builder_config = BuilderConfig::default();
        let provider = Arc::clone(&builder_config.metering_provider);
        builder_config.resource_metering = ResourceMeteringConfig {
            enabled: true,
            schedule: Arc::new(schedule),
            provider: Arc::clone(&provider),
        };

        let native = builder_config.payload_builder_config().expect("valid config");
        assert!(native.resource_metering.enabled);
        assert!(native.resource_metering.is_active());
        assert_eq!(native.resource_metering.schedule.dimensions.len(), 1);
        assert_eq!(native.resource_metering.schedule.dimensions[0].name, "compute");
        assert!(Arc::ptr_eq(&native.resource_metering.provider, &provider));
    }
}
