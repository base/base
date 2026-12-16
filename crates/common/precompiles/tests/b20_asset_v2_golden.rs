//! Golden tests pinning Asset **V2** behavior of the B-20 precompile.
//! See `common` for storage features and how to refresh intentional changes.

use IB20Asset::IB20AssetCalls as SC;
use alloy_primitives::{B256, b256};
use alloy_sol_types::SolCall;
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    AssetVersion, AssetVersions as TokenVersions, FakePolicyAccounting, IB20Asset, PolicyVersion,
};
use base_precompile_storage::BasePrecompileError;

mod common;
use common::{
    ALICE,
    asset::{AssetSuite, AssetVariant, V1_ROOTS},
    token::Suite,
};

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

const SUITE: AssetSuite = AssetSuite(Suite {
    upgrade: BaseUpgrade::Cobalt,
    variant: AssetVariant { version: AssetVersion::V2, policy: PolicyVersion::V2 },
    name: "Base Asset",
    symbol: "bASSET",
    roots: V1_ROOTS,
});

token_v2!();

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

asset_v2_plus!();
