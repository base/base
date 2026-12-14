//! High-level client helpers for derivation and execution.

use alloy_primitives::B256;
use base_proof::{HintType, OracleProviderError};
use base_proof_driver::{DriverPhase, DriverPhaseHook};
use base_proof_preimage::{CommsClient, PreimageKey};

/// Fetches the safe head hash of the L2 chain based on the agreed upon L2 output root in the
/// [`BootInfo`].
pub(crate) async fn fetch_safe_head_hash<O>(
    caching_oracle: &O,
    agreed_l2_output_root: B256,
) -> Result<B256, OracleProviderError>
where
    O: CommsClient,
{
    let mut output_preimage = [0u8; 128];
    HintType::StartingL2Output
        .with_data(&[agreed_l2_output_root.as_ref()])
        .send(caching_oracle)
        .await?;
    caching_oracle
        .get_exact(PreimageKey::new_keccak256(*agreed_l2_output_root), output_preimage.as_mut())
        .await?;

    output_preimage[96..128].try_into().map_err(OracleProviderError::SliceConversion)
}

/// Reports each [`DriverPhase`] to the SP1 cycle tracker. Prints nothing outside the zkVM.
#[derive(Debug, Clone, Copy, Default)]
pub struct Sp1CycleTracker;

impl Sp1CycleTracker {
    /// Returns the cycle-tracker report key for `phase`. Cycle reports are keyed by these names.
    pub const fn report_key(phase: DriverPhase) -> &'static str {
        match phase {
            DriverPhase::PayloadDerivation => "payload-derivation",
            DriverPhase::BlockExecution => "block-execution",
        }
    }
}

impl DriverPhaseHook for Sp1CycleTracker {
    fn phase_start(&mut self, phase: DriverPhase) {
        let _ = phase;
        #[cfg(target_os = "zkvm")]
        println!("cycle-tracker-report-start: {}", Self::report_key(phase));
    }

    fn phase_end(&mut self, phase: DriverPhase) {
        let _ = phase;
        #[cfg(target_os = "zkvm")]
        println!("cycle-tracker-report-end: {}", Self::report_key(phase));
    }
}

#[cfg(test)]
mod tests {
    use base_proof_driver::DriverPhase;

    use super::Sp1CycleTracker;

    #[test]
    fn report_keys_match_existing_cycle_reports() {
        assert_eq!(
            Sp1CycleTracker::report_key(DriverPhase::PayloadDerivation),
            "payload-derivation"
        );
        assert_eq!(Sp1CycleTracker::report_key(DriverPhase::BlockExecution), "block-execution");
    }
}
