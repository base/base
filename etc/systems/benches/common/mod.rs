//! Shared utilities for system benchmark targets.

mod display;
pub use display::BenchDisplay;

mod report;
pub use report::{CycleReport, OperationReport};
