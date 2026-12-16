//! Golden tests pinning Stablecoin **V1** behavior of the B-20 precompile (BOP-425).
//! See `common` for storage features and how to refresh intentional changes.

use IB20::IB20Calls as C;
use IB20Stablecoin::IB20StablecoinCalls as SC;
use alloy_primitives::{Address, B256, U256, b256};
use alloy_sol_types::SolCall;
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    B20PolicyType, B20StablecoinStorage as TokenStorage, FakePolicyAccounting, IB20,
    IB20Stablecoin, PolicyVersion, StablecoinVersion, StablecoinVersions as TokenVersions,
};

mod common;
use common::{
    ADMIN, BOB, anvil_owner, bless_or_assert_gas, signed_permit,
    stablecoin::{StablecoinSuite, StablecoinVariant, V1_ROOTS},
    token::Suite,
    u,
};

const ROOT_GRANT_UNCHECKED: B256 =
    b256!("c83dd3df2a6f62c0775fb908d7a921f65c8e0e735bdb9b0adf7d1e489b657688");

const SUITE: StablecoinSuite = StablecoinSuite(Suite {
    upgrade: BaseUpgrade::Beryl,
    variant: StablecoinVariant { version: StablecoinVersion::V1, policy: PolicyVersion::V1 },
    name: "USD Coin",
    symbol: "USDC",
    roots: V1_ROOTS,
});

golden_tests!(token, SUITE);
golden_tests!(token_v1, SUITE);
golden_tests!(SUITE;
    golden_grant_role_unchecked_bootstraps_first_admin(ROOT_GRANT_UNCHECKED),
);
golden_tests!(memo, SUITE);
golden_tests!(stablecoin, SUITE);

/// Like [`gas`], but for calls expected to revert — still counts the storage footprint
/// incurred before the revert.
fn gas_reverting(
    setup: impl FnOnce(&mut TokenStorage<'_>),
    caller: Address,
    policy: FakePolicyAccounting,
    calldata: Vec<u8>,
) -> (u64, u64, u64) {
    let mut s = SUITE.fresh();
    SUITE.seed(&mut s, setup);
    s.reset_counters();
    SUITE
        .op_privileged(&mut s, caller, policy, calldata)
        .expect_err("gas-footprint op must revert");
    (s.counter_sload(), s.counter_sstore(), s.counter_keccak256())
}

// Version resolver

#[test]
fn resolver_activates_v1_at_beryl() {
    assert_eq!(TokenVersions::from_base_upgrade(BaseUpgrade::Azul), None);
    assert_eq!(TokenVersions::from_base_upgrade(BaseUpgrade::Beryl), Some(StablecoinVersion::V1));
}

// gas: storage-access footprint per op
//
// `gas_deducted` is 0 under the test gas schedule, so we pin the deterministic,
// schedule-independent signal instead: the SLOAD / SSTORE / KECCAK256 op counts a
// call performs. These are the storage-access footprint that drives real gas, so a
// change here (e.g. an extra SLOAD in V1) is caught even when bytes/state/events match.

#[test]
fn golden_gas_footprints() {
    let mut actual = SUITE.balance_gas();
    actual.extend(SUITE.config_gas());
    actual.extend([
        (
            "update_policy_reverts_missing_policy",
            gas_reverting(
                |_t| {},
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::updatePolicyCall {
                    policyScope: B20PolicyType::TransferSender.id(),
                    newPolicyId: 99,
                }
                .abi_encode(),
            ),
        ),
        (
            "permit",
            SUITE.gas(
                |_t| {},
                anvil_owner(),
                FakePolicyAccounting::new(),
                signed_permit(
                    SUITE.domain_separator(&mut SUITE.fresh()),
                    U256::ZERO,
                    anvil_owner(),
                    BOB,
                    u(500),
                    U256::MAX,
                )
                .abi_encode(),
            ),
        ),
    ]);

    let expected: &[(&str, (u64, u64, u64))] = &[
        ("transfer", (3, 2, 0)),
        ("transfer_from", (4, 3, 0)),
        ("approve", (0, 1, 0)),
        ("mint", (5, 2, 0)),
        ("burn", (4, 2, 0)),
        ("burn_blocked", (4, 2, 0)),
        ("pause", (1, 1, 0)),
        ("unpause", (1, 1, 0)),
        ("update_supply_cap", (2, 1, 0)),
        ("update_name", (0, 1, 0)),
        ("update_symbol", (0, 1, 0)),
        ("update_contract_uri", (0, 1, 0)),
        ("grant_role", (1, 1, 0)),
        ("revoke_role", (1, 1, 0)),
        ("set_role_admin", (1, 1, 0)),
        ("update_policy", (2, 1, 0)),
        ("update_policy_reverts_missing_policy", (1, 0, 0)),
        ("permit", (3, 2, 0)),
    ];

    bless_or_assert_gas(&actual, expected);
}

const _: fn(C) = |call| {
    match call {
        // ERC-20 core
        C::transfer(_) => common::covered(&[
            golden_transfer_privileged,
            golden_transfer_unprivileged_allowed,
            golden_transfer_unprivileged_blocked_sender_reverts,
            golden_transfer_reverts_zero_receiver,
            golden_transfer_reverts_insufficient_balance,
            golden_transfer_reverts_when_paused,
            golden_transfer_reverts_zero_sender,
        ]),
        C::transferFrom(_) => common::covered(&[
            golden_transfer_from_finite_allowance_decrements,
            golden_transfer_from_infinite_allowance_not_decremented,
            golden_transfer_from_reverts_insufficient_allowance,
            golden_transfer_from_unprivileged_enforces_executor_policy,
            golden_transfer_from_reverts_zero_receiver,
            golden_transfer_from_reverts_zero_sender,
        ]),
        C::approve(_) => common::covered(&[
            golden_approve_sets_allowance_and_emits,
            golden_approve_reverts_zero_spender,
            golden_approve_reverts_zero_approver,
        ]),
        C::transferWithMemo(_) => {
            common::covered(&[golden_transfer_with_memo_emits_transfer_then_memo])
        }
        C::transferFromWithMemo(_) => common::covered(&[golden_transfer_from_with_memo]),

        // mint / burn
        C::mint(_) => common::covered(&[
            golden_mint_privileged_still_enforces_receiver_policy,
            golden_mint_unprivileged_requires_role_and_policy,
            golden_mint_reverts_over_supply_cap,
            golden_mint_reverts_zero_receiver,
        ]),
        C::mintWithMemo(_) => common::covered(&[golden_mint_with_memo]),
        C::burn(_) => common::covered(&[
            golden_burn_requires_role_then_reduces_supply,
            golden_burn_reverts_insufficient_balance,
        ]),
        C::burnWithMemo(_) => common::covered(&[golden_burn_with_memo]),
        C::burnBlocked(_) => common::covered(&[
            golden_burn_blocked_destroys_from_blocked_account,
            golden_burn_blocked_reverts_when_not_blocked,
            golden_burn_blocked_unprivileged_requires_role,
        ]),
        C::seizeWithMemo(_)
        | C::SEIZE_ROLE(_)
        | C::SEIZE_EXEMPT_POLICY(_)
        | C::SEIZE_RECEIVER_POLICY(_) => common::covered(&[golden_seize_selectors_unknown_at_v1]),

        // pause / config / roles / policy / permit
        C::pause(_) => common::covered(&[
            golden_pause_sets_feature_bit,
            golden_pause_reverts_empty_feature_set,
            golden_pause_unprivileged_requires_role,
            golden_seize_pause_feature_unknown_at_v1,
        ]),
        C::unpause(_) => common::covered(&[
            golden_unpause_clears_feature_bit,
            golden_unpause_reverts_empty_feature_set,
            golden_unpause_unprivileged_requires_role,
            golden_seize_pause_feature_unknown_at_v1,
        ]),
        C::updateSupplyCap(_) => common::covered(&[
            golden_update_supply_cap,
            golden_update_supply_cap_reverts_below_supply,
            golden_update_supply_cap_unprivileged_requires_role,
        ]),
        C::updateName(_) => common::covered(&[
            golden_update_name_emits_name_and_domain_changed,
            golden_update_name_unprivileged_requires_role,
        ]),
        C::updateSymbol(_) => common::covered(&[
            golden_update_symbol,
            golden_update_symbol_unprivileged_requires_role,
        ]),
        C::updateContractURI(_) => common::covered(&[
            golden_update_contract_uri,
            golden_update_contract_uri_unprivileged_requires_role,
        ]),
        C::grantRole(_) => common::covered(&[
            golden_grant_role,
            golden_grant_role_unprivileged_no_admin_reverts,
            golden_grant_role_unprivileged_non_admin_caller_reverts,
            golden_grant_default_admin_bumps_member_count,
            golden_grant_role_idempotent_when_already_held,
        ]),
        C::revokeRole(_) => common::covered(&[
            golden_revoke_role,
            golden_revoke_last_admin_rejected,
            golden_revoke_role_unprivileged_non_admin_caller_reverts,
            golden_revoke_role_noop_when_not_held,
        ]),
        C::renounceRole(_) => common::covered(&[
            golden_renounce_role,
            golden_renounce_role_bad_confirmation,
            golden_renounce_role_reverts_last_admin,
        ]),
        C::renounceLastAdmin(_) => common::covered(&[
            golden_renounce_last_admin,
            golden_renounce_last_admin_reverts_when_not_sole,
        ]),
        C::setRoleAdmin(_) => common::covered(&[
            golden_set_role_admin,
            golden_set_role_admin_unprivileged_non_admin_caller_reverts,
        ]),
        C::updatePolicy(_) => common::covered(&[
            golden_update_policy,
            golden_update_policy_reverts_missing_policy,
            golden_update_policy_unprivileged_requires_role,
            golden_update_policy_rejects_seize_scopes_at_v1,
        ]),
        C::permit(_) => common::covered(&[
            golden_permit_sets_allowance_and_increments_nonce,
            golden_permit_reverts_when_expired,
        ]),

        // computed reads
        C::isPaused(_) | C::pausedFeatures(_) => common::covered(&[
            golden_read_is_paused_and_paused_features,
            golden_seize_pause_feature_unknown_at_v1,
        ]),
        C::policyId(_) => common::covered(&[
            golden_read_policy_id_and_unsupported_scope,
            golden_policy_id_rejects_seize_scopes_at_v1,
        ]),
        C::DOMAIN_SEPARATOR(_) => common::covered(&[golden_read_domain_separator]),
        C::eip712Domain(_) => common::covered(&[golden_read_eip712_domain]),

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
        | C::getRoleAdmin(_) => common::covered(&[golden_read_metadata_and_supply]),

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
        | C::MINT_RECEIVER_POLICY(_) => common::covered(&[golden_read_role_and_policy_constants]),
    }
};

const _: fn(SC) = |ext| match ext {
    SC::currency(_) => common::covered(&[golden_read_currency]),
};
