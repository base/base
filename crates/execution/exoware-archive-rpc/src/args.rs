//! `--archive.exoware.*` command-line arguments.

use std::time::Duration;

use alloy_primitives::B256;
use base_exoware_archive::{
    ArchiveConfig, ArchiveError, DEFAULT_CACHE_BYTES, DEFAULT_EXPORT_BATCH_BLOCKS,
    DEFAULT_NAMESPACE, DEFAULT_PREFETCH_BLOCKS, DEFAULT_PREFETCH_BYTES,
    DEFAULT_PRUNE_GRACE_SEGMENTS, DEFAULT_STORE_TIMEOUT, ExowareStore, MAX_BLOCKS_PER_SEGMENT,
    PublisherOptions,
};
use reth_prune_types::{PruneMode, PruneModes, PruneSegment};

use crate::{DEFAULT_SPECULATIVE_PASSES, DEFAULT_SPECULATIVE_READS};

/// Default blocks per segment.
pub const DEFAULT_SEGMENT_BLOCKS: u64 = 8_192;

/// Default `--archive.exoware.call-budget`: the whole budget of one `eth_call` over archived
/// state.
pub const DEFAULT_CALL_BUDGET: Duration = Duration::from_secs(5);

/// Default `--archive.exoware.connections`. One shared connection made small reads queue
/// behind large responses under concurrent load.
pub const DEFAULT_STORE_CONNECTIONS: usize = 8;

/// Default `--archive.exoware.trace-budget`: the whole budget of one trace or block replay over
/// archived state.
pub const DEFAULT_TRACE_BUDGET: Duration = Duration::from_secs(10);

/// Default `--archive.exoware.min-retention-margin`, in blocks. The archive's head trails the
/// node's head by the finality lag plus up to one segment, and the reader falls back to the
/// node's own history at that head, so the node must keep history past it. L1 finality is about
/// two epochs (~13 minutes); 4096 blocks covers that at Base's fastest block time (200 ms) and is
/// generous at 2 s blocks.
pub const DEFAULT_MIN_RETENTION_MARGIN: u64 = 4_096;

/// Exoware archive arguments. Leaving `--archive.exoware.url` unset turns the feature off and
/// leaves the node unchanged. The store API key is read by the SDK from `EXOWARE_API_KEY` only;
/// there is no flag for it.
#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
#[command(next_help_heading = "Exoware archive")]
pub struct ExowareArchiveArgs {
    /// Exoware store URL. Unset disables the archive.
    #[arg(long = "archive.exoware.url", id = "archive_exoware_url", value_name = "URL")]
    pub archive_exoware_url: Option<String>,

    /// Key namespace inside the store (lowercase letters, digits and `-`, ending in `/`).
    #[arg(
        long = "archive.exoware.namespace",
        id = "archive_exoware_namespace",
        default_value = DEFAULT_NAMESPACE,
        value_parser = Self::parse_namespace,
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_namespace: String,

    /// Publish finalized segments from this node.
    #[arg(
        long = "archive.exoware.export",
        id = "archive_exoware_export",
        default_value_t = false,
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_export: bool,

    /// Write the archive config row at startup if it is absent. An existing row must match.
    #[arg(
        long = "archive.exoware.provision",
        id = "archive_exoware_provision",
        default_value_t = false,
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_provision: bool,

    /// Blocks per segment.
    #[arg(
        long = "archive.exoware.segment-blocks",
        id = "archive_exoware_segment_blocks",
        default_value_t = DEFAULT_SEGMENT_BLOCKS,
        value_parser = clap::value_parser!(u64).range(1..=MAX_BLOCKS_PER_SEGMENT),
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_segment_blocks: u64,

    /// First archived block; must be a multiple of the segment size.
    #[arg(
        long = "archive.exoware.start-block",
        id = "archive_exoware_start_block",
        default_value_t = 0,
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_start_block: u64,

    /// Most recent segments to keep; older segments are pruned. Unset keeps everything.
    #[arg(
        long = "archive.exoware.retain-segments",
        id = "archive_exoware_retain_segments",
        value_parser = clap::value_parser!(u64).range(1..),
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_retain_segments: Option<u64>,

    /// Timeout of one store call, and the store budget of one archive read request that is not
    /// an execution (blocks, receipts, logs, state reads).
    #[arg(
        long = "archive.exoware.timeout",
        id = "archive_exoware_timeout",
        default_value = "5s",
        value_parser = humantime::parse_duration,
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_timeout: Duration,

    /// Whole budget of one `eth_call` or `eth_simulateV1` over archived state, from the start
    /// of the request through its conclusion.
    #[arg(
        long = "archive.exoware.call-budget",
        id = "archive_exoware_call_budget",
        default_value = "5s",
        value_parser = humantime::parse_duration,
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_call_budget: Duration,

    /// Whole budget of one `trace_*`, `debug_trace*` or `eth_callMany` execution over archived
    /// state, from the start of the request through its conclusion.
    #[arg(
        long = "archive.exoware.trace-budget",
        id = "archive_exoware_trace_budget",
        default_value = "10s",
        value_parser = humantime::parse_duration,
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_trace_budget: Duration,

    /// Segments kept below the earliest served segment before rows are physically pruned.
    #[arg(
        long = "archive.exoware.prune-grace-segments",
        id = "archive_exoware_prune_grace_segments",
        default_value_t = DEFAULT_PRUNE_GRACE_SEGMENTS,
        value_parser = clap::value_parser!(u64).range(1..),
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_prune_grace_segments: u64,

    /// Blocks the exporter loads, encodes and writes at a time; bounds its block memory.
    #[arg(
        long = "archive.exoware.export-batch-blocks",
        id = "archive_exoware_export_batch_blocks",
        default_value_t = DEFAULT_EXPORT_BATCH_BLOCKS,
        value_parser = clap::value_parser!(u64).range(1..=MAX_BLOCKS_PER_SEGMENT),
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_export_batch_blocks: u64,

    /// Blocks of history the node must keep beyond one segment for the archive to serve it:
    /// startup is refused when account history, storage history, bodies, receipts or the
    /// transaction lookup is pruned fully or at a distance of at most segment blocks plus this
    /// margin (which covers the finality lag of the archive's head).
    #[arg(
        long = "archive.exoware.min-retention-margin",
        id = "archive_exoware_min_retention_margin",
        default_value_t = DEFAULT_MIN_RETENTION_MARGIN,
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_min_retention_margin: u64,

    /// Bytes of changesets one execution over archived state prefetches for the blocks right
    /// after its base block; 0 reads every key of an execution by the point path, without the
    /// reader cache.
    #[arg(
        long = "archive.exoware.prefetch-bytes",
        id = "archive_exoware_prefetch_bytes",
        default_value_t = DEFAULT_PREFETCH_BYTES,
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_prefetch_bytes: usize,

    /// Blocks after an execution's base block whose changesets it prefetches, within
    /// `--archive.exoware.prefetch-bytes`. A key changed in them is answered from the window;
    /// any other takes a state-history lookup.
    #[arg(
        long = "archive.exoware.prefetch-blocks",
        id = "archive_exoware_prefetch_blocks",
        default_value_t = DEFAULT_PREFETCH_BLOCKS,
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_prefetch_blocks: u64,

    /// Most speculative passes of one execution over archived state, which start its store
    /// reads ahead of it; 0 runs none, so every read waits for the one before it. Passes also
    /// read some keys the execution never reads.
    #[arg(
        long = "archive.exoware.speculative-passes",
        id = "archive_exoware_speculative_passes",
        default_value_t = DEFAULT_SPECULATIVE_PASSES,
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_speculative_passes: usize,

    /// Most speculative store reads in flight across the whole node, which bounds the extra
    /// store load of speculative passes. Further speculative reads wait; the reads
    /// executions wait on are never held back. 0 starts none.
    #[arg(
        long = "archive.exoware.speculative-reads",
        id = "archive_exoware_speculative_reads",
        default_value_t = DEFAULT_SPECULATIVE_READS,
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_speculative_reads: usize,

    /// Bytes of the reader's cache shared by every request: decoded changeset rows, state
    /// postings, verified header hashes, verified blocks and hash locators, all of immutable
    /// published segments; 0 turns it off.
    #[arg(
        long = "archive.exoware.cache-bytes",
        id = "archive_exoware_cache_bytes",
        default_value_t = DEFAULT_CACHE_BYTES,
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_cache_bytes: usize,

    /// Independent HTTP/2 connections to the store, each request sent on the least busy one;
    /// 0 keeps the store client's default transport. Above 0 the store must speak HTTP/2.
    #[arg(
        long = "archive.exoware.connections",
        id = "archive_exoware_connections",
        default_value_t = DEFAULT_STORE_CONNECTIONS,
        requires = "archive_exoware_url"
    )]
    pub archive_exoware_connections: usize,
}

impl Default for ExowareArchiveArgs {
    fn default() -> Self {
        Self {
            archive_exoware_url: None,
            archive_exoware_namespace: DEFAULT_NAMESPACE.to_string(),
            archive_exoware_export: false,
            archive_exoware_provision: false,
            archive_exoware_segment_blocks: DEFAULT_SEGMENT_BLOCKS,
            archive_exoware_start_block: 0,
            archive_exoware_retain_segments: None,
            archive_exoware_timeout: DEFAULT_STORE_TIMEOUT,
            archive_exoware_call_budget: DEFAULT_CALL_BUDGET,
            archive_exoware_trace_budget: DEFAULT_TRACE_BUDGET,
            archive_exoware_prune_grace_segments: DEFAULT_PRUNE_GRACE_SEGMENTS,
            archive_exoware_export_batch_blocks: DEFAULT_EXPORT_BATCH_BLOCKS,
            archive_exoware_min_retention_margin: DEFAULT_MIN_RETENTION_MARGIN,
            archive_exoware_prefetch_bytes: DEFAULT_PREFETCH_BYTES,
            archive_exoware_prefetch_blocks: DEFAULT_PREFETCH_BLOCKS,
            archive_exoware_speculative_passes: DEFAULT_SPECULATIVE_PASSES,
            archive_exoware_speculative_reads: DEFAULT_SPECULATIVE_READS,
            archive_exoware_cache_bytes: DEFAULT_CACHE_BYTES,
            archive_exoware_connections: DEFAULT_STORE_CONNECTIONS,
        }
    }
}

impl ExowareArchiveArgs {
    /// Parses `--archive.exoware.namespace` with the store's own rule, so an invalid namespace
    /// is refused at parse time rather than when the node opens the store.
    pub fn parse_namespace(namespace: &str) -> Result<String, ArchiveError> {
        ExowareStore::validate_namespace(namespace)?;
        Ok(namespace.to_string())
    }

    /// Whether the archive is configured.
    pub const fn enabled(&self) -> bool {
        self.archive_exoware_url.is_some()
    }

    /// The archive config these arguments describe for the node's chain. The start block must
    /// be segment-aligned.
    pub fn archive_config(
        &self,
        chain_id: u64,
        genesis_hash: B256,
    ) -> Result<ArchiveConfig, ArchiveError> {
        let blocks = self.archive_exoware_segment_blocks;
        if blocks == 0 || !self.archive_exoware_start_block.is_multiple_of(blocks) {
            return Err(ArchiveError::InvalidConfig {
                reason: format!(
                    "--archive.exoware.start-block {} is not a multiple of --archive.exoware.segment-blocks {blocks}",
                    self.archive_exoware_start_block
                ),
            });
        }
        ArchiveConfig::new(
            chain_id,
            genesis_hash,
            blocks,
            self.archive_exoware_start_block / blocks,
            self.archive_exoware_retain_segments,
        )
    }

    /// Refuses a node whose retention the archive cannot cover. The reader serves blocks up to
    /// the archive's head `H` and reads keys unchanged since then from the node's own history at
    /// `H`, so the node must keep account history, storage history, bodies, receipts and the
    /// transaction lookup from `H` on. Full pruning is refused for each of them.
    ///
    /// An exporting node holds its pruner at `H` (it reports `H` as its finished `ExEx`
    /// height), so it only needs a prune distance that keeps `H` itself: above 0 and at least
    /// reth's effective minimum for the segment, `minimum_distance` (`--prune.minimum-distance`)
    /// when set, else the segment's built-in minimum. A contract-log receipts filter is refused
    /// there, since the exporter needs every receipt.
    ///
    /// A reader-only node has no such hold: it assumes an exporter keeps `H` within the finality
    /// lag plus one segment of the head, so each segment must be unpruned, pruned before a fixed
    /// block, or kept for more than segment blocks plus `--archive.exoware.min-retention-margin`.
    pub fn validate_retention(
        &self,
        modes: &PruneModes,
        minimum_distance: Option<u64>,
    ) -> Result<(), ArchiveError> {
        let segments = [
            (PruneSegment::AccountHistory, modes.account_history),
            (PruneSegment::StorageHistory, modes.storage_history),
            (PruneSegment::Bodies, modes.bodies_history),
            (PruneSegment::Receipts, modes.receipts),
            (PruneSegment::TransactionLookup, modes.transaction_lookup),
        ];
        if self.archive_exoware_export {
            if !modes.receipts_log_filter.is_empty() {
                return Err(ArchiveError::InvalidConfig {
                    reason: "receipts are pruned by a contract-log filter \
                             (--prune.receiptslogfilter); an exporting node needs every receipt"
                        .to_string(),
                });
            }
            for (segment, mode) in segments {
                let minimum = minimum_distance.unwrap_or_else(|| segment.min_blocks()).max(1);
                let kept = match mode {
                    Some(PruneMode::Full) => "fully pruned".to_string(),
                    Some(PruneMode::Distance(distance)) if distance < minimum => {
                        format!("kept for {distance} blocks")
                    }
                    None | Some(PruneMode::Before(_) | PruneMode::Distance(_)) => continue,
                };
                return Err(ArchiveError::InvalidConfig {
                    reason: format!(
                        "{segment} is {kept}; an exporting node holds pruning at the highest \
                         archived block and needs a prune distance of at least {minimum} blocks \
                         (above 0 and reth's effective minimum for {segment}) to keep that block"
                    ),
                });
            }
            return Ok(());
        }
        let required = self
            .archive_exoware_segment_blocks
            .saturating_add(self.archive_exoware_min_retention_margin);
        for (segment, mode) in segments {
            let kept = match mode {
                Some(PruneMode::Full) => "fully pruned".to_string(),
                Some(PruneMode::Distance(distance)) if distance <= required => {
                    format!("kept for {distance} blocks")
                }
                None | Some(PruneMode::Before(_) | PruneMode::Distance(_)) => continue,
            };
            return Err(ArchiveError::InvalidConfig {
                reason: format!(
                    "{segment} is {kept}; a reader-only node needs more than {required} blocks \
                     (--archive.exoware.segment-blocks {} + --archive.exoware.min-retention-margin {}), \
                     assuming an exporter keeps the archive within that many blocks of the head",
                    self.archive_exoware_segment_blocks, self.archive_exoware_min_retention_margin
                ),
            });
        }
        Ok(())
    }

    /// Publisher tuning from these arguments.
    pub fn publisher_options(&self) -> PublisherOptions {
        PublisherOptions {
            prune_grace_segments: self.archive_exoware_prune_grace_segments,
            export_batch_blocks: self.archive_exoware_export_batch_blocks,
            ..PublisherOptions::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Debug, Parser)]
    struct CommandParser {
        #[command(flatten)]
        args: ExowareArchiveArgs,
    }

    /// Parses `flags` after a program name.
    fn parse(flags: &[&str]) -> Result<ExowareArchiveArgs, clap::Error> {
        CommandParser::try_parse_from(["reth"].iter().chain(flags).copied()).map(|c| c.args)
    }

    /// No flags is the disabled default; every flag parses into its field.
    #[test]
    fn flags_parse_into_their_fields() {
        let off = parse(&[]).expect("no flags parse");
        assert_eq!(off, ExowareArchiveArgs::default(), "no flags is the default");
        assert!(!off.enabled(), "unset url disables the archive");

        let args = parse(&[
            "--archive.exoware.url",
            "http://127.0.0.1:9000",
            "--archive.exoware.namespace",
            "mainnet-archive/",
            "--archive.exoware.export",
            "--archive.exoware.provision",
            "--archive.exoware.segment-blocks",
            "64",
            "--archive.exoware.start-block",
            "128",
            "--archive.exoware.retain-segments",
            "10",
            "--archive.exoware.timeout",
            "750ms",
            "--archive.exoware.call-budget",
            "3s",
            "--archive.exoware.trace-budget",
            "20s",
            "--archive.exoware.prune-grace-segments",
            "3",
            "--archive.exoware.export-batch-blocks",
            "32",
            "--archive.exoware.min-retention-margin",
            "40",
            "--archive.exoware.prefetch-bytes",
            "1024",
            "--archive.exoware.prefetch-blocks",
            "32",
            "--archive.exoware.speculative-passes",
            "2",
            "--archive.exoware.speculative-reads",
            "8",
            "--archive.exoware.cache-bytes",
            "2048",
            "--archive.exoware.connections",
            "2",
        ])
        .expect("all flags parse");
        assert_eq!(
            args,
            ExowareArchiveArgs {
                archive_exoware_url: Some("http://127.0.0.1:9000".to_string()),
                archive_exoware_namespace: "mainnet-archive/".to_string(),
                archive_exoware_export: true,
                archive_exoware_provision: true,
                archive_exoware_segment_blocks: 64,
                archive_exoware_start_block: 128,
                archive_exoware_retain_segments: Some(10),
                archive_exoware_timeout: Duration::from_millis(750),
                archive_exoware_call_budget: Duration::from_secs(3),
                archive_exoware_trace_budget: Duration::from_secs(20),
                archive_exoware_prune_grace_segments: 3,
                archive_exoware_export_batch_blocks: 32,
                archive_exoware_min_retention_margin: 40,
                archive_exoware_prefetch_bytes: 1024,
                archive_exoware_prefetch_blocks: 32,
                archive_exoware_speculative_passes: 2,
                archive_exoware_speculative_reads: 8,
                archive_exoware_cache_bytes: 2048,
                archive_exoware_connections: 2,
            },
            "every flag lands in its field"
        );
        let config = args.archive_config(8453, B256::repeat_byte(1)).expect("aligned config");
        assert_eq!(config.start_segment, 2, "start block 128 is segment 2 of 64 blocks");
        assert_eq!(config.retain_segments, Some(10), "retention carried over");
        assert_eq!(args.publisher_options().prune_grace_segments, 3, "grace carried over");
        assert_eq!(args.publisher_options().export_batch_blocks, 32, "export batch carried over");
        assert_eq!(
            off.archive_exoware_export_batch_blocks, 256,
            "export batch defaults to 256 blocks"
        );
        assert_eq!(
            off.archive_exoware_min_retention_margin, 4_096,
            "the retention margin defaults to 4096 blocks"
        );
        assert_eq!(off.archive_exoware_connections, 8, "eight store connections by default");
        assert_eq!(
            off.archive_exoware_prefetch_bytes,
            4 * 1024 * 1024,
            "the prefetch budget defaults to 4 MiB"
        );
        assert_eq!(
            (
                off.archive_exoware_timeout,
                off.archive_exoware_call_budget,
                off.archive_exoware_trace_budget,
                off.archive_exoware_cache_bytes
            ),
            (
                Duration::from_secs(5),
                Duration::from_secs(5),
                Duration::from_secs(10),
                256 * 1024 * 1024
            ),
            "store calls 5 s, calls 5 s, traces 10 s, a 256 MiB cache"
        );
    }

    /// Retention the archive covers is accepted: unpruned, pruned before a fixed block, or kept
    /// for more than segment blocks plus the margin. Each of the five segments is refused when
    /// fully pruned or kept for at most that many blocks, with the segment and numbers named.
    #[test]
    fn retention_shorter_than_the_archive_lag_is_refused() {
        let args = ExowareArchiveArgs {
            archive_exoware_url: Some("http://x".into()),
            archive_exoware_segment_blocks: 8,
            archive_exoware_min_retention_margin: 32,
            ..ExowareArchiveArgs::default()
        };
        assert!(
            args.validate_retention(&PruneModes::default(), None).is_ok(),
            "unpruned is accepted"
        );
        let kept = |mode| PruneModes {
            account_history: Some(mode),
            storage_history: Some(mode),
            bodies_history: Some(mode),
            receipts: Some(mode),
            transaction_lookup: Some(mode),
            ..PruneModes::default()
        };
        assert!(
            args.validate_retention(&kept(PruneMode::Distance(41)), None).is_ok(),
            "41 > 8 + 32"
        );
        assert!(
            args.validate_retention(&kept(PruneMode::Before(5)), None).is_ok(),
            "pruning before a fixed block is accepted"
        );
        let reason = |segment: &str, kept: &str| {
            format!(
                "invalid archive config: {segment} is {kept}; a reader-only node needs more than 40 \
                 blocks (--archive.exoware.segment-blocks 8 + --archive.exoware.min-retention-margin \
                 32), assuming an exporter keeps the archive within that many blocks of the head"
            )
        };
        /// Sets one prune segment's mode.
        type SetMode = fn(&mut PruneModes, PruneMode);
        let set: [(&str, SetMode); 5] = [
            ("AccountHistory", |m, v| m.account_history = Some(v)),
            ("StorageHistory", |m, v| m.storage_history = Some(v)),
            ("Bodies", |m, v| m.bodies_history = Some(v)),
            ("Receipts", |m, v| m.receipts = Some(v)),
            ("TransactionLookup", |m, v| m.transaction_lookup = Some(v)),
        ];
        for (segment, apply) in set {
            for (mode, kept) in [
                (PruneMode::Distance(40), "kept for 40 blocks"),
                (PruneMode::Distance(3), "kept for 3 blocks"),
                (PruneMode::Full, "fully pruned"),
            ] {
                let mut modes = PruneModes::default();
                apply(&mut modes, mode);
                let err = args.validate_retention(&modes, None).expect_err("short retention");
                assert_eq!(err.to_string(), reason(segment, kept), "{segment} {mode:?} is refused");
            }
        }
    }

    /// An exporting node holds pruning at the archive's head, so the segment-plus-margin rule
    /// does not apply: any distance of at least reth's effective minimum (and above 0) is
    /// accepted. Full pruning of each of the five segments, a distance below that minimum, a
    /// zero distance under a zero override and a contract-log receipts filter are refused with
    /// the rule named.
    #[test]
    fn exporting_node_needs_only_reth_minimum_distance() {
        let args = ExowareArchiveArgs {
            archive_exoware_url: Some("http://x".into()),
            archive_exoware_export: true,
            archive_exoware_segment_blocks: 8,
            archive_exoware_min_retention_margin: 32,
            ..ExowareArchiveArgs::default()
        };
        let kept = |mode| PruneModes {
            account_history: Some(mode),
            storage_history: Some(mode),
            bodies_history: Some(mode),
            receipts: Some(mode),
            transaction_lookup: Some(mode),
            ..PruneModes::default()
        };
        assert!(args.validate_retention(&PruneModes::default(), None).is_ok(), "unpruned");
        assert!(
            args.validate_retention(&kept(PruneMode::Distance(10)), Some(10)).is_ok(),
            "10 blocks under a 10-block override is accepted though 10 <= 8 + 32"
        );
        assert!(
            args.validate_retention(&kept(PruneMode::Before(5)), None).is_ok(),
            "pruning before a fixed block is accepted"
        );
        let reason = |segment: &str, kept: &str, minimum: u64| {
            format!(
                "invalid archive config: {segment} is {kept}; an exporting node holds pruning at \
                 the highest archived block and needs a prune distance of at least {minimum} \
                 blocks (above 0 and reth's effective minimum for {segment}) to keep that block"
            )
        };
        /// Sets one prune segment's mode.
        type SetMode = fn(&mut PruneModes, PruneMode);
        let set: [(&str, SetMode, u64); 5] = [
            ("AccountHistory", |m, v| m.account_history = Some(v), 10_064),
            ("StorageHistory", |m, v| m.storage_history = Some(v), 10_064),
            ("Bodies", |m, v| m.bodies_history = Some(v), 64),
            ("Receipts", |m, v| m.receipts = Some(v), 64),
            ("TransactionLookup", |m, v| m.transaction_lookup = Some(v), 1),
        ];
        for (segment, apply, minimum) in set {
            let mut modes = PruneModes::default();
            apply(&mut modes, PruneMode::Full);
            let err = args.validate_retention(&modes, None).expect_err("full pruning");
            assert_eq!(
                err.to_string(),
                reason(segment, "fully pruned", minimum),
                "{segment} Full is refused"
            );
            let mut modes = PruneModes::default();
            apply(&mut modes, PruneMode::Distance(minimum - 1));
            let err = args.validate_retention(&modes, None).expect_err("below the minimum");
            assert_eq!(
                err.to_string(),
                reason(segment, &format!("kept for {} blocks", minimum - 1), minimum),
                "{segment} below reth's minimum is refused"
            );
            let mut modes = PruneModes::default();
            apply(&mut modes, PruneMode::Distance(minimum));
            assert!(
                args.validate_retention(&modes, None).is_ok(),
                "{segment} at reth's minimum is accepted"
            );
            let mut modes = PruneModes::default();
            apply(&mut modes, PruneMode::Distance(0));
            let err = args.validate_retention(&modes, Some(0)).expect_err("zero distance");
            assert_eq!(
                err.to_string(),
                reason(segment, "kept for 0 blocks", 1),
                "{segment} at distance 0 is refused even under a zero override"
            );
        }
        let modes = PruneModes {
            receipts_log_filter: reth_prune_types::ReceiptsLogPruneConfig(
                [(alloy_primitives::Address::ZERO, PruneMode::Distance(100_000))].into(),
            ),
            ..Default::default()
        };
        let err = args.validate_retention(&modes, None).expect_err("log filter");
        assert_eq!(
            err.to_string(),
            "invalid archive config: receipts are pruned by a contract-log filter \
             (--prune.receiptslogfilter); an exporting node needs every receipt",
            "a contract-log receipts filter is refused"
        );
        let reader = ExowareArchiveArgs { archive_exoware_export: false, ..args };
        assert!(
            reader.validate_retention(&modes, None).is_ok(),
            "a reader-only node keeps accepting a contract-log filter"
        );
    }

    /// A namespace the store would refuse is refused at parse time with the store's rule, and a
    /// valid one parses unchanged.
    #[test]
    fn invalid_namespace_is_refused_at_parse_time() {
        let err = parse(&[
            "--archive.exoware.url",
            "http://x",
            "--archive.exoware.namespace",
            "pr6735-run2",
        ])
        .expect_err("a namespace without the trailing slash");
        assert_eq!(
            err.kind(),
            clap::error::ErrorKind::ValueValidation,
            "refused as invalid: {err}"
        );
        assert!(
            err.to_string().contains("namespace \"pr6735-run2\" must match ^[a-z0-9-]+/$"),
            "the error states the rule: {err}"
        );
        let ok = parse(&[
            "--archive.exoware.url",
            "http://x",
            "--archive.exoware.namespace",
            "pr6735-run2/",
        ])
        .expect("a valid namespace parses");
        assert_eq!(ok.archive_exoware_namespace, "pr6735-run2/", "the namespace is kept as given");
    }

    /// Out-of-range values, options without a url, an unaligned start and the removed audit
    /// flag are refused.
    #[test]
    fn invalid_flags_are_refused() {
        use clap::error::ErrorKind::{MissingRequiredArgument, UnknownArgument, ValueValidation};
        let url = ["--archive.exoware.url", "http://x"];
        for (flags, kind, why) in [
            (vec!["--archive.exoware.export"], MissingRequiredArgument, "export without a url"),
            (
                vec!["--archive.exoware.provision"],
                MissingRequiredArgument,
                "provision without a url",
            ),
            (
                vec![url[0], url[1], "--archive.exoware.segment-blocks", "0"],
                ValueValidation,
                "zero segment size",
            ),
            (
                vec![url[0], url[1], "--archive.exoware.segment-blocks", "65537"],
                ValueValidation,
                "segment above 65536",
            ),
            (
                vec![url[0], url[1], "--archive.exoware.prune-grace-segments", "0"],
                ValueValidation,
                "zero grace",
            ),
            (
                vec![url[0], url[1], "--archive.exoware.export-batch-blocks", "0"],
                ValueValidation,
                "zero export batch",
            ),
            (
                vec!["--archive.exoware.export-batch-blocks", "8"],
                MissingRequiredArgument,
                "export batch without a url",
            ),
            (
                vec!["--archive.exoware.min-retention-margin", "8"],
                MissingRequiredArgument,
                "retention margin without a url",
            ),
            (
                vec![url[0], url[1], "--archive.exoware.retain-segments", "0"],
                ValueValidation,
                "zero retention",
            ),
            (
                vec![url[0], url[1], "--archive.exoware.audit-interval", "1m"],
                UnknownArgument,
                "audit interval was dropped",
            ),
            (
                vec![url[0], url[1], "--archive.exoware.api-key", "k"],
                UnknownArgument,
                "no api key flag",
            ),
        ] {
            let err = parse(&flags).expect_err(why);
            assert_eq!(err.kind(), kind, "{why} is refused as {kind:?}: {err}");
        }
        let unaligned = parse(&[
            url[0],
            url[1],
            "--archive.exoware.segment-blocks",
            "64",
            "--archive.exoware.start-block",
            "100",
        ])
        .expect("parses");
        let err = unaligned.archive_config(1, B256::ZERO).expect_err("unaligned start");
        assert_eq!(
            err.to_string(),
            "invalid archive config: --archive.exoware.start-block 100 is not a multiple of \
             --archive.exoware.segment-blocks 64",
            "unaligned start is an invalid config"
        );
    }
}
