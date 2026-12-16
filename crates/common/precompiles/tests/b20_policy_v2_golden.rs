//! Golden tests pinning Policy Registry **V2** behavior of the B-20 precompile.
//! See `common` for storage features and how to refresh intentional changes.

use IPolicyRegistry::IPolicyRegistryCalls as C;
use alloy_primitives::{B256, Bytes, b256};
use alloy_sol_types::SolCall;
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{IPolicyRegistry, PolicyVersion, PolicyVersions};

mod common;
use common::{
    ADMIN,
    policy::{ALLOWLIST_ID, Suite, V1_ROOTS},
};

const ROOT_CREATE_COMPOSITE_UNION: B256 =
    b256!("f76b88e4cd8e2379cd8fe082a8530e187eca346599b679abb5038aaf62d048ee");
const ROOT_UPDATE_COMPOSITE: B256 =
    b256!("fa1912098beb387418d4c28bf4d9cc499f0f2cf8a623e6d57a768bcf062c9094");

const SUITE: Suite = Suite { upgrade: BaseUpgrade::Cobalt, roots: V1_ROOTS };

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
}

// invertedPolicyId (V3 ABI; unknown to V2)

#[test]
fn golden_inverted_policy_id_selector_unknown_in_v2() {
    let mut storage = SUITE.fresh();
    let calldata = IPolicyRegistry::invertedPolicyIdCall { policyId: ALLOWLIST_ID }.abi_encode();

    let (reverted, revert_data) = SUITE.call_policy(&mut storage, ADMIN, calldata);

    assert!(reverted, "invertedPolicyId is a V3 selector and must revert on V2");
    assert_eq!(
        revert_data,
        Bytes::from(IPolicyRegistry::invertedPolicyIdCall::SELECTOR.as_ref()),
        "unknown-selector revert data is the 4-byte selector, not a typed error",
    );
}

const _: fn(C) = |call| {
    match call {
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
        C::updateComposite(_) => common::covered(&[
            golden_update_composite,
            golden_update_composite_reverts_unauthorized,
        ]),
        C::compositePolicyChildIds(_) => common::covered(&[
            golden_composite_policy_child_ids,
            golden_composite_policy_child_ids_empty_for_non_composites,
            golden_composite_policy_child_ids_reads_before_activation,
        ]),
        C::MIN_COMPOSITE_CHILD_POLICIES(_) | C::MAX_COMPOSITE_CHILD_POLICIES(_) => {
            common::covered(&[
                golden_min_max_composite_child_policies,
                golden_min_max_composite_child_policies_read_before_activation,
            ])
        }
        // V3 ABI; unknown to V2.
        C::invertedPolicyId(_) => {
            common::covered(&[golden_inverted_policy_id_selector_unknown_in_v2])
        }
    }
};
