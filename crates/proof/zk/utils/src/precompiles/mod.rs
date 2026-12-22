//! EVM2 precompiles with proof guest cycle tracking.

use alloc::vec::Vec;

use alloy_primitives::Address;
use base_common_evm2::{BaseEvmTypes, BaseSpecId};
use base_common_precompiles::{BaseEvm2Precompiles, PrecompileCallObserver};
use evm2::{
    Evm, PrecompileError,
    evm::PrewarmSet,
    interpreter::{GasTracker, Message},
    precompile::{PrecompileOutput, PrecompileProvider},
    precompiles::{MovePrecompileError, PrecompileId},
};

mod custom;
pub use custom::CustomCrypto;

mod factory;
pub use factory::ZkvmBaseEvmFactory;

/// Names emitted with a `precompile-` prefix in `zkVM` `cycle-tracker-report` events.
pub mod cycle_tracker {
    /// Individual tracker names without the `precompile-` prefix.
    pub mod names {
        /// BN254 addition.
        pub const BN_ADD: &str = "bn-add";
        /// BN254 scalar multiplication.
        pub const BN_MUL: &str = "bn-mul";
        /// BN254 pairing check.
        pub const BN_PAIR: &str = "bn-pair";
        /// ECDSA recovery.
        pub const EC_RECOVER: &str = "ec-recover";
        /// P-256 signature verification.
        pub const P256_VERIFY: &str = "p256-verify";
        /// KZG point evaluation.
        pub const KZG_EVAL: &str = "kzg-eval";
    }
}

/// Get the cycle tracker name for a precompile by its ID.
/// Returns None if the precompile is not accelerated/tracked.
#[cfg(any(test, target_os = "zkvm"))]
#[inline]
const fn get_precompile_tracker_name(id: &PrecompileId) -> Option<&'static str> {
    match id {
        PrecompileId::Bn254Add => Some(cycle_tracker::names::BN_ADD),
        PrecompileId::Bn254Mul => Some(cycle_tracker::names::BN_MUL),
        PrecompileId::Bn254Pairing => Some(cycle_tracker::names::BN_PAIR),
        PrecompileId::EcRec => Some(cycle_tracker::names::EC_RECOVER),
        PrecompileId::P256Verify => Some(cycle_tracker::names::P256_VERIFY),
        PrecompileId::KzgPointEvaluation => Some(cycle_tracker::names::KZG_EVAL),
        _ => None,
    }
}

/// SP1 cycle-tracker observer for Base-native precompile operations.
#[derive(Debug, Default, Clone, Copy)]
pub struct Sp1CycleObserver;

impl PrecompileCallObserver for Sp1CycleObserver {
    const RECORDS_CALLS: bool = false;

    fn start(&self, label: &'static str) {
        let _ = label;
        #[cfg(target_os = "zkvm")]
        println!("cycle-tracker-report-start: {label}");
    }

    fn end(&self, label: &'static str) {
        let _ = label;
        #[cfg(target_os = "zkvm")]
        println!("cycle-tracker-report-end: {label}");
    }
}

/// Base precompiles with guest cycle accounting for accelerated cryptography.
pub struct BaseZkvmPrecompiles {
    inner: BaseEvm2Precompiles<BaseEvmTypes, Sp1CycleObserver>,
    spec: BaseSpecId,
    #[cfg(target_os = "zkvm")]
    trackers: Vec<(Address, PrecompileId)>,
}

impl core::fmt::Debug for BaseZkvmPrecompiles {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BaseZkvmPrecompiles").field("spec", &self.spec).finish_non_exhaustive()
    }
}

impl BaseZkvmPrecompiles {
    /// Installs the active fork's precompiles.
    pub fn new_with_spec(spec: BaseSpecId) -> Self {
        Self::new_with_spec_and_activation_admin_address(spec, None)
    }

    /// Installs Base-native operation tracking and accelerated cryptography tracking.
    pub fn new_with_spec_and_activation_admin_address(
        spec: BaseSpecId,
        admin: Option<Address>,
    ) -> Self {
        let inner = BaseEvmTypes::native_precompiles_with_observer(spec, admin, Sp1CycleObserver);
        Self {
            #[cfg(target_os = "zkvm")]
            trackers: inner.precompile_ids(),
            inner,
            spec,
        }
    }

    /// Rebuilds the provider for the configured registry admin.
    pub fn with_activation_admin_address(self, admin: Option<Address>) -> Self {
        Self::new_with_spec_and_activation_admin_address(self.spec, admin)
    }
}

impl PrecompileProvider<BaseEvmTypes> for BaseZkvmPrecompiles {
    fn addresses(&self) -> Vec<Address> {
        self.inner.addresses()
    }

    fn warm_addresses(&self, warm: &mut PrewarmSet) {
        self.inner.warm_addresses(warm);
    }

    fn precompile_ids(&self) -> Vec<(Address, PrecompileId)> {
        self.inner.precompile_ids()
    }

    fn contains(&self, address: &Address) -> bool {
        self.inner.contains(address)
    }

    fn move_precompiles(
        &mut self,
        moves: &[(Address, Address)],
    ) -> Result<(), MovePrecompileError> {
        self.inner.move_precompiles(moves)?;
        #[cfg(target_os = "zkvm")]
        {
            self.trackers = self.inner.precompile_ids();
        }
        Ok(())
    }

    fn execute(
        &mut self,
        evm: &mut Evm<'_, BaseEvmTypes>,
        message: &Message<BaseEvmTypes>,
        gas: &mut GasTracker,
    ) -> Option<Result<PrecompileOutput, PrecompileError>> {
        #[cfg(target_os = "zkvm")]
        let tracker = self
            .trackers
            .iter()
            .find(|(address, _)| *address == message.call_target)
            .and_then(|(_, id)| get_precompile_tracker_name(id));
        #[cfg(target_os = "zkvm")]
        if let Some(name) = tracker {
            println!("cycle-tracker-report-start: precompile-{name}");
        }
        let result = self.inner.execute(evm, message, gas);
        #[cfg(target_os = "zkvm")]
        if let Some(name) = tracker {
            println!("cycle-tracker-report-end: precompile-{name}");
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{B256, Bytes, address};
    use alloy_sol_types::SolCall;
    use base_common_genesis::BaseUpgrade;
    use base_common_precompiles::{
        ActivationFeature, ActivationRegistryStorage, B20FactoryStorage, B20Variant,
        IActivationRegistry, PolicyRegistryStorage,
    };
    use base_proof_executor::EvmFactory;
    use evm2::{env::BlockEnv, evm::InMemoryDB};

    use super::*;

    const SHA256: Address = address!("0000000000000000000000000000000000000002");

    fn run(
        upgrade: BaseUpgrade,
        target: Address,
        input: Bytes,
        gas: u64,
    ) -> Option<Result<PrecompileOutput, PrecompileError>> {
        let spec = BaseSpecId::new(upgrade);
        let mut evm = Evm::new(
            spec,
            BlockEnv::<BaseEvmTypes>::default(),
            BaseEvmTypes::tx_registry(spec),
            InMemoryDB::default(),
            BaseEvmTypes::precompiles(spec),
        );
        let message = Message::<BaseEvmTypes> {
            call_target: target,
            destination: Address::ZERO,
            input: input.into(),
            ..Default::default()
        };
        BaseZkvmPrecompiles::new_with_spec(spec).execute(
            &mut evm,
            &message,
            &mut GasTracker::new(gas),
        )
    }

    #[test]
    fn test_precompile_lookup_uses_call_target() {
        let output = run(BaseUpgrade::Bedrock, SHA256, Bytes::from_static(b"test"), u64::MAX)
            .unwrap()
            .unwrap();
        assert_eq!(output.bytes().len(), 32);
    }

    #[test]
    fn test_run_nonexistent_precompile() {
        assert!(
            run(BaseUpgrade::Bedrock, Address::repeat_byte(0xff), Bytes::new(), u64::MAX).is_none()
        );
    }

    #[test]
    fn test_run_out_of_gas() {
        assert!(
            run(BaseUpgrade::Bedrock, SHA256, Bytes::from_static(b"test"), 0)
                .unwrap()
                .unwrap_err()
                .is_oog()
        );
    }

    #[test]
    fn test_run_empty_input() {
        assert!(run(BaseUpgrade::Bedrock, SHA256, Bytes::new(), u64::MAX).unwrap().is_ok());
    }

    // ===== Cycle Tracker Name Tests =====

    #[test]
    fn test_precompile_tracker_name_bn_add() {
        assert_eq!(
            get_precompile_tracker_name(&PrecompileId::Bn254Add),
            Some(cycle_tracker::names::BN_ADD)
        );
    }

    #[test]
    fn test_precompile_tracker_name_bn_mul() {
        assert_eq!(
            get_precompile_tracker_name(&PrecompileId::Bn254Mul),
            Some(cycle_tracker::names::BN_MUL)
        );
    }

    #[test]
    fn test_precompile_tracker_name_bn_pair() {
        assert_eq!(
            get_precompile_tracker_name(&PrecompileId::Bn254Pairing),
            Some(cycle_tracker::names::BN_PAIR)
        );
    }

    #[test]
    fn test_precompile_tracker_name_ecrecover() {
        assert_eq!(
            get_precompile_tracker_name(&PrecompileId::EcRec),
            Some(cycle_tracker::names::EC_RECOVER)
        );
    }

    #[test]
    fn test_precompile_tracker_name_p256verify() {
        assert_eq!(
            get_precompile_tracker_name(&PrecompileId::P256Verify),
            Some(cycle_tracker::names::P256_VERIFY)
        );
    }

    #[test]
    fn test_precompile_tracker_name_kzg_eval() {
        assert_eq!(
            get_precompile_tracker_name(&PrecompileId::KzgPointEvaluation),
            Some(cycle_tracker::names::KZG_EVAL)
        );
    }

    #[test]
    fn test_unknown_precompile_returns_none() {
        // SHA256 is a precompile but not accelerated/tracked
        assert_eq!(get_precompile_tracker_name(&PrecompileId::Sha256), None);
        assert_eq!(get_precompile_tracker_name(&PrecompileId::Identity), None);
    }

    // ===== Consistency Tests =====

    #[test]
    fn test_zkvm_precompiles_match_base_evm_precompiles() {
        for spec in BaseUpgrade::VARIANTS.iter().copied().map(BaseSpecId::new) {
            let base = BaseEvmTypes::native_precompiles(spec, None);
            let guest = BaseZkvmPrecompiles::new_with_spec(spec);
            assert_eq!(base.addresses().len(), guest.addresses().len());
            for address in base.addresses() {
                assert!(guest.contains(&address), "missing {address} at {spec:?}");
            }
        }
    }

    #[test]
    fn test_zkvm_precompiles_match_beryl_dynamic_installation() {
        let (token_address, _) =
            B20Variant::Asset.compute_address(Address::repeat_byte(0x11), B256::repeat_byte(0x22));

        let installed_addresses = [
            B20FactoryStorage::ADDRESS,
            PolicyRegistryStorage::ADDRESS,
            ActivationRegistryStorage::ADDRESS,
            token_address,
        ];

        for (upgrade, expected) in [
            (BaseUpgrade::Azul, false),
            (BaseUpgrade::Beryl, true),
            (BaseUpgrade::Cobalt, true),
            (BaseUpgrade::Denim, true),
            (BaseUpgrade::Everest, true),
            (BaseUpgrade::Zenith, true),
        ] {
            let spec = BaseSpecId::new(upgrade);
            let base_precompiles = BaseEvmTypes::native_precompiles(spec, None);
            let zkvm_precompiles = BaseZkvmPrecompiles::new_with_spec(spec);

            for address in installed_addresses {
                assert_eq!(
                    base_precompiles.contains(&address),
                    expected,
                    "Base EVM install state changed for {address:?} at {upgrade:?}",
                );
                assert_eq!(
                    zkvm_precompiles.contains(&address),
                    expected,
                    "ZKVM install state diverged for {address:?} at {upgrade:?}",
                );
            }
        }
    }

    #[test]
    fn test_azul_uses_osaka_p256verify() {
        let p256 = address!("0000000000000000000000000000000000000100");
        assert!(run(BaseUpgrade::Jovian, p256, Bytes::new(), 5_000).unwrap().is_ok());
        assert!(run(BaseUpgrade::Azul, p256, Bytes::new(), 5_000).unwrap().unwrap_err().is_oog());
    }

    #[test]
    fn zkvm_factory_matches_base_precompiles_with_activation_admin_across_everest() {
        let admin = Address::repeat_byte(0x42);
        let non_admin = Address::repeat_byte(0x43);
        let factory = ZkvmBaseEvmFactory::new_with_activation_admin_address(Some(admin));
        let activate_input: Bytes =
            IActivationRegistry::activateCall { feature: ActivationFeature::B20Asset.id() }
                .abi_encode()
                .into();

        for upgrade in [BaseUpgrade::Denim, BaseUpgrade::Everest] {
            let spec = BaseSpecId::new(upgrade);
            for caller in [admin, non_admin] {
                let mut base_evm = Evm::new(
                    spec,
                    BlockEnv::<BaseEvmTypes>::default(),
                    BaseEvmTypes::tx_registry(spec),
                    InMemoryDB::default(),
                    BaseEvmTypes::native_precompiles(spec, Some(admin)),
                );
                let mut zkvm_evm = Evm::new(
                    spec,
                    BlockEnv::<BaseEvmTypes>::default(),
                    BaseEvmTypes::tx_registry(spec),
                    InMemoryDB::default(),
                    factory.precompiles(spec),
                );
                let message = Message::<BaseEvmTypes> {
                    caller,
                    call_target: ActivationRegistryStorage::ADDRESS,
                    destination: ActivationRegistryStorage::ADDRESS,
                    input: activate_input.clone().into(),
                    ..Default::default()
                };
                let mut base_gas = GasTracker::new(500_000);
                let mut zkvm_gas = GasTracker::new(500_000);
                let base_out = BaseEvmTypes::native_precompiles(spec, Some(admin))
                    .execute(&mut base_evm, &message, &mut base_gas)
                    .unwrap();
                let zkvm_out = factory
                    .precompiles(spec)
                    .execute(&mut zkvm_evm, &message, &mut zkvm_gas)
                    .unwrap();
                assert_eq!(
                    base_out.is_ok(),
                    caller == admin,
                    "{upgrade:?} {caller:?}: admin must succeed and non-admin must revert",
                );
                match (&base_out, &zkvm_out) {
                    (Ok(base), Ok(zkvm)) => {
                        assert_eq!(base.bytes(), zkvm.bytes(), "{upgrade:?} {caller:?}");
                    }
                    (Err(base), Err(zkvm)) => {
                        assert_eq!(
                            format!("{base:?}"),
                            format!("{zkvm:?}"),
                            "{upgrade:?} {caller:?}",
                        );
                    }
                    _ => panic!("{upgrade:?} {caller:?}: base={base_out:?} zkvm={zkvm_out:?}"),
                }
                assert_eq!(base_gas.used(), zkvm_gas.used(), "{upgrade:?} {caller:?}");
            }
        }
    }
}
