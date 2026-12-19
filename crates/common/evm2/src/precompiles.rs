//! Base precompile set selection.

use alloy_primitives::{Address, address};
use base_common_genesis::BaseFeature;
use base_common_precompiles::{BaseEvm2Precompiles, PrecompileCallObserver};
use evm2::{
    Evm, Precompiles,
    interpreter::{GasTracker, Message},
    precompiles::{
        P256VERIFY, Precompile, PrecompileHalt, PrecompileId, PrecompileResult, bls12_381, bn254,
    },
};

use crate::{BaseEvmTypes, BaseSpecId, BerylPrecompileMetricsObserver};

// Precompile addresses whose Base variants override the stock Ethereum entries.
const BN254_PAIR_ADDRESS: Address = address!("0x0000000000000000000000000000000000000008");
const BLS12_G1_MSM_ADDRESS: Address = address!("0x000000000000000000000000000000000000000c");
const BLS12_G2_MSM_ADDRESS: Address = address!("0x000000000000000000000000000000000000000e");
const BLS12_PAIRING_ADDRESS: Address = address!("0x000000000000000000000000000000000000000f");

// Base bn254 pairing input caps (bytes): Granite introduces the cap, Jovian tightens it.
const BN254_PAIR_GRANITE_MAX: usize = 112_687;
const BN254_PAIR_JOVIAN_MAX: usize = 81_984;

// Base BLS12-381 input caps (bytes): Isthmus introduces them, Jovian tightens them.
const BLS_G1_MSM_ISTHMUS_MAX: usize = 513_760;
const BLS_G1_MSM_JOVIAN_MAX: usize = 288_960;
const BLS_G2_MSM_ISTHMUS_MAX: usize = 488_448;
const BLS_G2_MSM_JOVIAN_MAX: usize = 278_784;
const BLS_PAIRING_ISTHMUS_MAX: usize = 235_008;
const BLS_PAIRING_JOVIAN_MAX: usize = 156_672;

/// Defines an input-capped precompile that halts when the input exceeds `$max` and otherwise
/// delegates to the stock evm2 precompile `$inner`. Mirrors the OP-stack precompile variants that
/// bound calldata size at Granite/Isthmus/Jovian.
macro_rules! capped_precompile {
    ($(#[$attr:meta])* $name:ident, $max:expr, $halt:ident, $inner:path) => {
        $(#[$attr])*
        pub fn $name(
            evm: &mut Evm<'_, BaseEvmTypes>,
            message: &Message<BaseEvmTypes>,
            gas: &mut GasTracker,
        ) -> PrecompileResult {
            let input = evm.message_input(message);
            if input.len() > $max {
                return Err(PrecompileHalt::$halt.into());
            }
            $inner(input, gas)
        }
    };
}

impl BaseEvmTypes {
    capped_precompile!(
        /// bn254 pairing with the Granite input cap.
        run_bn254_pair_granite,
        BN254_PAIR_GRANITE_MAX,
        Bn254PairLength,
        bn254::pair::run_istanbul
    );
    capped_precompile!(
        /// bn254 pairing with the Jovian input cap.
        run_bn254_pair_jovian,
        BN254_PAIR_JOVIAN_MAX,
        Bn254PairLength,
        bn254::pair::run_istanbul
    );
    capped_precompile!(
        /// BLS12-381 G1 MSM with the Isthmus input cap.
        run_bls_g1_msm_isthmus,
        BLS_G1_MSM_ISTHMUS_MAX,
        Bls12381G1MsmInputLength,
        bls12_381::g1_msm::run
    );
    capped_precompile!(
        /// BLS12-381 G1 MSM with the Jovian input cap.
        run_bls_g1_msm_jovian,
        BLS_G1_MSM_JOVIAN_MAX,
        Bls12381G1MsmInputLength,
        bls12_381::g1_msm::run
    );
    capped_precompile!(
        /// BLS12-381 G2 MSM with the Isthmus input cap.
        run_bls_g2_msm_isthmus,
        BLS_G2_MSM_ISTHMUS_MAX,
        Bls12381G2MsmInputLength,
        bls12_381::g2_msm::run
    );
    capped_precompile!(
        /// BLS12-381 G2 MSM with the Jovian input cap.
        run_bls_g2_msm_jovian,
        BLS_G2_MSM_JOVIAN_MAX,
        Bls12381G2MsmInputLength,
        bls12_381::g2_msm::run
    );
    capped_precompile!(
        /// BLS12-381 pairing with the Isthmus input cap.
        run_bls_pairing_isthmus,
        BLS_PAIRING_ISTHMUS_MAX,
        Bls12381PairingInputLength,
        bls12_381::pairing::run
    );
    capped_precompile!(
        /// BLS12-381 pairing with the Jovian input cap.
        run_bls_pairing_jovian,
        BLS_PAIRING_JOVIAN_MAX,
        Bls12381PairingInputLength,
        bls12_381::pairing::run
    );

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
            map.insert(Precompile::new(
                BN254_PAIR_ADDRESS,
                PrecompileId::Bn254Pairing,
                Self::run_bn254_pair_jovian,
            ));
        } else if spec.is_feature_enabled(BaseFeature::Bn254PairingInputLimit) {
            map.insert(Precompile::new(
                BN254_PAIR_ADDRESS,
                PrecompileId::Bn254Pairing,
                Self::run_bn254_pair_granite,
            ));
        }

        // BLS12-381 MSM/pairing input caps: present from Isthmus (Prague BLS), tightened at Jovian.
        if spec.is_feature_enabled(BaseFeature::TightBlsInputLimits) {
            map.insert(Precompile::new(
                BLS12_G1_MSM_ADDRESS,
                PrecompileId::Bls12G1Msm,
                Self::run_bls_g1_msm_jovian,
            ));
            map.insert(Precompile::new(
                BLS12_G2_MSM_ADDRESS,
                PrecompileId::Bls12G2Msm,
                Self::run_bls_g2_msm_jovian,
            ));
            map.insert(Precompile::new(
                BLS12_PAIRING_ADDRESS,
                PrecompileId::Bls12Pairing,
                Self::run_bls_pairing_jovian,
            ));
        } else if spec.is_feature_enabled(BaseFeature::BlsInputLimits) {
            map.insert(Precompile::new(
                BLS12_G1_MSM_ADDRESS,
                PrecompileId::Bls12G1Msm,
                Self::run_bls_g1_msm_isthmus,
            ));
            map.insert(Precompile::new(
                BLS12_G2_MSM_ADDRESS,
                PrecompileId::Bls12G2Msm,
                Self::run_bls_g2_msm_isthmus,
            ));
            map.insert(Precompile::new(
                BLS12_PAIRING_ADDRESS,
                PrecompileId::Bls12Pairing,
                Self::run_bls_pairing_isthmus,
            ));
        }

        precompiles
    }

    /// Returns the full Base precompile provider for `spec`: the static set of
    /// [`Self::precompiles`] plus the stateful native precompiles, gated exactly like the revm
    /// `BasePrecompiles` — the B-20 factory and tokens, the policy registry, and the activation
    /// registry from **Beryl**, and the Base transaction `TxContext` and `NonceManager` from **Cobalt**,
    /// wired with [`BerylPrecompileMetricsObserver`].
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

    use base_common_genesis::BaseUpgrade;
    use base_common_precompiles::ActivationRegistryStorage;
    use evm2::{
        env::BlockEnv,
        evm::{InMemoryDB, precompile::PrecompileProvider},
    };

    use super::*;

    /// The RIP-7212 secp256r1 `P256VERIFY` precompile address.
    const P256_ADDRESS: Address = address!("0x0000000000000000000000000000000000000100");

    /// Builds a minimal EVM at `upgrade`, which the capped precompile fns read their input
    /// through.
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

    /// Builds a message carrying `input` bytes, for driving a precompile.
    fn message(input: Vec<u8>) -> Message<BaseEvmTypes> {
        Message::<BaseEvmTypes> {
            input: alloy_primitives::Bytes::from(input).into(),
            ..Default::default()
        }
    }

    #[test]
    fn bn254_pairing_granite_cap_halts_oversized_input() {
        let mut gas = GasTracker::new(u64::MAX);
        let mut evm = evm(BaseUpgrade::Granite);
        // One byte over the Granite cap halts before doing any pairing work.
        let over = message(vec![0u8; BN254_PAIR_GRANITE_MAX + 1]);
        let err = BaseEvmTypes::run_bn254_pair_granite(&mut evm, &over, &mut gas).unwrap_err();
        assert_eq!(err.as_halt(), Some(&PrecompileHalt::Bn254PairLength));
    }

    #[test]
    fn bn254_pairing_jovian_cap_halts_oversized_input() {
        // The Jovian cap is tighter than Granite: an input between the two caps is allowed under
        // Granite but halts under the Jovian variant.
        let mut gas = GasTracker::new(u64::MAX);
        let mut evm = evm(BaseUpgrade::Jovian);
        let over = message(vec![0u8; BN254_PAIR_JOVIAN_MAX + 1]);
        let err = BaseEvmTypes::run_bn254_pair_jovian(&mut evm, &over, &mut gas).unwrap_err();
        assert_eq!(err.as_halt(), Some(&PrecompileHalt::Bn254PairLength));
    }

    #[test]
    fn bls_pairing_isthmus_cap_halts_oversized_input() {
        let mut gas = GasTracker::new(u64::MAX);
        let mut evm = evm(BaseUpgrade::Isthmus);
        let over = message(vec![0u8; BLS_PAIRING_ISTHMUS_MAX + 1]);
        let err = BaseEvmTypes::run_bls_pairing_isthmus(&mut evm, &over, &mut gas).unwrap_err();
        assert_eq!(err.as_halt(), Some(&PrecompileHalt::Bls12381PairingInputLength));
    }

    #[test]
    fn cap_constants_match_the_revm_reference() {
        // Pin every input cap to the revm `base-common-precompiles` source of truth so the two
        // engines can never silently diverge on the OP-stack calldata-size bounds.
        assert_eq!(BN254_PAIR_GRANITE_MAX, base_common_precompiles::GRANITE_MAX_INPUT_SIZE);
        assert_eq!(BN254_PAIR_JOVIAN_MAX, base_common_precompiles::JOVIAN_MAX_INPUT_SIZE);
        assert_eq!(BLS_G1_MSM_ISTHMUS_MAX, base_common_precompiles::ISTHMUS_G1_MSM_MAX_INPUT_SIZE);
        assert_eq!(BLS_G1_MSM_JOVIAN_MAX, base_common_precompiles::JOVIAN_G1_MSM_MAX_INPUT_SIZE);
        assert_eq!(BLS_G2_MSM_ISTHMUS_MAX, base_common_precompiles::ISTHMUS_G2_MSM_MAX_INPUT_SIZE);
        assert_eq!(BLS_G2_MSM_JOVIAN_MAX, base_common_precompiles::JOVIAN_G2_MSM_MAX_INPUT_SIZE);
        assert_eq!(
            BLS_PAIRING_ISTHMUS_MAX,
            base_common_precompiles::ISTHMUS_PAIRING_MAX_INPUT_SIZE
        );
        assert_eq!(BLS_PAIRING_JOVIAN_MAX, base_common_precompiles::JOVIAN_PAIRING_MAX_INPUT_SIZE);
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
        let mut msg = message(vec![0xf8, 0x51, 0xa4, 0x40]);
        msg.call_target = ActivationRegistryStorage::ADDRESS;
        msg.destination = ActivationRegistryStorage::ADDRESS;

        let out = provider
            .execute(&mut evm, &msg, &mut gas)
            .expect("activation registry is registered at Beryl")
            .expect("admin() succeeds");
        assert_eq!(out.bytes().len(), 32);
        assert_eq!(Address::from_slice(&out.bytes()[12..]), admin);
        assert!(BerylPrecompileMetricsObserver::recorded_calls_for_test() > 0);
    }
}
