#![doc = include_str!("../README.md")]

mod core;
pub use core::SharedSeed;

// `foldhash::fast` must be a public module to match the crates.io `foldhash` 0.2.0 API
// imported by `alloy-primitives` and `hashbrown`.
pub mod fast;
