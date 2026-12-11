#![cfg(feature = "exoware")]
//! End-to-end checks of the Exoware archive on short-retention dev nodes.
//!
//! - [`helpers`]: shared dev-node harness builders, test contracts, RPC matrix helpers, and
//!   background exporter fixtures.
//! - [`rpc`]: startup retention checks, local-vs-archive boundaries, transport filtering,
//!   pending-pool short-circuits, and `eth_feeHistory` parity.

mod helpers;
mod rpc;
