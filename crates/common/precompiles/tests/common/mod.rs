//! Shared harness for the B-20 precompile golden test suites.
//!
//! The golden integration tests (`b20_token_golden`, `b20_factory_v1_golden` and
//! `b20_policy_v{1,2,3}_golden`) each compile this module independently, so not every binary
//! uses every item. The fixtures and helpers live in [`utils`]; this module only re-exports
//! them. The three Policy golden binaries share their cases through [`policy`].
#![allow(dead_code, unreachable_pub)]

pub mod policy;

mod utils;
pub use utils::*;
