//! Compile each exhaustive match where its named golden tests are registered.

/// Exhaustive ABI matches in anonymous constants reference real tests through this signature.
/// Adding a selector or removing a referenced test then fails at compile time.
pub(crate) fn covered(_goldens: &[fn()]) {}

/// Check the Cobalt token selectors against the invoking module’s tests.
macro_rules! token_v2 {
    () => {
        const _: fn(base_common_precompiles::IB20::IB20Calls) = |call| {
            use base_common_precompiles::IB20::IB20Calls as C;
            match call {
                // ERC-20 core
                C::transfer(_) => $crate::coverage::covered(&[
                    golden_transfer_privileged,
                    golden_transfer_unprivileged_allowed,
                    golden_transfer_unprivileged_blocked_sender_reverts,
                    golden_transfer_reverts_zero_receiver,
                    golden_transfer_unprivileged_zero_receiver_storage_access,
                    golden_transfer_reverts_insufficient_balance,
                    golden_transfer_reverts_when_paused,
                    golden_transfer_reverts_zero_sender,
                ]),
                C::transferFrom(_) => $crate::coverage::covered(&[
                    golden_transfer_from_finite_allowance_decrements,
                    golden_transfer_from_infinite_allowance_not_decremented,
                    golden_transfer_from_reverts_insufficient_allowance,
                    golden_transfer_from_unprivileged_enforces_executor_policy,
                    golden_transfer_from_reverts_zero_receiver,
                    golden_transfer_from_reverts_zero_sender,
                ]),
                C::approve(_) => $crate::coverage::covered(&[
                    golden_approve_sets_allowance_and_emits,
                    golden_approve_reverts_zero_spender,
                    golden_approve_reverts_zero_approver,
                ]),
                C::transferWithMemo(_) => {
                    $crate::coverage::covered(&[golden_transfer_with_memo_emits_transfer_then_memo])
                }
                C::transferFromWithMemo(_) => {
                    $crate::coverage::covered(&[golden_transfer_from_with_memo])
                }

                // mint / burn
                C::mint(_) => $crate::coverage::covered(&[
                    golden_mint_privileged_still_enforces_receiver_policy,
                    golden_mint_unprivileged_requires_role_and_policy,
                    golden_mint_reverts_over_supply_cap,
                    golden_mint_reverts_zero_receiver,
                ]),
                C::mintWithMemo(_) => $crate::coverage::covered(&[golden_mint_with_memo]),
                C::burn(_) => $crate::coverage::covered(&[
                    golden_burn_requires_role_then_reduces_supply,
                    golden_burn_reverts_insufficient_balance,
                ]),
                C::burnWithMemo(_) => $crate::coverage::covered(&[golden_burn_with_memo]),
                C::burnBlocked(_) => $crate::coverage::covered(&[
                    golden_burn_blocked_destroys_from_blocked_account,
                    golden_burn_blocked_reverts_when_not_blocked,
                    golden_burn_blocked_unprivileged_requires_role,
                ]),

                // seize (new at V2)
                C::seizeWithMemo(_) => $crate::coverage::covered(&[
                    golden_seize_moves_balance_emits_transfer_memo_seized,
                    golden_seize_reverts_missing_role,
                    golden_seize_reverts_zero_receiver,
                    golden_seize_reverts_account_not_seizable,
                    golden_seize_reverts_insufficient_balance,
                    golden_seize_reverts_when_paused,
                    golden_seize_enforces_receiver_policy,
                    golden_seize_privileged_still_enforces_role_and_seizable,
                ]),
                C::SEIZE_ROLE(_) | C::SEIZE_EXEMPT_POLICY(_) | C::SEIZE_RECEIVER_POLICY(_) => {
                    $crate::coverage::covered(&[golden_read_seize_role_and_policy_constants])
                }

                // pause / config / roles / policy / permit
                C::pause(_) => $crate::coverage::covered(&[
                    golden_pause_sets_feature_bit,
                    golden_pause_reverts_empty_feature_set,
                    golden_pause_unprivileged_requires_role,
                ]),
                C::unpause(_) => $crate::coverage::covered(&[
                    golden_unpause_clears_feature_bit,
                    golden_unpause_reverts_empty_feature_set,
                    golden_unpause_unprivileged_requires_role,
                ]),
                C::updateSupplyCap(_) => $crate::coverage::covered(&[
                    golden_update_supply_cap,
                    golden_update_supply_cap_reverts_below_supply,
                    golden_update_supply_cap_unprivileged_requires_role,
                ]),
                C::updateName(_) => $crate::coverage::covered(&[
                    golden_update_name_emits_name_and_domain_changed,
                    golden_update_name_unprivileged_requires_role,
                ]),
                C::updateSymbol(_) => $crate::coverage::covered(&[
                    golden_update_symbol,
                    golden_update_symbol_unprivileged_requires_role,
                ]),
                C::updateContractURI(_) => $crate::coverage::covered(&[
                    golden_update_contract_uri,
                    golden_update_contract_uri_unprivileged_requires_role,
                ]),
                C::grantRole(_) => $crate::coverage::covered(&[
                    golden_grant_role,
                    golden_grant_role_unprivileged_no_admin_reverts,
                    golden_grant_role_unprivileged_non_admin_caller_reverts,
                    golden_grant_default_admin_bumps_member_count,
                    golden_grant_role_idempotent_when_already_held,
                ]),
                C::revokeRole(_) => $crate::coverage::covered(&[
                    golden_revoke_role,
                    golden_revoke_last_admin_rejected,
                    golden_revoke_role_unprivileged_non_admin_caller_reverts,
                    golden_revoke_role_noop_when_not_held,
                ]),
                C::renounceRole(_) => $crate::coverage::covered(&[
                    golden_renounce_role,
                    golden_renounce_role_bad_confirmation,
                    golden_renounce_role_reverts_last_admin,
                ]),
                C::renounceLastAdmin(_) => $crate::coverage::covered(&[
                    golden_renounce_last_admin,
                    golden_renounce_last_admin_reverts_when_not_sole,
                ]),
                C::setRoleAdmin(_) => $crate::coverage::covered(&[
                    golden_set_role_admin,
                    golden_set_role_admin_unprivileged_non_admin_caller_reverts,
                ]),
                C::updatePolicy(_) => $crate::coverage::covered(&[
                    golden_update_policy,
                    golden_update_policy_reverts_missing_policy,
                    golden_update_policy_unprivileged_requires_role,
                ]),
                C::permit(_) => $crate::coverage::covered(&[
                    golden_permit_sets_allowance_and_increments_nonce,
                    golden_permit_reverts_when_expired,
                ]),

                // computed reads
                C::isPaused(_) | C::pausedFeatures(_) => $crate::coverage::covered(&[
                    golden_read_is_paused_and_paused_features_includes_seize,
                ]),
                C::policyId(_) => {
                    $crate::coverage::covered(&[golden_read_policy_id_and_unsupported_scope])
                }
                C::DOMAIN_SEPARATOR(_) => {
                    $crate::coverage::covered(&[golden_read_domain_separator])
                }
                C::eip712Domain(_) => $crate::coverage::covered(&[golden_read_eip712_domain]),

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
                | C::getRoleAdmin(_) => {
                    $crate::coverage::covered(&[golden_read_metadata_and_supply])
                }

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
                    $crate::coverage::covered(&[golden_read_role_and_policy_constants])
                }
            }
        };
    };
}
pub(crate) use token_v2;

/// Check the Denim token selectors, including executor and receiver restrictions.
macro_rules! token_v3 {
    () => {
        const _: fn(base_common_precompiles::IB20::IB20Calls) = |call| {
            use base_common_precompiles::IB20::IB20Calls as C;
            match call {
                // ERC-20 core
                C::transfer(_) => $crate::coverage::covered(&[
                    golden_transfer_privileged,
                    golden_transfer_unprivileged_allowed,
                    golden_transfer_unprivileged_blocked_sender_reverts,
                    golden_transfer_unprivileged_enforces_executor_policy,
                    golden_transfer_reverts_zero_receiver,
                    golden_transfer_reverts_token_receiver,
                    golden_transfer_unprivileged_zero_receiver_storage_access,
                    golden_transfer_reverts_insufficient_balance,
                    golden_transfer_reverts_when_paused,
                    golden_transfer_reverts_zero_sender,
                ]),
                C::transferFrom(_) => $crate::coverage::covered(&[
                    golden_transfer_from_finite_allowance_decrements,
                    golden_transfer_from_infinite_allowance_not_decremented,
                    golden_transfer_from_reverts_insufficient_allowance,
                    golden_transfer_from_unprivileged_enforces_executor_policy,
                    golden_transfer_from_self_unprivileged_enforces_executor_policy,
                    golden_transfer_from_reverts_zero_receiver,
                    golden_transfer_from_reverts_token_receiver_before_sender_validation,
                    golden_transfer_from_reverts_zero_sender,
                ]),
                C::approve(_) => $crate::coverage::covered(&[
                    golden_approve_sets_allowance_and_emits,
                    golden_approve_reverts_zero_spender,
                    golden_approve_reverts_zero_approver,
                ]),
                C::transferWithMemo(_) => $crate::coverage::covered(&[
                    golden_transfer_with_memo_emits_transfer_then_memo,
                    golden_transfer_with_memo_unprivileged_enforces_executor_policy,
                ]),
                C::transferFromWithMemo(_) => $crate::coverage::covered(&[
                    golden_transfer_from_with_memo,
                    golden_transfer_from_with_memo_self_unprivileged_enforces_executor_policy,
                ]),

                // mint / burn
                C::mint(_) => $crate::coverage::covered(&[
                    golden_mint_privileged_still_enforces_receiver_policy,
                    golden_mint_unprivileged_requires_role_and_policy,
                    golden_mint_reverts_over_supply_cap,
                    golden_mint_reverts_zero_receiver,
                    golden_mint_reverts_token_receiver,
                ]),
                C::mintWithMemo(_) => $crate::coverage::covered(&[golden_mint_with_memo]),
                C::burn(_) => $crate::coverage::covered(&[
                    golden_burn_requires_role_then_reduces_supply,
                    golden_burn_reverts_insufficient_balance,
                ]),
                C::burnWithMemo(_) => $crate::coverage::covered(&[golden_burn_with_memo]),
                C::burnBlocked(_) => $crate::coverage::covered(&[
                    golden_burn_blocked_destroys_from_blocked_account,
                    golden_burn_blocked_reverts_when_not_blocked,
                    golden_burn_blocked_unprivileged_requires_role,
                ]),

                // seize (new at V2)
                C::seizeWithMemo(_) => $crate::coverage::covered(&[
                    golden_seize_moves_balance_emits_transfer_memo_seized,
                    golden_seize_reverts_missing_role,
                    golden_seize_reverts_zero_receiver,
                    golden_seize_reverts_token_receiver_before_sender_validation,
                    golden_seize_recovers_a_balance_from_token_source,
                    golden_seize_reverts_account_not_seizable,
                    golden_seize_reverts_insufficient_balance,
                    golden_seize_reverts_when_paused,
                    golden_seize_enforces_receiver_policy,
                    golden_seize_privileged_still_enforces_role_and_seizable,
                ]),
                C::SEIZE_ROLE(_) | C::SEIZE_EXEMPT_POLICY(_) | C::SEIZE_RECEIVER_POLICY(_) => {
                    $crate::coverage::covered(&[golden_read_seize_role_and_policy_constants])
                }

                // pause / config / roles / policy / permit
                C::pause(_) => $crate::coverage::covered(&[
                    golden_pause_sets_feature_bit,
                    golden_pause_reverts_empty_feature_set,
                    golden_pause_unprivileged_requires_role,
                ]),
                C::unpause(_) => $crate::coverage::covered(&[
                    golden_unpause_clears_feature_bit,
                    golden_unpause_reverts_empty_feature_set,
                    golden_unpause_unprivileged_requires_role,
                ]),
                C::updateSupplyCap(_) => $crate::coverage::covered(&[
                    golden_update_supply_cap,
                    golden_update_supply_cap_reverts_below_supply,
                    golden_update_supply_cap_unprivileged_requires_role,
                ]),
                C::updateName(_) => $crate::coverage::covered(&[
                    golden_update_name_emits_name_and_domain_changed,
                    golden_update_name_unprivileged_requires_role,
                ]),
                C::updateSymbol(_) => $crate::coverage::covered(&[
                    golden_update_symbol,
                    golden_update_symbol_unprivileged_requires_role,
                ]),
                C::updateContractURI(_) => $crate::coverage::covered(&[
                    golden_update_contract_uri,
                    golden_update_contract_uri_unprivileged_requires_role,
                ]),
                C::grantRole(_) => $crate::coverage::covered(&[
                    golden_grant_role,
                    golden_grant_role_unprivileged_no_admin_reverts,
                    golden_grant_role_unprivileged_non_admin_caller_reverts,
                    golden_grant_default_admin_bumps_member_count,
                    golden_grant_role_idempotent_when_already_held,
                ]),
                C::revokeRole(_) => $crate::coverage::covered(&[
                    golden_revoke_role,
                    golden_revoke_last_admin_rejected,
                    golden_revoke_role_unprivileged_non_admin_caller_reverts,
                    golden_revoke_role_noop_when_not_held,
                ]),
                C::renounceRole(_) => $crate::coverage::covered(&[
                    golden_renounce_role,
                    golden_renounce_role_bad_confirmation,
                    golden_renounce_role_reverts_last_admin,
                ]),
                C::renounceLastAdmin(_) => $crate::coverage::covered(&[
                    golden_renounce_last_admin,
                    golden_renounce_last_admin_reverts_when_not_sole,
                ]),
                C::setRoleAdmin(_) => $crate::coverage::covered(&[
                    golden_set_role_admin,
                    golden_set_role_admin_unprivileged_non_admin_caller_reverts,
                ]),
                C::updatePolicy(_) => $crate::coverage::covered(&[
                    golden_update_policy,
                    golden_update_policy_reverts_missing_policy,
                    golden_update_policy_unprivileged_requires_role,
                ]),
                C::permit(_) => $crate::coverage::covered(&[
                    golden_permit_sets_allowance_and_increments_nonce,
                    golden_permit_reverts_when_expired,
                ]),

                // computed reads
                C::isPaused(_) | C::pausedFeatures(_) => $crate::coverage::covered(&[
                    golden_read_is_paused_and_paused_features_includes_seize,
                ]),
                C::policyId(_) => {
                    $crate::coverage::covered(&[golden_read_policy_id_and_unsupported_scope])
                }
                C::DOMAIN_SEPARATOR(_) => {
                    $crate::coverage::covered(&[golden_read_domain_separator])
                }
                C::eip712Domain(_) => $crate::coverage::covered(&[golden_read_eip712_domain]),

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
                | C::getRoleAdmin(_) => {
                    $crate::coverage::covered(&[golden_read_metadata_and_supply])
                }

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
                    $crate::coverage::covered(&[golden_read_role_and_policy_constants])
                }
            }
        };
    };
}
pub(crate) use token_v3;

/// Check the asset extension selectors and the optional Denim batch recipient case.
macro_rules! asset_v2_plus {
    ($($recipient:ident)?) => {
        const _: fn(SC) = |ext| {
            match ext {
                // asset-specific reads
                SC::OPERATOR_ROLE(_) | SC::WAD_PRECISION(_) => {
                    $crate::coverage::covered(&[golden_read_operator_role_and_wad])
                }
                SC::multiplier(_)
                | SC::toScaledBalance(_)
                | SC::toRawBalance(_)
                | SC::scaledBalanceOf(_) => $crate::coverage::covered(&[golden_read_multiplier_and_scaled_balances]),
                // ERC-8056 Conversion extension aliases of toScaledBalance / toRawBalance.
                SC::toUIAmount(_) | SC::fromUIAmount(_) => {
                    $crate::coverage::covered(&[golden_to_ui_amount_and_from_ui_amount_alias_conversions])
                }
                SC::MAX_UI_MULTIPLIER(_) => {
                    $crate::coverage::covered(&[golden_max_ui_multiplier_returns_uint128_max])
                }
                SC::isAnnouncementIdUsed(_) => $crate::coverage::covered(&[golden_read_is_announcement_id_used]),
                SC::extraMetadata(_) => $crate::coverage::covered(&[golden_read_extra_metadata]),

                // asset-specific mutations
                SC::updateMultiplier(_) => $crate::coverage::covered(&[
                    golden_update_multiplier_emits_ui_multiplier_updated,
                    golden_update_multiplier_reverts_zero,
                    golden_update_multiplier_unprivileged_requires_role,
                    golden_update_multiplier_clears_live_pending_and_emits_cancellation,
                ]),
                SC::batchMint(_) => $crate::coverage::covered(&[
                    golden_batch_mint,
                    golden_batch_mint_reverts_length_mismatch,
                    $($recipient,)?
                    golden_batch_mint_reverts_empty,
                    golden_batch_mint_reverts_when_paused,
                    golden_batch_mint_unprivileged_requires_role,
                ]),
                SC::updateExtraMetadata(_) => $crate::coverage::covered(&[
                    golden_update_extra_metadata_set,
                    golden_update_extra_metadata_remove,
                    golden_update_extra_metadata_reverts_empty_key,
                    golden_update_extra_metadata_unprivileged_requires_role,
                ]),
                SC::announce(_) => $crate::coverage::covered(&[
                    golden_announce_emits_and_runs_internal_calls,
                    golden_announce_reverts_id_already_used,
                    golden_announce_reverts_internal_call_malformed,
                    golden_announce_reverts_nested_announce,
                    golden_announce_reverts_internal_call_failed,
                    golden_announce_unprivileged_requires_role,
                ]),

                // ERC-8056 scheduled-multiplier surface: introduced at V2 (Cobalt).
                SC::uiMultiplier(_) => $crate::coverage::covered(&[golden_multiplier_lazily_flips_at_maturity]),
                SC::newUIMultiplier(_) | SC::effectiveAt(_) => {
                    $crate::coverage::covered(&[golden_new_ui_multiplier_and_effective_at_reads])
                }
                SC::balanceOfUI(_) | SC::totalSupplyUI(_) => $crate::coverage::covered(&[
                    golden_balance_of_ui_and_total_supply_ui_scale_by_effective_multiplier,
                ]),
                SC::updateUIMultiplier(_) => $crate::coverage::covered(&[
                    golden_update_ui_multiplier_schedules_pending,
                    golden_update_ui_multiplier_reverts_invalid_multiplier,
                    golden_update_ui_multiplier_reverts_effective_at_in_past,
                    golden_update_ui_multiplier_reverts_effective_at_too_far,
                    golden_update_ui_multiplier_reverts_schedule_overlap,
                    golden_update_ui_multiplier_folds_matured_pending_before_rescheduling,
                    golden_update_ui_multiplier_unprivileged_requires_role,
                ]),
                SC::cancelUIMultiplierUpdate(_) => $crate::coverage::covered(&[
                    golden_cancel_ui_multiplier_update,
                    golden_cancel_ui_multiplier_update_reverts_when_none,
                    golden_cancel_ui_multiplier_update_reverts_when_already_matured,
                    golden_cancel_ui_multiplier_update_unprivileged_requires_role,
                ]),
                SC::supportsInterface(_) => $crate::coverage::covered(&[
                    golden_supports_interface_true_for_erc165_and_erc8056_ids,
                    golden_supports_interface_false_for_unrelated_id,
                    golden_supports_interface_true_for_conversion_extension_id,
                ]),
            }
        };
    };
}
pub(crate) use asset_v2_plus;
