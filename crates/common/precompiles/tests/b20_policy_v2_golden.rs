//! Golden tests pinning Policy Registry **V2** behavior of the B-20 precompile.
//!
//! V2 is activated at Cobalt as a behavior-preserving copy of V1 (a scaffold seam for future
//! Cobalt-era changes). Its logic and storage layout are identical to V1, so this suite pins its
//! own roots to lock V2's behavior independently: a future edit that alters V2 must re-bless these
//! roots. These goldens run production Cobalt storage features (see below) while the V1 suite runs
//! Legacy, so a root matches V1's only when the op does not trigger Cobalt's dynamic tail cleanup;
//! ops that write shrinking dynamic values (e.g. allow/block membership vecs) can legitimately
//! diverge from V1's Legacy pin.
//!
//! Every op (policy creation, admin lifecycle, allow/block membership, and evaluation reads) is
//! driven through the real `PolicyRegistryStorage` entry (version-resolver-gated `dispatch`,
//! `BaseUpgrade::Cobalt` -> `PolicyVersion::V2`) over `HashMapStorageProvider` configured with
//! `StorageFeatures::Cobalt` (the production storage config at Cobalt).
//! Each case asserts:
//!   1. exact returned ABI bytes (or the typed revert),
//!   2. resulting registry state,
//!   3. emitted events, and
//!   4. a per-case keccak storage **hash** snapshot (the frozen-manifest baseline), scoped to the
//!      registry address so it is independent of activation-registry scaffolding.
//!
//! Write ops require the `PolicyRegistry` activation feature; `fresh()` activates it. Read ops
//! bypass activation. Custom policy IDs encode `(type << 56) | counter`, with the shared counter
//! starting at 2 (built-ins `ALWAYS_ALLOW` = 0 and `ALWAYS_BLOCK` consume 0 and 1).
//!
//! ## Blessing storage hashes
//! State-hash constants below are pinned. To (re)generate them after an intentional change, run:
//! `BLESS_GOLDEN=1 cargo test -p base-common-precompiles --features test-utils \
//!    --test b20_policy_v2_golden -- --nocapture` and copy the printed `GOLDEN_ROOT` values.

use IPolicyRegistry::{IPolicyRegistryCalls as C, PolicyType};
use alloy_primitives::{Address, B256, Bytes, LogData, U256, b256, keccak256};
use alloy_sol_types::{SolCall, SolError, SolEvent};
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    ActivationAdminConfig, ActivationFeature, ActivationRegistryStorage, IPolicyRegistry,
    PolicyRegistryStorage, PolicyVersion, PolicyVersions, UpgradeGatedStorageFeatures,
};
use base_precompile_storage::{HashMapStorageProvider, StorageCtx};

mod common;
use common::{
    ACTIVATION_ADMIN, ADMIN, ALICE, BOB, CHAIN_ID, bless_or_assert_gas, bless_or_assert_root,
};

// --- fixtures ---------------------------------------------------------------

const UPGRADE: BaseUpgrade = BaseUpgrade::Cobalt;

const ADMIN2: Address = Address::repeat_byte(0xA2);
const OUTSIDER: Address = Address::repeat_byte(0x0F);

/// First custom BLOCKLIST id in a fresh registry: `(0 << 56) | 2`.
const BLOCKLIST_ID: u64 = 2;
/// First custom ALLOWLIST id in a fresh registry: `(1 << 56) | 2`.
const ALLOWLIST_ID: u64 = (1u64 << 56) | 2;

// --- pinned storage hashes (bless with BLESS_GOLDEN=1; see module docs) --------
//
// V2 is a behavior- and layout-preserving copy of V1, so these track V1's roots — but pinned
// independently here: these goldens run `StorageFeatures::Cobalt` while the V1 suite runs Legacy,
// so an op that triggers Cobalt dynamic tail cleanup can diverge from its V1 pin. Re-blessing
// reflects the true Cobalt snapshot for each.

const ROOT_CREATE_BLOCKLIST: B256 =
    b256!("5ff0dab60b6daec34cbc6135f09097ddbbe31c6f662d4cdd9c6c4c7b5a589556");
const ROOT_CREATE_ALLOWLIST: B256 =
    b256!("d3897ed8f0dd86ed6a036e2c1386e43d3a54adfc3cf79a05bdd69fbabcdf402f");
const ROOT_CREATE_WITH_ACCOUNTS: B256 =
    b256!("5d5964977121364f0c16ef145e1edcafe296cfed6e5a932506cb10a35fa969c1");
const ROOT_CREATE_WITH_ACCOUNTS_BLOCKLIST: B256 =
    b256!("a7935cb41217a504a2ca9bd9517aebaaef9d54fe58f685bd569a590749f3d569");
const ROOT_UPDATE_ALLOWLIST: B256 =
    b256!("ae7e56989c3a1dab0b1de0b272dad0381a62414917d9fd82541f35764087748e");
const ROOT_UPDATE_ALLOWLIST_REMOVE: B256 =
    b256!("26874cf1f9e3b7a06e33cc25b500e0fe8fc03c084bb2d6eee390e6adb5cb879d");
const ROOT_UPDATE_BLOCKLIST: B256 =
    b256!("a7935cb41217a504a2ca9bd9517aebaaef9d54fe58f685bd569a590749f3d569");
const ROOT_STAGE_FINALIZE_ADMIN: B256 =
    b256!("8af193788c98e688ce3bb069b241f1fea51bd8dc6d9aa95995bcd956071a111d");
const ROOT_RENOUNCE_ADMIN: B256 =
    b256!("5d31ed7e17637df947521d71d43d5d9b93e75b070e6ffeee6e442ac9a2ce0e5b");
// Composite roots are V2-only (no V1 equivalent). Bless with BLESS_GOLDEN=1.
const ROOT_CREATE_COMPOSITE_UNION: B256 =
    b256!("f76b88e4cd8e2379cd8fe082a8530e187eca346599b679abb5038aaf62d048ee");
const ROOT_UPDATE_COMPOSITE: B256 =
    b256!("fa1912098beb387418d4c28bf4d9cc499f0f2cf8a623e6d57a768bcf062c9094");

// --- harness ----------------------------------------------------------------

include!("common/policy.rs");
include!("common/policy_v2_plus.rs");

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
    let mut storage = fresh();
    let calldata = IPolicyRegistry::invertedPolicyIdCall { policyId: ALLOWLIST_ID }.abi_encode();

    let (reverted, revert_data) = call_policy(&mut storage, ADMIN, calldata);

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
