//! Base precompile set selection.

use alloy_primitives::Address;
use base_common_precompiles::{PrecompileCallObserver, PrecompilesMap};

use crate::{BaseEvmTypes, BasePrecompiles, BaseSpecId, BerylPrecompileMetricsObserver};

impl BaseEvmTypes {
    /// Installs all active precompiles without a network-specific admin override.
    pub fn precompiles(spec: BaseSpecId) -> PrecompilesMap<Self> {
        Self::precompiles_with_admin(spec, None)
    }

    /// Installs the native dispatch layer with the network's activation admin.
    pub fn precompiles_with_admin(
        spec: BaseSpecId,
        activation_admin_address: Option<Address>,
    ) -> PrecompilesMap<Self> {
        Self::precompiles_with_observer(
            spec,
            activation_admin_address,
            BerylPrecompileMetricsObserver,
        )
    }

    /// Installs active native contracts and reports their calls through `observer`.
    pub fn precompiles_with_observer(
        spec: BaseSpecId,
        activation_admin_address: Option<Address>,
        observer: impl PrecompileCallObserver,
    ) -> PrecompilesMap<Self> {
        BasePrecompiles::new_with_spec(spec)
            .with_activation_admin_address(activation_admin_address)
            .install_with_observer(observer)
    }
}

#[cfg(test)]
mod tests {
    use alloc::{vec, vec::Vec};

    use alloy_eips::eip8141::{LEANSPHINCS_VERIFIER, SECP256K1_VERIFIER};
    use alloy_primitives::address;
    use base_common_genesis::BaseUpgrade;
    use base_common_precompiles::{
        GRANITE_MAX_INPUT_SIZE as BN254_PAIR_GRANITE_MAX,
        ISTHMUS_PAIRING_MAX_INPUT_SIZE as BLS_PAIRING_ISTHMUS_MAX,
        JOVIAN_MAX_INPUT_SIZE as BN254_PAIR_JOVIAN_MAX,
    };
    use evm2::{
        Evm, Precompiles,
        env::BlockEnv,
        evm::InMemoryDB,
        interpreter::{GasTracker, Message},
        precompile::PrecompileProvider,
        precompiles::PrecompileHalt,
    };

    use super::*;
    const BN254_PAIR_ADDRESS: Address = address!("0x0000000000000000000000000000000000000008");
    const BLS12_G1_MSM_ADDRESS: Address = address!("0x000000000000000000000000000000000000000c");
    const BLS12_G2_MSM_ADDRESS: Address = address!("0x000000000000000000000000000000000000000e");
    const BLS12_PAIRING_ADDRESS: Address = address!("0x000000000000000000000000000000000000000f");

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
    fn protocol_verifiers_are_not_callable_precompiles() {
        // Bogota dispatches these inside PROOF frames only, never via the warm CALL table.
        for upgrade in [BaseUpgrade::Everest, BaseUpgrade::Zenith] {
            let precompiles = BaseEvmTypes::precompiles(BaseSpecId::new(upgrade));
            for address in [SECP256K1_VERIFIER, LEANSPHINCS_VERIFIER] {
                assert!(!precompiles.contains(&address));
            }
        }
    }

    #[test]
    fn p256_absent_before_fjord() {
        let precompiles = BaseEvmTypes::precompiles(BaseSpecId::new(BaseUpgrade::Ecotone));
        assert!(!precompiles.contains(&P256_ADDRESS), "no P256 before Fjord");
    }

    #[test]
    fn p256_present_from_fjord() {
        for upgrade in [BaseUpgrade::Fjord, BaseUpgrade::Granite, BaseUpgrade::Isthmus] {
            let precompiles = BaseEvmTypes::precompiles(BaseSpecId::new(upgrade));
            assert!(precompiles.contains(&P256_ADDRESS), "P256 present at {upgrade:?}",);
        }
    }

    #[test]
    fn p256_present_at_azul_via_osaka() {
        // Azul maps to Osaka, where `Precompiles::base` already installs the Osaka-priced P256.
        let precompiles = BaseEvmTypes::precompiles(BaseSpecId::new(BaseUpgrade::Azul));
        assert!(precompiles.contains(&P256_ADDRESS), "P256 present at Azul");
    }

    /// Builds a message carrying `input` bytes, for driving a precompile.
    fn message(call_target: Address, input: Vec<u8>) -> Message<BaseEvmTypes> {
        Message::<BaseEvmTypes> {
            call_target,
            input: alloy_primitives::Bytes::from(input).into(),
            ..Default::default()
        }
    }

    #[test]
    fn bn254_pairing_granite_cap_halts_oversized_input() {
        let mut gas = GasTracker::new(u64::MAX);
        let mut evm = evm(BaseUpgrade::Granite);
        // One byte over the Granite cap halts before doing any pairing work.
        let over = message(BN254_PAIR_ADDRESS, vec![0u8; BN254_PAIR_GRANITE_MAX + 1]);
        let err = BaseEvmTypes::precompiles(evm.config_spec_id())
            .execute(&mut evm, &over, &mut gas)
            .unwrap()
            .unwrap_err();
        assert_eq!(err.as_halt(), Some(&PrecompileHalt::Bn254PairLength));
    }

    #[test]
    fn bn254_pairing_jovian_cap_halts_oversized_input() {
        // The Jovian cap is tighter than Granite: an input between the two caps is allowed under
        // Granite but halts under the Jovian variant.
        let mut gas = GasTracker::new(u64::MAX);
        let mut evm = evm(BaseUpgrade::Jovian);
        let over = message(BN254_PAIR_ADDRESS, vec![0u8; BN254_PAIR_JOVIAN_MAX + 1]);
        let err = BaseEvmTypes::precompiles(evm.config_spec_id())
            .execute(&mut evm, &over, &mut gas)
            .unwrap()
            .unwrap_err();
        assert_eq!(err.as_halt(), Some(&PrecompileHalt::Bn254PairLength));
    }

    #[test]
    fn bls_pairing_isthmus_cap_halts_oversized_input() {
        let mut gas = GasTracker::new(u64::MAX);
        let mut evm = evm(BaseUpgrade::Isthmus);
        let over = message(BLS12_PAIRING_ADDRESS, vec![0u8; BLS_PAIRING_ISTHMUS_MAX + 1]);
        let err = BaseEvmTypes::precompiles(evm.config_spec_id())
            .execute(&mut evm, &over, &mut gas)
            .unwrap()
            .unwrap_err();
        assert_eq!(err.as_halt(), Some(&PrecompileHalt::Bls12381PairingInputLength));
    }

    #[test]
    fn base_precompiles_install_bn254_and_bls_caps() {
        // Granite installs the bn254 pairing cap; Isthmus additionally installs the BLS caps.
        let map = BaseEvmTypes::precompiles(BaseSpecId::new(BaseUpgrade::Isthmus));

        for address in
            [BN254_PAIR_ADDRESS, BLS12_G1_MSM_ADDRESS, BLS12_G2_MSM_ADDRESS, BLS12_PAIRING_ADDRESS]
        {
            assert!(map.contains(&address), "expected a precompile at {address}");
        }
    }
}
