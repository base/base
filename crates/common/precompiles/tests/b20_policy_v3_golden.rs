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

use IPolicyRegistry::{IPolicyRegistryCalls as C, PolicyType};
use alloy_primitives::{Bytes, b256};
use alloy_sol_types::SolCall;
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    IPolicyRegistry, PolicyRegistryV3, PolicyVersion, PolicyVersions, UpgradeGatedStorageFeatures,
};
use base_precompile_storage::HashMapStorageProvider;

mod common;
use common::{
    ALICE, CHAIN_ID,
    policy::{ALLOWLIST_ID, CompositeRoots, OUTSIDER, Roots, Suite},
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
