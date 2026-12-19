//! Action tests proving that B20 token transfers are gated by the policy registry.
//!
//! Each test activates `B20_ASSET` and `POLICY_REGISTRY` together, creates a token, wires a
//! policy via `updatePolicy` (as a transaction or as a creation init call), and asserts that
//! transfers revert or succeed based on policy membership.

use alloy_primitives::{Address, U256};
use alloy_sol_types::SolCall;
use base_common_precompiles::{
    B20PolicyType, B20TokenRole, B20Variant, IB20, IPolicyRegistry, PolicyRegistryStorage,
};

use crate::env::BerylTestEnv;

/// Transfer amount used in setup (seeding bob with tokens).
const SEED_AMOUNT: U256 = U256::from_limbs([100_000, 0, 0, 0]);

/// Amount transferred in each policy-gated transfer assertion.
const TRANSFER_AMOUNT: U256 = U256::from_limbs([1, 0, 0, 0]);

/// ALLOWLIST policy wired to `TransferSender` blocks non-members from sending.
///
/// 1. Alice seeds bob with tokens (default `ALWAYS_ALLOW` policy, succeeds).
/// 2. Create ALLOWLIST policy; wire it to `TransferSender`.
/// 3. Bob tries to transfer; reverts (not in allowlist).
/// 4. Admin adds bob to the allowlist.
/// 5. Bob transfers again; succeeds.
/// 6. Admin removes bob from the allowlist.
/// 7. Bob tries to transfer; reverts again.
#[tokio::test]
async fn b20_allowlist_sender_policy_blocks_non_members() {
    let (mut env, token) = policy_token_env().await;

    let seed_bob =
        env.call_tx(token, IB20::transferCall { to: BerylTestEnv::bob(), amount: SEED_AMOUNT });
    let block = env.build_block(vec![seed_bob]).await;
    assert!(
        env.user_tx_succeeded(&block, 0),
        "seeding bob must succeed under the default ALWAYS_ALLOW sender policy"
    );
    env.assert_balance(token, BerylTestEnv::alice(), BerylTestEnv::B20_INITIAL_SUPPLY - 100_000);
    env.assert_balance(token, BerylTestEnv::bob(), 100_000);

    let allowlist_id = BerylTestEnv::policy_id(IPolicyRegistry::PolicyType::ALLOWLIST, 2);
    let create_policy = env.call_tx(
        PolicyRegistryStorage::ADDRESS,
        IPolicyRegistry::createPolicyCall {
            admin: BerylTestEnv::alice(),
            policyType: IPolicyRegistry::PolicyType::ALLOWLIST,
        },
    );
    let block = env.build_block(vec![create_policy]).await;
    assert!(env.user_tx_succeeded(&block, 0), "createPolicy(ALLOWLIST) must succeed");

    let wire = env.call_tx(token, update_sender_policy_call(allowlist_id));
    let block = env.build_block(vec![wire]).await;
    assert!(env.user_tx_succeeded(&block, 0), "updatePolicy must succeed");

    let blocked = env.bob_call_tx(
        token,
        IB20::transferCall { to: BerylTestEnv::carol(), amount: TRANSFER_AMOUNT },
    );
    let block = env.build_block(vec![blocked]).await;
    assert!(
        !env.user_tx_succeeded(&block, 0),
        "transfer from non-member must revert when ALLOWLIST sender policy is set"
    );
    env.assert_balance(token, BerylTestEnv::bob(), 100_000);
    env.assert_balance(token, BerylTestEnv::carol(), 0);

    let add_bob = env.call_tx(
        PolicyRegistryStorage::ADDRESS,
        IPolicyRegistry::updateAllowlistCall {
            policyId: allowlist_id,
            allowed: true,
            accounts: vec![BerylTestEnv::bob()],
        },
    );
    let block = env.build_block(vec![add_bob]).await;
    assert!(env.user_tx_succeeded(&block, 0), "updateAllowlist must succeed");

    let allowed = env.bob_call_tx(
        token,
        IB20::transferCall { to: BerylTestEnv::carol(), amount: TRANSFER_AMOUNT },
    );
    let block = env.build_block(vec![allowed]).await;
    assert!(env.user_tx_succeeded(&block, 0), "transfer from allowlisted member must succeed");
    env.assert_balance(token, BerylTestEnv::bob(), 99_999);
    env.assert_balance(token, BerylTestEnv::carol(), 1);

    let remove_bob = env.call_tx(
        PolicyRegistryStorage::ADDRESS,
        IPolicyRegistry::updateAllowlistCall {
            policyId: allowlist_id,
            allowed: false,
            accounts: vec![BerylTestEnv::bob()],
        },
    );
    let block = env.build_block(vec![remove_bob]).await;
    assert!(env.user_tx_succeeded(&block, 0), "updateAllowlist(remove) must succeed");

    let re_blocked = env.bob_call_tx(
        token,
        IB20::transferCall { to: BerylTestEnv::carol(), amount: TRANSFER_AMOUNT },
    );
    let block = env.build_block(vec![re_blocked]).await;
    assert!(
        !env.user_tx_succeeded(&block, 0),
        "transfer from removed allowlist member must revert"
    );
    env.assert_balance(token, BerylTestEnv::bob(), 99_999);
    env.assert_balance(token, BerylTestEnv::carol(), 1);

    env.derive().await;
}

/// BLOCKLIST policy wired to `TransferSender` blocks listed accounts from sending.
///
/// 1. Alice seeds bob with tokens (default `ALWAYS_ALLOW` policy, succeeds).
/// 2. Create BLOCKLIST policy; wire it to `TransferSender`.
/// 3. Bob transfers; succeeds (not in blocklist).
/// 4. Admin adds bob to the blocklist.
/// 5. Bob tries to transfer; reverts.
/// 6. Admin removes bob from the blocklist.
/// 7. Bob transfers again; succeeds.
#[tokio::test]
async fn b20_blocklist_sender_policy_blocks_listed_accounts() {
    let (mut env, token) = policy_token_env().await;

    let seed_bob =
        env.call_tx(token, IB20::transferCall { to: BerylTestEnv::bob(), amount: SEED_AMOUNT });
    let block = env.build_block(vec![seed_bob]).await;
    assert!(env.user_tx_succeeded(&block, 0), "seeding bob must succeed");
    env.assert_balance(token, BerylTestEnv::alice(), BerylTestEnv::B20_INITIAL_SUPPLY - 100_000);
    env.assert_balance(token, BerylTestEnv::bob(), 100_000);

    let blocklist_id = BerylTestEnv::policy_id(IPolicyRegistry::PolicyType::BLOCKLIST, 2);
    let create_policy = env.call_tx(
        PolicyRegistryStorage::ADDRESS,
        IPolicyRegistry::createPolicyCall {
            admin: BerylTestEnv::alice(),
            policyType: IPolicyRegistry::PolicyType::BLOCKLIST,
        },
    );
    let block = env.build_block(vec![create_policy]).await;
    assert!(env.user_tx_succeeded(&block, 0), "createPolicy(BLOCKLIST) must succeed");

    let wire = env.call_tx(token, update_sender_policy_call(blocklist_id));
    let block = env.build_block(vec![wire]).await;
    assert!(env.user_tx_succeeded(&block, 0), "updatePolicy must succeed");

    let first_transfer = env.bob_call_tx(
        token,
        IB20::transferCall { to: BerylTestEnv::carol(), amount: TRANSFER_AMOUNT },
    );
    let block = env.build_block(vec![first_transfer]).await;
    assert!(env.user_tx_succeeded(&block, 0), "transfer from non-blocked account must succeed");
    env.assert_balance(token, BerylTestEnv::bob(), 99_999);
    env.assert_balance(token, BerylTestEnv::carol(), 1);

    let block_bob = env.call_tx(
        PolicyRegistryStorage::ADDRESS,
        IPolicyRegistry::updateBlocklistCall {
            policyId: blocklist_id,
            blocked: true,
            accounts: vec![BerylTestEnv::bob()],
        },
    );
    let block = env.build_block(vec![block_bob]).await;
    assert!(env.user_tx_succeeded(&block, 0), "updateBlocklist must succeed");

    let blocked = env.bob_call_tx(
        token,
        IB20::transferCall { to: BerylTestEnv::carol(), amount: TRANSFER_AMOUNT },
    );
    let block = env.build_block(vec![blocked]).await;
    assert!(!env.user_tx_succeeded(&block, 0), "transfer from blocked account must revert");
    env.assert_balance(token, BerylTestEnv::bob(), 99_999);
    env.assert_balance(token, BerylTestEnv::carol(), 1);

    let unblock_bob = env.call_tx(
        PolicyRegistryStorage::ADDRESS,
        IPolicyRegistry::updateBlocklistCall {
            policyId: blocklist_id,
            blocked: false,
            accounts: vec![BerylTestEnv::bob()],
        },
    );
    let block = env.build_block(vec![unblock_bob]).await;
    assert!(env.user_tx_succeeded(&block, 0), "updateBlocklist(unblock) must succeed");

    let unblocked = env.bob_call_tx(
        token,
        IB20::transferCall { to: BerylTestEnv::carol(), amount: TRANSFER_AMOUNT },
    );
    let block = env.build_block(vec![unblocked]).await;
    assert!(env.user_tx_succeeded(&block, 0), "transfer from unblocked sender must succeed");
    env.assert_balance(token, BerylTestEnv::bob(), 99_998);
    env.assert_balance(token, BerylTestEnv::carol(), 2);

    env.derive().await;
}

/// `updatePolicy` init calls wire `TransferSender` during token creation, both to a custom
/// policy created beforehand and to the built-in `ALWAYS_BLOCK` policy.
#[tokio::test]
async fn b20_creation_init_calls_wire_transfer_sender_policy() {
    let mut env = BerylTestEnv::with_features(&[
        BerylTestEnv::b20_asset_feature(),
        BerylTestEnv::policy_registry_feature(),
    ])
    .await;
    let allowlist_id = BerylTestEnv::policy_id(IPolicyRegistry::PolicyType::ALLOWLIST, 2);

    // Create the custom policy in its own block so that the policy ID exists in committed state
    // when the token's init call checks it.
    let create_policy = env.call_tx(
        PolicyRegistryStorage::ADDRESS,
        IPolicyRegistry::createPolicyCall {
            admin: BerylTestEnv::alice(),
            policyType: IPolicyRegistry::PolicyType::ALLOWLIST,
        },
    );
    let block = env.build_block(vec![create_policy]).await;
    assert!(env.user_tx_succeeded(&block, 0), "createPolicy() must succeed");

    let allowlisted = env.b20_token_address();
    let create_allowlisted = env.create_b20_token_with_init_calls_tx(
        BerylTestEnv::b20_token_salt(),
        vec![update_sender_policy_call(allowlist_id).abi_encode().into()],
    );
    env.create_token(allowlisted, create_allowlisted).await;

    let always_blocked =
        B20Variant::Asset.compute_address(BerylTestEnv::alice(), BerylTestEnv::ALT_SALT).0;
    let create_always_blocked = env.create_b20_token_with_init_calls_tx(
        BerylTestEnv::ALT_SALT,
        vec![update_sender_policy_call(PolicyRegistryStorage::ALWAYS_BLOCK_ID).abi_encode().into()],
    );
    env.create_token(always_blocked, create_always_blocked).await;

    let transfer = IB20::transferCall { to: BerylTestEnv::bob(), amount: TRANSFER_AMOUNT };
    let blocked = vec![
        env.call_tx(allowlisted, transfer.clone()),
        env.call_tx(always_blocked, transfer.clone()),
    ];
    let block = env.build_block(blocked).await;
    assert!(!env.user_tx_succeeded(&block, 0), "transfer from non-allowlist member must revert");
    assert!(
        !env.user_tx_succeeded(&block, 1),
        "transfer must always fail under ALWAYS_BLOCK policy"
    );
    env.assert_balances(allowlisted, BerylTestEnv::B20_INITIAL_SUPPLY, 0, 0);
    env.assert_balances(always_blocked, BerylTestEnv::B20_INITIAL_SUPPLY, 0, 0);

    let add_alice = env.call_tx(
        PolicyRegistryStorage::ADDRESS,
        IPolicyRegistry::updateAllowlistCall {
            policyId: allowlist_id,
            allowed: true,
            accounts: vec![BerylTestEnv::alice()],
        },
    );
    let block = env.build_block(vec![add_alice]).await;
    assert!(env.user_tx_succeeded(&block, 0), "updateAllowlist() must succeed");

    let transfers =
        vec![env.call_tx(allowlisted, transfer.clone()), env.call_tx(always_blocked, transfer)];
    let block = env.build_block(transfers).await;
    assert!(env.user_tx_succeeded(&block, 0), "transfer from allowlist member must succeed");
    assert!(
        !env.user_tx_succeeded(&block, 1),
        "transfer must still fail under ALWAYS_BLOCK policy"
    );
    env.assert_balances(allowlisted, BerylTestEnv::B20_INITIAL_SUPPLY - 1, 1, 0);
    env.assert_balances(always_blocked, BerylTestEnv::B20_INITIAL_SUPPLY, 0, 0);

    env.derive().await;
}

/// Wiring the built-in `ALWAYS_BLOCK` policy to `TransferSender` blocks every sender immediately.
///
/// No allowlist entries are needed: `ALWAYS_BLOCK_ID` denies all accounts unconditionally.
#[tokio::test]
async fn b20_always_block_sender_policy_blocks_all_transfers() {
    let (mut env, token) = policy_token_env().await;

    let wire =
        env.call_tx(token, update_sender_policy_call(PolicyRegistryStorage::ALWAYS_BLOCK_ID));
    let block = env.build_block(vec![wire]).await;
    assert!(env.user_tx_succeeded(&block, 0), "updatePolicy must succeed");

    let blocked =
        env.call_tx(token, IB20::transferCall { to: BerylTestEnv::bob(), amount: TRANSFER_AMOUNT });
    let block = env.build_block(vec![blocked]).await;
    assert!(
        !env.user_tx_succeeded(&block, 0),
        "transfer must revert when ALWAYS_BLOCK sender policy is set"
    );
    env.assert_balance(token, BerylTestEnv::alice(), BerylTestEnv::B20_INITIAL_SUPPLY);
    env.assert_balance(token, BerylTestEnv::bob(), 0);

    env.derive().await;
}

/// ALLOWLIST policy wired to `TransferReceiver` blocks non-members from receiving.
#[tokio::test]
async fn b20_allowlist_receiver_policy_blocks_non_members() {
    let (mut env, token) = policy_token_env().await;

    let allowlist_id = BerylTestEnv::policy_id(IPolicyRegistry::PolicyType::ALLOWLIST, 2);
    let create_policy = env.call_tx(
        PolicyRegistryStorage::ADDRESS,
        IPolicyRegistry::createPolicyCall {
            admin: BerylTestEnv::alice(),
            policyType: IPolicyRegistry::PolicyType::ALLOWLIST,
        },
    );
    let block = env.build_block(vec![create_policy]).await;
    assert!(env.user_tx_succeeded(&block, 0), "createPolicy(ALLOWLIST) must succeed");

    let wire = env.call_tx(
        token,
        IB20::updatePolicyCall {
            policyScope: B20PolicyType::TransferReceiver.id(),
            newPolicyId: allowlist_id,
        },
    );
    let block = env.build_block(vec![wire]).await;
    assert!(env.user_tx_succeeded(&block, 0), "updatePolicy must succeed");

    let blocked =
        env.call_tx(token, IB20::transferCall { to: BerylTestEnv::bob(), amount: TRANSFER_AMOUNT });
    let block = env.build_block(vec![blocked]).await;
    assert!(
        !env.user_tx_succeeded(&block, 0),
        "transfer to non-member must revert when ALLOWLIST receiver policy is set"
    );
    env.assert_balance(token, BerylTestEnv::alice(), BerylTestEnv::B20_INITIAL_SUPPLY);
    env.assert_balance(token, BerylTestEnv::bob(), 0);

    let add_bob = env.call_tx(
        PolicyRegistryStorage::ADDRESS,
        IPolicyRegistry::updateAllowlistCall {
            policyId: allowlist_id,
            allowed: true,
            accounts: vec![BerylTestEnv::bob()],
        },
    );
    let block = env.build_block(vec![add_bob]).await;
    assert!(env.user_tx_succeeded(&block, 0), "updateAllowlist must succeed");

    let allowed =
        env.call_tx(token, IB20::transferCall { to: BerylTestEnv::bob(), amount: TRANSFER_AMOUNT });
    let block = env.build_block(vec![allowed]).await;
    assert!(env.user_tx_succeeded(&block, 0), "transfer to allowlisted receiver must succeed");
    env.assert_balance(token, BerylTestEnv::alice(), BerylTestEnv::B20_INITIAL_SUPPLY - 1);
    env.assert_balance(token, BerylTestEnv::bob(), 1);

    env.derive().await;
}

/// `TRANSFER_EXECUTOR_POLICY` gates delegated transfers independently from the sender/receiver.
#[tokio::test]
async fn b20_always_block_executor_policy_blocks_transfer_from_spender() {
    let (mut env, token) = policy_token_env().await;
    let transfer_from = IB20::transferFromCall {
        from: BerylTestEnv::alice(),
        to: BerylTestEnv::carol(),
        amount: TRANSFER_AMOUNT,
    };

    let approve_bob = env
        .call_tx(token, IB20::approveCall { spender: BerylTestEnv::bob(), amount: U256::from(2) });
    let block = env.build_block(vec![approve_bob]).await;
    assert!(env.user_tx_succeeded(&block, 0), "approve must succeed");

    let first_transfer = env.bob_call_tx(token, transfer_from.clone());
    let block = env.build_block(vec![first_transfer]).await;
    assert!(
        env.user_tx_succeeded(&block, 0),
        "transferFrom must succeed before executor policy is blocked"
    );
    env.assert_balance(token, BerylTestEnv::alice(), BerylTestEnv::B20_INITIAL_SUPPLY - 1);
    env.assert_balance(token, BerylTestEnv::carol(), 1);

    let wire_executor = env.call_tx(
        token,
        IB20::updatePolicyCall {
            policyScope: B20PolicyType::TransferExecutor.id(),
            newPolicyId: PolicyRegistryStorage::ALWAYS_BLOCK_ID,
        },
    );
    let block = env.build_block(vec![wire_executor]).await;
    assert!(env.user_tx_succeeded(&block, 0), "executor updatePolicy must succeed");

    let blocked = env.bob_call_tx(token, transfer_from);
    let block = env.build_block(vec![blocked]).await;
    assert!(
        !env.user_tx_succeeded(&block, 0),
        "transferFrom must revert when spender is blocked by TRANSFER_EXECUTOR_POLICY"
    );
    env.assert_balance(token, BerylTestEnv::alice(), BerylTestEnv::B20_INITIAL_SUPPLY - 1);
    env.assert_balance(token, BerylTestEnv::carol(), 1);

    env.derive().await;
}

/// `MINT_RECEIVER_POLICY` gates the recipient for direct mint calls.
#[tokio::test]
async fn b20_always_block_mint_receiver_policy_blocks_mint_recipient() {
    let (mut env, token) = policy_token_env().await;

    let grant_mint_role = env.call_tx(
        token,
        IB20::grantRoleCall { role: B20TokenRole::Mint.id(), account: BerylTestEnv::alice() },
    );
    let block = env.build_block(vec![grant_mint_role]).await;
    assert!(env.user_tx_succeeded(&block, 0), "MINT_ROLE grant must succeed");

    let mint_allowed =
        env.call_tx(token, IB20::mintCall { to: BerylTestEnv::bob(), amount: TRANSFER_AMOUNT });
    let block = env.build_block(vec![mint_allowed]).await;
    assert!(env.user_tx_succeeded(&block, 0), "mint must succeed before policy is blocked");
    env.assert_balance(token, BerylTestEnv::bob(), 1);

    let wire_mint_receiver = env.call_tx(
        token,
        IB20::updatePolicyCall {
            policyScope: B20PolicyType::MintReceiver.id(),
            newPolicyId: PolicyRegistryStorage::ALWAYS_BLOCK_ID,
        },
    );
    let block = env.build_block(vec![wire_mint_receiver]).await;
    assert!(env.user_tx_succeeded(&block, 0), "mint receiver updatePolicy must succeed");

    let blocked =
        env.call_tx(token, IB20::mintCall { to: BerylTestEnv::carol(), amount: TRANSFER_AMOUNT });
    let block = env.build_block(vec![blocked]).await;
    assert!(
        !env.user_tx_succeeded(&block, 0),
        "mint must revert when recipient is blocked by MINT_RECEIVER_POLICY"
    );
    env.assert_balance(token, BerylTestEnv::bob(), 1);
    env.assert_balance(token, BerylTestEnv::carol(), 0);

    env.derive().await;
}

/// `burnBlocked` burns only accounts denied by the current transfer-sender policy.
#[tokio::test]
async fn b20_burn_blocked_requires_blocked_account() {
    let (mut env, token) = policy_token_env().await;
    let burn_bob = IB20::burnBlockedCall { from: BerylTestEnv::bob(), amount: TRANSFER_AMOUNT };

    let seed_bob =
        env.call_tx(token, IB20::transferCall { to: BerylTestEnv::bob(), amount: SEED_AMOUNT });
    let grant_burn_blocked = env.call_tx(
        token,
        IB20::grantRoleCall {
            role: B20TokenRole::BurnBlocked.id(),
            account: BerylTestEnv::alice(),
        },
    );
    let block = env.build_block(vec![seed_bob, grant_burn_blocked]).await;
    assert!(env.user_tx_succeeded(&block, 0), "seeding bob must succeed");
    assert!(env.user_tx_succeeded(&block, 1), "BURN_BLOCKED_ROLE grant must succeed");
    env.assert_balance(token, BerylTestEnv::bob(), 100_000);

    let not_blocked = env.call_tx(token, burn_bob.clone());
    let block = env.build_block(vec![not_blocked]).await;
    assert!(
        !env.user_tx_succeeded(&block, 0),
        "burnBlocked must revert while account is allowed by the sender policy"
    );
    env.assert_balance(token, BerylTestEnv::bob(), 100_000);

    let wire_sender_block =
        env.call_tx(token, update_sender_policy_call(PolicyRegistryStorage::ALWAYS_BLOCK_ID));
    let block = env.build_block(vec![wire_sender_block]).await;
    assert!(env.user_tx_succeeded(&block, 0), "sender updatePolicy must succeed");

    let burned = env.call_tx(token, burn_bob);
    let block = env.build_block(vec![burned]).await;
    assert!(env.user_tx_succeeded(&block, 0), "burnBlocked must burn blocked account");
    env.assert_balance(token, BerylTestEnv::bob(), 99_999);

    env.derive().await;
}

/// Activates `B20_ASSET` and `POLICY_REGISTRY`, then creates the default B-20 token.
async fn policy_token_env() -> (BerylTestEnv, Address) {
    let mut env = BerylTestEnv::with_features(&[
        BerylTestEnv::b20_asset_feature(),
        BerylTestEnv::policy_registry_feature(),
    ])
    .await;
    let token = env.b20_token_address();
    env.create_token(token, env.create_b20_token_tx()).await;
    (env, token)
}

/// `updatePolicy` call that wires `TransferSender` to `policy_id`.
const fn update_sender_policy_call(policy_id: u64) -> IB20::updatePolicyCall {
    IB20::updatePolicyCall {
        policyScope: B20PolicyType::TransferSender.id(),
        newPolicyId: policy_id,
    }
}
