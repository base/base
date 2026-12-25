//! Precompile entry point for the Base transaction context.

/// Entry point for the Base transaction context precompile.
///
/// Installed at Cobalt or later via `BaseEvm2Precompiles`.
#[derive(Debug, Default, Clone, Copy)]
pub struct TxContext;

impl TxContext {
    /// Precompile identifier reported to the execution engine.
    pub const ID: &'static str = "TxContext";
}
