//! B-20 precompile action tests across the Base Beryl boundary.

use alloy_primitives::{Address, B256, FixedBytes, U256, keccak256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::{SolCall, SolEvent, SolValue};
use base_action_harness::TEST_ACCOUNT_KEY;
use base_common_precompiles::{B20_MAX_SUPPLY_CAP, B20TokenRole, IB20};

use crate::{
    env::BerylTestEnv,
    test_helpers::{StaticcallCase, assert_staticcall_cases},
};

const PERMIT_TYPE: &[u8] =
    b"Permit(address owner,address spender,uint256 value,uint256 nonce,uint256 deadline)";
const DOMAIN_TYPE: &[u8] =
    b"EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)";
const DOMAIN_VERSION: &[u8] = b"1";
const MEMO_TRANSFER: B256 = B256::repeat_byte(0x10);
const MEMO_TRANSFER_FROM: B256 = B256::repeat_byte(0x11);
const MEMO_MINT: B256 = B256::repeat_byte(0x12);
const MEMO_BURN: B256 = B256::repeat_byte(0x13);

#[tokio::test]
async fn b20_transfers_update_balances_and_emit_events() {
    let (mut env, token) = b20_token_env().await;

    let transfer_to_bob = env.call_tx(
        token,
        IB20::transferCall {
            to: BerylTestEnv::bob(),
            amount: U256::from(BerylTestEnv::B20_BOB_TRANSFER),
        },
    );
    let block = env.build_block(vec![transfer_to_bob]).await;

    assert!(env.user_tx_succeeded(&block, 0), "Alice transfer transaction must succeed");
    env.assert_transfer_log(
        &block,
        0,
        token,
        BerylTestEnv::alice(),
        BerylTestEnv::bob(),
        BerylTestEnv::B20_BOB_TRANSFER,
    );
    env.assert_total_supply(token, BerylTestEnv::B20_INITIAL_SUPPLY);
    env.assert_balances(
        token,
        BerylTestEnv::B20_INITIAL_SUPPLY - BerylTestEnv::B20_BOB_TRANSFER,
        BerylTestEnv::B20_BOB_TRANSFER,
        0,
    );

    let transfer_to_carol = env.bob_call_tx(
        token,
        IB20::transferCall {
            to: BerylTestEnv::carol(),
            amount: U256::from(BerylTestEnv::B20_CAROL_TRANSFER),
        },
    );
    let block = env.build_block(vec![transfer_to_carol]).await;

    assert!(env.user_tx_succeeded(&block, 0), "Bob transfer transaction must succeed");
    env.assert_transfer_log(
        &block,
        0,
        token,
        BerylTestEnv::bob(),
        BerylTestEnv::carol(),
        BerylTestEnv::B20_CAROL_TRANSFER,
    );
    env.assert_total_supply(token, BerylTestEnv::B20_INITIAL_SUPPLY);
    env.assert_balances(
        token,
        BerylTestEnv::B20_INITIAL_SUPPLY - BerylTestEnv::B20_BOB_TRANSFER,
        BerylTestEnv::B20_BOB_TRANSFER - BerylTestEnv::B20_CAROL_TRANSFER,
        BerylTestEnv::B20_CAROL_TRANSFER,
    );

    env.derive().await;
}

#[tokio::test]
async fn b20_transfer_reverts_when_sender_balance_is_insufficient() {
    let (mut env, token) = b20_token_env().await;

    let transfer_to_bob = env.call_tx(
        token,
        IB20::transferCall {
            to: BerylTestEnv::bob(),
            amount: U256::from(BerylTestEnv::B20_BOB_TRANSFER),
        },
    );
    let block = env.build_block(vec![transfer_to_bob]).await;
    assert!(env.user_tx_succeeded(&block, 0), "Alice transfer transaction must succeed");

    let overdraw_amount = U256::from(BerylTestEnv::B20_BOB_TRANSFER + 1);
    let overdraw = env.bob_call_tx(
        token,
        IB20::transferCall { to: BerylTestEnv::carol(), amount: overdraw_amount },
    );
    let block = env.build_block(vec![overdraw]).await;

    assert!(!env.user_tx_succeeded(&block, 0), "Bob overdraw transfer must revert");
    let overdraw_log = IB20::Transfer {
        from: BerylTestEnv::bob(),
        to: BerylTestEnv::carol(),
        amount: overdraw_amount,
    }
    .encode_log_data();
    assert!(
        !env.log_emitted(&block, 0, token, &overdraw_log),
        "failed overdraw transfer must not emit a Transfer event"
    );
    env.assert_balances(
        token,
        BerylTestEnv::B20_INITIAL_SUPPLY - BerylTestEnv::B20_BOB_TRANSFER,
        BerylTestEnv::B20_BOB_TRANSFER,
        0,
    );

    env.derive().await;
}

#[tokio::test]
async fn b20_approval_and_transfer_from_update_allowance() {
    let (mut env, token) = b20_token_env().await;

    let approve_bob = env.call_tx(
        token,
        IB20::approveCall {
            spender: BerylTestEnv::bob(),
            amount: U256::from(BerylTestEnv::B20_BOB_ALLOWANCE),
        },
    );
    let block = env.build_block(vec![approve_bob]).await;

    assert!(env.user_tx_succeeded(&block, 0), "Alice approval transaction must succeed");
    env.assert_approval_log(
        &block,
        0,
        token,
        BerylTestEnv::alice(),
        BerylTestEnv::bob(),
        BerylTestEnv::B20_BOB_ALLOWANCE,
    );
    env.assert_allowance(
        token,
        BerylTestEnv::alice(),
        BerylTestEnv::bob(),
        BerylTestEnv::B20_BOB_ALLOWANCE,
    );

    let transfer_from_alice_to_carol = env.bob_call_tx(
        token,
        IB20::transferFromCall {
            from: BerylTestEnv::alice(),
            to: BerylTestEnv::carol(),
            amount: U256::from(BerylTestEnv::B20_TRANSFER_FROM_CAROL),
        },
    );
    let block = env.build_block(vec![transfer_from_alice_to_carol]).await;

    assert!(env.user_tx_succeeded(&block, 0), "Bob transferFrom transaction must succeed");
    env.assert_transfer_log(
        &block,
        0,
        token,
        BerylTestEnv::alice(),
        BerylTestEnv::carol(),
        BerylTestEnv::B20_TRANSFER_FROM_CAROL,
    );
    env.assert_balances(
        token,
        BerylTestEnv::B20_INITIAL_SUPPLY - BerylTestEnv::B20_TRANSFER_FROM_CAROL,
        0,
        BerylTestEnv::B20_TRANSFER_FROM_CAROL,
    );
    env.assert_allowance(
        token,
        BerylTestEnv::alice(),
        BerylTestEnv::bob(),
        BerylTestEnv::B20_BOB_ALLOWANCE - BerylTestEnv::B20_TRANSFER_FROM_CAROL,
    );
    env.assert_total_supply(token, BerylTestEnv::B20_INITIAL_SUPPLY);

    env.derive().await;
}

#[tokio::test]
async fn b20_staticcall_abi_returns_storage_values() {
    let (mut env, token) = b20_token_env().await;

    let transfer_to_bob = env.call_tx(
        token,
        IB20::transferCall {
            to: BerylTestEnv::bob(),
            amount: U256::from(BerylTestEnv::B20_BOB_TRANSFER),
        },
    );
    let approve_bob = env.call_tx(
        token,
        IB20::approveCall {
            spender: BerylTestEnv::bob(),
            amount: U256::from(BerylTestEnv::B20_BOB_ALLOWANCE),
        },
    );
    let transfer_from_alice_to_carol = env.bob_call_tx(
        token,
        IB20::transferFromCall {
            from: BerylTestEnv::alice(),
            to: BerylTestEnv::carol(),
            amount: U256::from(BerylTestEnv::B20_TRANSFER_FROM_CAROL),
        },
    );
    let block =
        env.build_block(vec![transfer_to_bob, approve_bob, transfer_from_alice_to_carol]).await;
    assert!(env.user_tx_succeeded(&block, 0), "Alice transfer transaction must succeed");
    assert!(env.user_tx_succeeded(&block, 1), "Alice approval transaction must succeed");
    assert!(env.user_tx_succeeded(&block, 2), "Bob transferFrom transaction must succeed");

    assert_staticcall_cases(
        &mut env,
        token,
        vec![
            StaticcallCase::word(
                "totalSupply",
                IB20::totalSupplyCall {}.abi_encode(),
                U256::from(BerylTestEnv::B20_INITIAL_SUPPLY),
            ),
            StaticcallCase::word(
                "balanceOf(alice)",
                IB20::balanceOfCall { account: BerylTestEnv::alice() }.abi_encode(),
                U256::from(
                    BerylTestEnv::B20_INITIAL_SUPPLY
                        - BerylTestEnv::B20_BOB_TRANSFER
                        - BerylTestEnv::B20_TRANSFER_FROM_CAROL,
                ),
            ),
            StaticcallCase::word(
                "balanceOf(bob)",
                IB20::balanceOfCall { account: BerylTestEnv::bob() }.abi_encode(),
                U256::from(BerylTestEnv::B20_BOB_TRANSFER),
            ),
            StaticcallCase::word(
                "balanceOf(carol)",
                IB20::balanceOfCall { account: BerylTestEnv::carol() }.abi_encode(),
                U256::from(BerylTestEnv::B20_TRANSFER_FROM_CAROL),
            ),
            StaticcallCase::word(
                "allowance(alice, bob)",
                IB20::allowanceCall { owner: BerylTestEnv::alice(), spender: BerylTestEnv::bob() }
                    .abi_encode(),
                U256::from(BerylTestEnv::B20_BOB_ALLOWANCE - BerylTestEnv::B20_TRANSFER_FROM_CAROL),
            ),
            StaticcallCase::word(
                "decimals",
                IB20::decimalsCall {}.abi_encode(),
                U256::from(BerylTestEnv::B20_DECIMALS),
            ),
        ],
    )
    .await;

    env.derive().await;
}

#[tokio::test]
async fn b20_transfer_succeeds_while_token_feature_is_deactivated() {
    let (mut env, token) = b20_token_env().await;

    let deactivate_b20 = env.deactivate_feature_tx(BerylTestEnv::b20_asset_feature());
    let block = env.build_block(vec![deactivate_b20]).await;

    assert!(env.user_tx_succeeded(&block, 0), "B20_ASSET deactivation must succeed");

    let transfer_while_deactivated =
        env.call_tx(token, IB20::transferCall { to: BerylTestEnv::bob(), amount: U256::from(1) });
    let block = env.build_block(vec![transfer_while_deactivated]).await;

    assert!(
        env.user_tx_succeeded(&block, 0),
        "existing token transfer must succeed even when B20_ASSET is deactivated"
    );
    env.assert_transfer_log(&block, 0, token, BerylTestEnv::alice(), BerylTestEnv::bob(), 1);
    env.assert_balances(token, BerylTestEnv::B20_INITIAL_SUPPLY - 1, 1, 0);
    env.assert_total_supply(token, BerylTestEnv::B20_INITIAL_SUPPLY);

    env.derive().await;
}

#[tokio::test]
async fn b20_staticcall_abi_covers_all_read_methods() {
    let (mut env, token) = b20_token_env().await;

    let approve_bob = env.call_tx(
        token,
        IB20::approveCall {
            spender: BerylTestEnv::bob(),
            amount: U256::from(BerylTestEnv::B20_BOB_ALLOWANCE),
        },
    );
    let block = env.build_block(vec![approve_bob]).await;
    assert!(env.user_tx_succeeded(&block, 0), "Alice approval transaction must succeed");

    let domain_sep = domain_separator(env.chain_id(), token, BerylTestEnv::B20_NAME);
    let eip712_domain = IB20::eip712DomainReturn {
        fields: FixedBytes::<1>::from([0x0f]), // name + version + chainId + verifyingContract
        name: BerylTestEnv::B20_NAME.to_string(),
        version: "1".to_string(),
        chainId: U256::from(env.chain_id()),
        verifyingContract: token,
        salt: B256::ZERO,
        extensions: Vec::new(),
    };
    assert_staticcall_cases(
        &mut env,
        token,
        vec![
            StaticcallCase::string("name", IB20::nameCall {}.abi_encode(), BerylTestEnv::B20_NAME),
            StaticcallCase::string(
                "symbol",
                IB20::symbolCall {}.abi_encode(),
                BerylTestEnv::B20_SYMBOL,
            ),
            StaticcallCase::word(
                "decimals",
                IB20::decimalsCall {}.abi_encode(),
                U256::from(BerylTestEnv::B20_DECIMALS),
            ),
            StaticcallCase::word(
                "totalSupply",
                IB20::totalSupplyCall {}.abi_encode(),
                U256::from(BerylTestEnv::B20_INITIAL_SUPPLY),
            ),
            StaticcallCase::word(
                "balanceOf",
                IB20::balanceOfCall { account: BerylTestEnv::alice() }.abi_encode(),
                U256::from(BerylTestEnv::B20_INITIAL_SUPPLY),
            ),
            StaticcallCase::word(
                "allowance",
                IB20::allowanceCall { owner: BerylTestEnv::alice(), spender: BerylTestEnv::bob() }
                    .abi_encode(),
                U256::from(BerylTestEnv::B20_BOB_ALLOWANCE),
            ),
            StaticcallCase::returndata(
                "pausedFeatures",
                IB20::pausedFeaturesCall {}.abi_encode(),
                IB20::pausedFeaturesCall::abi_encode_returns(&Vec::new()),
            ),
            StaticcallCase::word(
                "isPaused",
                IB20::isPausedCall { feature: IB20::PausableFeature::TRANSFER }.abi_encode(),
                U256::ZERO,
            ),
            StaticcallCase::word(
                "supplyCap",
                IB20::supplyCapCall {}.abi_encode(),
                B20_MAX_SUPPLY_CAP,
            ),
            StaticcallCase::bytes32(
                "DOMAIN_SEPARATOR",
                IB20::DOMAIN_SEPARATORCall {}.abi_encode(),
                domain_sep,
            ),
            StaticcallCase::word(
                "nonces",
                IB20::noncesCall { owner: BerylTestEnv::alice() }.abi_encode(),
                U256::ZERO,
            ),
            StaticcallCase::returndata(
                "eip712Domain",
                IB20::eip712DomainCall {}.abi_encode(),
                IB20::eip712DomainCall::abi_encode_returns(&eip712_domain),
            ),
            StaticcallCase::string("contractURI", IB20::contractURICall {}.abi_encode(), ""),
        ],
    )
    .await;

    env.derive().await;
}

#[tokio::test]
async fn b20_role_lifecycle_updates_state_and_emits_events() {
    let (mut env, token) = b20_token_env().await;

    assert_staticcall_cases(
        &mut env,
        token,
        vec![
            StaticcallCase::bytes32(
                "DEFAULT_ADMIN_ROLE",
                IB20::DEFAULT_ADMIN_ROLECall {}.abi_encode(),
                B20TokenRole::DefaultAdmin.id(),
            ),
            StaticcallCase::bytes32(
                "MINT_ROLE",
                IB20::MINT_ROLECall {}.abi_encode(),
                B20TokenRole::Mint.id(),
            ),
            StaticcallCase::word(
                "hasRole(default admin, alice)",
                IB20::hasRoleCall {
                    role: B20TokenRole::DefaultAdmin.id(),
                    account: BerylTestEnv::alice(),
                }
                .abi_encode(),
                U256::ONE,
            ),
            StaticcallCase::bytes32(
                "getRoleAdmin(MINT_ROLE)",
                IB20::getRoleAdminCall { role: B20TokenRole::Mint.id() }.abi_encode(),
                B20TokenRole::DefaultAdmin.id(),
            ),
        ],
    )
    .await;

    let grant_bob = env.call_tx(
        token,
        IB20::grantRoleCall { role: B20TokenRole::Mint.id(), account: BerylTestEnv::bob() },
    );
    let block = env.build_block(vec![grant_bob]).await;
    assert!(env.user_tx_succeeded(&block, 0), "grantRole must succeed");
    env.assert_log(
        &block,
        0,
        token,
        IB20::RoleGranted {
            role: B20TokenRole::Mint.id(),
            account: BerylTestEnv::bob(),
            sender: BerylTestEnv::alice(),
        }
        .encode_log_data(),
    );
    assert_staticcall_cases(
        &mut env,
        token,
        vec![StaticcallCase::word(
            "hasRole(MINT_ROLE, bob)",
            IB20::hasRoleCall { role: B20TokenRole::Mint.id(), account: BerylTestEnv::bob() }
                .abi_encode(),
            U256::ONE,
        )],
    )
    .await;

    let revoke_bob = env.call_tx(
        token,
        IB20::revokeRoleCall { role: B20TokenRole::Mint.id(), account: BerylTestEnv::bob() },
    );
    let block = env.build_block(vec![revoke_bob]).await;
    assert!(env.user_tx_succeeded(&block, 0), "revokeRole must succeed");
    env.assert_log(
        &block,
        0,
        token,
        IB20::RoleRevoked {
            role: B20TokenRole::Mint.id(),
            account: BerylTestEnv::bob(),
            sender: BerylTestEnv::alice(),
        }
        .encode_log_data(),
    );

    let grant_alice_mint = env.call_tx(
        token,
        IB20::grantRoleCall { role: B20TokenRole::Mint.id(), account: BerylTestEnv::alice() },
    );
    let renounce_alice_mint = env.call_tx(
        token,
        IB20::renounceRoleCall {
            role: B20TokenRole::Mint.id(),
            callerConfirmation: BerylTestEnv::alice(),
        },
    );
    let set_pause_admin = env.call_tx(
        token,
        IB20::setRoleAdminCall {
            role: B20TokenRole::Pause.id(),
            newAdminRole: B20TokenRole::Mint.id(),
        },
    );
    let renounce_last_admin = env.call_tx(token, IB20::renounceLastAdminCall {});
    let block = env
        .build_block(vec![
            grant_alice_mint,
            renounce_alice_mint,
            set_pause_admin,
            renounce_last_admin,
        ])
        .await;
    for index in 0..4 {
        assert!(env.user_tx_succeeded(&block, index), "role lifecycle tx {index} must succeed");
    }
    env.assert_log(
        &block,
        2,
        token,
        IB20::RoleAdminChanged {
            role: B20TokenRole::Pause.id(),
            previousAdminRole: B20TokenRole::DefaultAdmin.id(),
            newAdminRole: B20TokenRole::Mint.id(),
        }
        .encode_log_data(),
    );
    env.assert_log(
        &block,
        3,
        token,
        IB20::LastAdminRenounced { previousAdmin: BerylTestEnv::alice() }.encode_log_data(),
    );
    assert_staticcall_cases(
        &mut env,
        token,
        vec![
            StaticcallCase::word(
                "hasRole(MINT_ROLE, bob) after revoke",
                IB20::hasRoleCall { role: B20TokenRole::Mint.id(), account: BerylTestEnv::bob() }
                    .abi_encode(),
                U256::ZERO,
            ),
            StaticcallCase::word(
                "hasRole(MINT_ROLE, alice) after renounce",
                IB20::hasRoleCall { role: B20TokenRole::Mint.id(), account: BerylTestEnv::alice() }
                    .abi_encode(),
                U256::ZERO,
            ),
            StaticcallCase::word(
                "hasRole(DEFAULT_ADMIN_ROLE, alice) after renounceLastAdmin",
                IB20::hasRoleCall {
                    role: B20TokenRole::DefaultAdmin.id(),
                    account: BerylTestEnv::alice(),
                }
                .abi_encode(),
                U256::ZERO,
            ),
            StaticcallCase::bytes32(
                "getRoleAdmin(PAUSE_ROLE) after setRoleAdmin",
                IB20::getRoleAdminCall { role: B20TokenRole::Pause.id() }.abi_encode(),
                B20TokenRole::Mint.id(),
            ),
        ],
    )
    .await;

    env.derive().await;
}

#[tokio::test]
async fn b20_extended_mutations_update_state_and_emit_events() {
    let (mut env, token) = b20_token_env().await;
    let initial = BerylTestEnv::B20_INITIAL_SUPPLY;
    let new_cap = U256::from(initial + 1_000);
    let grant_roles = [
        B20TokenRole::Metadata,
        B20TokenRole::Mint,
        B20TokenRole::Burn,
        B20TokenRole::Pause,
        B20TokenRole::Unpause,
    ]
    .into_iter()
    .map(|role| {
        env.call_tx(token, IB20::grantRoleCall { role: role.id(), account: BerylTestEnv::alice() })
    })
    .collect();
    let block = env.build_block(grant_roles).await;

    for index in 0..5 {
        assert!(env.user_tx_succeeded(&block, index), "role grant {index} must succeed");
    }

    let transfer_with_memo = env.call_tx(
        token,
        IB20::transferWithMemoCall {
            to: BerylTestEnv::bob(),
            amount: U256::from(10),
            memo: MEMO_TRANSFER,
        },
    );
    let approve_bob = env
        .call_tx(token, IB20::approveCall { spender: BerylTestEnv::bob(), amount: U256::from(50) });
    let transfer_from_with_memo = env.bob_call_tx(
        token,
        IB20::transferFromWithMemoCall {
            from: BerylTestEnv::alice(),
            to: BerylTestEnv::carol(),
            amount: U256::from(5),
            memo: MEMO_TRANSFER_FROM,
        },
    );
    let update_supply_cap = env.call_tx(token, IB20::updateSupplyCapCall { newSupplyCap: new_cap });
    let update_name =
        env.call_tx(token, IB20::updateNameCall { newName: "Action B20 Updated".to_string() });
    let update_symbol =
        env.call_tx(token, IB20::updateSymbolCall { newSymbol: "AB20U".to_string() });
    let update_contract_uri =
        env.call_tx(token, IB20::updateContractURICall { newURI: "ipfs://action".to_string() });
    let mint =
        env.call_tx(token, IB20::mintCall { to: BerylTestEnv::alice(), amount: U256::from(20) });
    let mint_with_memo = env.call_tx(
        token,
        IB20::mintWithMemoCall { to: BerylTestEnv::bob(), amount: U256::from(30), memo: MEMO_MINT },
    );
    let burn = env.call_tx(token, IB20::burnCall { amount: U256::from(2) });
    let burn_with_memo =
        env.call_tx(token, IB20::burnWithMemoCall { amount: U256::from(3), memo: MEMO_BURN });
    let pause =
        env.call_tx(token, IB20::pauseCall { features: vec![IB20::PausableFeature::TRANSFER] });
    let unpause =
        env.call_tx(token, IB20::unpauseCall { features: vec![IB20::PausableFeature::TRANSFER] });

    let block = env
        .build_block(vec![
            transfer_with_memo,
            approve_bob,
            transfer_from_with_memo,
            update_supply_cap,
            update_name,
            update_symbol,
            update_contract_uri,
            mint,
            mint_with_memo,
            burn,
            burn_with_memo,
            pause,
            unpause,
        ])
        .await;

    for index in 0..13 {
        assert!(env.user_tx_succeeded(&block, index), "B-20 mutation {index} must succeed");
    }

    env.assert_log(
        &block,
        0,
        token,
        IB20::Memo { caller: BerylTestEnv::alice(), memo: MEMO_TRANSFER }.encode_log_data(),
    );
    env.assert_log(
        &block,
        2,
        token,
        IB20::Memo { caller: BerylTestEnv::bob(), memo: MEMO_TRANSFER_FROM }.encode_log_data(),
    );
    env.assert_log(
        &block,
        3,
        token,
        IB20::SupplyCapUpdated {
            updater: BerylTestEnv::alice(),
            oldSupplyCap: B20_MAX_SUPPLY_CAP,
            newSupplyCap: new_cap,
        }
        .encode_log_data(),
    );
    env.assert_log(
        &block,
        4,
        token,
        IB20::NameUpdated {
            updater: BerylTestEnv::alice(),
            newName: "Action B20 Updated".to_string(),
        }
        .encode_log_data(),
    );
    env.assert_log(
        &block,
        5,
        token,
        IB20::SymbolUpdated { updater: BerylTestEnv::alice(), newSymbol: "AB20U".to_string() }
            .encode_log_data(),
    );
    env.assert_log(&block, 6, token, IB20::ContractURIUpdated {}.encode_log_data());
    env.assert_log(
        &block,
        8,
        token,
        IB20::Memo { caller: BerylTestEnv::alice(), memo: MEMO_MINT }.encode_log_data(),
    );
    env.assert_log(
        &block,
        10,
        token,
        IB20::Memo { caller: BerylTestEnv::alice(), memo: MEMO_BURN }.encode_log_data(),
    );
    env.assert_log(
        &block,
        11,
        token,
        IB20::Paused {
            updater: BerylTestEnv::alice(),
            features: vec![IB20::PausableFeature::TRANSFER],
        }
        .encode_log_data(),
    );
    env.assert_log(
        &block,
        12,
        token,
        IB20::Unpaused {
            updater: BerylTestEnv::alice(),
            features: vec![IB20::PausableFeature::TRANSFER],
        }
        .encode_log_data(),
    );

    env.assert_total_supply(token, initial + 20 + 30 - 2 - 3);
    env.assert_allowance(token, BerylTestEnv::alice(), BerylTestEnv::bob(), 45);

    let zero_mint =
        env.call_tx(token, IB20::mintCall { to: BerylTestEnv::alice(), amount: U256::ZERO });
    let zero_burn = env.call_tx(token, IB20::burnCall { amount: U256::ZERO });
    let block = env.build_block(vec![zero_mint, zero_burn]).await;

    for index in 0..2 {
        assert!(
            env.user_tx_succeeded(&block, index),
            "zero-amount B-20 mutation {index} must succeed (zero-amount ops are valid per ERC-20)"
        );
    }
    env.assert_total_supply(token, initial + 20 + 30 - 2 - 3);

    assert_staticcall_cases(
        &mut env,
        token,
        vec![
            StaticcallCase::returndata(
                "pausedFeatures after unpause",
                IB20::pausedFeaturesCall {}.abi_encode(),
                IB20::pausedFeaturesCall::abi_encode_returns(&Vec::new()),
            ),
            StaticcallCase::word(
                "supplyCap after update",
                IB20::supplyCapCall {}.abi_encode(),
                new_cap,
            ),
            StaticcallCase::string(
                "name after update",
                IB20::nameCall {}.abi_encode(),
                "Action B20 Updated",
            ),
            StaticcallCase::string(
                "symbol after update",
                IB20::symbolCall {}.abi_encode(),
                "AB20U",
            ),
            StaticcallCase::string(
                "contractURI after update",
                IB20::contractURICall {}.abi_encode(),
                "ipfs://action",
            ),
        ],
    )
    .await;

    env.derive().await;
}

#[tokio::test]
async fn b20_permit_updates_allowance_and_nonce() {
    let (mut env, token) = b20_token_env().await;
    let value = U256::from(123);
    let domain_sep = domain_separator(env.chain_id(), token, BerylTestEnv::B20_NAME);

    let permit = env.call_tx(
        token,
        permit_call(domain_sep, BerylTestEnv::alice(), value, U256::ZERO, U256::MAX),
    );
    let block = env.build_block(vec![permit]).await;

    assert!(env.user_tx_succeeded(&block, 0), "permit() transaction must succeed");
    env.assert_approval_log(&block, 0, token, BerylTestEnv::alice(), BerylTestEnv::bob(), 123);
    env.assert_allowance(token, BerylTestEnv::alice(), BerylTestEnv::bob(), 123);
    assert_staticcall_cases(
        &mut env,
        token,
        vec![StaticcallCase::word(
            "nonces after permit",
            IB20::noncesCall { owner: BerylTestEnv::alice() }.abi_encode(),
            U256::ONE,
        )],
    )
    .await;

    env.derive().await;
}

#[tokio::test]
async fn b20_permit_rejects_replay_expired_and_wrong_signature() {
    let (mut env, token) = b20_token_env().await;
    let value = U256::from(123);
    let domain_sep = domain_separator(env.chain_id(), token, BerylTestEnv::B20_NAME);
    let valid_permit = permit_call(domain_sep, BerylTestEnv::alice(), value, U256::ZERO, U256::MAX);

    let valid = env.call_tx(token, valid_permit.clone());
    let block = env.build_block(vec![valid]).await;
    assert!(env.user_tx_succeeded(&block, 0), "initial permit must succeed");
    env.assert_allowance(token, BerylTestEnv::alice(), BerylTestEnv::bob(), 123);

    let replay = env.call_tx(token, valid_permit);
    let expired = env.call_tx(
        token,
        permit_call(domain_sep, BerylTestEnv::alice(), U256::from(456), U256::ONE, U256::ZERO),
    );
    // Signed over Bob as owner but submitted for Alice, so the recovered signer mismatches.
    let mut wrong_signature =
        permit_call(domain_sep, BerylTestEnv::bob(), U256::from(789), U256::ONE, U256::MAX);
    wrong_signature.owner = BerylTestEnv::alice();
    let wrong_signature = env.call_tx(token, wrong_signature);
    let block = env.build_block(vec![replay, expired, wrong_signature]).await;

    for index in 0..3 {
        assert!(!env.user_tx_succeeded(&block, index), "invalid permit {index} must revert");
    }
    env.assert_allowance(token, BerylTestEnv::alice(), BerylTestEnv::bob(), 123);
    assert_staticcall_cases(
        &mut env,
        token,
        vec![StaticcallCase::word(
            "nonces after invalid permits",
            IB20::noncesCall { owner: BerylTestEnv::alice() }.abi_encode(),
            U256::ONE,
        )],
    )
    .await;

    env.derive().await;
}

/// Activates `B20_ASSET` and creates the default B-20 token with the initial supply minted to
/// Alice.
async fn b20_token_env() -> (BerylTestEnv, Address) {
    let mut env = BerylTestEnv::with_features(&[BerylTestEnv::b20_asset_feature()]).await;
    let token = env.b20_token_address();
    env.create_token(token, env.create_b20_token_tx()).await;
    (env, token)
}

/// Builds a `permit` call approving Bob for `value`, signed by the test account over a permit
/// whose owner is `signed_owner`.
fn permit_call(
    domain_sep: B256,
    signed_owner: Address,
    value: U256,
    nonce: U256,
    deadline: U256,
) -> IB20::permitCall {
    let spender = BerylTestEnv::bob();
    let struct_hash = keccak256(
        (keccak256(PERMIT_TYPE), signed_owner, spender, value, nonce, deadline).abi_encode(),
    );

    let mut digest = [0u8; 66];
    digest[0] = 0x19;
    digest[1] = 0x01;
    digest[2..34].copy_from_slice(domain_sep.as_slice());
    digest[34..66].copy_from_slice(struct_hash.as_slice());

    let signer = PrivateKeySigner::from_bytes(&TEST_ACCOUNT_KEY).expect("valid test signer");
    let sig = signer.sign_hash_sync(&keccak256(digest)).expect("permit signing must succeed");
    IB20::permitCall {
        owner: signed_owner,
        spender,
        value,
        deadline,
        v: if sig.v() { 28 } else { 27 },
        r: B256::from(sig.r().to_be_bytes::<32>()),
        s: B256::from(sig.s().to_be_bytes::<32>()),
    }
}

fn domain_separator(chain_id: u64, token: Address, name: &str) -> B256 {
    let domain_typehash = keccak256(DOMAIN_TYPE);
    let name_hash = keccak256(name.as_bytes());
    let version_hash = keccak256(DOMAIN_VERSION);
    keccak256((domain_typehash, name_hash, version_hash, U256::from(chain_id), token).abi_encode())
}
