#[test]
fn seize_ignores_receiver_policy_on_to() {
    let mut tok = token();
    fund(&mut tok, ALICE, U256::from(50u64));
    make_seizable(&mut tok);
    grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);
    // A normal transfer to BOB would revert on this; seize does not consult it.
    tok.accounting_mut()
        .set_policy_id(B20PolicyType::TransferReceiver.id(), PolicyRegistryStorage::ALWAYS_BLOCK_ID)
        .unwrap();
    LOGIC.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(50u64), MEMO).unwrap();
    assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(50u64));
}

#[test]
fn seize_reverts_when_receiver_policy_forbids() {
    let mut tok = token();
    fund(&mut tok, ALICE, U256::from(50u64));
    make_seizable(&mut tok);
    grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);
    tok.accounting_mut()
        .set_policy_id(B20PolicyType::SeizeReceiver.id(), PolicyRegistryStorage::ALWAYS_BLOCK_ID)
        .unwrap();
    let err =
        LOGIC.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(1u64), MEMO).unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20::PolicyForbids {
            policyScope: B20PolicyType::SeizeReceiver.id(),
            policyId: PolicyRegistryStorage::ALWAYS_BLOCK_ID,
        })
    );
}

#[test]
fn seize_unset_receiver_policy_allows_any_destination() {
    let mut tok = token();
    fund(&mut tok, ALICE, U256::from(50u64));
    make_seizable(&mut tok);
    grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);
    // SEIZE_RECEIVER_POLICY left unset => ALWAYS_ALLOW => any destination is allowed.
    LOGIC.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(50u64), MEMO).unwrap();
    assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(50u64));
}

#[test]
fn seize_succeeds_with_configured_receiver_policy_allow() {
    let mut tok = token();
    fund(&mut tok, ALICE, U256::from(50u64));
    make_seizable(&mut tok);
    grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);
    tok.accounting_mut()
        .set_policy_id(B20PolicyType::SeizeReceiver.id(), PolicyRegistryStorage::ALWAYS_ALLOW_ID)
        .unwrap();
    LOGIC.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(50u64), MEMO).unwrap();
    assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(50u64));
}

#[test]
fn seize_requires_role() {
    let mut tok = token();
    make_seizable(&mut tok);
    let err =
        LOGIC.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(1u64), MEMO).unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
            account: ADMIN,
            neededRole: B20TokenRole::Seize.id(),
        })
    );
}
