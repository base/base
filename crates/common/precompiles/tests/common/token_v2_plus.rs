/// Unprivileged reject-path footprint: `(sload, sstore, keccak256)` after `calldata`
/// reverts.
///
/// Locks that a zero-address `transfer` rejects before the transfer-policy-id SLOAD
/// (Cantina #13 / BOP-600). Privileged success-path `gas()` cannot catch that.
fn gas_unprivileged_revert(
    setup: impl FnOnce(&mut TokenStorage<'_>),
    caller: Address,
    policy: FakePolicyAccounting,
    calldata: Vec<u8>,
) -> (u64, u64, u64) {
    let mut s = fresh();
    seed(&mut s, setup);
    s.set_timestamp(U256::ZERO);
    s.reset_counters();
    let err = op(&mut s, caller, policy, calldata).expect_err("reject-path gas golden must revert");
    assert_eq!(err, BasePrecompileError::revert(IB20::InvalidReceiver { receiver: Address::ZERO }));
    (s.counter_sload(), s.counter_sstore(), s.counter_keccak256())
}

/// Configures `from` as seizable (not authorized by `SeizeExempt`) and `to` as an authorized
/// `SeizeReceiver`, using two distinct policy ids so the two scopes are independently exercised.
fn make_seizable(token: &mut TokenStorage<'_>) {
    token.set_policy_id(B20PolicyType::SeizeExempt.id(), POLICY_ID).unwrap();
    token.set_policy_id(B20PolicyType::SeizeReceiver.id(), POLICY_ID_2).unwrap();
}

#[test]
fn golden_seize_reverts_missing_role() {
    let mut s = fresh();
    seed(&mut s, |t| {
        fund(t, ALICE, u(100));
        make_seizable(t);
    });
    let err = op(
        &mut s,
        ADMIN,
        seize_receiver_policy(BOB),
        IB20::seizeWithMemoCall { from: ALICE, to: BOB, amount: u(1), memo: MEMO }.abi_encode(),
    )
    .unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
            account: ADMIN,
            neededRole: B20TokenRole::Seize.id(),
        })
    );
}

#[test]
fn golden_seize_reverts_zero_receiver() {
    let mut s = fresh();
    seed(&mut s, |t| {
        fund(t, ALICE, u(100));
        give_role(t, B20TokenRole::Seize.id(), ADMIN);
        make_seizable(t);
    });
    let err = op(
        &mut s,
        ADMIN,
        FakePolicyAccounting::new(),
        IB20::seizeWithMemoCall { from: ALICE, to: Address::ZERO, amount: u(1), memo: MEMO }
            .abi_encode(),
    )
    .unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IB20::InvalidReceiver { receiver: Address::ZERO }));
}

#[test]
fn golden_seize_reverts_account_not_seizable() {
    let mut s = fresh();
    seed(&mut s, |t| {
        fund(t, ALICE, u(100));
        give_role(t, B20TokenRole::Seize.id(), ADMIN);
        // ALICE authorized under SeizeExempt => not seizable.
        t.set_policy_id(B20PolicyType::SeizeExempt.id(), POLICY_ID).unwrap();
    });
    let mut policy = FakePolicyAccounting::new();
    policy.allow(POLICY_ID, ALICE);
    let err = op(
        &mut s,
        ADMIN,
        policy,
        IB20::seizeWithMemoCall { from: ALICE, to: BOB, amount: u(1), memo: MEMO }.abi_encode(),
    )
    .unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IB20::AccountNotSeizable { account: ALICE }));
}

#[test]
fn golden_seize_reverts_insufficient_balance() {
    let mut s = fresh();
    seed(&mut s, |t| {
        fund(t, ALICE, u(10));
        give_role(t, B20TokenRole::Seize.id(), ADMIN);
        make_seizable(t);
    });
    let err = op(
        &mut s,
        ADMIN,
        seize_receiver_policy(BOB),
        IB20::seizeWithMemoCall { from: ALICE, to: BOB, amount: u(50), memo: MEMO }.abi_encode(),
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

#[test]
fn golden_seize_reverts_when_paused() {
    let mut s = fresh();
    seed(&mut s, |t| {
        fund(t, ALICE, u(100));
        give_role(t, B20TokenRole::Seize.id(), ADMIN);
        make_seizable(t);
    });
    op_privileged(
        &mut s,
        ADMIN,
        FakePolicyAccounting::new(),
        IB20::pauseCall { features: vec![IB20::PausableFeature::SEIZE] }.abi_encode(),
    )
    .unwrap();
    let err = op(
        &mut s,
        ADMIN,
        seize_receiver_policy(BOB),
        IB20::seizeWithMemoCall { from: ALICE, to: BOB, amount: u(1), memo: MEMO }.abi_encode(),
    )
    .unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20::ContractPaused { feature: IB20::PausableFeature::SEIZE })
    );
}

#[test]
fn golden_seize_enforces_receiver_policy() {
    let mut s = fresh();
    seed(&mut s, |t| {
        fund(t, ALICE, u(100));
        give_role(t, B20TokenRole::Seize.id(), ADMIN);
        make_seizable(t);
    });
    // No FakePolicyAccounting authorization for BOB under POLICY_ID_2 (SeizeReceiver) => blocked.
    let err = op(
        &mut s,
        ADMIN,
        FakePolicyAccounting::new(),
        IB20::seizeWithMemoCall { from: ALICE, to: BOB, amount: u(1), memo: MEMO }.abi_encode(),
    )
    .unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20::PolicyForbids {
            policyScope: B20PolicyType::SeizeReceiver.id(),
            policyId: POLICY_ID_2,
        })
    );
}

#[test]
fn golden_seize_privileged_still_enforces_role_and_seizable() {
    // seize_with_memo never accepts a `privileged` bypass: factory-privileged dispatch still
    // enforces both the role and the seizability guard.
    let mut s = fresh();
    seed(&mut s, |t| fund(t, ALICE, u(100)));
    let err = op_privileged(
        &mut s,
        ADMIN,
        FakePolicyAccounting::new(),
        IB20::seizeWithMemoCall { from: ALICE, to: BOB, amount: u(1), memo: MEMO }.abi_encode(),
    )
    .unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
            account: ADMIN,
            neededRole: B20TokenRole::Seize.id(),
        })
    );
}

#[test]
fn golden_read_seize_role_and_policy_constants() {
    let mut s = fresh();
    let cases: Vec<(Vec<u8>, B256)> = vec![
        (IB20::SEIZE_ROLECall {}.abi_encode(), B20TokenRole::Seize.id()),
        (IB20::SEIZE_EXEMPT_POLICYCall {}.abi_encode(), B20PolicyType::SeizeExempt.id()),
        (IB20::SEIZE_RECEIVER_POLICYCall {}.abi_encode(), B20PolicyType::SeizeReceiver.id()),
    ];
    for (calldata, expected) in cases {
        let out = op(&mut s, ALICE, FakePolicyAccounting::new(), calldata).unwrap();
        assert_eq!(out, Bytes::from(expected.abi_encode()));
    }
    assert_root("read_seize_constants", s, ROOT_FRESH);
}

#[test]
fn golden_read_is_paused_and_paused_features_includes_seize() {
    let mut s = fresh();
    op_privileged(
        &mut s,
        ADMIN,
        FakePolicyAccounting::new(),
        IB20::pauseCall { features: vec![IB20::PausableFeature::SEIZE] }.abi_encode(),
    )
    .unwrap();

    let paused_seize = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20::isPausedCall { feature: IB20::PausableFeature::SEIZE }.abi_encode(),
    )
    .unwrap();
    assert_eq!(paused_seize, Bytes::from(true.abi_encode()));

    let features =
        op(&mut s, ALICE, FakePolicyAccounting::new(), IB20::pausedFeaturesCall {}.abi_encode())
            .unwrap();
    assert_eq!(features, Bytes::from(vec![IB20::PausableFeature::SEIZE].abi_encode()));
}

// gas: storage-access footprint per op
//
// `gas_deducted` is 0 under the test gas schedule, so we pin the deterministic,
// schedule-independent signal instead: the SLOAD / SSTORE / KECCAK256 op counts a
// call performs. These are the storage-access footprint that drives real gas, so a
// change here (e.g. an extra SLOAD in V2) is caught even when bytes/state/events match.

#[test]
fn golden_transfer_unprivileged_zero_receiver_storage_access() {
    let actual = gas_unprivileged_revert(
        |t| fund(t, ALICE, u(10)),
        ALICE,
        FakePolicyAccounting::new(),
        IB20::transferCall { to: Address::ZERO, amount: u(1) }.abi_encode(),
    );
    // Pause SLOAD only — no transfer_policy_ids SLOAD before InvalidReceiver.
    bless_or_assert_gas(
        &[("transfer_unprivileged_zero_receiver", actual)],
        &[("transfer_unprivileged_zero_receiver", (1, 0, 0))],
    );
}
