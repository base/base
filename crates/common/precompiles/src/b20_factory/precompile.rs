//! Precompile entry point for the `B20Factory`.

#[cfg(feature = "revm")]
use alloy_evm::precompiles::{DynPrecompile, PrecompilesMap};
#[cfg(feature = "revm")]
use base_common_genesis::BaseUpgrade;

#[cfg(feature = "revm")]
use crate::{
    B20FactoryStorage, PrecompileCallObserver, PrecompileCallRecorder, UpgradeGatedStorageFeatures,
    macros::base_precompile,
};

/// Entry point for the `B20Factory` precompile.
#[derive(Debug, Default, Clone, Copy)]
pub struct B20Factory;

impl B20Factory {
    /// Precompile identifier reported to the execution engine.
    pub const ID: &'static str = "B20Factory";
}

#[cfg(feature = "revm")]
impl B20Factory {
    /// Installs the `B20Factory` precompile with an observer, gated to the version active
    /// at `upgrade`.
    pub fn install_with_observer<O>(
        precompiles: &mut PrecompilesMap,
        upgrade: BaseUpgrade,
        observer: O,
    ) where
        O: PrecompileCallObserver,
    {
        precompiles.extend_precompiles(core::iter::once((
            B20FactoryStorage::ADDRESS,
            Self::precompile_with_observer(upgrade, observer),
        )));
    }

    /// Creates the revm precompile wrapper for `B20Factory` with an observer, gated to the
    /// version active at `upgrade`.
    pub fn precompile_with_observer<O>(upgrade: BaseUpgrade, observer: O) -> DynPrecompile
    where
        O: PrecompileCallObserver,
    {
        let storage_features = UpgradeGatedStorageFeatures::from_upgrade(upgrade);
        let min_gas = PrecompileCallRecorder::<O>::call_base_gas(upgrade);
        base_precompile!(
            Self::ID,
            storage_features: storage_features,
            min_gas: min_gas,
            |ctx, calldata| B20FactoryStorage::new(ctx).dispatch_with_observer(
                ctx, calldata, upgrade, observer.clone(),
            )
        )
    }
}
