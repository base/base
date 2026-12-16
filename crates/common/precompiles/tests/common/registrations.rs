//! Register the same named tests in every binary that exercises a given feature.
//! Only the shims expand at the call site. The bodies are ordinary typed suite methods.

/// Bind a case group or a list of methods with optional variant-specific pins to a suite.
#[macro_export]
macro_rules! golden_tests {
    ($suite:expr; $($case:ident $(($pin:expr))?),+ $(,)?) => {
        $(
            #[test]
            fn $case() {
                $suite.$case($($pin)?);
            }
        )+
    };
    (token, $suite:expr) => {
        $crate::golden_tests!($suite;
            golden_transfer_privileged,
            golden_transfer_unprivileged_allowed,
            golden_transfer_unprivileged_blocked_sender_reverts,
            golden_transfer_reverts_zero_receiver,
            golden_transfer_reverts_insufficient_balance,
            golden_transfer_reverts_when_paused,
            golden_transfer_from_finite_allowance_decrements,
            golden_transfer_from_infinite_allowance_not_decremented,
            golden_transfer_from_reverts_insufficient_allowance,
            golden_transfer_from_unprivileged_enforces_executor_policy,
            golden_approve_sets_allowance_and_emits,
            golden_approve_reverts_zero_spender,
            golden_mint_privileged_still_enforces_receiver_policy,
            golden_mint_unprivileged_requires_role_and_policy,
            golden_mint_reverts_over_supply_cap,
            golden_burn_requires_role_then_reduces_supply,
            golden_burn_blocked_destroys_from_blocked_account,
            golden_burn_blocked_reverts_when_not_blocked,
            golden_pause_sets_feature_bit,
            golden_unpause_clears_feature_bit,
            golden_pause_reverts_empty_feature_set,
            golden_pause_unprivileged_requires_role,
            golden_update_supply_cap,
            golden_update_supply_cap_reverts_below_supply,
            golden_update_name_emits_name_and_domain_changed,
            golden_update_symbol,
            golden_update_contract_uri,
            golden_grant_role,
            golden_revoke_role,
            golden_revoke_last_admin_rejected,
            golden_renounce_role,
            golden_renounce_role_bad_confirmation,
            golden_renounce_last_admin,
            golden_renounce_last_admin_reverts_when_not_sole,
            golden_set_role_admin,
            golden_update_policy,
            golden_update_policy_reverts_missing_policy,
            golden_permit_sets_allowance_and_increments_nonce,
            golden_permit_reverts_when_expired,
            golden_read_policy_id_and_unsupported_scope,
            golden_read_domain_separator,
            golden_read_eip712_domain,
            golden_read_metadata_and_supply,
            golden_read_role_and_policy_constants,
            dispatch_rejects_nonzero_value,
            dispatch_reverts_when_uninitialized,
            golden_dispatch_no_observer_wrapper_reverts_uninitialized,
            golden_transfer_reverts_zero_sender,
            golden_transfer_from_reverts_zero_receiver,
            golden_transfer_from_reverts_zero_sender,
            golden_approve_reverts_zero_approver,
            golden_mint_reverts_zero_receiver,
            golden_burn_reverts_insufficient_balance,
            golden_burn_blocked_unprivileged_requires_role,
            golden_unpause_reverts_empty_feature_set,
            golden_unpause_unprivileged_requires_role,
            golden_update_supply_cap_unprivileged_requires_role,
            golden_update_name_unprivileged_requires_role,
            golden_update_symbol_unprivileged_requires_role,
            golden_update_contract_uri_unprivileged_requires_role,
            golden_update_policy_unprivileged_requires_role,
            golden_grant_role_unprivileged_no_admin_reverts,
            golden_grant_role_unprivileged_non_admin_caller_reverts,
            golden_revoke_role_unprivileged_non_admin_caller_reverts,
            golden_set_role_admin_unprivileged_non_admin_caller_reverts,
            golden_renounce_role_reverts_last_admin,
            golden_grant_default_admin_bumps_member_count,
            golden_grant_role_idempotent_when_already_held,
            golden_revoke_role_noop_when_not_held,
        );
    };
    (memo, $suite:expr) => {
        $crate::golden_tests!($suite;
            golden_transfer_with_memo_emits_transfer_then_memo,
            golden_transfer_from_with_memo,
            golden_mint_with_memo,
            golden_burn_with_memo,
        );
    };
    (token_v1, $suite:expr) => {
        $crate::golden_tests!($suite;
            golden_seize_selectors_unknown_at_v1,
            golden_update_policy_rejects_seize_scopes_at_v1,
            golden_policy_id_rejects_seize_scopes_at_v1,
            golden_seize_pause_feature_unknown_at_v1,
            golden_permit_charges_no_recovery_gas,
            golden_read_is_paused_and_paused_features,
            dispatch_reverts_before_beryl,
            golden_inner_reverts_before_beryl,
        );
    };
    (token_v2_plus, $suite:expr) => {
        $crate::golden_tests!($suite;
            golden_seize_reverts_missing_role,
            golden_seize_reverts_zero_receiver,
            golden_seize_reverts_account_not_seizable,
            golden_seize_reverts_insufficient_balance,
            golden_seize_reverts_when_paused,
            golden_seize_enforces_receiver_policy,
            golden_seize_privileged_still_enforces_role_and_seizable,
            golden_read_seize_role_and_policy_constants,
            golden_read_is_paused_and_paused_features_includes_seize,
            golden_transfer_unprivileged_zero_receiver_storage_access,
        );
    };
    (token_v3, $suite:expr) => {
        $crate::golden_tests!($suite;
            golden_transfer_unprivileged_enforces_executor_policy,
            golden_transfer_reverts_token_receiver,
            golden_transfer_with_memo_unprivileged_enforces_executor_policy,
            golden_transfer_from_self_unprivileged_enforces_executor_policy,
            golden_transfer_from_with_memo_self_unprivileged_enforces_executor_policy,
            golden_transfer_from_reverts_token_receiver_before_sender_validation,
            golden_mint_reverts_token_receiver,
            golden_seize_reverts_token_receiver_before_sender_validation,
            golden_seize_recovers_a_balance_from_token_source,
        );
    };
    (asset, $suite:expr) => {
        $crate::golden_tests!($suite;
            golden_read_operator_role_and_wad,
            golden_fresh_multiplier_slot_is_physical_zero,
            golden_update_multiplier_reverts_zero,
            golden_batch_mint_reverts_length_mismatch,
            golden_batch_mint_reverts_empty,
            golden_batch_mint_reverts_when_paused,
            golden_batch_mint_unprivileged_requires_role,
            golden_update_extra_metadata_reverts_empty_key,
            golden_update_extra_metadata_unprivileged_requires_role,
        );
    };
    (asset_v2_plus, $suite:expr) => {
        $crate::golden_tests!($suite;
            golden_seize_reverts_zero_from,
            golden_permit_charges_recovery_gas,
        );
    };
    (stablecoin, $suite:expr) => {
        $crate::golden_tests!($suite;
            golden_read_currency,
        );
    };
    (stablecoin_v2_plus, $suite:expr) => {
        $crate::golden_tests!($suite;
            golden_permit_charges_recovery_gas,
            golden_gas_footprints,
            golden_gas_footprint_memo_variants_add_no_storage_cost,
            golden_gas_footprint_seize_writes_no_more_than_transfer,
        );
    };
}
