//! Golden tests pinning the gas the B-20 precompiles charge for calls that carry an array of
//! internal calls: asset `announce` (`internalCalls`) and factory `createB20` (`initCalls`).
//!
//! Every case is driven through the real `dispatch` entry over `HashMapStorageProvider` and pins
//! the gas deducted by that one call. The provider does not meter storage access, so the pinned
//! amount is what the dispatchers charge themselves: calldata gas, the deployment cost of a
//! created token's marker bytecode, and from Everest the fixed per-call base cost.
//!
//! Beryl, Cobalt and Denim are live and charge only the outer calldata, however many internal
//! calls it carries or how its offsets alias. From Everest each internal call, and each `createB20`
//! `params` string, also pays calldata gas for its own bytes. The two gas tables below pin both
//! sides of that boundary.
//!
//! The charge is a fork rule and adds no logic version. The versioning table pins, for every fork
//! from Azul on, the asset, stablecoin, factory and policy versions it resolves, its storage
//! profile, and whether it charges internal calls.
//!
//! ## Blessing
//! To (re)generate the pins after an intentional change, run:
//! `BLESS_GOLDEN=1 cargo test -p base-common-precompiles --features test-utils \
//!    --test b20_internal_call_gas_golden -- --nocapture` and copy the printed `GAS_CHARGED` values.

use alloy_primitives::{Address, B256, Bytes, U256, keccak256};
use alloy_sol_types::{SolCall, SolValue};
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    ActivationAdminConfig, ActivationFeature, ActivationRegistryStorage, AssetVersion,
    AssetVersions, B20_MAX_SUPPLY_CAP, B20AssetInit, B20AssetStorage, B20AssetToken,
    B20FactoryStorage, B20TokenRole, FactoryVersion, FactoryVersions, FakePolicyAccounting, IB20,
    IB20Asset, IB20Factory, PolicyVersion, PolicyVersions, StablecoinVersion, StablecoinVersions,
    UpgradeGatedStorageFeatures,
};
use base_precompile_storage::{StorageCtx, StorageFeatures};
use revm::state::Bytecode;

mod common;
use common::{
    ACTIVATION_ADMIN, ADMIN, ALICE, BOB, CAROL, TOKEN, bless_or_assert_gas_charged, give_role,
    storage_at, u,
};

// --- fixtures ---------------------------------------------------------------

const CREATOR: Address = Address::repeat_byte(0xC0);
const SALT: B256 = B256::repeat_byte(0x51);
/// How many offsets point at the one shared payload in the aliased cases.
const ALIASED_REFERENCES: usize = 8;
/// Key length of the shared `extraMetadata` payload in the aliased cases.
const ALIASED_KEY_BYTES: usize = 256;

/// One pinned call and the precompile it enters.
enum Call {
    /// Calldata for the asset token at [`TOKEN`], sent by [`ALICE`].
    Asset(Vec<u8>),
    /// Calldata for the factory, sent by [`CREATOR`].
    Factory(Vec<u8>),
}

impl Call {
    /// Returns the gas deducted by dispatching this call at `upgrade`.
    fn gas_charged(&self, upgrade: BaseUpgrade) -> u64 {
        match self {
            Self::Asset(calldata) => asset_gas_charged(upgrade, calldata),
            Self::Factory(calldata) => factory_gas_charged(upgrade, calldata),
        }
    }
}

// --- harness ----------------------------------------------------------------

/// Dispatches `calldata` to a deployed asset as [`ALICE`], who holds the operator and mint roles,
/// and returns the gas deducted by that call.
fn asset_gas_charged(upgrade: BaseUpgrade, calldata: &[u8]) -> u64 {
    let mut storage = storage_at(upgrade);
    StorageCtx::enter(&mut storage, |ctx| {
        let mut token = B20AssetStorage::from_address(TOKEN, ctx);
        token
            .initialize(B20AssetInit {
                name: "Base Asset".into(),
                symbol: "bASSET".into(),
                supply_cap: B20_MAX_SUPPLY_CAP,
                multiplier: U256::ZERO,
                decimals: 6,
            })
            .expect("initialize asset");
        give_role(&mut token, keccak256("OPERATOR_ROLE"), ALICE);
        give_role(&mut token, B20TokenRole::Mint.id(), ALICE);
        // `dispatch` treats a token as deployed once marker bytecode sits at its address.
        ctx.set_code(TOKEN, Bytecode::new_legacy(Bytes::from_static(&[0xef])))
            .expect("deploy marker bytecode");
    });
    let mut policy = FakePolicyAccounting::new();
    policy.allow(0, BOB);
    policy.allow(0, CAROL);
    storage.set_timestamp(U256::ZERO);
    storage.set_caller(ALICE);

    let before = storage.gas_deducted();
    let out = StorageCtx::enter(&mut storage, |ctx| {
        B20AssetToken::with_storage_and_policy(
            B20AssetStorage::from_address(TOKEN, ctx),
            policy,
            PolicyVersions::from_base_upgrade(upgrade).expect("the upgrade activates a policy"),
        )
        .dispatch(ctx, calldata, upgrade)
    })
    .expect("dispatch must not fatally error");
    assert!(!out.is_revert(), "pinned asset call must succeed at {upgrade:?}: {}", out.bytes);
    storage.gas_deducted() - before
}

/// Dispatches `calldata` to the factory as [`CREATOR`] with both variants activated, and returns
/// the gas deducted by that call.
fn factory_gas_charged(upgrade: BaseUpgrade, calldata: &[u8]) -> u64 {
    let mut storage = storage_at(upgrade);
    storage.set_caller(ACTIVATION_ADMIN);
    for feature in [ActivationFeature::B20Stablecoin.id(), ActivationFeature::B20Asset.id()] {
        StorageCtx::enter(&mut storage, |ctx| {
            ActivationRegistryStorage::new(ctx)
                .activate(feature, ActivationAdminConfig::static_fallback(Some(ACTIVATION_ADMIN)))
                .expect("activate variant");
        });
    }
    storage.set_timestamp(U256::ZERO);
    storage.set_caller(CREATOR);

    let before = storage.gas_deducted();
    let out = StorageCtx::enter(&mut storage, |ctx| {
        B20FactoryStorage::new(ctx).dispatch(ctx, calldata, upgrade)
    })
    .expect("dispatch must not fatally error");
    assert!(!out.is_revert(), "pinned factory call must succeed at {upgrade:?}: {}", out.bytes);
    storage.gas_deducted() - before
}

// --- calldata ---------------------------------------------------------------

/// A 32-byte big-endian ABI word.
fn word(value: usize) -> [u8; 32] {
    U256::from(value).to_be_bytes()
}

/// The ABI tail of a `bytes` or `string` value: its length, then its bytes padded to a word.
fn tail(bytes: &[u8]) -> Vec<u8> {
    let mut out = word(bytes.len()).to_vec();
    out.extend_from_slice(bytes);
    out.resize(out.len().next_multiple_of(32), 0);
    out
}

/// The ABI tail of a `bytes[]` whose `references` offsets all point at one copy of `payload`.
fn aliased_calls(references: usize, payload: &[u8]) -> Vec<u8> {
    let mut out = word(references).to_vec();
    for _ in 0..references {
        // Offsets count from the first offset word, so the shared payload follows all of them.
        out.extend_from_slice(&word(references * 32));
    }
    out.extend(tail(payload));
    out
}

/// An `announce` whose `references` internal calls all alias one `payload`.
fn aliased_announce(references: usize, payload: &[u8]) -> Vec<u8> {
    let calls = aliased_calls(references, payload);
    let id = tail(b"aliased");
    let empty = tail(b"");
    let head = 4 * 32;
    let mut out = IB20Asset::announceCall::SELECTOR.to_vec();
    out.extend_from_slice(&word(head));
    out.extend_from_slice(&word(head + calls.len()));
    out.extend_from_slice(&word(head + calls.len() + id.len()));
    out.extend_from_slice(&word(head + calls.len() + id.len() + empty.len()));
    out.extend(calls);
    out.extend(id);
    out.extend_from_slice(&empty);
    out.extend_from_slice(&empty);
    out
}

/// An asset `createB20` whose `references` init calls all alias one `payload`.
fn aliased_create(references: usize, payload: &[u8]) -> Vec<u8> {
    let params = tail(&asset_params());
    let head = 4 * 32;
    let mut out = IB20Factory::createB20Call::SELECTOR.to_vec();
    out.extend_from_slice(&word(IB20Factory::B20Variant::ASSET as usize));
    out.extend_from_slice(SALT.as_slice());
    out.extend_from_slice(&word(head));
    out.extend_from_slice(&word(head + params.len()));
    out.extend(params);
    out.extend(aliased_calls(references, payload));
    out
}

/// ABI-encoded asset creation params.
fn asset_params() -> Bytes {
    IB20Factory::B20AssetCreateParams {
        version: 1,
        name: "Base Asset".into(),
        symbol: "bASSET".into(),
        initialAdmin: ADMIN,
        decimals: 6,
    }
    .abi_encode()
    .into()
}

/// ABI-encoded stablecoin creation params.
fn stablecoin_params() -> Bytes {
    IB20Factory::B20StablecoinCreateParams {
        version: 1,
        name: "USD Coin".into(),
        symbol: "USDC".into(),
        initialAdmin: ADMIN,
        currency: "USD".into(),
    }
    .abi_encode()
    .into()
}

/// A `createB20` call for the given variant, params and init calls.
fn create(variant: IB20Factory::B20Variant, params: Bytes, init_calls: Vec<Vec<u8>>) -> Vec<u8> {
    IB20Factory::createB20Call {
        variant,
        salt: SALT,
        params,
        initCalls: init_calls.into_iter().map(Bytes::from).collect(),
    }
    .abi_encode()
}

/// An `announce` call carrying `internal_calls`.
fn announce(id: &str, internal_calls: Vec<Vec<u8>>) -> Vec<u8> {
    IB20Asset::announceCall {
        internalCalls: internal_calls.into_iter().map(Bytes::from).collect(),
        id: id.into(),
        description: String::new(),
        uri: String::new(),
    }
    .abi_encode()
}

/// An `updateMultiplier` call setting the multiplier to `factor` times WAD (36 bytes).
fn update_multiplier(factor: u64) -> Vec<u8> {
    IB20Asset::updateMultiplierCall { newMultiplier: B20AssetStorage::WAD * u(factor) }.abi_encode()
}

/// A `mint` call (68 bytes).
fn mint(to: Address, amount: u64) -> Vec<u8> {
    IB20::mintCall { to, amount: u(amount) }.abi_encode()
}

/// The `extraMetadata` read every reference aliases in the aliased cases (324 bytes).
fn aliased_payload() -> Vec<u8> {
    IB20Asset::extraMetadataCall { key: "k".repeat(ALIASED_KEY_BYTES) }.abi_encode()
}

/// The `isAnnouncementIdUsed` read every reference aliases in the id-lookup case (324 bytes).
fn aliased_id_lookup() -> Vec<u8> {
    IB20Asset::isAnnouncementIdUsedCall { id: "k".repeat(ALIASED_KEY_BYTES) }.abi_encode()
}

/// What one fork resolves for the B-20 precompiles.
#[derive(Debug, PartialEq, Eq)]
struct ForkProfile {
    asset: Option<AssetVersion>,
    stablecoin: Option<StablecoinVersion>,
    factory: Option<FactoryVersion>,
    policy: Option<PolicyVersion>,
    storage: StorageFeatures,
    charges_decoded_calldata: bool,
}

impl ForkProfile {
    /// Resolves the profile active at `upgrade`.
    fn at(upgrade: BaseUpgrade) -> Self {
        let storage = UpgradeGatedStorageFeatures::from_upgrade(upgrade);
        Self {
            asset: AssetVersions::from_base_upgrade(upgrade),
            stablecoin: StablecoinVersions::from_base_upgrade(upgrade),
            factory: FactoryVersions::from_base_upgrade(upgrade),
            policy: PolicyVersions::from_base_upgrade(upgrade),
            storage,
            charges_decoded_calldata: storage.decoded_calldata_gas_enabled(),
        }
    }
}

/// Every pinned call, in the order of the tables below.
fn cases() -> Vec<(&'static str, Call)> {
    vec![
        ("announce_no_internal_calls", Call::Asset(announce("none", vec![]))),
        ("announce_one_internal_call", Call::Asset(announce("one", vec![update_multiplier(2)]))),
        (
            "announce_three_internal_calls",
            Call::Asset(announce(
                "three",
                vec![update_multiplier(2), mint(BOB, 100), mint(CAROL, 100)],
            )),
        ),
        (
            "announce_aliased_internal_calls",
            Call::Asset(aliased_announce(ALIASED_REFERENCES, &aliased_payload())),
        ),
        (
            "announce_aliased_id_lookups",
            Call::Asset(aliased_announce(ALIASED_REFERENCES, &aliased_id_lookup())),
        ),
        (
            "batch_mint_static_arrays",
            Call::Asset(
                IB20Asset::batchMintCall {
                    recipients: vec![BOB, CAROL],
                    amounts: vec![u(30), u(70)],
                }
                .abi_encode(),
            ),
        ),
        (
            "create_asset_no_init_calls",
            Call::Factory(create(IB20Factory::B20Variant::ASSET, asset_params(), vec![])),
        ),
        (
            "create_asset_one_init_call",
            Call::Factory(create(
                IB20Factory::B20Variant::ASSET,
                asset_params(),
                vec![mint(ALICE, 1_000)],
            )),
        ),
        (
            "create_stablecoin_one_init_call",
            Call::Factory(create(
                IB20Factory::B20Variant::STABLECOIN,
                stablecoin_params(),
                vec![mint(ALICE, 500)],
            )),
        ),
        (
            "create_asset_aliased_init_calls",
            Call::Factory(aliased_create(ALIASED_REFERENCES, &aliased_payload())),
        ),
        (
            "create_asset_nested_announce_init_call",
            Call::Factory(create(
                IB20Factory::B20Variant::ASSET,
                asset_params(),
                vec![announce("nested", vec![update_multiplier(2), update_multiplier(3)])],
            )),
        ),
    ]
}

/// Returns the gas each case in [`cases`] is charged at `upgrade`.
fn gas_charged(upgrade: BaseUpgrade) -> Vec<(&'static str, u64)> {
    cases().into_iter().map(|(label, call)| (label, call.gas_charged(upgrade))).collect()
}

// ============================================================================
// calldata builders
// ============================================================================

/// The aliased builders are hand-encoded, so pin them to the canonical encoder: with a single
/// reference nothing aliases and the bytes must match `abi_encode`.
#[test]
fn aliased_builders_match_the_canonical_encoding_for_one_reference() {
    let payload = aliased_payload();
    assert_eq!(aliased_announce(1, &payload), announce("aliased", vec![payload.clone()]));
    assert_eq!(
        aliased_create(1, &payload),
        create(IB20Factory::B20Variant::ASSET, asset_params(), vec![payload])
    );
}

/// An aliased call decodes to `ALIASED_REFERENCES` copies of the payload while its calldata
/// holds the payload once.
#[test]
fn aliased_builders_decode_to_one_entry_per_reference() {
    let payload = aliased_payload();
    let announce = aliased_announce(ALIASED_REFERENCES, &payload);
    let decoded = IB20Asset::announceCall::abi_decode(&announce).expect("valid announce");
    assert_eq!(decoded.internalCalls, vec![Bytes::from(payload.clone()); ALIASED_REFERENCES]);
    assert!(announce.len() < 2 * payload.len() + ALIASED_REFERENCES * 32 + 8 * 32);

    let create = aliased_create(ALIASED_REFERENCES, &payload);
    let decoded = IB20Factory::createB20Call::abi_decode(&create).expect("valid createB20");
    assert_eq!(decoded.initCalls, vec![Bytes::from(payload); ALIASED_REFERENCES]);
}

// ============================================================================
// gas charged
// ============================================================================

/// Beryl, Cobalt and Denim are live, so these amounts are frozen. Internal calls and init calls
/// are not charged for their own bytes on these forks: only the outer calldata is.
#[test]
fn golden_internal_call_gas_is_frozen_before_everest() {
    let expected: &[(&str, u64)] = &[
        ("announce_no_internal_calls", 60),
        ("announce_one_internal_call", 84),
        ("announce_three_internal_calls", 144),
        ("announce_aliased_internal_calls", 180),
        ("announce_aliased_id_lookups", 180),
        ("batch_mint_static_arrays", 54),
        ("create_asset_no_init_calls", 32_338),
        ("create_asset_one_init_call", 32_368),
        ("create_stablecoin_one_init_call", 32_380),
        ("create_asset_aliased_init_calls", 32_458),
        ("create_asset_nested_announce_init_call", 32_458),
    ];

    for upgrade in [BaseUpgrade::Beryl, BaseUpgrade::Cobalt, BaseUpgrade::Denim] {
        bless_or_assert_gas_charged(upgrade, &gas_charged(upgrade), expected);
    }
}

/// From Everest each internal call and init call also pays calldata gas for its own bytes, at 6
/// gas per 32-byte word, and so does each `createB20` `params` string. Every call also pays the
/// fixed per-call base cost once, for the outer call only. `announce` calls that carry no internal
/// calls, and `batchMint`, whose arrays hold static elements and route nothing, cost what they cost
/// before Everest plus that base cost. Later forks inherit both charges.
#[test]
fn golden_internal_call_gas_from_everest() {
    let expected: &[(&str, u64)] = &[
        // Every amount below includes the 400 gas per-call base cost.
        // 60 + 400.
        ("announce_no_internal_calls", 460),
        // 84 + 400 + 12 for one 36-byte call.
        ("announce_one_internal_call", 496),
        // 144 + 400 + 12 + 18 + 18 for one 36-byte and two 68-byte calls.
        ("announce_three_internal_calls", 592),
        // 180 + 400 + 8 * 66: every reference pays for the 324-byte payload it aliases.
        ("announce_aliased_internal_calls", 1_108),
        // 180 + 400 + 8 * 66: the same shape, with `isAnnouncementIdUsed(string)` shared.
        ("announce_aliased_id_lookups", 1_108),
        // 54 + 400.
        ("batch_mint_static_arrays", 454),
        // Every `createB20` below also pays for its `params` strings: + 12 for the asset's two
        // one-word strings, + 18 for the stablecoin's three.
        // 32,338 + 400 + 12.
        ("create_asset_no_init_calls", 32_750),
        // 32,368 + 400 + 12 + 18 for one 68-byte call.
        ("create_asset_one_init_call", 32_798),
        // 32,380 + 400 + 18 + 18 for one 68-byte call.
        ("create_stablecoin_one_init_call", 32_816),
        // 32,458 + 400 + 12 + 8 * 66: every reference pays for the 324-byte payload it aliases.
        ("create_asset_aliased_init_calls", 33_398),
        // 32,458 + 400 + 12 + 108 for the 548-byte `announce`, + 12 + 12 for its two 36-byte calls.
        ("create_asset_nested_announce_init_call", 33_002),
    ];

    for upgrade in [BaseUpgrade::Everest, BaseUpgrade::Zenith] {
        bless_or_assert_gas_charged(upgrade, &gas_charged(upgrade), expected);
    }
}

// ============================================================================
// versioning
// ============================================================================

/// Pins what each fork resolves. The internal-call charge turns on with the Everest storage
/// profile and adds no logic version: Everest and Zenith resolve the versions Denim does.
#[test]
fn golden_fork_profiles() {
    let frozen = |asset, stablecoin, policy, storage| ForkProfile {
        asset: Some(asset),
        stablecoin: Some(stablecoin),
        factory: Some(FactoryVersion::V1),
        policy: Some(policy),
        storage,
        charges_decoded_calldata: false,
    };
    let from_everest = || ForkProfile {
        asset: Some(AssetVersion::V3),
        stablecoin: Some(StablecoinVersion::V3),
        factory: Some(FactoryVersion::V1),
        policy: Some(PolicyVersion::V3),
        storage: StorageFeatures::Everest,
        charges_decoded_calldata: true,
    };
    let expected = [
        (
            BaseUpgrade::Azul,
            ForkProfile {
                asset: None,
                stablecoin: None,
                factory: None,
                policy: None,
                storage: StorageFeatures::Legacy,
                charges_decoded_calldata: false,
            },
        ),
        (
            BaseUpgrade::Beryl,
            frozen(
                AssetVersion::V1,
                StablecoinVersion::V1,
                PolicyVersion::V1,
                StorageFeatures::Legacy,
            ),
        ),
        (
            BaseUpgrade::Cobalt,
            frozen(
                AssetVersion::V2,
                StablecoinVersion::V2,
                PolicyVersion::V2,
                StorageFeatures::Cobalt,
            ),
        ),
        (
            BaseUpgrade::Denim,
            frozen(
                AssetVersion::V3,
                StablecoinVersion::V3,
                PolicyVersion::V3,
                StorageFeatures::Cobalt,
            ),
        ),
        (BaseUpgrade::Everest, from_everest()),
        (BaseUpgrade::Zenith, from_everest()),
    ];

    for (upgrade, profile) in expected {
        assert_eq!(ForkProfile::at(upgrade), profile, "{upgrade:?}");
    }
}
