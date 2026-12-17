//! Policy registry precompile action tests across the Base Beryl boundary.

use alloy_primitives::{Address, Bytes, U256};
use alloy_sol_types::{SolCall, SolEvent};
use base_common_precompiles::{IPolicyRegistry, PolicyRegistryStorage};

use crate::env::{BerylTestEnv, StaticcallCase};

#[tokio::test]
async fn beryl_enables_policy_registry_singleton_precompile() {
    let mut env = BerylTestEnv::new();
    let policy_exists_call =
        Bytes::from(IPolicyRegistry::policyExistsCall { policyId: 0 }.abi_encode());

    let (probe, deploy_probe) = env.deploy_staticcall_probe_tx(PolicyRegistryStorage::ADDRESS);
    let pre_beryl_probe = env.call_staticcall_probe_tx(probe, policy_exists_call.clone());
    env.build_block(vec![deploy_probe, pre_beryl_probe]).await;

    assert!(env.has_code(probe), "probe contract must deploy before Beryl");
    assert_ne!(
        env.probe_return_word(probe),
        U256::from(1),
        "policy registry must not return true before Beryl"
    );

    // Cross the Beryl activation boundary with an empty block so subsequent blocks execute with
    // the Beryl precompile set.
    env.build_empty_block().await;

    // Activate POLICY_REGISTRY in its own block so the state is committed before the probe runs.
    let activate_registry = env.activate_feature_tx(BerylTestEnv::policy_registry_feature());
    let block = env.build_block(vec![activate_registry]).await;
    assert!(env.user_tx_succeeded(&block, 0), "POLICY_REGISTRY activation must succeed");

    // Probe runs against the committed activated state.
    let post_beryl_probe = env.call_staticcall_probe_tx(probe, policy_exists_call.clone());
    let block = env.build_block(vec![post_beryl_probe]).await;
    assert!(env.user_tx_succeeded(&block, 0), "post-activation probe transaction must succeed");

    assert!(
        env.probe_call_succeeded(probe),
        "policy registry staticcall must succeed after activation"
    );
    assert_eq!(
        env.probe_return_word(probe),
        U256::from(1),
        "policy registry policyExists(ALWAYS_ALLOW_ID) must return true after activation"
    );

    // Deactivate POLICY_REGISTRY (committed state before the next probe).
    let deactivate_registry = env.deactivate_feature_tx(BerylTestEnv::policy_registry_feature());
    let block = env.build_block(vec![deactivate_registry]).await;
    assert!(env.user_tx_succeeded(&block, 0), "POLICY_REGISTRY deactivation must succeed");

    // The probe's staticcall (view function) must succeed even while POLICY_REGISTRY is
    // deactivated.
    let probe_while_deactivated = env.call_staticcall_probe_tx(probe, policy_exists_call.clone());
    let block = env.build_block(vec![probe_while_deactivated]).await;
    assert!(env.user_tx_succeeded(&block, 0), "probe transaction while deactivated must succeed");

    assert!(
        env.probe_call_succeeded(probe),
        "policy registry view staticcall must succeed when POLICY_REGISTRY is deactivated"
    );

    // Write calls must still fail while POLICY_REGISTRY is deactivated.
    let write_while_deactivated = env.call_tx(
        PolicyRegistryStorage::ADDRESS,
        IPolicyRegistry::createPolicyCall {
            admin: BerylTestEnv::alice(),
            policyType: IPolicyRegistry::PolicyType::ALLOWLIST,
        },
    );
    let block = env.build_block(vec![write_while_deactivated]).await;
    assert!(
        !env.user_tx_succeeded(&block, 0),
        "policy registry write call must revert when POLICY_REGISTRY is deactivated"
    );

    // Re-activate POLICY_REGISTRY (committed state before the next probe).
    let reactivate_registry = env.activate_feature_tx(BerylTestEnv::policy_registry_feature());
    let block = env.build_block(vec![reactivate_registry]).await;
    assert!(env.user_tx_succeeded(&block, 0), "POLICY_REGISTRY re-activation must succeed");

    // The probe's staticcall must succeed again after re-activation.
    let probe_after_reactivate = env.call_staticcall_probe_tx(probe, policy_exists_call);
    let block = env.build_block(vec![probe_after_reactivate]).await;
    assert!(env.user_tx_succeeded(&block, 0), "post-reactivation probe transaction must succeed");

    assert!(
        env.probe_call_succeeded(probe),
        "policy registry staticcall must succeed after re-activation"
    );
    assert_eq!(
        env.probe_return_word(probe),
        U256::from(1),
        "policy registry policyExists(ALWAYS_ALLOW_ID) must return true after re-activation"
    );

    env.derive().await;
}

#[tokio::test]
async fn policy_registry_action_tests_cover_policy_lifecycle_and_views() {
    let mut env = BerylTestEnv::with_features(&[BerylTestEnv::policy_registry_feature()]).await;
    let registry = PolicyRegistryStorage::ADDRESS;
    let allowlist_id = BerylTestEnv::policy_id(IPolicyRegistry::PolicyType::ALLOWLIST, 2);
    let blocklist_id = BerylTestEnv::policy_id(IPolicyRegistry::PolicyType::BLOCKLIST, 3);

    let create_allowlist = env.call_tx(
        registry,
        IPolicyRegistry::createPolicyCall {
            admin: BerylTestEnv::alice(),
            policyType: IPolicyRegistry::PolicyType::ALLOWLIST,
        },
    );
    let block = env.build_block(vec![create_allowlist]).await;

    assert!(env.user_tx_succeeded(&block, 0), "createPolicy() must succeed");
    env.assert_log(
        &block,
        0,
        registry,
        IPolicyRegistry::PolicyCreated {
            policyId: allowlist_id,
            creator: BerylTestEnv::alice(),
            policyType: IPolicyRegistry::PolicyType::ALLOWLIST,
        }
        .encode_log_data(),
    );
    env.assert_log(
        &block,
        0,
        registry,
        IPolicyRegistry::PolicyAdminUpdated {
            policyId: allowlist_id,
            previousAdmin: Address::ZERO,
            newAdmin: BerylTestEnv::alice(),
        }
        .encode_log_data(),
    );
    env.assert_staticcall_cases(
        registry,
        vec![
            StaticcallCase::word(
                "policyExists(allowlist)",
                IPolicyRegistry::policyExistsCall { policyId: allowlist_id }.abi_encode(),
                U256::ONE,
            ),
            StaticcallCase::word(
                "policyAdmin(allowlist)",
                IPolicyRegistry::policyAdminCall { policyId: allowlist_id }.abi_encode(),
                BerylTestEnv::address_word(BerylTestEnv::alice()),
            ),
            StaticcallCase::word(
                "pendingPolicyAdmin(allowlist)",
                IPolicyRegistry::pendingPolicyAdminCall { policyId: allowlist_id }.abi_encode(),
                U256::ZERO,
            ),
        ],
    )
    .await;

    let update_allowlist = env.call_tx(
        registry,
        IPolicyRegistry::updateAllowlistCall {
            policyId: allowlist_id,
            allowed: true,
            accounts: vec![BerylTestEnv::bob()],
        },
    );
    let block = env.build_block(vec![update_allowlist]).await;

    assert!(env.user_tx_succeeded(&block, 0), "updateAllowlist() must succeed");
    env.assert_log(
        &block,
        0,
        registry,
        IPolicyRegistry::AllowlistUpdated {
            policyId: allowlist_id,
            updater: BerylTestEnv::alice(),
            allowed: true,
            accounts: vec![BerylTestEnv::bob()],
        }
        .encode_log_data(),
    );
    env.assert_staticcall_cases(
        registry,
        vec![
            StaticcallCase::word(
                "isAuthorized(allowlist member)",
                IPolicyRegistry::isAuthorizedCall {
                    policyId: allowlist_id,
                    account: BerylTestEnv::bob(),
                }
                .abi_encode(),
                U256::ONE,
            ),
            StaticcallCase::word(
                "isAuthorized(allowlist non-member)",
                IPolicyRegistry::isAuthorizedCall {
                    policyId: allowlist_id,
                    account: BerylTestEnv::carol(),
                }
                .abi_encode(),
                U256::ZERO,
            ),
        ],
    )
    .await;

    let stage_admin = env.call_tx(
        registry,
        IPolicyRegistry::stageUpdateAdminCall {
            policyId: allowlist_id,
            newAdmin: BerylTestEnv::bob(),
        },
    );
    let block = env.build_block(vec![stage_admin]).await;

    assert!(env.user_tx_succeeded(&block, 0), "stageUpdateAdmin() must succeed");
    env.assert_log(
        &block,
        0,
        registry,
        IPolicyRegistry::PolicyAdminStaged {
            policyId: allowlist_id,
            currentAdmin: BerylTestEnv::alice(),
            pendingAdmin: BerylTestEnv::bob(),
        }
        .encode_log_data(),
    );
    env.assert_staticcall_cases(
        registry,
        vec![StaticcallCase::word(
            "pendingPolicyAdmin(staged)",
            IPolicyRegistry::pendingPolicyAdminCall { policyId: allowlist_id }.abi_encode(),
            BerylTestEnv::address_word(BerylTestEnv::bob()),
        )],
    )
    .await;

    let finalize_admin = env
        .bob_call_tx(registry, IPolicyRegistry::finalizeUpdateAdminCall { policyId: allowlist_id });
    let block = env.build_block(vec![finalize_admin]).await;

    assert!(env.user_tx_succeeded(&block, 0), "finalizeUpdateAdmin() must succeed");
    env.assert_log(
        &block,
        0,
        registry,
        IPolicyRegistry::PolicyAdminUpdated {
            policyId: allowlist_id,
            previousAdmin: BerylTestEnv::alice(),
            newAdmin: BerylTestEnv::bob(),
        }
        .encode_log_data(),
    );
    env.assert_staticcall_cases(
        registry,
        vec![StaticcallCase::word(
            "policyAdmin(after finalize)",
            IPolicyRegistry::policyAdminCall { policyId: allowlist_id }.abi_encode(),
            BerylTestEnv::address_word(BerylTestEnv::bob()),
        )],
    )
    .await;

    let create_blocklist = env.call_tx(
        registry,
        IPolicyRegistry::createPolicyWithAccountsCall {
            admin: BerylTestEnv::bob(),
            policyType: IPolicyRegistry::PolicyType::BLOCKLIST,
            accounts: vec![BerylTestEnv::bob()],
        },
    );
    let block = env.build_block(vec![create_blocklist]).await;

    assert!(env.user_tx_succeeded(&block, 0), "createPolicyWithAccounts() must succeed");
    env.assert_log(
        &block,
        0,
        registry,
        IPolicyRegistry::PolicyCreated {
            policyId: blocklist_id,
            creator: BerylTestEnv::alice(),
            policyType: IPolicyRegistry::PolicyType::BLOCKLIST,
        }
        .encode_log_data(),
    );
    env.assert_log(
        &block,
        0,
        registry,
        IPolicyRegistry::BlocklistUpdated {
            policyId: blocklist_id,
            updater: BerylTestEnv::alice(),
            blocked: true,
            accounts: vec![BerylTestEnv::bob()],
        }
        .encode_log_data(),
    );
    env.assert_staticcall_cases(
        registry,
        vec![StaticcallCase::word(
            "isAuthorized(blocked member)",
            IPolicyRegistry::isAuthorizedCall {
                policyId: blocklist_id,
                account: BerylTestEnv::bob(),
            }
            .abi_encode(),
            U256::ZERO,
        )],
    )
    .await;

    let update_blocklist = env.bob_call_tx(
        registry,
        IPolicyRegistry::updateBlocklistCall {
            policyId: blocklist_id,
            blocked: false,
            accounts: vec![BerylTestEnv::bob()],
        },
    );
    let block = env.build_block(vec![update_blocklist]).await;

    assert!(env.user_tx_succeeded(&block, 0), "updateBlocklist() must succeed");
    env.assert_log(
        &block,
        0,
        registry,
        IPolicyRegistry::BlocklistUpdated {
            policyId: blocklist_id,
            updater: BerylTestEnv::bob(),
            blocked: false,
            accounts: vec![BerylTestEnv::bob()],
        }
        .encode_log_data(),
    );
    env.assert_staticcall_cases(
        registry,
        vec![StaticcallCase::word(
            "isAuthorized(unblocked member)",
            IPolicyRegistry::isAuthorizedCall {
                policyId: blocklist_id,
                account: BerylTestEnv::bob(),
            }
            .abi_encode(),
            U256::ONE,
        )],
    )
    .await;

    let renounce_admin =
        env.bob_call_tx(registry, IPolicyRegistry::renounceAdminCall { policyId: allowlist_id });
    let block = env.build_block(vec![renounce_admin]).await;

    assert!(env.user_tx_succeeded(&block, 0), "renounceAdmin() must succeed");
    env.assert_log(
        &block,
        0,
        registry,
        IPolicyRegistry::PolicyAdminUpdated {
            policyId: allowlist_id,
            previousAdmin: BerylTestEnv::bob(),
            newAdmin: Address::ZERO,
        }
        .encode_log_data(),
    );
    env.assert_staticcall_cases(
        registry,
        vec![StaticcallCase::word(
            "policyAdmin(after renounce)",
            IPolicyRegistry::policyAdminCall { policyId: allowlist_id }.abi_encode(),
            U256::ZERO,
        )],
    )
    .await;

    env.derive().await;
}

#[tokio::test]
async fn policy_registry_action_tests_cover_error_paths() {
    let mut env = BerylTestEnv::with_features(&[BerylTestEnv::policy_registry_feature()]).await;
    let registry = PolicyRegistryStorage::ADDRESS;
    let allowlist_id = BerylTestEnv::policy_id(IPolicyRegistry::PolicyType::ALLOWLIST, 2);
    let blocklist_id = BerylTestEnv::policy_id(IPolicyRegistry::PolicyType::BLOCKLIST, 3);

    let (probe, deploy_probe) = env.deploy_staticcall_probe_tx(registry);
    let block = env.build_block(vec![deploy_probe]).await;
    assert!(env.user_tx_succeeded(&block, 0), "policy probe deployment must succeed");

    // Setup: create an allowlist policy and a blocklist policy, both with alice as admin.
    let create_allowlist = env.call_tx(
        registry,
        IPolicyRegistry::createPolicyCall {
            admin: BerylTestEnv::alice(),
            policyType: IPolicyRegistry::PolicyType::ALLOWLIST,
        },
    );
    let block = env.build_block(vec![create_allowlist]).await;
    assert!(env.user_tx_succeeded(&block, 0), "createPolicy(ALLOWLIST) setup must succeed");

    let create_blocklist = env.call_tx(
        registry,
        IPolicyRegistry::createPolicyCall {
            admin: BerylTestEnv::alice(),
            policyType: IPolicyRegistry::PolicyType::BLOCKLIST,
        },
    );
    let block = env.build_block(vec![create_blocklist]).await;
    assert!(env.user_tx_succeeded(&block, 0), "createPolicy(BLOCKLIST) setup must succeed");

    // Unauthorized: bob calls updateAllowlist on alice's allowlist policy.
    let unauthorized = env.bob_call_tx(
        registry,
        IPolicyRegistry::updateAllowlistCall {
            policyId: allowlist_id,
            allowed: true,
            accounts: vec![BerylTestEnv::bob()],
        },
    );
    let block = env.build_block(vec![unauthorized]).await;
    assert!(
        !env.user_tx_succeeded(&block, 0),
        "updateAllowlist() by non-admin must revert with Unauthorized"
    );

    // PolicyNotFound: operate on a policy id that does not exist.
    let not_found = env.call_tx(
        registry,
        IPolicyRegistry::updateAllowlistCall {
            policyId: 999,
            allowed: true,
            accounts: vec![BerylTestEnv::alice()],
        },
    );
    let block = env.build_block(vec![not_found]).await;
    assert!(
        !env.user_tx_succeeded(&block, 0),
        "updateAllowlist() on nonexistent policy must revert with PolicyNotFound"
    );

    // IncompatiblePolicyType: updateAllowlist on a BLOCKLIST policy.
    let allowlist_on_blocklist = env.call_tx(
        registry,
        IPolicyRegistry::updateAllowlistCall {
            policyId: blocklist_id,
            allowed: true,
            accounts: vec![BerylTestEnv::alice()],
        },
    );
    let block = env.build_block(vec![allowlist_on_blocklist]).await;
    assert!(
        !env.user_tx_succeeded(&block, 0),
        "updateAllowlist() on a BLOCKLIST policy must revert with IncompatiblePolicyType"
    );

    // IncompatiblePolicyType: updateBlocklist on an ALLOWLIST policy.
    let blocklist_on_allowlist = env.call_tx(
        registry,
        IPolicyRegistry::updateBlocklistCall {
            policyId: allowlist_id,
            blocked: true,
            accounts: vec![BerylTestEnv::alice()],
        },
    );
    let block = env.build_block(vec![blocklist_on_allowlist]).await;
    assert!(
        !env.user_tx_succeeded(&block, 0),
        "updateBlocklist() on an ALLOWLIST policy must revert with IncompatiblePolicyType"
    );

    // StaticCallNotAllowed: route createPolicy through the probe, which issues a STATICCALL.
    // The probe tx itself succeeds (it stores the call outcome), but the inner STATICCALL must
    // fail because createPolicy is a mutating function.
    let staticcall_tx = env.call_staticcall_probe_tx(
        probe,
        IPolicyRegistry::createPolicyCall {
            admin: BerylTestEnv::alice(),
            policyType: IPolicyRegistry::PolicyType::ALLOWLIST,
        }
        .abi_encode()
        .into(),
    );
    let block = env.build_block(vec![staticcall_tx]).await;
    assert!(
        env.user_tx_succeeded(&block, 0),
        "probe tx for StaticCallNotAllowed must succeed (probe stores the result)"
    );
    assert!(
        !env.probe_call_succeeded(probe),
        "createPolicy() via STATICCALL must fail with StaticCallNotAllowed"
    );

    // NoPendingAdmin: finalizeUpdateAdmin before any stageUpdateAdmin call.
    let no_pending =
        env.call_tx(registry, IPolicyRegistry::finalizeUpdateAdminCall { policyId: allowlist_id });
    let block = env.build_block(vec![no_pending]).await;
    assert!(
        !env.user_tx_succeeded(&block, 0),
        "finalizeUpdateAdmin() without a pending admin must revert with NoPendingAdmin"
    );

    env.derive().await;
}

#[tokio::test]
async fn policy_registry_renounced_policy_is_frozen() {
    let mut env = BerylTestEnv::with_features(&[BerylTestEnv::policy_registry_feature()]).await;
    let registry = PolicyRegistryStorage::ADDRESS;
    let allowlist_id = BerylTestEnv::policy_id(IPolicyRegistry::PolicyType::ALLOWLIST, 2);
    let blocklist_id = BerylTestEnv::policy_id(IPolicyRegistry::PolicyType::BLOCKLIST, 3);

    // Setup: alice creates an ALLOWLIST policy.
    let create_allowlist = env.call_tx(
        registry,
        IPolicyRegistry::createPolicyCall {
            admin: BerylTestEnv::alice(),
            policyType: IPolicyRegistry::PolicyType::ALLOWLIST,
        },
    );
    let block = env.build_block(vec![create_allowlist]).await;
    assert!(env.user_tx_succeeded(&block, 0), "createPolicy(ALLOWLIST) must succeed");

    // Setup: alice creates a BLOCKLIST policy (used to isolate Unauthorized from
    // IncompatiblePolicyType when testing updateBlocklist after renounce).
    let create_blocklist = env.call_tx(
        registry,
        IPolicyRegistry::createPolicyCall {
            admin: BerylTestEnv::alice(),
            policyType: IPolicyRegistry::PolicyType::BLOCKLIST,
        },
    );
    let block = env.build_block(vec![create_blocklist]).await;
    assert!(env.user_tx_succeeded(&block, 0), "createPolicy(BLOCKLIST) must succeed");

    // Setup: alice adds bob as a member of the allowlist.
    let add_bob = env.call_tx(
        registry,
        IPolicyRegistry::updateAllowlistCall {
            policyId: allowlist_id,
            allowed: true,
            accounts: vec![BerylTestEnv::bob()],
        },
    );
    let block = env.build_block(vec![add_bob]).await;
    assert!(env.user_tx_succeeded(&block, 0), "updateAllowlist() must succeed");

    // Setup: alice renounces admin on both policies.
    let renounce_allowlist =
        env.call_tx(registry, IPolicyRegistry::renounceAdminCall { policyId: allowlist_id });
    let block = env.build_block(vec![renounce_allowlist]).await;
    assert!(env.user_tx_succeeded(&block, 0), "renounceAdmin(allowlist) must succeed");

    let renounce_blocklist =
        env.call_tx(registry, IPolicyRegistry::renounceAdminCall { policyId: blocklist_id });
    let block = env.build_block(vec![renounce_blocklist]).await;
    assert!(env.user_tx_succeeded(&block, 0), "renounceAdmin(blocklist) must succeed");

    // Mutating ops must all revert now that there is no admin.

    // updateAllowlist from alice reverts (Unauthorized).
    let update_allowlist = env.call_tx(
        registry,
        IPolicyRegistry::updateAllowlistCall {
            policyId: allowlist_id,
            allowed: false,
            accounts: vec![BerylTestEnv::bob()],
        },
    );
    let block = env.build_block(vec![update_allowlist]).await;
    assert!(!env.user_tx_succeeded(&block, 0), "updateAllowlist() after renounceAdmin must revert");

    // updateBlocklist from alice reverts (Unauthorized) on the renounced BLOCKLIST policy.
    // Using the blocklist policy here (not the allowlist) isolates Unauthorized from
    // IncompatiblePolicyType, confirming that renounce freezes blocklist mutations.
    let update_blocklist = env.call_tx(
        registry,
        IPolicyRegistry::updateBlocklistCall {
            policyId: blocklist_id,
            blocked: true,
            accounts: vec![BerylTestEnv::bob()],
        },
    );
    let block = env.build_block(vec![update_blocklist]).await;
    assert!(!env.user_tx_succeeded(&block, 0), "updateBlocklist() after renounceAdmin must revert");

    // stageUpdateAdmin from alice reverts (Unauthorized).
    let stage_admin = env.call_tx(
        registry,
        IPolicyRegistry::stageUpdateAdminCall {
            policyId: allowlist_id,
            newAdmin: BerylTestEnv::alice(),
        },
    );
    let block = env.build_block(vec![stage_admin]).await;
    assert!(
        !env.user_tx_succeeded(&block, 0),
        "stageUpdateAdmin() after renounceAdmin must revert"
    );

    // finalizeUpdateAdmin reverts (NoPendingAdmin): renounce_admin clears the pending admin
    // entry, so the contract hits NoPendingAdmin before it can check Unauthorized.
    let finalize_admin =
        env.call_tx(registry, IPolicyRegistry::finalizeUpdateAdminCall { policyId: allowlist_id });
    let block = env.build_block(vec![finalize_admin]).await;
    assert!(
        !env.user_tx_succeeded(&block, 0),
        "finalizeUpdateAdmin() after renounceAdmin must revert"
    );

    // Read-only views must still work correctly.
    env.assert_staticcall_cases(
        registry,
        vec![
            StaticcallCase::word(
                "isAuthorized(bob) still true after renounce",
                IPolicyRegistry::isAuthorizedCall {
                    policyId: allowlist_id,
                    account: BerylTestEnv::bob(),
                }
                .abi_encode(),
                U256::ONE,
            ),
            StaticcallCase::word(
                "isAuthorized(carol) still false after renounce",
                IPolicyRegistry::isAuthorizedCall {
                    policyId: allowlist_id,
                    account: BerylTestEnv::carol(),
                }
                .abi_encode(),
                U256::ZERO,
            ),
            StaticcallCase::word(
                "policyAdmin returns zero after renounce",
                IPolicyRegistry::policyAdminCall { policyId: allowlist_id }.abi_encode(),
                U256::ZERO,
            ),
            StaticcallCase::word(
                "policyExists still true after renounce",
                IPolicyRegistry::policyExistsCall { policyId: allowlist_id }.abi_encode(),
                U256::ONE,
            ),
        ],
    )
    .await;

    env.derive().await;
}
