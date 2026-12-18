//! Shared token operations and cases. The variant module supplies its concrete storage,
//! ABI router and logic trait. Each version module supplies the fork, metadata and pins.
use alloy_primitives::{Address, B256, Bytes};
use alloy_sol_types::{SolCall, SolEvent};
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{B20PolicyType, FakePolicyAccounting, IB20, TokenAccounting};
use base_precompile_storage::{BasePrecompileError, HashMapStorageProvider, StorageCtx};

use crate::common::{
    ADMIN, ALICE, BOB, POLICY_ID, assert_token_root as assert_root, fund, last_topic0, ok_true, u,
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
}
