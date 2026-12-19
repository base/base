//! Golden tests pinning Policy Registry **V1** behavior of the B-20 precompile.
//!
//! `BaseUpgrade::Beryl` resolves to `PolicyVersion::V1` and runs Legacy storage features. These
//! pins were authored against the shipped **v1.1.1** policy-registry implementation; the move to
//! the versioned precompile structure (BOP-420) preserves behavior and still satisfies every pin.
//!
//! Write ops require the `PolicyRegistry` activation feature, which `SUITE.fresh()` activates.
//! Read ops bypass activation. Custom policy IDs encode `(type << 56) | counter`, with the shared
//! counter starting at 2. The invariants every shared case asserts live in `common::policy`.
//!
//! ## Blessing storage hashes
//! The roots in `SUITE` and below are pinned. To regenerate them after an intentional change, run:
//! `BLESS_GOLDEN=1 cargo test -p base-common-precompiles --features test-utils \
//!    --test b20_policy_v1_golden -- --nocapture` and copy the printed `GOLDEN_ROOT` values.

use IPolicyRegistry::PolicyType;
use alloy_primitives::{Bytes, b256};
use alloy_sol_types::{SolCall, SolInterface};
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    IPolicyRegistry, IPolicyRegistryV1, PolicyRegistryStorage, PolicyVersion, PolicyVersions,
};

mod common;
use common::{
    ADMIN, ALICE, BOB,
    policy::{ALLOWLIST_ID, BLOCKLIST_ID, Roots, Suite},
};

const SUITE: Suite = Suite {
    upgrade: BaseUpgrade::Beryl,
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

// ============================================================================
// Version resolver
// ============================================================================

#[test]
fn resolver_maps_forks_to_versions() {
    assert_eq!(PolicyVersions::from_base_upgrade(BaseUpgrade::Azul), None);
    assert_eq!(PolicyVersions::from_base_upgrade(BaseUpgrade::Beryl), Some(PolicyVersion::V1));
    assert_eq!(PolicyVersions::from_base_upgrade(BaseUpgrade::Cobalt), Some(PolicyVersion::V2));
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
    // Malformed id (type byte > 1) is unauthorized, never reverts.
    assert!(!SUITE.is_authorized(&mut s, 2u64 << 56, ALICE));
}

// ============================================================================
// composite policies (V2 ABI; unknown to V1)
// ============================================================================

#[test]
fn golden_create_composite_selector_unknown_in_v1() {
    // Composite policies are a V2 feature. The ABI is shared, but V1 predates these selectors,
    // so it must keep reverting with UnknownFunctionSelector (raw 4-byte selector) — the old
    // behavior — rather than routing them.
    let mut storage = SUITE.fresh();
    let calldata = IPolicyRegistry::createCompositePolicyCall {
        admin: ADMIN,
        policyType: PolicyType::UNION,
        childPolicyIds: vec![BLOCKLIST_ID, ALLOWLIST_ID],
    }
    .abi_encode();

    let (reverted, revert_data) = SUITE.call_policy(&mut storage, ADMIN, calldata);

    assert!(reverted, "createCompositePolicy is a V2 selector and must revert on V1");
    assert_eq!(
        revert_data,
        Bytes::from(IPolicyRegistry::createCompositePolicyCall::SELECTOR.as_ref()),
        "unknown-selector revert data is the 4-byte selector, not a typed error",
    );
}

#[test]
fn golden_update_composite_selector_unknown_in_v1() {
    let mut storage = SUITE.fresh();
    let calldata = IPolicyRegistry::updateCompositeCall {
        policyId: BLOCKLIST_ID,
        childPolicyIds: vec![BLOCKLIST_ID, ALLOWLIST_ID],
    }
    .abi_encode();

    let (reverted, revert_data) = SUITE.call_policy(&mut storage, ADMIN, calldata);

    assert!(reverted, "updateComposite is a V2 selector and must revert on V1");
    assert_eq!(
        revert_data,
        Bytes::from(IPolicyRegistry::updateCompositeCall::SELECTOR.as_ref()),
        "unknown-selector revert data is the 4-byte selector, not a typed error",
    );
}

#[test]
fn golden_composite_child_ids_selector_unknown_in_v1() {
    // Views bypass the activation gate but NOT the wire gate: the selector is absent from the
    // frozen V1 surface, so Beryl must reject it as unknown rather than answering the read.
    let mut storage = SUITE.fresh();
    let calldata =
        IPolicyRegistry::compositePolicyChildIdsCall { policyId: BLOCKLIST_ID }.abi_encode();

    let (reverted, revert_data) = SUITE.call_policy(&mut storage, ADMIN, calldata);

    assert!(reverted, "compositePolicyChildIds is a V2 selector and must revert on V1");
    assert_eq!(
        revert_data,
        Bytes::from(IPolicyRegistry::compositePolicyChildIdsCall::SELECTOR.as_ref()),
        "unknown-selector revert data is the 4-byte selector, not a typed error",
    );
}

#[test]
fn golden_inverted_policy_id_selector_unknown_in_v1() {
    let mut storage = SUITE.fresh();
    let calldata = IPolicyRegistry::invertedPolicyIdCall { policyId: ALLOWLIST_ID }.abi_encode();

    let (reverted, revert_data) = SUITE.call_policy(&mut storage, ADMIN, calldata);

    assert!(reverted, "invertedPolicyId is a V3 selector and must revert on V1");
    assert_eq!(
        revert_data,
        Bytes::from(IPolicyRegistry::invertedPolicyIdCall::SELECTOR.as_ref()),
        "unknown-selector revert data is the 4-byte selector, not a typed error",
    );
}

#[test]
fn golden_min_max_composite_child_policies_selector_unknown_in_v1() {
    // MIN_COMPOSITE_CHILD_POLICIES/MAX_COMPOSITE_CHILD_POLICIES are V2-only getters — composite
    // policies do not exist at Beryl, so their selectors must stay unknown, same as the other
    // composite selectors above.
    let mut storage = SUITE.fresh();
    let min_calldata = IPolicyRegistry::MIN_COMPOSITE_CHILD_POLICIESCall {}.abi_encode();

    let (min_reverted, min_revert_data) = SUITE.call_policy(&mut storage, ADMIN, min_calldata);

    assert!(min_reverted, "MIN_COMPOSITE_CHILD_POLICIES is a V2 selector and must revert on V1");
    assert_eq!(
        min_revert_data,
        Bytes::from(IPolicyRegistry::MIN_COMPOSITE_CHILD_POLICIESCall::SELECTOR.as_ref()),
        "unknown-selector revert data is the 4-byte selector, not a typed error",
    );

    let max_calldata = IPolicyRegistry::MAX_COMPOSITE_CHILD_POLICIESCall {}.abi_encode();

    let (max_reverted, max_revert_data) = SUITE.call_policy(&mut storage, ADMIN, max_calldata);

    assert!(max_reverted, "MAX_COMPOSITE_CHILD_POLICIES is a V2 selector and must revert on V1");
    assert_eq!(
        max_revert_data,
        Bytes::from(IPolicyRegistry::MAX_COMPOSITE_CHILD_POLICIESCall::SELECTOR.as_ref()),
        "unknown-selector revert data is the 4-byte selector, not a typed error",
    );
}

fn frozen_v1_abi_decode_failure(calldata: &[u8]) -> Bytes {
    let selector = calldata.first_chunk::<4>().copied().expect("calldata must carry a selector");
    let Err(error) = IPolicyRegistryV1::IPolicyRegistryCalls::abi_decode_validate(calldata) else {
        panic!("pre-Cobalt PolicyType must reject composite discriminants");
    };

    let mut bytes = selector.to_vec();
    bytes.extend_from_slice(error.to_string().as_bytes());
    bytes.into()
}

fn expected_v1_decode_error(signature: &str, discriminant: u8, args_hex: &str) -> String {
    format!("type check failed for {signature:?} with data: {args_hex}{discriminant:064x}")
}

/// ABI-encoded `admin` word shared by both create calls, using [`ADMIN`].
const ADMIN_WORD: &str = "000000000000000000000000adadadadadadadadadadadadadadadadadadadad";

#[test]
fn golden_create_policy_composite_type_is_abi_decode_failure_in_v1() {
    for policy_type in [PolicyType::UNION, PolicyType::INTERSECT] {
        let calldata = IPolicyRegistry::createPolicyCall { admin: ADMIN, policyType: policy_type }
            .abi_encode();

        let mut s = SUITE.fresh();
        let (rev, bytes) = SUITE.call_policy(&mut s, ADMIN, calldata.clone());

        assert!(rev);
        assert_eq!(
            bytes,
            frozen_v1_abi_decode_failure(&calldata),
            "createPolicy with PolicyType discriminant {} must still fail ABI decoding under V1",
            policy_type as u8
        );
        assert_eq!(
            String::from_utf8(bytes[4..].to_vec()).unwrap(),
            expected_v1_decode_error("(address,uint8)", policy_type as u8, ADMIN_WORD),
        );
        assert_eq!(bytes[..4], IPolicyRegistry::createPolicyCall::SELECTOR);
    }
}

#[test]
fn golden_create_policy_with_accounts_composite_type_is_abi_decode_failure_in_v1() {
    for policy_type in [PolicyType::UNION, PolicyType::INTERSECT] {
        let calldata = IPolicyRegistry::createPolicyWithAccountsCall {
            admin: ADMIN,
            policyType: policy_type,
            accounts: vec![ALICE, BOB],
        }
        .abi_encode();

        let mut s = SUITE.fresh();
        let (rev, bytes) = SUITE.call_policy(&mut s, ADMIN, calldata.clone());

        assert!(rev);
        assert_eq!(
            bytes,
            frozen_v1_abi_decode_failure(&calldata),
            "createPolicyWithAccounts with PolicyType discriminant {} must still fail ABI decoding \
             under V1",
            policy_type as u8
        );
        // head offset, admin, [discriminant], accounts offset, len, ALICE, BOB
        let args_hex = format!(
            "{:064x}{ADMIN_WORD}",
            0x20, // outer 1-tuple indirection: the inner tuple is dynamic
        );
        let tail_hex = format!(
            "{:064x}{:064x}{:064x}{:064x}",
            0x60, // accounts offset, past the 3-word inner head
            2,    // accounts.len()
            alloy_primitives::U256::from_be_slice(ALICE.as_slice()),
            alloy_primitives::U256::from_be_slice(BOB.as_slice()),
        );
        assert_eq!(
            String::from_utf8(bytes[4..].to_vec()).unwrap(),
            format!(
                "{}{tail_hex}",
                expected_v1_decode_error("(address,uint8,address[])", policy_type as u8, &args_hex)
            ),
        );
        assert_eq!(bytes[..4], IPolicyRegistry::createPolicyWithAccountsCall::SELECTOR);
    }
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
fn v1_op_coverage_checklist(call: IPolicyRegistry::IPolicyRegistryCalls) {
    use IPolicyRegistry::IPolicyRegistryCalls as C;

    fn covered(_goldens: &[fn()]) {}

    match call {
        C::createPolicy(_) => covered(&[
            golden_create_blocklist,
            golden_create_allowlist,
            golden_create_reverts_zero_admin,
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
        // V2 ABI; unknown to V1. Goldens pin the UnknownFunctionSelector (old error) behavior.
        C::createCompositePolicy(_) => covered(&[golden_create_composite_selector_unknown_in_v1]),
        C::updateComposite(_) => covered(&[golden_update_composite_selector_unknown_in_v1]),
        C::compositePolicyChildIds(_) => {
            covered(&[golden_composite_child_ids_selector_unknown_in_v1])
        }
        C::MIN_COMPOSITE_CHILD_POLICIES(_) | C::MAX_COMPOSITE_CHILD_POLICIES(_) => {
            covered(&[golden_min_max_composite_child_policies_selector_unknown_in_v1])
        }
        // V3 ABI; unknown to V1.
        C::invertedPolicyId(_) => covered(&[golden_inverted_policy_id_selector_unknown_in_v1]),
    }
}
