//! End-to-end smoke tests for the Beryl precompiles (activation registry, B-20 factory, B-20
//! tokens, and policy registry) over Base node RPC.
//!
//! Precompile semantics are unit-tested next to each precompile. These tests prove only the
//! full-stack wiring: transactions reach the precompiles through the builder's RPC, network
//! upgrades gate them, receipts carry their logs, and the client node derives the same state.

#[path = "common/balance.rs"]
mod balance;
#[path = "common/cobalt.rs"]
mod cobalt;
mod common;

use alloy_eips::BlockNumberOrTag;
use alloy_network::ReceiptResponse;
use alloy_primitives::{Address, B256, Bytes, LogData, U256};
use alloy_provider::{Provider, RootProvider};
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::{SolCall, SolEvent, SolValue};
use base_common_network::Base;
use base_common_precompiles::{
    ActivationFeature, ActivationRegistryStorage, B20FactoryStorage, B20PolicyType, B20Variant,
    IActivationRegistry, IB20, IB20Factory, IB20Stablecoin, IPolicyRegistry, PolicyRegistryStorage,
};
use base_common_rpc_types::BaseTransactionReceipt;
use base_system_tests::{
    ANVIL_ACCOUNT_5, ANVIL_ACCOUNT_6, ANVIL_ACCOUNT_7, Account, B20PrecompileClient,
    SystemTestStackBuilder,
};
use eyre::{OptionExt, Result, WrapErr, ensure};

/// Late enough that the funded accounts can send one transaction before Beryl activates.
const BERYL_ACTIVATION_BLOCK: u64 = 8;
const TOKEN_DECIMALS: u8 = 6;
const INITIAL_SUPPLY: u64 = 1_000_000_000;
const MEMBER_FUNDING_AMOUNT: u64 = 100_000_000;
const GATED_TRANSFER_AMOUNT: u64 = 40_000_000;
const ASSET_NAME: &str = "Smoke Asset";
const ASSET_SYMBOL: &str = "SMKA";
const ASSET_SALT: B256 = B256::repeat_byte(0x42);
const STABLECOIN_NAME: &str = "Smoke USD";
const STABLECOIN_SYMBOL: &str = "SUSD";
const STABLECOIN_CURRENCY: &str = "USD";
const STABLECOIN_SALT: B256 = B256::repeat_byte(0x43);

/// Drives all four Beryl precompile families through the builder, starting before Beryl
/// activates, then checks that the client node converges on the same post-state.
#[tokio::test]
async fn test_beryl_precompiles_end_to_end_with_client_sync() -> Result<()> {
    let system = SystemTestStackBuilder::new()
        .with_l1_chain_id(common::L1_CHAIN_ID)
        .with_l2_chain_id(common::L2_CHAIN_ID)
        .with_base_azul_activation_block(common::BASE_AZUL_ACTIVATION_BLOCK)
        .with_base_beryl_activation_block(BERYL_ACTIVATION_BLOCK)
        .build()
        .await?;
    let provider = system.l2_builder_provider()?;
    let admin = signer(&ANVIL_ACCOUNT_5)?;
    let member = signer(&ANVIL_ACCOUNT_7)?;
    let recipient = ANVIL_ACCOUNT_6.address;
    balance::wait_for_balance(&provider, admin.address()).await?;
    balance::wait_for_balance(&provider, member.address()).await?;
    let b20 = client(&provider, &admin);
    let member_b20 = client(&provider, &member);

    // Before Beryl the factory address holds no precompile, so `createB20` changes nothing.
    let asset = b20.predict_token_address(B20Variant::Asset, ASSET_SALT);
    let asset_params = B20PrecompileClient::token_params(
        ASSET_NAME,
        ASSET_SYMBOL,
        admin.address(),
        U256::from(INITIAL_SUPPLY),
        admin.address(),
    );
    let pre_beryl = b20
        .send_call_unchecked_receipt(
            B20FactoryStorage::ADDRESS,
            IB20Factory::createB20Call {
                variant: B20Variant::Asset.abi(),
                salt: ASSET_SALT,
                params: asset_params.encoded_params.clone(),
                initCalls: Vec::new(),
            },
            "pre-Beryl createB20",
        )
        .await?;
    ensure!(
        pre_beryl.block_number().is_some_and(|block| block < BERYL_ACTIVATION_BLOCK),
        "pre-Beryl createB20 landed at or after Beryl: {:?}",
        pre_beryl.block_number()
    );
    assert!(pre_beryl.inner.logs().is_empty(), "pre-Beryl createB20 must not emit logs");
    assert!(provider.get_code_at(asset).await?.is_empty(), "pre-Beryl createB20 deployed code");
    common::wait_for_block(&provider, BERYL_ACTIVATION_BLOCK + 1).await?;

    // Activation registry: only the configured admin activates features, and `setAdmin` stays
    // disabled until Cobalt.
    let asset_feature = ActivationFeature::B20Asset.id();
    assert_eq!(
        view(&b20, ActivationRegistryStorage::ADDRESS, IActivationRegistry::adminCall {}).await?,
        admin.address()
    );
    assert!(
        b20.call(
            ActivationRegistryStorage::ADDRESS,
            IActivationRegistry::checkActivatedCall { feature: asset_feature },
        )
        .await
        .is_err(),
        "checkActivated must revert while the feature is inactive"
    );
    assert!(
        !member_b20
            .try_send_call(
                ActivationRegistryStorage::ADDRESS,
                IActivationRegistry::activateCall { feature: asset_feature },
                "activate from non-admin",
            )
            .await?,
        "non-admin activate must revert"
    );
    assert!(
        !b20.try_send_call(
            ActivationRegistryStorage::ADDRESS,
            IActivationRegistry::setAdminCall { newAdmin: member.address() },
            "setAdmin before Cobalt",
        )
        .await?,
        "setAdmin must revert before Cobalt"
    );
    let activate = b20
        .send_call_receipt(
            ActivationRegistryStorage::ADDRESS,
            IActivationRegistry::activateCall { feature: asset_feature },
            "activate B-20 asset",
        )
        .await?;
    assert_receipt_log(
        &activate,
        ActivationRegistryStorage::ADDRESS,
        IActivationRegistry::FeatureActivated { feature: asset_feature, caller: admin.address() }
            .encode_log_data(),
    );
    b20.call(
        ActivationRegistryStorage::ADDRESS,
        IActivationRegistry::checkActivatedCall { feature: asset_feature },
    )
    .await
    .wrap_err("checkActivated must succeed once the feature is active")?;

    // B-20 factory and asset token: the RPC prediction, the deployed address, and the address
    // the pre-Beryl call targeted all match, and the initial mint and a transfer emit logs.
    assert_eq!(
        view(
            &b20,
            B20FactoryStorage::ADDRESS,
            IB20Factory::getB20AddressCall {
                variant: B20Variant::Asset.abi(),
                sender: admin.address(),
                salt: ASSET_SALT,
            },
        )
        .await?,
        asset
    );
    let (created, create_asset) =
        b20.create_token_with_receipt(B20Variant::Asset, asset_params, ASSET_SALT).await?;
    assert_eq!(created, asset);
    b20.wait_for_token_code(asset, balance::TX_RECEIPT_TIMEOUT, common::BLOCK_POLL_INTERVAL)
        .await?;
    assert_b20_created_log(
        &create_asset,
        asset,
        B20Variant::Asset,
        ASSET_NAME,
        ASSET_SYMBOL,
        Bytes::new(),
    );
    assert_transfer_log(&create_asset, asset, Address::ZERO, admin.address(), INITIAL_SUPPLY);
    let fund_member = b20
        .send_call_receipt(
            asset,
            IB20::transferCall { to: member.address(), amount: U256::from(MEMBER_FUNDING_AMOUNT) },
            "fund member",
        )
        .await?;
    assert_transfer_log(
        &fund_member,
        asset,
        admin.address(),
        member.address(),
        MEMBER_FUNDING_AMOUNT,
    );

    // B-20 stablecoin: a second variant behind its own activation feature.
    b20.activate_feature(ActivationFeature::B20Stablecoin.id()).await?;
    let stablecoin_params = B20PrecompileClient::stablecoin_params(
        STABLECOIN_NAME,
        STABLECOIN_SYMBOL,
        admin.address(),
        U256::ZERO,
        admin.address(),
        STABLECOIN_CURRENCY,
    );
    let (stablecoin, create_stablecoin) = b20
        .create_token_with_receipt(B20Variant::Stablecoin, stablecoin_params, STABLECOIN_SALT)
        .await?;
    assert_b20_created_log(
        &create_stablecoin,
        stablecoin,
        B20Variant::Stablecoin,
        STABLECOIN_NAME,
        STABLECOIN_SYMBOL,
        IB20Factory::B20StablecoinEventParams {
            version: B20Variant::Stablecoin.supported_version(),
            currency: STABLECOIN_CURRENCY.to_string(),
        }
        .abi_encode()
        .into(),
    );

    // Policy registry: an allowlist wired to the asset's sender policy blocks the member's
    // transfer until the member is allowlisted.
    b20.activate_feature(ActivationFeature::PolicyRegistry.id()).await?;
    let create_policy = IPolicyRegistry::createPolicyCall {
        admin: admin.address(),
        policyType: IPolicyRegistry::PolicyType::ALLOWLIST,
    };
    let policy_id = view(&b20, PolicyRegistryStorage::ADDRESS, create_policy.clone()).await?;
    let create_policy = b20
        .send_call_receipt(PolicyRegistryStorage::ADDRESS, create_policy, "create allowlist")
        .await?;
    assert_receipt_log(
        &create_policy,
        PolicyRegistryStorage::ADDRESS,
        IPolicyRegistry::PolicyCreated {
            policyId: policy_id,
            creator: admin.address(),
            policyType: IPolicyRegistry::PolicyType::ALLOWLIST,
        }
        .encode_log_data(),
    );
    assert_receipt_log(
        &create_policy,
        PolicyRegistryStorage::ADDRESS,
        IPolicyRegistry::PolicyAdminUpdated {
            policyId: policy_id,
            previousAdmin: Address::ZERO,
            newAdmin: admin.address(),
        }
        .encode_log_data(),
    );
    b20.send_call(
        asset,
        IB20::updatePolicyCall {
            policyScope: B20PolicyType::TransferSender.id(),
            newPolicyId: policy_id,
        },
        "gate asset senders by allowlist",
    )
    .await?;
    let gated_transfer =
        IB20::transferCall { to: recipient, amount: U256::from(GATED_TRANSFER_AMOUNT) };
    assert!(
        !member_b20
            .try_send_call(asset, gated_transfer.clone(), "transfer before allowlisting")
            .await?,
        "transfer from a sender outside the allowlist must revert"
    );
    b20.send_call(
        PolicyRegistryStorage::ADDRESS,
        IPolicyRegistry::updateAllowlistCall {
            policyId: policy_id,
            allowed: true,
            accounts: vec![member.address()],
        },
        "allowlist member",
    )
    .await?;
    let allowed_transfer =
        member_b20.send_call_receipt(asset, gated_transfer, "transfer after allowlisting").await?;
    assert_transfer_log(
        &allowed_transfer,
        asset,
        member.address(),
        recipient,
        GATED_TRANSFER_AMOUNT,
    );

    // The client node derives the builder's blocks and serves the same precompile state.
    let expected = PostState {
        asset_is_b20: true,
        stablecoin_currency: STABLECOIN_CURRENCY.to_string(),
        member_allowlisted: true,
        asset_balances: [
            U256::from(INITIAL_SUPPLY - MEMBER_FUNDING_AMOUNT),
            U256::from(MEMBER_FUNDING_AMOUNT - GATED_TRANSFER_AMOUNT),
            U256::from(GATED_TRANSFER_AMOUNT),
        ],
    };
    let deployment = Deployment {
        asset,
        stablecoin,
        policy_id,
        admin: admin.address(),
        member: member.address(),
        recipient,
    };
    assert_eq!(deployment.read_state(&b20).await?, expected);
    let client_provider = system.l2_client_provider()?;
    wait_for_client_sync(&provider, &client_provider).await?;
    assert_eq!(
        deployment.read_state(&client(&client_provider, &admin)).await?,
        expected,
        "client node state differs from builder"
    );

    Ok(())
}

/// Rotates the activation-registry admin once Cobalt enables `setAdmin`, then checks that the
/// client node sees the new admin and the feature it activated.
#[tokio::test]
async fn test_activation_admin_rotation_at_cobalt_with_client_sync() -> Result<()> {
    let (system, provider) = cobalt::start_cobalt_stack(SystemTestStackBuilder::new()).await?;
    let admin = signer(&ANVIL_ACCOUNT_5)?;
    let new_admin = signer(&ANVIL_ACCOUNT_6)?;
    balance::wait_for_balance(&provider, admin.address()).await?;
    balance::wait_for_balance(&provider, new_admin.address()).await?;
    let admin_b20 = client(&provider, &admin);
    let new_admin_b20 = client(&provider, &new_admin);

    let set_admin = admin_b20
        .send_call_receipt(
            ActivationRegistryStorage::ADDRESS,
            IActivationRegistry::setAdminCall { newAdmin: new_admin.address() },
            "rotate activation admin",
        )
        .await?;
    assert_receipt_log(
        &set_admin,
        ActivationRegistryStorage::ADDRESS,
        IActivationRegistry::AdminChanged {
            previousAdmin: admin.address(),
            newAdmin: new_admin.address(),
            caller: admin.address(),
        }
        .encode_log_data(),
    );

    let feature = ActivationFeature::B20Stablecoin.id();
    assert!(
        !admin_b20
            .try_send_call(
                ActivationRegistryStorage::ADDRESS,
                IActivationRegistry::activateCall { feature },
                "activate with previous admin",
            )
            .await?,
        "previous admin must not activate after rotation"
    );
    let activate = new_admin_b20
        .send_call_receipt(
            ActivationRegistryStorage::ADDRESS,
            IActivationRegistry::activateCall { feature },
            "activate with new admin",
        )
        .await?;
    assert_receipt_log(
        &activate,
        ActivationRegistryStorage::ADDRESS,
        IActivationRegistry::FeatureActivated { feature, caller: new_admin.address() }
            .encode_log_data(),
    );

    let client_provider = system.l2_client_provider()?;
    wait_for_client_sync(&provider, &client_provider).await?;
    let client_b20 = client(&client_provider, &admin);
    assert_eq!(
        view(&client_b20, ActivationRegistryStorage::ADDRESS, IActivationRegistry::adminCall {})
            .await?,
        new_admin.address()
    );
    assert!(
        view(
            &client_b20,
            ActivationRegistryStorage::ADDRESS,
            IActivationRegistry::isActivatedCall { feature },
        )
        .await?,
        "client node must see the feature the new admin activated"
    );

    Ok(())
}

/// Tokens, policy, and accounts the end-to-end test creates or uses.
#[derive(Debug)]
struct Deployment {
    asset: Address,
    stablecoin: Address,
    policy_id: u64,
    admin: Address,
    member: Address,
    recipient: Address,
}

impl Deployment {
    /// Reads the precompile state the test leaves behind through `client`'s node.
    async fn read_state(&self, client: &B20PrecompileClient<'_>) -> Result<PostState> {
        let mut asset_balances = [U256::ZERO; 3];
        for (balance, account) in
            asset_balances.iter_mut().zip([self.admin, self.member, self.recipient])
        {
            *balance = view(client, self.asset, IB20::balanceOfCall { account }).await?;
        }
        Ok(PostState {
            asset_is_b20: view(
                client,
                B20FactoryStorage::ADDRESS,
                IB20Factory::isB20Call { token: self.asset },
            )
            .await?,
            stablecoin_currency: view(client, self.stablecoin, IB20Stablecoin::currencyCall {})
                .await?,
            member_allowlisted: view(
                client,
                PolicyRegistryStorage::ADDRESS,
                IPolicyRegistry::isAuthorizedCall {
                    policyId: self.policy_id,
                    account: self.member,
                },
            )
            .await?,
            asset_balances,
        })
    }
}

/// Precompile state the end-to-end test leaves behind, read through one node's RPC.
#[derive(Debug, PartialEq, Eq)]
struct PostState {
    asset_is_b20: bool,
    stablecoin_currency: String,
    member_allowlisted: bool,
    /// Asset balances of the admin, the member, and the recipient, in that order.
    asset_balances: [U256; 3],
}

fn signer(account: &Account) -> Result<PrivateKeySigner> {
    PrivateKeySigner::from_bytes(&account.private_key)
        .wrap_err("Failed to parse system test private key")
}

const fn client<'a>(
    provider: &'a RootProvider<Base>,
    signer: &'a PrivateKeySigner,
) -> B20PrecompileClient<'a> {
    B20PrecompileClient::new(provider, signer, common::L2_CHAIN_ID)
        .with_receipt_timeout(balance::TX_RECEIPT_TIMEOUT)
}

/// Executes a view call and decodes its return value.
async fn view<C: SolCall>(
    client: &B20PrecompileClient<'_>,
    to: Address,
    call: C,
) -> Result<C::Return> {
    let output = client.call(to, call).await?;
    C::abi_decode_returns(output.as_ref()).wrap_err("Failed to decode view call output")
}

/// Waits for the client node to reach the builder's head and checks both hold the same block,
/// whose hash commits to the post-state root.
async fn wait_for_client_sync(
    builder: &RootProvider<Base>,
    client: &RootProvider<Base>,
) -> Result<()> {
    let head = builder.get_block_number().await?;
    common::wait_for_block(client, head).await?;
    let builder_hash = block_hash(builder, head).await?;
    let client_hash = block_hash(client, head).await?;
    ensure!(builder_hash == client_hash, "client node diverged from builder at block {head}");
    Ok(())
}

async fn block_hash(provider: &RootProvider<Base>, number: u64) -> Result<B256> {
    let block = provider
        .get_block_by_number(BlockNumberOrTag::Number(number))
        .await?
        .ok_or_eyre("block missing")?;
    Ok(block.header.hash)
}

fn assert_b20_created_log(
    receipt: &BaseTransactionReceipt,
    token: Address,
    variant: B20Variant,
    name: &str,
    symbol: &str,
    variant_params: Bytes,
) {
    assert_receipt_log(
        receipt,
        B20FactoryStorage::ADDRESS,
        IB20Factory::B20Created {
            token,
            variant: variant.abi(),
            name: name.to_string(),
            symbol: symbol.to_string(),
            decimals: TOKEN_DECIMALS,
            variantParams: variant_params,
        }
        .encode_log_data(),
    );
}

fn assert_transfer_log(
    receipt: &BaseTransactionReceipt,
    token: Address,
    from: Address,
    to: Address,
    amount: u64,
) {
    assert_receipt_log(
        receipt,
        token,
        IB20::Transfer { from, to, amount: U256::from(amount) }.encode_log_data(),
    );
}

fn assert_receipt_log(receipt: &BaseTransactionReceipt, address: Address, expected: LogData) {
    assert!(
        receipt.inner.logs().iter().any(|log| log.address() == address && log.data() == &expected),
        "receipt must contain expected log at {address}; expected={expected:?}, logs={:?}",
        receipt.inner.logs()
    );
}
