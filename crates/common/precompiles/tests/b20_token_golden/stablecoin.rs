//! Stablecoin fixtures and variant-specific golden cases.
use alloy_primitives::{B256, Bytes, U256};
use alloy_sol_types::{SolCall, SolValue};
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    B20_MAX_SUPPLY_CAP, B20StablecoinInit, B20StablecoinStorage, B20StablecoinToken, B20TokenRole,
    FakePolicyAccounting, IB20, IB20Stablecoin, NoopPrecompileCallObserver, PolicyVersions,
    StablecoinVersions, TokenAccounting,
};
use base_precompile_storage::{
    BasePrecompileError, HashMapStorageProvider, PrecompileResult, StorageCtx,
};

use super::token::{Suite, TokenVariant, make_seizable};
use crate::common::{
    ADMIN, ALICE, BOB, CHAIN_ID, MEMO, TOKEN, allow0, anvil_owner,
    assert_token_root as assert_root, bless_or_assert_gas, fund, give_role, seize_receiver_policy,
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

    pub(crate) fn golden_gas_footprints(&self) {
        let mut actual = self.balance_gas();
        actual.push((
            "seize",
            self.gas(
                |t| {
                    fund(t, ALICE, u(100));
                    give_role(t, B20TokenRole::Seize.id(), ADMIN);
                    make_seizable(t);
                },
                ADMIN,
                seize_receiver_policy(BOB),
                IB20::seizeWithMemoCall { from: ALICE, to: BOB, amount: u(40), memo: MEMO }
                    .abi_encode(),
            ),
        ));
        actual.extend(self.config_gas());
        actual.extend([
            (
                "transfer_with_memo",
                self.gas(
                    |t| fund(t, ALICE, u(100)),
                    ALICE,
                    FakePolicyAccounting::new(),
                    IB20::transferWithMemoCall { to: BOB, amount: u(30), memo: MEMO }.abi_encode(),
                ),
            ),
            (
                "transfer_from_with_memo",
                self.gas(
                    |t| {
                        fund(t, ALICE, u(100));
                        t.set_allowance(ALICE, BOB, u(40)).unwrap();
                    },
                    BOB,
                    FakePolicyAccounting::new(),
                    IB20::transferFromWithMemoCall {
                        from: ALICE,
                        to: BOB,
                        amount: u(30),
                        memo: MEMO,
                    }
                    .abi_encode(),
                ),
            ),
            (
                "mint_with_memo",
                self.gas(
                    |_t| {},
                    ADMIN,
                    allow0(BOB),
                    IB20::mintWithMemoCall { to: BOB, amount: u(100), memo: MEMO }.abi_encode(),
                ),
            ),
            (
                "burn_with_memo",
                self.gas(
                    |t| {
                        fund(t, ALICE, u(100));
                        give_role(t, B20TokenRole::Burn.id(), ALICE);
                    },
                    ALICE,
                    FakePolicyAccounting::new(),
                    IB20::burnWithMemoCall { amount: u(40), memo: MEMO }.abi_encode(),
                ),
            ),
            (
                "renounce_role",
                self.gas(
                    |t| give_role(t, B20TokenRole::Mint.id(), ALICE),
                    ALICE,
                    FakePolicyAccounting::new(),
                    IB20::renounceRoleCall {
                        role: B20TokenRole::Mint.id(),
                        callerConfirmation: ALICE,
                    }
                    .abi_encode(),
                ),
            ),
            (
                "renounce_last_admin",
                self.gas(
                    |t| give_role(t, B20TokenRole::DefaultAdmin.id(), ADMIN),
                    ADMIN,
                    FakePolicyAccounting::new(),
                    IB20::renounceLastAdminCall {}.abi_encode(),
                ),
            ),
            (
                "permit",
                self.gas(
                    |_t| {},
                    anvil_owner(),
                    FakePolicyAccounting::new(),
                    signed_permit(
                        self.domain_separator(&mut self.fresh()),
                        U256::ZERO,
                        anvil_owner(),
                        BOB,
                        u(500),
                        U256::MAX,
                    )
                    .abi_encode(),
                ),
            ),
        ]);

        let expected: &[(&str, (u64, u64, u64))] = &[
            ("transfer", (3, 2, 0)),
            ("transfer_from", (4, 3, 0)),
            ("approve", (0, 1, 0)),
            ("mint", (5, 2, 0)),
            ("burn", (4, 2, 0)),
            ("burn_blocked", (4, 2, 0)),
            ("seize", (6, 2, 0)),
            ("pause", (1, 1, 0)),
            ("unpause", (1, 1, 0)),
            ("update_supply_cap", (2, 1, 0)),
            ("update_name", (1, 1, 0)),
            ("update_symbol", (1, 1, 0)),
            ("update_contract_uri", (1, 1, 0)),
            ("grant_role", (1, 1, 0)),
            ("revoke_role", (1, 1, 0)),
            ("set_role_admin", (1, 1, 0)),
            ("update_policy", (2, 1, 0)),
            ("transfer_with_memo", (3, 2, 0)),
            ("transfer_from_with_memo", (4, 3, 0)),
            ("mint_with_memo", (5, 2, 0)),
            ("burn_with_memo", (4, 2, 0)),
            ("renounce_role", (1, 1, 0)),
            ("renounce_last_admin", (4, 2, 0)),
            ("permit", (3, 2, 5)),
        ];

        bless_or_assert_gas(&actual, expected);
    }

    /// `emit_memo` only pushes a `Memo` event — no SLOAD/SSTORE/KECCAK256 — so every `*WithMemo` op's
    /// storage-access footprint must exactly match its base op's. Checked as a live relationship
    /// (not just two pinned tuples that happen to agree): a future change that makes `emit_memo`
    /// storage-touching would fail this even if both `golden_gas_footprints` pins were updated
    /// consistently but incorrectly.
    pub(crate) fn golden_gas_footprint_memo_variants_add_no_storage_cost(&self) {
        let transfer = self.gas(
            |t| fund(t, ALICE, u(100)),
            ALICE,
            FakePolicyAccounting::new(),
            IB20::transferCall { to: BOB, amount: u(30) }.abi_encode(),
        );
        let transfer_with_memo = self.gas(
            |t| fund(t, ALICE, u(100)),
            ALICE,
            FakePolicyAccounting::new(),
            IB20::transferWithMemoCall { to: BOB, amount: u(30), memo: MEMO }.abi_encode(),
        );
        assert_eq!(transfer, transfer_with_memo, "transferWithMemo must cost exactly transfer");

        let mint_setup = |_t: &mut B20StablecoinStorage<'_>| {};
        let mint = self.gas(
            mint_setup,
            ADMIN,
            allow0(BOB),
            IB20::mintCall { to: BOB, amount: u(100) }.abi_encode(),
        );
        let mint_with_memo = self.gas(
            mint_setup,
            ADMIN,
            allow0(BOB),
            IB20::mintWithMemoCall { to: BOB, amount: u(100), memo: MEMO }.abi_encode(),
        );
        assert_eq!(mint, mint_with_memo, "mintWithMemo must cost exactly mint");

        let burn_setup = |t: &mut B20StablecoinStorage<'_>| {
            fund(t, ALICE, u(100));
            give_role(t, B20TokenRole::Burn.id(), ALICE);
        };
        let burn = self.gas(
            burn_setup,
            ALICE,
            FakePolicyAccounting::new(),
            IB20::burnCall { amount: u(40) }.abi_encode(),
        );
        let burn_with_memo = self.gas(
            burn_setup,
            ALICE,
            FakePolicyAccounting::new(),
            IB20::burnWithMemoCall { amount: u(40), memo: MEMO }.abi_encode(),
        );
        assert_eq!(burn, burn_with_memo, "burnWithMemo must cost exactly burn");
    }

    /// `seize_with_memo` shares `move_balance` with `transfer` — both write exactly the two balance
    /// slots and nothing else — so their SSTORE counts must match even though `seize` performs
    /// strictly more SLOADs (role + seizable + receiver-policy guards on top of the balance reads).
    /// A future change that made seize write anything beyond the balance move (e.g. an extra
    /// per-account counter) would silently escape `golden_gas_footprints`' independent pins but
    /// fail this relationship.
    pub(crate) fn golden_gas_footprint_seize_writes_no_more_than_transfer(&self) {
        let transfer = self.gas(
            |t| fund(t, ALICE, u(100)),
            ALICE,
            FakePolicyAccounting::new(),
            IB20::transferCall { to: BOB, amount: u(30) }.abi_encode(),
        );
        let seize = self.gas(
            |t| {
                fund(t, ALICE, u(100));
                give_role(t, B20TokenRole::Seize.id(), ADMIN);
                make_seizable(t);
            },
            ADMIN,
            seize_receiver_policy(BOB),
            IB20::seizeWithMemoCall { from: ALICE, to: BOB, amount: u(30), memo: MEMO }
                .abi_encode(),
        );
        assert_eq!(seize.1, transfer.1, "seize and transfer must write the same number of slots");
        assert!(
            seize.0 >= transfer.0,
            "seize must read at least as much as transfer (extra guards)"
        );
    }
}
