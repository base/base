//! Versioned business logic for the stablecoin B-20 precompile.
//!
//! [`Stablecoin`] (in [`interface`](self)) is the append-only business-logic
//! interface each version implements; [`B20StablecoinToken`] is the minimal
//! storage + policy holder the logic operates on; [`StablecoinV1`] is the first
//! frozen implementation (activated at Beryl), [`StablecoinV2`] the second (activated
//! at Cobalt), and [`StablecoinV3`] the third (activated at Denim).

use alloy_primitives::Address;

use crate::{PolicyAccounting, PolicyRegistryLogic, PolicyVersion, StablecoinAccounting, Token};

mod interface;
pub use interface::Stablecoin;

mod v1;
pub use v1::StablecoinV1;

mod v2;
pub use v2::StablecoinV2;

mod v3;
pub use v3::StablecoinV3;

/// Storage + policy binding the stablecoin logic operates on.
///
/// A minimal `(accounting, policy, policy_version)` holder implementing [`Token`];
/// it carries no behavior of its own — all business logic lives in the version
/// implementations resolved from [`crate::StablecoinVersions`]. Authorization goes
/// through [`crate::PolicyRegistryLogic`] via [`Token::policy`].
#[derive(Debug, Clone)]
pub struct B20StablecoinToken<S: StablecoinAccounting, A: PolicyAccounting> {
    accounting: S,
    policy: A,
    policy_version: PolicyVersion,
}

impl<S: StablecoinAccounting, A: PolicyAccounting> B20StablecoinToken<S, A> {
    /// Creates a holder backed by token storage, policy-registry storage, and version.
    pub const fn with_storage_and_policy(
        accounting: S,
        policy: A,
        policy_version: PolicyVersion,
    ) -> Self {
        Self { accounting, policy, policy_version }
    }
}

impl<S: StablecoinAccounting, A: PolicyAccounting> Token for B20StablecoinToken<S, A> {
    type Accounting = S;
    type PolicyAccounting = A;

    fn accounting(&self) -> &S {
        &self.accounting
    }

    fn accounting_mut(&mut self) -> &mut S {
        &mut self.accounting
    }

    fn policy(&self) -> &dyn PolicyRegistryLogic<A> {
        self.policy_version.implementation()
    }

    fn policy_storage(&self) -> &A {
        &self.policy
    }

    fn policy_storage_mut(&mut self) -> &mut A {
        &mut self.policy
    }

    fn token_address(&self) -> Address {
        self.accounting.token_address()
    }
}

#[cfg(test)]
mod tests {
    use alloc::{string::ToString, vec};

    use alloy_primitives::{Address, B256, U256};
    use alloy_sol_types::SolEvent;
    use base_precompile_storage::BasePrecompileError;
    use rstest::rstest;

    use crate::{
        B20PolicyType, B20StablecoinToken, B20TokenRole, FakePolicyAccounting, IB20,
        InMemoryTokenAccounting, PermitArgs, PolicyRegistryStorage, PolicyVersion,
        StablecoinVersion, Token, TokenAccounting,
        common::test_utils::fixtures::{
            ADMIN, ALICE, BOB, CHAIN_ID, MEMO, anvil_owner, event_sigs, fund, grant,
            last_event_sig, make_seizable, signed_permit,
        },
    };

    pub(super) const TOKEN: Address = Address::repeat_byte(0x22);

    /// Accounting seeded with the stablecoin metadata these tests assume.
    fn accounting() -> InMemoryTokenAccounting {
        let mut accounting = InMemoryTokenAccounting::new(TOKEN);
        accounting.name = "USD Coin".to_string();
        accounting.symbol = "USDC".to_string();
        accounting.currency = "USD".to_string();
        accounting
    }

    pub(super) type Tok = B20StablecoinToken<InMemoryTokenAccounting, FakePolicyAccounting>;

    pub(super) fn token() -> Tok {
        B20StablecoinToken::with_storage_and_policy(
            accounting(),
            FakePolicyAccounting::with_caller(ADMIN),
            PolicyVersion::V1,
        )
    }

    #[rstest]
    fn seize_ignores_receiver_policy_on_to(
        #[values(StablecoinVersion::V2, StablecoinVersion::V3)] version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(50u64));
        make_seizable(&mut tok);
        grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);
        // A normal transfer to BOB would revert on this; seize does not consult it.
        tok.accounting_mut()
            .set_policy_id(
                B20PolicyType::TransferReceiver.id(),
                PolicyRegistryStorage::ALWAYS_BLOCK_ID,
            )
            .unwrap();
        logic.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(50u64), MEMO).unwrap();
        assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(50u64));
    }

    #[rstest]
    fn seize_reverts_when_receiver_policy_forbids(
        #[values(StablecoinVersion::V2, StablecoinVersion::V3)] version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(50u64));
        make_seizable(&mut tok);
        grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);
        tok.accounting_mut()
            .set_policy_id(
                B20PolicyType::SeizeReceiver.id(),
                PolicyRegistryStorage::ALWAYS_BLOCK_ID,
            )
            .unwrap();
        let err =
            logic.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(1u64), MEMO).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::PolicyForbids {
                policyScope: B20PolicyType::SeizeReceiver.id(),
                policyId: PolicyRegistryStorage::ALWAYS_BLOCK_ID,
            })
        );
    }

    #[rstest]
    fn seize_unset_receiver_policy_allows_any_destination(
        #[values(StablecoinVersion::V2, StablecoinVersion::V3)] version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(50u64));
        make_seizable(&mut tok);
        grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);
        // SEIZE_RECEIVER_POLICY left unset => ALWAYS_ALLOW => any destination is allowed.
        logic.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(50u64), MEMO).unwrap();
        assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(50u64));
    }

    #[rstest]
    fn seize_succeeds_with_configured_receiver_policy_allow(
        #[values(StablecoinVersion::V2, StablecoinVersion::V3)] version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(50u64));
        make_seizable(&mut tok);
        grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);
        tok.accounting_mut()
            .set_policy_id(
                B20PolicyType::SeizeReceiver.id(),
                PolicyRegistryStorage::ALWAYS_ALLOW_ID,
            )
            .unwrap();
        logic.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(50u64), MEMO).unwrap();
        assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(50u64));
    }

    #[rstest]
    fn seize_requires_role(
        #[values(StablecoinVersion::V2, StablecoinVersion::V3)] version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        make_seizable(&mut tok);
        let err =
            logic.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(1u64), MEMO).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ADMIN,
                neededRole: B20TokenRole::Seize.id(),
            })
        );
    }

    // --- transfer ---

    #[rstest]
    fn transfer_moves_balance_and_emits_transfer(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(100u64));
        logic.transfer(&mut tok, ALICE, BOB, U256::from(30u64), true).unwrap();
        assert_eq!(tok.accounting().balance_of(ALICE).unwrap(), U256::from(70u64));
        assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(30u64));
        assert_eq!(last_event_sig(&tok), IB20::Transfer::SIGNATURE_HASH);
    }

    #[rstest]
    fn transfer_reverts_when_paused(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(10u64));
        logic.pause(&mut tok, ADMIN, vec![IB20::PausableFeature::TRANSFER], true).unwrap();
        let err = logic.transfer(&mut tok, ALICE, BOB, U256::from(1u64), true).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::ContractPaused {
                feature: IB20::PausableFeature::TRANSFER,
            })
        );
    }

    // --- transfer_from ---

    #[rstest]
    fn transfer_from_decrements_finite_allowance(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(100u64));
        tok.accounting_mut().set_allowance(ALICE, BOB, U256::from(40u64)).unwrap();
        logic.transfer_from(&mut tok, BOB, ALICE, BOB, U256::from(30u64), true).unwrap();
        assert_eq!(tok.accounting().allowance(ALICE, BOB).unwrap(), U256::from(10u64));
        assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(30u64));
    }

    #[rstest]
    fn transfer_from_infinite_allowance_is_not_decremented(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(100u64));
        tok.accounting_mut().set_allowance(ALICE, BOB, U256::MAX).unwrap();
        logic.transfer_from(&mut tok, BOB, ALICE, BOB, U256::from(30u64), true).unwrap();
        assert_eq!(tok.accounting().allowance(ALICE, BOB).unwrap(), U256::MAX);
    }

    // --- approve ---

    #[rstest]
    fn approve_sets_allowance_and_emits(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        logic.approve(&mut tok, ALICE, BOB, U256::from(50u64)).unwrap();
        assert_eq!(tok.accounting().allowance(ALICE, BOB).unwrap(), U256::from(50u64));
        assert_eq!(last_event_sig(&tok), IB20::Approval::SIGNATURE_HASH);
    }

    #[rstest]
    fn mint_reverts_over_supply_cap(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        tok.accounting_mut().set_supply_cap(U256::from(50u64)).unwrap();
        let err = logic.mint(&mut tok, ADMIN, BOB, U256::from(100u64), true).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::SupplyCapExceeded {
                cap: U256::from(50u64),
                attempted: U256::from(100u64),
            })
        );
    }

    #[rstest]
    fn burn_blocked_destroys_from_unauthorized_account(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(100u64));
        tok.accounting_mut()
            .set_policy_id(
                B20PolicyType::TransferSender.id(),
                PolicyRegistryStorage::ALWAYS_BLOCK_ID,
            )
            .unwrap();
        logic.burn_blocked(&mut tok, ADMIN, ALICE, U256::from(40u64), true).unwrap();
        assert_eq!(tok.accounting().balance_of(ALICE).unwrap(), U256::from(60u64));
        assert_eq!(last_event_sig(&tok), IB20::BurnedBlocked::SIGNATURE_HASH);
    }

    // --- roles ---

    #[rstest]
    fn grant_role_privileged_grants_and_emits(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        logic.grant_role(&mut tok, ADMIN, B20TokenRole::Mint.id(), ALICE, true).unwrap();
        assert!(tok.accounting().has_role(B20TokenRole::Mint.id(), ALICE).unwrap());
        assert_eq!(last_event_sig(&tok), IB20::RoleGranted::SIGNATURE_HASH);
    }

    #[rstest]
    fn revoke_last_admin_is_rejected(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        grant(&mut tok, B20TokenRole::DefaultAdmin.id(), ADMIN);
        let err = logic
            .revoke_role(&mut tok, ADMIN, B20TokenRole::DefaultAdmin.id(), ADMIN, true)
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20::LastAdminCannotRenounce {}));
    }

    #[rstest]
    fn grant_role_unchecked_bumps_admin_count(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        logic
            .grant_role_unchecked(&mut tok, B20TokenRole::DefaultAdmin.id(), ADMIN, TOKEN)
            .unwrap();
        assert!(tok.accounting().has_role(B20TokenRole::DefaultAdmin.id(), ADMIN).unwrap());
        assert_eq!(
            tok.accounting().role_member_count(B20TokenRole::DefaultAdmin.id()).unwrap(),
            U256::ONE
        );
    }

    // --- policy ---

    #[rstest]
    fn update_policy_sets_new_id(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        tok.policy_storage_mut().create_existing_policy(7);
        logic.update_policy(&mut tok, ADMIN, B20PolicyType::TransferSender.id(), 7, true).unwrap();
        assert_eq!(tok.accounting().policy_id(B20PolicyType::TransferSender.id()).unwrap(), 7);
    }

    #[rstest]
    fn policy_id_rejects_unsupported_scope(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let tok = token();
        let scope = B256::repeat_byte(0xEE);
        let err = logic.policy_id(&tok, scope).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::UnsupportedPolicyType { policyScope: scope })
        );
    }

    // --- permit ---

    #[rstest]
    fn permit_sets_allowance_and_increments_nonce(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        let owner = anvil_owner();
        let args = signed_permit(
            &tok,
            logic.domain_separator(&tok, CHAIN_ID).unwrap(),
            owner,
            BOB,
            U256::from(500u64),
            U256::MAX,
        );
        logic.permit(&mut tok, CHAIN_ID, U256::ZERO, args).unwrap();
        assert_eq!(tok.accounting().allowance(owner, BOB).unwrap(), U256::from(500u64));
        assert_eq!(tok.accounting().nonce(owner).unwrap(), U256::ONE);
    }

    #[rstest]
    fn permit_reverts_when_expired(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        let owner = anvil_owner();
        let args = signed_permit(
            &tok,
            logic.domain_separator(&tok, CHAIN_ID).unwrap(),
            owner,
            BOB,
            U256::from(1u64),
            U256::from(10u64),
        );
        let err = logic.permit(&mut tok, CHAIN_ID, U256::from(11u64), args).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::ExpiredSignature { deadline: U256::from(10u64) })
        );
    }

    #[rstest]
    fn is_initialized_reflects_storage(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        assert!(logic.is_initialized(&tok).unwrap());
        tok.accounting_mut().initialized = false;
        assert!(!logic.is_initialized(&tok).unwrap());
    }

    #[rstest]
    fn mint_unprivileged_requires_mint_role(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        let err = logic.mint(&mut tok, ALICE, BOB, U256::from(1u64), false).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ALICE,
                neededRole: B20TokenRole::Mint.id(),
            })
        );
    }

    #[rstest]
    fn seize_reverts_on_zero_receiver(
        #[values(StablecoinVersion::V2, StablecoinVersion::V3)] version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        make_seizable(&mut tok);
        grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);
        let err = logic
            .seize_with_memo(&mut tok, ADMIN, ALICE, Address::ZERO, U256::from(1u64), MEMO)
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InvalidReceiver { receiver: Address::ZERO })
        );
    }

    #[rstest]
    fn transfer_reverts_on_zero_receiver(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(10u64));
        let err =
            logic.transfer(&mut tok, ALICE, Address::ZERO, U256::from(1u64), true).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InvalidReceiver { receiver: Address::ZERO })
        );
    }

    #[rstest]
    fn seize_moves_balance_and_emits_transfer_memo_event(
        #[values(StablecoinVersion::V2, StablecoinVersion::V3)] version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(100u64));
        make_seizable(&mut tok);
        grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);
        let supply = tok.accounting().total_supply().unwrap();

        logic.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(40u64), MEMO).unwrap();

        assert_eq!(tok.accounting().balance_of(ALICE).unwrap(), U256::from(60u64));
        assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(40u64));
        assert_eq!(tok.accounting().total_supply().unwrap(), supply, "seize is a transfer");
        assert_eq!(
            event_sigs(&tok),
            vec![
                IB20::Transfer::SIGNATURE_HASH,
                IB20::Memo::SIGNATURE_HASH,
                IB20::Seized::SIGNATURE_HASH,
            ]
        );
    }

    #[rstest]
    fn seize_reverts_when_account_not_seizable(
        #[values(StablecoinVersion::V2, StablecoinVersion::V3)] version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(100u64));
        grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);
        // SEIZE_EXEMPT_POLICY unset => ALWAYS_ALLOW => ALICE authorized (exempt) => not seizable.
        let err =
            logic.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(1u64), MEMO).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20::AccountNotSeizable { account: ALICE }));
    }

    #[rstest]
    fn seize_reverts_on_zero_from(
        #[values(StablecoinVersion::V2, StablecoinVersion::V3)] version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        // A non-default `SeizeExempt` (here ALWAYS_BLOCK via `make_seizable`) treats the zero
        // address as seizable, so without the `from != 0` guard a zero-amount seize from the zero
        // address would emit a misleading `Transfer(0x0, to, 0)` that indexers read as a mint.
        make_seizable(&mut tok);
        grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);

        let err = logic
            .seize_with_memo(&mut tok, ADMIN, Address::ZERO, BOB, U256::ZERO, MEMO)
            .unwrap_err();

        assert_eq!(err, BasePrecompileError::revert(IB20::InvalidSender { sender: Address::ZERO }));
        assert!(
            event_sigs(&tok).is_empty(),
            "no misleading Transfer/Memo/Seized on a rejected zero-from seize"
        );
    }

    #[rstest]
    fn seize_reverts_on_self_seize(
        #[values(StablecoinVersion::V2, StablecoinVersion::V3)] version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(100u64));
        make_seizable(&mut tok);
        grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);

        let err = logic
            .seize_with_memo(&mut tok, ADMIN, ALICE, ALICE, U256::from(1u64), MEMO)
            .unwrap_err();

        assert_eq!(err, BasePrecompileError::revert(IB20::InvalidReceiver { receiver: ALICE }));
        assert_eq!(
            tok.accounting().balance_of(ALICE).unwrap(),
            U256::from(100u64),
            "balance unchanged"
        );
        assert!(
            event_sigs(&tok).is_empty(),
            "no misleading Transfer/Memo/Seized on a rejected self-seize"
        );
    }

    #[rstest]
    fn seize_exempt_policy_beats_receiver_policy(
        #[values(StablecoinVersion::V2, StablecoinVersion::V3)] version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);
        // SEIZE_EXEMPT unset => ALICE not seizable; SEIZE_RECEIVER blocks BOB. Exempt check fires first.
        tok.accounting_mut()
            .set_policy_id(
                B20PolicyType::SeizeReceiver.id(),
                PolicyRegistryStorage::ALWAYS_BLOCK_ID,
            )
            .unwrap();
        let err =
            logic.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(1u64), MEMO).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20::AccountNotSeizable { account: ALICE }));
    }

    #[rstest]
    fn seize_receiver_policy_beats_balance(
        #[values(StablecoinVersion::V2, StablecoinVersion::V3)] version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        make_seizable(&mut tok);
        grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);
        // ALICE is seizable and has zero balance, but the receiver policy forbids BOB first.
        tok.accounting_mut()
            .set_policy_id(
                B20PolicyType::SeizeReceiver.id(),
                PolicyRegistryStorage::ALWAYS_BLOCK_ID,
            )
            .unwrap();
        let err =
            logic.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(1u64), MEMO).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::PolicyForbids {
                policyScope: B20PolicyType::SeizeReceiver.id(),
                policyId: PolicyRegistryStorage::ALWAYS_BLOCK_ID,
            })
        );
    }

    #[rstest]
    fn seize_reverts_when_seize_paused(
        #[values(StablecoinVersion::V2, StablecoinVersion::V3)] version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        make_seizable(&mut tok);
        logic.pause(&mut tok, ADMIN, vec![IB20::PausableFeature::SEIZE], true).unwrap();
        let err =
            logic.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(1u64), MEMO).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::ContractPaused {
                feature: IB20::PausableFeature::SEIZE
            })
        );
    }

    #[rstest]
    fn permit_charges_metered_hashing_and_fixed_recovery(
        #[values(StablecoinVersion::V2, StablecoinVersion::V3)] version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        let owner = anvil_owner();
        let args = signed_permit(
            &tok,
            logic.domain_separator(&tok, CHAIN_ID).unwrap(),
            owner,
            BOB,
            U256::from(500u64),
            U256::MAX,
        );

        // `signed_permit` computes the domain separator during setup, so measure deltas.
        let keccak_before = tok.accounting().keccak_charges.get();
        let gas_before = tok.accounting().gas_deducted.get();

        logic.permit(&mut tok, CHAIN_ID, U256::ZERO, args).unwrap();

        // domain separator (name, version, encoded) + signing digest (struct hash, digest) = 5.
        assert_eq!(tok.accounting().keccak_charges.get() - keccak_before, 5);
        // Fixed ECRECOVER-comparable recovery charge, applied exactly once.
        assert_eq!(tok.accounting().gas_deducted.get() - gas_before, PermitArgs::RECOVER_GAS);
    }

    #[rstest]
    fn caught_revert_permit_loop_charges_each_iteration(
        #[values(StablecoinVersion::V2, StablecoinVersion::V3)] version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        let owner = anvil_owner();
        // Realistic DoS shape: a valid, recoverable signature but an unrelated `owner`, so every
        // call performs the full EIP-712 hashing and secp256k1 recovery and then reverts
        // `InvalidSigner` (before the nonce is bumped, so the same args replays each iteration).
        let mut args = signed_permit(
            &tok,
            logic.domain_separator(&tok, CHAIN_ID).unwrap(),
            owner,
            BOB,
            U256::from(1u64),
            U256::MAX,
        );
        args.owner = Address::repeat_byte(0xcc);

        const ITERATIONS: u64 = 8;
        let keccak_before = tok.accounting().keccak_charges.get();
        let gas_before = tok.accounting().gas_deducted.get();
        for _ in 0..ITERATIONS {
            assert!(logic.permit(&mut tok, CHAIN_ID, U256::ZERO, args.clone()).is_err());
        }

        // A caught-revert loop no longer runs for free: hashing and recovery metering scale
        // linearly with the number of calls.
        assert_eq!(tok.accounting().keccak_charges.get() - keccak_before, 5 * ITERATIONS);
        assert_eq!(
            tok.accounting().gas_deducted.get() - gas_before,
            PermitArgs::RECOVER_GAS * ITERATIONS
        );
    }

    #[rstest]
    fn transfer_unprivileged_enforces_transfer_policies(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(100u64));
        // ALLOWLIST with no members → sender/receiver policy checks revert.
        const POLICY: u64 = (1u64 << 56) | 7;
        tok.accounting_mut().set_policy_id(B20PolicyType::TransferSender.id(), POLICY).unwrap();
        tok.accounting_mut().set_policy_id(B20PolicyType::TransferReceiver.id(), POLICY).unwrap();
        tok.policy_storage_mut().create_existing_policy(POLICY);
        assert!(logic.transfer(&mut tok, ALICE, BOB, U256::from(10u64), false).is_err());
        // Authorize both parties → transfer succeeds through the guard path.
        tok.policy_storage_mut().allow(POLICY, ALICE);
        tok.policy_storage_mut().allow(POLICY, BOB);
        logic.transfer(&mut tok, ALICE, BOB, U256::from(10u64), false).unwrap();
        assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(10u64));
    }

    #[rstest]
    fn transfer_from_reverts_on_insufficient_allowance(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(100u64));
        tok.accounting_mut().set_allowance(ALICE, BOB, U256::from(5u64)).unwrap();
        let err =
            logic.transfer_from(&mut tok, BOB, ALICE, BOB, U256::from(30u64), true).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InsufficientAllowance {
                spender: BOB,
                allowance: U256::from(5u64),
                needed: U256::from(30u64),
            })
        );
    }

    // --- mint ---

    #[rstest]
    fn mint_privileged_increases_supply_and_balance(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        tok.policy_storage_mut().allow(0, BOB); // MintReceiver policy is enforced even when privileged
        logic.mint(&mut tok, ADMIN, BOB, U256::from(100u64), true).unwrap();
        assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(100u64));
        assert_eq!(tok.accounting().total_supply().unwrap(), U256::from(100u64));
        assert_eq!(last_event_sig(&tok), IB20::Transfer::SIGNATURE_HASH);
    }

    // --- burn / burn_blocked ---

    #[rstest]
    fn burn_requires_role_then_decreases_supply(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(100u64));
        let err = logic.burn(&mut tok, ALICE, U256::from(1u64)).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ALICE,
                neededRole: B20TokenRole::Burn.id(),
            })
        );
        grant(&mut tok, B20TokenRole::Burn.id(), ALICE);
        logic.burn(&mut tok, ALICE, U256::from(40u64)).unwrap();
        assert_eq!(tok.accounting().balance_of(ALICE).unwrap(), U256::from(60u64));
        assert_eq!(tok.accounting().total_supply().unwrap(), U256::from(60u64));
        assert_eq!(last_event_sig(&tok), IB20::Transfer::SIGNATURE_HASH);
    }

    // --- pause ---

    #[rstest]
    fn pause_and_unpause_toggle_feature_bit(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        logic.pause(&mut tok, ADMIN, vec![IB20::PausableFeature::MINT], true).unwrap();
        assert!(logic.is_paused(&tok, IB20::PausableFeature::MINT).unwrap());
        assert!(!logic.is_paused(&tok, IB20::PausableFeature::TRANSFER).unwrap());
        logic.unpause(&mut tok, ADMIN, vec![IB20::PausableFeature::MINT], true).unwrap();
        assert!(!logic.is_paused(&tok, IB20::PausableFeature::MINT).unwrap());
    }

    #[rstest]
    fn pause_reverts_on_empty_feature_set(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        let err = logic.pause(&mut tok, ADMIN, vec![], true).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20::EmptyFeatureSet {}));
    }

    // --- config / metadata ---

    #[rstest]
    fn update_supply_cap_sets_and_emits(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        logic.update_supply_cap(&mut tok, ADMIN, U256::from(1_000u64), true).unwrap();
        assert_eq!(tok.accounting().supply_cap().unwrap(), U256::from(1_000u64));
        assert_eq!(last_event_sig(&tok), IB20::SupplyCapUpdated::SIGNATURE_HASH);
    }

    #[rstest]
    fn update_name_emits_name_updated_and_domain_changed(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        logic.update_name(&mut tok, ADMIN, "New Name".to_string(), true).unwrap();
        assert_eq!(tok.accounting().name().unwrap(), "New Name");
        let events = &tok.accounting().events;
        assert_eq!(events[events.len() - 2].topics()[0], IB20::NameUpdated::SIGNATURE_HASH);
        assert_eq!(events[events.len() - 1].topics()[0], IB20::EIP712DomainChanged::SIGNATURE_HASH);
    }

    #[rstest]
    fn revoke_role_privileged_revokes_and_emits(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        grant(&mut tok, B20TokenRole::Mint.id(), ALICE);
        logic.revoke_role(&mut tok, ADMIN, B20TokenRole::Mint.id(), ALICE, true).unwrap();
        assert!(!tok.accounting().has_role(B20TokenRole::Mint.id(), ALICE).unwrap());
        assert_eq!(last_event_sig(&tok), IB20::RoleRevoked::SIGNATURE_HASH);
    }

    #[rstest]
    fn update_policy_reverts_when_policy_missing(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        let err = logic
            .update_policy(&mut tok, ADMIN, B20PolicyType::TransferSender.id(), 99, true)
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20::PolicyNotFound { policyId: 99 }));
    }

    #[rstest]
    fn permit_replay_is_rejected(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        let owner = anvil_owner();
        let args = signed_permit(
            &tok,
            logic.domain_separator(&tok, CHAIN_ID).unwrap(),
            owner,
            BOB,
            U256::from(1u64),
            U256::MAX,
        );
        logic.permit(&mut tok, CHAIN_ID, U256::ZERO, args.clone()).unwrap();
        // Same (v, r, s): the nonce has advanced, so recovery no longer matches `owner`.
        assert!(logic.permit(&mut tok, CHAIN_ID, U256::ZERO, args).is_err());
    }

    // --- reads ---

    #[rstest]
    fn currency_reads_storage(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let tok = token();
        assert_eq!(logic.currency(&tok).unwrap(), "USD");
    }

    #[rstest]
    fn domain_separator_is_deterministic_and_chain_specific(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let tok = token();
        assert_eq!(
            logic.domain_separator(&tok, CHAIN_ID).unwrap(),
            logic.domain_separator(&tok, CHAIN_ID).unwrap()
        );
        assert_ne!(
            logic.domain_separator(&tok, 1).unwrap(),
            logic.domain_separator(&tok, 2).unwrap()
        );
    }

    #[rstest]
    fn paused_features_reports_active_set(
        #[values(StablecoinVersion::V2, StablecoinVersion::V3)] version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        logic
            .pause(
                &mut tok,
                ADMIN,
                vec![
                    IB20::PausableFeature::MINT,
                    IB20::PausableFeature::BURN,
                    IB20::PausableFeature::SEIZE,
                ],
                true,
            )
            .unwrap();
        let features = logic.paused_features(&tok).unwrap();
        assert_eq!(features.len(), 3);
        assert!(features.contains(&IB20::PausableFeature::SEIZE));
        assert!(logic.is_paused(&tok, IB20::PausableFeature::SEIZE).unwrap());
    }

    #[rstest]
    fn transfer_reverts_on_insufficient_balance(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(10u64));
        let err = logic.transfer(&mut tok, ALICE, BOB, U256::from(50u64), true).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InsufficientBalance {
                sender: ALICE,
                balance: U256::from(10u64),
                needed: U256::from(50u64),
            })
        );
    }

    #[rstest]
    fn approve_reverts_on_zero_spender(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        let err = logic.approve(&mut tok, ALICE, Address::ZERO, U256::from(1u64)).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InvalidSpender { spender: Address::ZERO })
        );
    }

    #[rstest]
    fn burn_blocked_reverts_when_account_not_blocked(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(100u64));
        // Default ALWAYS_ALLOW authorizes ALICE => not blocked.
        let err = logic.burn_blocked(&mut tok, ADMIN, ALICE, U256::from(1u64), true).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20::AccountNotBlocked { account: ALICE }));
    }

    #[rstest]
    fn update_supply_cap_reverts_below_current_supply(
        #[values(StablecoinVersion::V1, StablecoinVersion::V2, StablecoinVersion::V3)]
        version: StablecoinVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(500u64));
        let err = logic.update_supply_cap(&mut tok, ADMIN, U256::from(100u64), true).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InvalidSupplyCap {
                currentSupply: U256::from(500u64),
                proposedCap: U256::from(100u64),
            })
        );
    }
}
