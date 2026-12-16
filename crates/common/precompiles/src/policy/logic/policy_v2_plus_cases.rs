#[test]
fn malformed_policy_id_is_authorized_returns_false() {
    // Type byte 4 is above INTERSECT (3), so it is malformed (not a composite).
    let malformed: u64 = (4u64 << 56) | 42;
    let rt = initialized();
    assert!(!LOGIC.is_authorized(&rt, malformed, ALICE).unwrap());
}

#[test]
fn update_allowlist_on_blocklist_policy_reverts() {
    let mut rt = initialized();
    let id = create_blocklist(&mut rt);
    let err = LOGIC.update_allowlist(&mut rt, id, true, vec![ALICE]).unwrap_err();
    assert!(matches!(err, BasePrecompileError::Revert(_)));
}

#[test]
fn update_blocklist_on_allowlist_policy_reverts() {
    let mut rt = initialized();
    let id = create_allowlist(&mut rt);
    let err = LOGIC.update_blocklist(&mut rt, id, true, vec![ALICE]).unwrap_err();
    assert!(matches!(err, BasePrecompileError::Revert(_)));
}

#[test]
fn update_allowlist_on_blocklist_policy_by_non_admin_reverts_with_incompatible_type() {
    let mut rt = initialized();
    let id = create_blocklist(&mut rt);
    set_caller(&mut rt, ALICE);
    let err = LOGIC.update_allowlist(&mut rt, id, true, vec![BOB]).unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {}));
}

#[test]
fn update_blocklist_on_allowlist_policy_by_non_admin_reverts_with_incompatible_type() {
    let mut rt = initialized();
    let id = create_allowlist(&mut rt);
    set_caller(&mut rt, ALICE);
    let err = LOGIC.update_blocklist(&mut rt, id, true, vec![BOB]).unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {}));
}

/// Precedence pin for the shared validator on the `createPolicyWithAccounts` path: a composite
/// type is rejected with `IncompatiblePolicyType` before the batch-size guard runs, matching
/// base-std's `ZeroAddress` -> `IncompatiblePolicyType` -> `BatchSizeTooLarge` order. Composite
/// discriminants (2/3) are the only invalid-type values that decode at V2 and reach the logic;
/// out-of-range bytes are rejected earlier at ABI decode (see `dispatch` tests).
#[test]
fn create_policy_with_accounts_composite_type_precedes_batch_size_revert() {
    let mut rt = initialized();
    let accounts = many_accounts(Registry::MAX_ACCOUNTS_PER_BATCH + 1);
    for policy_type in [PolicyType::UNION, PolicyType::INTERSECT] {
        let err = LOGIC
            .create_policy_with_accounts(&mut rt, ADMIN, policy_type, accounts.clone())
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {}));
    }
}

/// `createPolicy` admits only simple leaf types. `create_composite_policy` is the sole path
/// that validates children and writes a child set, so admitting a composite here would mint a
/// gate whose ID says UNION/INTERSECT over an empty child list.
#[test]
fn create_policy_rejects_composite_types() {
    let mut rt = initialized();
    for policy_type in [PolicyType::UNION, PolicyType::INTERSECT] {
        let err = LOGIC.create_policy(&mut rt, ADMIN, policy_type).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {}));
    }
}

/// Precedence pin: a zero admin is rejected before the composite-type check, matching the
/// base-std natspec order (`ZeroAddress` before `IncompatiblePolicyType`).
#[test]
fn create_policy_zero_admin_precedes_incompatible_type() {
    let mut rt = initialized();
    for policy_type in [PolicyType::UNION, PolicyType::INTERSECT] {
        let err = LOGIC.create_policy(&mut rt, Address::ZERO, policy_type).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::ZeroAddress {}));
    }
}

#[test]
fn finalize_update_admin_without_pending_reverts() {
    let mut rt = initialized();
    let id = create_allowlist(&mut rt);
    let err = LOGIC.finalize_update_admin(&mut rt, id).unwrap_err();
    assert!(matches!(err, BasePrecompileError::Revert(_)));
}

#[test]
fn stage_update_admin_unauthorized_reverts() {
    let mut rt = initialized();
    let id = create_allowlist(&mut rt);
    set_caller(&mut rt, ALICE);
    let err = LOGIC.stage_update_admin(&mut rt, id, NEW_ADMIN).unwrap_err();
    assert!(matches!(err, BasePrecompileError::Revert(_)));
}

// --- renounceAdmin ---

#[test]
fn renounce_admin_freezes_policy() {
    let mut rt = initialized();
    let id = create_allowlist(&mut rt);
    LOGIC.renounce_admin(&mut rt, id).unwrap();
    let err = LOGIC.update_allowlist(&mut rt, id, true, vec![ALICE]).unwrap_err();
    assert!(matches!(err, BasePrecompileError::Revert(_)));
}

#[test]
fn renounce_admin_unauthorized_reverts() {
    let mut rt = initialized();
    let id = create_allowlist(&mut rt);
    set_caller(&mut rt, ALICE);
    let err = LOGIC.renounce_admin(&mut rt, id).unwrap_err();
    assert!(matches!(err, BasePrecompileError::Revert(_)));
}

#[test]
fn get_policy_admin_malformed_policy_id_returns_zero_address() {
    let rt = initialized();
    let malformed: u64 = (4u64 << 56) | 42;
    assert_eq!(LOGIC.get_policy_admin(&rt, malformed).unwrap(), Address::ZERO);
}

#[test]
fn pending_policy_admin_malformed_policy_id_returns_zero_address() {
    let rt = initialized();
    let malformed: u64 = (4u64 << 56) | 42;
    assert_eq!(LOGIC.pending_policy_admin(&rt, malformed).unwrap(), Address::ZERO);
}

#[test]
fn composite_policy_child_ids_malformed_policy_id_returns_empty() {
    let rt = initialized();
    let malformed: u64 = (4u64 << 56) | 42;
    assert!(LOGIC.composite_policy_child_ids(&rt, malformed).unwrap().is_empty());
}

// --- composite policies (UNION / INTERSECT) ---

fn create_union(rt: &mut Storage, children: Vec<u64>) -> u64 {
    set_caller(rt, ADMIN);
    LOGIC.create_composite_policy(rt, ADMIN, PolicyType::UNION, children).unwrap()
}

fn create_intersect(rt: &mut Storage, children: Vec<u64>) -> u64 {
    set_caller(rt, ADMIN);
    LOGIC.create_composite_policy(rt, ADMIN, PolicyType::INTERSECT, children).unwrap()
}

#[test]
fn create_composite_encodes_gate_in_top_byte_and_is_observable() {
    let mut rt = initialized();
    let a = create_allowlist(&mut rt);
    let b = create_allowlist(&mut rt);
    let id = create_union(&mut rt, vec![a, b]);
    assert_eq!((id >> 56) as u8, PolicyType::UNION as u8);
    assert!(LOGIC.policy_exists(&rt, id).unwrap());
    assert_eq!(LOGIC.get_policy_admin(&rt, id).unwrap(), ADMIN);
}

#[test]
fn create_composite_emits_created_admin_and_composite_updated_events() {
    let mut rt = initialized();
    let a = create_allowlist(&mut rt);
    let b = create_allowlist(&mut rt);
    let before = rt.events.len();
    let id = create_union(&mut rt, vec![a, b]);
    let events = &rt.events[before..];
    assert_eq!(events.len(), 3);
    assert_eq!(IPolicyRegistry::PolicyCreated::decode_log_data(&events[0]).unwrap().policyId, id);
    assert_eq!(
        IPolicyRegistry::PolicyAdminUpdated::decode_log_data(&events[1]).unwrap().newAdmin,
        ADMIN
    );
    let updated = IPolicyRegistry::CompositePolicyUpdated::decode_log_data(&events[2]).unwrap();
    assert_eq!(updated.policyId, id);
    assert_eq!(updated.updater, ADMIN);
    assert_eq!(updated.childPolicyIds, vec![a, b]);
}

#[test]
fn union_is_authorized_if_any_child_authorizes() {
    let mut rt = initialized();
    let a = create_allowlist(&mut rt);
    let b = create_allowlist(&mut rt);
    LOGIC.update_allowlist(&mut rt, a, true, vec![ALICE]).unwrap();
    LOGIC.update_allowlist(&mut rt, b, true, vec![BOB]).unwrap();
    let id = create_union(&mut rt, vec![a, b]);
    assert!(LOGIC.is_authorized(&rt, id, ALICE).unwrap());
    assert!(LOGIC.is_authorized(&rt, id, BOB).unwrap());
    assert!(!LOGIC.is_authorized(&rt, id, NEW_ADMIN).unwrap());
}

#[test]
fn intersect_is_authorized_only_if_all_children_authorize() {
    let mut rt = initialized();
    let a = create_allowlist(&mut rt);
    let b = create_allowlist(&mut rt);
    LOGIC.update_allowlist(&mut rt, a, true, vec![ALICE, BOB]).unwrap();
    LOGIC.update_allowlist(&mut rt, b, true, vec![ALICE]).unwrap();
    let id = create_intersect(&mut rt, vec![a, b]);
    assert!(LOGIC.is_authorized(&rt, id, ALICE).unwrap());
    assert!(!LOGIC.is_authorized(&rt, id, BOB).unwrap());
}

#[test]
fn composite_evaluates_children_live() {
    let mut rt = initialized();
    let a = create_allowlist(&mut rt);
    let b = create_allowlist(&mut rt);
    LOGIC.update_allowlist(&mut rt, a, true, vec![ALICE]).unwrap();
    let id = create_intersect(&mut rt, vec![a, b]);
    // ALICE is in A but not B, so the intersection rejects.
    assert!(!LOGIC.is_authorized(&rt, id, ALICE).unwrap());
    // Adding ALICE to B flips the result live, without touching the composite.
    LOGIC.update_allowlist(&mut rt, b, true, vec![ALICE]).unwrap();
    assert!(LOGIC.is_authorized(&rt, id, ALICE).unwrap());
}

#[test]
fn update_composite_replaces_child_set() {
    let mut rt = initialized();
    let a = create_allowlist(&mut rt);
    let b = create_allowlist(&mut rt);
    let c = create_allowlist(&mut rt);
    LOGIC.update_allowlist(&mut rt, a, true, vec![ALICE]).unwrap();
    LOGIC.update_allowlist(&mut rt, c, true, vec![BOB]).unwrap();
    let id = create_union(&mut rt, vec![a, b]);
    assert!(LOGIC.is_authorized(&rt, id, ALICE).unwrap());
    assert!(!LOGIC.is_authorized(&rt, id, BOB).unwrap());
    // Replace [a, b] with [b, c]: ALICE (only in a) drops out, BOB (in c) joins.
    set_caller(&mut rt, ADMIN);
    LOGIC.update_composite(&mut rt, id, vec![b, c]).unwrap();
    assert!(!LOGIC.is_authorized(&rt, id, ALICE).unwrap());
    assert!(LOGIC.is_authorized(&rt, id, BOB).unwrap());
}

#[test]
fn composite_policy_child_ids_returns_the_set_in_creation_order() {
    let mut rt = initialized();
    let a = create_allowlist(&mut rt);
    let b = create_allowlist(&mut rt);
    let c = create_allowlist(&mut rt);
    let id = create_union(&mut rt, vec![c, a, b]);
    // Order is preserved verbatim; the registry never sorts or dedupes the child set.
    assert_eq!(LOGIC.composite_policy_child_ids(&rt, id).unwrap(), vec![c, a, b]);
}

#[test]
fn composite_policy_child_ids_tracks_update_composite() {
    let mut rt = initialized();
    let a = create_allowlist(&mut rt);
    let b = create_allowlist(&mut rt);
    let c = create_allowlist(&mut rt);
    let id = create_intersect(&mut rt, vec![a, b]);
    assert_eq!(LOGIC.composite_policy_child_ids(&rt, id).unwrap(), vec![a, b]);
    set_caller(&mut rt, ADMIN);
    LOGIC.update_composite(&mut rt, id, vec![b, c]).unwrap();
    // Full replacement, not a merge — `a` is gone rather than retained as a stale tail.
    assert_eq!(LOGIC.composite_policy_child_ids(&rt, id).unwrap(), vec![b, c]);
}

#[test]
fn composite_policy_child_ids_matches_the_emitted_event() {
    let mut rt = initialized();
    let a = create_allowlist(&mut rt);
    let b = create_allowlist(&mut rt);
    let before = rt.events.len();
    let id = create_union(&mut rt, vec![a, b]);
    let emitted = IPolicyRegistry::CompositePolicyUpdated::decode_log_data(&rt.events[before + 2])
        .unwrap()
        .childPolicyIds;
    assert_eq!(LOGIC.composite_policy_child_ids(&rt, id).unwrap(), emitted);
}

#[test]
fn composite_policy_child_ids_returns_empty_for_non_composites() {
    let mut rt = initialized();
    let simple = create_allowlist(&mut rt);
    let malformed = Registry::make_id(9, 1);
    let uncreated_union = Registry::make_id(PolicyType::UNION as u8, 999);

    for policy_id in
        [simple, Registry::ALWAYS_ALLOW_ID, Registry::ALWAYS_BLOCK_ID, malformed, uncreated_union]
    {
        assert!(
            LOGIC.composite_policy_child_ids(&rt, policy_id).unwrap().is_empty(),
            "expected an empty child set for policy {policy_id}"
        );
    }
}

#[test]
fn create_composite_zero_admin_reverts() {
    let mut rt = initialized();
    let a = create_allowlist(&mut rt);
    let b = create_allowlist(&mut rt);
    let err = LOGIC
        .create_composite_policy(&mut rt, Address::ZERO, PolicyType::UNION, vec![a, b])
        .unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::ZeroAddress {}));
}

#[test]
fn create_composite_non_composite_type_reverts() {
    let mut rt = initialized();
    let a = create_allowlist(&mut rt);
    let b = create_allowlist(&mut rt);
    let err = LOGIC
        .create_composite_policy(&mut rt, ADMIN, PolicyType::ALLOWLIST, vec![a, b])
        .unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {}));
}

#[test]
fn create_composite_child_count_out_of_range_reverts() {
    let mut rt = initialized();
    let ids: Vec<u64> = (0..5).map(|_| create_allowlist(&mut rt)).collect();
    let range_err = BasePrecompileError::revert(IPolicyRegistry::ChildPoliciesOutsideOfRange {});
    // Too few (1) and too many (5) both revert with the same range error.
    let too_few =
        LOGIC.create_composite_policy(&mut rt, ADMIN, PolicyType::UNION, vec![ids[0]]).unwrap_err();
    let too_many =
        LOGIC.create_composite_policy(&mut rt, ADMIN, PolicyType::UNION, ids).unwrap_err();
    assert_eq!(too_few, range_err);
    assert_eq!(too_many, range_err);
}

#[test]
fn create_composite_nonexistent_child_reverts_policy_not_found() {
    let mut rt = initialized();
    let a = create_allowlist(&mut rt);
    let missing = Registry::make_id(PolicyType::ALLOWLIST as u8, 999);
    let err = LOGIC
        .create_composite_policy(&mut rt, ADMIN, PolicyType::UNION, vec![a, missing])
        .unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::PolicyNotFound {}));
}

#[test]
fn create_composite_builtin_child_reverts_invalid_child() {
    let mut rt = initialized();
    let a = create_allowlist(&mut rt);
    let err = LOGIC
        .create_composite_policy(
            &mut rt,
            ADMIN,
            PolicyType::UNION,
            vec![a, Registry::ALWAYS_ALLOW_ID],
        )
        .unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IPolicyRegistry::InvalidChildPolicy {
            childPolicyId: Registry::ALWAYS_ALLOW_ID,
        })
    );
}

#[test]
fn create_composite_composite_child_reverts_invalid_child() {
    let mut rt = initialized();
    let a = create_allowlist(&mut rt);
    let b = create_allowlist(&mut rt);
    let inner = create_union(&mut rt, vec![a, b]);
    let c = create_allowlist(&mut rt);
    let err = LOGIC
        .create_composite_policy(&mut rt, ADMIN, PolicyType::INTERSECT, vec![c, inner])
        .unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IPolicyRegistry::InvalidChildPolicy { childPolicyId: inner })
    );
}

#[test]
fn create_composite_nonexistent_child_precedes_invalid_child() {
    // Two-pass validation: a missing child reverts PolicyNotFound even when another child
    // is an invalid built-in (which would otherwise revert InvalidChildPolicy).
    let mut rt = initialized();
    let missing = Registry::make_id(PolicyType::ALLOWLIST as u8, 999);
    let err = LOGIC
        .create_composite_policy(
            &mut rt,
            ADMIN,
            PolicyType::UNION,
            vec![Registry::ALWAYS_ALLOW_ID, missing],
        )
        .unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::PolicyNotFound {}));
}

#[test]
fn update_composite_nonexistent_reverts_policy_not_found() {
    let mut rt = initialized();
    let a = create_allowlist(&mut rt);
    let b = create_allowlist(&mut rt);
    let missing = Registry::make_id(PolicyType::UNION as u8, 999);
    let err = LOGIC.update_composite(&mut rt, missing, vec![a, b]).unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::PolicyNotFound {}));
}

#[test]
fn update_composite_on_simple_policy_reverts_incompatible_type() {
    let mut rt = initialized();
    let a = create_allowlist(&mut rt);
    let b = create_allowlist(&mut rt);
    let err = LOGIC.update_composite(&mut rt, a, vec![a, b]).unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {}));
}

#[test]
fn update_composite_unauthorized_reverts() {
    let mut rt = initialized();
    let a = create_allowlist(&mut rt);
    let b = create_allowlist(&mut rt);
    let id = create_union(&mut rt, vec![a, b]);
    set_caller(&mut rt, ALICE);
    let err = LOGIC.update_composite(&mut rt, id, vec![a, b]).unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::Unauthorized {}));
}

#[test]
fn update_composite_invalid_child_reverts() {
    let mut rt = initialized();
    let a = create_allowlist(&mut rt);
    let b = create_allowlist(&mut rt);
    let id = create_union(&mut rt, vec![a, b]);
    set_caller(&mut rt, ADMIN);
    let err = LOGIC.update_composite(&mut rt, id, vec![a, Registry::ALWAYS_BLOCK_ID]).unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IPolicyRegistry::InvalidChildPolicy {
            childPolicyId: Registry::ALWAYS_BLOCK_ID,
        })
    );
}
