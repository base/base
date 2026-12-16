#[test]
fn transfer_reverts_on_insufficient_balance() {
    let mut tok = token();
    fund(&mut tok, ALICE, U256::from(10u64));
    let err = LOGIC.transfer(&mut tok, ALICE, BOB, U256::from(50u64), true).unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20::InsufficientBalance {
            sender: ALICE,
            balance: U256::from(10u64),
            needed: U256::from(50u64),
        })
    );
}

#[test]
fn approve_reverts_on_zero_spender() {
    let mut tok = token();
    let err = LOGIC.approve(&mut tok, ALICE, Address::ZERO, U256::from(1u64)).unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IB20::InvalidSpender { spender: Address::ZERO }));
}

#[test]
fn burn_blocked_reverts_when_account_not_blocked() {
    let mut tok = token();
    fund(&mut tok, ALICE, U256::from(100u64));
    // Default ALWAYS_ALLOW authorizes ALICE => not blocked.
    let err = LOGIC.burn_blocked(&mut tok, ADMIN, ALICE, U256::from(1u64), true).unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IB20::AccountNotBlocked { account: ALICE }));
}

#[test]
fn update_supply_cap_reverts_below_current_supply() {
    let mut tok = token();
    fund(&mut tok, ALICE, U256::from(500u64));
    let err = LOGIC.update_supply_cap(&mut tok, ADMIN, U256::from(100u64), true).unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20::InvalidSupplyCap {
            currentSupply: U256::from(500u64),
            proposedCap: U256::from(100u64),
        })
    );
}
