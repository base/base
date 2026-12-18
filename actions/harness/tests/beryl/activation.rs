//! Activation registry precompile action tests across the Base Beryl boundary.

use alloy_primitives::{Address, B256, Bytes, U256};
use alloy_sol_types::{SolCall, SolEvent};
use base_common_consensus::BaseBlock;
use base_common_precompiles::{ActivationFeature, ActivationRegistryStorage, IActivationRegistry};

use crate::env::BerylTestEnv;

const FEATURE: B256 = ActivationFeature::B20Asset.id();

#[tokio::test]
async fn beryl_enables_activation_registry_admin_and_feature_lifecycle() {
    let mut env = BerylTestEnv::new();
    let (probe, deploy_probe) = env.deploy_staticcall_probe_tx(ActivationRegistryStorage::ADDRESS);

    let admin_call = Bytes::from(IActivationRegistry::adminCall {}.abi_encode());
    let pre_beryl_admin = env.call_staticcall_probe_tx(probe, admin_call.clone());
    let block = env.build_block(vec![deploy_probe, pre_beryl_admin]).await;

    assert!(env.user_tx_succeeded(&block, 0), "activation-registry probe must deploy");
    assert_ne!(
        env.probe_return_word(probe),
        BerylTestEnv::address_word(BerylTestEnv::alice()),
        "activation registry admin must not be returned before Beryl"
    );

    env.build_empty_block().await;

    let post_beryl_admin = env.call_staticcall_probe_tx(probe, admin_call);
    let block = env.build_block(vec![post_beryl_admin]).await;
    assert!(env.user_tx_succeeded(&block, 0), "post-Beryl admin() probe transaction must succeed");

    assert!(env.probe_call_succeeded(probe), "admin() staticcall must succeed after Beryl");
    assert_eq!(
        env.probe_return_word(probe),
        BerylTestEnv::address_word(BerylTestEnv::alice()),
        "admin() must return the harness activation admin"
    );

    let is_activated_call =
        Bytes::from(IActivationRegistry::isActivatedCall { feature: FEATURE }.abi_encode());
    let inactive_probe = env.call_staticcall_probe_tx(probe, is_activated_call.clone());
    let block = env.build_block(vec![inactive_probe]).await;
    assert!(
        env.user_tx_succeeded(&block, 0),
        "inactive isActivated() probe transaction must succeed"
    );

    assert!(env.probe_call_succeeded(probe), "isActivated() staticcall must succeed");
    assert_eq!(env.probe_return_word(probe), U256::ZERO, "feature must start inactive");

    let activate = env.activate_feature_tx(FEATURE);
    let block = env.build_block(vec![activate]).await;

    assert!(env.user_tx_succeeded(&block, 0), "admin activate(feature) must succeed");
    assert_activation_log(&env, &block, true, BerylTestEnv::alice());

    let activate_again = env.activate_feature_tx(FEATURE);
    let block = env.build_block(vec![activate_again]).await;

    assert!(!env.user_tx_succeeded(&block, 0), "repeated activate(feature) must revert");

    let active_probe = env.call_staticcall_probe_tx(probe, is_activated_call);
    let block = env.build_block(vec![active_probe]).await;
    assert!(
        env.user_tx_succeeded(&block, 0),
        "active isActivated() probe transaction must succeed"
    );

    assert!(env.probe_call_succeeded(probe), "isActivated() staticcall must succeed");
    assert_eq!(env.probe_return_word(probe), U256::ONE, "feature must be active");

    let deactivate = env.deactivate_feature_tx(FEATURE);
    let block = env.build_block(vec![deactivate]).await;

    assert!(env.user_tx_succeeded(&block, 0), "admin deactivate(feature) must succeed");
    assert_activation_log(&env, &block, false, BerylTestEnv::alice());

    let deactivate_again = env.deactivate_feature_tx(FEATURE);
    let block = env.build_block(vec![deactivate_again]).await;

    assert!(!env.user_tx_succeeded(&block, 0), "repeated deactivate(feature) must revert");

    let unauthorized = env.bob_call_tx(
        ActivationRegistryStorage::ADDRESS,
        IActivationRegistry::activateCall { feature: FEATURE },
    );
    let block = env.build_block(vec![unauthorized]).await;

    assert!(!env.user_tx_succeeded(&block, 0), "non-admin activate(feature) must revert");

    env.derive().await;
}

#[tokio::test]
async fn cobalt_enables_state_backed_activation_admin_rotation() {
    let mut env = BerylTestEnv::new_with_cobalt();
    let (probe, deploy_probe) = env.deploy_staticcall_probe_tx(ActivationRegistryStorage::ADDRESS);

    let block = env.build_block(vec![deploy_probe]).await;
    assert!(env.user_tx_succeeded(&block, 0), "activation-registry probe must deploy");

    env.build_empty_block().await;

    let pre_cobalt_set_admin = env.set_activation_admin_tx(BerylTestEnv::bob());
    let block = env.build_block(vec![pre_cobalt_set_admin]).await;
    assert!(
        !env.user_tx_succeeded(&block, 0),
        "setAdmin(newAdmin) must revert after Beryl but before Cobalt"
    );

    env.build_empty_block().await;

    let set_admin = env.set_activation_admin_tx(BerylTestEnv::bob());
    let block = env.build_block(vec![set_admin]).await;
    assert!(env.user_tx_succeeded(&block, 0), "setAdmin(newAdmin) must succeed at Cobalt");
    env.assert_log(
        &block,
        0,
        ActivationRegistryStorage::ADDRESS,
        IActivationRegistry::AdminChanged {
            previousAdmin: BerylTestEnv::alice(),
            newAdmin: BerylTestEnv::bob(),
            caller: BerylTestEnv::alice(),
        }
        .encode_log_data(),
    );

    let admin_call = Bytes::from(IActivationRegistry::adminCall {}.abi_encode());
    let admin_probe = env.call_staticcall_probe_tx(probe, admin_call);
    let block = env.build_block(vec![admin_probe]).await;
    assert!(env.user_tx_succeeded(&block, 0), "rotated admin() probe transaction must succeed");
    assert!(env.probe_call_succeeded(probe), "admin() staticcall must succeed after rotation");
    assert_eq!(
        env.probe_return_word(probe),
        BerylTestEnv::address_word(BerylTestEnv::bob()),
        "admin() must return the state-backed activation admin"
    );

    let old_admin_activate = env.activate_feature_tx(FEATURE);
    let block = env.build_block(vec![old_admin_activate]).await;
    assert!(
        !env.user_tx_succeeded(&block, 0),
        "previous admin must not activate features after rotation"
    );

    let new_admin_activate = env.bob_call_tx(
        ActivationRegistryStorage::ADDRESS,
        IActivationRegistry::activateCall { feature: FEATURE },
    );
    let block = env.build_block(vec![new_admin_activate]).await;
    assert!(env.user_tx_succeeded(&block, 0), "new admin must activate features");
    assert_activation_log(&env, &block, true, BerylTestEnv::bob());

    env.derive().await;
}

fn assert_activation_log(env: &BerylTestEnv, block: &BaseBlock, active: bool, caller: Address) {
    let expected = if active {
        IActivationRegistry::FeatureActivated { feature: FEATURE, caller }.encode_log_data()
    } else {
        IActivationRegistry::FeatureDeactivated { feature: FEATURE, caller }.encode_log_data()
    };
    env.assert_log(block, 0, ActivationRegistryStorage::ADDRESS, expected);
}
