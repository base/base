use alloy_primitives::Address;
use base_common_chains::BaseUpgradeExt;
use base_common_genesis::{BaseFeature, BaseUpgrade};
use base_precompile_storage::StorageFeatures;
use evm2::{EvmTypes, Precompiles, SpecId, precompiles::P256VERIFY};

use crate::{
    ActivationAdminConfig, ActivationRegistry, B20Factory, BasePrecompileSpec, BerylLookup,
    NoopPrecompileCallObserver, PolicyRegistryPrecompile, PrecompileCallObserver, PrecompilesMap,
    UpgradeGatedStorageFeatures, bls12_381, bn254_pair,
};

/// Fork selection and native precompile configuration for an EVM2 provider.
#[derive(Debug, Clone)]
pub struct BasePrecompiles<S = BaseUpgrade> {
    spec: S,
    activation_admin_address: Option<Address>,
}
impl<S: BasePrecompileSpec> BasePrecompiles<S> {
    /// Selects the upgrade without installing native precompiles.
    pub const fn new_with_spec(spec: S) -> Self {
        Self { spec, activation_admin_address: None }
    }

    /// Sets the activation registry admin address.
    #[must_use = "with_activation_admin_address returns a new BasePrecompiles value"]
    pub const fn with_activation_admin_address(
        mut self,
        activation_admin_address: Option<Address>,
    ) -> Self {
        self.activation_admin_address = activation_admin_address;
        self
    }

    /// Returns the activation registry admin address.
    pub const fn activation_admin_address(&self) -> Option<Address> {
        self.activation_admin_address
    }

    /// Returns the persistent-storage features selected by this Base upgrade.
    pub fn storage_features(&self) -> StorageFeatures {
        UpgradeGatedStorageFeatures::from_upgrade(self.spec.upgrade())
    }

    /// Converts a Base upgrade into its Ethereum precompile spec.
    pub fn eth_spec(upgrade: BaseUpgrade) -> SpecId {
        upgrade.into_eth_spec()
    }

    /// Ethereum table with Base's fork-specific cryptographic precompiles.
    pub fn precompiles<T: EvmTypes>(&self) -> Precompiles<T> {
        let upgrade = self.spec.upgrade();
        let mut stock = Precompiles::base(Self::eth_spec(upgrade));
        if upgrade.is_feature_enabled(BaseFeature::Rip7212Precompile)
            && !upgrade.is_feature_enabled(BaseFeature::RepricedP256Precompile)
        {
            stock.as_map_mut().insert(P256VERIFY());
        }
        if upgrade.is_feature_enabled(BaseFeature::TightBn254PairingInputLimit) {
            stock.as_map_mut().insert(bn254_pair::jovian());
        } else if upgrade.is_feature_enabled(BaseFeature::Bn254PairingInputLimit) {
            stock.as_map_mut().insert(bn254_pair::granite());
        }
        if upgrade.is_feature_enabled(BaseFeature::TightBlsInputLimits) {
            for p in [
                bls12_381::jovian_g1_msm(),
                bls12_381::jovian_g2_msm(),
                bls12_381::jovian_pairing(),
            ] {
                stock.as_map_mut().insert(p);
            }
        } else if upgrade.is_feature_enabled(BaseFeature::BlsInputLimits) {
            for p in [
                bls12_381::isthmus_g1_msm(),
                bls12_381::isthmus_g2_msm(),
                bls12_381::isthmus_pairing(),
            ] {
                stock.as_map_mut().insert(p);
            }
        }
        stock
    }
    /// Builds a [`PrecompilesMap`] with all Base precompiles for this spec installed.
    ///
    /// For Beryl and later, this also installs the dynamic token and registry precompiles.
    #[must_use = "install returns the PrecompilesMap containing all installed Base precompiles"]
    pub fn install<T: EvmTypes>(self) -> PrecompilesMap<T> {
        self.install_with_observer(NoopPrecompileCallObserver)
    }

    /// Builds a [`PrecompilesMap`] with all Base precompiles for this spec installed and observed.
    ///
    /// For Beryl and later, this also installs the dynamic token and registry precompiles.
    #[must_use = "install_with_observer returns the PrecompilesMap containing all installed Base precompiles"]
    pub fn install_with_observer<T: EvmTypes, O>(self, observer: O) -> PrecompilesMap<T>
    where
        O: PrecompileCallObserver,
    {
        let mut precompiles = PrecompilesMap::from_static(self.precompiles());
        if self.spec.upgrade().is_feature_enabled(BaseFeature::TokenFactoryPrecompile) {
            B20Factory::install_with_observer(
                &mut precompiles,
                self.spec.upgrade(),
                observer.clone(),
            );
        }
        if self.spec.upgrade().is_feature_enabled(BaseFeature::TokenPrecompiles) {
            BerylLookup::install_with_observer(
                &mut precompiles,
                self.spec.upgrade(),
                observer.clone(),
            );
        }
        if self.spec.upgrade().is_feature_enabled(BaseFeature::PolicyPrecompile) {
            PolicyRegistryPrecompile::install_with_observer(
                &mut precompiles,
                self.spec.upgrade(),
                observer.clone(),
            );
        }
        if self.spec.upgrade().is_feature_enabled(BaseFeature::ActivationRegistry) {
            ActivationRegistry::install_with_observer(
                &mut precompiles,
                ActivationAdminConfig::new(
                    self.activation_admin_address,
                    self.spec.upgrade().is_feature_enabled(BaseFeature::StatefulActivationAdmin),
                ),
                self.spec.upgrade(),
                observer,
            );
        }
        precompiles
    }
}

impl<S: BasePrecompileSpec> Default for BasePrecompiles<S> {
    fn default() -> Self {
        Self::new_with_spec(S::default_precompile_spec())
    }
}

#[cfg(test)]
mod tests {
    use std::vec;

    use alloy_primitives::{Address, B256, address};
    use base_common_genesis::BaseUpgrade;
    use base_precompile_storage::StorageFeatures;
    use evm2::{
        BaseEvmTypes, Evm, PrecompileError, Precompiles, SpecId,
        ethereum::ethereum_tx_registry,
        evm::{InMemoryDB, PrewarmSet},
        interpreter::{GasTracker, Message},
        precompile::PrecompileProvider,
        precompiles::{Precompile, PrecompileResult, modexp, secp256r1},
    };
    use rstest::rstest;

    use crate::{
        ActivationRegistryStorage, B20FactoryStorage, B20Variant, BasePrecompiles,
        PolicyRegistryStorage, bls12_381, bn254_pair,
    };

    type TestPrecompiles = BasePrecompiles<BaseUpgrade>;

    fn encode_length(len: usize) -> [u8; 32] {
        let mut encoded = [0u8; 32];
        encoded[24..].copy_from_slice(&(len as u64).to_be_bytes());
        encoded
    }

    fn oversized_modexp_input() -> Vec<u8> {
        let mut input = Vec::with_capacity(96);
        input.extend_from_slice(&encode_length(MODEXP_LIMIT + 1));
        input.extend_from_slice(&encode_length(0));
        input.extend_from_slice(&encode_length(1));
        input
    }

    fn modexp_input(base_len: usize, exp_len: usize, mod_len: usize) -> Vec<u8> {
        let mut input = Vec::new();
        input.extend_from_slice(&encode_length(base_len));
        input.extend_from_slice(&encode_length(exp_len));
        input.extend_from_slice(&encode_length(mod_len));
        input.extend(vec![1u8; base_len + exp_len + mod_len]);
        input
    }

    fn execute(p: Precompile, input: &[u8], limit: u64) -> (PrecompileResult, u64) {
        let spec = SpecId::OSAKA;
        let mut evm = Evm::<BaseEvmTypes>::new(
            spec,
            Default::default(),
            ethereum_tx_registry(spec),
            InMemoryDB::default(),
            Precompiles::base(spec),
        );
        let message = Message::<BaseEvmTypes> {
            call_target: p.address(),
            destination: p.address(),
            input: alloy_primitives::Bytes::copy_from_slice(input).into(),
            ..Default::default()
        };
        let mut gas = GasTracker::new(limit);
        let output = (p.run())(&mut evm, &message, &mut gas);
        (output, gas.spent())
    }
    #[test]
    fn jovian_limits_apply_through_azul() {
        for upgrade in [BaseUpgrade::Jovian, BaseUpgrade::Azul] {
            let stock = BasePrecompiles::new_with_spec(upgrade).precompiles::<BaseEvmTypes>();
            for (last, limit) in [
                (8, bn254_pair::JOVIAN_MAX_INPUT_SIZE),
                (12, bls12_381::JOVIAN_G1_MSM_MAX_INPUT_SIZE),
                (14, bls12_381::JOVIAN_G2_MSM_MAX_INPUT_SIZE),
                (15, bls12_381::JOVIAN_PAIRING_MAX_INPUT_SIZE),
            ] {
                let p = stock.as_map().get(&Address::with_last_byte(last)).unwrap();
                assert!(execute(p.clone(), &vec![0; limit], u64::MAX).0.is_ok());
                assert!(matches!(
                    execute(p, &vec![0; limit + 1], u64::MAX).0,
                    Err(PrecompileError::Halt(_))
                ));
            }
        }
    }
    #[test]
    fn azul_activates_osaka_pricing() {
        for (upgrade, osaka) in [(BaseUpgrade::Jovian, false), (BaseUpgrade::Azul, true)] {
            let stock = BasePrecompiles::new_with_spec(upgrade).precompiles::<BaseEvmTypes>();
            let p = stock.as_map().get(&P256).unwrap();
            assert_eq!(execute(p, &[], 5000).0.is_err(), osaka);
            let p = stock.as_map().get(&Address::with_last_byte(5)).unwrap();
            assert_eq!(execute(p, &oversized_modexp_input(), u64::MAX).0.is_err(), osaka);
        }
    }
    const P256: Address = address!("0000000000000000000000000000000000000100");
    #[test]
    fn historical_precompile_sets() {
        for &upgrade in BaseUpgrade::VARIANTS {
            let stock = BasePrecompiles::new_with_spec(upgrade).precompiles::<BaseEvmTypes>();
            let eth = Precompiles::<BaseEvmTypes>::base(BasePrecompiles::<BaseUpgrade>::eth_spec(
                upgrade,
            ));
            assert!(eth.as_map().addresses().all(|addr| stock.as_map().contains(&addr)));
            let p256 = !matches!(
                upgrade,
                BaseUpgrade::Bedrock
                    | BaseUpgrade::Regolith
                    | BaseUpgrade::Canyon
                    | BaseUpgrade::Delta
                    | BaseUpgrade::Ecotone
            );
            assert_eq!(stock.as_map().contains(&P256), p256);
            assert_eq!(
                stock.as_map().len(),
                eth.as_map().len() + usize::from(p256 && !eth.as_map().contains(&P256))
            );
        }
    }
    #[test]
    fn default_matches_latest() {
        let latest =
            BasePrecompiles::new_with_spec(BaseUpgrade::LATEST).precompiles::<BaseEvmTypes>();
        let default = TestPrecompiles::default().precompiles::<BaseEvmTypes>();
        assert_eq!(latest.as_map().len(), default.as_map().len());
        assert!(latest.as_map().addresses().all(|addr| default.as_map().contains(&addr)));
    }
    const MODEXP_LIMIT: usize = 1024;
    #[test]
    fn test_modexp_eip7823_boundary() {
        let input_ok = modexp_input(MODEXP_LIMIT, 1, 1);
        assert!(
            modexp::run_osaka(&input_ok, &mut GasTracker::new(u64::MAX)).is_ok(),
            "base_len=1024 should not hit size limit"
        );

        let input_too_large = modexp_input(MODEXP_LIMIT + 1, 1, 1);
        assert!(modexp::run_osaka(&input_too_large, &mut GasTracker::new(u64::MAX)).is_err());
    }

    #[test]
    fn test_modexp_eip7823_all_fields_at_limit() {
        let limit = MODEXP_LIMIT;
        assert!(
            modexp::run_osaka(&modexp_input(limit, limit, limit), &mut GasTracker::new(u64::MAX))
                .is_ok(),
            "all fields at limit should not trigger size error"
        );
    }

    #[test]
    fn test_modexp_eip7883_min_gas_increase() {
        let input = modexp_input(2, 3, 5);
        let mut berlin = GasTracker::new(u64::MAX);
        modexp::run_berlin(&input, &mut berlin).unwrap();
        let mut osaka = GasTracker::new(u64::MAX);
        modexp::run_osaka(&input, &mut osaka).unwrap();

        assert!(berlin.spent() >= 200, "Berlin min gas is 200");
        assert!(osaka.spent() >= 500, "Osaka min gas is 500");
        assert!(osaka.spent() > berlin.spent(), "Osaka gas should exceed Berlin gas");
    }

    #[test]
    fn test_modexp_eip7883_larger_input_gas_increase() {
        let input = modexp_input(32, 32, 32);
        let mut berlin = GasTracker::new(u64::MAX);
        modexp::run_berlin(&input, &mut berlin).unwrap();
        let mut osaka = GasTracker::new(u64::MAX);
        modexp::run_osaka(&input, &mut osaka).unwrap();
        assert!(osaka.spent() > berlin.spent());
    }

    #[test]
    fn test_p256verify_osaka_exact_gas() {
        let mut osaka = GasTracker::new(6900);
        secp256r1::run_osaka(&[], &mut osaka).unwrap();
        assert_eq!(osaka.remaining(), 0);
        assert!(secp256r1::run_osaka(&[], &mut GasTracker::new(6899)).is_err());
        let mut original = GasTracker::new(6900);
        secp256r1::run(&[], &mut original).unwrap();
        assert_eq!(original.spent() * 2, osaka.spent());
    }
    #[test]
    fn moves_are_atomic_and_preserve_fork_warmth() {
        let mut provider =
            BasePrecompiles::new_with_spec(BaseUpgrade::Beryl).install::<BaseEvmTypes>();
        let source = B20FactoryStorage::ADDRESS;
        let destination = Address::repeat_byte(0x42);
        let id = provider.get(&source).unwrap();
        assert!(
            provider.move_precompiles(&[(source, destination), (destination, source)]).is_err()
        );
        assert!(provider.contains(&source));
        assert!(!provider.contains(&destination));
        provider.move_precompiles(&[(source, destination)]).unwrap();
        assert_eq!(provider.get(&destination), Some(id));
        assert!(!provider.contains(&source));
        let mut warm = PrewarmSet::new();
        provider.warm_addresses(&mut warm);
        assert!(warm.is_warm(&source));
        assert!(!warm.is_warm(&destination));
    }

    #[test]
    fn install_preserves_base_precompile_set() {
        let precompiles =
            BasePrecompiles::new_with_spec(BaseUpgrade::Jovian).install::<BaseEvmTypes>();

        assert!(precompiles.get(&Address::with_last_byte(8)).is_some());
        assert!(precompiles.get(&P256).is_some());
    }

    // Static table only. Factory, lookup, and registries
    // are registered later by install() / install_with_observer().
    #[rstest]
    #[case::beryl(BaseUpgrade::Beryl)]
    #[case::cobalt(BaseUpgrade::Cobalt)]
    fn new_with_spec_omits_dynamic_precompiles(#[case] spec: BaseUpgrade) {
        let precompiles = BasePrecompiles::new_with_spec(spec);
        let stock = precompiles.precompiles::<BaseEvmTypes>();
        let static_table = stock.as_map();
        let (token, _) =
            B20Variant::Asset.compute_address(Address::repeat_byte(0x11), B256::repeat_byte(0x22));

        assert!(static_table.get(&B20FactoryStorage::ADDRESS).is_none());
        assert!(static_table.get(&token).is_none());
        assert!(static_table.get(&PolicyRegistryStorage::ADDRESS).is_none());
        assert!(static_table.get(&ActivationRegistryStorage::ADDRESS).is_none());
    }

    #[rstest]
    #[case::azul(BaseUpgrade::Azul, false)]
    #[case::beryl(BaseUpgrade::Beryl, true)]
    #[case::cobalt(BaseUpgrade::Cobalt, true)]
    fn install_routes_b20_precompiles_by_fork(#[case] spec: BaseUpgrade, #[case] expected: bool) {
        let precompiles = BasePrecompiles::new_with_spec(spec).install::<BaseEvmTypes>();
        let (token, _) =
            B20Variant::Asset.compute_address(Address::repeat_byte(0x11), B256::repeat_byte(0x22));

        assert_eq!(precompiles.get(&B20FactoryStorage::ADDRESS).is_some(), expected);
        assert_eq!(precompiles.get(&token).is_some(), expected);
        assert!(precompiles.get(&Address::repeat_byte(0x42)).is_none());
    }

    #[rstest]
    #[case::beryl(BaseUpgrade::Beryl, StorageFeatures::Legacy)]
    #[case::cobalt(BaseUpgrade::Cobalt, StorageFeatures::Cobalt)]
    fn storage_features_activate_at_cobalt(
        #[case] spec: BaseUpgrade,
        #[case] expected: StorageFeatures,
    ) {
        assert_eq!(BasePrecompiles::new_with_spec(spec).storage_features(), expected);
    }

    #[test]
    fn activation_registry_is_not_installed_before_beryl() {
        let precompiles =
            BasePrecompiles::new_with_spec(BaseUpgrade::Azul).install::<BaseEvmTypes>();

        assert!(precompiles.get(&ActivationRegistryStorage::ADDRESS).is_none());
    }

    #[test]
    fn activation_registry_is_installed_at_beryl() {
        let precompiles =
            BasePrecompiles::new_with_spec(BaseUpgrade::Beryl).install::<BaseEvmTypes>();

        assert!(precompiles.get(&ActivationRegistryStorage::ADDRESS).is_some());
    }

    #[rstest]
    #[case::cobalt(BaseUpgrade::Cobalt)]
    #[case::denim(BaseUpgrade::Denim)]
    #[case::everest(BaseUpgrade::Everest)]
    fn former_nonce_and_transaction_context_addresses_are_unassigned(#[case] spec: BaseUpgrade) {
        let precompiles = BasePrecompiles::new_with_spec(spec).install::<BaseEvmTypes>();
        assert!(precompiles.get(&address!("813000000000000000000000000000000000aa01")).is_none());
        assert!(precompiles.get(&address!("813000000000000000000000000000000000aa02")).is_none());
    }
}
