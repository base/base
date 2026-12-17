//! Precompile entry point for the activation registry.

use base_common_genesis::BaseUpgrade;

use crate::{
    ActivationAdminConfig, ActivationRegistryStorage, DynPrecompile, NoopPrecompileCallObserver,
    PrecompileCallObserver, PrecompilesMap, UpgradeGatedStorageFeatures, macros::base_precompile,
};

/// Entry point for the activation registry precompile.
#[derive(Debug, Default, Clone, Copy)]
pub struct ActivationRegistry;

impl ActivationRegistry {
    /// Precompile identifier reported to the execution engine.
    pub const ID: &'static str = "ActivationRegistry";

    /// Installs the activation registry precompile with an explicit admin configuration.
    pub fn install_with_config<T: evm2::EvmTypes>(
        precompiles: &mut PrecompilesMap<T>,
        admin_config: ActivationAdminConfig,
        upgrade: BaseUpgrade,
    ) {
        Self::install_with_observer(precompiles, admin_config, upgrade, NoopPrecompileCallObserver);
    }

    /// Installs the activation registry precompile with an observer.
    pub fn install_with_observer<T: evm2::EvmTypes, O>(
        precompiles: &mut PrecompilesMap<T>,
        admin_config: ActivationAdminConfig,
        upgrade: BaseUpgrade,
        observer: O,
    ) where
        O: PrecompileCallObserver,
    {
        precompiles.extend_precompiles(core::iter::once((
            ActivationRegistryStorage::ADDRESS,
            Self::precompile_with_observer(admin_config, upgrade, observer),
        )));
    }

    /// Creates the evm2 precompile wrapper for the activation registry with an observer.
    pub fn precompile_with_observer<T: evm2::EvmTypes, O>(
        admin_config: ActivationAdminConfig,
        upgrade: BaseUpgrade,
        observer: O,
    ) -> DynPrecompile<T>
    where
        O: PrecompileCallObserver,
    {
        let storage_features = UpgradeGatedStorageFeatures::from_upgrade(upgrade);
        base_precompile!(
            Self::ID,
            storage_features: storage_features,
            |ctx, calldata| ActivationRegistryStorage::new(ctx).dispatch_with_observer(
                ctx, calldata, admin_config, upgrade, observer.clone(),
            )
        )
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::Address;
    use base_common_genesis::BaseUpgrade;
    use evm2::Precompiles;

    use crate::{
        ActivationAdminConfig, ActivationRegistry, ActivationRegistryStorage,
        NoopPrecompileCallObserver, PrecompilesMap,
    };

    #[test]
    fn install_accepts_static_fallback_admin() {
        let mut precompiles = PrecompilesMap::from_static(Precompiles::<evm2::BaseEvmTypes>::base(
            evm2::SpecId::CANCUN,
        ));

        ActivationRegistry::install_with_observer(
            &mut precompiles,
            ActivationAdminConfig::static_fallback(Some(Address::repeat_byte(0x11))),
            BaseUpgrade::Beryl,
            NoopPrecompileCallObserver,
        );

        assert!(precompiles.get(&ActivationRegistryStorage::ADDRESS).is_some());
    }
}
