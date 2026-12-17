//! Entry point for the `PolicyRegistry` precompile.

use base_common_genesis::BaseUpgrade;

use crate::{
    DynPrecompile, NoopPrecompileCallObserver, PolicyRegistryStorage, PrecompileCallObserver,
    PrecompilesMap, UpgradeGatedStorageFeatures, macros::base_precompile,
};

/// EVM entry point for the `PolicyRegistry` precompile.
#[derive(Debug, Default, Clone, Copy)]
pub struct PolicyRegistryPrecompile;

impl PolicyRegistryPrecompile {
    /// Precompile identifier reported to the execution engine.
    pub const ID: &'static str = "PolicyRegistryPrecompile";

    /// Installs the `PolicyRegistryPrecompile` precompile, gated to the version active at
    /// `upgrade`.
    pub fn install<T: evm2::EvmTypes>(precompiles: &mut PrecompilesMap<T>, upgrade: BaseUpgrade) {
        Self::install_with_observer(precompiles, upgrade, NoopPrecompileCallObserver);
    }

    /// Installs the `PolicyRegistryPrecompile` precompile with an observer, gated to the
    /// version active at `upgrade`.
    pub fn install_with_observer<T: evm2::EvmTypes, O>(
        precompiles: &mut PrecompilesMap<T>,
        upgrade: BaseUpgrade,
        observer: O,
    ) where
        O: PrecompileCallObserver,
    {
        precompiles.extend_precompiles(core::iter::once((
            PolicyRegistryStorage::ADDRESS,
            Self::precompile_with_observer(upgrade, observer),
        )));
    }

    /// Creates the evm2 precompile wrapper for `PolicyRegistryPrecompile`, gated to the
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
            |ctx, calldata| PolicyRegistryStorage::new(ctx).dispatch_with_observer(
                ctx, calldata, upgrade, observer.clone(),
            )
        )
    }
}
