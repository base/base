//! Shared token operations and cases. The variant module supplies its concrete storage,
//! ABI router and logic trait. Each version module supplies the fork, metadata and pins.
use alloy_primitives::{Address, B256, Bytes, U256};
use alloy_sol_types::{SolCall, SolError, SolEvent, SolValue};
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    B20_MAX_SUPPLY_CAP, B20PolicyType, B20TokenRole, FakePolicyAccounting, IB20, TokenAccounting,
};
use base_precompile_storage::{
    BasePrecompileError, HashMapStorageProvider, PrecompileResult, StorageCtx,
};

use crate::common::{
    ADMIN, ALICE, BOB, CAROL, CHAIN_ID, MEMO, POLICY_ID, POLICY_ID_2, TOKEN, allow0, anvil_owner,
    assert_token_root as assert_root, bless_or_assert_gas, fund, give_role, last_topic0, ok_true,
    seize_receiver_policy, signed_permit, storage_at, u,
};

/// Operations that need a concrete token holder or a variant-specific ABI router. Each method
/// takes the suite's `upgrade` and derives both the token version and the policy version from
/// it, so privileged and unprivileged calls always route to the same versions.
pub(crate) trait TokenVariant: Copy {
    type Storage<'a>: TokenAccounting;
    fn storage(ctx: StorageCtx<'_>) -> Self::Storage<'_>;
    fn fresh(upgrade: BaseUpgrade, name: &str, symbol: &str) -> HashMapStorageProvider;
    /// Routes `calldata` through the token version active at `upgrade`. Before the token's
    /// introduction fork no version is active, so the resolver-gated path reverts empty.
    fn route(
        self,
        ctx: StorageCtx<'_>,
        upgrade: BaseUpgrade,
        policy: FakePolicyAccounting,
        calldata: &[u8],
        privileged: bool,
    ) -> Result<Bytes, BasePrecompileError>;
    /// Dispatches `calldata` at fork `at` to the token configured for `upgrade`.
    fn dispatch(
        self,
        ctx: StorageCtx<'_>,
        upgrade: BaseUpgrade,
        calldata: &[u8],
        at: BaseUpgrade,
    ) -> PrecompileResult;
    /// Like [`Self::dispatch`], with a no-op call observer.
    fn dispatch_with_observer(
        self,
        ctx: StorageCtx<'_>,
        upgrade: BaseUpgrade,
        calldata: &[u8],
        at: BaseUpgrade,
    ) -> PrecompileResult;
    fn domain_separator(self, ctx: StorageCtx<'_>, upgrade: BaseUpgrade) -> B256;
    fn grant_first_admin(self, ctx: StorageCtx<'_>, upgrade: BaseUpgrade);
}

#[derive(Debug)]
pub(crate) struct Suite<V: TokenVariant> {
    pub variant: V,
    pub upgrade: BaseUpgrade,
    pub name: &'static str,
    pub symbol: &'static str,
    pub roots: Roots,
}

type GasFootprint = (&'static str, (u64, u64, u64));

#[derive(Debug)]
pub(crate) struct Roots {
    pub approve: B256,
    pub burn: B256,
    pub burn_blocked: B256,
    pub burn_with_memo: B256,
    pub fresh: B256,
    pub grant_default_admin: B256,
    pub grant_idempotent: B256,
    pub grant_role: B256,
    pub mint_priv: B256,
    pub mint_unpriv: B256,
    pub mint_with_memo: B256,
    pub pause: B256,
    pub permit: B256,
    pub renounce_last_admin: B256,
    pub renounce_role: B256,
    pub revoke_role: B256,
    pub set_role_admin: B256,
    pub transfer_from_finite: B256,
    pub transfer_from_infinite: B256,
    pub transfer_from_with_memo: B256,
    pub transfer_priv: B256,
    pub transfer_unpriv: B256,
    pub transfer_with_memo: B256,
    pub unpause: B256,
    pub update_contract_uri: B256,
    pub update_name: B256,
    pub update_policy: B256,
    pub update_supply_cap: B256,
    pub update_symbol: B256,
}

/// Configures `from` as seizable (not authorized by `SeizeExempt`) and `to` as an authorized
/// `SeizeReceiver`, using two distinct policy ids so the two scopes are independently exercised.
pub(crate) fn make_seizable(token: &mut impl TokenAccounting) {
    token.set_policy_id(B20PolicyType::SeizeExempt.id(), POLICY_ID).unwrap();
    token.set_policy_id(B20PolicyType::SeizeReceiver.id(), POLICY_ID_2).unwrap();
}

impl<V: TokenVariant> Suite<V> {
    pub(crate) fn fresh(&self) -> HashMapStorageProvider {
        V::fresh(self.upgrade, self.name, self.symbol)
    }

    /// Mutates raw token storage through the accounting port (test setup only).
    pub(crate) fn seed(
        &self,
        storage: &mut HashMapStorageProvider,
        f: impl FnOnce(&mut V::Storage<'_>),
    ) {
        StorageCtx::enter(storage, |ctx| {
            f(&mut V::storage(ctx));
        });
    }

    /// Reads token state through the accounting port.
    pub(crate) fn read<R>(
        &self,
        storage: &mut HashMapStorageProvider,
        f: impl FnOnce(&V::Storage<'_>) -> R,
    ) -> R {
        StorageCtx::enter(storage, |ctx| f(&V::storage(ctx)))
    }

    /// Drives one op through the resolver-gated unprivileged path.
    pub(crate) fn op(
        &self,
        storage: &mut HashMapStorageProvider,
        caller: Address,
        policy: FakePolicyAccounting,
        calldata: Vec<u8>,
    ) -> Result<Bytes, BasePrecompileError> {
        storage.set_caller(caller);
        StorageCtx::enter(storage, |ctx| {
            self.variant.route(ctx, self.upgrade, policy, &calldata, false)
        })
    }

    /// Drives one op with factory-init privilege (guards skipped).
    pub(crate) fn op_privileged(
        &self,
        storage: &mut HashMapStorageProvider,
        caller: Address,
        policy: FakePolicyAccounting,
        calldata: Vec<u8>,
    ) -> Result<Bytes, BasePrecompileError> {
        storage.set_caller(caller);
        StorageCtx::enter(storage, |ctx| {
            self.variant.route(ctx, self.upgrade, policy, &calldata, true)
        })
    }

    /// Runs `calldata` privileged after `setup`, returning `(sload, sstore, keccak256)` counts.
    pub(crate) fn gas(
        &self,
        setup: impl FnOnce(&mut V::Storage<'_>),
        caller: Address,
        policy: FakePolicyAccounting,
        calldata: Vec<u8>,
    ) -> (u64, u64, u64) {
        let mut s = self.fresh();
        self.seed(&mut s, setup);
        // Pinned so multiplier-scheduling calldata (`effectiveAt` etc.) is never accidentally
        // "in the past" relative to the provider's real wall-clock default timestamp.
        s.set_timestamp(U256::ZERO);
        s.reset_counters();
        self.op_privileged(&mut s, caller, policy, calldata)
            .expect("gas-footprint op must succeed");
        (s.counter_sload(), s.counter_sstore(), s.counter_keccak256())
    }

    /// The EIP-712 domain separator for the token at [`TOKEN`] on [`CHAIN_ID`].
    pub(crate) fn domain_separator(&self, storage: &mut HashMapStorageProvider) -> B256 {
        StorageCtx::enter(storage, |ctx| self.variant.domain_separator(ctx, self.upgrade))
    }

    // transfer

    pub(crate) fn golden_transfer_privileged(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| fund(t, ALICE, u(100)));

        let out = self
            .op_privileged(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::transferCall { to: BOB, amount: u(30) }.abi_encode(),
            )
            .unwrap();

        assert_eq!(out, ok_true());
        self.read(&mut s, |t| {
            assert_eq!(t.balance_of(ALICE).unwrap(), u(70));
            assert_eq!(t.balance_of(BOB).unwrap(), u(30));
        });
        assert_eq!(last_topic0(&s), IB20::Transfer::SIGNATURE_HASH);
        assert_root("transfer_privileged", s, self.roots.transfer_priv);
    }

    pub(crate) fn golden_transfer_unprivileged_allowed(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            fund(t, ALICE, u(100));
            t.set_policy_id(B20PolicyType::TransferSender.id(), POLICY_ID).unwrap();
            t.set_policy_id(B20PolicyType::TransferReceiver.id(), POLICY_ID).unwrap();
        });
        // Authorize sender + receiver under the configured policy => guards pass.
        let mut policy = FakePolicyAccounting::new();
        policy.allow(POLICY_ID, ALICE);
        policy.allow(POLICY_ID, BOB);
        let out = self
            .op(&mut s, ALICE, policy, IB20::transferCall { to: BOB, amount: u(10) }.abi_encode())
            .unwrap();

        assert_eq!(out, ok_true());
        self.read(&mut s, |t| {
            assert_eq!(t.balance_of(ALICE).unwrap(), u(90));
            assert_eq!(t.balance_of(BOB).unwrap(), u(10));
        });
        assert_root("transfer_unprivileged", s, self.roots.transfer_unpriv);
    }

    pub(crate) fn golden_transfer_unprivileged_blocked_sender_reverts(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            fund(t, ALICE, u(100));
            // Configure a real sender policy that authorizes nobody => sender blocked.
            t.set_policy_id(B20PolicyType::TransferSender.id(), POLICY_ID).unwrap();
        });
        let err = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::transferCall { to: BOB, amount: u(10) }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::PolicyForbids {
                policyScope: B20PolicyType::TransferSender.id(),
                policyId: POLICY_ID,
            })
        );
    }

    pub(crate) fn golden_transfer_reverts_zero_receiver(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| fund(t, ALICE, u(10)));
        let err = self
            .op_privileged(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::transferCall { to: Address::ZERO, amount: u(1) }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InvalidReceiver { receiver: Address::ZERO })
        );
    }

    pub(crate) fn golden_transfer_reverts_insufficient_balance(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| fund(t, ALICE, u(10)));
        let err = self
            .op_privileged(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::transferCall { to: BOB, amount: u(50) }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InsufficientBalance {
                sender: ALICE,
                balance: u(10),
                needed: u(50),
            })
        );
    }

    pub(crate) fn golden_transfer_reverts_when_paused(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| fund(t, ALICE, u(10)));
        self.op_privileged(
            &mut s,
            ADMIN,
            FakePolicyAccounting::new(),
            IB20::pauseCall { features: vec![IB20::PausableFeature::TRANSFER] }.abi_encode(),
        )
        .unwrap();
        let err = self
            .op_privileged(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::transferCall { to: BOB, amount: u(1) }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::ContractPaused {
                feature: IB20::PausableFeature::TRANSFER
            })
        );
    }

    // transferFrom

    pub(crate) fn golden_transfer_from_finite_allowance_decrements(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            fund(t, ALICE, u(100));
            t.set_allowance(ALICE, BOB, u(40)).unwrap();
        });
        let out = self
            .op_privileged(
                &mut s,
                BOB,
                FakePolicyAccounting::new(),
                IB20::transferFromCall { from: ALICE, to: BOB, amount: u(30) }.abi_encode(),
            )
            .unwrap();

        assert_eq!(out, ok_true());
        self.read(&mut s, |t| {
            assert_eq!(t.allowance(ALICE, BOB).unwrap(), u(10));
            assert_eq!(t.balance_of(BOB).unwrap(), u(30));
        });
        assert_root("transfer_from_finite", s, self.roots.transfer_from_finite);
    }

    pub(crate) fn golden_transfer_from_infinite_allowance_not_decremented(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            fund(t, ALICE, u(100));
            t.set_allowance(ALICE, BOB, U256::MAX).unwrap();
        });
        let out = self
            .op_privileged(
                &mut s,
                BOB,
                FakePolicyAccounting::new(),
                IB20::transferFromCall { from: ALICE, to: BOB, amount: u(30) }.abi_encode(),
            )
            .unwrap();

        assert_eq!(out, ok_true());
        self.read(&mut s, |t| assert_eq!(t.allowance(ALICE, BOB).unwrap(), U256::MAX));
        assert_root("transfer_from_infinite", s, self.roots.transfer_from_infinite);
    }

    pub(crate) fn golden_transfer_from_reverts_insufficient_allowance(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            fund(t, ALICE, u(100));
            t.set_allowance(ALICE, BOB, u(5)).unwrap();
        });
        let err = self
            .op_privileged(
                &mut s,
                BOB,
                FakePolicyAccounting::new(),
                IB20::transferFromCall { from: ALICE, to: BOB, amount: u(30) }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InsufficientAllowance {
                spender: BOB,
                allowance: u(5),
                needed: u(30),
            })
        );
    }

    pub(crate) fn golden_transfer_from_unprivileged_enforces_executor_policy(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            fund(t, ALICE, u(100));
            t.set_allowance(ALICE, BOB, u(40)).unwrap();
        });
        self.seed(&mut s, |t| {
            t.set_policy_id(B20PolicyType::TransferExecutor.id(), POLICY_ID).unwrap();
        });
        // BOB (executor, != from) is not authorized under the executor policy => forbidden.
        let err = self
            .op(
                &mut s,
                BOB,
                FakePolicyAccounting::new(),
                IB20::transferFromCall { from: ALICE, to: CAROL, amount: u(10) }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::PolicyForbids {
                policyScope: B20PolicyType::TransferExecutor.id(),
                policyId: POLICY_ID,
            })
        );
    }

    // approve

    pub(crate) fn golden_approve_sets_allowance_and_emits(&self) {
        let mut s = self.fresh();
        let out = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::approveCall { spender: BOB, amount: u(50) }.abi_encode(),
            )
            .unwrap();

        assert_eq!(out, ok_true());
        self.read(&mut s, |t| assert_eq!(t.allowance(ALICE, BOB).unwrap(), u(50)));
        assert_eq!(last_topic0(&s), IB20::Approval::SIGNATURE_HASH);
        assert_root("approve", s, self.roots.approve);
    }

    pub(crate) fn golden_approve_reverts_zero_spender(&self) {
        let mut s = self.fresh();
        let err = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::approveCall { spender: Address::ZERO, amount: u(1) }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InvalidSpender { spender: Address::ZERO })
        );
    }

    // mint

    pub(crate) fn golden_mint_privileged_still_enforces_receiver_policy(&self) {
        let mut s = self.fresh();
        let mut policy = FakePolicyAccounting::new();
        policy.allow(0, BOB); // MintReceiver enforced even when privileged
        let out = self
            .op_privileged(
                &mut s,
                ADMIN,
                policy,
                IB20::mintCall { to: BOB, amount: u(100) }.abi_encode(),
            )
            .unwrap();

        assert!(out.is_empty());
        self.read(&mut s, |t| {
            assert_eq!(t.balance_of(BOB).unwrap(), u(100));
            assert_eq!(t.total_supply().unwrap(), u(100));
        });
        assert_eq!(last_topic0(&s), IB20::Transfer::SIGNATURE_HASH);
        assert_root("mint_privileged", s, self.roots.mint_priv);
    }

    pub(crate) fn golden_mint_unprivileged_requires_role_and_policy(&self) {
        let mut s = self.fresh();
        // Missing MINT_ROLE => unauthorized.
        let mut policy = FakePolicyAccounting::new();
        policy.allow(0, BOB);
        let err = self
            .op(&mut s, ALICE, policy, IB20::mintCall { to: BOB, amount: u(1) }.abi_encode())
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ALICE,
                neededRole: B20TokenRole::Mint.id(),
            })
        );

        // With MINT_ROLE + authorized receiver => succeeds.
        self.seed(&mut s, |t| give_role(t, B20TokenRole::Mint.id(), ALICE));
        let mut policy = FakePolicyAccounting::new();
        policy.allow(0, BOB);
        let out = self
            .op(&mut s, ALICE, policy, IB20::mintCall { to: BOB, amount: u(75) }.abi_encode())
            .unwrap();

        assert!(out.is_empty());
        self.read(&mut s, |t| assert_eq!(t.balance_of(BOB).unwrap(), u(75)));
        assert_root("mint_unprivileged", s, self.roots.mint_unpriv);
    }

    pub(crate) fn golden_mint_reverts_over_supply_cap(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| t.set_supply_cap(u(50)).unwrap());
        let mut policy = FakePolicyAccounting::new();
        policy.allow(0, BOB);
        let err = self
            .op_privileged(
                &mut s,
                ADMIN,
                policy,
                IB20::mintCall { to: BOB, amount: u(100) }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::SupplyCapExceeded { cap: u(50), attempted: u(100) })
        );
    }

    // burn / burnBlocked

    pub(crate) fn golden_burn_requires_role_then_reduces_supply(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| fund(t, ALICE, u(100)));

        let err = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::burnCall { amount: u(1) }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ALICE,
                neededRole: B20TokenRole::Burn.id(),
            })
        );

        self.seed(&mut s, |t| give_role(t, B20TokenRole::Burn.id(), ALICE));
        let out = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::burnCall { amount: u(40) }.abi_encode(),
            )
            .unwrap();

        assert!(out.is_empty());
        self.read(&mut s, |t| {
            assert_eq!(t.balance_of(ALICE).unwrap(), u(60));
            assert_eq!(t.total_supply().unwrap(), u(60));
        });
        assert_eq!(last_topic0(&s), IB20::Transfer::SIGNATURE_HASH);
        assert_root("burn", s, self.roots.burn);
    }

    pub(crate) fn golden_burn_blocked_destroys_from_blocked_account(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            fund(t, ALICE, u(100));
            // Configure a real transfer-sender policy that does not authorize ALICE => blocked.
            t.set_policy_id(B20PolicyType::TransferSender.id(), POLICY_ID).unwrap();
        });
        // ALICE blocked; privileged skips the role check.
        let out = self
            .op_privileged(
                &mut s,
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::burnBlockedCall { from: ALICE, amount: u(40) }.abi_encode(),
            )
            .unwrap();

        assert!(out.is_empty());
        self.read(&mut s, |t| assert_eq!(t.balance_of(ALICE).unwrap(), u(60)));
        assert_eq!(last_topic0(&s), IB20::BurnedBlocked::SIGNATURE_HASH);
        assert_root("burn_blocked", s, self.roots.burn_blocked);
    }

    pub(crate) fn golden_burn_blocked_reverts_when_not_blocked(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            fund(t, ALICE, u(100));
            t.set_policy_id(B20PolicyType::TransferSender.id(), POLICY_ID).unwrap();
        });
        let mut policy = FakePolicyAccounting::new();
        policy.allow(POLICY_ID, ALICE); // authorized => not blocked
        let err = self
            .op_privileged(
                &mut s,
                ADMIN,
                policy,
                IB20::burnBlockedCall { from: ALICE, amount: u(1) }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20::AccountNotBlocked { account: ALICE }));
    }

    // pause / unpause

    pub(crate) fn golden_pause_sets_feature_bit(&self) {
        let mut s = self.fresh();
        let out = self
            .op_privileged(
                &mut s,
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::pauseCall { features: vec![IB20::PausableFeature::MINT] }.abi_encode(),
            )
            .unwrap();

        assert!(out.is_empty());
        assert_eq!(last_topic0(&s), IB20::Paused::SIGNATURE_HASH);
        assert_root("pause", s, self.roots.pause);
    }

    pub(crate) fn golden_unpause_clears_feature_bit(&self) {
        let mut s = self.fresh();
        self.op_privileged(
            &mut s,
            ADMIN,
            FakePolicyAccounting::new(),
            IB20::pauseCall { features: vec![IB20::PausableFeature::MINT] }.abi_encode(),
        )
        .unwrap();
        let out = self
            .op_privileged(
                &mut s,
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::unpauseCall { features: vec![IB20::PausableFeature::MINT] }.abi_encode(),
            )
            .unwrap();

        assert!(out.is_empty());
        assert_eq!(last_topic0(&s), IB20::Unpaused::SIGNATURE_HASH);
        assert_root("unpause", s, self.roots.unpause);
    }

    pub(crate) fn golden_pause_reverts_empty_feature_set(&self) {
        let mut s = self.fresh();
        let err = self
            .op_privileged(
                &mut s,
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::pauseCall { features: vec![] }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20::EmptyFeatureSet {}));
    }

    pub(crate) fn golden_pause_unprivileged_requires_role(&self) {
        let mut s = self.fresh();
        let err = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::pauseCall { features: vec![IB20::PausableFeature::MINT] }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ALICE,
                neededRole: B20TokenRole::Pause.id(),
            })
        );
    }

    // config / metadata

    pub(crate) fn golden_update_supply_cap(&self) {
        let mut s = self.fresh();
        let out = self
            .op_privileged(
                &mut s,
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::updateSupplyCapCall { newSupplyCap: u(1_000) }.abi_encode(),
            )
            .unwrap();

        assert!(out.is_empty());
        self.read(&mut s, |t| assert_eq!(t.supply_cap().unwrap(), u(1_000)));
        assert_eq!(last_topic0(&s), IB20::SupplyCapUpdated::SIGNATURE_HASH);
        assert_root("update_supply_cap", s, self.roots.update_supply_cap);
    }

    pub(crate) fn golden_update_supply_cap_reverts_below_supply(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| fund(t, ALICE, u(500)));
        let err = self
            .op_privileged(
                &mut s,
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::updateSupplyCapCall { newSupplyCap: u(100) }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InvalidSupplyCap {
                currentSupply: u(500),
                proposedCap: u(100),
            })
        );
    }

    pub(crate) fn golden_update_name_emits_name_and_domain_changed(&self) {
        let mut s = self.fresh();
        let out = self
            .op_privileged(
                &mut s,
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::updateNameCall { newName: "New Name".into() }.abi_encode(),
            )
            .unwrap();

        assert!(out.is_empty());
        self.read(&mut s, |t| assert_eq!(t.name().unwrap(), "New Name"));
        let events = s.get_events(TOKEN);
        assert_eq!(events[events.len() - 2].topics()[0], IB20::NameUpdated::SIGNATURE_HASH);
        assert_eq!(events[events.len() - 1].topics()[0], IB20::EIP712DomainChanged::SIGNATURE_HASH);
        assert_root("update_name", s, self.roots.update_name);
    }

    pub(crate) fn golden_update_symbol(&self) {
        let mut s = self.fresh();
        let out = self
            .op_privileged(
                &mut s,
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::updateSymbolCall { newSymbol: "USDX".into() }.abi_encode(),
            )
            .unwrap();

        assert!(out.is_empty());
        self.read(&mut s, |t| assert_eq!(t.symbol().unwrap(), "USDX"));
        assert_eq!(last_topic0(&s), IB20::SymbolUpdated::SIGNATURE_HASH);
        assert_root("update_symbol", s, self.roots.update_symbol);
    }

    pub(crate) fn golden_update_contract_uri(&self) {
        let mut s = self.fresh();
        let out = self
            .op_privileged(
                &mut s,
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::updateContractURICall { newURI: "ipfs://x".into() }.abi_encode(),
            )
            .unwrap();

        assert!(out.is_empty());
        self.read(&mut s, |t| assert_eq!(t.contract_uri().unwrap(), "ipfs://x"));
        assert_eq!(last_topic0(&s), IB20::ContractURIUpdated::SIGNATURE_HASH);
        assert_root("update_contract_uri", s, self.roots.update_contract_uri);
    }

    // roles

    pub(crate) fn golden_grant_role(&self) {
        let mut s = self.fresh();
        let out = self
            .op_privileged(
                &mut s,
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::grantRoleCall { role: B20TokenRole::Mint.id(), account: ALICE }.abi_encode(),
            )
            .unwrap();

        assert!(out.is_empty());
        self.read(&mut s, |t| assert!(t.has_role(B20TokenRole::Mint.id(), ALICE).unwrap()));
        assert_eq!(last_topic0(&s), IB20::RoleGranted::SIGNATURE_HASH);
        assert_root("grant_role", s, self.roots.grant_role);
    }

    pub(crate) fn golden_revoke_role(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, B20TokenRole::Mint.id(), ALICE));
        let out = self
            .op_privileged(
                &mut s,
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::revokeRoleCall { role: B20TokenRole::Mint.id(), account: ALICE }.abi_encode(),
            )
            .unwrap();

        assert!(out.is_empty());
        self.read(&mut s, |t| assert!(!t.has_role(B20TokenRole::Mint.id(), ALICE).unwrap()));
        assert_eq!(last_topic0(&s), IB20::RoleRevoked::SIGNATURE_HASH);
        assert_root("revoke_role", s, self.roots.revoke_role);
    }

    pub(crate) fn golden_revoke_last_admin_rejected(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, B20TokenRole::DefaultAdmin.id(), ADMIN));
        let err = self
            .op_privileged(
                &mut s,
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::revokeRoleCall { role: B20TokenRole::DefaultAdmin.id(), account: ADMIN }
                    .abi_encode(),
            )
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20::LastAdminCannotRenounce {}));
    }

    pub(crate) fn golden_renounce_role(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, B20TokenRole::Mint.id(), ALICE));
        let out = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::renounceRoleCall { role: B20TokenRole::Mint.id(), callerConfirmation: ALICE }
                    .abi_encode(),
            )
            .unwrap();

        assert!(out.is_empty());
        self.read(&mut s, |t| assert!(!t.has_role(B20TokenRole::Mint.id(), ALICE).unwrap()));
        assert_eq!(last_topic0(&s), IB20::RoleRevoked::SIGNATURE_HASH);
        assert_root("renounce_role", s, self.roots.renounce_role);
    }

    pub(crate) fn golden_renounce_role_bad_confirmation(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, B20TokenRole::Mint.id(), ALICE));
        let err = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::renounceRoleCall { role: B20TokenRole::Mint.id(), callerConfirmation: BOB }
                    .abi_encode(),
            )
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20::AccessControlBadConfirmation {}));
    }

    pub(crate) fn golden_renounce_last_admin(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, B20TokenRole::DefaultAdmin.id(), ADMIN));
        let out = self
            .op(
                &mut s,
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::renounceLastAdminCall {}.abi_encode(),
            )
            .unwrap();

        assert!(out.is_empty());
        self.read(&mut s, |t| {
            assert!(!t.has_role(B20TokenRole::DefaultAdmin.id(), ADMIN).unwrap());
            assert_eq!(t.role_member_count(B20TokenRole::DefaultAdmin.id()).unwrap(), U256::ZERO);
        });
        assert_eq!(last_topic0(&s), IB20::LastAdminRenounced::SIGNATURE_HASH);
        assert_root("renounce_last_admin", s, self.roots.renounce_last_admin);
    }

    pub(crate) fn golden_renounce_last_admin_reverts_when_not_sole(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            give_role(t, B20TokenRole::DefaultAdmin.id(), ADMIN);
            give_role(t, B20TokenRole::DefaultAdmin.id(), BOB);
        });
        let err = self
            .op(
                &mut s,
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::renounceLastAdminCall {}.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20::NotSoleAdmin {}));
    }

    pub(crate) fn golden_set_role_admin(&self) {
        let mut s = self.fresh();
        let out = self
            .op_privileged(
                &mut s,
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::setRoleAdminCall {
                    role: B20TokenRole::Mint.id(),
                    newAdminRole: B20TokenRole::Metadata.id(),
                }
                .abi_encode(),
            )
            .unwrap();

        assert!(out.is_empty());
        self.read(&mut s, |t| {
            assert_eq!(t.role_admin(B20TokenRole::Mint.id()).unwrap(), B20TokenRole::Metadata.id())
        });
        assert_eq!(last_topic0(&s), IB20::RoleAdminChanged::SIGNATURE_HASH);
        assert_root("set_role_admin", s, self.roots.set_role_admin);
    }

    // policy

    pub(crate) fn golden_update_policy(&self) {
        let mut s = self.fresh();
        let mut policy = FakePolicyAccounting::new();
        policy.create_existing_policy(7);
        let out = self
            .op_privileged(
                &mut s,
                ADMIN,
                policy,
                IB20::updatePolicyCall {
                    policyScope: B20PolicyType::TransferSender.id(),
                    newPolicyId: 7,
                }
                .abi_encode(),
            )
            .unwrap();

        assert!(out.is_empty());
        self.read(&mut s, |t| {
            assert_eq!(t.policy_id(B20PolicyType::TransferSender.id()).unwrap(), 7)
        });
        assert_eq!(last_topic0(&s), IB20::PolicyUpdated::SIGNATURE_HASH);
        assert_root("update_policy", s, self.roots.update_policy);
    }

    pub(crate) fn golden_update_policy_reverts_missing_policy(&self) {
        let mut s = self.fresh();
        let err = self
            .op_privileged(
                &mut s,
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::updatePolicyCall {
                    policyScope: B20PolicyType::TransferSender.id(),
                    newPolicyId: 99,
                }
                .abi_encode(),
            )
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20::PolicyNotFound { policyId: 99 }));
    }

    // permit

    pub(crate) fn golden_permit_sets_allowance_and_increments_nonce(&self) {
        let mut s = self.fresh();
        let owner = anvil_owner();
        let domain = self.domain_separator(&mut s);
        let call = signed_permit(domain, U256::ZERO, owner, BOB, u(500), U256::MAX);
        s.set_timestamp(U256::ZERO);
        let out = self.op(&mut s, owner, FakePolicyAccounting::new(), call.abi_encode()).unwrap();

        assert!(out.is_empty());
        self.read(&mut s, |t| {
            assert_eq!(t.allowance(owner, BOB).unwrap(), u(500));
            assert_eq!(t.nonce(owner).unwrap(), U256::ONE);
        });
        assert_eq!(last_topic0(&s), IB20::Approval::SIGNATURE_HASH);
        assert_root("permit", s, self.roots.permit);
    }

    pub(crate) fn golden_permit_reverts_when_expired(&self) {
        let mut s = self.fresh();
        let owner = anvil_owner();
        let domain = self.domain_separator(&mut s);
        let call = signed_permit(domain, U256::ZERO, owner, BOB, u(1), u(10));
        s.set_timestamp(u(11));
        let err =
            self.op(&mut s, owner, FakePolicyAccounting::new(), call.abi_encode()).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20::ExpiredSignature { deadline: u(10) }));
    }

    pub(crate) fn golden_read_policy_id_and_unsupported_scope(&self) {
        let mut s = self.fresh();
        let ok = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::policyIdCall { policyScope: B20PolicyType::TransferSender.id() }.abi_encode(),
            )
            .unwrap();
        assert_eq!(ok, Bytes::from(0u64.abi_encode()));

        let bad_scope = B256::repeat_byte(0xEE);
        let err = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::policyIdCall { policyScope: bad_scope }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::UnsupportedPolicyType { policyScope: bad_scope })
        );
    }

    pub(crate) fn golden_read_domain_separator(&self) {
        let mut s = self.fresh();
        let expected = self.domain_separator(&mut s);
        let out = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::DOMAIN_SEPARATORCall {}.abi_encode(),
            )
            .unwrap();
        assert_eq!(out, Bytes::from(expected.abi_encode()));
        assert_root("read_domain_separator", s, self.roots.fresh);
    }

    pub(crate) fn golden_read_eip712_domain(&self) {
        let mut s = self.fresh();
        let out = self
            .op(&mut s, ALICE, FakePolicyAccounting::new(), IB20::eip712DomainCall {}.abi_encode())
            .unwrap();
        let decoded = IB20::eip712DomainCall::abi_decode_returns(&out).unwrap();
        assert_eq!(decoded.name, self.name);
        assert_eq!(decoded.version, "1");
        assert_eq!(decoded.chainId, U256::from(CHAIN_ID));
        assert_eq!(decoded.verifyingContract, TOKEN);
        assert_eq!(decoded.fields, alloy_primitives::FixedBytes::<1>::from([0x0f]));
    }

    // direct + constant reads

    pub(crate) fn golden_read_metadata_and_supply(&self) {
        let mut s = self.fresh();
        let cases: Vec<(Vec<u8>, Bytes)> = vec![
            (IB20::nameCall {}.abi_encode(), Bytes::from(self.name.abi_encode())),
            (IB20::symbolCall {}.abi_encode(), Bytes::from(self.symbol.abi_encode())),
            (IB20::decimalsCall {}.abi_encode(), Bytes::from(u(6).abi_encode())),
            (IB20::totalSupplyCall {}.abi_encode(), Bytes::from(U256::ZERO.abi_encode())),
            (IB20::supplyCapCall {}.abi_encode(), Bytes::from(B20_MAX_SUPPLY_CAP.abi_encode())),
            (IB20::contractURICall {}.abi_encode(), Bytes::from(String::new().abi_encode())),
            (
                IB20::balanceOfCall { account: ALICE }.abi_encode(),
                Bytes::from(U256::ZERO.abi_encode()),
            ),
            (
                IB20::allowanceCall { owner: ALICE, spender: BOB }.abi_encode(),
                Bytes::from(U256::ZERO.abi_encode()),
            ),
            (IB20::noncesCall { owner: ALICE }.abi_encode(), Bytes::from(U256::ZERO.abi_encode())),
            (
                IB20::hasRoleCall { role: B20TokenRole::Mint.id(), account: ALICE }.abi_encode(),
                Bytes::from(false.abi_encode()),
            ),
            (
                IB20::getRoleAdminCall { role: B20TokenRole::Mint.id() }.abi_encode(),
                Bytes::from(B256::ZERO.abi_encode()),
            ),
        ];
        for (calldata, expected) in cases {
            let out = self.op(&mut s, ALICE, FakePolicyAccounting::new(), calldata).unwrap();
            assert_eq!(out, expected);
        }
        assert_root("read_metadata", s, self.roots.fresh);
    }

    pub(crate) fn golden_read_role_and_policy_constants(&self) {
        let mut s = self.fresh();
        let cases: Vec<(Vec<u8>, B256)> = vec![
            (IB20::DEFAULT_ADMIN_ROLECall {}.abi_encode(), B20TokenRole::DefaultAdmin.id()),
            (IB20::MINT_ROLECall {}.abi_encode(), B20TokenRole::Mint.id()),
            (IB20::BURN_ROLECall {}.abi_encode(), B20TokenRole::Burn.id()),
            (IB20::BURN_BLOCKED_ROLECall {}.abi_encode(), B20TokenRole::BurnBlocked.id()),
            (IB20::PAUSE_ROLECall {}.abi_encode(), B20TokenRole::Pause.id()),
            (IB20::UNPAUSE_ROLECall {}.abi_encode(), B20TokenRole::Unpause.id()),
            (IB20::METADATA_ROLECall {}.abi_encode(), B20TokenRole::Metadata.id()),
            (IB20::TRANSFER_SENDER_POLICYCall {}.abi_encode(), B20PolicyType::TransferSender.id()),
            (
                IB20::TRANSFER_RECEIVER_POLICYCall {}.abi_encode(),
                B20PolicyType::TransferReceiver.id(),
            ),
            (
                IB20::TRANSFER_EXECUTOR_POLICYCall {}.abi_encode(),
                B20PolicyType::TransferExecutor.id(),
            ),
            (IB20::MINT_RECEIVER_POLICYCall {}.abi_encode(), B20PolicyType::MintReceiver.id()),
        ];
        for (calldata, expected) in cases {
            let out = self.op(&mut s, ALICE, FakePolicyAccounting::new(), calldata).unwrap();
            assert_eq!(out, Bytes::from(expected.abi_encode()));
        }
        assert_root("read_constants", s, self.roots.fresh);
    }

    // dispatch envelope (full path: nonpayable / uninitialized / pre-Beryl)

    pub(crate) fn dispatch_rejects_nonzero_value(&self) {
        let mut s = self.fresh();
        let calldata = IB20::balanceOfCall { account: ALICE }.abi_encode();
        s.set_call_value(U256::ONE);
        let out = StorageCtx::enter(&mut s, |ctx| {
            self.variant.dispatch_with_observer(ctx, self.upgrade, &calldata, self.upgrade)
        })
        .expect("dispatch must not fatally error");
        assert!(out.is_revert());
        assert_eq!(out.bytes, Bytes::from(IB20::NonPayable {}.abi_encode()));
    }

    pub(crate) fn dispatch_reverts_when_uninitialized(&self) {
        // No `self.fresh()` init and no marker bytecode => is_initialized is false.
        let mut s = storage_at(self.upgrade);
        let calldata = IB20::balanceOfCall { account: ALICE }.abi_encode();
        let out = StorageCtx::enter(&mut s, |ctx| {
            self.variant.dispatch_with_observer(ctx, self.upgrade, &calldata, self.upgrade)
        })
        .expect("dispatch must not fatally error");
        assert!(out.is_revert());
        assert!(out.bytes.is_empty());
    }

    // dispatch harness wrappers (no-observer dispatch, version-resolver gating, factory bootstrap)

    pub(crate) fn golden_dispatch_no_observer_wrapper_reverts_uninitialized(&self) {
        // Exercises the no-observer `dispatch()` wrapper + the is_initialized=false gate.
        let mut s = storage_at(self.upgrade);
        s.set_caller(ALICE);
        let calldata = IB20::balanceOfCall { account: ALICE }.abi_encode();
        let out = StorageCtx::enter(&mut s, |ctx| {
            self.variant.dispatch(ctx, self.upgrade, &calldata, self.upgrade)
        })
        .expect("dispatch must not fatally error");
        assert!(out.is_revert());
    }

    // additional branch coverage: unprivileged auth guards + revert edges

    pub(crate) fn golden_transfer_reverts_zero_sender(&self) {
        let mut s = self.fresh();
        // caller (the sender) is the zero address.
        let err = self
            .op_privileged(
                &mut s,
                Address::ZERO,
                FakePolicyAccounting::new(),
                IB20::transferCall { to: BOB, amount: u(1) }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20::InvalidSender { sender: Address::ZERO }));
    }

    pub(crate) fn golden_transfer_from_reverts_zero_receiver(&self) {
        let mut s = self.fresh();
        let err = self
            .op_privileged(
                &mut s,
                BOB,
                FakePolicyAccounting::new(),
                IB20::transferFromCall { from: ALICE, to: Address::ZERO, amount: u(1) }
                    .abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InvalidReceiver { receiver: Address::ZERO })
        );
    }

    pub(crate) fn golden_transfer_from_reverts_zero_sender(&self) {
        let mut s = self.fresh();
        let err = self
            .op_privileged(
                &mut s,
                BOB,
                FakePolicyAccounting::new(),
                IB20::transferFromCall { from: Address::ZERO, to: CAROL, amount: u(1) }
                    .abi_encode(),
            )
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20::InvalidSender { sender: Address::ZERO }));
    }

    pub(crate) fn golden_approve_reverts_zero_approver(&self) {
        let mut s = self.fresh();
        // caller (the approver) is the zero address.
        let err = self
            .op(
                &mut s,
                Address::ZERO,
                FakePolicyAccounting::new(),
                IB20::approveCall { spender: BOB, amount: u(1) }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InvalidApprover { approver: Address::ZERO })
        );
    }

    pub(crate) fn golden_mint_reverts_zero_receiver(&self) {
        let mut s = self.fresh();
        let err = self
            .op_privileged(
                &mut s,
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::mintCall { to: Address::ZERO, amount: u(1) }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InvalidReceiver { receiver: Address::ZERO })
        );
    }

    pub(crate) fn golden_burn_reverts_insufficient_balance(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            fund(t, ALICE, u(10));
            give_role(t, B20TokenRole::Burn.id(), ALICE);
        });
        let err = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::burnCall { amount: u(50) }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InsufficientBalance {
                sender: ALICE,
                balance: u(10),
                needed: u(50),
            })
        );
    }

    pub(crate) fn golden_burn_blocked_unprivileged_requires_role(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| fund(t, ALICE, u(100)));
        let err = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::burnBlockedCall { from: BOB, amount: u(1) }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ALICE,
                neededRole: B20TokenRole::BurnBlocked.id(),
            })
        );
    }

    pub(crate) fn golden_unpause_reverts_empty_feature_set(&self) {
        let mut s = self.fresh();
        let err = self
            .op_privileged(
                &mut s,
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::unpauseCall { features: vec![] }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20::EmptyFeatureSet {}));
    }

    pub(crate) fn golden_unpause_unprivileged_requires_role(&self) {
        let mut s = self.fresh();
        let err = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::unpauseCall { features: vec![IB20::PausableFeature::MINT] }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ALICE,
                neededRole: B20TokenRole::Unpause.id(),
            })
        );
    }

    /// Asserts an unprivileged metadata/admin op reverts for a caller lacking `role`.
    #[track_caller]
    pub(crate) fn assert_unprivileged_requires_role(&self, calldata: Vec<u8>, role: B256) {
        let mut s = self.fresh();
        let err = self.op(&mut s, ALICE, FakePolicyAccounting::new(), calldata).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ALICE,
                neededRole: role,
            })
        );
    }

    pub(crate) fn golden_update_supply_cap_unprivileged_requires_role(&self) {
        self.assert_unprivileged_requires_role(
            IB20::updateSupplyCapCall { newSupplyCap: u(1) }.abi_encode(),
            B20TokenRole::DefaultAdmin.id(),
        );
    }

    pub(crate) fn golden_update_name_unprivileged_requires_role(&self) {
        self.assert_unprivileged_requires_role(
            IB20::updateNameCall { newName: "x".into() }.abi_encode(),
            B20TokenRole::Metadata.id(),
        );
    }

    pub(crate) fn golden_update_symbol_unprivileged_requires_role(&self) {
        self.assert_unprivileged_requires_role(
            IB20::updateSymbolCall { newSymbol: "x".into() }.abi_encode(),
            B20TokenRole::Metadata.id(),
        );
    }

    pub(crate) fn golden_update_contract_uri_unprivileged_requires_role(&self) {
        self.assert_unprivileged_requires_role(
            IB20::updateContractURICall { newURI: "x".into() }.abi_encode(),
            B20TokenRole::Metadata.id(),
        );
    }

    pub(crate) fn golden_update_policy_unprivileged_requires_role(&self) {
        self.assert_unprivileged_requires_role(
            IB20::updatePolicyCall {
                policyScope: B20PolicyType::TransferSender.id(),
                newPolicyId: 1,
            }
            .abi_encode(),
            B20TokenRole::DefaultAdmin.id(),
        );
    }

    pub(crate) fn golden_grant_role_unprivileged_no_admin_reverts(&self) {
        // No admin exists yet → the admin-availability guard reverts.
        let mut s = self.fresh();
        let err = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::grantRoleCall { role: B20TokenRole::Mint.id(), account: BOB }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ALICE,
                neededRole: B20TokenRole::DefaultAdmin.id(),
            })
        );
    }

    pub(crate) fn golden_grant_role_unprivileged_non_admin_caller_reverts(&self) {
        // An admin exists, but ALICE is not the role's admin → the role check reverts.
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, B20TokenRole::DefaultAdmin.id(), ADMIN));
        let err = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::grantRoleCall { role: B20TokenRole::Mint.id(), account: BOB }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ALICE,
                neededRole: B20TokenRole::DefaultAdmin.id(),
            })
        );
    }

    pub(crate) fn golden_revoke_role_unprivileged_non_admin_caller_reverts(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, B20TokenRole::DefaultAdmin.id(), ADMIN));
        let err = self
            .op(
                &mut s,
                BOB,
                FakePolicyAccounting::new(),
                IB20::revokeRoleCall { role: B20TokenRole::Mint.id(), account: ALICE }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: BOB,
                neededRole: B20TokenRole::DefaultAdmin.id(),
            })
        );
    }

    pub(crate) fn golden_set_role_admin_unprivileged_non_admin_caller_reverts(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, B20TokenRole::DefaultAdmin.id(), ADMIN));
        let err = self
            .op(
                &mut s,
                BOB,
                FakePolicyAccounting::new(),
                IB20::setRoleAdminCall {
                    role: B20TokenRole::Mint.id(),
                    newAdminRole: B20TokenRole::Metadata.id(),
                }
                .abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: BOB,
                neededRole: B20TokenRole::DefaultAdmin.id(),
            })
        );
    }

    pub(crate) fn golden_renounce_role_reverts_last_admin(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, B20TokenRole::DefaultAdmin.id(), ADMIN));
        let err = self
            .op(
                &mut s,
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::renounceRoleCall {
                    role: B20TokenRole::DefaultAdmin.id(),
                    callerConfirmation: ADMIN,
                }
                .abi_encode(),
            )
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20::LastAdminCannotRenounce {}));
    }

    pub(crate) fn golden_grant_default_admin_bumps_member_count(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, B20TokenRole::DefaultAdmin.id(), ADMIN));
        let out = self
            .op_privileged(
                &mut s,
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::grantRoleCall { role: B20TokenRole::DefaultAdmin.id(), account: ALICE }
                    .abi_encode(),
            )
            .unwrap();

        assert!(out.is_empty());
        self.read(&mut s, |t| {
            assert!(t.has_role(B20TokenRole::DefaultAdmin.id(), ALICE).unwrap());
            assert_eq!(t.role_member_count(B20TokenRole::DefaultAdmin.id()).unwrap(), u(2));
        });
        assert_eq!(last_topic0(&s), IB20::RoleGranted::SIGNATURE_HASH);
        assert_root("grant_default_admin", s, self.roots.grant_default_admin);
    }

    pub(crate) fn golden_grant_role_idempotent_when_already_held(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            give_role(t, B20TokenRole::DefaultAdmin.id(), ADMIN);
            give_role(t, B20TokenRole::Mint.id(), ALICE);
        });
        // ALICE already holds MINT_ROLE → grant is a no-op (no event, count unchanged).
        let out = self
            .op_privileged(
                &mut s,
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::grantRoleCall { role: B20TokenRole::Mint.id(), account: ALICE }.abi_encode(),
            )
            .unwrap();

        assert!(out.is_empty());
        // ALICE still holds MINT_ROLE; the grant emitted nothing (early return).
        self.read(&mut s, |t| assert!(t.has_role(B20TokenRole::Mint.id(), ALICE).unwrap()));
        assert_root("grant_idempotent", s, self.roots.grant_idempotent);
    }

    pub(crate) fn golden_revoke_role_noop_when_not_held(&self) {
        let mut s = self.fresh();
        // ALICE does not hold MINT_ROLE → revoke is a no-op; state stays at fresh.
        let out = self
            .op_privileged(
                &mut s,
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::revokeRoleCall { role: B20TokenRole::Mint.id(), account: ALICE }.abi_encode(),
            )
            .unwrap();

        assert!(out.is_empty());
        self.read(&mut s, |t| assert!(!t.has_role(B20TokenRole::Mint.id(), ALICE).unwrap()));
        assert_root("revoke_noop", s, self.roots.fresh);
    }

    pub(crate) fn balance_gas(&self) -> Vec<GasFootprint> {
        vec![
            (
                "transfer",
                self.gas(
                    |t| fund(t, ALICE, u(100)),
                    ALICE,
                    FakePolicyAccounting::new(),
                    IB20::transferCall { to: BOB, amount: u(30) }.abi_encode(),
                ),
            ),
            (
                "transfer_from",
                self.gas(
                    |t| {
                        fund(t, ALICE, u(100));
                        t.set_allowance(ALICE, BOB, u(40)).unwrap();
                    },
                    BOB,
                    FakePolicyAccounting::new(),
                    IB20::transferFromCall { from: ALICE, to: BOB, amount: u(30) }.abi_encode(),
                ),
            ),
            (
                "approve",
                self.gas(
                    |_t| {},
                    ALICE,
                    FakePolicyAccounting::new(),
                    IB20::approveCall { spender: BOB, amount: u(50) }.abi_encode(),
                ),
            ),
            (
                "mint",
                self.gas(
                    |_t| {},
                    ADMIN,
                    allow0(BOB),
                    IB20::mintCall { to: BOB, amount: u(100) }.abi_encode(),
                ),
            ),
            (
                "burn",
                self.gas(
                    |t| {
                        fund(t, ALICE, u(100));
                        give_role(t, B20TokenRole::Burn.id(), ALICE);
                    },
                    ALICE,
                    FakePolicyAccounting::new(),
                    IB20::burnCall { amount: u(40) }.abi_encode(),
                ),
            ),
            (
                "burn_blocked",
                self.gas(
                    |t| {
                        fund(t, ALICE, u(100));
                        t.set_policy_id(B20PolicyType::TransferSender.id(), POLICY_ID).unwrap();
                    },
                    ADMIN,
                    FakePolicyAccounting::new(),
                    IB20::burnBlockedCall { from: ALICE, amount: u(40) }.abi_encode(),
                ),
            ),
        ]
    }

    pub(crate) fn config_gas(&self) -> Vec<GasFootprint> {
        vec![
            (
                "pause",
                self.gas(
                    |_t| {},
                    ADMIN,
                    FakePolicyAccounting::new(),
                    IB20::pauseCall { features: vec![IB20::PausableFeature::MINT] }.abi_encode(),
                ),
            ),
            (
                "unpause",
                self.gas(
                    |_t| {},
                    ADMIN,
                    FakePolicyAccounting::new(),
                    IB20::unpauseCall { features: vec![IB20::PausableFeature::MINT] }.abi_encode(),
                ),
            ),
            (
                "update_supply_cap",
                self.gas(
                    |_t| {},
                    ADMIN,
                    FakePolicyAccounting::new(),
                    IB20::updateSupplyCapCall { newSupplyCap: u(1_000) }.abi_encode(),
                ),
            ),
            (
                "update_name",
                self.gas(
                    |_t| {},
                    ADMIN,
                    FakePolicyAccounting::new(),
                    IB20::updateNameCall { newName: "New Name".into() }.abi_encode(),
                ),
            ),
            (
                "update_symbol",
                self.gas(
                    |_t| {},
                    ADMIN,
                    FakePolicyAccounting::new(),
                    IB20::updateSymbolCall { newSymbol: "USDX".into() }.abi_encode(),
                ),
            ),
            (
                "update_contract_uri",
                self.gas(
                    |_t| {},
                    ADMIN,
                    FakePolicyAccounting::new(),
                    IB20::updateContractURICall { newURI: "ipfs://x".into() }.abi_encode(),
                ),
            ),
            (
                "grant_role",
                self.gas(
                    |_t| {},
                    ADMIN,
                    FakePolicyAccounting::new(),
                    IB20::grantRoleCall { role: B20TokenRole::Mint.id(), account: ALICE }
                        .abi_encode(),
                ),
            ),
            (
                "revoke_role",
                self.gas(
                    |t| give_role(t, B20TokenRole::Mint.id(), ALICE),
                    ADMIN,
                    FakePolicyAccounting::new(),
                    IB20::revokeRoleCall { role: B20TokenRole::Mint.id(), account: ALICE }
                        .abi_encode(),
                ),
            ),
            (
                "set_role_admin",
                self.gas(
                    |_t| {},
                    ADMIN,
                    FakePolicyAccounting::new(),
                    IB20::setRoleAdminCall {
                        role: B20TokenRole::Mint.id(),
                        newAdminRole: B20TokenRole::Metadata.id(),
                    }
                    .abi_encode(),
                ),
            ),
            (
                "update_policy",
                self.gas(
                    |_t| {},
                    ADMIN,
                    {
                        let mut p = FakePolicyAccounting::new();
                        p.create_existing_policy(7);
                        p
                    },
                    IB20::updatePolicyCall {
                        policyScope: B20PolicyType::TransferSender.id(),
                        newPolicyId: 7,
                    }
                    .abi_encode(),
                ),
            ),
        ]
    }

    pub(crate) fn golden_transfer_with_memo_emits_transfer_then_memo(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| fund(t, ALICE, u(100)));
        let out = self
            .op_privileged(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::transferWithMemoCall { to: BOB, amount: u(30), memo: MEMO }.abi_encode(),
            )
            .unwrap();

        assert_eq!(out, ok_true());
        let events = s.get_events(TOKEN);
        assert_eq!(events[events.len() - 2].topics()[0], IB20::Transfer::SIGNATURE_HASH);
        assert_eq!(events[events.len() - 1].topics()[0], IB20::Memo::SIGNATURE_HASH);
        assert_root("transfer_with_memo", s, self.roots.transfer_with_memo);
    }

    pub(crate) fn golden_transfer_from_with_memo(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            fund(t, ALICE, u(100));
            t.set_allowance(ALICE, BOB, u(40)).unwrap();
        });
        let out = self
            .op_privileged(
                &mut s,
                BOB,
                FakePolicyAccounting::new(),
                IB20::transferFromWithMemoCall {
                    from: ALICE,
                    to: CAROL,
                    amount: u(30),
                    memo: MEMO,
                }
                .abi_encode(),
            )
            .unwrap();

        assert_eq!(out, ok_true());
        let events = s.get_events(TOKEN);
        assert_eq!(events[events.len() - 2].topics()[0], IB20::Transfer::SIGNATURE_HASH);
        assert_eq!(events[events.len() - 1].topics()[0], IB20::Memo::SIGNATURE_HASH);
        assert_root("transfer_from_with_memo", s, self.roots.transfer_from_with_memo);
    }

    pub(crate) fn golden_mint_with_memo(&self) {
        let mut s = self.fresh();
        let mut policy = FakePolicyAccounting::new();
        policy.allow(0, BOB);
        let out = self
            .op_privileged(
                &mut s,
                ADMIN,
                policy,
                IB20::mintWithMemoCall { to: BOB, amount: u(40), memo: MEMO }.abi_encode(),
            )
            .unwrap();

        assert!(out.is_empty());
        let events = s.get_events(TOKEN);
        assert_eq!(events[events.len() - 2].topics()[0], IB20::Transfer::SIGNATURE_HASH);
        assert_eq!(events[events.len() - 1].topics()[0], IB20::Memo::SIGNATURE_HASH);
        assert_root("mint_with_memo", s, self.roots.mint_with_memo);
    }

    pub(crate) fn golden_burn_with_memo(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            fund(t, ALICE, u(100));
            give_role(t, B20TokenRole::Burn.id(), ALICE);
        });
        let out = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::burnWithMemoCall { amount: u(40), memo: MEMO }.abi_encode(),
            )
            .unwrap();

        assert!(out.is_empty());
        let events = s.get_events(TOKEN);
        assert_eq!(events[events.len() - 2].topics()[0], IB20::Transfer::SIGNATURE_HASH);
        assert_eq!(events[events.len() - 1].topics()[0], IB20::Memo::SIGNATURE_HASH);
        assert_root("burn_with_memo", s, self.roots.burn_with_memo);
    }

    /// The seize common selectors (`seizeWithMemo` and the `SEIZE_ROLE` / `SEIZE_EXEMPT_POLICY` /
    /// `SEIZE_RECEIVER_POLICY` getters) were introduced at Cobalt. At V1 (Beryl) they are
    /// absent from the frozen common `IB20` surface, so `route` rejects them as `UnknownFunctionSelector`.
    pub(crate) fn golden_seize_selectors_unknown_at_v1(&self) {
        let mut s = self.fresh();
        let calls: Vec<Vec<u8>> = vec![
            IB20::seizeWithMemoCall { from: ALICE, to: BOB, amount: u(1), memo: MEMO }.abi_encode(),
            IB20::SEIZE_ROLECall {}.abi_encode(),
            IB20::SEIZE_EXEMPT_POLICYCall {}.abi_encode(),
            IB20::SEIZE_RECEIVER_POLICYCall {}.abi_encode(),
        ];
        for calldata in calls {
            let selector: [u8; 4] = calldata[..4].try_into().unwrap();
            let err = self.op(&mut s, ALICE, FakePolicyAccounting::new(), calldata).unwrap_err();
            assert_eq!(err, BasePrecompileError::UnknownFunctionSelector(selector));
        }
    }

    /// The seize policy scopes were introduced at Cobalt. Although the `SEIZE_EXEMPT_POLICY()`
    /// / `SEIZE_RECEIVER_POLICY()` getter selectors are absent from V1, the scope *values* must also not
    /// leak through the common `updatePolicy` selector, which is dialable on V1: V1 rejects them with
    /// `UnsupportedPolicyType`, matching the base-std `v1.0.0` reference.
    pub(crate) fn golden_update_policy_rejects_seize_scopes_at_v1(&self) {
        for scope in [B20PolicyType::SeizeExempt.id(), B20PolicyType::SeizeReceiver.id()] {
            let mut s = self.fresh();
            let mut policy = FakePolicyAccounting::new();
            policy.create_existing_policy(7);
            let err = self
                .op_privileged(
                    &mut s,
                    ADMIN,
                    policy,
                    IB20::updatePolicyCall { policyScope: scope, newPolicyId: 7 }.abi_encode(),
                )
                .unwrap_err();
            assert_eq!(
                err,
                BasePrecompileError::revert(IB20::UnsupportedPolicyType { policyScope: scope })
            );
        }
    }

    /// Companion to [`golden_update_policy_rejects_seize_scopes_at_v1`] on the read path: the common
    /// `policyId` selector is dialable on V1 but must reject the V2-only seize scopes.
    pub(crate) fn golden_policy_id_rejects_seize_scopes_at_v1(&self) {
        for scope in [B20PolicyType::SeizeExempt.id(), B20PolicyType::SeizeReceiver.id()] {
            let mut s = self.fresh();
            let err = self
                .op(
                    &mut s,
                    ALICE,
                    FakePolicyAccounting::new(),
                    IB20::policyIdCall { policyScope: scope }.abi_encode(),
                )
                .unwrap_err();
            assert_eq!(
                err,
                BasePrecompileError::revert(IB20::UnsupportedPolicyType { policyScope: scope })
            );
        }
    }

    /// The `SEIZE` pause feature was introduced at Cobalt as enum member 3. On the frozen V1
    /// (Beryl) common wire the `PausableFeature` enum has only three members, so `pause`/`unpause`/
    /// `isPaused` carrying `SEIZE` fail to decode (`AbiDecodeFailed`) before any shared validation runs.
    /// Unlike the `bytes32` policy scope, the enum argument is range-checked by the wire decode itself.
    pub(crate) fn golden_seize_pause_feature_unknown_at_v1(&self) {
        let calls: Vec<Vec<u8>> = vec![
            IB20::pauseCall { features: vec![IB20::PausableFeature::SEIZE] }.abi_encode(),
            IB20::unpauseCall { features: vec![IB20::PausableFeature::SEIZE] }.abi_encode(),
            IB20::isPausedCall { feature: IB20::PausableFeature::SEIZE }.abi_encode(),
        ];
        for calldata in calls {
            let mut s = self.fresh();
            let selector: [u8; 4] = calldata[..4].try_into().unwrap();
            let err = self
                .op_privileged(&mut s, ADMIN, FakePolicyAccounting::new(), calldata)
                .unwrap_err();
            assert!(
                matches!(err, BasePrecompileError::AbiDecodeFailed { selector: s, .. } if s == selector),
                "expected AbiDecodeFailed for selector {selector:?}, got {err:?}"
            );
        }
    }

    /// V1 `permit` is deliberately UNMETERED (Beryl's gas schedule is frozen): it hashes with plain
    /// `keccak256` and recovers without a `deduct_gas` charge, so `gas_deducted()` stays `0`. The V2
    /// golden pins this at `3000`; that metered/unmetered contrast is the point of this pair.
    pub(crate) fn golden_permit_charges_no_recovery_gas(&self) {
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
        s.set_timestamp(U256::ZERO);
        StorageCtx::enter(&mut s, |ctx| {
            self.variant.route(ctx, self.upgrade, FakePolicyAccounting::new(), &calldata, true)
        })
        .expect("permit must succeed");
        assert_eq!(s.gas_deducted(), 0, "V1 permit must not charge any recovery gas (unmetered)");
    }

    /// V2+ `permit` charges the fixed ECRECOVER-equivalent recovery cost (`PermitArgs::RECOVER_GAS`,
    /// 3000) on the real provider. The `.route(...)` path bills no calldata gas — that lives in
    /// `dispatch_with_observer` — so the observed `gas_deducted()` is exactly the recovery charge.
    /// The V1 golden pins this at `0`; that metered/unmetered contrast is the point of this pair.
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
        s.set_timestamp(U256::ZERO);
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

    // computed reads

    pub(crate) fn golden_read_is_paused_and_paused_features(&self) {
        let mut s = self.fresh();
        self.op_privileged(
            &mut s,
            ADMIN,
            FakePolicyAccounting::new(),
            IB20::pauseCall { features: vec![IB20::PausableFeature::MINT] }.abi_encode(),
        )
        .unwrap();

        let paused_mint = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::isPausedCall { feature: IB20::PausableFeature::MINT }.abi_encode(),
            )
            .unwrap();
        assert_eq!(paused_mint, Bytes::from(true.abi_encode()));

        let paused_transfer = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::isPausedCall { feature: IB20::PausableFeature::TRANSFER }.abi_encode(),
            )
            .unwrap();
        assert_eq!(paused_transfer, Bytes::from(false.abi_encode()));

        let features = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::pausedFeaturesCall {}.abi_encode(),
            )
            .unwrap();
        assert_eq!(features, Bytes::from(vec![IB20::PausableFeature::MINT].abi_encode()));
    }

    pub(crate) fn dispatch_reverts_before_beryl(&self) {
        let mut s = self.fresh();
        let calldata = IB20::balanceOfCall { account: ALICE }.abi_encode();
        let out = StorageCtx::enter(&mut s, |ctx| {
            self.variant.dispatch_with_observer(ctx, self.upgrade, &calldata, BaseUpgrade::Azul)
        })
        .expect("dispatch must not fatally error");
        assert!(out.is_revert());
        assert!(out.bytes.is_empty());
    }

    pub(crate) fn golden_grant_role_unchecked_bootstraps_first_admin(&self, expected_root: B256) {
        // The factory bootstrap path: grants DEFAULT_ADMIN with no caller-auth check.
        let mut s = self.fresh();
        s.set_caller(TOKEN);
        StorageCtx::enter(&mut s, |ctx| {
            self.variant.grant_first_admin(ctx, self.upgrade);
        });
        self.read(&mut s, |t| {
            assert!(t.has_role(B20TokenRole::DefaultAdmin.id(), ADMIN).unwrap());
            assert_eq!(t.role_member_count(B20TokenRole::DefaultAdmin.id()).unwrap(), U256::ONE);
        });
        assert_eq!(last_topic0(&s), IB20::RoleGranted::SIGNATURE_HASH);
        assert_root("grant_unchecked", s, expected_root);
    }

    pub(crate) fn golden_inner_reverts_before_beryl(&self) {
        // Exercises the version-resolution None branch (pre-introduction fork): before Beryl no
        // version is active, so the resolver-gated path reverts without routing.
        let mut s = self.fresh();
        let calldata = IB20::balanceOfCall { account: ALICE }.abi_encode();
        let err = StorageCtx::enter(&mut s, |ctx| {
            self.variant.route(
                ctx,
                BaseUpgrade::Azul,
                FakePolicyAccounting::new(),
                &calldata,
                false,
            )
        })
        .unwrap_err();
        assert_eq!(err, BasePrecompileError::Revert(Bytes::new()));
    }

    /// Unprivileged reject-path footprint: `(sload, sstore, keccak256)` after `calldata`
    /// reverts.
    ///
    /// Locks that a zero-address `transfer` rejects before the transfer-policy-id SLOAD
    /// (Cantina #13 / BOP-600). Privileged success-path `self.gas()` cannot catch that.
    pub(crate) fn gas_unprivileged_revert(
        &self,
        setup: impl FnOnce(&mut V::Storage<'_>),
        caller: Address,
        policy: FakePolicyAccounting,
        calldata: Vec<u8>,
    ) -> (u64, u64, u64) {
        let mut s = self.fresh();
        self.seed(&mut s, setup);
        s.set_timestamp(U256::ZERO);
        s.reset_counters();
        let err = self
            .op(&mut s, caller, policy, calldata)
            .expect_err("reject-path gas golden must revert");
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InvalidReceiver { receiver: Address::ZERO })
        );
        (s.counter_sload(), s.counter_sstore(), s.counter_keccak256())
    }

    pub(crate) fn golden_seize_moves_balance_emits_transfer_memo_seized(
        &self,
        expected_root: B256,
    ) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            fund(t, ALICE, u(100));
            give_role(t, B20TokenRole::Seize.id(), ADMIN);
            make_seizable(t);
        });
        let out = self
            .op(
                &mut s,
                ADMIN,
                seize_receiver_policy(BOB),
                IB20::seizeWithMemoCall { from: ALICE, to: BOB, amount: u(40), memo: MEMO }
                    .abi_encode(),
            )
            .unwrap();

        assert!(out.is_empty(), "seizeWithMemo is a void admin op (no bool return)");
        self.read(&mut s, |t| {
            assert_eq!(t.balance_of(ALICE).unwrap(), u(60));
            assert_eq!(t.balance_of(BOB).unwrap(), u(40));
            assert_eq!(t.total_supply().unwrap(), u(100), "seize is a transfer, not a burn");
        });
        let events = s.get_events(TOKEN);
        assert_eq!(events[events.len() - 3].topics()[0], IB20::Transfer::SIGNATURE_HASH);
        assert_eq!(events[events.len() - 2].topics()[0], IB20::Memo::SIGNATURE_HASH);
        assert_eq!(
            events[events.len() - 1],
            IB20::Seized { caller: ADMIN, from: ALICE, to: BOB, amount: u(40) }.encode_log_data()
        );
        assert_root("seize", s, expected_root);
    }

    pub(crate) fn golden_seize_reverts_missing_role(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            fund(t, ALICE, u(100));
            make_seizable(t);
        });
        let err = self
            .op(
                &mut s,
                ADMIN,
                seize_receiver_policy(BOB),
                IB20::seizeWithMemoCall { from: ALICE, to: BOB, amount: u(1), memo: MEMO }
                    .abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ADMIN,
                neededRole: B20TokenRole::Seize.id(),
            })
        );
    }

    pub(crate) fn golden_seize_reverts_zero_receiver(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            fund(t, ALICE, u(100));
            give_role(t, B20TokenRole::Seize.id(), ADMIN);
            make_seizable(t);
        });
        let err = self
            .op(
                &mut s,
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::seizeWithMemoCall {
                    from: ALICE,
                    to: Address::ZERO,
                    amount: u(1),
                    memo: MEMO,
                }
                .abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InvalidReceiver { receiver: Address::ZERO })
        );
    }

    pub(crate) fn golden_seize_reverts_account_not_seizable(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            fund(t, ALICE, u(100));
            give_role(t, B20TokenRole::Seize.id(), ADMIN);
            // ALICE authorized under SeizeExempt => not seizable.
            t.set_policy_id(B20PolicyType::SeizeExempt.id(), POLICY_ID).unwrap();
        });
        let mut policy = FakePolicyAccounting::new();
        policy.allow(POLICY_ID, ALICE);
        let err = self
            .op(
                &mut s,
                ADMIN,
                policy,
                IB20::seizeWithMemoCall { from: ALICE, to: BOB, amount: u(1), memo: MEMO }
                    .abi_encode(),
            )
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20::AccountNotSeizable { account: ALICE }));
    }

    pub(crate) fn golden_seize_reverts_insufficient_balance(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            fund(t, ALICE, u(10));
            give_role(t, B20TokenRole::Seize.id(), ADMIN);
            make_seizable(t);
        });
        let err = self
            .op(
                &mut s,
                ADMIN,
                seize_receiver_policy(BOB),
                IB20::seizeWithMemoCall { from: ALICE, to: BOB, amount: u(50), memo: MEMO }
                    .abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InsufficientBalance {
                sender: ALICE,
                balance: u(10),
                needed: u(50),
            })
        );
    }

    pub(crate) fn golden_seize_reverts_when_paused(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            fund(t, ALICE, u(100));
            give_role(t, B20TokenRole::Seize.id(), ADMIN);
            make_seizable(t);
        });
        self.op_privileged(
            &mut s,
            ADMIN,
            FakePolicyAccounting::new(),
            IB20::pauseCall { features: vec![IB20::PausableFeature::SEIZE] }.abi_encode(),
        )
        .unwrap();
        let err = self
            .op(
                &mut s,
                ADMIN,
                seize_receiver_policy(BOB),
                IB20::seizeWithMemoCall { from: ALICE, to: BOB, amount: u(1), memo: MEMO }
                    .abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::ContractPaused {
                feature: IB20::PausableFeature::SEIZE
            })
        );
    }

    pub(crate) fn golden_seize_enforces_receiver_policy(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            fund(t, ALICE, u(100));
            give_role(t, B20TokenRole::Seize.id(), ADMIN);
            make_seizable(t);
        });
        // No FakePolicyAccounting authorization for BOB under POLICY_ID_2 (SeizeReceiver) => blocked.
        let err = self
            .op(
                &mut s,
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::seizeWithMemoCall { from: ALICE, to: BOB, amount: u(1), memo: MEMO }
                    .abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::PolicyForbids {
                policyScope: B20PolicyType::SeizeReceiver.id(),
                policyId: POLICY_ID_2,
            })
        );
    }

    pub(crate) fn golden_seize_privileged_still_enforces_role_and_seizable(&self) {
        // seize_with_memo never accepts a `privileged` bypass: factory-privileged dispatch still
        // enforces both the role and the seizability guard.
        let mut s = self.fresh();
        self.seed(&mut s, |t| fund(t, ALICE, u(100)));
        let err = self
            .op_privileged(
                &mut s,
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::seizeWithMemoCall { from: ALICE, to: BOB, amount: u(1), memo: MEMO }
                    .abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ADMIN,
                neededRole: B20TokenRole::Seize.id(),
            })
        );
    }

    pub(crate) fn golden_read_seize_role_and_policy_constants(&self) {
        let mut s = self.fresh();
        let cases: Vec<(Vec<u8>, B256)> = vec![
            (IB20::SEIZE_ROLECall {}.abi_encode(), B20TokenRole::Seize.id()),
            (IB20::SEIZE_EXEMPT_POLICYCall {}.abi_encode(), B20PolicyType::SeizeExempt.id()),
            (IB20::SEIZE_RECEIVER_POLICYCall {}.abi_encode(), B20PolicyType::SeizeReceiver.id()),
        ];
        for (calldata, expected) in cases {
            let out = self.op(&mut s, ALICE, FakePolicyAccounting::new(), calldata).unwrap();
            assert_eq!(out, Bytes::from(expected.abi_encode()));
        }
        assert_root("read_seize_constants", s, self.roots.fresh);
    }

    pub(crate) fn golden_read_is_paused_and_paused_features_includes_seize(&self) {
        let mut s = self.fresh();
        self.op_privileged(
            &mut s,
            ADMIN,
            FakePolicyAccounting::new(),
            IB20::pauseCall { features: vec![IB20::PausableFeature::SEIZE] }.abi_encode(),
        )
        .unwrap();

        let paused_seize = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::isPausedCall { feature: IB20::PausableFeature::SEIZE }.abi_encode(),
            )
            .unwrap();
        assert_eq!(paused_seize, Bytes::from(true.abi_encode()));

        let features = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::pausedFeaturesCall {}.abi_encode(),
            )
            .unwrap();
        assert_eq!(features, Bytes::from(vec![IB20::PausableFeature::SEIZE].abi_encode()));
    }

    // gas: storage-access footprint per op
    //
    // `gas_deducted` is 0 under the test gas schedule, so we pin the deterministic,
    // schedule-independent signal instead: the SLOAD / SSTORE / KECCAK256 op counts a
    // call performs. These are the storage-access footprint that drives real gas, so a
    // change here (e.g. an extra SLOAD in V2) is caught even when bytes/state/events match.

    pub(crate) fn golden_transfer_unprivileged_zero_receiver_storage_access(&self) {
        let actual = self.gas_unprivileged_revert(
            |t| fund(t, ALICE, u(10)),
            ALICE,
            FakePolicyAccounting::new(),
            IB20::transferCall { to: Address::ZERO, amount: u(1) }.abi_encode(),
        );
        // Pause SLOAD only — no transfer_policy_ids SLOAD before InvalidReceiver.
        bless_or_assert_gas(
            &[("transfer_unprivileged_zero_receiver", actual)],
            &[("transfer_unprivileged_zero_receiver", (1, 0, 0))],
        );
    }

    pub(crate) fn golden_transfer_unprivileged_enforces_executor_policy(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            fund(t, ALICE, u(100));
            t.set_policy_id(B20PolicyType::TransferExecutor.id(), POLICY_ID).unwrap();
        });
        let err = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::transferCall { to: BOB, amount: u(10) }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::PolicyForbids {
                policyScope: B20PolicyType::TransferExecutor.id(),
                policyId: POLICY_ID,
            })
        );
    }

    pub(crate) fn golden_transfer_reverts_token_receiver(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| fund(t, ALICE, u(10)));
        let err = self
            .op_privileged(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::transferCall { to: TOKEN, amount: u(1) }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20::InvalidReceiver { receiver: TOKEN }));
        self.read(&mut s, |t| assert_eq!(t.balance_of(ALICE).unwrap(), u(10)));
    }

    pub(crate) fn golden_transfer_with_memo_unprivileged_enforces_executor_policy(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            fund(t, ALICE, u(100));
            t.set_policy_id(B20PolicyType::TransferExecutor.id(), POLICY_ID).unwrap();
        });
        let err = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::transferWithMemoCall { to: BOB, amount: u(10), memo: MEMO }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::PolicyForbids {
                policyScope: B20PolicyType::TransferExecutor.id(),
                policyId: POLICY_ID,
            })
        );
    }

    pub(crate) fn golden_transfer_from_self_unprivileged_enforces_executor_policy(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            fund(t, ALICE, u(100));
            t.set_allowance(ALICE, ALICE, u(10)).unwrap();
            t.set_policy_id(B20PolicyType::TransferExecutor.id(), POLICY_ID).unwrap();
        });
        let err = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::transferFromCall { from: ALICE, to: BOB, amount: u(10) }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::PolicyForbids {
                policyScope: B20PolicyType::TransferExecutor.id(),
                policyId: POLICY_ID,
            })
        );
    }

    pub(crate) fn golden_transfer_from_with_memo_self_unprivileged_enforces_executor_policy(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            fund(t, ALICE, u(100));
            t.set_allowance(ALICE, ALICE, u(10)).unwrap();
            t.set_policy_id(B20PolicyType::TransferExecutor.id(), POLICY_ID).unwrap();
        });
        let err = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20::transferFromWithMemoCall { from: ALICE, to: BOB, amount: u(10), memo: MEMO }
                    .abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::PolicyForbids {
                policyScope: B20PolicyType::TransferExecutor.id(),
                policyId: POLICY_ID,
            })
        );
    }

    pub(crate) fn golden_transfer_from_reverts_token_receiver_before_sender_validation(&self) {
        let mut s = self.fresh();
        let err = self
            .op_privileged(
                &mut s,
                BOB,
                FakePolicyAccounting::new(),
                IB20::transferFromCall { from: Address::ZERO, to: TOKEN, amount: u(1) }
                    .abi_encode(),
            )
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20::InvalidReceiver { receiver: TOKEN }));
    }

    pub(crate) fn golden_mint_reverts_token_receiver(&self) {
        let mut s = self.fresh();
        let err = self
            .op_privileged(
                &mut s,
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::mintCall { to: TOKEN, amount: u(1) }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20::InvalidReceiver { receiver: TOKEN }));
    }

    pub(crate) fn golden_seize_reverts_token_receiver_before_sender_validation(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, B20TokenRole::Seize.id(), ADMIN));
        let err = self
            .op(
                &mut s,
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::seizeWithMemoCall {
                    from: Address::ZERO,
                    to: TOKEN,
                    amount: u(1),
                    memo: MEMO,
                }
                .abi_encode(),
            )
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20::InvalidReceiver { receiver: TOKEN }));
    }

    pub(crate) fn golden_seize_recovers_a_balance_from_token_source(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            fund(t, TOKEN, u(10));
            give_role(t, B20TokenRole::Seize.id(), ADMIN);
            make_seizable(t);
        });
        self.op(
            &mut s,
            ADMIN,
            seize_receiver_policy(BOB),
            IB20::seizeWithMemoCall { from: TOKEN, to: BOB, amount: u(10), memo: MEMO }
                .abi_encode(),
        )
        .unwrap();
        self.read(&mut s, |t| {
            assert_eq!(t.balance_of(TOKEN).unwrap(), U256::ZERO);
            assert_eq!(t.balance_of(BOB).unwrap(), u(10));
        });
    }
}
