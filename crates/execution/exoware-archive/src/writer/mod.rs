//! Standalone single-writer sidecar and pooled multi-node [`crate::BlockSource`] client.
//!
//! Decouples live archive publication from full nodes so multi-node fleets have one idempotent
//! writer holding `EXOWARE_API_KEY` while full nodes stay strictly read-only (T7/T10 in
//! `EXOWARE_ARCHIVE_THREAT_MODEL.md`):
//!
//! - [`mod@client`]: TLS/ring HTTP/2 [`ExportHttpClient`] enforcing non-loopback `https://`,
//!   credential rejection, redirect disabling, Bearer auth, and streaming response caps.
//! - [`mod@pool`]: [`RemoteBlockSource`] upstream pool management, failure cooldowns, non-blocking
//!   `FuturesUnordered` status/finalized/availability probes, startup chain-identity checks, and
//!   multi-node `--quorum` header agreement.
//! - [`mod@fetch`]: cryptographic batch verification, peer-first failover, automatic
//!   `LimitExceeded` bisection, intra-batch parent-mismatch recovery, and [`crate::BlockSource`]
//!   implementation.
//! - [`mod@runner`]: [`ArchiveWriter`] idempotent sidecar runner and [`ArchiveWriterArgs`] CLI.

use std::time::Duration;

mod client;
pub use client::ExportHttpClient;

mod pool;
pub use pool::{QuorumHeaderProbe, RemoteBlockSource, RemoteBlockSourceOptions, UpstreamNode};

mod fetch;
pub use fetch::ChunkAttempts;

mod runner;
pub use runner::{ArchiveWriter, ArchiveWriterArgs};

/// Default per-request timeout when fetching blocks or status from an upstream full node.
pub const DEFAULT_EXPORT_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Default HTTP/2 connections maintained per upstream full node.
pub const DEFAULT_EXPORT_CONNECTIONS_PER_NODE: usize = 2;

/// Maximum HTTP/2 connections allowed per upstream full node.
pub const MAX_EXPORT_CONNECTIONS_PER_NODE: usize = 16;

/// Default cooldown applied to an upstream full node after a transport, auth, identity, or
/// verification failure before retrying it ahead of healthy peers.
pub const DEFAULT_UPSTREAM_COOLDOWN: Duration = Duration::from_secs(10);

/// Default blocks per segment (`N = 8192`, matching live `base-archive/`).
pub const DEFAULT_WRITER_SEGMENT_BLOCKS: u64 = 8_192;

/// Default balanced HTTP/2 connections from the standalone writer to the Exoware store.
pub const DEFAULT_WRITER_STORE_CONNECTIONS: usize = 4;

/// Default idle poll interval while waiting for the next segment to finalize.
pub const DEFAULT_WRITER_POLL_INTERVAL: Duration = Duration::from_secs(2);
