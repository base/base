//! Base precompile provider integration.

use crate::BaseSpecId;

/// Base precompile provider for the Base EVM spec.
pub type BasePrecompiles = base_common_precompiles::BasePrecompiles<BaseSpecId>;

#[cfg(test)]
mod tests {
    use alloc::{sync::Arc, vec, vec::Vec};
    use core::sync::atomic::{AtomicUsize, Ordering};

    use alloy_evm::{
        EvmEnv, EvmFactory, EvmInternals,
        precompiles::{Precompile, PrecompileInput},
    };
    use alloy_primitives::{Address, B256, U256};
    use base_common_precompiles::{
        ActivationRegistryStorage, B20FactoryStorage, B20Variant, PRECOMPILE_CALL_BASE_GAS,
        PolicyRegistryStorage, PrecompileCallMetric, PrecompileCallObserver, PrecompileCallOutcome,
    };
    use revm::{
        context::{BlockEnv, CfgEnv},
        database::EmptyDB,
        precompile::{PrecompileHalt, PrecompileOutput, bn254, modexp, secp256r1},
        primitives::eip7823,
    };

    use super::*;
    use crate::{BaseEvmFactory, BaseUpgrade};

    /// Counts the calls the per-call recorder reports, to observe whether dispatch ran at all.
    #[derive(Debug, Clone, Default)]
    struct CountingObserver {
        calls: Arc<AtomicUsize>,
    }

    impl PrecompileCallObserver for CountingObserver {
        fn record_call(&self, _call: &PrecompileCallMetric, _outcome: &PrecompileCallOutcome) {
            self.calls.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// The five Base native precompiles that dispatch through the per-call recorder.
    fn native_precompile_addresses() -> [Address; 5] {
        let token = |variant: B20Variant| {
            variant.compute_address(Address::repeat_byte(0x11), B256::repeat_byte(0x22)).0
        };
        [
            ActivationRegistryStorage::ADDRESS,
            PolicyRegistryStorage::ADDRESS,
            B20FactoryStorage::ADDRESS,
            token(B20Variant::Asset),
            token(B20Variant::Stablecoin),
        ]
    }

    /// Calls the native precompile at `address` with empty calldata and a `gas` budget at
    /// `upgrade`. Returns the output and the number of calls the recorder reported.
    fn call_native_precompile(
        upgrade: BaseUpgrade,
        address: Address,
        gas: u64,
    ) -> (PrecompileOutput, usize) {
        call_native_precompile_from(upgrade, address, address, gas)
    }

    /// Like [`call_native_precompile`], but executes the code at `address` in the context of
    /// `target`. A `target` other than `address` is a DELEGATECALL or CALLCODE.
    fn call_native_precompile_from(
        upgrade: BaseUpgrade,
        address: Address,
        target: Address,
        gas: u64,
    ) -> (PrecompileOutput, usize) {
        let spec = BaseSpecId::new(upgrade);
        let mut evm = BaseEvmFactory::default().create_evm(
            EmptyDB::default(),
            EvmEnv::new(CfgEnv::new_with_spec(spec), BlockEnv::default()),
        );
        let observer = CountingObserver::default();
        let precompiles =
            BasePrecompiles::new_with_spec(spec).install_with_observer(observer.clone());
        let precompile = precompiles.get(&address).expect("native precompile installed");
        let output = precompile
            .call(PrecompileInput {
                data: &[],
                gas,
                caller: Address::ZERO,
                value: U256::ZERO,
                is_static: false,
                target_address: target,
                bytecode_address: address,
                reservoir: 0,
                internals: EvmInternals::from_context(&mut evm.inner.ctx),
            })
            .expect("native precompile must not fatally error");
        (output, observer.calls.load(Ordering::SeqCst))
    }

    /// From Everest every native precompile call pays the fixed base cost; Denim pays nothing extra.
    #[test]
    fn everest_charges_call_base_gas_on_every_native_precompile() {
        for address in native_precompile_addresses() {
            let (denim, _) = call_native_precompile(BaseUpgrade::Denim, address, 1_000_000);
            let (everest, _) = call_native_precompile(BaseUpgrade::Everest, address, 1_000_000);
            assert!(!denim.is_halt() && !everest.is_halt(), "{address}");
            assert_eq!(everest.gas_used - denim.gas_used, PRECOMPILE_CALL_BASE_GAS, "{address}");
        }
    }

    /// From Everest a call that cannot pay the base cost halts out of gas before dispatch, so the
    /// recorder never runs. Before Everest the same call still dispatches.
    #[test]
    fn call_below_base_gas_halts_before_dispatch_from_everest() {
        let gas = PRECOMPILE_CALL_BASE_GAS - 1;
        for address in native_precompile_addresses() {
            let (everest, everest_calls) =
                call_native_precompile(BaseUpgrade::Everest, address, gas);
            assert_eq!(everest.halt_reason(), Some(&PrecompileHalt::OutOfGas), "{address}");
            assert_eq!(everest_calls, 0, "{address}");

            let (_, denim_calls) = call_native_precompile(BaseUpgrade::Denim, address, gas);
            assert_eq!(denim_calls, 1, "{address}");
        }
    }

    /// Exactly the base cost is enough to enter dispatch from Everest.
    #[test]
    fn call_with_exact_base_gas_dispatches_from_everest() {
        for address in native_precompile_addresses() {
            let (_, calls) =
                call_native_precompile(BaseUpgrade::Everest, address, PRECOMPILE_CALL_BASE_GAS);
            assert_eq!(calls, 1, "{address}");
        }
    }

    /// From Everest a rejected DELEGATECALL or CALLCODE also pays the base cost, and one that
    /// cannot pay halts out of gas. Before Everest the rejection is free.
    #[test]
    fn delegatecall_rejection_charges_call_base_gas_from_everest() {
        let caller = Address::repeat_byte(0x77);
        for address in native_precompile_addresses() {
            let (denim, _) =
                call_native_precompile_from(BaseUpgrade::Denim, address, caller, 1_000_000);
            let (everest, everest_calls) =
                call_native_precompile_from(BaseUpgrade::Everest, address, caller, 1_000_000);
            assert!(denim.is_revert() && everest.is_revert(), "{address}");
            assert_eq!(denim.gas_used, 0, "{address}");
            assert_eq!(everest.gas_used, PRECOMPILE_CALL_BASE_GAS, "{address}");
            assert_eq!(everest_calls, 0, "{address}");

            let (short, _) = call_native_precompile_from(
                BaseUpgrade::Everest,
                address,
                caller,
                PRECOMPILE_CALL_BASE_GAS - 1,
            );
            assert_eq!(short.halt_reason(), Some(&PrecompileHalt::OutOfGas), "{address}");
        }
    }

    fn encode_length(len: usize) -> [u8; 32] {
        let mut encoded = [0u8; 32];
        encoded[24..].copy_from_slice(&(len as u64).to_be_bytes());
        encoded
    }

    fn oversized_modexp_input() -> Vec<u8> {
        let mut input = Vec::with_capacity(96);
        input.extend_from_slice(&encode_length(eip7823::INPUT_SIZE_LIMIT + 1));
        input.extend_from_slice(&encode_length(0));
        input.extend_from_slice(&encode_length(1));
        input
    }

    #[test]
    fn base_spec_id_selects_jovian_precompile_limits() {
        let precompiles = BasePrecompiles::new_with_spec(BaseSpecId::new(BaseUpgrade::Jovian));
        let bn254_pair = precompiles.precompiles().get(&bn254::pair::ADDRESS).unwrap();

        let input = vec![0u8; 81_984 + bn254::PAIR_ELEMENT_LEN];
        let result = bn254_pair.execute(&input, u64::MAX, 0);
        assert!(
            matches!(&result, Ok(output) if output.halt_reason().is_some()),
            "expected halt for oversized bn254 pair input, got {result:?}"
        );
    }

    #[test]
    fn base_spec_id_selects_azul_osaka_precompile_rules() {
        let jovian_precompiles =
            BasePrecompiles::new_with_spec(BaseSpecId::new(BaseUpgrade::Jovian));
        let azul_precompiles = BasePrecompiles::new_with_spec(BaseSpecId::new(BaseUpgrade::Azul));

        let jovian_p256 =
            jovian_precompiles.precompiles().get(secp256r1::P256VERIFY.address()).unwrap();
        let azul_p256 =
            azul_precompiles.precompiles().get(secp256r1::P256VERIFY_OSAKA.address()).unwrap();

        assert!(jovian_p256.execute(&[], 5_000, 0).is_ok());
        let azul_result = azul_p256.execute(&[], 5_000, 0);
        assert!(
            matches!(&azul_result, Ok(output) if output.halt_reason().is_some()),
            "expected halt for azul p256, got {azul_result:?}"
        );

        let azul_modexp = azul_precompiles.precompiles().get(modexp::OSAKA.address()).unwrap();
        let modexp_result = azul_modexp.execute(&oversized_modexp_input(), u64::MAX, 0);
        assert!(
            matches!(&modexp_result, Ok(output) if output.halt_reason().is_some()),
            "expected halt for oversized modexp, got {modexp_result:?}"
        );
    }
}
