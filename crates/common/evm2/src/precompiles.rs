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
    fn p256_present_at_azul_via_osaka() {
        // Azul maps to Osaka, where `Precompiles::base` already installs the Osaka-priced P256.
        let mut precompiles = BaseEvmTypes::precompiles(BaseSpecId::new(BaseUpgrade::Azul));
        assert!(precompiles.as_map_mut().contains(&P256_ADDRESS), "P256 present at Azul");
    }

    #[test]
    fn bn254_pairing_granite_cap_halts_oversized_input() {
        let mut gas = GasTracker::new(u64::MAX);
        let mut evm = evm(BaseUpgrade::Granite);
        let mut precompiles = BaseEvmTypes::precompiles(BaseSpecId::new(BaseUpgrade::Granite));
        let over = message(BN254_PAIR_ADDRESS, vec![0u8; GRANITE_MAX_INPUT_SIZE + 1]);
        let err = precompiles.execute(&mut evm, &over, &mut gas).unwrap().unwrap_err();
        assert_eq!(err.as_halt(), Some(&PrecompileHalt::Bn254PairLength));
    }

    #[test]
    fn bn254_pairing_jovian_cap_halts_oversized_input() {
        let mut gas = GasTracker::new(u64::MAX);
        let mut evm = evm(BaseUpgrade::Jovian);
        let mut precompiles = BaseEvmTypes::precompiles(BaseSpecId::new(BaseUpgrade::Jovian));
        let over = message(BN254_PAIR_ADDRESS, vec![0u8; JOVIAN_MAX_INPUT_SIZE + 1]);
        let err = precompiles.execute(&mut evm, &over, &mut gas).unwrap().unwrap_err();
        assert_eq!(err.as_halt(), Some(&PrecompileHalt::Bn254PairLength));
    }

    #[test]
    fn bls_caps_halt_oversized_input_at_isthmus_and_jovian() {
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
            let mut gas = GasTracker::new(u64::MAX);
            let mut evm = evm(upgrade);
            let mut precompiles = BaseEvmTypes::precompiles(BaseSpecId::new(upgrade));
            let over = message(address, vec![0u8; max_len + 1]);
            let err = precompiles.execute(&mut evm, &over, &mut gas).unwrap().unwrap_err();
            assert_eq!(err.as_halt(), Some(&expected_halt), "{upgrade:?} at {address}");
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
