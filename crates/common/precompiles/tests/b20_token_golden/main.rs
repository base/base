//! Golden tests pinning B-20 Stablecoin and Asset precompile behavior at each fork.
//!
//! Each version module supplies its fork, token metadata and pinned storage roots, and declares
//! its cases as plain `#[test]` functions that call the shared [`token::Suite`] methods.
//!
//! Dispatch uses production storage features: Legacy at Beryl, Cobalt at both Cobalt and
//! Denim. Clearing the tail of a shrinking dynamic value can therefore change the root.
//! After an intentional change, run `BLESS_GOLDEN=1 cargo test -p base-common-precompiles
//! --features test-utils --test b20_token_golden <module> -- --nocapture` with the affected
//! version module, such as `stablecoin_v3`. Review the printed `GOLDEN_ROOT` values before
//! updating its pins.

#[path = "../common/mod.rs"]
mod common;

mod asset;
mod asset_v1;
mod asset_v2;
mod asset_v3;
mod coverage;
mod stablecoin;
mod stablecoin_v1;
mod stablecoin_v2;
mod stablecoin_v3;
mod token;
