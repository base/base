//! Golden tests pinning Asset **V1** behavior of the B-20 precompile.
//!
//! These are authored and pinned against the shipped **v1.1.1** (pre-versioned) asset
//! implementation; the conversion to the versioned precompile structure is behavior-preserving
//! and continues to satisfy every pin below unchanged.
//!
//! Every op (mutations, computed reads, direct/const reads) is driven through the
//! **version-resolver-gated** dispatch path (`BaseUpgrade::Beryl` -> `AssetVersion::V1`) against
//! the real EVM-backed `B20AssetStorage` over `HashMapStorageProvider`, with an `FakePolicyAccounting`
//! for deterministic allow/block decisions. Each case asserts:
//!   1. exact returned ABI bytes (or the typed revert),
//!   2. resulting state (balances / supply / roles / allowances / multiplier / metadata / storage),
//!   3. emitted events, and
//!   4. a per-case keccak storage **hash** snapshot (the frozen-manifest baseline).
//!
//! Because the per-op suite resolves the version via `AssetVersions::from_base_upgrade`, it breaks
//! if dispatch ever routes to the wrong version. Privileged behavior is exercised via
//! `route` with `privileged = true`; the guard envelope (nonpayable / uninitialized / pre-Beryl)
//! via the full `dispatch_with_observer`.
//!
//! ## Blessing storage hashes
//! State-root constants below are pinned. To (re)generate them after an intentional change, run:
//! `BLESS_GOLDEN=1 cargo test -p base-common-precompiles --features test-utils \
//!    --test b20_asset_v1_golden -- --nocapture` and copy the printed `GOLDEN_ROOT` values.

use IB20::IB20Calls as C;
use IB20Asset::IB20AssetCalls as SC;
use alloy_primitives::{Address, B256, Bytes, U256, b256, keccak256};
use alloy_sol_types::{SolCall, SolError, SolEvent, SolInterface, SolValue};
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    Asset, AssetAccounting, AssetV1, AssetVersion, AssetVersions as TokenVersions,
    B20_MAX_SUPPLY_CAP, B20AssetInit, B20AssetStorage as TokenStorage,
    B20AssetToken as TokenInstance, B20PolicyType, B20TokenRole, FakePolicyAccounting, IB20,
    IB20Asset, NoopPrecompileCallObserver, PolicyVersion, TokenAccounting,
};
use base_precompile_storage::{BasePrecompileError, Handler, HashMapStorageProvider, StorageCtx};

mod common;
use common::{
    ADMIN, ALICE, BOB, CAROL, CHAIN_ID, MEMO, POLICY_ID, TOKEN, allow0, anvil_owner,
    assert_token_root as assert_root, bless_or_assert_gas, fund, give_role, last_topic0, ok_true,
    signed_permit, storage_at, u,
};

// --- fixtures ---------------------------------------------------------------

const UPGRADE: BaseUpgrade = BaseUpgrade::Beryl;
const TOKEN_VERSION: AssetVersion = AssetVersion::V1;
const POLICY_VERSION: PolicyVersion = PolicyVersion::V1;

const NAME: &str = "Base Asset";
const SYMBOL: &str = "bASSET";
const DECIMALS: u8 = 6;
const LOGIC: AssetV1 = AssetV1;

// --- pinned storage hashes (bless with BLESS_GOLDEN=1; see module docs) --------

const ROOT_FRESH: B256 = b256!("e29cabf2f5d0e0eedebf4697b61ad93a4a24fa2d911d4004d641bb0b123fa091");
const ROOT_TRANSFER_PRIV: B256 =
    b256!("8a8c95a5a46fd1968f924479897846bdd2a1cc88c8365741c782c47b0d3ffa81");
const ROOT_TRANSFER_UNPRIV: B256 =
    b256!("63c542ccf49f3be8d67a0e5fc4d1d0f6126e81157d1b1b53b969154ddf9a4f8b");
const ROOT_TRANSFER_WITH_MEMO: B256 =
    b256!("1373d29ddaf8cf795c185c179ccd72a3be6a518eaf6e909bc660f0d9c430faa2");
const ROOT_TRANSFER_FROM_FINITE: B256 =
    b256!("826132aed4b216cb6157dfbe2eee15c5529b40c640532dc1edd39023d7bfe43e");
const ROOT_TRANSFER_FROM_INFINITE: B256 =
    b256!("c7c98558f1eefd845c4c8ae6994cfe27921f7e1f75b32a06b1042aea23eedbed");
const ROOT_TRANSFER_FROM_WITH_MEMO: B256 =
    b256!("d8a423aeeb838ccf840c3304426a44affa08f7e4c73dab6b6d0355ea9a93cb55");
const ROOT_APPROVE: B256 =
    b256!("eb54df6e31bdfe6ff3b9c898e776c7a9aa6249604c421c247014bfe38c5320d5");
const ROOT_MINT_PRIV: B256 =
    b256!("9028416ca6edfb4e75add6f4f9a93b5bf19fe6a04d5b57c5a49ded3009cf3f39");
const ROOT_MINT_UNPRIV: B256 =
    b256!("3374c9af2e12ba5ec092f1c4f1f52142110af23ac420f0eb5153bc18b2788666");
const ROOT_MINT_WITH_MEMO: B256 =
    b256!("7d1fce256019cc70fd7f68fb4f6070aca3fb313f4a31ed99aa42acacc65affe8");
const ROOT_BURN: B256 = b256!("ade155c4138f7b71f96ace7ac3a5804c10e94c421d79331c790867ba79bf66c1");
const ROOT_BURN_WITH_MEMO: B256 =
    b256!("f2dc0e262f62cde4e299e8d2bba339f9cd2d28cc25607a327553d324db6e7596");
const ROOT_BURN_BLOCKED: B256 =
    b256!("5249765fc1a60e0cca911b0dfca10bcc7c4afd23e15b1b7dbc3d4e91bb9e4603");
const ROOT_PAUSE: B256 = b256!("1c2af409faaa966d7e866226209ad6e34784c8f6b34771a5857f3592cdd269fa");
const ROOT_UNPAUSE: B256 =
    b256!("6487edf62f45d0209b1d93e668a6d7b7879133062927908c2fd2addd0d7c649f");
const ROOT_UPDATE_SUPPLY_CAP: B256 =
    b256!("b7da26ed4139cc7f730792550ee8ce46e0c1d9d7fe480e580d6772ea5000d09b");
const ROOT_UPDATE_NAME: B256 =
    b256!("1d4993119f19447ea2738eafadf0dd6fd4d9843ebff11af78f6140c60522f3cd");
const ROOT_UPDATE_SYMBOL: B256 =
    b256!("5948dd0afd2cfe783d54fa684a0e79f74afb28ebf3a699868f0e43a607039b9d");
const ROOT_UPDATE_CONTRACT_URI: B256 =
    b256!("b9110c98a36b52516f37b6e7b2f1ca7bf45a7a69d882bd73fbd12307d0c24aa7");
const ROOT_GRANT_ROLE: B256 =
    b256!("db7327c728187786e000a33766fc33d14f6e990b40b467388e46bf92fe1270f4");
const ROOT_REVOKE_ROLE: B256 =
    b256!("bae23d9d6012567505cb15687219c903a7f6264221ae1ce651b157f796116791");
const ROOT_RENOUNCE_ROLE: B256 =
    b256!("d51de5372be373c54b010cf92edd87a100b94142641b251e1cc0d3a38d35a50a");
const ROOT_RENOUNCE_LAST_ADMIN: B256 =
    b256!("4e3aaeac81242cb1de6434972071d768a40283dc2b428b915125db89b5a35d5d");
const ROOT_SET_ROLE_ADMIN: B256 =
    b256!("8b9c7bb4b91bea8469409833f010f0e7d599bec804863b28f8d7c643d2e8f9ee");
const ROOT_UPDATE_POLICY: B256 =
    b256!("17c384f3c7009cde9c64520ca48e735f0e74ff44a1c20f5f835252ed5316d633");
const ROOT_PERMIT: B256 = b256!("073a87de0e60125aeb9df668b6d9462d33559bd8696360dc0fc87ad062545803");
const ROOT_GRANT_DEFAULT_ADMIN: B256 =
    b256!("e47421a3157f752161dd7daaa3a042639cb27e92a7d6045a0a541f014feb03ec");
const ROOT_GRANT_IDEMPOTENT: B256 =
    b256!("05e26defbbd563cd07319fe3155331476630d5ea43ff8da11ac2283c01253cb8");
const ROOT_GRANT_UNCHECKED: B256 =
    b256!("3a3145f737b772e3f4cee5cf2c36531117a1e7b9891775d09371c777ed3922a9");

// asset-specific (blessed against v1.1.1)
const ROOT_MULTIPLIER_SCALED: B256 =
    b256!("686201a1ea687d57677c2b0bbf82da29be8e43b7028935651294f77cbd4e32e2");
const ROOT_ANNOUNCE_ID_USED: B256 =
    b256!("37d104dac2c6bafec2e0eb2ad0c48e463dfae4d239102367249be33c55446cdb");
const ROOT_EXTRA_METADATA_READ: B256 =
    b256!("a7235b360a5c2cf33b1706c9c37c25aff8cf029b6072335922e9bda7616c632f");
const ROOT_UPDATE_MULTIPLIER: B256 =
    b256!("797f188e28956f02934ecb539834a0a7577f20d46ba2e62cc3287cac6959b468");
const ROOT_BATCH_MINT: B256 =
    b256!("f3c6787115aee5f808fae895bc4a6f1eb895a476e273de0e4e2e35de70bc84e8");
const ROOT_METADATA_SET: B256 =
    b256!("eb23e81c02299fc34cf9471b38d9f606e59fcf6dd6d0aff446b9f831e90eba8a");
const ROOT_METADATA_REMOVE: B256 =
    b256!("28c8bef2b1b23198ab03bef1cae027031f9e993be2630f16218f0cf8a73422eb");
const ROOT_ANNOUNCE: B256 =
    b256!("bc541cb4aecf8c93e8bc0b495eb7d1011c614fcb65704b848a961bb7207dcb83");

// --- harness ----------------------------------------------------------------

include!("common/asset.rs");
include!("common/token.rs");
include!("common/token_v1.rs");

// Version resolver

#[test]
fn resolver_maps_forks_to_versions() {
    assert_eq!(TokenVersions::from_base_upgrade(BaseUpgrade::Azul), None);
    assert_eq!(TokenVersions::from_base_upgrade(BaseUpgrade::Beryl), Some(AssetVersion::V1));
    assert_eq!(TokenVersions::from_base_upgrade(BaseUpgrade::Cobalt), Some(AssetVersion::V2));
}

/// The ERC-8056 scheduled-multiplier selectors were introduced at Cobalt (`AssetV2`). At V1 (Beryl)
/// they are absent from the frozen asset wire surface, so `route` falls through to the disjoint
/// inherited `IB20` decode and rejects them as `UnknownFunctionSelector`, byte-identically to the
/// deleted hand-written fork gate.
#[test]
fn golden_v2_selectors_unknown_at_v1() {
    let mut s = fresh();
    let calls: Vec<Vec<u8>> = vec![
        IB20Asset::uiMultiplierCall {}.abi_encode(),
        IB20Asset::newUIMultiplierCall {}.abi_encode(),
        IB20Asset::effectiveAtCall {}.abi_encode(),
        IB20Asset::balanceOfUICall { account: ALICE }.abi_encode(),
        IB20Asset::totalSupplyUICall {}.abi_encode(),
        IB20Asset::updateUIMultiplierCall { newMultiplier: u(2), effectiveAt: u(1) }.abi_encode(),
        IB20Asset::cancelUIMultiplierUpdateCall {}.abi_encode(),
        IB20Asset::toUIAmountCall { rawAmount: u(100) }.abi_encode(),
        IB20Asset::fromUIAmountCall { uiAmount: u(200) }.abi_encode(),
        IB20Asset::MAX_UI_MULTIPLIERCall {}.abi_encode(),
        IB20Asset::supportsInterfaceCall {
            interfaceId: alloy_primitives::FixedBytes::new([0x01, 0xff, 0xc9, 0xa7]),
        }
        .abi_encode(),
    ];
    for calldata in calls {
        let selector: [u8; 4] = calldata[..4].try_into().unwrap();
        let err = op(&mut s, ALICE, FakePolicyAccounting::new(), calldata).unwrap_err();
        assert_eq!(err, BasePrecompileError::UnknownFunctionSelector(selector));
    }
}

type MemoRun = fn(&mut HashMapStorageProvider) -> Result<Bytes, BasePrecompileError>;

fn run_transfer_memo(s: &mut HashMapStorageProvider) -> Result<Bytes, BasePrecompileError> {
    seed(s, |t| fund(t, ALICE, u(100)));
    op_privileged(
        s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20::transferWithMemoCall { to: BOB, amount: u(30), memo: MEMO }.abi_encode(),
    )
}

fn run_transfer_from_memo(s: &mut HashMapStorageProvider) -> Result<Bytes, BasePrecompileError> {
    seed(s, |t| {
        fund(t, ALICE, u(100));
        t.set_allowance(ALICE, BOB, u(40)).unwrap();
    });
    op_privileged(
        s,
        BOB,
        FakePolicyAccounting::new(),
        IB20::transferFromWithMemoCall { from: ALICE, to: CAROL, amount: u(30), memo: MEMO }
            .abi_encode(),
    )
}

fn run_mint_memo(s: &mut HashMapStorageProvider) -> Result<Bytes, BasePrecompileError> {
    let mut policy = FakePolicyAccounting::new();
    policy.allow(0, BOB);
    op_privileged(
        s,
        ADMIN,
        policy,
        IB20::mintWithMemoCall { to: BOB, amount: u(40), memo: MEMO }.abi_encode(),
    )
}

fn run_burn_memo(s: &mut HashMapStorageProvider) -> Result<Bytes, BasePrecompileError> {
    seed(s, |t| {
        fund(t, ALICE, u(100));
        give_role(t, B20TokenRole::Burn.id(), ALICE);
    });
    op(
        s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20::burnWithMemoCall { amount: u(40), memo: MEMO }.abi_encode(),
    )
}

fn assert_memo_variant_emits_transfer_then_memo(
    label: &str,
    root: B256,
    run: MemoRun,
    expected: Bytes,
) {
    let mut s = fresh();
    let out = run(&mut s).unwrap();

    assert_eq!(out, expected);
    let events = s.get_events(TOKEN);
    assert_eq!(events[events.len() - 2].topics()[0], IB20::Transfer::SIGNATURE_HASH);
    assert_eq!(events[events.len() - 1].topics()[0], IB20::Memo::SIGNATURE_HASH);
    assert_root(label, s, root);
}

#[test]
fn golden_transfer_with_memo_emits_transfer_then_memo() {
    assert_memo_variant_emits_transfer_then_memo(
        "transfer_with_memo",
        ROOT_TRANSFER_WITH_MEMO,
        run_transfer_memo,
        ok_true(),
    );
}

#[test]
fn golden_transfer_from_with_memo_emits_transfer_then_memo() {
    assert_memo_variant_emits_transfer_then_memo(
        "transfer_from_with_memo",
        ROOT_TRANSFER_FROM_WITH_MEMO,
        run_transfer_from_memo,
        ok_true(),
    );
}

#[test]
fn golden_mint_with_memo_emits_transfer_then_memo() {
    assert_memo_variant_emits_transfer_then_memo(
        "mint_with_memo",
        ROOT_MINT_WITH_MEMO,
        run_mint_memo,
        Bytes::new(),
    );
}

#[test]
fn golden_burn_with_memo_emits_transfer_then_memo() {
    assert_memo_variant_emits_transfer_then_memo(
        "burn_with_memo",
        ROOT_BURN_WITH_MEMO,
        run_burn_memo,
        Bytes::new(),
    );
}

#[test]
fn golden_update_multiplier() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    let out = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateMultiplierCall { newMultiplier: TokenStorage::WAD * u(2) }.abi_encode(),
    )
    .unwrap();
    assert!(out.is_empty());
    read(&mut s, |t| assert_eq!(t.multiplier().unwrap(), TokenStorage::WAD * u(2)));
    assert_eq!(
        *s.get_events(TOKEN).last().unwrap(),
        IB20Asset::MultiplierUpdated { multiplier: TokenStorage::WAD * u(2) }.encode_log_data()
    );
    assert_root("update_multiplier", s, ROOT_UPDATE_MULTIPLIER);
}

#[test]
fn golden_update_multiplier_unprivileged_requires_role() {
    assert_unprivileged_requires_role(
        IB20Asset::updateMultiplierCall { newMultiplier: TokenStorage::WAD }.abi_encode(),
        operator_role(),
    );
}

#[test]
fn golden_update_extra_metadata_remove() {
    let mut s = fresh();
    seed(&mut s, |t| {
        give_role(t, B20TokenRole::Metadata.id(), ALICE);
        t.set_extra_metadata_value("category", "commodity".into()).unwrap();
    });
    let out = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateExtraMetadataCall { key: "category".into(), value: String::new() }
            .abi_encode(),
    )
    .unwrap();
    assert!(out.is_empty());
    read(&mut s, |t| assert_eq!(t.extra_metadata("category").unwrap(), ""));
    assert_eq!(
        *s.get_events(TOKEN).last().unwrap(),
        IB20Asset::ExtraMetadataUpdated { key: "category".into(), value: String::new() }
            .encode_log_data()
    );
    assert_root("update_extra_metadata_remove", s, ROOT_METADATA_REMOVE);
}

// announce (posts announcement, atomically runs internalCalls)

#[test]
fn golden_announce_emits_and_runs_internal_calls() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    // An internal `updateMultiplier` runs under the operator role ALICE already holds.
    let inner =
        IB20Asset::updateMultiplierCall { newMultiplier: TokenStorage::WAD * u(2) }.abi_encode();
    let out = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::announceCall {
            internalCalls: vec![Bytes::from(inner)],
            id: "2026-split".into(),
            description: "2:1 split".into(),
            uri: "ipfs://split".into(),
        }
        .abi_encode(),
    )
    .unwrap();
    assert!(out.is_empty());
    read(&mut s, |t| {
        assert!(t.is_announcement_id_used("2026-split").unwrap());
        assert_eq!(t.multiplier().unwrap(), TokenStorage::WAD * u(2));
    });
    let events = s.get_events(TOKEN);
    // Announcement, MultiplierUpdated (internal call), EndAnnouncement.
    assert_eq!(
        events[events.len() - 3],
        IB20Asset::Announcement {
            caller: ALICE,
            id: "2026-split".into(),
            description: "2:1 split".into(),
            uri: "ipfs://split".into(),
        }
        .encode_log_data()
    );
    assert_eq!(events[events.len() - 2].topics()[0], IB20Asset::MultiplierUpdated::SIGNATURE_HASH);
    assert_eq!(
        *events.last().unwrap(),
        IB20Asset::EndAnnouncement { id: "2026-split".into() }.encode_log_data()
    );
    assert_root("announce", s, ROOT_ANNOUNCE);
}

/// Cantina #16 follow-up: a malformed `announce` (invalid UTF-8 in `id`) must keep falling
/// through to the owned decoder's diagnostic at V1, unchanged — V1's revert bytes are
/// consensus-frozen and must never take the new V2-only bounded-rejection path.
#[test]
fn golden_announce_malformed_id_stays_on_owned_diagnostic_at_v1() {
    let mut s = fresh();
    let marker = "malformed-id-marker";
    let mut calldata = IB20Asset::announceCall {
        internalCalls: vec![],
        id: marker.into(),
        description: String::new(),
        uri: String::new(),
    }
    .abi_encode();
    let at = calldata.windows(marker.len()).position(|w| w == marker.as_bytes()).unwrap();
    calldata[at..at + marker.len()].fill(0xff);

    let err = op(&mut s, ALICE, FakePolicyAccounting::new(), calldata.clone()).unwrap_err();
    let oracle_error = IB20Asset::IB20AssetCalls::abi_decode_validate(&calldata).unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::AbiDecodeFailed {
            selector: IB20Asset::announceCall::SELECTOR,
            error: oracle_error.to_string(),
        },
        "V1 must keep falling through to the owned decoder's diagnostic, unchanged",
    );
}

#[test]
fn golden_announce_unprivileged_requires_role() {
    assert_unprivileged_requires_role(
        IB20Asset::announceCall {
            internalCalls: vec![],
            id: "x".into(),
            description: String::new(),
            uri: String::new(),
        }
        .abi_encode(),
        operator_role(),
    );
}

// gas: storage-access footprint per op
//
// `gas_deducted` is 0 under the test gas schedule, so we pin the deterministic,
// schedule-independent signal instead: the SLOAD / SSTORE / KECCAK256 op counts a
// call performs. These are the storage-access footprint that drives real gas, so a
// change here (e.g. an extra SLOAD in V1) is caught even when bytes/state/events match.

#[test]
fn golden_gas_footprints() {
    let mut actual = balance_gas();
    actual.extend(config_gas());
    actual.extend([
        (
            "update_multiplier",
            gas(
                |_t| {},
                ADMIN,
                FakePolicyAccounting::new(),
                IB20Asset::updateMultiplierCall { newMultiplier: TokenStorage::WAD * u(2) }
                    .abi_encode(),
            ),
        ),
        (
            "batch_mint",
            gas(
                |_t| {},
                ADMIN,
                {
                    let mut p = FakePolicyAccounting::new();
                    p.allow(0, BOB);
                    p.allow(0, CAROL);
                    p
                },
                IB20Asset::batchMintCall {
                    recipients: vec![BOB, CAROL],
                    amounts: vec![u(30), u(70)],
                }
                .abi_encode(),
            ),
        ),
        (
            "announce",
            gas(
                |_t| {},
                ADMIN,
                FakePolicyAccounting::new(),
                IB20Asset::announceCall {
                    internalCalls: vec![],
                    id: "gas".into(),
                    description: String::new(),
                    uri: String::new(),
                }
                .abi_encode(),
            ),
        ),
        (
            "update_extra_metadata",
            gas(
                |_t| {},
                ADMIN,
                FakePolicyAccounting::new(),
                IB20Asset::updateExtraMetadataCall {
                    key: "category".into(),
                    value: "commodity".into(),
                }
                .abi_encode(),
            ),
        ),
        (
            "permit",
            gas(
                |_t| {},
                anvil_owner(),
                FakePolicyAccounting::new(),
                signed_permit(
                    domain_separator(&mut fresh()),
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
        ("update_multiplier", (0, 1, 0)),
        ("batch_mint", (11, 4, 0)),
        ("announce", (1, 1, 0)),
        ("update_extra_metadata", (0, 1, 0)),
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
        C::transferFromWithMemo(_) => {
            common::covered(&[golden_transfer_from_with_memo_emits_transfer_then_memo])
        }
        C::mintWithMemo(_) => common::covered(&[golden_mint_with_memo_emits_transfer_then_memo]),
        C::burnWithMemo(_) => common::covered(&[golden_burn_with_memo_emits_transfer_then_memo]),

        // mint / burn
        C::mint(_) => common::covered(&[
            golden_mint_privileged_still_enforces_receiver_policy,
            golden_mint_unprivileged_requires_role_and_policy,
            golden_mint_reverts_over_supply_cap,
            golden_mint_reverts_zero_receiver,
        ]),
        C::burn(_) => common::covered(&[
            golden_burn_requires_role_then_reduces_supply,
            golden_burn_reverts_insufficient_balance,
        ]),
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

const _: fn(SC) = |ext| {
    match ext {
        // asset-specific reads
        SC::OPERATOR_ROLE(_) | SC::WAD_PRECISION(_) => {
            common::covered(&[golden_read_operator_role_and_wad])
        }
        SC::multiplier(_)
        | SC::toScaledBalance(_)
        | SC::toRawBalance(_)
        | SC::scaledBalanceOf(_) => common::covered(&[golden_read_multiplier_and_scaled_balances]),
        SC::isAnnouncementIdUsed(_) => common::covered(&[golden_read_is_announcement_id_used]),
        SC::extraMetadata(_) => common::covered(&[golden_read_extra_metadata]),

        // asset-specific mutations
        SC::updateMultiplier(_) => common::covered(&[
            golden_update_multiplier,
            golden_update_multiplier_reverts_zero,
            golden_update_multiplier_unprivileged_requires_role,
        ]),
        SC::batchMint(_) => common::covered(&[
            golden_batch_mint,
            golden_batch_mint_reverts_length_mismatch,
            golden_batch_mint_reverts_empty,
            golden_batch_mint_reverts_when_paused,
            golden_batch_mint_unprivileged_requires_role,
        ]),
        SC::updateExtraMetadata(_) => common::covered(&[
            golden_update_extra_metadata_set,
            golden_update_extra_metadata_remove,
            golden_update_extra_metadata_reverts_empty_key,
            golden_update_extra_metadata_unprivileged_requires_role,
        ]),
        SC::announce(_) => common::covered(&[
            golden_announce_emits_and_runs_internal_calls,
            golden_announce_reverts_id_already_used,
            golden_announce_reverts_internal_call_malformed,
            golden_announce_reverts_nested_announce,
            golden_announce_reverts_internal_call_failed,
            golden_announce_unprivileged_requires_role,
        ]),

        // ERC-8056 scheduled-multiplier surface: introduced at V2 (Cobalt). The frozen V1 (Beryl)
        // wire surface does not declare these selectors, so they stay unknown at V1; V2 behavior is
        // cross-validated by the base-std suite in live-precompile mode.
        SC::uiMultiplier(_)
        | SC::newUIMultiplier(_)
        | SC::effectiveAt(_)
        | SC::balanceOfUI(_)
        | SC::totalSupplyUI(_)
        | SC::updateUIMultiplier(_)
        | SC::cancelUIMultiplierUpdate(_)
        | SC::toUIAmount(_)
        | SC::fromUIAmount(_)
        | SC::MAX_UI_MULTIPLIER(_)
        | SC::supportsInterface(_) => common::covered(&[golden_v2_selectors_unknown_at_v1]),
    }
};
