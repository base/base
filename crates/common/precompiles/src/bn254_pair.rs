use alloy_primitives::Address;

/// Address of the Ethereum BN254 pairing precompile (`0x08`).
pub const BN254_PAIR_ADDRESS: Address = Address::with_last_byte(0x08);

/// Max input size for the bn254 pair precompile after the Granite upgrade.
pub const GRANITE_MAX_INPUT_SIZE: usize = 112687;

/// Max input size for the bn254 pair precompile after the Jovian upgrade.
pub const JOVIAN_MAX_INPUT_SIZE: usize = 81_984;

#[cfg(feature = "evm2")]
crate::macros::capped!(
    granite_bn254_pair,
    run_pair_granite,
    BN254_PAIR_ADDRESS,
    Bn254Pairing,
    GRANITE_MAX_INPUT_SIZE,
    Bn254PairLength,
    evm2::precompiles::bn254::pair::run_istanbul
);

#[cfg(feature = "evm2")]
crate::macros::capped!(
    jovian_bn254_pair,
    run_pair_jovian,
    BN254_PAIR_ADDRESS,
    Bn254Pairing,
    JOVIAN_MAX_INPUT_SIZE,
    Bn254PairLength,
    evm2::precompiles::bn254::pair::run_istanbul
);

#[cfg(all(test, feature = "evm2"))]
mod tests {
    use alloy_primitives::hex;
    use evm2::interpreter::GasTracker;

    use crate::{JOVIAN_MAX_INPUT_SIZE, run_pair_granite, run_pair_jovian};

    #[test]
    fn test_bn254_pair_granite() {
        let input = hex::decode(
            "\
      1c76476f4def4bb94541d57ebba1193381ffa7aa76ada664dd31c16024c43f59\
      3034dd2920f673e204fee2811c678745fc819b55d3e9d294e45c9b03a76aef41\
      209dd15ebff5d46c4bd888e51a93cf99a7329636c63514396b4a452003a35bf7\
      04bf11ca01483bfa8b34b43561848d28905960114c8ac04049af4b6315a41678\
      2bb8324af6cfc93537a2ad1a445cfd0ca2a71acd7ac41fadbf933c2a51be344d\
      120a2a4cf30c1bf9845f20c6fe39e07ea2cce61f0c9bb048165fe5e4de877550\
      111e129f1cf1097710d41c4ac70fcdfa5ba2023c6ff1cbeac322de49d1b6df7c\
      2032c61a830e3c17286de9462bf242fca2883585b93870a73853face6a6bf411\
      198e9393920d483a7260bfb731fb5d25f1aa493335a9e71297e485b7aef312c2\
      1800deef121f1e76426a00665e5c4479674322d4f75edadd46debd5cd992f6ed\
      090689d0585ff075ec9e99ad690c3395bc4b313370b38ef355acdadcd122975b\
      12c85ea5db8c6deb4aab71808dcb408fe3d1e7690c43d37b4ce6cc0166fa7daa",
        )
        .unwrap();
        let expected =
            hex::decode("0000000000000000000000000000000000000000000000000000000000000001")
                .unwrap();
        let outcome = run_pair_granite(&input, &mut GasTracker::new(260_000)).unwrap();
        assert_eq!(outcome.bytes(), expected);

        // Invalid input length
        let bad_input = hex::decode(
            "\
          1111111111111111111111111111111111111111111111111111111111111111\
          1111111111111111111111111111111111111111111111111111111111111111\
          111111111111111111111111111111\
      ",
        )
        .unwrap();
        assert!(matches!(
            run_pair_granite(&bad_input, &mut GasTracker::new(260_000)),
            Err(evm2::PrecompileError::Halt(_))
        ));

        // Valid input length shorter than 112687
        let at_gas_limit = vec![1u8; 586 * 192];
        let result = run_pair_granite(&at_gas_limit, &mut GasTracker::new(260_000));
        assert!(matches!(result, Err(evm2::PrecompileError::Halt(evm2::PrecompileHalt::OutOfGas))));

        // Input length longer than 112687
        let over_limit = vec![1u8; 587 * 192];
        assert!(matches!(
            run_pair_granite(&over_limit, &mut GasTracker::new(260_000)),
            Err(evm2::PrecompileError::Halt(evm2::PrecompileHalt::Bn254PairLength))
        ));
    }

    #[test]
    fn test_bn254_pair_jovian() {
        const TEST_INPUT: [u8; 384] = hex!(
            "2cf44499d5d27bb186308b7af7af02ac5bc9eeb6a3d147c186b21fb1b76e18da2c0f001f52110ccfe69108924926e45f0b0c868df0e7bde1fe16d3242dc715f61fb19bb476f6b9e44e2a32234da8212f61cd63919354bc06aef31e3cfaff3ebc22606845ff186793914e03e21df544c34ffe2f2f3504de8a79d9159eca2d98d92bd368e28381e8eccb5fa81fc26cf3f048eea9abfdd85d7ed3ab3698d63e4f902fe02e47887507adf0ff1743cbac6ba291e66f59be6bd763950bb16041a0a85e000000000000000000000000000000000000000000000000000000000000000130644e72e131a029b85045b68181585d97816a916871ca8d3c208c16d87cfd451971ff0471b09fa93caaf13cbf443c1aede09cc4328f5a62aad45f40ec133eb4091058a3141822985733cbdddfed0fd8d6c104e9e9eff40bf5abfef9ab163bc72a23af9a5ce2ba2796c1f4e453a370eb0af8c212d9dc9acd8fc02c2e907baea223a8eb0b0996252cb548a4487da97b02422ebc0e834613f954de6c7e0afdc1fc"
        );
        const EXPECTED_OUTPUT: [u8; 32] =
            hex!("0000000000000000000000000000000000000000000000000000000000000001");

        let res = run_pair_jovian(TEST_INPUT.as_ref(), &mut GasTracker::new(u64::MAX));
        assert!(matches!(res, Ok(outcome) if outcome.bytes() == EXPECTED_OUTPUT));
    }

    #[test]
    fn test_bn254_pair_jovian_bad_input_len() {
        let input = [0u8; JOVIAN_MAX_INPUT_SIZE + 1];
        assert!(matches!(
            run_pair_jovian(&input, &mut GasTracker::new(u64::MAX)),
            Err(evm2::PrecompileError::Halt(evm2::PrecompileHalt::Bn254PairLength))
        ));
    }
}
