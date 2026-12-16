//! Shared token operations and cases. The variant module supplies its concrete storage,
//! ABI router and logic trait. Each binary supplies the fork, implementation and pins.
use alloy_primitives::{Address, B256, Bytes, U256};
use alloy_sol_types::{SolCall, SolEvent};
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    B20PolicyType, B20TokenRole, FakePolicyAccounting, IB20, TokenAccounting,
};
use base_precompile_storage::{
    BasePrecompileError, HashMapStorageProvider, PrecompileResult, StorageCtx,
};

use crate::common::{
    ADMIN, ALICE, BOB, CAROL, POLICY_ID, POLICY_ID_2, TOKEN, assert_token_root as assert_root,
    fund, give_role, last_topic0, ok_true, u,
};

/// Operations that need a concrete token holder or a variant-specific ABI router.
pub trait TokenVariant: Copy {
    type Storage<'a>: TokenAccounting;
    fn storage(ctx: StorageCtx<'_>) -> Self::Storage<'_>;
    fn fresh(upgrade: BaseUpgrade, name: &str, symbol: &str) -> HashMapStorageProvider;
    fn resolve(self, upgrade: BaseUpgrade) -> Option<Self>;
    fn route(
        self,
        ctx: StorageCtx<'_>,
        policy: FakePolicyAccounting,
        calldata: &[u8],
        privileged: bool,
    ) -> Result<Bytes, BasePrecompileError>;
    fn dispatch(
        self,
        ctx: StorageCtx<'_>,
        calldata: &[u8],
        upgrade: BaseUpgrade,
    ) -> PrecompileResult;
    fn dispatch_with_observer(
        self,
        ctx: StorageCtx<'_>,
        calldata: &[u8],
        upgrade: BaseUpgrade,
    ) -> PrecompileResult;
    fn domain_separator(self, ctx: StorageCtx<'_>) -> B256;
    fn grant_first_admin(self, ctx: StorageCtx<'_>, upgrade: BaseUpgrade);
}

#[derive(Debug)]
pub struct Suite<V: TokenVariant> {
    pub variant: V,
    pub upgrade: BaseUpgrade,
    pub name: &'static str,
    pub symbol: &'static str,
    pub roots: Roots,
}

type GasFootprint = (&'static str, (u64, u64, u64));

#[derive(Debug)]
pub struct Roots {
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
pub fn make_seizable(token: &mut impl TokenAccounting) {
    token.set_policy_id(B20PolicyType::SeizeExempt.id(), POLICY_ID).unwrap();
    token.set_policy_id(B20PolicyType::SeizeReceiver.id(), POLICY_ID_2).unwrap();
}

impl<V: TokenVariant> Suite<V> {
    pub fn fresh(&self) -> HashMapStorageProvider {
        V::fresh(self.upgrade, self.name, self.symbol)
    }

    /// Mutates raw token storage through the accounting port (test setup only).
    pub fn seed(&self, storage: &mut HashMapStorageProvider, f: impl FnOnce(&mut V::Storage<'_>)) {
        StorageCtx::enter(storage, |ctx| {
            f(&mut V::storage(ctx));
        });
    }

    /// Reads token state through the accounting port.
    pub fn read<R>(
        &self,
        storage: &mut HashMapStorageProvider,
        f: impl FnOnce(&V::Storage<'_>) -> R,
    ) -> R {
        StorageCtx::enter(storage, |ctx| f(&V::storage(ctx)))
    }

    /// Drives one op through the resolver-gated unprivileged path.
    pub fn op(
        &self,
        storage: &mut HashMapStorageProvider,
        caller: Address,
        policy: FakePolicyAccounting,
        calldata: Vec<u8>,
    ) -> Result<Bytes, BasePrecompileError> {
        storage.set_caller(caller);
        StorageCtx::enter(storage, |ctx| {
            let version = self
                .variant
                .resolve(self.upgrade)
                .expect("the suite's upgrade activates a version");
            version.route(ctx, policy, &calldata, false)
        })
    }

    /// Drives one op with factory-init privilege (guards skipped).
    pub fn op_privileged(
        &self,
        storage: &mut HashMapStorageProvider,
        caller: Address,
        policy: FakePolicyAccounting,
        calldata: Vec<u8>,
    ) -> Result<Bytes, BasePrecompileError> {
        storage.set_caller(caller);
        StorageCtx::enter(storage, |ctx| self.variant.route(ctx, policy, &calldata, true))
    }

    /// Runs `calldata` privileged after `setup`, returning `(sload, sstore, keccak256)` counts.
    pub fn gas(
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
    pub fn domain_separator(&self, storage: &mut HashMapStorageProvider) -> B256 {
        StorageCtx::enter(storage, |ctx| self.variant.domain_separator(ctx))
    }

    // transfer

    pub fn golden_transfer_privileged(&self) {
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

    pub fn golden_transfer_unprivileged_allowed(&self) {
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

    pub fn golden_transfer_unprivileged_blocked_sender_reverts(&self) {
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

    pub fn golden_transfer_reverts_zero_receiver(&self) {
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

    pub fn golden_transfer_reverts_insufficient_balance(&self) {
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

    pub fn golden_transfer_reverts_when_paused(&self) {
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

    pub fn golden_transfer_from_finite_allowance_decrements(&self) {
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

    pub fn golden_transfer_from_infinite_allowance_not_decremented(&self) {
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

    pub fn golden_transfer_from_reverts_insufficient_allowance(&self) {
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

    pub fn golden_transfer_from_unprivileged_enforces_executor_policy(&self) {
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

    pub fn golden_approve_sets_allowance_and_emits(&self) {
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

    pub fn golden_approve_reverts_zero_spender(&self) {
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

    pub fn golden_mint_privileged_still_enforces_receiver_policy(&self) {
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

    pub fn golden_mint_unprivileged_requires_role_and_policy(&self) {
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

    pub fn golden_mint_reverts_over_supply_cap(&self) {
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

    pub fn golden_burn_requires_role_then_reduces_supply(&self) {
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

    pub fn golden_burn_blocked_destroys_from_blocked_account(&self) {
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

    pub fn golden_burn_blocked_reverts_when_not_blocked(&self) {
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

    pub fn golden_pause_sets_feature_bit(&self) {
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

    pub fn golden_unpause_clears_feature_bit(&self) {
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

    pub fn golden_pause_reverts_empty_feature_set(&self) {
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

    pub fn golden_pause_unprivileged_requires_role(&self) {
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

    pub fn golden_update_supply_cap(&self) {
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

    pub fn golden_update_supply_cap_reverts_below_supply(&self) {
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

    pub fn golden_update_name_emits_name_and_domain_changed(&self) {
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

    pub fn golden_update_symbol(&self) {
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

    pub fn golden_update_contract_uri(&self) {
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

    pub fn golden_grant_role(&self) {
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

    pub fn golden_revoke_role(&self) {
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

    pub fn golden_revoke_last_admin_rejected(&self) {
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

    pub fn golden_renounce_role(&self) {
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

    pub fn golden_renounce_role_bad_confirmation(&self) {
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

    pub fn golden_renounce_last_admin(&self) {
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

    pub fn golden_renounce_last_admin_reverts_when_not_sole(&self) {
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

    pub fn golden_set_role_admin(&self) {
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

    pub fn golden_update_policy(&self) {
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

    pub fn golden_update_policy_reverts_missing_policy(&self) {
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

    // additional branch coverage: unprivileged auth guards + revert edges

    pub fn golden_transfer_reverts_zero_sender(&self) {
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

    pub fn golden_transfer_from_reverts_zero_receiver(&self) {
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

    pub fn golden_transfer_from_reverts_zero_sender(&self) {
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

    pub fn golden_approve_reverts_zero_approver(&self) {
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

    pub fn golden_mint_reverts_zero_receiver(&self) {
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

    pub fn golden_burn_reverts_insufficient_balance(&self) {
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

    pub fn golden_burn_blocked_unprivileged_requires_role(&self) {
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

    pub fn golden_unpause_reverts_empty_feature_set(&self) {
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

    pub fn golden_unpause_unprivileged_requires_role(&self) {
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
    pub fn assert_unprivileged_requires_role(&self, calldata: Vec<u8>, role: B256) {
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

    pub fn golden_update_supply_cap_unprivileged_requires_role(&self) {
        self.assert_unprivileged_requires_role(
            IB20::updateSupplyCapCall { newSupplyCap: u(1) }.abi_encode(),
            B20TokenRole::DefaultAdmin.id(),
        );
    }

    pub fn golden_update_name_unprivileged_requires_role(&self) {
        self.assert_unprivileged_requires_role(
            IB20::updateNameCall { newName: "x".into() }.abi_encode(),
            B20TokenRole::Metadata.id(),
        );
    }

    pub fn golden_update_symbol_unprivileged_requires_role(&self) {
        self.assert_unprivileged_requires_role(
            IB20::updateSymbolCall { newSymbol: "x".into() }.abi_encode(),
            B20TokenRole::Metadata.id(),
        );
    }

    pub fn golden_update_contract_uri_unprivileged_requires_role(&self) {
        self.assert_unprivileged_requires_role(
            IB20::updateContractURICall { newURI: "x".into() }.abi_encode(),
            B20TokenRole::Metadata.id(),
        );
    }

    pub fn golden_update_policy_unprivileged_requires_role(&self) {
        self.assert_unprivileged_requires_role(
            IB20::updatePolicyCall {
                policyScope: B20PolicyType::TransferSender.id(),
                newPolicyId: 1,
            }
            .abi_encode(),
            B20TokenRole::DefaultAdmin.id(),
        );
    }

    pub fn golden_grant_role_unprivileged_no_admin_reverts(&self) {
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

    pub fn golden_grant_role_unprivileged_non_admin_caller_reverts(&self) {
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

    pub fn golden_revoke_role_unprivileged_non_admin_caller_reverts(&self) {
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

    pub fn golden_set_role_admin_unprivileged_non_admin_caller_reverts(&self) {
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

    pub fn golden_renounce_role_reverts_last_admin(&self) {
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

    pub fn golden_grant_default_admin_bumps_member_count(&self) {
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

    pub fn golden_grant_role_idempotent_when_already_held(&self) {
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

    pub fn golden_revoke_role_noop_when_not_held(&self) {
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
}
