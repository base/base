// evaluation reads (isAuthorized / built-ins / empty policies)

#[test]
fn golden_is_authorized_builtins_and_malformed() {
    let mut s = fresh();
    // ALWAYS_ALLOW (0) authorizes everyone; ALWAYS_BLOCK rejects everyone.
    assert!(is_authorized(&mut s, PolicyRegistryStorage::ALWAYS_ALLOW_ID, ALICE));
    assert!(!is_authorized(&mut s, PolicyRegistryStorage::ALWAYS_BLOCK_ID, ALICE));
    // Malformed id (type byte > INTERSECT) is unauthorized, never reverts. Type byte 2 is now
    // UNION, so use 4 to stay above the composite range.
    assert!(!is_authorized(&mut s, 4u64 << 56, ALICE));
}

/// A composite discriminant (UNION/INTERSECT) decodes at V2 (the enum widened at Cobalt) and
/// reaches the logic, which rejects it with `IncompatiblePolicyType` rather than a `Panic(0x21)`.
/// The revert body is exactly the 4-byte selector (no args); this is a revert-only path, so no
/// state-root golden moves.
#[test]
fn golden_create_policy_composite_type_is_incompatible_policy_type_in_v2() {
    for policy_type in [PolicyType::UNION, PolicyType::INTERSECT] {
        let calldata = IPolicyRegistry::createPolicyCall { admin: ADMIN, policyType: policy_type }
            .abi_encode();
        let mut s = fresh();
        let (rev, bytes) = call_policy(&mut s, ADMIN, calldata);
        assert!(rev);
        assert_eq!(bytes, Bytes::from(IPolicyRegistry::IncompatiblePolicyType::SELECTOR.as_ref()));
    }
}

// composite policies (V2: UNION / INTERSECT)

/// Adds `account` to allowlist policy `id` as its admin (`ADMIN`).
fn set_allow(s: &mut HashMapStorageProvider, id: u64, account: Address) {
    let (rev, _) = call_policy(
        s,
        ADMIN,
        IPolicyRegistry::updateAllowlistCall {
            policyId: id,
            allowed: true,
            accounts: vec![account],
        }
        .abi_encode(),
    );
    assert!(!rev, "updateAllowlist setup unexpectedly reverted");
}

/// Creates a composite policy as `ADMIN`, returning its decoded id.
fn create_composite(s: &mut HashMapStorageProvider, gate: PolicyType, children: Vec<u64>) -> u64 {
    let (rev, bytes) = call_policy(
        s,
        ADMIN,
        IPolicyRegistry::createCompositePolicyCall {
            admin: ADMIN,
            policyType: gate,
            childPolicyIds: children,
        }
        .abi_encode(),
    );
    assert!(!rev, "createCompositePolicy unexpectedly reverted");
    IPolicyRegistry::createCompositePolicyCall::abi_decode_returns(&bytes).unwrap()
}

#[test]
fn golden_create_composite_union() {
    let mut s = fresh();
    let a = create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
    let b = create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
    set_allow(&mut s, a, ALICE);
    set_allow(&mut s, b, BOB);

    let id = create_composite(&mut s, PolicyType::UNION, vec![a, b]);
    assert_eq!((id >> 56) as u8, PolicyType::UNION as u8);

    // Live UNION: authorized if ANY child authorizes.
    assert!(is_authorized(&mut s, id, ALICE));
    assert!(is_authorized(&mut s, id, BOB));
    assert!(!is_authorized(&mut s, id, OUTSIDER));

    // Creation emits PolicyCreated, PolicyAdminUpdated, then CompositePolicyUpdated last.
    assert_eq!(
        s.get_events(registry()).last().unwrap().topics()[0],
        IPolicyRegistry::CompositePolicyUpdated::SIGNATURE_HASH
    );
    assert_root("create_composite_union", s, ROOT_CREATE_COMPOSITE_UNION);
}

#[test]
fn golden_update_composite() {
    let mut s = fresh();
    let a = create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
    let b = create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
    let c = create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
    set_allow(&mut s, a, ALICE);
    set_allow(&mut s, c, BOB);

    let id = create_composite(&mut s, PolicyType::UNION, vec![a, b]);
    assert!(is_authorized(&mut s, id, ALICE));
    assert!(!is_authorized(&mut s, id, BOB));

    // Replace [a, b] with [b, c]: ALICE (only in a) drops out, BOB (in c) joins.
    let (rev, bytes) = call_policy(
        &mut s,
        ADMIN,
        IPolicyRegistry::updateCompositeCall { policyId: id, childPolicyIds: vec![b, c] }
            .abi_encode(),
    );
    assert!(!rev);
    assert!(bytes.is_empty());
    assert!(!is_authorized(&mut s, id, ALICE));
    assert!(is_authorized(&mut s, id, BOB));
    assert_eq!(
        s.get_events(registry()).last().unwrap().topics()[0],
        IPolicyRegistry::CompositePolicyUpdated::SIGNATURE_HASH
    );
    assert_root("update_composite", s, ROOT_UPDATE_COMPOSITE);
}

/// Reads a composite's child set over the wire, asserting the call never reverts.
fn composite_child_ids(storage: &mut HashMapStorageProvider, policy_id: u64) -> Vec<u64> {
    let (rev, bytes) = call_policy(
        storage,
        OUTSIDER,
        IPolicyRegistry::compositePolicyChildIdsCall { policyId: policy_id }.abi_encode(),
    );
    assert!(!rev, "compositePolicyChildIds unexpectedly reverted");
    IPolicyRegistry::compositePolicyChildIdsCall::abi_decode_returns(&bytes).unwrap()
}

#[test]
fn golden_composite_policy_child_ids() {
    let mut s = fresh();
    let a = create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
    let b = create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
    let c = create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
    let id = create_composite(&mut s, PolicyType::INTERSECT, vec![c, a]);

    // Order is preserved verbatim — the registry neither sorts nor de-dupes.
    assert_eq!(composite_child_ids(&mut s, id), vec![c, a]);

    // The view tracks a full replacement, leaving no stale tail behind.
    let (rev, _) = call_policy(
        &mut s,
        ADMIN,
        IPolicyRegistry::updateCompositeCall { policyId: id, childPolicyIds: vec![a, b, c] }
            .abi_encode(),
    );
    assert!(!rev);
    assert_eq!(composite_child_ids(&mut s, id), vec![a, b, c]);

    // The view agrees with the payload of the event it mirrors.
    let emitted = IPolicyRegistry::CompositePolicyUpdated::decode_log_data(
        s.get_events(registry()).last().unwrap(),
    )
    .unwrap()
    .childPolicyIds;
    assert_eq!(composite_child_ids(&mut s, id), emitted);
}

/// The view is total: every non-composite input yields an empty array rather than a revert,
/// matching the never-reverts contract the rest of the read surface documents.
#[test]
fn golden_composite_policy_child_ids_empty_for_non_composites() {
    let mut s = fresh();
    let simple = create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
    // Type byte above INTERSECT — malformed, and never a valid stored policy.
    let malformed = (9u64 << 56) | 7;
    // Well-formed UNION id that was never created.
    let uncreated = ((PolicyType::UNION as u64) << 56) | 999;

    for policy_id in [
        simple,
        PolicyRegistryStorage::ALWAYS_ALLOW_ID,
        PolicyRegistryStorage::ALWAYS_BLOCK_ID,
        malformed,
        uncreated,
    ] {
        assert_eq!(
            composite_child_ids(&mut s, policy_id),
            Vec::<u64>::new(),
            "expected an empty child set for policy {policy_id}"
        );
    }
}

/// The view bypasses the activation gate, like every other read on this surface.
#[test]
fn golden_composite_policy_child_ids_reads_before_activation() {
    // No activation, matching `golden_write_reverts_when_not_activated`.
    let mut s = HashMapStorageProvider::new_with_storage_features(
        CHAIN_ID,
        UpgradeGatedStorageFeatures::from_upgrade(UPGRADE),
    );
    let (rev, bytes) = call_policy(
        &mut s,
        OUTSIDER,
        IPolicyRegistry::compositePolicyChildIdsCall { policyId: 999 }.abi_encode(),
    );
    assert!(!rev, "view must not be gated on activation");
    assert_eq!(
        bytes,
        Bytes::from(IPolicyRegistry::compositePolicyChildIdsCall::abi_encode_returns(&Vec::new()))
    );
}

#[test]
fn golden_create_composite_reverts_incompatible_type() {
    let mut s = fresh();
    let a = create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
    let b = create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
    let (rev, bytes) = call_policy(
        &mut s,
        ADMIN,
        IPolicyRegistry::createCompositePolicyCall {
            admin: ADMIN,
            policyType: PolicyType::ALLOWLIST,
            childPolicyIds: vec![a, b],
        }
        .abi_encode(),
    );
    assert!(rev);
    assert_eq!(bytes, Bytes::from(IPolicyRegistry::IncompatiblePolicyType {}.abi_encode()));
}

#[test]
fn golden_update_composite_reverts_unauthorized() {
    let mut s = fresh();
    let a = create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
    let b = create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
    let id = create_composite(&mut s, PolicyType::UNION, vec![a, b]);
    // OUTSIDER is not the composite's admin.
    let (rev, bytes) = call_policy(
        &mut s,
        OUTSIDER,
        IPolicyRegistry::updateCompositeCall { policyId: id, childPolicyIds: vec![a, b] }
            .abi_encode(),
    );
    assert!(rev);
    assert_eq!(bytes, Bytes::from(IPolicyRegistry::Unauthorized {}.abi_encode()));
}

#[test]
fn golden_create_composite_reverts_child_count_outside_of_range() {
    let mut s = fresh();
    let a = create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
    let (rev, bytes) = call_policy(
        &mut s,
        ADMIN,
        IPolicyRegistry::createCompositePolicyCall {
            admin: ADMIN,
            policyType: PolicyType::UNION,
            childPolicyIds: vec![a],
        }
        .abi_encode(),
    );
    assert!(rev);
    assert_eq!(bytes, Bytes::from(IPolicyRegistry::ChildPoliciesOutsideOfRange {}.abi_encode()));
}

/// Reads `MIN_COMPOSITE_CHILD_POLICIES()` over the wire.
fn min_composite_child_policies(storage: &mut HashMapStorageProvider) -> U256 {
    let (rev, bytes) = call_policy(
        storage,
        OUTSIDER,
        IPolicyRegistry::MIN_COMPOSITE_CHILD_POLICIESCall {}.abi_encode(),
    );
    assert!(!rev, "MIN_COMPOSITE_CHILD_POLICIES unexpectedly reverted");
    IPolicyRegistry::MIN_COMPOSITE_CHILD_POLICIESCall::abi_decode_returns(&bytes).unwrap()
}

/// Reads `MAX_COMPOSITE_CHILD_POLICIES()` over the wire.
fn max_composite_child_policies(storage: &mut HashMapStorageProvider) -> U256 {
    let (rev, bytes) = call_policy(
        storage,
        OUTSIDER,
        IPolicyRegistry::MAX_COMPOSITE_CHILD_POLICIESCall {}.abi_encode(),
    );
    assert!(!rev, "MAX_COMPOSITE_CHILD_POLICIES unexpectedly reverted");
    IPolicyRegistry::MAX_COMPOSITE_CHILD_POLICIESCall::abi_decode_returns(&bytes).unwrap()
}

#[test]
fn golden_min_max_composite_child_policies() {
    let mut s = fresh();
    assert_eq!(min_composite_child_policies(&mut s), U256::from(2));
    assert_eq!(max_composite_child_policies(&mut s), U256::from(4));
}

#[test]
fn golden_min_max_composite_child_policies_read_before_activation() {
    // No activation, matching `golden_composite_policy_child_ids_reads_before_activation`.
    let mut s = HashMapStorageProvider::new(CHAIN_ID);
    let (min_rev, min_bytes) = call_policy(
        &mut s,
        OUTSIDER,
        IPolicyRegistry::MIN_COMPOSITE_CHILD_POLICIESCall {}.abi_encode(),
    );
    assert!(!min_rev, "view must not be gated on activation");
    assert_eq!(
        min_bytes,
        Bytes::from(IPolicyRegistry::MIN_COMPOSITE_CHILD_POLICIESCall::abi_encode_returns(
            &U256::from(2)
        ))
    );

    let (max_rev, max_bytes) = call_policy(
        &mut s,
        OUTSIDER,
        IPolicyRegistry::MAX_COMPOSITE_CHILD_POLICIESCall {}.abi_encode(),
    );
    assert!(!max_rev, "view must not be gated on activation");
    assert_eq!(
        max_bytes,
        Bytes::from(IPolicyRegistry::MAX_COMPOSITE_CHILD_POLICIESCall::abi_encode_returns(
            &U256::from(4)
        ))
    );
}
