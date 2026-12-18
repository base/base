//! Stablecoin fixtures and variant-specific golden cases.
use alloy_primitives::{B256, Bytes, U256};
use alloy_sol_types::{SolCall, SolValue};
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    B20_MAX_SUPPLY_CAP, B20StablecoinInit, B20StablecoinStorage, B20StablecoinToken, B20TokenRole,
    FakePolicyAccounting, IB20Stablecoin, NoopPrecompileCallObserver, PolicyVersions,
    StablecoinVersions,
};
use base_precompile_storage::{
    BasePrecompileError, HashMapStorageProvider, PrecompileResult, StorageCtx,
};

use super::token::{Suite, TokenVariant};
use crate::common::{
    ADMIN, ALICE, BOB, CHAIN_ID, TOKEN, anvil_owner, assert_token_root as assert_root,
    signed_permit, storage_at, u,
};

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
        let version = StablecoinVersions::from_base_upgrade(upgrade)
            .expect("the suite's upgrade activates a token version");
        version.implementation().domain_separator(&token, CHAIN_ID).unwrap()
    }

    fn grant_first_admin(self, ctx: StorageCtx<'_>, upgrade: BaseUpgrade) {
        Self::token(ctx, upgrade, FakePolicyAccounting::new())
            .grant_role_unchecked(B20TokenRole::DefaultAdmin.id(), ADMIN, TOKEN, upgrade)
            .unwrap();
    }
}

impl Suite<StablecoinVariant> {
    // computed reads

    pub(crate) fn golden_read_currency(&self) {
        let mut s = self.fresh();
        let out = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Stablecoin::currencyCall {}.abi_encode(),
            )
            .unwrap();
        assert_eq!(out, Bytes::from(CURRENCY.abi_encode()));
        assert_root("read_currency", s, self.roots.fresh);
    }

    /// V2 `permit` charges the fixed ECRECOVER-equivalent recovery cost (`PermitArgs::RECOVER_GAS`,
    /// 3000) on the real provider. The `.route(...)` path bills no calldata gas — that lives in
    /// `dispatch_with_observer` — so the observed `gas_deducted()` is exactly the recovery charge. The
    /// V1 golden pins this at `0`; that metered/unmetered contrast is the point of this pair.
    pub(crate) fn golden_permit_charges_recovery_gas(&self) {
        let mut s = self.fresh();
        let owner = anvil_owner();
        let calldata = signed_permit(
            self.domain_separator(&mut self.fresh()),
            U256::ZERO,
            owner,
            BOB,
            u(500),
            U256::MAX,
        )
        .abi_encode();
        s.set_caller(owner);
        StorageCtx::enter(&mut s, |ctx| {
            self.variant.route(ctx, self.upgrade, FakePolicyAccounting::new(), &calldata, true)
        })
        .expect("permit must succeed");
        assert_eq!(
            s.gas_deducted(),
            3000,
            "permit must charge the fixed ECRECOVER-equivalent cost"
        );
    }
}
