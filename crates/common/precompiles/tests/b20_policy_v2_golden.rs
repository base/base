//! Golden tests pinning Policy Registry **V2** behavior of the B-20 precompile.
//!
//! `BaseUpgrade::Cobalt` resolves to `PolicyVersion::V2`, a behavior-preserving copy of V1 with
//! composite (UNION / INTERSECT) policies. This suite runs production Cobalt storage features while
//! the V1 suite runs Legacy, so it pins its own roots: an op that writes shrinking dynamic values
//! (such as allow/block membership vecs) can legitimately diverge from V1's Legacy pin.
//!
//! Write ops require the `PolicyRegistry` activation feature, which `SUITE.fresh()` activates.
//! Read ops bypass activation. Custom policy IDs encode `(type << 56) | counter`, with the shared
//! counter starting at 2. The invariants every shared case asserts live in `common::policy`.
//!
//! ## Blessing storage hashes
//! The roots in `SUITE` and below are pinned. To regenerate them after an intentional change, run:
//! `BLESS_GOLDEN=1 cargo test -p base-common-precompiles --features test-utils \
//!    --test b20_policy_v2_golden -- --nocapture` and copy the printed `GOLDEN_ROOT` values.

use IPolicyRegistry::IPolicyRegistryCalls as C;
use alloy_primitives::{Bytes, b256};
use alloy_sol_types::SolCall;
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{IPolicyRegistry, PolicyVersion, PolicyVersions};

mod common;
use common::{
    ADMIN,
    policy::{ALLOWLIST_ID, CompositeRoots, Roots, Suite},
};

const SUITE: Suite = Suite {
    upgrade: BaseUpgrade::Cobalt,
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
        composite: Some(CompositeRoots {
            create_composite_union: b256!(
                "f76b88e4cd8e2379cd8fe082a8530e187eca346599b679abb5038aaf62d048ee"
            ),
            update_composite: b256!(
                "fa1912098beb387418d4c28bf4d9cc499f0f2cf8a623e6d57a768bcf062c9094"
            ),
        }),
    },
};

policy_golden_tests!(shared, SUITE);
policy_golden_tests!(v2_plus, SUITE);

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
