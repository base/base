//! Exhaustive selector coverage for both V3 token variants.
use base_common_precompiles::IB20::IB20Calls as C;

use crate::common;

const _: fn(C) = |call| {
    match call {
        // ERC-20 core
        C::transfer(_) => common::covered(&[
            crate::golden_transfer_privileged,
            crate::golden_transfer_unprivileged_allowed,
            crate::golden_transfer_unprivileged_blocked_sender_reverts,
            crate::golden_transfer_unprivileged_enforces_executor_policy,
            crate::golden_transfer_reverts_zero_receiver,
            crate::golden_transfer_reverts_token_receiver,
            crate::golden_transfer_unprivileged_zero_receiver_storage_access,
            crate::golden_transfer_reverts_insufficient_balance,
            crate::golden_transfer_reverts_when_paused,
            crate::golden_transfer_reverts_zero_sender,
        ]),
        C::transferFrom(_) => common::covered(&[
            crate::golden_transfer_from_finite_allowance_decrements,
            crate::golden_transfer_from_infinite_allowance_not_decremented,
            crate::golden_transfer_from_reverts_insufficient_allowance,
            crate::golden_transfer_from_unprivileged_enforces_executor_policy,
            crate::golden_transfer_from_self_unprivileged_enforces_executor_policy,
            crate::golden_transfer_from_reverts_zero_receiver,
            crate::golden_transfer_from_reverts_token_receiver_before_sender_validation,
            crate::golden_transfer_from_reverts_zero_sender,
        ]),
        C::approve(_) => common::covered(&[
            crate::golden_approve_sets_allowance_and_emits,
            crate::golden_approve_reverts_zero_spender,
            crate::golden_approve_reverts_zero_approver,
        ]),
        C::transferWithMemo(_) => common::covered(&[
            crate::golden_transfer_with_memo_emits_transfer_then_memo,
            crate::golden_transfer_with_memo_unprivileged_enforces_executor_policy,
        ]),
        C::transferFromWithMemo(_) => common::covered(&[
            crate::golden_transfer_from_with_memo,
            crate::golden_transfer_from_with_memo_self_unprivileged_enforces_executor_policy,
        ]),

        // mint / burn
        C::mint(_) => common::covered(&[
            crate::golden_mint_privileged_still_enforces_receiver_policy,
            crate::golden_mint_unprivileged_requires_role_and_policy,
            crate::golden_mint_reverts_over_supply_cap,
            crate::golden_mint_reverts_zero_receiver,
            crate::golden_mint_reverts_token_receiver,
        ]),
        C::mintWithMemo(_) => common::covered(&[crate::golden_mint_with_memo]),
        C::burn(_) => common::covered(&[
            crate::golden_burn_requires_role_then_reduces_supply,
            crate::golden_burn_reverts_insufficient_balance,
        ]),
        C::burnWithMemo(_) => common::covered(&[crate::golden_burn_with_memo]),
        C::burnBlocked(_) => common::covered(&[
            crate::golden_burn_blocked_destroys_from_blocked_account,
            crate::golden_burn_blocked_reverts_when_not_blocked,
            crate::golden_burn_blocked_unprivileged_requires_role,
        ]),

        // seize (new at V2)
        C::seizeWithMemo(_) => common::covered(&[
            crate::golden_seize_moves_balance_emits_transfer_memo_seized,
            crate::golden_seize_reverts_missing_role,
            crate::golden_seize_reverts_zero_receiver,
            crate::golden_seize_reverts_token_receiver_before_sender_validation,
            crate::golden_seize_recovers_a_balance_from_token_source,
            crate::golden_seize_reverts_account_not_seizable,
            crate::golden_seize_reverts_insufficient_balance,
            crate::golden_seize_reverts_when_paused,
            crate::golden_seize_enforces_receiver_policy,
            crate::golden_seize_privileged_still_enforces_role_and_seizable,
        ]),
        C::SEIZE_ROLE(_) | C::SEIZE_EXEMPT_POLICY(_) | C::SEIZE_RECEIVER_POLICY(_) => {
            common::covered(&[crate::golden_read_seize_role_and_policy_constants])
        }

        // pause / config / roles / policy / permit
        C::pause(_) => common::covered(&[
            crate::golden_pause_sets_feature_bit,
            crate::golden_pause_reverts_empty_feature_set,
            crate::golden_pause_unprivileged_requires_role,
        ]),
        C::unpause(_) => common::covered(&[
            crate::golden_unpause_clears_feature_bit,
            crate::golden_unpause_reverts_empty_feature_set,
            crate::golden_unpause_unprivileged_requires_role,
        ]),
        C::updateSupplyCap(_) => common::covered(&[
            crate::golden_update_supply_cap,
            crate::golden_update_supply_cap_reverts_below_supply,
            crate::golden_update_supply_cap_unprivileged_requires_role,
        ]),
        C::updateName(_) => common::covered(&[
            crate::golden_update_name_emits_name_and_domain_changed,
            crate::golden_update_name_unprivileged_requires_role,
        ]),
        C::updateSymbol(_) => common::covered(&[
            crate::golden_update_symbol,
            crate::golden_update_symbol_unprivileged_requires_role,
        ]),
        C::updateContractURI(_) => common::covered(&[
            crate::golden_update_contract_uri,
            crate::golden_update_contract_uri_unprivileged_requires_role,
        ]),
        C::grantRole(_) => common::covered(&[
            crate::golden_grant_role,
            crate::golden_grant_role_unprivileged_no_admin_reverts,
            crate::golden_grant_role_unprivileged_non_admin_caller_reverts,
            crate::golden_grant_default_admin_bumps_member_count,
            crate::golden_grant_role_idempotent_when_already_held,
        ]),
        C::revokeRole(_) => common::covered(&[
            crate::golden_revoke_role,
            crate::golden_revoke_last_admin_rejected,
            crate::golden_revoke_role_unprivileged_non_admin_caller_reverts,
            crate::golden_revoke_role_noop_when_not_held,
        ]),
        C::renounceRole(_) => common::covered(&[
            crate::golden_renounce_role,
            crate::golden_renounce_role_bad_confirmation,
            crate::golden_renounce_role_reverts_last_admin,
        ]),
        C::renounceLastAdmin(_) => common::covered(&[
            crate::golden_renounce_last_admin,
            crate::golden_renounce_last_admin_reverts_when_not_sole,
        ]),
        C::setRoleAdmin(_) => common::covered(&[
            crate::golden_set_role_admin,
            crate::golden_set_role_admin_unprivileged_non_admin_caller_reverts,
        ]),
        C::updatePolicy(_) => common::covered(&[
            crate::golden_update_policy,
            crate::golden_update_policy_reverts_missing_policy,
            crate::golden_update_policy_unprivileged_requires_role,
        ]),
        C::permit(_) => common::covered(&[
            crate::golden_permit_sets_allowance_and_increments_nonce,
            crate::golden_permit_reverts_when_expired,
        ]),

        // computed reads
        C::isPaused(_) | C::pausedFeatures(_) => {
            common::covered(&[crate::golden_read_is_paused_and_paused_features_includes_seize])
        }
        C::policyId(_) => common::covered(&[crate::golden_read_policy_id_and_unsupported_scope]),
        C::DOMAIN_SEPARATOR(_) => common::covered(&[crate::golden_read_domain_separator]),
        C::eip712Domain(_) => common::covered(&[crate::golden_read_eip712_domain]),

        // direct reads
        C::name(_)
        | C::symbol(_)
        | C::decimals(_)
        | C::totalSupply(_)
        | C::balanceOf(_)
        | C::allowance(_)
        | C::supplyCap(_)
        | C::nonces(_)
        | C::contractURI(_)
        | C::hasRole(_)
        | C::getRoleAdmin(_) => common::covered(&[crate::golden_read_metadata_and_supply]),

        // role / policy-id constants
        C::DEFAULT_ADMIN_ROLE(_)
        | C::MINT_ROLE(_)
        | C::BURN_ROLE(_)
        | C::BURN_BLOCKED_ROLE(_)
        | C::PAUSE_ROLE(_)
        | C::UNPAUSE_ROLE(_)
        | C::METADATA_ROLE(_)
        | C::TRANSFER_SENDER_POLICY(_)
        | C::TRANSFER_RECEIVER_POLICY(_)
        | C::TRANSFER_EXECUTOR_POLICY(_)
        | C::MINT_RECEIVER_POLICY(_) => {
            common::covered(&[crate::golden_read_role_and_policy_constants])
        }
    }
};
