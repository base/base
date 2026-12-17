//! Precompile entry point for the `B20Factory`.

use base_common_genesis::BaseUpgrade;

use crate::{
    B20FactoryStorage, DynPrecompile, PrecompileCallObserver, PrecompilesMap,
    UpgradeGatedStorageFeatures, macros::base_precompile,
};

/// Entry point for the `B20Factory` precompile.
#[derive(Debug, Default, Clone, Copy)]
pub struct B20Factory;

impl B20Factory {
    /// Precompile identifier reported to the execution engine.
    pub const ID: &'static str = "B20Factory";

    /// Installs the `B20Factory` precompile with an observer, gated to the version active
    /// at `upgrade`.
    pub fn install_with_observer<T: evm2::EvmTypes, O>(
        precompiles: &mut PrecompilesMap<T>,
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

    /// Creates the evm2 precompile wrapper for `B20Factory` with an observer, gated to the
    /// version active at `upgrade`.
    pub fn precompile_with_observer<T: evm2::EvmTypes, O>(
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
            |ctx, calldata| B20FactoryStorage::new(ctx).dispatch_with_observer(
                ctx, calldata, upgrade, observer.clone(),
            )
        )
    }
}
