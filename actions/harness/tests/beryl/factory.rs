//! B-20 factory precompile action tests across the Base Beryl boundary.

use alloy_primitives::{Address, Bytes, U256};
use alloy_sol_types::{SolCall, SolEvent, SolValue};
use base_common_precompiles::{B20FactoryStorage, B20Variant, IB20Factory};

use crate::{
    env::BerylTestEnv,
    test_helpers::{StaticcallCase, assert_staticcall_cases, word_from_address},
};

#[tokio::test]
async fn beryl_enables_b20_factory_precompile() {
    let mut env = BerylTestEnv::new();
    let token = env.b20_token_address();

    let pre_beryl_create = env.create_b20_token_tx();
    env.build_block(vec![pre_beryl_create]).await;

    assert!(!env.sequencer.has_code(token), "B-20 token code must not be deployed before Beryl");
    assert_eq!(
        env.b20_total_supply(token),
        U256::ZERO,
        "B-20 total supply must remain unset before Beryl"
    );

    env.build_empty_block().await;
    let activate_b20 = env.activate_feature_tx(BerylTestEnv::b20_asset_feature());
    let block = env.build_block(vec![activate_b20]).await;
    assert!(env.user_tx_succeeded(&block, 0), "B20_ASSET activation must succeed");

    env.create_token(token, env.create_b20_token_tx()).await;

    env.derive().await;
}

#[tokio::test]
async fn duplicate_b20_creation_reverts() {
    let mut env = BerylTestEnv::with_features(&[BerylTestEnv::b20_asset_feature()]).await;
    let token = env.b20_token_address();
    env.create_token(token, env.create_b20_token_tx()).await;

    let duplicate_create = env.create_b20_token_tx();
    let block = env.build_block(vec![duplicate_create]).await;

    assert!(!env.user_tx_succeeded(&block, 0), "duplicate B-20 creation must revert");
    env.assert_total_supply(token, BerylTestEnv::B20_INITIAL_SUPPLY);
    env.assert_balance(token, BerylTestEnv::alice(), BerylTestEnv::B20_INITIAL_SUPPLY);

    env.derive().await;
}

#[tokio::test]
async fn b20_creation_reverts_while_variant_feature_is_deactivated() {
    let mut env = BerylTestEnv::with_features(&[BerylTestEnv::b20_asset_feature()]).await;

    let create_first_token = env.create_b20_token_tx();
    let block = env.build_block(vec![create_first_token]).await;
    assert!(env.user_tx_succeeded(&block, 0), "first B-20 creation must succeed");

    let deactivate_b20_asset = env.deactivate_feature_tx(BerylTestEnv::b20_asset_feature());
    let block = env.build_block(vec![deactivate_b20_asset]).await;
    assert!(env.user_tx_succeeded(&block, 0), "B20_ASSET deactivation must succeed");

    let create_while_deactivated = env.create_b20_token_with_salt_tx(BerylTestEnv::ALT_SALT);
    let block = env.build_block(vec![create_while_deactivated]).await;
    assert!(
        !env.user_tx_succeeded(&block, 0),
        "B-20 creation must revert when B20_ASSET variant is deactivated"
    );

    let reactivate_b20_asset = env.activate_feature_tx(BerylTestEnv::b20_asset_feature());
    let block = env.build_block(vec![reactivate_b20_asset]).await;
    assert!(env.user_tx_succeeded(&block, 0), "B20_ASSET re-activation must succeed");

    let create_after_reactivate = env.create_b20_token_with_salt_tx(BerylTestEnv::ALT_SALT);
    let block = env.build_block(vec![create_after_reactivate]).await;
    assert!(
        env.user_tx_succeeded(&block, 0),
        "B-20 creation must succeed after B20_ASSET variant is re-activated"
    );

    env.derive().await;
}

#[tokio::test]
async fn b20_factory_views_and_events_are_available_after_beryl_activation() {
    let mut env = BerylTestEnv::with_features(&[BerylTestEnv::b20_asset_feature()]).await;
    let token = env.b20_token_address();

    let block = env.create_token(token, env.create_b20_token_tx()).await;
    env.assert_log(
        &block,
        0,
        B20FactoryStorage::ADDRESS,
        IB20Factory::B20Created {
            token,
            variant: IB20Factory::B20Variant::ASSET,
            name: BerylTestEnv::B20_NAME.to_string(),
            symbol: BerylTestEnv::B20_SYMBOL.to_string(),
            decimals: BerylTestEnv::B20_DECIMALS,
            variantParams: Bytes::new(),
        }
        .encode_log_data(),
    );

    assert_staticcall_cases(
        &mut env,
        B20FactoryStorage::ADDRESS,
        vec![
            StaticcallCase::word(
                "getB20Address() returns the deterministic token address",
                IB20Factory::getB20AddressCall {
                    variant: IB20Factory::B20Variant::ASSET,
                    sender: BerylTestEnv::alice(),
                    salt: BerylTestEnv::b20_token_salt(),
                }
                .abi_encode(),
                word_from_address(token),
            ),
            StaticcallCase::word(
                "isB20(created token)",
                IB20Factory::isB20Call { token }.abi_encode(),
                U256::ONE,
            ),
            StaticcallCase::word(
                "isB20(factory singleton)",
                IB20Factory::isB20Call { token: B20FactoryStorage::ADDRESS }.abi_encode(),
                U256::ZERO,
            ),
            StaticcallCase::word(
                "isB20Initialized(created token)",
                IB20Factory::isB20InitializedCall { token }.abi_encode(),
                U256::ONE,
            ),
            StaticcallCase::word(
                "isB20Initialized(non-token)",
                IB20Factory::isB20InitializedCall { token: Address::repeat_byte(0xab) }
                    .abi_encode(),
                U256::ZERO,
            ),
        ],
    )
    .await;

    let malformed_stablecoin_create = env.create_b20_tx(
        IB20Factory::B20Variant::STABLECOIN,
        BerylTestEnv::ALT_SALT,
        Bytes::new(),
        Vec::new(),
    );
    let block = env.build_block(vec![malformed_stablecoin_create]).await;

    assert!(!env.user_tx_succeeded(&block, 0), "malformed stablecoin params must revert");

    env.derive().await;
}

#[tokio::test]
async fn b20_factory_rejects_invalid_creation_parameters() {
    let mut env = BerylTestEnv::with_features(&[
        BerylTestEnv::b20_asset_feature(),
        BerylTestEnv::b20_stablecoin_feature(),
    ])
    .await;
    let salt = BerylTestEnv::ALT_SALT;

    let invalid_variant =
        env.create_b20_tx(IB20Factory::B20Variant::__Invalid, salt, Bytes::new(), Vec::new());
    let unsupported_asset_version = IB20Factory::B20AssetCreateParams {
        version: B20Variant::Asset.supported_version() + 1,
        ..BerylTestEnv::b20_token_params()
    };
    let unsupported_asset_version = env.create_b20_tx(
        IB20Factory::B20Variant::ASSET,
        salt,
        unsupported_asset_version.abi_encode().into(),
        Vec::new(),
    );
    let invalid_asset_decimals =
        IB20Factory::B20AssetCreateParams { decimals: 5, ..BerylTestEnv::b20_token_params() };
    let invalid_asset_decimals = env.create_b20_tx(
        IB20Factory::B20Variant::ASSET,
        salt,
        invalid_asset_decimals.abi_encode().into(),
        Vec::new(),
    );
    let missing_currency = IB20Factory::B20StablecoinCreateParams {
        currency: String::new(),
        ..BerylTestEnv::b20_stablecoin_params()
    };
    let missing_currency = env.create_b20_tx(
        IB20Factory::B20Variant::STABLECOIN,
        salt,
        missing_currency.abi_encode().into(),
        Vec::new(),
    );
    let block = env
        .build_block(vec![
            invalid_variant,
            unsupported_asset_version,
            invalid_asset_decimals,
            missing_currency,
        ])
        .await;

    for index in 0..4 {
        assert!(!env.user_tx_succeeded(&block, index), "invalid factory call {index} must revert");
    }
    let invalid_asset = B20Variant::Asset.compute_address(BerylTestEnv::alice(), salt).0;
    let invalid_stablecoin = B20Variant::Stablecoin.compute_address(BerylTestEnv::alice(), salt).0;
    assert!(!env.sequencer.has_code(invalid_asset), "invalid asset creations must not deploy code");
    assert!(
        !env.sequencer.has_code(invalid_stablecoin),
        "invalid stablecoin creation must not deploy code"
    );

    let (probe, deploy_probe) = env.deploy_staticcall_probe_tx(B20FactoryStorage::ADDRESS);
    let block = env.build_block(vec![deploy_probe]).await;
    assert!(env.user_tx_succeeded(&block, 0), "factory staticcall probe must deploy");

    let invalid_address = env.call_staticcall_probe_tx(
        probe,
        IB20Factory::getB20AddressCall {
            variant: IB20Factory::B20Variant::__Invalid,
            sender: BerylTestEnv::alice(),
            salt,
        }
        .abi_encode()
        .into(),
    );
    let block = env.build_block(vec![invalid_address]).await;
    assert!(env.user_tx_succeeded(&block, 0), "invalid getB20Address probe tx must succeed");
    assert!(
        !env.probe_call_succeeded(probe),
        "getB20Address(__Invalid) staticcall must revert with strict ABI decoding"
    );

    env.derive().await;
}
