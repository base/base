//! Stablecoin fixtures and variant-specific golden cases.
use alloy_primitives::Bytes;
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    B20_MAX_SUPPLY_CAP, B20StablecoinInit, B20StablecoinStorage, B20StablecoinToken,
    FakePolicyAccounting, NoopPrecompileCallObserver, PolicyVersions, StablecoinVersions,
};
use base_precompile_storage::{BasePrecompileError, HashMapStorageProvider, StorageCtx};

use super::token::TokenVariant;
use crate::common::{TOKEN, storage_at};

const CURRENCY: &str = "USD";

#[derive(Clone, Copy, Debug)]
pub(crate) struct StablecoinVariant;

impl StablecoinVariant {
    fn token<'a>(
        ctx: StorageCtx<'a>,
        upgrade: BaseUpgrade,
        policy: FakePolicyAccounting,
    ) -> B20StablecoinToken<B20StablecoinStorage<'a>, FakePolicyAccounting> {
        let policy_version = PolicyVersions::from_base_upgrade(upgrade)
            .expect("the suite's upgrade activates a policy version");
        B20StablecoinToken::with_storage_and_policy(Self::storage(ctx), policy, policy_version)
    }
}

impl TokenVariant for StablecoinVariant {
    type Storage<'a> = B20StablecoinStorage<'a>;

    fn storage(ctx: StorageCtx<'_>) -> Self::Storage<'_> {
        B20StablecoinStorage::from_address(TOKEN, ctx)
    }

    fn fresh(upgrade: BaseUpgrade, name: &str, symbol: &str) -> HashMapStorageProvider {
        let mut storage = storage_at(upgrade);
        StorageCtx::enter(&mut storage, |ctx| {
            let mut token = Self::storage(ctx);
            token
                .initialize(B20StablecoinInit {
                    name: name.into(),
                    symbol: symbol.into(),
                    supply_cap: B20_MAX_SUPPLY_CAP,
                    currency: CURRENCY.into(),
                })
                .expect("initialize stablecoin");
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
        let Some(version) = StablecoinVersions::from_base_upgrade(upgrade) else {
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
