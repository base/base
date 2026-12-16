//! Golden tests pinning Policy Registry **V3** behavior of the B-20 precompile.
//! See `common` for storage features and how to refresh intentional changes.

use IPolicyRegistry::{IPolicyRegistryCalls as C, PolicyType};
use alloy_primitives::{B256, Bytes, b256};
use alloy_sol_types::SolCall;
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    IPolicyRegistry, PolicyRegistryV3, PolicyVersion, PolicyVersions, UpgradeGatedStorageFeatures,
};
use base_precompile_storage::HashMapStorageProvider;

mod common;
use common::{
    ALICE, CHAIN_ID,
    policy::{ALLOWLIST_ID, OUTSIDER, Suite, V1_ROOTS},
};

const ROOT_CREATE_COMPOSITE_UNION: B256 =
    b256!("f76b88e4cd8e2379cd8fe082a8530e187eca346599b679abb5038aaf62d048ee");
const ROOT_UPDATE_COMPOSITE: B256 =
    b256!("fa1912098beb387418d4c28bf4d9cc499f0f2cf8a623e6d57a768bcf062c9094");

const SUITE: Suite = Suite { upgrade: BaseUpgrade::Denim, roots: V1_ROOTS };

golden_tests!(policy, SUITE);
golden_tests!(policy_v2_plus, SUITE);
golden_tests!(SUITE;
    golden_create_composite_union(ROOT_CREATE_COMPOSITE_UNION),
    golden_update_composite(ROOT_UPDATE_COMPOSITE),
);

// Version resolver

#[test]
fn resolver_maps_forks_to_versions() {
    assert_eq!(PolicyVersions::from_base_upgrade(BaseUpgrade::Azul), None);
    assert_eq!(PolicyVersions::from_base_upgrade(BaseUpgrade::Beryl), Some(PolicyVersion::V1));
    assert_eq!(PolicyVersions::from_base_upgrade(BaseUpgrade::Cobalt), Some(PolicyVersion::V2));
    assert_eq!(PolicyVersions::from_base_upgrade(BaseUpgrade::Denim), Some(PolicyVersion::V3));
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

// invertedPolicyId (V3 / Denim)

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

const _: fn(C) = |call| match call {
    C::createPolicy(_) => common::covered(&[
        golden_create_blocklist,
        golden_create_allowlist,
        golden_create_reverts_zero_admin,
        golden_create_policy_composite_type_is_incompatible_policy_type_in_v2,
    ]),
    C::createPolicyWithAccounts(_) => common::covered(&[
        golden_create_with_accounts,
        golden_create_with_accounts_blocklist,
        golden_create_with_accounts_reverts_batch_too_large,
    ]),
    C::updateAllowlist(_) => common::covered(&[
        golden_update_allowlist,
        golden_update_allowlist_remove,
        golden_update_allowlist_reverts_incompatible_type,
        golden_update_allowlist_reverts_unauthorized,
        golden_update_allowlist_reverts_policy_not_found,
    ]),
    C::updateBlocklist(_) => common::covered(&[
        golden_update_blocklist,
        golden_update_blocklist_reverts_incompatible_type,
        golden_update_blocklist_reverts_batch_too_large,
    ]),
    C::stageUpdateAdmin(_) => common::covered(&[
        golden_stage_and_finalize_update_admin,
        golden_stage_update_admin_reverts_unauthorized,
    ]),
    C::finalizeUpdateAdmin(_) => common::covered(&[
        golden_stage_and_finalize_update_admin,
        golden_finalize_reverts_no_pending,
        golden_finalize_reverts_unauthorized,
    ]),
    C::renounceAdmin(_) => {
        common::covered(&[golden_renounce_admin, golden_renounce_admin_reverts_unauthorized])
    }
    C::isAuthorized(_) => common::covered(&[
        golden_is_authorized_builtins_and_malformed,
        golden_is_authorized_uncreated_simple_and_composite_ids_evaluate_as_empty_sets,
        golden_is_authorized_denies_malformed_and_inverted_uncreated_ids,
        golden_is_authorized_empty_policies,
    ]),
    C::policyExists(_) => {
        common::covered(&[golden_reads_for_nonexistent_and_builtins, golden_create_blocklist])
    }
    C::policyAdmin(_) => {
        common::covered(&[golden_reads_for_nonexistent_and_builtins, golden_create_allowlist])
    }
    C::pendingPolicyAdmin(_) => common::covered(&[
        golden_reads_for_nonexistent_and_builtins,
        golden_stage_and_finalize_update_admin,
    ]),
    C::createCompositePolicy(_) => common::covered(&[
        golden_create_composite_union,
        golden_create_composite_reverts_incompatible_type,
        golden_create_composite_reverts_child_count_outside_of_range,
    ]),
    C::updateComposite(_) => {
        common::covered(&[golden_update_composite, golden_update_composite_reverts_unauthorized])
    }
    C::compositePolicyChildIds(_) => common::covered(&[
        golden_composite_policy_child_ids,
        golden_composite_policy_child_ids_empty_for_non_composites,
        golden_composite_policy_child_ids_reads_before_activation,
    ]),
    C::MIN_COMPOSITE_CHILD_POLICIES(_) | C::MAX_COMPOSITE_CHILD_POLICIES(_) => common::covered(&[
        golden_min_max_composite_child_policies,
        golden_min_max_composite_child_policies_read_before_activation,
    ]),
    C::invertedPolicyId(_) => common::covered(&[golden_inverted_policy_id_reads_before_activation]),
};
