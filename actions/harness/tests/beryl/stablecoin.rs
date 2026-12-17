//! Stablecoin B-20 precompile action tests across the Base Beryl boundary.

use alloy_primitives::{Address, Bytes, U256};
use alloy_sol_types::{SolCall, SolEvent, SolValue};
use base_common_precompiles::{
    B20_MAX_SUPPLY_CAP, B20FactoryStorage, B20TokenRole, IB20, IB20Factory, IB20Stablecoin,
};

use crate::{
    env::BerylTestEnv,
    test_helpers::{StaticcallCase, assert_staticcall_cases, word_from_address},
};

#[tokio::test]
async fn stablecoin_creation_initializes_currency_and_factory_views() {
    let (mut env, token) = stablecoin_env().await;

    assert_staticcall_cases(
        &mut env,
        B20FactoryStorage::ADDRESS,
        vec![
            StaticcallCase::word(
                "getB20Address(STABLECOIN)",
                IB20Factory::getB20AddressCall {
                    variant: IB20Factory::B20Variant::STABLECOIN,
                    sender: BerylTestEnv::alice(),
                    salt: BerylTestEnv::b20_stablecoin_salt(),
                }
                .abi_encode(),
                word_from_address(token),
            ),
            StaticcallCase::word(
                "isB20(stablecoin)",
                IB20Factory::isB20Call { token }.abi_encode(),
                U256::ONE,
            ),
            StaticcallCase::word(
                "isB20Initialized(stablecoin)",
                IB20Factory::isB20InitializedCall { token }.abi_encode(),
                U256::ONE,
            ),
        ],
    )
    .await;

    assert_staticcall_cases(
        &mut env,
        token,
        vec![
            StaticcallCase::string(
                "currency",
                IB20Stablecoin::currencyCall {}.abi_encode(),
                BerylTestEnv::B20_STABLECOIN_CURRENCY,
            ),
            StaticcallCase::string(
                "name",
                IB20::nameCall {}.abi_encode(),
                BerylTestEnv::B20_STABLECOIN_NAME,
            ),
            StaticcallCase::string(
                "symbol",
                IB20::symbolCall {}.abi_encode(),
                BerylTestEnv::B20_STABLECOIN_SYMBOL,
            ),
            StaticcallCase::word(
                "decimals",
                IB20::decimalsCall {}.abi_encode(),
                U256::from(BerylTestEnv::B20_STABLECOIN_DECIMALS),
            ),
            StaticcallCase::word(
                "totalSupply",
                IB20::totalSupplyCall {}.abi_encode(),
                U256::from(BerylTestEnv::B20_INITIAL_SUPPLY),
            ),
            StaticcallCase::word(
                "balanceOf(alice)",
                IB20::balanceOfCall { account: BerylTestEnv::alice() }.abi_encode(),
                U256::from(BerylTestEnv::B20_INITIAL_SUPPLY),
            ),
            StaticcallCase::word(
                "allowance(alice,bob)",
                IB20::allowanceCall { owner: BerylTestEnv::alice(), spender: BerylTestEnv::bob() }
                    .abi_encode(),
                U256::ZERO,
            ),
            StaticcallCase::word(
                "supplyCap",
                IB20::supplyCapCall {}.abi_encode(),
                B20_MAX_SUPPLY_CAP,
            ),
            StaticcallCase::string("contractURI", IB20::contractURICall {}.abi_encode(), ""),
            StaticcallCase::word(
                "nonces(alice)",
                IB20::noncesCall { owner: BerylTestEnv::alice() }.abi_encode(),
                U256::ZERO,
            ),
        ],
    )
    .await;

    env.derive().await;
}

#[tokio::test]
async fn stablecoin_inherited_b20_operations_update_state_and_emit_events() {
    let (mut env, token) = stablecoin_env().await;

    let grant_mint_role = env.call_tx(
        token,
        IB20::grantRoleCall { role: B20TokenRole::Mint.id(), account: BerylTestEnv::alice() },
    );
    let grant_burn_role = env.call_tx(
        token,
        IB20::grantRoleCall { role: B20TokenRole::Burn.id(), account: BerylTestEnv::alice() },
    );
    let block = env.build_block(vec![grant_mint_role, grant_burn_role]).await;
    assert!(env.user_tx_succeeded(&block, 0), "MINT_ROLE grant must succeed");
    assert!(env.user_tx_succeeded(&block, 1), "BURN_ROLE grant must succeed");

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
    let mint_to_carol =
        env.call_tx(token, IB20::mintCall { to: BerylTestEnv::carol(), amount: U256::from(30) });
    let burn_from_alice = env.call_tx(token, IB20::burnCall { amount: U256::from(5) });
    let block = env
        .build_block(vec![
            transfer_to_bob,
            approve_bob,
            transfer_from_alice_to_carol,
            mint_to_carol,
            burn_from_alice,
        ])
        .await;

    for index in 0..5 {
        assert!(
            env.user_tx_succeeded(&block, index),
            "stablecoin inherited B-20 mutation {index} must succeed"
        );
    }
    env.assert_transfer_log(
        &block,
        0,
        token,
        BerylTestEnv::alice(),
        BerylTestEnv::bob(),
        BerylTestEnv::B20_BOB_TRANSFER,
    );
    env.assert_approval_log(
        &block,
        1,
        token,
        BerylTestEnv::alice(),
        BerylTestEnv::bob(),
        BerylTestEnv::B20_BOB_ALLOWANCE,
    );
    env.assert_transfer_log(
        &block,
        2,
        token,
        BerylTestEnv::alice(),
        BerylTestEnv::carol(),
        BerylTestEnv::B20_TRANSFER_FROM_CAROL,
    );
    env.assert_transfer_log(&block, 3, token, Address::ZERO, BerylTestEnv::carol(), 30);
    env.assert_transfer_log(&block, 4, token, BerylTestEnv::alice(), Address::ZERO, 5);
    env.assert_total_supply(token, BerylTestEnv::B20_INITIAL_SUPPLY + 25);
    env.assert_balances(
        token,
        BerylTestEnv::B20_INITIAL_SUPPLY
            - BerylTestEnv::B20_BOB_TRANSFER
            - BerylTestEnv::B20_TRANSFER_FROM_CAROL
            - 5,
        BerylTestEnv::B20_BOB_TRANSFER,
        BerylTestEnv::B20_TRANSFER_FROM_CAROL + 30,
    );
    env.assert_allowance(
        token,
        BerylTestEnv::alice(),
        BerylTestEnv::bob(),
        BerylTestEnv::B20_BOB_ALLOWANCE - BerylTestEnv::B20_TRANSFER_FROM_CAROL,
    );

    env.derive().await;
}

#[tokio::test]
async fn stablecoin_calls_succeed_while_stablecoin_feature_is_deactivated() {
    let (mut env, token) = stablecoin_env().await;

    let (probe, deploy_probe) = env.deploy_staticcall_probe_tx(token);
    let block = env.build_block(vec![deploy_probe]).await;
    assert!(env.user_tx_succeeded(&block, 0), "stablecoin probe must deploy");

    let deactivate_stablecoin = env.deactivate_feature_tx(BerylTestEnv::b20_stablecoin_feature());
    let block = env.build_block(vec![deactivate_stablecoin]).await;
    assert!(env.user_tx_succeeded(&block, 0), "B20_STABLECOIN deactivation must succeed");

    let probe_while_deactivated = env
        .call_staticcall_probe_tx(probe, Bytes::from(IB20Stablecoin::currencyCall {}.abi_encode()));
    let block = env.build_block(vec![probe_while_deactivated]).await;
    assert!(env.user_tx_succeeded(&block, 0), "probe transaction must succeed");
    assert!(
        env.probe_call_succeeded(probe),
        "currency() staticcall must succeed on existing token even when B20_STABLECOIN is deactivated"
    );

    let transfer_while_deactivated =
        env.call_tx(token, IB20::transferCall { to: BerylTestEnv::bob(), amount: U256::ONE });
    let block = env.build_block(vec![transfer_while_deactivated]).await;
    assert!(
        env.user_tx_succeeded(&block, 0),
        "existing stablecoin transfer must succeed even when B20_STABLECOIN is deactivated"
    );
    env.assert_transfer_log(&block, 0, token, BerylTestEnv::alice(), BerylTestEnv::bob(), 1);
    env.assert_balances(token, BerylTestEnv::B20_INITIAL_SUPPLY - 1, 1, 0);

    env.derive().await;
}

#[tokio::test]
async fn stablecoin_creation_reverts_for_invalid_currency() {
    let mut env = BerylTestEnv::with_features(&[BerylTestEnv::b20_stablecoin_feature()]).await;
    let token = env.b20_stablecoin_address();

    let lowercase_currency = IB20Factory::B20StablecoinCreateParams {
        currency: "usd".to_string(),
        ..BerylTestEnv::b20_stablecoin_params()
    };
    let invalid_currency = env.create_b20_tx(
        IB20Factory::B20Variant::STABLECOIN,
        BerylTestEnv::b20_stablecoin_salt(),
        lowercase_currency.abi_encode().into(),
        Vec::new(),
    );
    let block = env.build_block(vec![invalid_currency]).await;

    assert!(!env.user_tx_succeeded(&block, 0), "lowercase stablecoin currency must revert");
    assert!(!env.sequencer.has_code(token), "invalid stablecoin creation must not deploy code");
    assert_eq!(
        env.b20_total_supply(token),
        U256::ZERO,
        "invalid stablecoin creation must not initialize supply"
    );

    env.derive().await;
}

/// Activates `B20_STABLECOIN`, then creates the stablecoin and checks its `B20Created` event.
async fn stablecoin_env() -> (BerylTestEnv, Address) {
    let mut env = BerylTestEnv::with_features(&[BerylTestEnv::b20_stablecoin_feature()]).await;
    let token = env.b20_stablecoin_address();
    let block = env.create_token(token, env.create_b20_stablecoin_tx()).await;
    let variant_params = IB20Factory::B20StablecoinEventParams {
        version: 1,
        currency: BerylTestEnv::B20_STABLECOIN_CURRENCY.to_string(),
    }
    .abi_encode();
    env.assert_log(
        &block,
        0,
        B20FactoryStorage::ADDRESS,
        IB20Factory::B20Created {
            token,
            variant: IB20Factory::B20Variant::STABLECOIN,
            name: BerylTestEnv::B20_STABLECOIN_NAME.to_string(),
            symbol: BerylTestEnv::B20_STABLECOIN_SYMBOL.to_string(),
            decimals: BerylTestEnv::B20_STABLECOIN_DECIMALS,
            variantParams: variant_params.into(),
        }
        .encode_log_data(),
    );
    (env, token)
}
