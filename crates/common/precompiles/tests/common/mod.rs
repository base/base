//! Shared harness for the B-20 precompile golden test suites.
//!
//! Each binary supplies its fork, concrete types and independent storage pins. It includes
//! the applicable suites directly so the tests retain their names and use those bindings
//! without runtime branching. Only helpers in [`utils`] compile in every binary.
#![allow(dead_code, unreachable_pub)]

mod utils;
pub use utils::*;
