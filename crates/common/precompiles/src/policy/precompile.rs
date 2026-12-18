//! Entry point for the `PolicyRegistry` precompile.

/// EVM entry point for the `PolicyRegistry` precompile.
#[derive(Debug, Default, Clone, Copy)]
pub struct PolicyRegistryPrecompile;

impl PolicyRegistryPrecompile {
    /// Precompile identifier reported to the execution engine.
    pub const ID: &'static str = "PolicyRegistryPrecompile";
}
