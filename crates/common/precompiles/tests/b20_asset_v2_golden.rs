//! Golden tests pinning Asset **V2** behavior of the B-20 precompile.
//!
//! V2 activates at Cobalt as a self-contained copy of V1 that adds the ERC-8056 "Scaled UI
//! Amount" scheduled-multiplier surface (lazy multiplier, `updateUIMultiplier` /
//! `cancelUIMultiplierUpdate`, ERC-165 advertisement) and the common `seizeWithMemo` surface.
//! Every op that does not touch those two additions carries V1's verbatim body, and storage is
//! append-only, so — following the same precedent as `b20_policy_v2_golden.rs` — the
//! behavior-preserving ops below pin their own roots independently: this suite locks V2's
//! behavior on its own (a future edit to V2 that changes state, events, or gas must re-bless
//! these roots). Because these goldens run production Cobalt storage features (see below) while
//! the V1 suite runs Legacy, a behavior-preserving op's root matches V1's only when the op does
//! not trigger Cobalt's dynamic tail cleanup; ops that write shrinking dynamic values
//! (name/symbol/contract-URI) can legitimately diverge from V1's Legacy pin. Ops that differ at
//! V2 (`updateMultiplier`'s event, `announce`'s inner-call event) get their own fresh pins, as do
//! the wholly new ops (`updateUIMultiplier`, `cancelUIMultiplierUpdate`, `seizeWithMemo`,
//! `supportsInterface`).
//!
//! Every op is driven through the **version-resolver-gated** dispatch path
//! (`BaseUpgrade::Cobalt` -> `AssetVersion::V2`) against the real EVM-backed `B20AssetStorage`
//! over `HashMapStorageProvider` configured with `StorageFeatures::Cobalt` (the production
//! storage config at Cobalt), with a `FakePolicyAccounting` for deterministic allow/block
//! decisions. Each case asserts:
//!   1. exact returned ABI bytes (or the typed revert),
//!   2. resulting state (balances / supply / roles / allowances / multiplier / metadata / storage),
//!   3. emitted events, and
//!   4. a per-case keccak storage **hash** snapshot (the frozen-manifest baseline).
//!
//! ## Blessing storage hashes
//! State-root constants below are pinned. To (re)generate them after an intentional change, run:
//! `BLESS_GOLDEN=1 cargo test -p base-common-precompiles --features test-utils \
//!    --test b20_asset_v2_golden -- --nocapture` and copy the printed `GOLDEN_ROOT` values.

use IB20::IB20Calls as C;
use IB20Asset::IB20AssetCalls as SC;
use alloy_primitives::{Address, B256, Bytes, U256, b256, keccak256};
use alloy_sol_types::{SolCall, SolError, SolEvent, SolValue};
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    Asset, AssetAccounting, AssetV2, AssetVersion, AssetVersions as TokenVersions,
    B20_MAX_SUPPLY_CAP, B20AssetInit, B20AssetStorage as TokenStorage,
    B20AssetToken as TokenInstance, B20PolicyType, B20TokenRole, ERC165_INTERFACE_ID,
    ERC8056_INTERFACE_IDS, FakePolicyAccounting, IB20, IB20Asset, NoopPrecompileCallObserver,
    PolicyVersion, TokenAccounting,
};
use base_precompile_storage::{BasePrecompileError, Handler, HashMapStorageProvider, StorageCtx};

mod common;
use common::{
    ADMIN, ALICE, BOB, CAROL, CHAIN_ID, MEMO, POLICY_ID, POLICY_ID_2, TOKEN, allow0, anvil_owner,
    assert_token_root as assert_root, bless_or_assert_gas, fund, give_role, last_topic0, ok_true,
    seize_receiver_policy, signed_permit, storage_at, u,
};

// --- fixtures ---------------------------------------------------------------

const UPGRADE: BaseUpgrade = BaseUpgrade::Cobalt;
const TOKEN_VERSION: AssetVersion = AssetVersion::V2;
const POLICY_VERSION: PolicyVersion = PolicyVersion::V2;

const NAME: &str = "Base Asset";
const SYMBOL: &str = "bASSET";
const DECIMALS: u8 = 6;
const LOGIC: AssetV2 = AssetV2;

// --- pinned storage hashes (bless with BLESS_GOLDEN=1; see module docs) --------
//
// These ops carry V1's unmodified body at V2 and storage is append-only, so their snapshots track
// V1's — but pinned independently here: these goldens run `StorageFeatures::Cobalt` while the V1
// suite runs Legacy, so an op that triggers Cobalt dynamic tail cleanup can diverge from its V1
// pin. Re-blessing reflects the true Cobalt snapshot for each.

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
const ROOT_MULTIPLIER_SCALED: B256 =
    b256!("686201a1ea687d57677c2b0bbf82da29be8e43b7028935651294f77cbd4e32e2");
const ROOT_ANNOUNCE_ID_USED: B256 =
    b256!("37d104dac2c6bafec2e0eb2ad0c48e463dfae4d239102367249be33c55446cdb");
const ROOT_EXTRA_METADATA_READ: B256 =
    b256!("a7235b360a5c2cf33b1706c9c37c25aff8cf029b6072335922e9bda7616c632f");
const ROOT_BATCH_MINT: B256 =
    b256!("f3c6787115aee5f808fae895bc4a6f1eb895a476e273de0e4e2e35de70bc84e8");
const ROOT_METADATA_SET: B256 =
    b256!("eb23e81c02299fc34cf9471b38d9f606e59fcf6dd6d0aff446b9f831e90eba8a");
const ROOT_METADATA_REMOVE: B256 =
    b256!("28c8bef2b1b23198ab03bef1cae027031f9e993be2630f16218f0cf8a73422eb");
const ROOT_GRANT_DEFAULT_ADMIN: B256 =
    b256!("e47421a3157f752161dd7daaa3a042639cb27e92a7d6045a0a541f014feb03ec");
const ROOT_GRANT_IDEMPOTENT: B256 =
    b256!("05e26defbbd563cd07319fe3155331476630d5ea43ff8da11ac2283c01253cb8");

// --- pinned storage hashes: V2-only (bless with BLESS_GOLDEN=1) --------------
//
// Genuinely new at V2, or diverging from V1's pinned behavior (updateMultiplier's event changed;
// announce's inner updateMultiplier call therefore emits a different event too).

const ROOT_UPDATE_MULTIPLIER_V2: B256 =
    b256!("fedb235aa7953b3224856747a42ef936f814559763791f14126249a05f5f9a6b");
const ROOT_UPDATE_MULTIPLIER_CLEARS_PENDING: B256 =
    b256!("1bcd7dd7a84d36e144d3f9a4547acda2eb80f6622ed7eec9a8cd6ad3a021f0ba");
const ROOT_UPDATE_UI_MULTIPLIER: B256 =
    b256!("45900c3ea027f3f8b2943b15ce566961186a69b2b0ce8b0f4a1578cad75f6ee9");
const ROOT_UPDATE_UI_MULTIPLIER_FOLDS_MATURED: B256 =
    b256!("a0942971f4c3b38bd0d2ebd19730bda7585f517774ffaf8d7c5ba21c5cf63475");
const ROOT_CANCEL_UI_MULTIPLIER_UPDATE: B256 =
    b256!("7473a102f829e2eeea1b73c3458a4b88422d022a8faea4189ac91cb20793a81c");
const ROOT_SEIZE: B256 = b256!("1aba53dba437cfde3f7938c1d4c02cce8c3df5b629dfa49637edaac20e052a6a");
const ROOT_ANNOUNCE_V2: B256 =
    b256!("5b3ea1fe17f441ce9e5d82f0764ce177f818fad8118cd1358fe74cbfafcde5e1");

// --- harness ----------------------------------------------------------------

include!("common/asset.rs");
include!("common/token.rs");
include!("common/asset_v2_plus.rs");
include!("common/token_v2_plus.rs");
include!("common/memo.rs");
include!("common/token_v2.rs");

// version resolver / dispatch envelope

#[test]
fn resolver_resolves_v2_at_cobalt() {
    assert_eq!(TokenVersions::from_base_upgrade(BaseUpgrade::Cobalt), Some(AssetVersion::V2));
}

/// Cantina #16 follow-up: the same malformed `announce` (invalid UTF-8 in `id`) short-circuits at
/// V2/Cobalt with a cheap, calldata-size-independent rejection instead of paying the owned
/// decoder's O(aliases · `tail_bytes`) diagnostic construction. Contrast with
/// `golden_announce_malformed_id_stays_on_owned_diagnostic_at_v1` in the V1 suite, which pins the
/// opposite: the frozen version must never take this path.
#[test]
fn golden_announce_malformed_id_short_circuits_at_v2() {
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

    let err = op(&mut s, ALICE, FakePolicyAccounting::new(), calldata).unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::AbiDecodeFailed {
            selector: IB20Asset::announceCall::SELECTOR,
            error: "announce: malformed bytes[] payload".to_string(),
        },
        "V2 must reject with the bounded, calldata-size-independent error",
    );
}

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
        // ERC-8056 Conversion extension aliases of toScaledBalance / toRawBalance.
        SC::toUIAmount(_) | SC::fromUIAmount(_) => {
            common::covered(&[golden_to_ui_amount_and_from_ui_amount_alias_conversions])
        }
        SC::MAX_UI_MULTIPLIER(_) => {
            common::covered(&[golden_max_ui_multiplier_returns_uint128_max])
        }
        SC::isAnnouncementIdUsed(_) => common::covered(&[golden_read_is_announcement_id_used]),
        SC::extraMetadata(_) => common::covered(&[golden_read_extra_metadata]),

        // asset-specific mutations
        SC::updateMultiplier(_) => common::covered(&[
            golden_update_multiplier_emits_ui_multiplier_updated,
            golden_update_multiplier_reverts_zero,
            golden_update_multiplier_unprivileged_requires_role,
            golden_update_multiplier_clears_live_pending_and_emits_cancellation,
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

        // ERC-8056 scheduled-multiplier surface: introduced at V2 (Cobalt).
        SC::uiMultiplier(_) => common::covered(&[golden_multiplier_lazily_flips_at_maturity]),
        SC::newUIMultiplier(_) | SC::effectiveAt(_) => {
            common::covered(&[golden_new_ui_multiplier_and_effective_at_reads])
        }
        SC::balanceOfUI(_) | SC::totalSupplyUI(_) => common::covered(&[
            golden_balance_of_ui_and_total_supply_ui_scale_by_effective_multiplier,
        ]),
        SC::updateUIMultiplier(_) => common::covered(&[
            golden_update_ui_multiplier_schedules_pending,
            golden_update_ui_multiplier_reverts_invalid_multiplier,
            golden_update_ui_multiplier_reverts_effective_at_in_past,
            golden_update_ui_multiplier_reverts_effective_at_too_far,
            golden_update_ui_multiplier_reverts_schedule_overlap,
            golden_update_ui_multiplier_folds_matured_pending_before_rescheduling,
            golden_update_ui_multiplier_unprivileged_requires_role,
        ]),
        SC::cancelUIMultiplierUpdate(_) => common::covered(&[
            golden_cancel_ui_multiplier_update,
            golden_cancel_ui_multiplier_update_reverts_when_none,
            golden_cancel_ui_multiplier_update_reverts_when_already_matured,
            golden_cancel_ui_multiplier_update_unprivileged_requires_role,
        ]),
        SC::supportsInterface(_) => common::covered(&[
            golden_supports_interface_true_for_erc165_and_erc8056_ids,
            golden_supports_interface_false_for_unrelated_id,
            golden_supports_interface_true_for_conversion_extension_id,
        ]),
    }
};
