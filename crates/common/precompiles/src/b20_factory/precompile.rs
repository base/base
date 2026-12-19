//! Precompile entry point for the `B20Factory`.

/// Entry point for the `B20Factory` precompile.
#[derive(Debug, Default, Clone, Copy)]
pub struct B20Factory;

impl B20Factory {
    /// Precompile identifier reported to the execution engine.
    pub const ID: &'static str = "B20Factory";
}
