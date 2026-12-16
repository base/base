// --- seize ---

/// Points `SEIZE_EXEMPT_POLICY` at the always-block policy, making every account seizable.
fn make_seizable(tok: &mut Tok) {
    tok.accounting_mut()
        .set_policy_id(B20PolicyType::SeizeExempt.id(), PolicyRegistryStorage::ALWAYS_BLOCK_ID)
        .unwrap();
}

fn event_sigs(tok: &Tok) -> Vec<B256> {
    tok.accounting().events.iter().map(|e| e.topics()[0]).collect()
}

#[test]
fn seize_moves_balance_and_emits_transfer_memo_event() {
    let mut tok = token();
    fund(&mut tok, ALICE, U256::from(100u64));
    make_seizable(&mut tok);
    grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);
    let supply = tok.accounting().total_supply().unwrap();

    LOGIC.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(40u64), MEMO).unwrap();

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

#[test]
fn seize_reverts_when_account_not_seizable() {
    let mut tok = token();
    fund(&mut tok, ALICE, U256::from(100u64));
    grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);
    // SEIZE_EXEMPT_POLICY unset => ALWAYS_ALLOW => ALICE authorized (exempt) => not seizable.
    let err =
        LOGIC.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(1u64), MEMO).unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IB20::AccountNotSeizable { account: ALICE }));
}

#[test]
fn seize_reverts_on_zero_from() {
    let mut tok = token();
    // A non-default `SeizeExempt` (here ALWAYS_BLOCK via `make_seizable`) treats the zero
    // address as seizable, so without the `from != 0` guard a zero-amount seize from the zero
    // address would emit a misleading `Transfer(0x0, to, 0)` that indexers read as a mint.
    make_seizable(&mut tok);
    grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);

    let err =
        LOGIC.seize_with_memo(&mut tok, ADMIN, Address::ZERO, BOB, U256::ZERO, MEMO).unwrap_err();

    assert_eq!(err, BasePrecompileError::revert(IB20::InvalidSender { sender: Address::ZERO }));
    assert!(
        event_sigs(&tok).is_empty(),
        "no misleading Transfer/Memo/Seized on a rejected zero-from seize"
    );
}

#[test]
fn seize_reverts_on_self_seize() {
    let mut tok = token();
    fund(&mut tok, ALICE, U256::from(100u64));
    make_seizable(&mut tok);
    grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);

    let err =
        LOGIC.seize_with_memo(&mut tok, ADMIN, ALICE, ALICE, U256::from(1u64), MEMO).unwrap_err();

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

#[test]
fn seize_exempt_policy_beats_receiver_policy() {
    let mut tok = token();
    grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);
    // SEIZE_EXEMPT unset => ALICE not seizable; SEIZE_RECEIVER blocks BOB. Exempt check fires first.
    tok.accounting_mut()
        .set_policy_id(B20PolicyType::SeizeReceiver.id(), PolicyRegistryStorage::ALWAYS_BLOCK_ID)
        .unwrap();
    let err =
        LOGIC.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(1u64), MEMO).unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IB20::AccountNotSeizable { account: ALICE }));
}

#[test]
fn seize_receiver_policy_beats_balance() {
    let mut tok = token();
    make_seizable(&mut tok);
    grant(&mut tok, B20TokenRole::Seize.id(), ADMIN);
    // ALICE is seizable and has zero balance, but the receiver policy forbids BOB first.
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
fn seize_reverts_when_seize_paused() {
    let mut tok = token();
    make_seizable(&mut tok);
    LOGIC.pause(&mut tok, ADMIN, vec![IB20::PausableFeature::SEIZE], true).unwrap();
    let err =
        LOGIC.seize_with_memo(&mut tok, ADMIN, ALICE, BOB, U256::from(1u64), MEMO).unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20::ContractPaused { feature: IB20::PausableFeature::SEIZE })
    );
}

#[test]
fn permit_charges_metered_hashing_and_fixed_recovery() {
    let mut tok = token();
    let owner = anvil_owner();
    let args = signed_permit(&tok, owner, BOB, U256::from(500u64), U256::MAX);

    // `signed_permit` computes the domain separator during setup, so measure deltas.
    let keccak_before = tok.accounting().keccak_charges.get();
    let gas_before = tok.accounting().gas_deducted.get();

    LOGIC.permit(&mut tok, CHAIN_ID, U256::ZERO, args).unwrap();

    // domain separator (name, version, encoded) + signing digest (struct hash, digest) = 5.
    assert_eq!(tok.accounting().keccak_charges.get() - keccak_before, 5);
    // Fixed ECRECOVER-comparable recovery charge, applied exactly once.
    assert_eq!(tok.accounting().gas_deducted.get() - gas_before, PermitArgs::RECOVER_GAS);
}

#[test]
fn caught_revert_permit_loop_charges_each_iteration() {
    let mut tok = token();
    let owner = anvil_owner();
    // Realistic DoS shape: a valid, recoverable signature but an unrelated `owner`, so every
    // call performs the full EIP-712 hashing and secp256k1 recovery and then reverts
    // `InvalidSigner` (before the nonce is bumped, so the same args replays each iteration).
    let mut args = signed_permit(&tok, owner, BOB, U256::from(1u64), U256::MAX);
    args.owner = Address::repeat_byte(0xcc);

    const ITERATIONS: u64 = 8;
    let keccak_before = tok.accounting().keccak_charges.get();
    let gas_before = tok.accounting().gas_deducted.get();
    for _ in 0..ITERATIONS {
        assert!(LOGIC.permit(&mut tok, CHAIN_ID, U256::ZERO, args.clone()).is_err());
    }

    // A caught-revert loop no longer runs for free: hashing and recovery metering scale
    // linearly with the number of calls.
    assert_eq!(tok.accounting().keccak_charges.get() - keccak_before, 5 * ITERATIONS);
    assert_eq!(
        tok.accounting().gas_deducted.get() - gas_before,
        PermitArgs::RECOVER_GAS * ITERATIONS
    );
}
