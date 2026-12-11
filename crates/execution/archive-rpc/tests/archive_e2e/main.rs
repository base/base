#![cfg(feature = "exoware")]
//! End-to-end checks of the Exoware archive on short-retention dev nodes.
//!
//! - [`helpers`]: shared dev-node harness builders, test contracts, RPC matrix helpers, and
//!   background exporter fixtures.
//! - [`rpc`]: startup retention checks, local-vs-archive boundaries, transport filtering,
//!   pending-pool short-circuits, and `eth_feeHistory` parity.
//! - [`execution`]: full/asymmetric pruning JSON parity, forged locator rejection, mid-execution
//!   corruption and archive-prune race refusals, and unpruned zero-store-read verification.
//! - [`backfill`]: offline read-only datadir backfill, resume/verify parity, and interior gap
//!   refusal.
//! - [`writer`]: node `--archive.export-server.listen` serving the standalone `ArchiveWriter`
//!   sidecar concurrently with direct in-node archive reads.

mod backfill;
mod execution;
mod helpers;
mod rpc;
mod writer;
