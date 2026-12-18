//! Asset fixtures and variant-specific golden cases.
use alloy_primitives::{B256, Bytes, U256, keccak256};
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    AssetVersions, B20_MAX_SUPPLY_CAP, B20AssetInit, B20AssetStorage, B20AssetToken, B20TokenRole,
    FakePolicyAccounting, NoopPrecompileCallObserver, PolicyVersions,
};
use base_precompile_storage::{
    BasePrecompileError, HashMapStorageProvider, PrecompileResult, StorageCtx,
};

use super::token::TokenVariant;
use crate::common::{ADMIN, CHAIN_ID, TOKEN, storage_at};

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

    fn dispatch(
        self,
        ctx: StorageCtx<'_>,
        upgrade: BaseUpgrade,
        calldata: &[u8],
        at: BaseUpgrade,
    ) -> PrecompileResult {
        Self::token(ctx, upgrade, FakePolicyAccounting::new()).dispatch(ctx, calldata, at)
    }

    fn dispatch_with_observer(
        self,
        ctx: StorageCtx<'_>,
        upgrade: BaseUpgrade,
        calldata: &[u8],
        at: BaseUpgrade,
    ) -> PrecompileResult {
        Self::token(ctx, upgrade, FakePolicyAccounting::new()).dispatch_with_observer(
            ctx,
            calldata,
            at,
            NoopPrecompileCallObserver,
        )
    }

    fn domain_separator(self, ctx: StorageCtx<'_>, upgrade: BaseUpgrade) -> B256 {
        let token = Self::token(ctx, upgrade, FakePolicyAccounting::new());
        let version = AssetVersions::from_base_upgrade(upgrade)
            .expect("the suite's upgrade activates a token version");
        version.implementation().domain_separator(&token, CHAIN_ID).unwrap()
    }

    fn grant_first_admin(self, ctx: StorageCtx<'_>, upgrade: BaseUpgrade) {
        Self::token(ctx, upgrade, FakePolicyAccounting::new())
            .grant_role_unchecked(B20TokenRole::DefaultAdmin.id(), ADMIN, TOKEN, upgrade)
            .unwrap();
    }
}
