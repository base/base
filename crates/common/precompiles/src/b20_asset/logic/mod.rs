//! Versioned business logic for the asset B-20 precompile.
//!
//! [`Asset`] (in [`interface`](self)) is the append-only business-logic
//! interface each version implements; [`B20AssetToken`] is the minimal
//! storage + policy holder the logic operates on; [`AssetV1`] is the first
//! frozen implementation (activated at Beryl), [`AssetV2`] the second (activated at
//! Cobalt), and [`AssetV3`] the third (activated at Denim).

use alloy_primitives::Address;

use crate::{AssetAccounting, PolicyAccounting, PolicyRegistryLogic, PolicyVersion, Token};

mod interface;
pub use interface::Asset;

mod v1;
pub use v1::AssetV1;

mod v2;
pub use v2::AssetV2;

mod v3;
pub use v3::AssetV3;

/// Storage + policy binding the asset logic operates on.
///
/// A minimal `(accounting, policy, policy_version)` holder implementing [`Token`];
/// it carries no behavior of its own — all business logic lives in the version
/// implementations resolved from [`crate::AssetVersions`]. Authorization goes
/// through [`crate::PolicyRegistryLogic`] via [`Token::policy`].
#[derive(Debug, Clone)]
pub struct B20AssetToken<S: AssetAccounting, A: PolicyAccounting> {
    accounting: S,
    policy: A,
    policy_version: PolicyVersion,
}

impl<S: AssetAccounting, A: PolicyAccounting> B20AssetToken<S, A> {
    /// Creates a holder backed by token storage, policy-registry storage, and version.
    pub const fn with_storage_and_policy(
        accounting: S,
        policy: A,
        policy_version: PolicyVersion,
    ) -> Self {
        Self { accounting, policy, policy_version }
    }
}

impl<S: AssetAccounting, A: PolicyAccounting> Token for B20AssetToken<S, A> {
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
    use alloc::{
        string::{String, ToString},
        vec,
    };

    use alloy_primitives::{Address, B256, FixedBytes, LogData, U256, keccak256};
    use alloy_sol_types::SolEvent;
    use base_precompile_storage::BasePrecompileError;
    use rstest::rstest;

    use crate::{
        AssetAccounting, AssetV1, AssetV2, AssetV3, AssetVersion, B20AssetStorage, B20AssetToken,
        B20PolicyType, B20TokenRole, FakePolicyAccounting, IB20, IB20Asset,
        InMemoryTokenAccounting, PermitArgs, PolicyRegistryStorage, PolicyVersion, Token,
        TokenAccounting,
        common::test_utils::fixtures::{
            ADMIN, ALICE, BOB, CHAIN_ID, MEMO, anvil_owner, event_sigs, fund, grant,
            last_event_sig, make_seizable, signed_permit,
        },
    };

    pub(super) const TOKEN: Address = Address::repeat_byte(0x21);

    /// Accounting seeded with the asset metadata and WAD multiplier these tests assume.
    fn accounting() -> InMemoryTokenAccounting {
        let mut accounting = InMemoryTokenAccounting::new(TOKEN);
        accounting.name = "Real World Asset".to_string();
        accounting.symbol = "RWA".to_string();
        accounting.decimals = 6;
        accounting.multiplier = B20AssetStorage::WAD;
        accounting
    }

    pub(super) type Tok = B20AssetToken<InMemoryTokenAccounting, FakePolicyAccounting>;

    pub(super) fn token() -> Tok {
        B20AssetToken::with_storage_and_policy(
            accounting(),
            FakePolicyAccounting::with_caller(ADMIN),
            PolicyVersion::V1,
        )
    }

    fn last_event(tok: &Tok) -> LogData {
        tok.accounting().events.last().unwrap().clone()
    }

    fn wad() -> U256 {
        B20AssetStorage::WAD
    }

    fn set_now(tok: &mut Tok, now: U256) {
        tok.accounting_mut().timestamp = now;
    }

    #[rstest]
    fn seize_ignores_receiver_policy_on_to(
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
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
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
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
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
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
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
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
    fn seize_requires_role(#[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion) {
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
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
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
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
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
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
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
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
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
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        logic.approve(&mut tok, ALICE, BOB, U256::from(50u64)).unwrap();
        assert_eq!(tok.accounting().allowance(ALICE, BOB).unwrap(), U256::from(50u64));
        assert_eq!(last_event_sig(&tok), IB20::Approval::SIGNATURE_HASH);
    }

    #[rstest]
    fn mint_reverts_over_supply_cap(
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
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
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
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
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        logic.grant_role(&mut tok, ADMIN, B20TokenRole::Mint.id(), ALICE, true).unwrap();
        assert!(tok.accounting().has_role(B20TokenRole::Mint.id(), ALICE).unwrap());
        assert_eq!(last_event_sig(&tok), IB20::RoleGranted::SIGNATURE_HASH);
    }

    #[rstest]
    fn revoke_last_admin_is_rejected(
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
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
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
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
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        tok.policy_storage_mut().create_existing_policy(7);
        logic.update_policy(&mut tok, ADMIN, B20PolicyType::TransferSender.id(), 7, true).unwrap();
        assert_eq!(tok.accounting().policy_id(B20PolicyType::TransferSender.id()).unwrap(), 7);
    }

    #[rstest]
    fn policy_id_rejects_unsupported_scope(
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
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
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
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
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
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
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        assert!(logic.is_initialized(&tok).unwrap());
        tok.accounting_mut().initialized = false;
        assert!(!logic.is_initialized(&tok).unwrap());
    }

    #[rstest]
    fn seize_reverts_on_zero_receiver(
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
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
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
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
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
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
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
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
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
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
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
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
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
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
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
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
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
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
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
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
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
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

    // --- mint ---

    #[rstest]
    fn mint_privileged_increases_supply_and_balance(
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        logic.mint(&mut tok, ADMIN, BOB, U256::from(100u64), true).unwrap();
        assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(100u64));
        assert_eq!(tok.accounting().total_supply().unwrap(), U256::from(100u64));
    }

    // --- burn ---

    #[rstest]
    fn burn_requires_role_then_decreases_supply(
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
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
    }

    // --- pause ---

    #[rstest]
    fn pause_and_unpause_toggle_feature_bit(
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        logic.pause(&mut tok, ADMIN, vec![IB20::PausableFeature::MINT], true).unwrap();
        assert!(logic.is_paused(&tok, IB20::PausableFeature::MINT).unwrap());
        logic.unpause(&mut tok, ADMIN, vec![IB20::PausableFeature::MINT], true).unwrap();
        assert!(!logic.is_paused(&tok, IB20::PausableFeature::MINT).unwrap());
    }

    // --- asset: multiplier ---

    #[rstest]
    fn to_scaled_balance_one_to_one_multiplier(
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let tok = token();
        assert_eq!(logic.to_scaled_balance(&tok, U256::from(100u64)).unwrap(), U256::from(100u64));
    }

    #[rstest]
    fn to_scaled_balance_two_to_one_multiplier(
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        tok.accounting_mut().set_multiplier(B20AssetStorage::WAD * U256::from(2u64)).unwrap();
        assert_eq!(logic.to_scaled_balance(&tok, U256::from(50u64)).unwrap(), U256::from(100u64));
    }

    #[rstest]
    fn scaled_balance_of_derives_from_balance(
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        tok.accounting_mut().set_balance(ALICE, U256::from(75u64)).unwrap();
        assert_eq!(logic.scaled_balance_of(&tok, ALICE).unwrap(), U256::from(75u64));
    }

    #[rstest]
    fn to_scaled_balance_overflows_when_product_exceeds_u256_max(
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        tok.accounting_mut().set_multiplier(U256::MAX / U256::from(2u64) + U256::ONE).unwrap();
        assert_eq!(
            logic.to_scaled_balance(&tok, U256::from(2u64)).unwrap_err(),
            BasePrecompileError::under_overflow()
        );
    }

    #[rstest]
    fn update_multiplier_rejects_zero(
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        let err = logic.update_multiplier(&mut tok, ADMIN, U256::ZERO, true).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20Asset::InvalidMultiplier {}));
    }

    // --- asset: batch mint ---

    #[rstest]
    fn batch_mint_increases_balances(
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        grant(&mut tok, B20TokenRole::Mint.id(), ALICE);
        // The inner mints enforce the MintReceiver policy even when privileged.
        logic
            .batch_mint(
                &mut tok,
                ALICE,
                vec![ALICE, BOB],
                vec![U256::from(100u64), U256::from(200u64)],
                false,
            )
            .unwrap();
        assert_eq!(tok.accounting().balance_of(ALICE).unwrap(), U256::from(100u64));
        assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(200u64));
        assert_eq!(tok.accounting().total_supply().unwrap(), U256::from(300u64));
    }

    #[rstest]
    fn batch_mint_rejects_empty(
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        grant(&mut tok, B20TokenRole::Mint.id(), ALICE);
        let err = logic.batch_mint(&mut tok, ALICE, vec![], vec![], false).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20Asset::EmptyBatch {}));
    }

    #[rstest]
    fn batch_mint_rejects_length_mismatch(
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        grant(&mut tok, B20TokenRole::Mint.id(), ALICE);
        let err = logic
            .batch_mint(&mut tok, ALICE, vec![ALICE], vec![U256::ONE, U256::ONE], false)
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20Asset::LengthMismatch {
                leftLen: U256::ONE,
                rightLen: U256::from(2u64),
            })
        );
    }

    /// PAUSE fires before the role check.
    #[rstest]
    fn batch_mint_paused_gets_pause_error(
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        logic.pause(&mut tok, ADMIN, vec![IB20::PausableFeature::MINT], true).unwrap();
        let err = logic
            .batch_mint(&mut tok, ALICE, vec![ALICE, BOB], vec![U256::ONE], false)
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::ContractPaused {
                feature: IB20::PausableFeature::MINT
            })
        );
    }

    // --- asset: extra metadata ---

    #[rstest]
    fn update_extra_metadata_roundtrip_and_clear(
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        grant(&mut tok, B20TokenRole::Metadata.id(), ADMIN);
        logic
            .update_extra_metadata(
                &mut tok,
                ADMIN,
                "category".to_string(),
                "real-world-asset".to_string(),
                false,
            )
            .unwrap();
        assert_eq!(logic.extra_metadata(&tok, "category").unwrap(), "real-world-asset");
        assert_eq!(last_event_sig(&tok), IB20Asset::ExtraMetadataUpdated::SIGNATURE_HASH);
        // Empty value clears the entry.
        logic
            .update_extra_metadata(&mut tok, ADMIN, "category".to_string(), String::new(), false)
            .unwrap();
        assert_eq!(logic.extra_metadata(&tok, "category").unwrap(), "");
    }

    #[rstest]
    fn update_extra_metadata_rejects_empty_key(
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        let err = logic
            .update_extra_metadata(&mut tok, ADMIN, String::new(), "v".to_string(), true)
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20Asset::InvalidMetadataKey {}));
    }

    // --- asset: announcements ---

    #[rstest]
    fn begin_announce_marks_id_and_emits(
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        let id = "2026-Q1-split".to_string();
        assert!(!logic.is_announcement_id_used(&tok, &id).unwrap());
        logic
            .begin_announce(&mut tok, ADMIN, id.clone(), "split".to_string(), String::new(), true)
            .unwrap();
        assert!(logic.is_announcement_id_used(&tok, &id).unwrap());
        assert_eq!(last_event_sig(&tok), IB20Asset::Announcement::SIGNATURE_HASH);
    }

    #[rstest]
    fn begin_announce_rejects_reused_id(
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        let id = "dup".to_string();
        tok.accounting_mut().mark_announcement_id_used(&id).unwrap();
        let err = logic
            .begin_announce(&mut tok, ADMIN, id.clone(), String::new(), String::new(), true)
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20Asset::AnnouncementIdAlreadyUsed { id }));
    }

    #[rstest]
    fn end_announce_emits_end_event(
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        logic.end_announce(&mut tok, "id".to_string()).unwrap();
        assert_eq!(last_event_sig(&tok), IB20Asset::EndAnnouncement::SIGNATURE_HASH);
    }

    // --- reads ---

    #[rstest]
    fn decimals_reads_storage(
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        assert_eq!(logic.decimals(&tok).unwrap(), 6);
        tok.accounting_mut().decimals = 18;
        assert_eq!(logic.decimals(&tok).unwrap(), 18);
    }

    #[rstest]
    fn max_ui_multiplier_getter_returns_uint128_max(
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation::<InMemoryTokenAccounting, FakePolicyAccounting>();
        let max = match version {
            AssetVersion::V2 => AssetV2::MAX_UI_MULTIPLIER,
            AssetVersion::V3 => AssetV3::MAX_UI_MULTIPLIER,
            AssetVersion::V1 => unreachable!(),
        };
        // Pins the const definition (the U256 limbs must equal type(uint128).max, the value the
        // setter guards enforce) and the getter that exposes it.
        assert_eq!(max, U256::from(u128::MAX));
        let value = logic.max_ui_multiplier().unwrap();
        assert_eq!(value, U256::from(u128::MAX));
    }

    #[rstest]
    fn supports_interface_advertises_claimed_ids_only(
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation::<InMemoryTokenAccounting, FakePolicyAccounting>();
        // IERC165, IScaledUIAmount, IScaledUIAmountNewUIMultiplier, IScaledUIAmountBalances, and the
        // IScaledUIAmountConversion extension (0x57854fc3), claimed by the interface review.
        for id in [
            [0x01, 0xff, 0xc9, 0xa7],
            [0xa6, 0x0b, 0xf1, 0x3d],
            [0x4b, 0xd2, 0x76, 0x48],
            [0xd8, 0x90, 0xfd, 0x71],
            [0x57, 0x85, 0x4f, 0xc3],
        ] {
            assert!(logic.supports_interface(FixedBytes::new(id)).unwrap());
        }
        // An arbitrary id is not advertised.
        for id in [[0xde, 0xad, 0xbe, 0xef], [0xff, 0xff, 0xff, 0xff]] {
            assert!(!logic.supports_interface(FixedBytes::new(id)).unwrap());
        }
    }

    #[rstest]
    fn update_ui_multiplier_requires_operator_role(
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let role = operator_role(version);
        let mut tok = token();
        set_now(&mut tok, U256::from(1u64));
        let err = logic
            .update_ui_multiplier(&mut tok, ALICE, wad(), U256::from(2u64), false)
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ALICE,
                neededRole: role,
            })
        );
        // Once granted, the same call succeeds.
        grant(&mut tok, role, ALICE);
        logic.update_ui_multiplier(&mut tok, ALICE, wad(), U256::from(2u64), false).unwrap();
    }

    #[rstest]
    fn paused_features_includes_seize(
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        logic.pause(&mut tok, ADMIN, vec![IB20::PausableFeature::SEIZE], true).unwrap();
        let features = logic.paused_features(&tok).unwrap();
        assert_eq!(features, vec![IB20::PausableFeature::SEIZE]);
    }

    #[rstest]
    fn update_multiplier_persists_and_emits(
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        let new_multiplier = B20AssetStorage::WAD * U256::from(3u64);
        logic.update_multiplier(&mut tok, ADMIN, new_multiplier, true).unwrap();
        assert_eq!(tok.accounting().multiplier().unwrap(), new_multiplier);
        // V2's instant setter emits the deprecated `MultiplierUpdated` (backward compat) then the
        // ERC-8056 `UIMultiplierUpdated`.
        let events = &tok.accounting().events;
        assert_eq!(
            events[events.len() - 2].topics()[0],
            IB20Asset::MultiplierUpdated::SIGNATURE_HASH
        );
        assert_eq!(last_event_sig(&tok), IB20Asset::UIMultiplierUpdated::SIGNATURE_HASH);
    }

    // --- ERC-8056 scheduled multiplier (V2 divergences) ---

    #[rstest]
    fn multiplier_defaults_to_wad(
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let tok = token();
        assert_eq!(logic.multiplier(&tok).unwrap(), wad());
    }

    #[rstest]
    fn multiplier_flips_lazily_at_effective_at_boundary(
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        let target = wad() * U256::from(3u64);
        let effective_at = U256::from(100u64);
        set_now(&mut tok, U256::from(10u64));
        logic.update_ui_multiplier(&mut tok, ALICE, target, effective_at, true).unwrap();

        // T-1: still the old (current) multiplier.
        set_now(&mut tok, U256::from(99u64));
        assert_eq!(logic.multiplier(&tok).unwrap(), wad());
        // T: flips to the pending target.
        set_now(&mut tok, U256::from(100u64));
        assert_eq!(logic.multiplier(&tok).unwrap(), target);
        // T+1: stays flipped.
        set_now(&mut tok, U256::from(101u64));
        assert_eq!(logic.multiplier(&tok).unwrap(), target);
        // ui_multiplier is an alias.
        assert_eq!(logic.ui_multiplier(&tok).unwrap(), target);
    }

    #[rstest]
    fn update_ui_multiplier_emits_event_and_records_pending(
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        let target = wad() * U256::from(2u64);
        let effective_at = U256::from(500u64);
        set_now(&mut tok, U256::from(1u64));
        logic.update_ui_multiplier(&mut tok, ALICE, target, effective_at, true).unwrap();

        assert_eq!(
            last_event(&tok),
            IB20Asset::UIMultiplierUpdated {
                oldMultiplier: wad(),
                newMultiplier: target,
                effectiveAtTimestamp: effective_at,
            }
            .encode_log_data()
        );
        assert_eq!(logic.new_ui_multiplier(&tok).unwrap(), target);
        assert_eq!(logic.effective_at(&tok).unwrap(), effective_at);
    }

    #[rstest]
    fn update_ui_multiplier_rejects_zero_and_above_uint128(
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        set_now(&mut tok, U256::from(1u64));
        let zero = logic
            .update_ui_multiplier(&mut tok, ALICE, U256::ZERO, U256::from(2u64), true)
            .unwrap_err();
        assert_eq!(zero, BasePrecompileError::revert(IB20Asset::InvalidMultiplier {}));

        let too_big = U256::from(u128::MAX) + U256::ONE;
        let over = logic
            .update_ui_multiplier(&mut tok, ALICE, too_big, U256::from(2u64), true)
            .unwrap_err();
        assert_eq!(over, BasePrecompileError::revert(IB20Asset::InvalidMultiplier {}));
    }

    #[rstest]
    fn update_ui_multiplier_rejects_effective_at_in_past_and_too_far(
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        let now = U256::from(100u64);
        set_now(&mut tok, now);
        // effectiveAt == now is not in the future.
        let past = logic.update_ui_multiplier(&mut tok, ALICE, wad(), now, true).unwrap_err();
        assert_eq!(
            past,
            BasePrecompileError::revert(IB20Asset::EffectiveAtInPast { effectiveAt: now })
        );

        let too_far = U256::from(u64::MAX) + U256::ONE;
        let far = logic.update_ui_multiplier(&mut tok, ALICE, wad(), too_far, true).unwrap_err();
        assert_eq!(
            far,
            BasePrecompileError::revert(IB20Asset::EffectiveAtTooFar { effectiveAt: too_far })
        );
    }

    #[rstest]
    fn update_ui_multiplier_reverts_on_live_overlap(
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        let first_effective_at = U256::from(1_000u64);
        set_now(&mut tok, U256::from(1u64));
        logic
            .update_ui_multiplier(
                &mut tok,
                ALICE,
                wad() * U256::from(2u64),
                first_effective_at,
                true,
            )
            .unwrap();
        let err = logic
            .update_ui_multiplier(
                &mut tok,
                ALICE,
                wad() * U256::from(3u64),
                U256::from(2_000u64),
                true,
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20Asset::UIMultiplierUpdateExists {
                effectiveAt: first_effective_at,
            })
        );
    }

    #[rstest]
    fn update_ui_multiplier_materializes_matured_pending(
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        let first = wad() * U256::from(2u64);
        let first_effective_at = U256::from(100u64);
        set_now(&mut tok, U256::from(1u64));
        logic.update_ui_multiplier(&mut tok, ALICE, first, first_effective_at, true).unwrap();

        // After maturity, schedule a second: the matured first must fold into the current slot.
        let now = U256::from(150u64);
        set_now(&mut tok, now);
        assert_eq!(logic.multiplier(&tok).unwrap(), first, "first has matured");
        let second = wad() * U256::from(3u64);
        let second_effective_at = U256::from(300u64);
        logic.update_ui_multiplier(&mut tok, ALICE, second, second_effective_at, true).unwrap();

        // `old` in the emitted event is the folded (matured) value, not the pre-fold WAD.
        assert_eq!(
            last_event(&tok),
            IB20Asset::UIMultiplierUpdated {
                oldMultiplier: first,
                newMultiplier: second,
                effectiveAtTimestamp: second_effective_at,
            }
            .encode_log_data()
        );
        // Slot 1 (current) now holds the folded matured multiplier and is still effective.
        assert_eq!(tok.accounting().multiplier().unwrap(), first);
        assert_eq!(logic.multiplier(&tok).unwrap(), first);
        // The second flips in on maturity.
        set_now(&mut tok, second_effective_at);
        assert_eq!(logic.multiplier(&tok).unwrap(), second);
    }

    #[rstest]
    fn cancel_clears_pending_and_emits(
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        let target = wad() * U256::from(2u64);
        let effective_at = U256::from(1_000u64);
        set_now(&mut tok, U256::from(1u64));
        logic.update_ui_multiplier(&mut tok, ALICE, target, effective_at, true).unwrap();

        logic.cancel_ui_multiplier_update(&mut tok, ALICE, true).unwrap();

        assert_eq!(
            last_event(&tok),
            IB20Asset::UIMultiplierUpdateCancelled {
                cancelledMultiplier: target,
                cancelledEffectiveAt: effective_at,
            }
            .encode_log_data()
        );
        assert_eq!(logic.effective_at(&tok).unwrap(), U256::ZERO);
        // No-live-pending invariant.
        assert_eq!(logic.new_ui_multiplier(&tok).unwrap(), logic.ui_multiplier(&tok).unwrap());
    }

    #[rstest]
    fn cancel_reverts_without_live_pending(
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        set_now(&mut tok, U256::from(1u64));
        let none = logic.cancel_ui_multiplier_update(&mut tok, ALICE, true).unwrap_err();
        assert_eq!(none, BasePrecompileError::revert(IB20Asset::UIMultiplierUpdateDoesNotExist {}));

        // A matured pending is no longer "live", so cancel still reverts.
        logic
            .update_ui_multiplier(
                &mut tok,
                ALICE,
                wad() * U256::from(2u64),
                U256::from(100u64),
                true,
            )
            .unwrap();
        set_now(&mut tok, U256::from(100u64));
        let matured = logic.cancel_ui_multiplier_update(&mut tok, ALICE, true).unwrap_err();
        assert_eq!(
            matured,
            BasePrecompileError::revert(IB20Asset::UIMultiplierUpdateDoesNotExist {})
        );
    }

    #[rstest]
    fn update_multiplier_emits_ui_event_at_now(
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        let now = U256::from(42u64);
        let target = wad() * U256::from(5u64);
        set_now(&mut tok, now);
        logic.update_multiplier(&mut tok, ALICE, target, true).unwrap();
        assert_eq!(
            last_event(&tok),
            IB20Asset::UIMultiplierUpdated {
                oldMultiplier: wad(),
                newMultiplier: target,
                effectiveAtTimestamp: now,
            }
            .encode_log_data()
        );
        assert_eq!(logic.multiplier(&tok).unwrap(), target);
    }

    #[rstest]
    fn update_multiplier_clears_live_pending_with_cancel_event(
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        let pending = wad() * U256::from(2u64);
        let pending_effective_at = U256::from(1_000u64);
        set_now(&mut tok, U256::from(1u64));
        logic.update_ui_multiplier(&mut tok, ALICE, pending, pending_effective_at, true).unwrap();

        let now = U256::from(10u64);
        let instant = wad() * U256::from(5u64);
        set_now(&mut tok, now);
        logic.update_multiplier(&mut tok, ALICE, instant, true).unwrap();

        let events = &tok.accounting().events;
        assert_eq!(
            events[events.len() - 3],
            IB20Asset::UIMultiplierUpdateCancelled {
                cancelledMultiplier: pending,
                cancelledEffectiveAt: pending_effective_at,
            }
            .encode_log_data()
        );
        assert_eq!(
            events[events.len() - 2],
            IB20Asset::MultiplierUpdated { multiplier: instant }.encode_log_data()
        );
        assert_eq!(
            events[events.len() - 1],
            IB20Asset::UIMultiplierUpdated {
                oldMultiplier: wad(),
                newMultiplier: instant,
                effectiveAtTimestamp: now,
            }
            .encode_log_data()
        );
        assert_eq!(logic.effective_at(&tok).unwrap(), U256::ZERO);
        assert_eq!(logic.multiplier(&tok).unwrap(), instant);
    }

    #[rstest]
    fn update_multiplier_clears_matured_pending_without_cancel_event(
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        let matured = wad() * U256::from(2u64);
        set_now(&mut tok, U256::from(1u64));
        logic.update_ui_multiplier(&mut tok, ALICE, matured, U256::from(100u64), true).unwrap();

        let now = U256::from(150u64); // matured
        let instant = wad() * U256::from(5u64);
        set_now(&mut tok, now);
        logic.update_multiplier(&mut tok, ALICE, instant, true).unwrap();

        // MultiplierUpdated + UIMultiplierUpdated are emitted (no cancellation for a matured
        // pending, which folds into `old` silently); `old` is the matured effective value.
        let events = &tok.accounting().events;
        assert_eq!(
            events[events.len() - 2],
            IB20Asset::MultiplierUpdated { multiplier: instant }.encode_log_data()
        );
        assert_eq!(
            events[events.len() - 1],
            IB20Asset::UIMultiplierUpdated {
                oldMultiplier: matured,
                newMultiplier: instant,
                effectiveAtTimestamp: now,
            }
            .encode_log_data()
        );
        let cancelled_sig = IB20Asset::UIMultiplierUpdateCancelled::SIGNATURE_HASH;
        assert!(
            !tok.accounting().events.iter().any(|log| log.topics()[0] == cancelled_sig),
            "no cancellation event for a matured pending"
        );
        assert_eq!(logic.effective_at(&tok).unwrap(), U256::ZERO);
    }

    #[rstest]
    fn update_multiplier_rejects_above_uint128(
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        set_now(&mut tok, U256::from(1u64));
        let over = logic
            .update_multiplier(&mut tok, ADMIN, U256::from(u128::MAX) + U256::ONE, true)
            .unwrap_err();
        assert_eq!(over, BasePrecompileError::revert(IB20Asset::InvalidMultiplier {}));
    }

    #[rstest]
    fn new_ui_multiplier_matured_mirrors_ui_multiplier_and_keeps_past_effective_at(
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        let target = wad() * U256::from(2u64);
        let effective_at = U256::from(100u64);
        set_now(&mut tok, U256::from(1u64));
        logic.update_ui_multiplier(&mut tok, ALICE, target, effective_at, true).unwrap();

        let now = U256::from(150u64);
        set_now(&mut tok, now);
        assert_eq!(logic.new_ui_multiplier(&tok).unwrap(), logic.ui_multiplier(&tok).unwrap());
        assert_eq!(logic.new_ui_multiplier(&tok).unwrap(), target);
        // A matured pending keeps its (now past) effectiveAt until a set/cancel materializes it.
        assert_eq!(logic.effective_at(&tok).unwrap(), effective_at);
    }

    #[rstest]
    fn scaled_reads_use_effective_multiplier(
        #[values(AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token();
        tok.accounting_mut().set_balance(ALICE, U256::from(100u64)).unwrap();
        tok.accounting_mut().set_total_supply(U256::from(100u64)).unwrap();
        let target = wad() * U256::from(2u64);
        let effective_at = U256::from(100u64);
        set_now(&mut tok, U256::from(1u64));
        logic.update_ui_multiplier(&mut tok, ALICE, target, effective_at, true).unwrap();

        // Before maturity: 1:1.
        set_now(&mut tok, U256::from(50u64));
        assert_eq!(logic.to_scaled_balance(&tok, U256::from(10u64)).unwrap(), U256::from(10u64));
        assert_eq!(logic.scaled_balance_of(&tok, ALICE).unwrap(), U256::from(100u64));
        assert_eq!(logic.balance_of_ui(&tok, ALICE).unwrap(), U256::from(100u64));
        assert_eq!(logic.total_supply_ui(&tok).unwrap(), U256::from(100u64));

        // After maturity: doubled.
        set_now(&mut tok, U256::from(100u64));
        assert_eq!(logic.to_scaled_balance(&tok, U256::from(10u64)).unwrap(), U256::from(20u64));
        assert_eq!(logic.to_raw_balance(&tok, U256::from(20u64)).unwrap(), U256::from(10u64));
        assert_eq!(logic.scaled_balance_of(&tok, ALICE).unwrap(), U256::from(200u64));
        assert_eq!(logic.balance_of_ui(&tok, ALICE).unwrap(), U256::from(200u64));
        assert_eq!(logic.total_supply_ui(&tok).unwrap(), U256::from(200u64));
    }
    // Keep the same seizable fixture for all Cobalt access-control cases.
    fn token_without_roles(version: AssetVersion) -> Tok {
        let mut tok = token();
        if version == AssetVersion::V2 {
            make_seizable(&mut tok);
        }
        tok
    }

    fn operator_role(version: AssetVersion) -> B256 {
        match version {
            AssetVersion::V1 => AssetV1::OPERATOR_ROLE,
            AssetVersion::V2 => AssetV2::OPERATOR_ROLE,
            AssetVersion::V3 => AssetV3::OPERATOR_ROLE,
        }
    }

    #[rstest]
    fn operator_role_matches_solidity_hash(
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        assert_eq!(operator_role(version), keccak256("OPERATOR_ROLE"));
    }

    #[rstest]
    fn mint_unprivileged_requires_mint_role(
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token_without_roles(version);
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
    fn update_multiplier_requires_operator_role(
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token_without_roles(version);
        let err =
            logic.update_multiplier(&mut tok, ALICE, B20AssetStorage::WAD, false).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ALICE,
                neededRole: operator_role(version),
            })
        );
    }

    #[rstest]
    fn batch_mint_requires_mint_role(
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token_without_roles(version);
        let err = logic
            .batch_mint(&mut tok, ALICE, vec![BOB], vec![U256::from(1u64)], false)
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ALICE,
                neededRole: B20TokenRole::Mint.id(),
            })
        );
    }

    #[rstest]
    fn update_extra_metadata_requires_metadata_role(
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token_without_roles(version);
        let err = logic
            .update_extra_metadata(&mut tok, ALICE, "k".to_string(), "v".to_string(), false)
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ALICE,
                neededRole: B20TokenRole::Metadata.id(),
            })
        );
    }

    #[rstest]
    fn begin_announce_requires_operator_role(
        #[values(AssetVersion::V1, AssetVersion::V2, AssetVersion::V3)] version: AssetVersion,
    ) {
        let logic = version.implementation();
        let mut tok = token_without_roles(version);
        let err = logic
            .begin_announce(&mut tok, ALICE, "id".to_string(), String::new(), String::new(), false)
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ALICE,
                neededRole: operator_role(version),
            })
        );
    }
}
