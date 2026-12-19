//! Asset fixtures and variant-specific golden cases.
use alloy_primitives::{B256, Bytes, U256, keccak256};
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    AssetVersions, B20_MAX_SUPPLY_CAP, B20AssetInit, B20AssetStorage, B20AssetToken,
    FakePolicyAccounting, NoopPrecompileCallObserver, PolicyVersions,
};
use base_precompile_storage::{BasePrecompileError, HashMapStorageProvider, StorageCtx};

use super::token::TokenVariant;
use crate::common::{TOKEN, storage_at};

const DECIMALS: u8 = 6;

/// The asset operator role id: `keccak256("OPERATOR_ROLE")` (V1 pins this equality).
pub(crate) fn operator_role() -> B256 {
    keccak256("OPERATOR_ROLE")
}

/// Advances the provider's block timestamp, for maturity/scheduling assertions.
pub(crate) const fn warp(storage: &mut HashMapStorageProvider, ts: U256) {
    storage.set_timestamp(ts);
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct AssetVariant;

impl AssetVariant {
    fn token<'a>(
        ctx: StorageCtx<'a>,
        upgrade: BaseUpgrade,
        policy: FakePolicyAccounting,
    ) -> B20AssetToken<B20AssetStorage<'a>, FakePolicyAccounting> {
        let policy_version = PolicyVersions::from_base_upgrade(upgrade)
            .expect("the suite's upgrade activates a policy version");
        B20AssetToken::with_storage_and_policy(Self::storage(ctx), policy, policy_version)
    }
}

impl TokenVariant for AssetVariant {
    type Storage<'a> = B20AssetStorage<'a>;

    fn storage(ctx: StorageCtx<'_>) -> Self::Storage<'_> {
        B20AssetStorage::from_address(TOKEN, ctx)
    }

    fn fresh(upgrade: BaseUpgrade, name: &str, symbol: &str) -> HashMapStorageProvider {
        let mut storage = storage_at(upgrade);
        StorageCtx::enter(&mut storage, |ctx| {
            let mut token = Self::storage(ctx);
            token
                .initialize(B20AssetInit {
                    name: name.into(),
                    symbol: symbol.into(),
                    supply_cap: B20_MAX_SUPPLY_CAP,
                    multiplier: U256::ZERO, // factory INITIAL_MULTIPLIER: physical zero, getter returns WAD
                    decimals: DECIMALS,
                })
                .expect("initialize asset");
        });
        storage
    }

    fn route(
        self,
        ctx: StorageCtx<'_>,
        upgrade: BaseUpgrade,
        policy: FakePolicyAccounting,
        calldata: &[u8],
        privileged: bool,
    ) -> Result<Bytes, BasePrecompileError> {
        let Some(version) = AssetVersions::from_base_upgrade(upgrade) else {
            return Err(BasePrecompileError::Revert(Bytes::new()));
        };
        Self::token(ctx, upgrade, policy).route(
            ctx,
            calldata,
            version,
            privileged,
            NoopPrecompileCallObserver,
        )
    }
}
