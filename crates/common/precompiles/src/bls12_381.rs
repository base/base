use alloy_primitives::Address;

/// Address of the Ethereum BLS12-381 G1 MSM precompile (`0x0c`).
pub const BLS12_G1_MSM_ADDRESS: Address = Address::with_last_byte(0x0c);
/// Address of the Ethereum BLS12-381 G2 MSM precompile (`0x0e`).
pub const BLS12_G2_MSM_ADDRESS: Address = Address::with_last_byte(0x0e);
/// Address of the Ethereum BLS12-381 pairing precompile (`0x0f`).
pub const BLS12_PAIRING_ADDRESS: Address = Address::with_last_byte(0x0f);

/// Max input size for the BLS12-381 G1 MSM precompile after the Isthmus upgrade.
pub const ISTHMUS_G1_MSM_MAX_INPUT_SIZE: usize = 513760;
/// Max input size for the BLS12-381 G1 MSM precompile after the Jovian upgrade.
pub const JOVIAN_G1_MSM_MAX_INPUT_SIZE: usize = 288_960;

/// Max input size for the BLS12-381 G2 MSM precompile after the Isthmus upgrade.
pub const ISTHMUS_G2_MSM_MAX_INPUT_SIZE: usize = 488448;
/// Max input size for the BLS12-381 G2 MSM precompile after the Jovian upgrade.
pub const JOVIAN_G2_MSM_MAX_INPUT_SIZE: usize = 278_784;

/// Max input size for the BLS12-381 pairing precompile after the Isthmus upgrade.
pub const ISTHMUS_PAIRING_MAX_INPUT_SIZE: usize = 235008;
/// Max input size for the BLS12-381 pairing precompile after the Jovian upgrade.
pub const JOVIAN_PAIRING_MAX_INPUT_SIZE: usize = 156_672;

#[cfg(feature = "evm2")]
crate::macros::capped!(
    isthmus_g1_msm,
    run_isthmus_g1_msm,
    BLS12_G1_MSM_ADDRESS,
    Bls12G1Msm,
    ISTHMUS_G1_MSM_MAX_INPUT_SIZE,
    Bls12381G1MsmInputLength,
    evm2::precompiles::bls12_381::g1_msm::run
);

#[cfg(feature = "evm2")]
crate::macros::capped!(
    isthmus_g2_msm,
    run_isthmus_g2_msm,
    BLS12_G2_MSM_ADDRESS,
    Bls12G2Msm,
    ISTHMUS_G2_MSM_MAX_INPUT_SIZE,
    Bls12381G2MsmInputLength,
    evm2::precompiles::bls12_381::g2_msm::run
);

#[cfg(feature = "evm2")]
crate::macros::capped!(
    isthmus_pairing,
    run_isthmus_pairing,
    BLS12_PAIRING_ADDRESS,
    Bls12Pairing,
    ISTHMUS_PAIRING_MAX_INPUT_SIZE,
    Bls12381PairingInputLength,
    evm2::precompiles::bls12_381::pairing::run
);

#[cfg(feature = "evm2")]
crate::macros::capped!(
    jovian_g1_msm,
    run_jovian_g1_msm,
    BLS12_G1_MSM_ADDRESS,
    Bls12G1Msm,
    JOVIAN_G1_MSM_MAX_INPUT_SIZE,
    Bls12381G1MsmInputLength,
    evm2::precompiles::bls12_381::g1_msm::run
);

#[cfg(feature = "evm2")]
crate::macros::capped!(
    jovian_g2_msm,
    run_jovian_g2_msm,
    BLS12_G2_MSM_ADDRESS,
    Bls12G2Msm,
    JOVIAN_G2_MSM_MAX_INPUT_SIZE,
    Bls12381G2MsmInputLength,
    evm2::precompiles::bls12_381::g2_msm::run
);

#[cfg(feature = "evm2")]
crate::macros::capped!(
    jovian_pairing,
    run_jovian_pairing,
    BLS12_PAIRING_ADDRESS,
    Bls12Pairing,
    JOVIAN_PAIRING_MAX_INPUT_SIZE,
    Bls12381PairingInputLength,
    evm2::precompiles::bls12_381::pairing::run
);

#[cfg(all(test, feature = "evm2"))]
mod tests {
    use alloy_primitives::Bytes;
    use evm2::{interpreter::GasTracker, precompiles::PrecompileResult};
    use rstest::rstest;

    use crate::{
        ISTHMUS_G1_MSM_MAX_INPUT_SIZE, ISTHMUS_G2_MSM_MAX_INPUT_SIZE,
        ISTHMUS_PAIRING_MAX_INPUT_SIZE, JOVIAN_G1_MSM_MAX_INPUT_SIZE, JOVIAN_G2_MSM_MAX_INPUT_SIZE,
        JOVIAN_PAIRING_MAX_INPUT_SIZE, run_isthmus_g1_msm, run_isthmus_g2_msm, run_isthmus_pairing,
        run_jovian_g1_msm, run_jovian_g2_msm, run_jovian_pairing,
    };

    #[rstest]
    #[case::g1_msm_isthmus(run_isthmus_g1_msm, ISTHMUS_G1_MSM_MAX_INPUT_SIZE, 260_000)]
    #[case::g1_msm_jovian(run_jovian_g1_msm, JOVIAN_G1_MSM_MAX_INPUT_SIZE, u64::MAX)]
    #[case::g2_msm_isthmus(run_isthmus_g2_msm, ISTHMUS_G2_MSM_MAX_INPUT_SIZE, 260_000)]
    #[case::g2_msm_jovian(run_jovian_g2_msm, JOVIAN_G2_MSM_MAX_INPUT_SIZE, u64::MAX)]
    #[case::pairing_isthmus(run_isthmus_pairing, ISTHMUS_PAIRING_MAX_INPUT_SIZE, 260_000)]
    #[case::pairing_jovian(run_jovian_pairing, JOVIAN_PAIRING_MAX_INPUT_SIZE, u64::MAX)]
    fn test_max_size_rejects_oversized_input(
        #[case] precompile: fn(&[u8], &mut GasTracker) -> PrecompileResult,
        #[case] max_input_size: usize,
        #[case] gas_limit: u64,
    ) {
        let input = Bytes::from(vec![0u8; max_input_size + 1]);
        let result = precompile(&input, &mut GasTracker::new(gas_limit));
        assert!(
            matches!(&result, Err(evm2::PrecompileError::Halt(_))),
            "expected halt for oversized input, got {result:?}"
        );
    }
}
