//! Golden tests pinning Asset **V3** behavior of the B-20 precompile.
//! See `common` for storage features and how to refresh intentional changes.

use IB20Asset::IB20AssetCalls as SC;
use alloy_primitives::{B256, b256};
use alloy_sol_types::SolCall;
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    AssetV3, AssetVersion, AssetVersions as TokenVersions, B20TokenRole, FakePolicyAccounting,
    IB20, IB20Asset, PolicyVersion,
};
use base_precompile_storage::BasePrecompileError;

#[path = "common/asset.rs"]
#[doc(hidden)]
pub mod asset;
mod common;
#[path = "common/token_v3_coverage.rs"]
mod coverage;

use asset::token::{Roots, Suite, seed};
use common::{ALICE, BOB, TOKEN, give_role, u};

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

const SUITE: Suite<AssetV3> = Suite {
    upgrade: BaseUpgrade::Denim,
    logic: AssetV3,
    version: AssetVersion::V3,
    policy: PolicyVersion::V3,
    name: "Base Asset",
    symbol: "bASSET",
    roots: Roots {
        approve: b256!("eb54df6e31bdfe6ff3b9c898e776c7a9aa6249604c421c247014bfe38c5320d5"),
        burn: b256!("ade155c4138f7b71f96ace7ac3a5804c10e94c421d79331c790867ba79bf66c1"),
        burn_blocked: b256!("5249765fc1a60e0cca911b0dfca10bcc7c4afd23e15b1b7dbc3d4e91bb9e4603"),
        burn_with_memo: b256!("f2dc0e262f62cde4e299e8d2bba339f9cd2d28cc25607a327553d324db6e7596"),
        fresh: b256!("e29cabf2f5d0e0eedebf4697b61ad93a4a24fa2d911d4004d641bb0b123fa091"),
        grant_default_admin: b256!(
            "e47421a3157f752161dd7daaa3a042639cb27e92a7d6045a0a541f014feb03ec"
        ),
        grant_idempotent: b256!("05e26defbbd563cd07319fe3155331476630d5ea43ff8da11ac2283c01253cb8"),
        grant_role: b256!("db7327c728187786e000a33766fc33d14f6e990b40b467388e46bf92fe1270f4"),
        mint_priv: b256!("9028416ca6edfb4e75add6f4f9a93b5bf19fe6a04d5b57c5a49ded3009cf3f39"),
        mint_unpriv: b256!("3374c9af2e12ba5ec092f1c4f1f52142110af23ac420f0eb5153bc18b2788666"),
        mint_with_memo: b256!("7d1fce256019cc70fd7f68fb4f6070aca3fb313f4a31ed99aa42acacc65affe8"),
        pause: b256!("1c2af409faaa966d7e866226209ad6e34784c8f6b34771a5857f3592cdd269fa"),
        permit: b256!("073a87de0e60125aeb9df668b6d9462d33559bd8696360dc0fc87ad062545803"),
        renounce_last_admin: b256!(
            "4e3aaeac81242cb1de6434972071d768a40283dc2b428b915125db89b5a35d5d"
        ),
        renounce_role: b256!("d51de5372be373c54b010cf92edd87a100b94142641b251e1cc0d3a38d35a50a"),
        revoke_role: b256!("bae23d9d6012567505cb15687219c903a7f6264221ae1ce651b157f796116791"),
        set_role_admin: b256!("8b9c7bb4b91bea8469409833f010f0e7d599bec804863b28f8d7c643d2e8f9ee"),
        transfer_from_finite: b256!(
            "826132aed4b216cb6157dfbe2eee15c5529b40c640532dc1edd39023d7bfe43e"
        ),
        transfer_from_infinite: b256!(
            "c7c98558f1eefd845c4c8ae6994cfe27921f7e1f75b32a06b1042aea23eedbed"
        ),
        transfer_from_with_memo: b256!(
            "d8a423aeeb838ccf840c3304426a44affa08f7e4c73dab6b6d0355ea9a93cb55"
        ),
        transfer_priv: b256!("8a8c95a5a46fd1968f924479897846bdd2a1cc88c8365741c782c47b0d3ffa81"),
        transfer_unpriv: b256!("63c542ccf49f3be8d67a0e5fc4d1d0f6126e81157d1b1b53b969154ddf9a4f8b"),
        transfer_with_memo: b256!(
            "1373d29ddaf8cf795c185c179ccd72a3be6a518eaf6e909bc660f0d9c430faa2"
        ),
        unpause: b256!("6487edf62f45d0209b1d93e668a6d7b7879133062927908c2fd2addd0d7c649f"),
        update_contract_uri: b256!(
            "b9110c98a36b52516f37b6e7b2f1ca7bf45a7a69d882bd73fbd12307d0c24aa7"
        ),
        update_name: b256!("1d4993119f19447ea2738eafadf0dd6fd4d9843ebff11af78f6140c60522f3cd"),
        update_policy: b256!("17c384f3c7009cde9c64520ca48e735f0e74ff44a1c20f5f835252ed5316d633"),
        update_supply_cap: b256!(
            "b7da26ed4139cc7f730792550ee8ce46e0c1d9d7fe480e580d6772ea5000d09b"
        ),
        update_symbol: b256!("5948dd0afd2cfe783d54fa684a0e79f74afb28ebf3a699868f0e43a607039b9d"),
    },
};

golden_tests!(asset, SUITE);
golden_tests!(SUITE;
    golden_read_multiplier_and_scaled_balances(ROOT_MULTIPLIER_SCALED),
    golden_read_is_announcement_id_used(ROOT_ANNOUNCE_ID_USED),
    golden_read_extra_metadata(ROOT_EXTRA_METADATA_READ),
    golden_batch_mint(ROOT_BATCH_MINT),
    golden_update_extra_metadata_set(ROOT_METADATA_SET),
);
golden_tests!(token, SUITE);
golden_tests!(asset_v2_plus, SUITE);
golden_tests!(SUITE;
    golden_seize_moves_balance_emits_transfer_memo_seized(ROOT_SEIZE),
    golden_update_extra_metadata_remove(ROOT_METADATA_REMOVE),
    golden_update_multiplier_emits_ui_multiplier_updated(ROOT_UPDATE_MULTIPLIER_V2),
    golden_update_multiplier_clears_live_pending_and_emits_cancellation(ROOT_UPDATE_MULTIPLIER_CLEARS_PENDING),
    golden_update_ui_multiplier_schedules_pending(ROOT_UPDATE_UI_MULTIPLIER),
    golden_update_ui_multiplier_folds_matured_pending_before_rescheduling(ROOT_UPDATE_UI_MULTIPLIER_FOLDS_MATURED),
    golden_cancel_ui_multiplier_update(ROOT_CANCEL_UI_MULTIPLIER_UPDATE),
    golden_announce_emits_and_runs_internal_calls(ROOT_ANNOUNCE_V2),
);
golden_tests!(token_v2_plus, SUITE);
golden_tests!(memo, SUITE);
golden_tests!(token_v3, SUITE);

// version resolver / dispatch envelope

#[test]
fn resolver_resolves_v3_from_denim() {
    assert_eq!(TokenVersions::from_base_upgrade(BaseUpgrade::Denim), Some(AssetVersion::V3));
}

#[test]
fn golden_batch_mint_reverts_token_recipient() {
    let mut s = SUITE.fresh();
    seed(&mut s, |t| give_role(t, B20TokenRole::Mint.id(), ALICE));
    let mut policy = FakePolicyAccounting::new();
    policy.allow(0, BOB);
    let err = SUITE
        .op(
            &mut s,
            ALICE,
            policy,
            IB20Asset::batchMintCall { recipients: vec![BOB, TOKEN], amounts: vec![u(1), u(1)] }
                .abi_encode(),
        )
        .unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IB20::InvalidReceiver { receiver: TOKEN }));
}

/// Cantina #16 follow-up: the same malformed `announce` (invalid UTF-8 in `id`) short-circuits at
/// V3/Denim (inherited from V2/Cobalt) with a cheap, calldata-size-independent rejection instead
/// of paying the owned decoder's O(aliases · `tail_bytes`) diagnostic construction. Contrast with
/// `golden_announce_malformed_id_stays_on_owned_diagnostic_at_v1` in the V1 suite, which pins the
/// opposite: the frozen version must never take this path.
#[test]
fn golden_announce_malformed_id_short_circuits_at_v3() {
    let mut s = SUITE.fresh();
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

    let err = SUITE.op(&mut s, ALICE, FakePolicyAccounting::new(), calldata).unwrap_err();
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
            golden_batch_mint_reverts_token_recipient,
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
