//! Golden tests pinning Stablecoin **V3** behavior of the B-20 precompile.
//! V3 activates at Denim and enforces `TRANSFER_EXECUTOR_POLICY` on every transfer path; the
//! rest carries V2 forward.
//! See the crate docs for storage features and how to refresh intentional changes.

use IB20Stablecoin::IB20StablecoinCalls as SC;
use alloy_primitives::{B256, b256};
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    IB20Stablecoin, StablecoinVersion, StablecoinVersions as TokenVersions,
};

use crate::{
    stablecoin::StablecoinVariant,
    token::{Roots, Suite},
};

const ROOT_SEIZE: B256 = b256!("9314f58649ea21b77a277a7ac8a0cd455286315bd0454fd7ec1a03ab306354d1");

/// Stablecoin V3 storage roots at Denim. After an intentional change, refresh them with
/// `BLESS_GOLDEN=1 cargo test -p base-common-precompiles --features test-utils --test
/// b20_token_golden stablecoin_v3 -- --nocapture` and review the printed `GOLDEN_ROOT` values.
const ROOTS: Roots = Roots {
    approve: b256!("c53db8b6c550d1dd55943584f5e0beaaac8553368beeb3c56243498d6fb1cbe7"),
    burn: b256!("dbafa7df680e7c0f9314a08d133d92467c39e90d3000f020f6a0887f69dceaaa"),
    burn_blocked: b256!("8c0903882ce06f44f39f712095e04fe4043dee99ff9a0ea7dd4d29f59bdb92dc"),
    burn_with_memo: b256!("8e498187967c8c4a9b44731b97cff8371df4fe878b21d87c79d53663dff9a574"),
    fresh: b256!("bf580eac849e894561daeeecac9e412373430ad50b65434c0dca29025b00fdd7"),
    grant_default_admin: b256!("0b14e2c61be5bd28090aeaa21c1dcade5f8ce590daf9ed548ae41ad0f35cc8aa"),
    grant_idempotent: b256!("0899e7aa92d9ada391e535276cc089dc8f3a231511284ec623e22d00e05b4b3c"),
    grant_role: b256!("4fef96b846b5c7ea29959887578d2df0b55cfe9609f4e84c8f0d126bf40e3489"),
    mint_priv: b256!("e3ff114e985b47774ef4291604546e2ebd1f0d208b3e58dd054232767760ffaf"),
    mint_unpriv: b256!("e6764fa78f04eb3cc3f64658600a11353e6d8a7822f6219fb5f7817eb4349c28"),
    mint_with_memo: b256!("b573c425885d631f1dc025c72190dca8af773bd08ea08a1201f500efbad07dc9"),
    pause: b256!("bd750dfb76762b748ead6ec237eac189bda7ff7d2ef3e315b9c65003c5d6ed6d"),
    permit: b256!("24182d9464353e2ab9200272dd2ec1efe319e0bf29998e4d65e04a75b66ffd34"),
    renounce_last_admin: b256!("9ebc86ddc23454c7fa99cc88d8e1d1c546d11aa3740906178e3258d488c561dc"),
    renounce_role: b256!("b5e95421f5739bda693e190082faa6f91fd880356efea89fcf72793eb70714fd"),
    revoke_role: b256!("b60badc66c4ae9e16a4e3d9cd2e44af737b2d48035533c8162afbf4aa4965b80"),
    set_role_admin: b256!("e3da1c91ceb11ba3b0384052609b85c946ba9cd2832ab857ff154dad0130b1fc"),
    transfer_from_finite: b256!("2924377d5e2d504195dfd71a19563ba6a390af8fe58e2a1950aa8baed03703c5"),
    transfer_from_infinite: b256!(
        "2ad40ca237386a1e6fb2ca314b7eba660d58b8f97724c385c42c2eb9676713a7"
    ),
    transfer_from_with_memo: b256!(
        "96bcdc5001debd10e63f42a4dfe0430eb05ac44ac80390aa4b3e42f2e364577c"
    ),
    transfer_priv: b256!("0ee1464bf7b842fec4fca6802f1fb3397087a99171c3da757d8aafa27322eda1"),
    transfer_unpriv: b256!("94535be95a5043e812a723a89d80632b6455091c93049601afc5ead6b3237a65"),
    transfer_with_memo: b256!("9424567f766f42badffca4e54588a67091a583400c9bdb881bc74d9df81f6428"),
    unpause: b256!("46c5e87f7aa51dab8813d94294dfc2586f4d6ec6444f3c3180e4023297f95074"),
    update_contract_uri: b256!("dcb77fabcbb0ef4c32ccb66e79f8d9b6ff6c12215acba7fb790d6a40add7bf03"),
    update_name: b256!("b03cee01b5a69496527aab9a87371b6e32048271d1a37d9f4a85275decbf4f00"),
    update_policy: b256!("e5bbb9b1b1bda4eb1fb180508c911c51f45162554bd36bfac773ee45ad32ba02"),
    update_supply_cap: b256!("db5b9601b07844e2a2b0f65c77b923e61b4760ae12193fd18157743587190797"),
    update_symbol: b256!("b13fcaa2a3805825974cb5ccf27a7c78ac28794c3797ebbff1f0ce75bb36755a"),
};

/// Stablecoin V3 storage-access footprints `(sload, sstore, keccak256)` at Denim.
const GAS_FOOTPRINTS: &[(&str, (u64, u64, u64))] = &[
    ("transfer", (3, 2, 0)),
    ("transfer_from", (4, 3, 0)),
    ("approve", (0, 1, 0)),
    ("mint", (5, 2, 0)),
    ("burn", (4, 2, 0)),
    ("burn_blocked", (4, 2, 0)),
    ("seize", (6, 2, 0)),
    ("pause", (1, 1, 0)),
    ("unpause", (1, 1, 0)),
    ("update_supply_cap", (2, 1, 0)),
    ("update_name", (1, 1, 0)),
    ("update_symbol", (1, 1, 0)),
    ("update_contract_uri", (1, 1, 0)),
    ("grant_role", (1, 1, 0)),
    ("revoke_role", (1, 1, 0)),
    ("set_role_admin", (1, 1, 0)),
    ("update_policy", (2, 1, 0)),
    ("transfer_with_memo", (3, 2, 0)),
    ("transfer_from_with_memo", (4, 3, 0)),
    ("mint_with_memo", (5, 2, 0)),
    ("burn_with_memo", (4, 2, 0)),
    ("renounce_role", (1, 1, 0)),
    ("renounce_last_admin", (4, 2, 0)),
    ("permit", (3, 2, 5)),
];

const SUITE: Suite<StablecoinVariant> = Suite {
    upgrade: BaseUpgrade::Denim,
    variant: StablecoinVariant,
    name: "Base Dollar",
    symbol: "bUSD",
    roots: ROOTS,
};

crate::coverage::token_v3!();

#[test]
fn golden_transfer_privileged() {
    SUITE.golden_transfer_privileged();
}

#[test]
fn golden_transfer_unprivileged_allowed() {
    SUITE.golden_transfer_unprivileged_allowed();
}

#[test]
fn golden_transfer_unprivileged_blocked_sender_reverts() {
    SUITE.golden_transfer_unprivileged_blocked_sender_reverts();
}

#[test]
fn golden_transfer_reverts_zero_receiver() {
    SUITE.golden_transfer_reverts_zero_receiver();
}

#[test]
fn golden_transfer_reverts_insufficient_balance() {
    SUITE.golden_transfer_reverts_insufficient_balance();
}

#[test]
fn golden_transfer_reverts_when_paused() {
    SUITE.golden_transfer_reverts_when_paused();
}

#[test]
fn golden_transfer_from_finite_allowance_decrements() {
    SUITE.golden_transfer_from_finite_allowance_decrements();
}

#[test]
fn golden_transfer_from_infinite_allowance_not_decremented() {
    SUITE.golden_transfer_from_infinite_allowance_not_decremented();
}

#[test]
fn golden_transfer_from_reverts_insufficient_allowance() {
    SUITE.golden_transfer_from_reverts_insufficient_allowance();
}

#[test]
fn golden_transfer_from_unprivileged_enforces_executor_policy() {
    SUITE.golden_transfer_from_unprivileged_enforces_executor_policy();
}

#[test]
fn golden_approve_sets_allowance_and_emits() {
    SUITE.golden_approve_sets_allowance_and_emits();
}

#[test]
fn golden_approve_reverts_zero_spender() {
    SUITE.golden_approve_reverts_zero_spender();
}

#[test]
fn golden_mint_privileged_still_enforces_receiver_policy() {
    SUITE.golden_mint_privileged_still_enforces_receiver_policy();
}

#[test]
fn golden_mint_unprivileged_requires_role_and_policy() {
    SUITE.golden_mint_unprivileged_requires_role_and_policy();
}

#[test]
fn golden_mint_reverts_over_supply_cap() {
    SUITE.golden_mint_reverts_over_supply_cap();
}

#[test]
fn golden_burn_requires_role_then_reduces_supply() {
    SUITE.golden_burn_requires_role_then_reduces_supply();
}

#[test]
fn golden_burn_blocked_destroys_from_blocked_account() {
    SUITE.golden_burn_blocked_destroys_from_blocked_account();
}

#[test]
fn golden_burn_blocked_reverts_when_not_blocked() {
    SUITE.golden_burn_blocked_reverts_when_not_blocked();
}

#[test]
fn golden_pause_sets_feature_bit() {
    SUITE.golden_pause_sets_feature_bit();
}

#[test]
fn golden_unpause_clears_feature_bit() {
    SUITE.golden_unpause_clears_feature_bit();
}

#[test]
fn golden_pause_reverts_empty_feature_set() {
    SUITE.golden_pause_reverts_empty_feature_set();
}

#[test]
fn golden_pause_unprivileged_requires_role() {
    SUITE.golden_pause_unprivileged_requires_role();
}

#[test]
fn golden_update_supply_cap() {
    SUITE.golden_update_supply_cap();
}

#[test]
fn golden_update_supply_cap_reverts_below_supply() {
    SUITE.golden_update_supply_cap_reverts_below_supply();
}

#[test]
fn golden_update_name_emits_name_and_domain_changed() {
    SUITE.golden_update_name_emits_name_and_domain_changed();
}

#[test]
fn golden_update_symbol() {
    SUITE.golden_update_symbol();
}

#[test]
fn golden_update_contract_uri() {
    SUITE.golden_update_contract_uri();
}

#[test]
fn golden_grant_role() {
    SUITE.golden_grant_role();
}

#[test]
fn golden_revoke_role() {
    SUITE.golden_revoke_role();
}

#[test]
fn golden_revoke_last_admin_rejected() {
    SUITE.golden_revoke_last_admin_rejected();
}

#[test]
fn golden_renounce_role() {
    SUITE.golden_renounce_role();
}

#[test]
fn golden_renounce_role_bad_confirmation() {
    SUITE.golden_renounce_role_bad_confirmation();
}

#[test]
fn golden_renounce_last_admin() {
    SUITE.golden_renounce_last_admin();
}

#[test]
fn golden_renounce_last_admin_reverts_when_not_sole() {
    SUITE.golden_renounce_last_admin_reverts_when_not_sole();
}

#[test]
fn golden_set_role_admin() {
    SUITE.golden_set_role_admin();
}

#[test]
fn golden_update_policy() {
    SUITE.golden_update_policy();
}

#[test]
fn golden_update_policy_reverts_missing_policy() {
    SUITE.golden_update_policy_reverts_missing_policy();
}

#[test]
fn golden_permit_sets_allowance_and_increments_nonce() {
    SUITE.golden_permit_sets_allowance_and_increments_nonce();
}

#[test]
fn golden_permit_reverts_when_expired() {
    SUITE.golden_permit_reverts_when_expired();
}

#[test]
fn golden_read_policy_id_and_unsupported_scope() {
    SUITE.golden_read_policy_id_and_unsupported_scope();
}

#[test]
fn golden_read_domain_separator() {
    SUITE.golden_read_domain_separator();
}

#[test]
fn golden_read_eip712_domain() {
    SUITE.golden_read_eip712_domain();
}

#[test]
fn golden_read_metadata_and_supply() {
    SUITE.golden_read_metadata_and_supply();
}

#[test]
fn golden_read_role_and_policy_constants() {
    SUITE.golden_read_role_and_policy_constants();
}

#[test]
fn dispatch_rejects_nonzero_value() {
    SUITE.dispatch_rejects_nonzero_value();
}

#[test]
fn dispatch_reverts_when_uninitialized() {
    SUITE.dispatch_reverts_when_uninitialized();
}

#[test]
fn golden_dispatch_no_observer_wrapper_reverts_uninitialized() {
    SUITE.golden_dispatch_no_observer_wrapper_reverts_uninitialized();
}

#[test]
fn golden_transfer_reverts_zero_sender() {
    SUITE.golden_transfer_reverts_zero_sender();
}

#[test]
fn golden_transfer_from_reverts_zero_receiver() {
    SUITE.golden_transfer_from_reverts_zero_receiver();
}

#[test]
fn golden_transfer_from_reverts_zero_sender() {
    SUITE.golden_transfer_from_reverts_zero_sender();
}

#[test]
fn golden_approve_reverts_zero_approver() {
    SUITE.golden_approve_reverts_zero_approver();
}

#[test]
fn golden_mint_reverts_zero_receiver() {
    SUITE.golden_mint_reverts_zero_receiver();
}

#[test]
fn golden_burn_reverts_insufficient_balance() {
    SUITE.golden_burn_reverts_insufficient_balance();
}

#[test]
fn golden_burn_blocked_unprivileged_requires_role() {
    SUITE.golden_burn_blocked_unprivileged_requires_role();
}

#[test]
fn golden_unpause_reverts_empty_feature_set() {
    SUITE.golden_unpause_reverts_empty_feature_set();
}

#[test]
fn golden_unpause_unprivileged_requires_role() {
    SUITE.golden_unpause_unprivileged_requires_role();
}

#[test]
fn golden_update_supply_cap_unprivileged_requires_role() {
    SUITE.golden_update_supply_cap_unprivileged_requires_role();
}

#[test]
fn golden_update_name_unprivileged_requires_role() {
    SUITE.golden_update_name_unprivileged_requires_role();
}

#[test]
fn golden_update_symbol_unprivileged_requires_role() {
    SUITE.golden_update_symbol_unprivileged_requires_role();
}

#[test]
fn golden_update_contract_uri_unprivileged_requires_role() {
    SUITE.golden_update_contract_uri_unprivileged_requires_role();
}

#[test]
fn golden_update_policy_unprivileged_requires_role() {
    SUITE.golden_update_policy_unprivileged_requires_role();
}

#[test]
fn golden_grant_role_unprivileged_no_admin_reverts() {
    SUITE.golden_grant_role_unprivileged_no_admin_reverts();
}

#[test]
fn golden_grant_role_unprivileged_non_admin_caller_reverts() {
    SUITE.golden_grant_role_unprivileged_non_admin_caller_reverts();
}

#[test]
fn golden_revoke_role_unprivileged_non_admin_caller_reverts() {
    SUITE.golden_revoke_role_unprivileged_non_admin_caller_reverts();
}

#[test]
fn golden_set_role_admin_unprivileged_non_admin_caller_reverts() {
    SUITE.golden_set_role_admin_unprivileged_non_admin_caller_reverts();
}

#[test]
fn golden_renounce_role_reverts_last_admin() {
    SUITE.golden_renounce_role_reverts_last_admin();
}

#[test]
fn golden_grant_default_admin_bumps_member_count() {
    SUITE.golden_grant_default_admin_bumps_member_count();
}

#[test]
fn golden_grant_role_idempotent_when_already_held() {
    SUITE.golden_grant_role_idempotent_when_already_held();
}

#[test]
fn golden_revoke_role_noop_when_not_held() {
    SUITE.golden_revoke_role_noop_when_not_held();
}
#[test]
fn golden_seize_reverts_missing_role() {
    SUITE.golden_seize_reverts_missing_role();
}

#[test]
fn golden_seize_reverts_zero_receiver() {
    SUITE.golden_seize_reverts_zero_receiver();
}

#[test]
fn golden_seize_reverts_account_not_seizable() {
    SUITE.golden_seize_reverts_account_not_seizable();
}

#[test]
fn golden_seize_reverts_insufficient_balance() {
    SUITE.golden_seize_reverts_insufficient_balance();
}

#[test]
fn golden_seize_reverts_when_paused() {
    SUITE.golden_seize_reverts_when_paused();
}

#[test]
fn golden_seize_enforces_receiver_policy() {
    SUITE.golden_seize_enforces_receiver_policy();
}

#[test]
fn golden_seize_privileged_still_enforces_role_and_seizable() {
    SUITE.golden_seize_privileged_still_enforces_role_and_seizable();
}

#[test]
fn golden_read_seize_role_and_policy_constants() {
    SUITE.golden_read_seize_role_and_policy_constants();
}

#[test]
fn golden_read_is_paused_and_paused_features_includes_seize() {
    SUITE.golden_read_is_paused_and_paused_features_includes_seize();
}

#[test]
fn golden_transfer_unprivileged_zero_receiver_storage_access() {
    SUITE.golden_transfer_unprivileged_zero_receiver_storage_access();
}
#[test]
fn golden_transfer_with_memo_emits_transfer_then_memo() {
    SUITE.golden_transfer_with_memo_emits_transfer_then_memo();
}

#[test]
fn golden_transfer_from_with_memo() {
    SUITE.golden_transfer_from_with_memo();
}

#[test]
fn golden_mint_with_memo() {
    SUITE.golden_mint_with_memo();
}

#[test]
fn golden_burn_with_memo() {
    SUITE.golden_burn_with_memo();
}
#[test]
fn golden_transfer_unprivileged_enforces_executor_policy() {
    SUITE.golden_transfer_unprivileged_enforces_executor_policy();
}

#[test]
fn golden_transfer_reverts_token_receiver() {
    SUITE.golden_transfer_reverts_token_receiver();
}

#[test]
fn golden_transfer_with_memo_unprivileged_enforces_executor_policy() {
    SUITE.golden_transfer_with_memo_unprivileged_enforces_executor_policy();
}

#[test]
fn golden_transfer_from_self_unprivileged_enforces_executor_policy() {
    SUITE.golden_transfer_from_self_unprivileged_enforces_executor_policy();
}

#[test]
fn golden_transfer_from_with_memo_self_unprivileged_enforces_executor_policy() {
    SUITE.golden_transfer_from_with_memo_self_unprivileged_enforces_executor_policy();
}

#[test]
fn golden_transfer_from_reverts_token_receiver_before_sender_validation() {
    SUITE.golden_transfer_from_reverts_token_receiver_before_sender_validation();
}

#[test]
fn golden_mint_reverts_token_receiver() {
    SUITE.golden_mint_reverts_token_receiver();
}

#[test]
fn golden_seize_reverts_token_receiver_before_sender_validation() {
    SUITE.golden_seize_reverts_token_receiver_before_sender_validation();
}

#[test]
fn golden_seize_recovers_a_balance_from_token_source() {
    SUITE.golden_seize_recovers_a_balance_from_token_source();
}
#[test]
fn golden_read_currency() {
    SUITE.golden_read_currency();
}
#[test]
fn golden_permit_charges_recovery_gas() {
    SUITE.golden_permit_charges_recovery_gas();
}

#[test]
fn golden_gas_footprints() {
    SUITE.golden_gas_footprints(GAS_FOOTPRINTS);
}

#[test]
fn golden_gas_footprint_memo_variants_add_no_storage_cost() {
    SUITE.golden_gas_footprint_memo_variants_add_no_storage_cost();
}

#[test]
fn golden_gas_footprint_seize_writes_no_more_than_transfer() {
    SUITE.golden_gas_footprint_seize_writes_no_more_than_transfer();
}
#[test]
fn golden_seize_moves_balance_emits_transfer_memo_seized() {
    SUITE.golden_seize_moves_balance_emits_transfer_memo_seized(ROOT_SEIZE);
}

// version resolver / dispatch envelope

#[test]
fn resolver_activates_v3_from_denim() {
    assert_eq!(TokenVersions::from_base_upgrade(BaseUpgrade::Denim), Some(StablecoinVersion::V3));
}

const _: fn(SC) = |ext| match ext {
    SC::currency(_) => crate::common::covered(&[golden_read_currency]),
};
