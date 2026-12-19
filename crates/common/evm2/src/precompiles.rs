//! Base precompile set selection.

use alloy_primitives::Address;
use base_common_genesis::BaseFeature;
use base_common_precompiles::{
    BaseEvm2Precompiles, PrecompileCallObserver, granite_bn254_pair, isthmus_g1_msm,
    isthmus_g2_msm, isthmus_pairing, jovian_bn254_pair, jovian_g1_msm, jovian_g2_msm,
    jovian_pairing,
};
use evm2::{Precompiles, precompiles::P256VERIFY};

use crate::{BaseEvmTypes, BaseSpecId, BerylPrecompileMetricsObserver};

impl BaseEvmTypes {
    /// Returns the Base precompile set for `spec`.
    ///
    /// Starts from the stock Ethereum set for the mapped EVM2 spec ([`Precompiles::base`]) and
    /// layers the Base-specific differences on top:
    ///
    /// - **Fjord** enables RIP-7212 `P256VERIFY` (secp256r1, `0x100`), ahead of its upstream Osaka
    ///   introduction; from **Azul** (which maps to Osaka) the Osaka-priced variant is already
    ///   installed by [`Precompiles::base`].
    /// - **Granite** caps the bn254 pairing (`0x08`) input; **Jovian** tightens the cap.
    /// - **Isthmus** caps the BLS12-381 G1/G2 MSM and pairing (`0x0c`/`0x0e`/`0x0f`) inputs;
    ///   **Jovian** tightens those caps.
    ///
    /// The Beryl/Cobalt stateful precompiles are layered on by [`Self::native_precompiles`].
    pub fn precompiles(spec: BaseSpecId) -> Precompiles<Self> {
        let mut precompiles = Precompiles::base(spec.into());
        let map = precompiles.as_map_mut();

        if spec.is_feature_enabled(BaseFeature::Rip7212Precompile)
            && !spec.is_feature_enabled(BaseFeature::RepricedP256Precompile)
        {
            map.insert(P256VERIFY());
        }

        // bn254 pairing input cap: Jovian tightens the Granite cap.
        if spec.is_feature_enabled(BaseFeature::TightBn254PairingInputLimit) {
            map.insert(jovian_bn254_pair());
        } else if spec.is_feature_enabled(BaseFeature::Bn254PairingInputLimit) {
            map.insert(granite_bn254_pair());
        }

        // BLS12-381 MSM/pairing input caps: present from Isthmus (Prague BLS), tightened at Jovian.
        if spec.is_feature_enabled(BaseFeature::TightBlsInputLimits) {
            map.insert(jovian_g1_msm());
            map.insert(jovian_g2_msm());
            map.insert(jovian_pairing());
        } else if spec.is_feature_enabled(BaseFeature::BlsInputLimits) {
            map.insert(isthmus_g1_msm());
            map.insert(isthmus_g2_msm());
            map.insert(isthmus_pairing());
        }

        precompiles
    }

    /// Returns the full Base precompile provider for `spec`: the static set of
    /// [`Self::precompiles`] plus the stateful native precompiles — the B-20 factory and tokens,
    /// the policy registry, and the activation registry from **Beryl**, and the Base transaction
    /// `TxContext` and `NonceManager` from **Cobalt**, wired with
    /// [`BerylPrecompileMetricsObserver`].
    ///
    /// `activation_admin_address` is the chain's static activation registry admin.
    pub fn native_precompiles(
        spec: BaseSpecId,
        activation_admin_address: Option<Address>,
    ) -> BaseEvm2Precompiles<Self, BerylPrecompileMetricsObserver> {
        Self::native_precompiles_with_observer(
            spec,
            activation_admin_address,
            BerylPrecompileMetricsObserver,
        )
    }

    /// Returns the full Base precompile provider for `spec` with a custom
    /// [`PrecompileCallObserver`].
    pub fn native_precompiles_with_observer<O: PrecompileCallObserver>(
        spec: BaseSpecId,
        activation_admin_address: Option<Address>,
        observer: O,
    ) -> BaseEvm2Precompiles<Self, O> {
        BaseEvm2Precompiles::new(Self::precompiles(spec), spec.upgrade())
            .with_activation_admin_address(activation_admin_address)
            .with_observer(observer)
    }
}

#[cfg(test)]
mod tests {
    use alloc::{vec, vec::Vec};

    use alloy_primitives::address;
    use base_common_genesis::BaseUpgrade;
    use base_common_precompiles::{
        ActivationRegistryStorage, GRANITE_MAX_INPUT_SIZE, ISTHMUS_G1_MSM_MAX_INPUT_SIZE,
        ISTHMUS_G2_MSM_MAX_INPUT_SIZE, ISTHMUS_PAIRING_MAX_INPUT_SIZE,
        JOVIAN_G1_MSM_MAX_INPUT_SIZE, JOVIAN_G2_MSM_MAX_INPUT_SIZE, JOVIAN_MAX_INPUT_SIZE,
        JOVIAN_PAIRING_MAX_INPUT_SIZE,
    };
    use evm2::{
        Evm,
        env::BlockEnv,
        evm::{InMemoryDB, precompile::PrecompileProvider},
        interpreter::{GasTracker, Message},
        precompiles::PrecompileHalt,
    };

    use super::*;

    const MODEXP_ADDRESS: Address = address!("0x0000000000000000000000000000000000000005");
    /// The RIP-7212 secp256r1 `P256VERIFY` precompile address.
    const P256_ADDRESS: Address = address!("0x0000000000000000000000000000000000000100");
    const BN254_PAIR_ADDRESS: Address = address!("0x0000000000000000000000000000000000000008");
    const BLS12_G1_MSM_ADDRESS: Address = address!("0x000000000000000000000000000000000000000c");
    const BLS12_G2_MSM_ADDRESS: Address = address!("0x000000000000000000000000000000000000000e");
    const BLS12_PAIRING_ADDRESS: Address = address!("0x000000000000000000000000000000000000000f");

    /// Builds a minimal EVM at `upgrade`, which the precompile fns read their input through.
    fn evm(upgrade: BaseUpgrade) -> Evm<'static, BaseEvmTypes> {
        let spec = BaseSpecId::new(upgrade);
        Evm::new(
            spec,
            BlockEnv::<BaseEvmTypes>::default(),
            BaseEvmTypes::tx_registry(spec),
            InMemoryDB::default(),
            Precompiles::base(spec.into()),
        )
    }

    /// Builds a message carrying `input` bytes to `target`, for driving a precompile.
    fn message(target: Address, input: Vec<u8>) -> Message<BaseEvmTypes> {
        Message::<BaseEvmTypes> {
            call_target: target,
            destination: target,
            input: alloy_primitives::Bytes::from(input).into(),
            ..Default::default()
        }
    }

    #[test]
    fn p256_absent_before_fjord() {
        let mut precompiles = BaseEvmTypes::precompiles(BaseSpecId::new(BaseUpgrade::Ecotone));
        assert!(!precompiles.as_map_mut().contains(&P256_ADDRESS), "no P256 before Fjord");
    }

    #[test]
    fn p256_present_from_fjord() {
        for upgrade in [BaseUpgrade::Fjord, BaseUpgrade::Granite, BaseUpgrade::Isthmus] {
            let mut precompiles = BaseEvmTypes::precompiles(BaseSpecId::new(upgrade));
            assert!(
                precompiles.as_map_mut().contains(&P256_ADDRESS),
                "P256 present at {upgrade:?}",
            );
        }
    }

    #[test]
    fn p256_gas_reprices_at_azul() {
        // 160 zero bytes is invalid signature input (returns empty output, succeeds, charges full
        // verification gas): 3,450 under RIP-7212 (Fjord..=Jovian) and 6,900 under Osaka (Azul+).
        for (upgrade, expected_gas) in [
            (BaseUpgrade::Fjord, 3_450),
            (BaseUpgrade::Jovian, 3_450),
            (BaseUpgrade::Azul, 6_900),
            (BaseUpgrade::Everest, 6_900),
        ] {
            let mut gas = GasTracker::new(10_000);
            let mut evm = evm(upgrade);
            let mut precompiles = BaseEvmTypes::precompiles(BaseSpecId::new(upgrade));
            let msg = message(P256_ADDRESS, vec![0u8; 160]);
            let output = precompiles.execute(&mut evm, &msg, &mut gas).unwrap().unwrap();
            assert!(output.bytes().is_empty(), "{upgrade:?}");
            assert_eq!(gas.spent(), expected_gas, "P256VERIFY gas at {upgrade:?}");
        }
    }

    #[test]
    fn modexp_osaka_bounds_and_min_gas_activate_at_azul() {
        // EIP-7883: minimum MODEXP gas rises from 200 (pre-Azul) to 500 (Azul+/Osaka).
        for (upgrade, expected_min_gas) in [(BaseUpgrade::Jovian, 200), (BaseUpgrade::Azul, 500)] {
            let mut gas = GasTracker::new(10_000);
            let mut evm = evm(upgrade);
            let mut precompiles = BaseEvmTypes::precompiles(BaseSpecId::new(upgrade));
            let msg = message(MODEXP_ADDRESS, vec![0u8; 96]);
            precompiles.execute(&mut evm, &msg, &mut gas).unwrap().unwrap();
            assert_eq!(gas.spent(), expected_min_gas, "MODEXP min gas at {upgrade:?}");
        }

        // EIP-7823: base length 1,025 is rejected at Azul+ (Osaka 1,024-byte cap) but allowed at
        // Jovian.
        let mut oversized_base = vec![0u8; 96];
        oversized_base[30..32].copy_from_slice(&1025u16.to_be_bytes());

        let mut gas_jovian = GasTracker::new(10_000_000);
        let mut evm_jovian = evm(BaseUpgrade::Jovian);
        let mut precompiles_jovian =
            BaseEvmTypes::precompiles(BaseSpecId::new(BaseUpgrade::Jovian));
        let msg = message(MODEXP_ADDRESS, oversized_base.clone());
        assert!(
            precompiles_jovian.execute(&mut evm_jovian, &msg, &mut gas_jovian).unwrap().is_ok()
        );

        let mut gas_azul = GasTracker::new(10_000_000);
        let mut evm_azul = evm(BaseUpgrade::Azul);
        let mut precompiles_azul = BaseEvmTypes::precompiles(BaseSpecId::new(BaseUpgrade::Azul));
        let msg = message(MODEXP_ADDRESS, oversized_base);
        let err =
            precompiles_azul.execute(&mut evm_azul, &msg, &mut gas_azul).unwrap().unwrap_err();
        assert_eq!(err.as_halt(), Some(&PrecompileHalt::ModexpEip7823LimitSize));
    }

    #[test]
    fn bn254_pairing_caps_enforce_exact_max_and_max_plus_one() {
        // Largest valid 192-byte multiple <= GRANITE_MAX_INPUT_SIZE (112,687) is 112,512;
        // JOVIAN_MAX_INPUT_SIZE (81,984) is itself a multiple of 192.
        // With 0 gas, passing the cap check reaches inner gas metering (OutOfGas), whereas
        // exceeding the cap halts immediately with Bn254PairLength.
        for (upgrade, max_valid_len, cap) in [
            (BaseUpgrade::Granite, (GRANITE_MAX_INPUT_SIZE / 192) * 192, GRANITE_MAX_INPUT_SIZE),
            (BaseUpgrade::Jovian, JOVIAN_MAX_INPUT_SIZE, JOVIAN_MAX_INPUT_SIZE),
        ] {
            let mut evm = evm(upgrade);
            let mut precompiles = BaseEvmTypes::precompiles(BaseSpecId::new(upgrade));

            let mut gas = GasTracker::new(0);
            let at_cap = message(BN254_PAIR_ADDRESS, vec![0u8; max_valid_len]);
            let err = precompiles.execute(&mut evm, &at_cap, &mut gas).unwrap().unwrap_err();
            assert_eq!(err.as_halt(), Some(&PrecompileHalt::OutOfGas), "at cap {upgrade:?}");

            let mut gas = GasTracker::new(0);
            let over = message(BN254_PAIR_ADDRESS, vec![0u8; cap + 1]);
            let err = precompiles.execute(&mut evm, &over, &mut gas).unwrap().unwrap_err();
            assert_eq!(
                err.as_halt(),
                Some(&PrecompileHalt::Bn254PairLength),
                "over cap {upgrade:?}"
            );
        }

        // Granite still accepts inputs strictly above the Jovian cap (Jovian + 192 bytes).
        let mut evm = evm(BaseUpgrade::Granite);
        let mut precompiles = BaseEvmTypes::precompiles(BaseSpecId::new(BaseUpgrade::Granite));
        let mut gas = GasTracker::new(0);
        let above_jovian = message(BN254_PAIR_ADDRESS, vec![0u8; JOVIAN_MAX_INPUT_SIZE + 192]);
        let err = precompiles.execute(&mut evm, &above_jovian, &mut gas).unwrap().unwrap_err();
        assert_eq!(err.as_halt(), Some(&PrecompileHalt::OutOfGas));
    }

    #[test]
    fn bls_caps_enforce_exact_max_and_max_plus_one() {
        let cases = [
            (
                BaseUpgrade::Isthmus,
                BLS12_G1_MSM_ADDRESS,
                ISTHMUS_G1_MSM_MAX_INPUT_SIZE,
                PrecompileHalt::Bls12381G1MsmInputLength,
            ),
            (
                BaseUpgrade::Isthmus,
                BLS12_G2_MSM_ADDRESS,
                ISTHMUS_G2_MSM_MAX_INPUT_SIZE,
                PrecompileHalt::Bls12381G2MsmInputLength,
            ),
            (
                BaseUpgrade::Isthmus,
                BLS12_PAIRING_ADDRESS,
                ISTHMUS_PAIRING_MAX_INPUT_SIZE,
                PrecompileHalt::Bls12381PairingInputLength,
            ),
            (
                BaseUpgrade::Jovian,
                BLS12_G1_MSM_ADDRESS,
                JOVIAN_G1_MSM_MAX_INPUT_SIZE,
                PrecompileHalt::Bls12381G1MsmInputLength,
            ),
            (
                BaseUpgrade::Jovian,
                BLS12_G2_MSM_ADDRESS,
                JOVIAN_G2_MSM_MAX_INPUT_SIZE,
                PrecompileHalt::Bls12381G2MsmInputLength,
            ),
            (
                BaseUpgrade::Jovian,
                BLS12_PAIRING_ADDRESS,
                JOVIAN_PAIRING_MAX_INPUT_SIZE,
                PrecompileHalt::Bls12381PairingInputLength,
            ),
        ];
        for (upgrade, address, max_len, expected_halt) in cases {
            let mut evm = evm(upgrade);
            let mut precompiles = BaseEvmTypes::precompiles(BaseSpecId::new(upgrade));

            // Exact `max_len` passes the cap check and hits inner gas metering (OutOfGas).
            let mut gas = GasTracker::new(0);
            let at_cap = message(address, vec![0u8; max_len]);
            let err = precompiles.execute(&mut evm, &at_cap, &mut gas).unwrap().unwrap_err();
            assert_eq!(
                err.as_halt(),
                Some(&PrecompileHalt::OutOfGas),
                "at cap {upgrade:?} at {address}"
            );

            // `max_len + 1` halts immediately with the expected length halt.
            let mut gas = GasTracker::new(0);
            let over = message(address, vec![0u8; max_len + 1]);
            let err = precompiles.execute(&mut evm, &over, &mut gas).unwrap().unwrap_err();
            assert_eq!(err.as_halt(), Some(&expected_halt), "over cap {upgrade:?} at {address}");
        }
    }

    #[test]
    fn base_precompiles_install_bn254_and_bls_caps() {
        // Granite installs the bn254 pairing cap; Isthmus additionally installs the BLS caps.
        let mut isthmus = BaseEvmTypes::precompiles(BaseSpecId::new(BaseUpgrade::Isthmus));
        let map = isthmus.as_map_mut();
        for address in
            [BN254_PAIR_ADDRESS, BLS12_G1_MSM_ADDRESS, BLS12_G2_MSM_ADDRESS, BLS12_PAIRING_ADDRESS]
        {
            assert!(map.contains(&address), "expected a precompile at {address}");
        }
    }

    #[test]
    fn native_precompiles_install_beryl_metrics_observer() {
        BerylPrecompileMetricsObserver::reset_recorded_calls_for_test();
        let admin = Address::repeat_byte(0xaa);
        let spec = BaseSpecId::new(BaseUpgrade::Beryl);
        let mut provider = BaseEvmTypes::native_precompiles(spec, Some(admin));
        let mut evm = evm(BaseUpgrade::Beryl);
        let mut gas = GasTracker::new(100_000);
        // `admin()` selector (`keccak256("admin()")[..4] = 0xf851a440`).
        let msg = message(ActivationRegistryStorage::ADDRESS, vec![0xf8, 0x51, 0xa4, 0x40]);

        let out = provider
            .execute(&mut evm, &msg, &mut gas)
            .expect("activation registry is registered at Beryl")
            .expect("admin() succeeds");
        assert_eq!(out.bytes().len(), 32);
        assert_eq!(Address::from_slice(&out.bytes()[12..]), admin);
        assert!(BerylPrecompileMetricsObserver::recorded_calls_for_test() > 0);
    }
}
