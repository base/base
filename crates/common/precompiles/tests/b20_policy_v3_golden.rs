//! Golden tests pinning Policy Registry **V3** behavior of the B-20 precompile.
//!
//! `BaseUpgrade::Denim` resolves to `PolicyVersion::V3`, which extends V2 with query-time inverted
//! policy IDs. Storage layout stays identical to V2: inversion is represented only by bit 63 of the
//! policy ID. Denim inherits Cobalt storage features while the V1 suite runs Legacy, so this suite
//! pins its own roots: an op that writes shrinking dynamic values can diverge from V1's Legacy pin.
//!
//! Write ops require the `PolicyRegistry` activation feature, which `SUITE.fresh()` activates.
//! Read ops bypass activation. Custom policy IDs encode `(type << 56) | counter`, with the shared
//! counter starting at 2. The invariants every shared case asserts live in `common::policy`.
//!
//! ## Blessing storage hashes
//! The roots in `SUITE` and below are pinned. To regenerate them after an intentional change, run:
//! `BLESS_GOLDEN=1 cargo test -p base-common-precompiles --features test-utils \
//!    --test b20_policy_v3_golden -- --nocapture` and copy the printed `GOLDEN_ROOT` values.

use IPolicyRegistry::PolicyType;
use alloy_primitives::{Address, B256, Bytes, U256, b256};
use alloy_sol_types::{SolCall, SolError, SolEvent};
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    IPolicyRegistry, PolicyRegistryStorage, PolicyRegistryV3, PolicyVersion, PolicyVersions,
    UpgradeGatedStorageFeatures,
};
use base_precompile_storage::HashMapStorageProvider;

mod common;
use common::{
    ADMIN, ALICE, BOB, CHAIN_ID,
    policy::{ALLOWLIST_ID, OUTSIDER, Roots, Suite, assert_root, registry},
};

const SUITE: Suite = Suite {
    upgrade: BaseUpgrade::Denim,
    roots: Roots {
        create_allowlist: b256!("d3897ed8f0dd86ed6a036e2c1386e43d3a54adfc3cf79a05bdd69fbabcdf402f"),
        create_blocklist: b256!("5ff0dab60b6daec34cbc6135f09097ddbbe31c6f662d4cdd9c6c4c7b5a589556"),
        create_with_accounts: b256!(
            "5d5964977121364f0c16ef145e1edcafe296cfed6e5a932506cb10a35fa969c1"
        ),
        create_with_accounts_blocklist: b256!(
            "a7935cb41217a504a2ca9bd9517aebaaef9d54fe58f685bd569a590749f3d569"
        ),
        renounce_admin: b256!("5d31ed7e17637df947521d71d43d5d9b93e75b070e6ffeee6e442ac9a2ce0e5b"),
        stage_finalize_admin: b256!(
            "8af193788c98e688ce3bb069b241f1fea51bd8dc6d9aa95995bcd956071a111d"
        ),
        update_allowlist: b256!("ae7e56989c3a1dab0b1de0b272dad0381a62414917d9fd82541f35764087748e"),
        update_allowlist_remove: b256!(
            "26874cf1f9e3b7a06e33cc25b500e0fe8fc03c084bb2d6eee390e6adb5cb879d"
        ),
        update_blocklist: b256!("a7935cb41217a504a2ca9bd9517aebaaef9d54fe58f685bd569a590749f3d569"),
    },
};

policy_golden_tests!(shared, SUITE);

// Composite roots are V2-only (no V1 equivalent). Bless with BLESS_GOLDEN=1.
const ROOT_CREATE_COMPOSITE_UNION: B256 =
    b256!("f76b88e4cd8e2379cd8fe082a8530e187eca346599b679abb5038aaf62d048ee");
const ROOT_UPDATE_COMPOSITE: B256 =
    b256!("fa1912098beb387418d4c28bf4d9cc499f0f2cf8a623e6d57a768bcf062c9094");

// ============================================================================
// Version resolver
// ============================================================================

#[test]
fn resolver_maps_forks_to_versions() {
    assert_eq!(PolicyVersions::from_base_upgrade(BaseUpgrade::Azul), None);
    assert_eq!(PolicyVersions::from_base_upgrade(BaseUpgrade::Beryl), Some(PolicyVersion::V1));
    assert_eq!(PolicyVersions::from_base_upgrade(BaseUpgrade::Cobalt), Some(PolicyVersion::V2));
    assert_eq!(PolicyVersions::from_base_upgrade(BaseUpgrade::Denim), Some(PolicyVersion::V3));
}

// ============================================================================
// evaluation reads (isAuthorized / built-ins / empty policies)
// ============================================================================

#[test]
fn golden_is_authorized_builtins_and_malformed() {
    let mut s = SUITE.fresh();
    // ALWAYS_ALLOW (0) authorizes everyone; ALWAYS_BLOCK rejects everyone.
    assert!(SUITE.is_authorized(&mut s, PolicyRegistryStorage::ALWAYS_ALLOW_ID, ALICE));
    assert!(!SUITE.is_authorized(&mut s, PolicyRegistryStorage::ALWAYS_BLOCK_ID, ALICE));
    // Malformed id (type byte > INTERSECT) is unauthorized, never reverts. Type byte 2 is now
    // UNION, so use 4 to stay above the composite range.
    assert!(!SUITE.is_authorized(&mut s, 4u64 << 56, ALICE));
}

/// Bit position of the policy type byte within a policy ID.
const POLICY_TYPE_SHIFT: u32 = 56;
/// A counter no test creates a policy under, so every ID built from it is missing.
const UNCREATED_COUNTER: u64 = 999;
/// The lowest type byte above `INTERSECT`, i.e. the first malformed policy type.
const FIRST_MALFORMED_TYPE_BYTE: u8 = PolicyType::INTERSECT as u8 + 1;

/// Builds an ID of the given type byte that was never created. Type bytes with the top bit set
/// are inverted IDs whose base is also uncreated.
const fn uncreated_policy_id(type_byte: u8) -> u64 {
    ((type_byte as u64) << POLICY_TYPE_SHIFT) | UNCREATED_COUNTER
}

/// Pins today's behavior, including the fail-open `true` for an uncreated BLOCKLIST and
/// INTERSECT: an uncreated simple or composite policy evaluates as an empty set (BOP-827). Callers
/// must therefore check `policyExists` when they store a policy ID.
#[test]
fn golden_is_authorized_uncreated_simple_and_composite_ids_evaluate_as_empty_sets() {
    let mut s = SUITE.fresh();
    let expected_authorization = [
        (PolicyType::BLOCKLIST, true),
        (PolicyType::ALLOWLIST, false),
        (PolicyType::UNION, false),
        (PolicyType::INTERSECT, true),
    ];
    for (policy_type, expected_authorized) in expected_authorization {
        let policy_id = uncreated_policy_id(policy_type as u8);
        let authorized = SUITE.is_authorized(&mut s, policy_id, ALICE);
        assert_eq!(authorized, expected_authorized, "uncreated {policy_type:?}");
    }
}

#[test]
fn golden_is_authorized_denies_malformed_and_inverted_uncreated_ids() {
    let mut s = SUITE.fresh();
    for type_byte in FIRST_MALFORMED_TYPE_BYTE..=u8::MAX {
        let policy_id = uncreated_policy_id(type_byte);
        assert!(
            !SUITE.is_authorized(&mut s, policy_id, ALICE),
            "type byte {type_byte:#04x} authorized"
        );
    }
}

// ============================================================================
// invertedPolicyId (V3 / Denim)
// ============================================================================

#[test]
fn golden_inverted_policy_id_reads_before_activation() {
    let mut storage = HashMapStorageProvider::new_with_storage_features(
        CHAIN_ID,
        UpgradeGatedStorageFeatures::from_upgrade(BaseUpgrade::Denim),
    );
    let policy_id = ALLOWLIST_ID;
    let calldata = IPolicyRegistry::invertedPolicyIdCall { policyId: policy_id }.abi_encode();

    let (reverted, return_data) = SUITE.call_policy(&mut storage, OUTSIDER, calldata);

    assert!(!reverted, "invertedPolicyId is a view and must bypass activation");
    assert_eq!(
        return_data,
        Bytes::from(IPolicyRegistry::invertedPolicyIdCall::abi_encode_returns(
            &(policy_id | PolicyRegistryV3::INVERTED_POLICY_BIT)
        )),
        "invertedPolicyId returns the id with the inverted-policy bit set",
    );
}

// ============================================================================
// createPolicy
// ============================================================================

/// A composite discriminant (UNION/INTERSECT) decodes at V2 (the enum widened at Cobalt) and
/// reaches the logic, which rejects it with `IncompatiblePolicyType` rather than a `Panic(0x21)`.
/// The revert body is exactly the 4-byte selector (no args); this is a revert-only path, so no
/// state-root golden moves.
#[test]
fn golden_create_policy_composite_type_is_incompatible_policy_type_in_v2() {
    for policy_type in [PolicyType::UNION, PolicyType::INTERSECT] {
        let calldata = IPolicyRegistry::createPolicyCall { admin: ADMIN, policyType: policy_type }
            .abi_encode();
        let mut s = SUITE.fresh();
        let (rev, bytes) = SUITE.call_policy(&mut s, ADMIN, calldata);
        assert!(rev);
        assert_eq!(bytes, Bytes::from(IPolicyRegistry::IncompatiblePolicyType::SELECTOR.as_ref()));
    }
}

// ============================================================================
// composite policies (V2: UNION / INTERSECT)
// ============================================================================

/// Adds `account` to allowlist policy `id` as its admin (`ADMIN`).
fn set_allow(s: &mut HashMapStorageProvider, id: u64, account: Address) {
    let (rev, _) = SUITE.call_policy(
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
    let (rev, bytes) = SUITE.call_policy(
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
    let mut s = SUITE.fresh();
    let a = SUITE.create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
    let b = SUITE.create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
    set_allow(&mut s, a, ALICE);
    set_allow(&mut s, b, BOB);

    let id = create_composite(&mut s, PolicyType::UNION, vec![a, b]);
    assert_eq!((id >> 56) as u8, PolicyType::UNION as u8);

    // Live UNION: authorized if ANY child authorizes.
    assert!(SUITE.is_authorized(&mut s, id, ALICE));
    assert!(SUITE.is_authorized(&mut s, id, BOB));
    assert!(!SUITE.is_authorized(&mut s, id, OUTSIDER));

    // Creation emits PolicyCreated, PolicyAdminUpdated, then CompositePolicyUpdated last.
    assert_eq!(
        s.get_events(registry()).last().unwrap().topics()[0],
        IPolicyRegistry::CompositePolicyUpdated::SIGNATURE_HASH
    );
    assert_root("create_composite_union", s, ROOT_CREATE_COMPOSITE_UNION);
}

#[test]
fn golden_update_composite() {
    let mut s = SUITE.fresh();
    let a = SUITE.create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
    let b = SUITE.create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
    let c = SUITE.create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
    set_allow(&mut s, a, ALICE);
    set_allow(&mut s, c, BOB);

    let id = create_composite(&mut s, PolicyType::UNION, vec![a, b]);
    assert!(SUITE.is_authorized(&mut s, id, ALICE));
    assert!(!SUITE.is_authorized(&mut s, id, BOB));

    // Replace [a, b] with [b, c]: ALICE (only in a) drops out, BOB (in c) joins.
    let (rev, bytes) = SUITE.call_policy(
        &mut s,
        ADMIN,
        IPolicyRegistry::updateCompositeCall { policyId: id, childPolicyIds: vec![b, c] }
            .abi_encode(),
    );
    assert!(!rev);
    assert!(bytes.is_empty());
    assert!(!SUITE.is_authorized(&mut s, id, ALICE));
    assert!(SUITE.is_authorized(&mut s, id, BOB));
    assert_eq!(
        s.get_events(registry()).last().unwrap().topics()[0],
        IPolicyRegistry::CompositePolicyUpdated::SIGNATURE_HASH
    );
    assert_root("update_composite", s, ROOT_UPDATE_COMPOSITE);
}

/// Reads a composite's child set over the wire, asserting the call never reverts.
fn composite_child_ids(storage: &mut HashMapStorageProvider, policy_id: u64) -> Vec<u64> {
    let (rev, bytes) = SUITE.call_policy(
        storage,
        OUTSIDER,
        IPolicyRegistry::compositePolicyChildIdsCall { policyId: policy_id }.abi_encode(),
    );
    assert!(!rev, "compositePolicyChildIds unexpectedly reverted");
    IPolicyRegistry::compositePolicyChildIdsCall::abi_decode_returns(&bytes).unwrap()
}

#[test]
fn golden_composite_policy_child_ids() {
    let mut s = SUITE.fresh();
    let a = SUITE.create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
    let b = SUITE.create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
    let c = SUITE.create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
    let id = create_composite(&mut s, PolicyType::INTERSECT, vec![c, a]);

    // Order is preserved verbatim — the registry neither sorts nor de-dupes.
    assert_eq!(composite_child_ids(&mut s, id), vec![c, a]);

    // The view tracks a full replacement, leaving no stale tail behind.
    let (rev, _) = SUITE.call_policy(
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
    let mut s = SUITE.fresh();
    let simple = SUITE.create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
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
        UpgradeGatedStorageFeatures::from_upgrade(BaseUpgrade::Denim),
    );
    let (rev, bytes) = SUITE.call_policy(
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
    let mut s = SUITE.fresh();
    let a = SUITE.create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
    let b = SUITE.create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
    let (rev, bytes) = SUITE.call_policy(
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
    let mut s = SUITE.fresh();
    let a = SUITE.create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
    let b = SUITE.create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
    let id = create_composite(&mut s, PolicyType::UNION, vec![a, b]);
    // OUTSIDER is not the composite's admin.
    let (rev, bytes) = SUITE.call_policy(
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
    let mut s = SUITE.fresh();
    let a = SUITE.create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
    let (rev, bytes) = SUITE.call_policy(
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
    let (rev, bytes) = SUITE.call_policy(
        storage,
        OUTSIDER,
        IPolicyRegistry::MIN_COMPOSITE_CHILD_POLICIESCall {}.abi_encode(),
    );
    assert!(!rev, "MIN_COMPOSITE_CHILD_POLICIES unexpectedly reverted");
    IPolicyRegistry::MIN_COMPOSITE_CHILD_POLICIESCall::abi_decode_returns(&bytes).unwrap()
}

/// Reads `MAX_COMPOSITE_CHILD_POLICIES()` over the wire.
fn max_composite_child_policies(storage: &mut HashMapStorageProvider) -> U256 {
    let (rev, bytes) = SUITE.call_policy(
        storage,
        OUTSIDER,
        IPolicyRegistry::MAX_COMPOSITE_CHILD_POLICIESCall {}.abi_encode(),
    );
    assert!(!rev, "MAX_COMPOSITE_CHILD_POLICIES unexpectedly reverted");
    IPolicyRegistry::MAX_COMPOSITE_CHILD_POLICIESCall::abi_decode_returns(&bytes).unwrap()
}

#[test]
fn golden_min_max_composite_child_policies() {
    let mut s = SUITE.fresh();
    assert_eq!(min_composite_child_policies(&mut s), U256::from(2));
    assert_eq!(max_composite_child_policies(&mut s), U256::from(4));
}

#[test]
fn golden_min_max_composite_child_policies_read_before_activation() {
    // No activation, matching `golden_composite_policy_child_ids_reads_before_activation`.
    let mut s = HashMapStorageProvider::new(CHAIN_ID);
    let (min_rev, min_bytes) = SUITE.call_policy(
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

    let (max_rev, max_bytes) = SUITE.call_policy(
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

// ============================================================================
// gas: storage-access footprint per op
// ============================================================================

// ============================================================================
// meta: op coverage checklist
// ============================================================================

/// Compile-time coverage checklist — never called; its exhaustive `match` (no `_` arm) names the
/// golden `#[test]` fn(s) pinning each op. Adding an ABI op fails the build until a golden is added.
#[allow(dead_code)]
fn v3_op_coverage_checklist(call: IPolicyRegistry::IPolicyRegistryCalls) {
    use IPolicyRegistry::IPolicyRegistryCalls as C;

    fn covered(_goldens: &[fn()]) {}

    match call {
        C::createPolicy(_) => covered(&[
            golden_create_blocklist,
            golden_create_allowlist,
            golden_create_reverts_zero_admin,
            golden_create_policy_composite_type_is_incompatible_policy_type_in_v2,
        ]),
        C::createPolicyWithAccounts(_) => covered(&[
            golden_create_with_accounts,
            golden_create_with_accounts_blocklist,
            golden_create_with_accounts_reverts_batch_too_large,
        ]),
        C::updateAllowlist(_) => covered(&[
            golden_update_allowlist,
            golden_update_allowlist_remove,
            golden_update_allowlist_reverts_incompatible_type,
            golden_update_allowlist_reverts_unauthorized,
            golden_update_allowlist_reverts_policy_not_found,
        ]),
        C::updateBlocklist(_) => covered(&[
            golden_update_blocklist,
            golden_update_blocklist_reverts_incompatible_type,
            golden_update_blocklist_reverts_batch_too_large,
        ]),
        C::stageUpdateAdmin(_) => covered(&[
            golden_stage_and_finalize_update_admin,
            golden_stage_update_admin_reverts_unauthorized,
        ]),
        C::finalizeUpdateAdmin(_) => covered(&[
            golden_stage_and_finalize_update_admin,
            golden_finalize_reverts_no_pending,
            golden_finalize_reverts_unauthorized,
        ]),
        C::renounceAdmin(_) => {
            covered(&[golden_renounce_admin, golden_renounce_admin_reverts_unauthorized])
        }
        C::isAuthorized(_) => covered(&[
            golden_is_authorized_builtins_and_malformed,
            golden_is_authorized_uncreated_simple_and_composite_ids_evaluate_as_empty_sets,
            golden_is_authorized_denies_malformed_and_inverted_uncreated_ids,
            golden_is_authorized_empty_policies,
        ]),
        C::policyExists(_) => {
            covered(&[golden_reads_for_nonexistent_and_builtins, golden_create_blocklist])
        }
        C::policyAdmin(_) => {
            covered(&[golden_reads_for_nonexistent_and_builtins, golden_create_allowlist])
        }
        C::pendingPolicyAdmin(_) => covered(&[
            golden_reads_for_nonexistent_and_builtins,
            golden_stage_and_finalize_update_admin,
        ]),
        C::createCompositePolicy(_) => covered(&[
            golden_create_composite_union,
            golden_create_composite_reverts_incompatible_type,
            golden_create_composite_reverts_child_count_outside_of_range,
        ]),
        C::updateComposite(_) => {
            covered(&[golden_update_composite, golden_update_composite_reverts_unauthorized])
        }
        C::compositePolicyChildIds(_) => covered(&[
            golden_composite_policy_child_ids,
            golden_composite_policy_child_ids_empty_for_non_composites,
            golden_composite_policy_child_ids_reads_before_activation,
        ]),
        C::MIN_COMPOSITE_CHILD_POLICIES(_) | C::MAX_COMPOSITE_CHILD_POLICIES(_) => covered(&[
            golden_min_max_composite_child_policies,
            golden_min_max_composite_child_policies_read_before_activation,
        ]),
        C::invertedPolicyId(_) => covered(&[golden_inverted_policy_id_reads_before_activation]),
    }
}
