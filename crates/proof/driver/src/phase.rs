//! Phase hooks for observing [`Driver::advance_to_target`](crate::Driver::advance_to_target).

/// A step of [`Driver::advance_to_target`](crate::Driver::advance_to_target), run once per
/// derived block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverPhase {
    /// Producing payload attributes from the derivation pipeline.
    PayloadDerivation,
    /// Executing payload attributes, including any deposit-only retry.
    BlockExecution,
}

/// Observes the start and end of each [`DriverPhase`].
///
/// Both methods do nothing by default. `()` is the no-op hook.
pub trait DriverPhaseHook {
    /// Called before the phase starts.
    fn phase_start(&mut self, _phase: DriverPhase) {}

    /// Called after the phase finishes, including when the driver discards its result and moves
    /// on. Not called when the phase makes `advance_to_target` return an error, so a hook must
    /// not rely on every start being matched by an end.
    fn phase_end(&mut self, _phase: DriverPhase) {}
}

impl DriverPhaseHook for () {}
