/// Advances the provider's block timestamp, for maturity/scheduling assertions.
const fn warp(storage: &mut HashMapStorageProvider, ts: U256) {
    storage.set_timestamp(ts);
}

// seizeWithMemo (new at V2)

#[test]
fn golden_seize_moves_balance_emits_transfer_memo_seized() {
    let mut s = fresh();
    seed(&mut s, |t| {
        fund(t, ALICE, u(100));
        give_role(t, B20TokenRole::Seize.id(), ADMIN);
        make_seizable(t);
    });
    let out = op(
        &mut s,
        ADMIN,
        seize_receiver_policy(BOB),
        IB20::seizeWithMemoCall { from: ALICE, to: BOB, amount: u(40), memo: MEMO }.abi_encode(),
    )
    .unwrap();

    assert!(out.is_empty(), "seizeWithMemo is a void admin op (no bool return)");
    read(&mut s, |t| {
        assert_eq!(t.balance_of(ALICE).unwrap(), u(60));
        assert_eq!(t.balance_of(BOB).unwrap(), u(40));
    });
    let events = s.get_events(TOKEN);
    assert_eq!(events[events.len() - 3].topics()[0], IB20::Transfer::SIGNATURE_HASH);
    assert_eq!(events[events.len() - 2].topics()[0], IB20::Memo::SIGNATURE_HASH);
    assert_eq!(
        events[events.len() - 1],
        IB20::Seized { caller: ADMIN, from: ALICE, to: BOB, amount: u(40) }.encode_log_data()
    );
    assert_root("seize", s, ROOT_SEIZE);
}

#[test]
fn golden_seize_reverts_zero_from() {
    let mut s = fresh();
    seed(&mut s, |t| {
        give_role(t, B20TokenRole::Seize.id(), ADMIN);
        // A non-default `SeizeExempt` treats the zero address as seizable; the `from != 0` guard
        // still rejects a zero-amount seize that would otherwise emit a mint-like Transfer(0x0,..).
        make_seizable(t);
    });
    let err = op(
        &mut s,
        ADMIN,
        FakePolicyAccounting::new(),
        IB20::seizeWithMemoCall { from: Address::ZERO, to: BOB, amount: u(0), memo: MEMO }
            .abi_encode(),
    )
    .unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IB20::InvalidSender { sender: Address::ZERO }));
}

/// V2 `permit` charges the fixed ECRECOVER-equivalent recovery cost (`PermitArgs::RECOVER_GAS`,
/// 3000) on the real provider. The `.route(...)` path bills no calldata gas — that lives in
/// `dispatch_with_observer` — so the observed `gas_deducted()` is exactly the recovery charge. The
/// V1 golden pins this at `0`; that metered/unmetered contrast is the point of this pair.
#[test]
fn golden_permit_charges_recovery_gas() {
    let mut s = fresh();
    let owner = anvil_owner();
    let calldata =
        signed_permit(domain_separator(&mut fresh()), U256::ZERO, owner, BOB, u(500), U256::MAX)
            .abi_encode();
    s.set_caller(owner);
    s.set_timestamp(U256::ZERO);
    StorageCtx::enter(&mut s, |ctx| {
        token(ctx, FakePolicyAccounting::new()).route(
            ctx,
            &calldata,
            TOKEN_VERSION,
            true,
            NoopPrecompileCallObserver,
        )
    })
    .expect("permit must succeed");
    assert_eq!(s.gas_deducted(), 3000, "permit must charge the fixed ECRECOVER-equivalent cost");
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
    assert_root("update_extra_metadata_remove", s, ROOT_METADATA_REMOVE);
}

#[test]
fn golden_update_multiplier_emits_ui_multiplier_updated() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    warp(&mut s, U256::ZERO);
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
        IB20Asset::UIMultiplierUpdated {
            oldMultiplier: TokenStorage::WAD,
            newMultiplier: TokenStorage::WAD * u(2),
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
        IB20Asset::updateMultiplierCall { newMultiplier: TokenStorage::WAD }.abi_encode(),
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
            newMultiplier: TokenStorage::WAD * u(3),
            effectiveAt: u(1_000),
        }
        .abi_encode(),
    )
    .unwrap();

    let out = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateMultiplierCall { newMultiplier: TokenStorage::WAD * u(5) }.abi_encode(),
    )
    .unwrap();

    assert!(out.is_empty());
    read(&mut s, |t| {
        assert_eq!(t.multiplier().unwrap(), TokenStorage::WAD * u(5));
        assert_eq!(t.pending_multiplier().unwrap(), 0);
        assert_eq!(t.pending_effective_at().unwrap(), 0);
    });
    let events = s.get_events(TOKEN);
    assert_eq!(
        events[events.len() - 3],
        IB20Asset::UIMultiplierUpdateCancelled {
            cancelledMultiplier: TokenStorage::WAD * u(3),
            cancelledEffectiveAt: u(1_000),
        }
        .encode_log_data()
    );
    assert_eq!(
        events[events.len() - 2],
        IB20Asset::MultiplierUpdated { multiplier: TokenStorage::WAD * u(5) }.encode_log_data()
    );
    assert_eq!(
        events[events.len() - 1],
        IB20Asset::UIMultiplierUpdated {
            oldMultiplier: TokenStorage::WAD,
            newMultiplier: TokenStorage::WAD * u(5),
            effectiveAtTimestamp: u(1),
        }
        .encode_log_data()
    );
    assert_root("update_multiplier_clears_pending", s, ROOT_UPDATE_MULTIPLIER_CLEARS_PENDING);
}

// updateUIMultiplier / cancelUIMultiplierUpdate / lazy multiplier reads (new at V2)

#[test]
fn golden_update_ui_multiplier_schedules_pending() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    warp(&mut s, u(1));
    let target = TokenStorage::WAD * u(3);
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
        assert_eq!(t.multiplier().unwrap(), TokenStorage::WAD);
        assert_eq!(t.pending_multiplier().unwrap(), target.to::<u128>());
        assert_eq!(t.pending_effective_at().unwrap(), effective_at.to::<u64>());
    });
    assert_eq!(
        *s.get_events(TOKEN).last().unwrap(),
        IB20Asset::UIMultiplierUpdated {
            oldMultiplier: TokenStorage::WAD,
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
    let target = TokenStorage::WAD * u(3);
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
    assert_eq!(before, Bytes::from(TokenStorage::WAD.abi_encode()));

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
    assert_eq!(no_pending, Bytes::from(TokenStorage::WAD.abi_encode()));
    let no_effective_at =
        op(&mut s, ALICE, FakePolicyAccounting::new(), IB20Asset::effectiveAtCall {}.abi_encode())
            .unwrap();
    assert_eq!(no_effective_at, Bytes::from(U256::ZERO.abi_encode()));

    let target = TokenStorage::WAD * u(3);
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
            newMultiplier: TokenStorage::WAD * u(2),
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
            newMultiplier: TokenStorage::WAD * u(2),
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
            newMultiplier: TokenStorage::WAD * u(2),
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
            newMultiplier: TokenStorage::WAD * u(2),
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
            newMultiplier: TokenStorage::WAD * u(4),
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
            newMultiplier: TokenStorage::WAD * u(2),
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
            newMultiplier: TokenStorage::WAD * u(4),
            effectiveAt: u(2_000),
        }
        .abi_encode(),
    )
    .unwrap();

    assert!(out.is_empty());
    read(&mut s, |t| {
        assert_eq!(t.multiplier().unwrap(), TokenStorage::WAD * u(2));
        assert_eq!(t.pending_multiplier().unwrap(), (TokenStorage::WAD * u(4)).to::<u128>());
        assert_eq!(t.pending_effective_at().unwrap(), 2_000);
    });
    assert_eq!(
        *s.get_events(TOKEN).last().unwrap(),
        IB20Asset::UIMultiplierUpdated {
            oldMultiplier: TokenStorage::WAD * u(2),
            newMultiplier: TokenStorage::WAD * u(4),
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
            newMultiplier: TokenStorage::WAD * u(2),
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
            newMultiplier: TokenStorage::WAD * u(2),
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
        assert_eq!(t.multiplier().unwrap(), TokenStorage::WAD);
        assert_eq!(t.pending_multiplier().unwrap(), 0);
        assert_eq!(t.pending_effective_at().unwrap(), 0);
    });
    assert_eq!(
        *s.get_events(TOKEN).last().unwrap(),
        IB20Asset::UIMultiplierUpdateCancelled {
            cancelledMultiplier: TokenStorage::WAD * u(2),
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
            newMultiplier: TokenStorage::WAD * u(2),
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

// supportsInterface (ERC-165 / ERC-8056, new at V2)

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
        t.set_multiplier(TokenStorage::WAD * u(2)).unwrap();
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

// announce (V2 semantics: inner updateMultiplier now emits UIMultiplierUpdated)

#[test]
fn golden_announce_emits_and_runs_internal_calls() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    // The inner `updateMultiplier` call's `UIMultiplierUpdated` event carries `now`, so the
    // timestamp must be pinned for the root hash below to be deterministic.
    warp(&mut s, U256::ZERO);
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

#[test]
fn golden_gas_footprints() {
    let mut actual = balance_gas();
    actual.push((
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
    ));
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
            "update_ui_multiplier",
            gas(
                |_t| {},
                ADMIN,
                FakePolicyAccounting::new(),
                IB20Asset::updateUIMultiplierCall {
                    newMultiplier: TokenStorage::WAD * u(2),
                    effectiveAt: u(1_000),
                }
                .abi_encode(),
            ),
        ),
        (
            "cancel_ui_multiplier_update",
            gas(
                |t| {
                    t.set_pending_and_effective_at((TokenStorage::WAD * u(2)).to::<u128>(), 1_000)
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
    ]);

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
