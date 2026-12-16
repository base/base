use alloc::{string::ToString, vec};

use alloy_primitives::{Address, U256};
use alloy_sol_types::SolEvent;
use base_precompile_storage::BasePrecompileError;

use crate::{
    B20PolicyType, B20StablecoinToken, B20TokenRole, FakePolicyAccounting, IB20,
    InMemoryTokenAccounting, PolicyVersion, Stablecoin as Logic, Token, TokenAccounting,
    common::token_test_helpers::{
        ADMIN, ALICE, BOB, CHAIN_ID, Cases, anvil_owner, fund, grant, last_event_sig,
    },
    macros::test_group,
};

pub(super) const TOKEN: Address = Address::repeat_byte(0x22);

/// Accounting seeded with the stablecoin metadata these tests assume.
pub(super) fn accounting() -> InMemoryTokenAccounting {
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

impl<L: Logic<InMemoryTokenAccounting, FakePolicyAccounting>> Cases<L, Tok> {
    pub(super) fn transfer_unprivileged_enforces_transfer_policies(&self) {
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(100u64));
        // ALLOWLIST with no members → sender/receiver policy checks revert.
        const POLICY: u64 = (1u64 << 56) | 7;
        tok.accounting_mut().set_policy_id(B20PolicyType::TransferSender.id(), POLICY).unwrap();
        tok.accounting_mut().set_policy_id(B20PolicyType::TransferReceiver.id(), POLICY).unwrap();
        tok.policy_storage_mut().create_existing_policy(POLICY);
        assert!(self.logic.transfer(&mut tok, ALICE, BOB, U256::from(10u64), false).is_err());
        // Authorize both parties → transfer succeeds through the guard path.
        tok.policy_storage_mut().allow(POLICY, ALICE);
        tok.policy_storage_mut().allow(POLICY, BOB);
        self.logic.transfer(&mut tok, ALICE, BOB, U256::from(10u64), false).unwrap();
        assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(10u64));
    }

    pub(super) fn transfer_from_reverts_on_insufficient_allowance(&self) {
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(100u64));
        tok.accounting_mut().set_allowance(ALICE, BOB, U256::from(5u64)).unwrap();
        let err = self
            .logic
            .transfer_from(&mut tok, BOB, ALICE, BOB, U256::from(30u64), true)
            .unwrap_err();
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

    pub(super) fn mint_privileged_increases_supply_and_balance(&self) {
        let mut tok = token();
        tok.policy_storage_mut().allow(0, BOB); // MintReceiver policy is enforced even when privileged
        self.logic.mint(&mut tok, ADMIN, BOB, U256::from(100u64), true).unwrap();
        assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(100u64));
        assert_eq!(tok.accounting().total_supply().unwrap(), U256::from(100u64));
        assert_eq!(last_event_sig(&tok), IB20::Transfer::SIGNATURE_HASH);
    }

    // --- burn / burn_blocked ---

    pub(super) fn burn_requires_role_then_decreases_supply(&self) {
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(100u64));
        let err = self.logic.burn(&mut tok, ALICE, U256::from(1u64)).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ALICE,
                neededRole: B20TokenRole::Burn.id(),
            })
        );
        grant(&mut tok, B20TokenRole::Burn.id(), ALICE);
        self.logic.burn(&mut tok, ALICE, U256::from(40u64)).unwrap();
        assert_eq!(tok.accounting().balance_of(ALICE).unwrap(), U256::from(60u64));
        assert_eq!(tok.accounting().total_supply().unwrap(), U256::from(60u64));
        assert_eq!(last_event_sig(&tok), IB20::Transfer::SIGNATURE_HASH);
    }

    // --- pause ---

    pub(super) fn pause_and_unpause_toggle_feature_bit(&self) {
        let mut tok = token();
        self.logic.pause(&mut tok, ADMIN, vec![IB20::PausableFeature::MINT], true).unwrap();
        assert!(self.logic.is_paused(&tok, IB20::PausableFeature::MINT).unwrap());
        assert!(!self.logic.is_paused(&tok, IB20::PausableFeature::TRANSFER).unwrap());
        self.logic.unpause(&mut tok, ADMIN, vec![IB20::PausableFeature::MINT], true).unwrap();
        assert!(!self.logic.is_paused(&tok, IB20::PausableFeature::MINT).unwrap());
    }

    pub(super) fn pause_reverts_on_empty_feature_set(&self) {
        let mut tok = token();
        let err = self.logic.pause(&mut tok, ADMIN, vec![], true).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20::EmptyFeatureSet {}));
    }

    // --- config / metadata ---

    pub(super) fn update_supply_cap_sets_and_emits(&self) {
        let mut tok = token();
        self.logic.update_supply_cap(&mut tok, ADMIN, U256::from(1_000u64), true).unwrap();
        assert_eq!(tok.accounting().supply_cap().unwrap(), U256::from(1_000u64));
        assert_eq!(last_event_sig(&tok), IB20::SupplyCapUpdated::SIGNATURE_HASH);
    }

    pub(super) fn update_name_emits_name_updated_and_domain_changed(&self) {
        let mut tok = token();
        self.logic.update_name(&mut tok, ADMIN, "New Name".to_string(), true).unwrap();
        assert_eq!(tok.accounting().name().unwrap(), "New Name");
        let events = &tok.accounting().events;
        assert_eq!(events[events.len() - 2].topics()[0], IB20::NameUpdated::SIGNATURE_HASH);
        assert_eq!(events[events.len() - 1].topics()[0], IB20::EIP712DomainChanged::SIGNATURE_HASH);
    }

    pub(super) fn revoke_role_privileged_revokes_and_emits(&self) {
        let mut tok = token();
        grant(&mut tok, B20TokenRole::Mint.id(), ALICE);
        self.logic.revoke_role(&mut tok, ADMIN, B20TokenRole::Mint.id(), ALICE, true).unwrap();
        assert!(!tok.accounting().has_role(B20TokenRole::Mint.id(), ALICE).unwrap());
        assert_eq!(last_event_sig(&tok), IB20::RoleRevoked::SIGNATURE_HASH);
    }

    pub(super) fn update_policy_reverts_when_policy_missing(&self) {
        let mut tok = token();
        let err = self
            .logic
            .update_policy(&mut tok, ADMIN, B20PolicyType::TransferSender.id(), 99, true)
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20::PolicyNotFound { policyId: 99 }));
    }

    pub(super) fn permit_replay_is_rejected(&self) {
        let mut tok = token();
        let owner = anvil_owner();
        let args = self.signed_permit(&tok, owner, BOB, U256::from(1u64), U256::MAX);
        self.logic.permit(&mut tok, CHAIN_ID, U256::ZERO, args.clone()).unwrap();
        // Same (v, r, s): the nonce has advanced, so recovery no longer matches `owner`.
        assert!(self.logic.permit(&mut tok, CHAIN_ID, U256::ZERO, args).is_err());
    }

    // --- reads ---

    pub(super) fn currency_reads_storage(&self) {
        let tok = token();
        assert_eq!(self.logic.currency(&tok).unwrap(), "USD");
    }

    pub(super) fn domain_separator_is_deterministic_and_chain_specific(&self) {
        let tok = token();
        assert_eq!(
            self.logic.domain_separator(&tok, CHAIN_ID).unwrap(),
            self.logic.domain_separator(&tok, CHAIN_ID).unwrap()
        );
        assert_ne!(
            self.logic.domain_separator(&tok, 1).unwrap(),
            self.logic.domain_separator(&tok, 2).unwrap()
        );
    }

    pub(super) fn paused_features_reports_active_set(&self) {
        let mut tok = token();
        self.logic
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
        let features = self.logic.paused_features(&tok).unwrap();
        assert_eq!(features.len(), 3);
        assert!(features.contains(&IB20::PausableFeature::SEIZE));
        assert!(self.logic.is_paused(&tok, IB20::PausableFeature::SEIZE).unwrap());
    }

    pub(super) fn transfer_reverts_on_insufficient_balance(&self) {
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(10u64));
        let err = self.logic.transfer(&mut tok, ALICE, BOB, U256::from(50u64), true).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InsufficientBalance {
                sender: ALICE,
                balance: U256::from(10u64),
                needed: U256::from(50u64),
            })
        );
    }

    pub(super) fn approve_reverts_on_zero_spender(&self) {
        let mut tok = token();
        let err = self.logic.approve(&mut tok, ALICE, Address::ZERO, U256::from(1u64)).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InvalidSpender { spender: Address::ZERO })
        );
    }

    pub(super) fn burn_blocked_reverts_when_account_not_blocked(&self) {
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(100u64));
        // Default ALWAYS_ALLOW authorizes ALICE => not blocked.
        let err =
            self.logic.burn_blocked(&mut tok, ADMIN, ALICE, U256::from(1u64), true).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20::AccountNotBlocked { account: ALICE }));
    }

    pub(super) fn update_supply_cap_reverts_below_current_supply(&self) {
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(500u64));
        let err =
            self.logic.update_supply_cap(&mut tok, ADMIN, U256::from(100u64), true).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::InvalidSupplyCap {
                currentSupply: U256::from(500u64),
                proposedCap: U256::from(100u64),
            })
        );
    }
}

test_group!(
    stablecoin_tests,
    mint_unprivileged_requires_mint_role,
    transfer_unprivileged_enforces_transfer_policies,
    transfer_from_reverts_on_insufficient_allowance,
    mint_privileged_increases_supply_and_balance,
    burn_requires_role_then_decreases_supply,
    pause_and_unpause_toggle_feature_bit,
    pause_reverts_on_empty_feature_set,
    update_supply_cap_sets_and_emits,
    update_name_emits_name_updated_and_domain_changed,
    revoke_role_privileged_revokes_and_emits,
    update_policy_reverts_when_policy_missing,
    permit_replay_is_rejected,
    currency_reads_storage,
    domain_separator_is_deterministic_and_chain_specific,
);

test_group!(
    stablecoin_reverts_tests,
    transfer_reverts_on_zero_receiver,
    transfer_reverts_on_insufficient_balance,
    approve_reverts_on_zero_spender,
    burn_blocked_reverts_when_account_not_blocked,
    update_supply_cap_reverts_below_current_supply,
);
