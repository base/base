//! Shared token operations and cases. The variant module supplies its concrete storage,
//! ABI router and logic trait. Each version module supplies the fork, metadata and pins.
use alloy_primitives::{Address, B256, Bytes, U256};
use alloy_sol_types::{SolCall, SolEvent};
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    B20PolicyType, B20TokenRole, FakePolicyAccounting, IB20, TokenAccounting,
};
use base_precompile_storage::{BasePrecompileError, HashMapStorageProvider, StorageCtx};

use crate::common::{
    ADMIN, ALICE, BOB, CAROL, POLICY_ID, assert_token_root as assert_root, fund, give_role,
    last_topic0, ok_true, u,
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
}

#[derive(Debug)]
pub(crate) struct Suite<V: TokenVariant> {
    pub variant: V,
    pub upgrade: BaseUpgrade,
    pub name: &'static str,
    pub symbol: &'static str,
    pub roots: Roots,
}

#[derive(Debug)]
pub(crate) struct Roots {
    pub approve: B256,
    pub burn: B256,
    pub burn_blocked: B256,
    pub mint_priv: B256,
    pub mint_unpriv: B256,
    pub transfer_from_finite: B256,
    pub transfer_from_infinite: B256,
    pub transfer_priv: B256,
    pub transfer_unpriv: B256,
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
}
