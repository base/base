//! Precompile entry point for the Base transaction 2D nonce manager.

/// Entry point for the Base transaction 2D nonce manager precompile.
///
/// Installed at Cobalt or later via `BaseEvm2Precompiles`.
#[derive(Debug, Default, Clone, Copy)]
pub struct NonceManager;

impl NonceManager {
    /// Precompile identifier reported to the execution engine.
    pub const ID: &'static str = "NonceManager";
}
