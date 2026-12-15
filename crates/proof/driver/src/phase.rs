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

    /// Called once after each `phase_start`, when the phase finishes, including when it fails.
    fn phase_end(&mut self, _phase: DriverPhase) {}
}

impl DriverPhaseHook for () {}

impl<H: DriverPhaseHook + ?Sized> DriverPhaseHook for &mut H {
    fn phase_start(&mut self, phase: DriverPhase) {
        (**self).phase_start(phase);
    }

    fn phase_end(&mut self, phase: DriverPhase) {
        (**self).phase_end(phase);
    }
}

/// Reports a [`DriverPhase`] to a [`DriverPhaseHook`] for as long as it lives: `phase_start` on
/// creation and `phase_end` on drop, so the end is reported on every exit from the phase.
#[derive(Debug)]
#[must_use = "dropping the guard immediately reports the end of the phase"]
pub struct DriverPhaseGuard<'a, H: DriverPhaseHook + ?Sized> {
    hook: &'a mut H,
    phase: DriverPhase,
}

impl<'a, H: DriverPhaseHook + ?Sized> DriverPhaseGuard<'a, H> {
    /// Reports the start of `phase` to `hook`.
    pub fn start(hook: &'a mut H, phase: DriverPhase) -> Self {
        hook.phase_start(phase);
        Self { hook, phase }
    }
}

impl<H: DriverPhaseHook + ?Sized> Drop for DriverPhaseGuard<'_, H> {
    fn drop(&mut self) {
        self.hook.phase_end(self.phase);
    }
}
