//! Precompile entry point for the asset B-20 variant.

#[cfg(feature = "revm")]
use alloy_evm::precompiles::DynPrecompile;
use alloy_primitives::{Address, Bytes};
use base_common_genesis::BaseUpgrade;
use base_precompile_storage::{BasePrecompileError, PrecompileResult, StorageCtx};

use crate::{
    B20AssetStorage, B20AssetToken, PolicyRegistryStorage, PolicyVersions, PrecompileCallObserver,
};
#[cfg(feature = "revm")]
use crate::{PrecompileCallRecorder, UpgradeGatedStorageFeatures, macros::base_precompile};

/// Entry point for the asset B-20 token precompile.
#[derive(Debug)]
pub struct B20AssetPrecompile;

impl B20AssetPrecompile {
    /// Precompile identifier prefix reported to the execution engine.
    pub const ID: &'static str = "B20AssetToken";

    /// Observes and dispatches one call to the [`B20AssetToken`] at `token_address`, gated to the
    /// version active at `upgrade`.
    pub fn run<O>(
        ctx: StorageCtx<'_>,
        calldata: &[u8],
        token_address: Address,
        upgrade: BaseUpgrade,
        observer: O,
    ) -> PrecompileResult
    where
        O: PrecompileCallObserver,
    {
        let Some(version) = PolicyVersions::from_base_upgrade(upgrade) else {
            return BasePrecompileError::Revert(Bytes::new()).into_precompile_result(0, 0);
        };
        B20AssetToken::with_storage_and_policy(
            B20AssetStorage::from_address(token_address, ctx),
            PolicyRegistryStorage::new(ctx),
            version,
        )
        .dispatch_with_observer(ctx, calldata, upgrade, observer)
    }

    /// Returns a revm [`DynPrecompile`] that observes and dispatches to [`B20AssetToken`] logic
    /// at `token_address`, gated to the version active at `upgrade`.
    #[cfg(feature = "revm")]
    pub fn create_precompile_with_observer<O>(
        token_address: Address,
        upgrade: BaseUpgrade,
        observer: O,
    ) -> DynPrecompile
    where
        O: PrecompileCallObserver,
    {
        let storage_features = UpgradeGatedStorageFeatures::from_upgrade(upgrade);
        let min_gas = PrecompileCallRecorder::<O>::call_base_gas(upgrade);
        base_precompile!(
            Self::ID,
            storage_features: storage_features,
            min_gas: min_gas,
            |ctx, calldata| Self::run(ctx, calldata, token_address, upgrade, observer.clone())
        )
    }
}
