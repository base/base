#![cfg(feature = "exoware")]
//! End-to-end checks of the Exoware archive on short-retention dev nodes.
//!
//! - [`helpers`]: shared dev-node harness builders, test contracts, RPC matrix helpers, and
//!   background exporter fixtures.
//! - [`rpc`]: startup retention checks, local-vs-archive boundaries, transport filtering,
//!   pending-pool short-circuits, and `eth_feeHistory` parity.
//! - [`execution`]: historical `eth_call`, `eth_estimateGas`, `eth_createAccessList`,
//!   `eth_callMany`, `eth_simulateV1`, `trace_*`, and `debug_trace*` parity plus failure semantics.
//! - [`backfill`]: offline read-only `archive-backfill` command behavior, resumption, and
//!   verification checks.

mod backfill;
mod execution;
mod helpers;
mod rpc;
