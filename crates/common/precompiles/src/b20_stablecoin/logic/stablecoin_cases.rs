/// Accounting seeded with the stablecoin metadata these tests assume.
fn accounting() -> InMemoryTokenAccounting {
    let mut accounting = InMemoryTokenAccounting::new(TOKEN);
    accounting.name = "USD Coin".to_string();
    accounting.symbol = "USDC".to_string();
    accounting.currency = "USD".to_string();
    accounting
}

type Tok = B20StablecoinToken<InMemoryTokenAccounting, FakePolicyAccounting>;

fn token() -> Tok {
    B20StablecoinToken::with_storage_and_policy(
        accounting(),
        FakePolicyAccounting::with_caller(ADMIN),
        PolicyVersion::V1,
    )
}

#[test]
fn transfer_unprivileged_enforces_transfer_policies() {
    let mut tok = token();
    fund(&mut tok, ALICE, U256::from(100u64));
    // ALLOWLIST with no members → sender/receiver policy checks revert.
    const POLICY: u64 = (1u64 << 56) | 7;
    tok.accounting_mut().set_policy_id(B20PolicyType::TransferSender.id(), POLICY).unwrap();
    tok.accounting_mut().set_policy_id(B20PolicyType::TransferReceiver.id(), POLICY).unwrap();
    tok.policy_storage_mut().create_existing_policy(POLICY);
    assert!(LOGIC.transfer(&mut tok, ALICE, BOB, U256::from(10u64), false).is_err());
    // Authorize both parties → transfer succeeds through the guard path.
    tok.policy_storage_mut().allow(POLICY, ALICE);
    tok.policy_storage_mut().allow(POLICY, BOB);
    LOGIC.transfer(&mut tok, ALICE, BOB, U256::from(10u64), false).unwrap();
    assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(10u64));
}

#[test]
fn transfer_from_reverts_on_insufficient_allowance() {
    let mut tok = token();
    fund(&mut tok, ALICE, U256::from(100u64));
    tok.accounting_mut().set_allowance(ALICE, BOB, U256::from(5u64)).unwrap();
    let err = LOGIC.transfer_from(&mut tok, BOB, ALICE, BOB, U256::from(30u64), true).unwrap_err();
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

#[test]
fn mint_privileged_increases_supply_and_balance() {
    let mut tok = token();
    tok.policy_storage_mut().allow(0, BOB); // MintReceiver policy is enforced even when privileged
    LOGIC.mint(&mut tok, ADMIN, BOB, U256::from(100u64), true).unwrap();
    assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(100u64));
    assert_eq!(tok.accounting().total_supply().unwrap(), U256::from(100u64));
    assert_eq!(last_event_sig(&tok), IB20::Transfer::SIGNATURE_HASH);
}

// --- burn / burn_blocked ---

#[test]
fn burn_requires_role_then_decreases_supply() {
    let mut tok = token();
    fund(&mut tok, ALICE, U256::from(100u64));
    let err = LOGIC.burn(&mut tok, ALICE, U256::from(1u64)).unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
            account: ALICE,
            neededRole: B20TokenRole::Burn.id(),
        })
    );
    grant(&mut tok, B20TokenRole::Burn.id(), ALICE);
    LOGIC.burn(&mut tok, ALICE, U256::from(40u64)).unwrap();
    assert_eq!(tok.accounting().balance_of(ALICE).unwrap(), U256::from(60u64));
    assert_eq!(tok.accounting().total_supply().unwrap(), U256::from(60u64));
    assert_eq!(last_event_sig(&tok), IB20::Transfer::SIGNATURE_HASH);
}

// --- pause ---

#[test]
fn pause_and_unpause_toggle_feature_bit() {
    let mut tok = token();
    LOGIC.pause(&mut tok, ADMIN, vec![IB20::PausableFeature::MINT], true).unwrap();
    assert!(LOGIC.is_paused(&tok, IB20::PausableFeature::MINT).unwrap());
    assert!(!LOGIC.is_paused(&tok, IB20::PausableFeature::TRANSFER).unwrap());
    LOGIC.unpause(&mut tok, ADMIN, vec![IB20::PausableFeature::MINT], true).unwrap();
    assert!(!LOGIC.is_paused(&tok, IB20::PausableFeature::MINT).unwrap());
}

#[test]
fn pause_reverts_on_empty_feature_set() {
    let mut tok = token();
    let err = LOGIC.pause(&mut tok, ADMIN, vec![], true).unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IB20::EmptyFeatureSet {}));
}

// --- config / metadata ---

#[test]
fn update_supply_cap_sets_and_emits() {
    let mut tok = token();
    LOGIC.update_supply_cap(&mut tok, ADMIN, U256::from(1_000u64), true).unwrap();
    assert_eq!(tok.accounting().supply_cap().unwrap(), U256::from(1_000u64));
    assert_eq!(last_event_sig(&tok), IB20::SupplyCapUpdated::SIGNATURE_HASH);
}

#[test]
fn update_name_emits_name_updated_and_domain_changed() {
    let mut tok = token();
    LOGIC.update_name(&mut tok, ADMIN, "New Name".to_string(), true).unwrap();
    assert_eq!(tok.accounting().name().unwrap(), "New Name");
    let events = &tok.accounting().events;
    assert_eq!(events[events.len() - 2].topics()[0], IB20::NameUpdated::SIGNATURE_HASH);
    assert_eq!(events[events.len() - 1].topics()[0], IB20::EIP712DomainChanged::SIGNATURE_HASH);
}

#[test]
fn revoke_role_privileged_revokes_and_emits() {
    let mut tok = token();
    grant(&mut tok, B20TokenRole::Mint.id(), ALICE);
    LOGIC.revoke_role(&mut tok, ADMIN, B20TokenRole::Mint.id(), ALICE, true).unwrap();
    assert!(!tok.accounting().has_role(B20TokenRole::Mint.id(), ALICE).unwrap());
    assert_eq!(last_event_sig(&tok), IB20::RoleRevoked::SIGNATURE_HASH);
}

#[test]
fn update_policy_reverts_when_policy_missing() {
    let mut tok = token();
    let err = LOGIC
        .update_policy(&mut tok, ADMIN, B20PolicyType::TransferSender.id(), 99, true)
        .unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IB20::PolicyNotFound { policyId: 99 }));
}

#[test]
fn permit_replay_is_rejected() {
    let mut tok = token();
    let owner = anvil_owner();
    let args = signed_permit(&tok, owner, BOB, U256::from(1u64), U256::MAX);
    LOGIC.permit(&mut tok, CHAIN_ID, U256::ZERO, args.clone()).unwrap();
    // Same (v, r, s): the nonce has advanced, so recovery no longer matches `owner`.
    assert!(LOGIC.permit(&mut tok, CHAIN_ID, U256::ZERO, args).is_err());
}

// --- reads ---

#[test]
fn currency_reads_storage() {
    let tok = token();
    assert_eq!(LOGIC.currency(&tok).unwrap(), "USD");
}

#[test]
fn domain_separator_is_deterministic_and_chain_specific() {
    let tok = token();
    assert_eq!(
        LOGIC.domain_separator(&tok, CHAIN_ID).unwrap(),
        LOGIC.domain_separator(&tok, CHAIN_ID).unwrap()
    );
    assert_ne!(LOGIC.domain_separator(&tok, 1).unwrap(), LOGIC.domain_separator(&tok, 2).unwrap());
}
