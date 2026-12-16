//! Golden tests pinning Asset **V3** behavior of the B-20 precompile.
//! See `common` for storage features and how to refresh intentional changes.

use IB20Asset::IB20AssetCalls as SC;
use alloy_primitives::{B256, Bytes, U256, b256};
use alloy_sol_types::{SolCall, SolEvent, SolValue};
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    Asset, AssetAccounting, AssetV3, AssetVersion, AssetVersions, B20_MAX_SUPPLY_CAP, B20AssetInit,
    B20AssetStorage, B20AssetToken, B20PolicyType, B20TokenRole, ERC165_INTERFACE_ID,
    ERC8056_INTERFACE_IDS, FakePolicyAccounting, IB20, IB20Asset, PolicyVersion, TokenAccounting,
};
use base_precompile_storage::{BasePrecompileError, HashMapStorageProvider, StorageCtx};

mod common;
use common::{
    ADMIN, ALICE, BOB, CAROL, CHAIN_ID, MEMO, POLICY_ID, POLICY_ID_2, TOKEN, allow0, anvil_owner,
    assert_token_root as assert_root,
    asset::{AssetVariant, V1_ROOTS, operator_role, warp},
    bless_or_assert_gas, fund, give_role, seize_receiver_policy, signed_permit, storage_at,
    token::Suite,
    u,
};

const SUITE: Suite<AssetVariant> = Suite {
    upgrade: BaseUpgrade::Denim,
    variant: AssetVariant { version: AssetVersion::V3, policy: PolicyVersion::V3 },
    name: "Base Asset",
    symbol: "bASSET",
    roots: V1_ROOTS,
};

token_v3!();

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
);
golden_tests!(token_v2_plus, SUITE);
golden_tests!(memo, SUITE);
golden_tests!(token_v3, SUITE);

// --- fixtures ---------------------------------------------------------------

const NAME: &str = "Base Asset";
const SYMBOL: &str = "bASSET";
const DECIMALS: u8 = 6;
const LOGIC: AssetV3 = AssetV3;

// --- pinned storage hashes (bless with BLESS_GOLDEN=1; see module docs) --------
//
// V3 is a behavior- and layout-preserving copy of V2, so these track V2's roots — but pinned
// independently here: these goldens run `StorageFeatures::Cobalt` (inherited at Denim) while the
// V1 suite runs Legacy, so an op that triggers Cobalt dynamic tail cleanup can diverge from its
// V1 pin. Re-blessing reflects the true Denim snapshot for each.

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

/// Fresh provider with an initialized `Base Asset` at [`TOKEN`], matching the factory
/// bootstrap: the multiplier slot is left physically zero and the getter normalizes it to WAD.
fn fresh() -> HashMapStorageProvider {
    let mut storage = storage_at(BaseUpgrade::Denim);
    StorageCtx::enter(&mut storage, |ctx| {
        let mut token = B20AssetStorage::from_address(TOKEN, ctx);
        token
            .initialize(B20AssetInit {
                name: NAME.into(),
                symbol: SYMBOL.into(),
                supply_cap: B20_MAX_SUPPLY_CAP,
                multiplier: U256::ZERO, // factory INITIAL_MULTIPLIER: physical zero, getter returns WAD
                decimals: DECIMALS,
            })
            .expect("initialize asset");
    });
    storage
}

crate::token_golden_harness! {
    storage: B20AssetStorage,
    token: B20AssetToken,
    versions: AssetVersions,
    version: AssetVersion::V3,
    upgrade: BaseUpgrade::Denim,
    policy: PolicyVersion::V3,
}

/// The V2 EIP-712 domain separator for the token at [`TOKEN`] on [`CHAIN_ID`].
fn domain_separator(storage: &mut HashMapStorageProvider) -> B256 {
    StorageCtx::enter(storage, |ctx| {
        let token = B20AssetToken::with_storage_and_policy(
            B20AssetStorage::from_address(TOKEN, ctx),
            FakePolicyAccounting::new(),
            PolicyVersion::V3,
        );
        LOGIC.domain_separator(&token, CHAIN_ID).unwrap()
    })
}

/// Configures `from` as seizable (not authorized by `SeizeExempt`) and `to` as an authorized
/// `SeizeReceiver`, using two distinct policy ids so the two scopes are independently exercised.
fn make_seizable(token: &mut B20AssetStorage<'_>) {
    token.set_policy_id(B20PolicyType::SeizeExempt.id(), POLICY_ID).unwrap();
    token.set_policy_id(B20PolicyType::SeizeReceiver.id(), POLICY_ID_2).unwrap();
}

// ============================================================================
// version resolver / dispatch envelope
// ============================================================================

#[test]
fn resolver_resolves_v3_from_denim() {
    assert_eq!(AssetVersions::from_base_upgrade(BaseUpgrade::Denim), Some(AssetVersion::V3));
}

// ============================================================================
// batchMint / updateExtraMetadata (behavior-preserving: V1 roots reused)
// ============================================================================

#[test]
fn golden_batch_mint_reverts_token_recipient() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, B20TokenRole::Mint.id(), ALICE));
    let mut policy = FakePolicyAccounting::new();
    policy.allow(0, BOB);
    let err = op(
        &mut s,
        ALICE,
        policy,
        IB20Asset::batchMintCall { recipients: vec![BOB, TOKEN], amounts: vec![u(1), u(1)] }
            .abi_encode(),
    )
    .unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IB20::InvalidReceiver { receiver: TOKEN }));
}

// ============================================================================
// updateMultiplier (V2 semantics: emits UIMultiplierUpdated; clears a live pending)
// ============================================================================

#[test]
fn golden_update_multiplier_emits_ui_multiplier_updated() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    warp(&mut s, U256::ZERO);
    let out = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateMultiplierCall { newMultiplier: B20AssetStorage::WAD * u(2) }.abi_encode(),
    )
    .unwrap();
    assert!(out.is_empty());
    read(&mut s, |t| assert_eq!(t.multiplier().unwrap(), B20AssetStorage::WAD * u(2)));
    assert_eq!(
        *s.get_events(TOKEN).last().unwrap(),
        IB20Asset::UIMultiplierUpdated {
            oldMultiplier: B20AssetStorage::WAD,
            newMultiplier: B20AssetStorage::WAD * u(2),
            effectiveAtTimestamp: U256::ZERO,
        }
        .encode_log_data()
    );
    assert_root("update_multiplier_v2", s, ROOT_UPDATE_MULTIPLIER_V2);
}

#[test]
fn golden_update_multiplier_unprivileged_requires_role() {
    let mut s = fresh();
    let err = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateMultiplierCall { newMultiplier: B20AssetStorage::WAD }.abi_encode(),
    )
    .unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
            account: ALICE,
            neededRole: operator_role(),
        })
    );
}

#[test]
fn golden_update_multiplier_clears_live_pending_and_emits_cancellation() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    warp(&mut s, u(1));
    op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateUIMultiplierCall {
            newMultiplier: B20AssetStorage::WAD * u(3),
            effectiveAt: u(1_000),
        }
        .abi_encode(),
    )
    .unwrap();

    let out = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateMultiplierCall { newMultiplier: B20AssetStorage::WAD * u(5) }.abi_encode(),
    )
    .unwrap();

    assert!(out.is_empty());
    read(&mut s, |t| {
        assert_eq!(t.multiplier().unwrap(), B20AssetStorage::WAD * u(5));
        assert_eq!(t.pending_multiplier().unwrap(), 0);
        assert_eq!(t.pending_effective_at().unwrap(), 0);
    });
    let events = s.get_events(TOKEN);
    assert_eq!(
        events[events.len() - 3],
        IB20Asset::UIMultiplierUpdateCancelled {
            cancelledMultiplier: B20AssetStorage::WAD * u(3),
            cancelledEffectiveAt: u(1_000),
        }
        .encode_log_data()
    );
    assert_eq!(
        events[events.len() - 2],
        IB20Asset::MultiplierUpdated { multiplier: B20AssetStorage::WAD * u(5) }.encode_log_data()
    );
    assert_eq!(
        events[events.len() - 1],
        IB20Asset::UIMultiplierUpdated {
            oldMultiplier: B20AssetStorage::WAD,
            newMultiplier: B20AssetStorage::WAD * u(5),
            effectiveAtTimestamp: u(1),
        }
        .encode_log_data()
    );
    assert_root("update_multiplier_clears_pending", s, ROOT_UPDATE_MULTIPLIER_CLEARS_PENDING);
}

// ============================================================================
// updateUIMultiplier / cancelUIMultiplierUpdate / lazy multiplier reads (new at V2)
// ============================================================================

#[test]
fn golden_update_ui_multiplier_schedules_pending() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    warp(&mut s, u(1));
    let target = B20AssetStorage::WAD * u(3);
    let effective_at = u(1_000);

    let out = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateUIMultiplierCall { newMultiplier: target, effectiveAt: effective_at }
            .abi_encode(),
    )
    .unwrap();

    assert!(out.is_empty());
    read(&mut s, |t| {
        assert_eq!(t.multiplier().unwrap(), B20AssetStorage::WAD);
        assert_eq!(t.pending_multiplier().unwrap(), target.to::<u128>());
        assert_eq!(t.pending_effective_at().unwrap(), effective_at.to::<u64>());
    });
    assert_eq!(
        *s.get_events(TOKEN).last().unwrap(),
        IB20Asset::UIMultiplierUpdated {
            oldMultiplier: B20AssetStorage::WAD,
            newMultiplier: target,
            effectiveAtTimestamp: effective_at,
        }
        .encode_log_data()
    );
    assert_root("update_ui_multiplier", s, ROOT_UPDATE_UI_MULTIPLIER);
}

#[test]
fn golden_multiplier_lazily_flips_at_maturity() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    warp(&mut s, u(1));
    let target = B20AssetStorage::WAD * u(3);
    let effective_at = u(1_000);
    op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateUIMultiplierCall { newMultiplier: target, effectiveAt: effective_at }
            .abi_encode(),
    )
    .unwrap();

    warp(&mut s, u(999));
    let before =
        op(&mut s, ALICE, FakePolicyAccounting::new(), IB20Asset::multiplierCall {}.abi_encode())
            .unwrap();
    assert_eq!(before, Bytes::from(B20AssetStorage::WAD.abi_encode()));

    warp(&mut s, effective_at);
    let after =
        op(&mut s, ALICE, FakePolicyAccounting::new(), IB20Asset::multiplierCall {}.abi_encode())
            .unwrap();
    assert_eq!(after, Bytes::from(target.abi_encode()));

    let ui_alias =
        op(&mut s, ALICE, FakePolicyAccounting::new(), IB20Asset::uiMultiplierCall {}.abi_encode())
            .unwrap();
    assert_eq!(ui_alias, after);
}

#[test]
fn golden_new_ui_multiplier_and_effective_at_reads() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    warp(&mut s, u(1));

    let no_pending = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::newUIMultiplierCall {}.abi_encode(),
    )
    .unwrap();
    assert_eq!(no_pending, Bytes::from(B20AssetStorage::WAD.abi_encode()));
    let no_effective_at =
        op(&mut s, ALICE, FakePolicyAccounting::new(), IB20Asset::effectiveAtCall {}.abi_encode())
            .unwrap();
    assert_eq!(no_effective_at, Bytes::from(U256::ZERO.abi_encode()));

    let target = B20AssetStorage::WAD * u(3);
    let effective_at = u(1_000);
    op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateUIMultiplierCall { newMultiplier: target, effectiveAt: effective_at }
            .abi_encode(),
    )
    .unwrap();

    let pending = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::newUIMultiplierCall {}.abi_encode(),
    )
    .unwrap();
    assert_eq!(pending, Bytes::from(target.abi_encode()));
    let effective_at_read =
        op(&mut s, ALICE, FakePolicyAccounting::new(), IB20Asset::effectiveAtCall {}.abi_encode())
            .unwrap();
    assert_eq!(effective_at_read, Bytes::from(effective_at.abi_encode()));

    warp(&mut s, effective_at);
    let matured = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::newUIMultiplierCall {}.abi_encode(),
    )
    .unwrap();
    assert_eq!(matured, Bytes::from(target.abi_encode()));
}

#[test]
fn golden_balance_of_ui_and_total_supply_ui_scale_by_effective_multiplier() {
    let mut s = fresh();
    seed(&mut s, |t| {
        fund(t, ALICE, u(100));
        give_role(t, operator_role(), ADMIN);
    });
    warp(&mut s, u(1));
    op(
        &mut s,
        ADMIN,
        FakePolicyAccounting::new(),
        IB20Asset::updateUIMultiplierCall {
            newMultiplier: B20AssetStorage::WAD * u(2),
            effectiveAt: u(1_000),
        }
        .abi_encode(),
    )
    .unwrap();

    let pre_maturity = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::balanceOfUICall { account: ALICE }.abi_encode(),
    )
    .unwrap();
    assert_eq!(pre_maturity, Bytes::from(u(100).abi_encode()));

    warp(&mut s, u(1_000));
    let post_maturity = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::balanceOfUICall { account: ALICE }.abi_encode(),
    )
    .unwrap();
    assert_eq!(post_maturity, Bytes::from(u(200).abi_encode()));

    let supply_ui = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::totalSupplyUICall {}.abi_encode(),
    )
    .unwrap();
    assert_eq!(supply_ui, Bytes::from(u(200).abi_encode()));
}

#[test]
fn golden_update_ui_multiplier_reverts_invalid_multiplier() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    warp(&mut s, u(1));
    let err = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateUIMultiplierCall { newMultiplier: U256::ZERO, effectiveAt: u(1_000) }
            .abi_encode(),
    )
    .unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IB20Asset::InvalidMultiplier {}));
}

#[test]
fn golden_update_ui_multiplier_reverts_effective_at_in_past() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    warp(&mut s, u(1_000));
    let err = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateUIMultiplierCall {
            newMultiplier: B20AssetStorage::WAD * u(2),
            effectiveAt: u(999),
        }
        .abi_encode(),
    )
    .unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20Asset::EffectiveAtInPast { effectiveAt: u(999) })
    );
}

#[test]
fn golden_update_ui_multiplier_reverts_effective_at_too_far() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    warp(&mut s, u(1));
    let too_far = U256::from(u64::MAX) + U256::ONE;
    let err = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateUIMultiplierCall {
            newMultiplier: B20AssetStorage::WAD * u(2),
            effectiveAt: too_far,
        }
        .abi_encode(),
    )
    .unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20Asset::EffectiveAtTooFar { effectiveAt: too_far })
    );
}

#[test]
fn golden_update_ui_multiplier_reverts_schedule_overlap() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    warp(&mut s, u(1));
    op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateUIMultiplierCall {
            newMultiplier: B20AssetStorage::WAD * u(2),
            effectiveAt: u(1_000),
        }
        .abi_encode(),
    )
    .unwrap();

    let err = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateUIMultiplierCall {
            newMultiplier: B20AssetStorage::WAD * u(4),
            effectiveAt: u(2_000),
        }
        .abi_encode(),
    )
    .unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20Asset::UIMultiplierUpdateExists { effectiveAt: u(1_000) })
    );
}

#[test]
fn golden_update_ui_multiplier_folds_matured_pending_before_rescheduling() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    warp(&mut s, u(1));
    op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateUIMultiplierCall {
            newMultiplier: B20AssetStorage::WAD * u(2),
            effectiveAt: u(1_000),
        }
        .abi_encode(),
    )
    .unwrap();

    // Warp past maturity, then schedule a second update: the matured 2x must fold into
    // `multiplier` before the new 4x schedule is written.
    warp(&mut s, u(1_500));
    let out = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateUIMultiplierCall {
            newMultiplier: B20AssetStorage::WAD * u(4),
            effectiveAt: u(2_000),
        }
        .abi_encode(),
    )
    .unwrap();

    assert!(out.is_empty());
    read(&mut s, |t| {
        assert_eq!(t.multiplier().unwrap(), B20AssetStorage::WAD * u(2));
        assert_eq!(t.pending_multiplier().unwrap(), (B20AssetStorage::WAD * u(4)).to::<u128>());
        assert_eq!(t.pending_effective_at().unwrap(), 2_000);
    });
    assert_eq!(
        *s.get_events(TOKEN).last().unwrap(),
        IB20Asset::UIMultiplierUpdated {
            oldMultiplier: B20AssetStorage::WAD * u(2),
            newMultiplier: B20AssetStorage::WAD * u(4),
            effectiveAtTimestamp: u(2_000),
        }
        .encode_log_data()
    );
    assert_root("update_ui_multiplier_folds_matured", s, ROOT_UPDATE_UI_MULTIPLIER_FOLDS_MATURED);
}

#[test]
fn golden_update_ui_multiplier_unprivileged_requires_role() {
    let mut s = fresh();
    let err = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateUIMultiplierCall {
            newMultiplier: B20AssetStorage::WAD * u(2),
            effectiveAt: u(1_000),
        }
        .abi_encode(),
    )
    .unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
            account: ALICE,
            neededRole: operator_role(),
        })
    );
}

#[test]
fn golden_cancel_ui_multiplier_update() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    warp(&mut s, u(1));
    op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateUIMultiplierCall {
            newMultiplier: B20AssetStorage::WAD * u(2),
            effectiveAt: u(1_000),
        }
        .abi_encode(),
    )
    .unwrap();

    let out = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::cancelUIMultiplierUpdateCall {}.abi_encode(),
    )
    .unwrap();

    assert!(out.is_empty());
    read(&mut s, |t| {
        assert_eq!(t.multiplier().unwrap(), B20AssetStorage::WAD);
        assert_eq!(t.pending_multiplier().unwrap(), 0);
        assert_eq!(t.pending_effective_at().unwrap(), 0);
    });
    assert_eq!(
        *s.get_events(TOKEN).last().unwrap(),
        IB20Asset::UIMultiplierUpdateCancelled {
            cancelledMultiplier: B20AssetStorage::WAD * u(2),
            cancelledEffectiveAt: u(1_000),
        }
        .encode_log_data()
    );
    assert_root("cancel_ui_multiplier_update", s, ROOT_CANCEL_UI_MULTIPLIER_UPDATE);
}

#[test]
fn golden_cancel_ui_multiplier_update_reverts_when_none() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    let err = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::cancelUIMultiplierUpdateCall {}.abi_encode(),
    )
    .unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IB20Asset::UIMultiplierUpdateDoesNotExist {}));
}

#[test]
fn golden_cancel_ui_multiplier_update_reverts_when_already_matured() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    warp(&mut s, u(1));
    op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateUIMultiplierCall {
            newMultiplier: B20AssetStorage::WAD * u(2),
            effectiveAt: u(1_000),
        }
        .abi_encode(),
    )
    .unwrap();

    warp(&mut s, u(1_000));
    let err = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::cancelUIMultiplierUpdateCall {}.abi_encode(),
    )
    .unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IB20Asset::UIMultiplierUpdateDoesNotExist {}));
}

#[test]
fn golden_cancel_ui_multiplier_update_unprivileged_requires_role() {
    let mut s = fresh();
    let err = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::cancelUIMultiplierUpdateCall {}.abi_encode(),
    )
    .unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
            account: ALICE,
            neededRole: operator_role(),
        })
    );
}

// ============================================================================
// supportsInterface (ERC-165 / ERC-8056, new at V2)
// ============================================================================

#[test]
fn golden_supports_interface_true_for_erc165_and_erc8056_ids() {
    let mut s = fresh();
    for interface_id in
        core::iter::once(ERC165_INTERFACE_ID).chain(ERC8056_INTERFACE_IDS.iter().copied())
    {
        let out = op(
            &mut s,
            ALICE,
            FakePolicyAccounting::new(),
            IB20Asset::supportsInterfaceCall { interfaceId: interface_id }.abi_encode(),
        )
        .unwrap();
        assert_eq!(out, Bytes::from(true.abi_encode()), "interface {interface_id:?} must be true");
    }
}

#[test]
fn golden_supports_interface_false_for_unrelated_id() {
    let mut s = fresh();
    let out = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::supportsInterfaceCall {
            interfaceId: alloy_primitives::FixedBytes::new([0xde, 0xad, 0xbe, 0xef]),
        }
        .abi_encode(),
    )
    .unwrap();
    assert_eq!(out, Bytes::from(false.abi_encode()));
}

#[test]
fn golden_supports_interface_true_for_conversion_extension_id() {
    // The ERC-8056 Conversion extension id (0x57854fc3) is advertised after the interface review.
    let mut s = fresh();
    let out = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::supportsInterfaceCall {
            interfaceId: alloy_primitives::FixedBytes::new([0x57, 0x85, 0x4f, 0xc3]),
        }
        .abi_encode(),
    )
    .unwrap();
    assert_eq!(out, Bytes::from(true.abi_encode()));
}

// ============================================================================
// Interface-review additions (BOP-495): toUIAmount / fromUIAmount aliases route
// to the same logic as their legacy counterparts; MAX_UI_MULTIPLIER exposes the
// setter bound.
// ============================================================================

#[test]
fn golden_to_ui_amount_and_from_ui_amount_alias_conversions() {
    // The ERC-8056 Conversion aliases behave exactly like toScaledBalance / toRawBalance.
    let mut s = fresh();
    seed(&mut s, |t| {
        fund(t, ALICE, u(100));
        t.set_multiplier(B20AssetStorage::WAD * u(2)).unwrap();
    });
    let ui = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::toUIAmountCall { rawAmount: u(100) }.abi_encode(),
    )
    .unwrap();
    assert_eq!(ui, Bytes::from(u(200).abi_encode()));

    let raw = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::fromUIAmountCall { uiAmount: u(200) }.abi_encode(),
    )
    .unwrap();
    assert_eq!(raw, Bytes::from(u(100).abi_encode()));
}

#[test]
fn golden_max_ui_multiplier_returns_uint128_max() {
    let mut s = fresh();
    let out = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::MAX_UI_MULTIPLIERCall {}.abi_encode(),
    )
    .unwrap();
    assert_eq!(out, Bytes::from(U256::from(u128::MAX).abi_encode()));
}

// ============================================================================
// announce (V2 semantics: inner updateMultiplier now emits UIMultiplierUpdated)
// ============================================================================

#[test]
fn golden_announce_emits_and_runs_internal_calls() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    // The inner `updateMultiplier` call's `UIMultiplierUpdated` event carries `now`, so the
    // timestamp must be pinned for the root hash below to be deterministic.
    warp(&mut s, U256::ZERO);
    let inner =
        IB20Asset::updateMultiplierCall { newMultiplier: B20AssetStorage::WAD * u(2) }.abi_encode();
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
        assert_eq!(t.multiplier().unwrap(), B20AssetStorage::WAD * u(2));
    });
    let events = s.get_events(TOKEN);
    // Announcement, then the inner updateMultiplier's MultiplierUpdated + UIMultiplierUpdated,
    // then EndAnnouncement.
    assert_eq!(
        events[events.len() - 4],
        IB20Asset::Announcement {
            caller: ALICE,
            id: "2026-split".into(),
            description: "2:1 split".into(),
            uri: "ipfs://split".into(),
        }
        .encode_log_data()
    );
    assert_eq!(events[events.len() - 3].topics()[0], IB20Asset::MultiplierUpdated::SIGNATURE_HASH);
    assert_eq!(
        events[events.len() - 2].topics()[0],
        IB20Asset::UIMultiplierUpdated::SIGNATURE_HASH
    );
    assert_eq!(
        *events.last().unwrap(),
        IB20Asset::EndAnnouncement { id: "2026-split".into() }.encode_log_data()
    );
    assert_root("announce_v2", s, ROOT_ANNOUNCE_V2);
}

#[test]
fn golden_announce_reverts_id_already_used() {
    let mut s = fresh();
    seed(&mut s, |t| {
        give_role(t, operator_role(), ALICE);
        t.mark_announcement_id_used("dup").unwrap();
    });
    let err = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::announceCall {
            internalCalls: vec![],
            id: "dup".into(),
            description: String::new(),
            uri: String::new(),
        }
        .abi_encode(),
    )
    .unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20Asset::AnnouncementIdAlreadyUsed { id: "dup".into() })
    );
}

/// Cantina #16 follow-up: the same malformed `announce` (invalid UTF-8 in `id`) short-circuits at
/// V3/Denim (inherited from V2/Cobalt) with a cheap, calldata-size-independent rejection instead
/// of paying the owned decoder's O(aliases · `tail_bytes`) diagnostic construction. Contrast with
/// `golden_announce_malformed_id_stays_on_owned_diagnostic_at_v1` in the V1 suite, which pins the
/// opposite: the frozen version must never take this path.
#[test]
fn golden_announce_malformed_id_short_circuits_at_v3() {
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

#[test]
fn golden_announce_reverts_nested_announce() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    let nested = Bytes::from(
        IB20Asset::announceCall {
            internalCalls: vec![],
            id: "inner".into(),
            description: String::new(),
            uri: String::new(),
        }
        .abi_encode(),
    );
    let err = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::announceCall {
            internalCalls: vec![nested],
            id: "outer".into(),
            description: String::new(),
            uri: String::new(),
        }
        .abi_encode(),
    )
    .unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IB20Asset::AnnouncementInProgress {}));
}

#[test]
fn golden_announce_reverts_internal_call_malformed() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    let malformed = Bytes::from(vec![0x01u8, 0x02]);
    let err = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::announceCall {
            internalCalls: vec![malformed.clone()],
            id: "x".into(),
            description: String::new(),
            uri: String::new(),
        }
        .abi_encode(),
    )
    .unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20Asset::InternalCallMalformed { call: malformed })
    );
}

#[test]
fn golden_announce_reverts_internal_call_failed() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    // A valid selector whose business logic reverts (zero multiplier) => wrapped.
    let inner =
        Bytes::from(IB20Asset::updateMultiplierCall { newMultiplier: U256::ZERO }.abi_encode());
    let err = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::announceCall {
            internalCalls: vec![inner.clone()],
            id: "x".into(),
            description: String::new(),
            uri: String::new(),
        }
        .abi_encode(),
    )
    .unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IB20Asset::InternalCallFailed { call: inner }));
}

#[test]
fn golden_announce_unprivileged_requires_role() {
    let mut s = fresh();
    let err = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::announceCall {
            internalCalls: vec![],
            id: "x".into(),
            description: String::new(),
            uri: String::new(),
        }
        .abi_encode(),
    )
    .unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
            account: ALICE,
            neededRole: operator_role(),
        })
    );
}

// ============================================================================
// gas: storage-access footprint per op
// ============================================================================
//
// `gas_deducted` is 0 under the test gas schedule, so we pin the deterministic,
// schedule-independent signal instead: the SLOAD / SSTORE / KECCAK256 op counts a
// call performs. These are the storage-access footprint that drives real gas, so a
// change here (e.g. an extra SLOAD in V2) is caught even when bytes/state/events match.

#[test]
fn golden_gas_footprints() {
    let actual: Vec<(&str, (u64, u64, u64))> = vec![
        (
            "transfer",
            gas(
                |t| fund(t, ALICE, u(100)),
                ALICE,
                FakePolicyAccounting::new(),
                IB20::transferCall { to: BOB, amount: u(30) }.abi_encode(),
            ),
        ),
        (
            "transfer_from",
            gas(
                |t| {
                    fund(t, ALICE, u(100));
                    t.set_allowance(ALICE, BOB, u(40)).unwrap();
                },
                BOB,
                FakePolicyAccounting::new(),
                IB20::transferFromCall { from: ALICE, to: BOB, amount: u(30) }.abi_encode(),
            ),
        ),
        (
            "approve",
            gas(
                |_t| {},
                ALICE,
                FakePolicyAccounting::new(),
                IB20::approveCall { spender: BOB, amount: u(50) }.abi_encode(),
            ),
        ),
        (
            "mint",
            gas(
                |_t| {},
                ADMIN,
                allow0(BOB),
                IB20::mintCall { to: BOB, amount: u(100) }.abi_encode(),
            ),
        ),
        (
            "burn",
            gas(
                |t| {
                    fund(t, ALICE, u(100));
                    give_role(t, B20TokenRole::Burn.id(), ALICE);
                },
                ALICE,
                FakePolicyAccounting::new(),
                IB20::burnCall { amount: u(40) }.abi_encode(),
            ),
        ),
        (
            "burn_blocked",
            gas(
                |t| {
                    fund(t, ALICE, u(100));
                    t.set_policy_id(B20PolicyType::TransferSender.id(), POLICY_ID).unwrap();
                },
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::burnBlockedCall { from: ALICE, amount: u(40) }.abi_encode(),
            ),
        ),
        (
            "seize",
            gas(
                |t| {
                    fund(t, ALICE, u(100));
                    give_role(t, B20TokenRole::Seize.id(), ADMIN);
                    make_seizable(t);
                },
                ADMIN,
                seize_receiver_policy(BOB),
                IB20::seizeWithMemoCall { from: ALICE, to: BOB, amount: u(40), memo: MEMO }
                    .abi_encode(),
            ),
        ),
        (
            "pause",
            gas(
                |_t| {},
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::pauseCall { features: vec![IB20::PausableFeature::MINT] }.abi_encode(),
            ),
        ),
        (
            "unpause",
            gas(
                |_t| {},
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::unpauseCall { features: vec![IB20::PausableFeature::MINT] }.abi_encode(),
            ),
        ),
        (
            "update_supply_cap",
            gas(
                |_t| {},
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::updateSupplyCapCall { newSupplyCap: u(1_000) }.abi_encode(),
            ),
        ),
        (
            "update_name",
            gas(
                |_t| {},
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::updateNameCall { newName: "New Name".into() }.abi_encode(),
            ),
        ),
        (
            "update_symbol",
            gas(
                |_t| {},
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::updateSymbolCall { newSymbol: "USDX".into() }.abi_encode(),
            ),
        ),
        (
            "update_contract_uri",
            gas(
                |_t| {},
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::updateContractURICall { newURI: "ipfs://x".into() }.abi_encode(),
            ),
        ),
        (
            "grant_role",
            gas(
                |_t| {},
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::grantRoleCall { role: B20TokenRole::Mint.id(), account: ALICE }.abi_encode(),
            ),
        ),
        (
            "revoke_role",
            gas(
                |t| give_role(t, B20TokenRole::Mint.id(), ALICE),
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::revokeRoleCall { role: B20TokenRole::Mint.id(), account: ALICE }.abi_encode(),
            ),
        ),
        (
            "set_role_admin",
            gas(
                |_t| {},
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::setRoleAdminCall {
                    role: B20TokenRole::Mint.id(),
                    newAdminRole: B20TokenRole::Metadata.id(),
                }
                .abi_encode(),
            ),
        ),
        (
            "update_policy",
            gas(
                |_t| {},
                ADMIN,
                {
                    let mut p = FakePolicyAccounting::new();
                    p.create_existing_policy(7);
                    p
                },
                IB20::updatePolicyCall {
                    policyScope: B20PolicyType::TransferSender.id(),
                    newPolicyId: 7,
                }
                .abi_encode(),
            ),
        ),
        (
            "update_multiplier",
            gas(
                |_t| {},
                ADMIN,
                FakePolicyAccounting::new(),
                IB20Asset::updateMultiplierCall { newMultiplier: B20AssetStorage::WAD * u(2) }
                    .abi_encode(),
            ),
        ),
        (
            "update_ui_multiplier",
            gas(
                |_t| {},
                ADMIN,
                FakePolicyAccounting::new(),
                IB20Asset::updateUIMultiplierCall {
                    newMultiplier: B20AssetStorage::WAD * u(2),
                    effectiveAt: u(1_000),
                }
                .abi_encode(),
            ),
        ),
        (
            "cancel_ui_multiplier_update",
            gas(
                |t| {
                    t.set_pending_and_effective_at(
                        (B20AssetStorage::WAD * u(2)).to::<u128>(),
                        1_000,
                    )
                    .unwrap();
                },
                ADMIN,
                FakePolicyAccounting::new(),
                IB20Asset::cancelUIMultiplierUpdateCall {}.abi_encode(),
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
    ];

    let expected: &[(&str, (u64, u64, u64))] = &[
        ("transfer", (3, 2, 0)),
        ("transfer_from", (4, 3, 0)),
        ("approve", (0, 1, 0)),
        ("mint", (5, 2, 0)),
        ("burn", (4, 2, 0)),
        ("burn_blocked", (4, 2, 0)),
        ("seize", (6, 2, 0)),
        ("pause", (1, 1, 0)),
        ("unpause", (1, 1, 0)),
        ("update_supply_cap", (2, 1, 0)),
        ("update_name", (1, 1, 0)),
        ("update_symbol", (1, 1, 0)),
        ("update_contract_uri", (1, 1, 0)),
        ("grant_role", (1, 1, 0)),
        ("revoke_role", (1, 1, 0)),
        ("set_role_admin", (1, 1, 0)),
        ("update_policy", (2, 1, 0)),
        ("update_multiplier", (4, 1, 0)),
        ("update_ui_multiplier", (3, 1, 0)),
        ("cancel_ui_multiplier_update", (3, 1, 0)),
        ("batch_mint", (11, 4, 0)),
        ("announce", (1, 1, 0)),
        ("update_extra_metadata", (1, 1, 0)),
        ("permit", (3, 2, 5)),
    ];

    bless_or_assert_gas(&actual, expected);
}

asset_v2_plus!(golden_batch_mint_reverts_token_recipient);
