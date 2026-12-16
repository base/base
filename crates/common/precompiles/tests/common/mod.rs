//! Shared harness for the B-20 precompile golden test suites.
//!
//! Each binary supplies its own fork and pinned roots. The test registrations call typed
//! suite methods so every binary keeps its original top-level test names. Each binary
//! compiles this module independently and only uses the helpers for its variant.
//!
//! Dispatch uses production storage features: Legacy at Beryl, Cobalt at both Cobalt and
//! Denim. Clearing the tail of a shrinking dynamic value can therefore change the root.
//! After an intentional change, run `BLESS_GOLDEN=1 cargo test -p base-common-precompiles
//! --features test-utils --test b20_asset_v1_golden -- --nocapture` with the affected
//! binary name. Review the printed `GOLDEN_ROOT` values before updating its pins.
#![allow(dead_code, unreachable_pub)]

pub mod asset;
mod coverage;
pub mod policy;
mod registrations;
pub mod stablecoin;
pub mod token;

mod utils;
pub use utils::*;
