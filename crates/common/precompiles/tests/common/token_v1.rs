/// The seize common selectors (`seizeWithMemo` and the `SEIZE_ROLE` / `SEIZE_EXEMPT_POLICY` /
/// `SEIZE_RECEIVER_POLICY` getters) were introduced at Cobalt. At V1 (Beryl) they are
/// absent from the frozen common `IB20` surface, so `route` rejects them as `UnknownFunctionSelector`.
#[test]
fn golden_seize_selectors_unknown_at_v1() {
    let mut s = fresh();
    let calls: Vec<Vec<u8>> = vec![
        IB20::seizeWithMemoCall { from: ALICE, to: BOB, amount: u(1), memo: MEMO }.abi_encode(),
        IB20::SEIZE_ROLECall {}.abi_encode(),
        IB20::SEIZE_EXEMPT_POLICYCall {}.abi_encode(),
        IB20::SEIZE_RECEIVER_POLICYCall {}.abi_encode(),
    ];
    for calldata in calls {
        let selector: [u8; 4] = calldata[..4].try_into().unwrap();
        let err = op(&mut s, ALICE, FakePolicyAccounting::new(), calldata).unwrap_err();
        assert_eq!(err, BasePrecompileError::UnknownFunctionSelector(selector));
    }
}

/// The seize policy scopes were introduced at Cobalt. Although the `SEIZE_EXEMPT_POLICY()`
/// / `SEIZE_RECEIVER_POLICY()` getter selectors are absent from V1, the scope *values* must also not
/// leak through the common `updatePolicy` selector, which is dialable on V1: V1 rejects them with
/// `UnsupportedPolicyType`, matching the base-std `v1.0.0` reference.
#[test]
fn golden_update_policy_rejects_seize_scopes_at_v1() {
    for scope in [B20PolicyType::SeizeExempt.id(), B20PolicyType::SeizeReceiver.id()] {
        let mut s = fresh();
        let mut policy = FakePolicyAccounting::new();
        policy.create_existing_policy(7);
        let err = op_privileged(
            &mut s,
            ADMIN,
            policy,
            IB20::updatePolicyCall { policyScope: scope, newPolicyId: 7 }.abi_encode(),
        )
        .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::UnsupportedPolicyType { policyScope: scope })
        );
    }
}

/// Companion to [`golden_update_policy_rejects_seize_scopes_at_v1`] on the read path: the common
/// `policyId` selector is dialable on V1 but must reject the V2-only seize scopes.
#[test]
fn golden_policy_id_rejects_seize_scopes_at_v1() {
    for scope in [B20PolicyType::SeizeExempt.id(), B20PolicyType::SeizeReceiver.id()] {
        let mut s = fresh();
        let err = op(
            &mut s,
            ALICE,
            FakePolicyAccounting::new(),
            IB20::policyIdCall { policyScope: scope }.abi_encode(),
        )
        .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::UnsupportedPolicyType { policyScope: scope })
        );
    }
}

/// The `SEIZE` pause feature was introduced at Cobalt as enum member 3. On the frozen V1
/// (Beryl) common wire the `PausableFeature` enum has only three members, so `pause`/`unpause`/
/// `isPaused` carrying `SEIZE` fail to decode (`AbiDecodeFailed`) before any shared validation runs.
/// Unlike the `bytes32` policy scope, the enum argument is range-checked by the wire decode itself.
#[test]
fn golden_seize_pause_feature_unknown_at_v1() {
    let calls: Vec<Vec<u8>> = vec![
        IB20::pauseCall { features: vec![IB20::PausableFeature::SEIZE] }.abi_encode(),
        IB20::unpauseCall { features: vec![IB20::PausableFeature::SEIZE] }.abi_encode(),
        IB20::isPausedCall { feature: IB20::PausableFeature::SEIZE }.abi_encode(),
    ];
    for calldata in calls {
        let mut s = fresh();
        let selector: [u8; 4] = calldata[..4].try_into().unwrap();
        let err = op_privileged(&mut s, ADMIN, FakePolicyAccounting::new(), calldata).unwrap_err();
        assert!(
            matches!(err, BasePrecompileError::AbiDecodeFailed { selector: s, .. } if s == selector),
            "expected AbiDecodeFailed for selector {selector:?}, got {err:?}"
        );
    }
}

/// V1 `permit` is deliberately UNMETERED (Beryl's gas schedule is frozen): it hashes with plain
/// `keccak256` and recovers without a `deduct_gas` charge, so `gas_deducted()` stays `0`. The V2
/// golden pins this at `3000`; that metered/unmetered contrast is the point of this pair.
#[test]
fn golden_permit_charges_no_recovery_gas() {
    let mut s = fresh();
    let owner = anvil_owner();
    let calldata =
        signed_permit(domain_separator(&mut fresh()), U256::ZERO, owner, BOB, u(500), U256::MAX)
            .abi_encode();
    s.set_caller(owner);
    s.set_timestamp(U256::ZERO);
    StorageCtx::enter(&mut s, |ctx| {
        token(ctx, FakePolicyAccounting::new()).route(
            ctx,
            &calldata,
            TOKEN_VERSION,
            true,
            NoopPrecompileCallObserver,
        )
    })
    .expect("permit must succeed");
    assert_eq!(s.gas_deducted(), 0, "V1 permit must not charge any recovery gas (unmetered)");
}

// computed reads

#[test]
fn golden_read_is_paused_and_paused_features() {
    let mut s = fresh();
    op_privileged(
        &mut s,
        ADMIN,
        FakePolicyAccounting::new(),
        IB20::pauseCall { features: vec![IB20::PausableFeature::MINT] }.abi_encode(),
    )
    .unwrap();

    let paused_mint = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20::isPausedCall { feature: IB20::PausableFeature::MINT }.abi_encode(),
    )
    .unwrap();
    assert_eq!(paused_mint, Bytes::from(true.abi_encode()));

    let paused_transfer = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20::isPausedCall { feature: IB20::PausableFeature::TRANSFER }.abi_encode(),
    )
    .unwrap();
    assert_eq!(paused_transfer, Bytes::from(false.abi_encode()));

    let features =
        op(&mut s, ALICE, FakePolicyAccounting::new(), IB20::pausedFeaturesCall {}.abi_encode())
            .unwrap();
    assert_eq!(features, Bytes::from(vec![IB20::PausableFeature::MINT].abi_encode()));
}

#[test]
fn dispatch_reverts_before_beryl() {
    let mut s = fresh();
    let calldata = IB20::balanceOfCall { account: ALICE }.abi_encode();
    let out = StorageCtx::enter(&mut s, |ctx| {
        token(ctx, FakePolicyAccounting::new()).dispatch_with_observer(
            ctx,
            &calldata,
            BaseUpgrade::Azul,
            NoopPrecompileCallObserver,
        )
    })
    .expect("dispatch must not fatally error");
    assert!(out.is_revert());
    assert!(out.bytes.is_empty());
}

#[test]
fn golden_grant_role_unchecked_bootstraps_first_admin() {
    // The factory bootstrap path: grants DEFAULT_ADMIN with no caller-auth check.
    let mut s = fresh();
    s.set_caller(TOKEN);
    StorageCtx::enter(&mut s, |ctx| {
        let mut token = token(ctx, FakePolicyAccounting::new());
        token.grant_role_unchecked(B20TokenRole::DefaultAdmin.id(), ADMIN, TOKEN, UPGRADE).unwrap();
    });
    read(&mut s, |t| {
        assert!(t.has_role(B20TokenRole::DefaultAdmin.id(), ADMIN).unwrap());
        assert_eq!(t.role_member_count(B20TokenRole::DefaultAdmin.id()).unwrap(), U256::ONE);
    });
    assert_eq!(last_topic0(&s), IB20::RoleGranted::SIGNATURE_HASH);
    assert_root("grant_unchecked", s, ROOT_GRANT_UNCHECKED);
}

#[test]
fn golden_inner_reverts_before_beryl() {
    // Exercises the version-resolution None branch (pre-introduction fork): before Beryl no
    // version is active, so the resolver-gated path reverts without routing.
    let mut s = fresh();
    let calldata = IB20::balanceOfCall { account: ALICE }.abi_encode();
    let err = StorageCtx::enter(&mut s, |ctx| {
        let mut token = token(ctx, FakePolicyAccounting::new());
        TokenVersions::from_base_upgrade(BaseUpgrade::Azul).map_or_else(
            || Err(BasePrecompileError::Revert(Bytes::new())),
            |version| token.route(ctx, &calldata, version, false, NoopPrecompileCallObserver),
        )
    })
    .unwrap_err();
    assert_eq!(err, BasePrecompileError::Revert(Bytes::new()));
}
