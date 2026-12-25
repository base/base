//! Precompile entry point for the activation registry.

/// Entry point for the activation registry precompile.
#[derive(Debug, Default, Clone, Copy)]
pub struct ActivationRegistry;

impl ActivationRegistry {
    /// Precompile identifier reported to the execution engine.
    pub const ID: &'static str = "ActivationRegistry";
}
