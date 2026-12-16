/// Returns a B-20 address other than [`TOKEN`].
fn other_b20_address() -> Address {
    B20Variant::compute_address_for_discriminant(ALICE, u8::MAX, B256::repeat_byte(0x42)).0
}

#[test]
fn transfer_reverts_on_token_receiver() {
    let mut tok = token();
    fund(&mut tok, ALICE, U256::from(10u64));

    let err = LOGIC.transfer(&mut tok, ALICE, TOKEN, U256::from(1u64), true).unwrap_err();

    assert_eq!(err, BasePrecompileError::revert(IB20::InvalidReceiver { receiver: TOKEN }));
    assert_eq!(tok.accounting().balance_of(ALICE).unwrap(), U256::from(10u64));
}

#[test]
fn transfer_allows_another_b20_receiver() {
    let mut tok = token();
    let receiver = other_b20_address();
    fund(&mut tok, ALICE, U256::from(10u64));

    LOGIC.transfer(&mut tok, ALICE, receiver, U256::from(1u64), true).unwrap();

    assert_eq!(tok.accounting().balance_of(receiver).unwrap(), U256::ONE);
}

// Executor, then sender, then receiver. Each call allows the account the previous gate
// checks, so the next PolicyForbids names the next gate.
#[test]
fn transfer_policy_order_executor_then_sender_then_receiver() {
    let mut tok = token();
    fund(&mut tok, ALICE, U256::from(100));

    // Counters 0 and 1 are reserved for ALWAYS_ALLOW / ALWAYS_BLOCK sentinels.
    const EXECUTOR_POLICY: u64 = (1u64 << 56) | 3;
    const SENDER_POLICY: u64 = (1u64 << 56) | 4;
    const RECEIVER_POLICY: u64 = (1u64 << 56) | 5;

    tok.accounting_mut()
        .set_policy_id(B20PolicyType::TransferExecutor.id(), EXECUTOR_POLICY)
        .unwrap();
    tok.accounting_mut().set_policy_id(B20PolicyType::TransferSender.id(), SENDER_POLICY).unwrap();
    tok.accounting_mut()
        .set_policy_id(B20PolicyType::TransferReceiver.id(), RECEIVER_POLICY)
        .unwrap();

    let err = LOGIC.transfer(&mut tok, ALICE, BOB, U256::from(10), false).unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20::PolicyForbids {
            policyScope: B20PolicyType::TransferExecutor.id(),
            policyId: EXECUTOR_POLICY,
        })
    );

    tok.policy_storage_mut().allow(EXECUTOR_POLICY, ALICE);
    let err = LOGIC.transfer(&mut tok, ALICE, BOB, U256::from(10), false).unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20::PolicyForbids {
            policyScope: B20PolicyType::TransferSender.id(),
            policyId: SENDER_POLICY,
        })
    );

    tok.policy_storage_mut().allow(SENDER_POLICY, ALICE);
    let err = LOGIC.transfer(&mut tok, ALICE, BOB, U256::from(10), false).unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20::PolicyForbids {
            policyScope: B20PolicyType::TransferReceiver.id(),
            policyId: RECEIVER_POLICY,
        })
    );
}

#[test]
fn transfer_from_reverts_on_token_receiver_before_allowance() {
    let mut tok = token();
    fund(&mut tok, ALICE, U256::from(10u64));

    let err = LOGIC.transfer_from(&mut tok, BOB, ALICE, TOKEN, U256::from(1u64), true).unwrap_err();

    assert_eq!(err, BasePrecompileError::revert(IB20::InvalidReceiver { receiver: TOKEN }));
}

#[test]
fn mint_reverts_on_token_receiver() {
    let mut tok = token();

    let err = LOGIC.mint(&mut tok, ADMIN, TOKEN, U256::from(1u64), true).unwrap_err();

    assert_eq!(err, BasePrecompileError::revert(IB20::InvalidReceiver { receiver: TOKEN }));
    assert_eq!(tok.accounting().total_supply().unwrap(), U256::ZERO);
}

#[test]
fn seize_reverts_on_token_receiver_before_sender_validation() {
    let mut tok = token();
    grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);

    let err = LOGIC
        .seize_with_memo(&mut tok, ADMIN, Address::ZERO, TOKEN, U256::from(1u64), MEMO)
        .unwrap_err();

    assert_eq!(err, BasePrecompileError::revert(IB20::InvalidReceiver { receiver: TOKEN }));
}

#[test]
fn seize_can_recover_a_balance_from_the_token_address() {
    let mut tok = token();
    fund(&mut tok, TOKEN, U256::from(10u64));
    make_seizable(&mut tok);
    grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);

    LOGIC.seize_with_memo(&mut tok, ADMIN, TOKEN, BOB, U256::from(10u64), MEMO).unwrap();

    assert_eq!(tok.accounting().balance_of(TOKEN).unwrap(), U256::ZERO);
    assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(10u64));
}
