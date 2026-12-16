fn last_event(tok: &Tok) -> LogData {
    tok.accounting().events.last().unwrap().clone()
}

fn wad() -> U256 {
    B20AssetStorage::WAD
}

fn set_now(tok: &mut Tok, now: U256) {
    tok.accounting_mut().timestamp = now;
}

#[test]
fn paused_features_includes_seize() {
    let mut tok = token();
    LOGIC.pause(&mut tok, ADMIN, vec![IB20::PausableFeature::SEIZE], true).unwrap();
    let features = LOGIC.paused_features(&tok).unwrap();
    assert_eq!(features, vec![IB20::PausableFeature::SEIZE]);
}

#[test]
fn update_multiplier_persists_and_emits() {
    let mut tok = token();
    let new_multiplier = B20AssetStorage::WAD * U256::from(3u64);
    LOGIC.update_multiplier(&mut tok, ADMIN, new_multiplier, true).unwrap();
    assert_eq!(tok.accounting().multiplier().unwrap(), new_multiplier);
    // V2's instant setter emits the deprecated `MultiplierUpdated` (backward compat) then the
    // ERC-8056 `UIMultiplierUpdated`.
    let events = &tok.accounting().events;
    assert_eq!(events[events.len() - 2].topics()[0], IB20Asset::MultiplierUpdated::SIGNATURE_HASH);
    assert_eq!(last_event_sig(&tok), IB20Asset::UIMultiplierUpdated::SIGNATURE_HASH);
}

// --- ERC-8056 scheduled multiplier (V2 divergences) ---

#[test]
fn multiplier_defaults_to_wad() {
    let tok = token();
    assert_eq!(LOGIC.multiplier(&tok).unwrap(), wad());
}

#[test]
fn multiplier_flips_lazily_at_effective_at_boundary() {
    let mut tok = token();
    let target = wad() * U256::from(3u64);
    let effective_at = U256::from(100u64);
    set_now(&mut tok, U256::from(10u64));
    LOGIC.update_ui_multiplier(&mut tok, ALICE, target, effective_at, true).unwrap();

    // T-1: still the old (current) multiplier.
    set_now(&mut tok, U256::from(99u64));
    assert_eq!(LOGIC.multiplier(&tok).unwrap(), wad());
    // T: flips to the pending target.
    set_now(&mut tok, U256::from(100u64));
    assert_eq!(LOGIC.multiplier(&tok).unwrap(), target);
    // T+1: stays flipped.
    set_now(&mut tok, U256::from(101u64));
    assert_eq!(LOGIC.multiplier(&tok).unwrap(), target);
    // ui_multiplier is an alias.
    assert_eq!(LOGIC.ui_multiplier(&tok).unwrap(), target);
}

#[test]
fn update_ui_multiplier_emits_event_and_records_pending() {
    let mut tok = token();
    let target = wad() * U256::from(2u64);
    let effective_at = U256::from(500u64);
    set_now(&mut tok, U256::from(1u64));
    LOGIC.update_ui_multiplier(&mut tok, ALICE, target, effective_at, true).unwrap();

    assert_eq!(
        last_event(&tok),
        IB20Asset::UIMultiplierUpdated {
            oldMultiplier: wad(),
            newMultiplier: target,
            effectiveAtTimestamp: effective_at,
        }
        .encode_log_data()
    );
    assert_eq!(LOGIC.new_ui_multiplier(&tok).unwrap(), target);
    assert_eq!(LOGIC.effective_at(&tok).unwrap(), effective_at);
}

#[test]
fn update_ui_multiplier_rejects_zero_and_above_uint128() {
    let mut tok = token();
    set_now(&mut tok, U256::from(1u64));
    let zero = LOGIC
        .update_ui_multiplier(&mut tok, ALICE, U256::ZERO, U256::from(2u64), true)
        .unwrap_err();
    assert_eq!(zero, BasePrecompileError::revert(IB20Asset::InvalidMultiplier {}));

    let too_big = U256::from(u128::MAX) + U256::ONE;
    let over =
        LOGIC.update_ui_multiplier(&mut tok, ALICE, too_big, U256::from(2u64), true).unwrap_err();
    assert_eq!(over, BasePrecompileError::revert(IB20Asset::InvalidMultiplier {}));
}

#[test]
fn update_ui_multiplier_rejects_effective_at_in_past_and_too_far() {
    let mut tok = token();
    let now = U256::from(100u64);
    set_now(&mut tok, now);
    // effectiveAt == now is not in the future.
    let past = LOGIC.update_ui_multiplier(&mut tok, ALICE, wad(), now, true).unwrap_err();
    assert_eq!(
        past,
        BasePrecompileError::revert(IB20Asset::EffectiveAtInPast { effectiveAt: now })
    );

    let too_far = U256::from(u64::MAX) + U256::ONE;
    let far = LOGIC.update_ui_multiplier(&mut tok, ALICE, wad(), too_far, true).unwrap_err();
    assert_eq!(
        far,
        BasePrecompileError::revert(IB20Asset::EffectiveAtTooFar { effectiveAt: too_far })
    );
}

#[test]
fn update_ui_multiplier_reverts_on_live_overlap() {
    let mut tok = token();
    let first_effective_at = U256::from(1_000u64);
    set_now(&mut tok, U256::from(1u64));
    LOGIC
        .update_ui_multiplier(&mut tok, ALICE, wad() * U256::from(2u64), first_effective_at, true)
        .unwrap();
    let err = LOGIC
        .update_ui_multiplier(&mut tok, ALICE, wad() * U256::from(3u64), U256::from(2_000u64), true)
        .unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20Asset::UIMultiplierUpdateExists {
            effectiveAt: first_effective_at,
        })
    );
}

#[test]
fn update_ui_multiplier_materializes_matured_pending() {
    let mut tok = token();
    let first = wad() * U256::from(2u64);
    let first_effective_at = U256::from(100u64);
    set_now(&mut tok, U256::from(1u64));
    LOGIC.update_ui_multiplier(&mut tok, ALICE, first, first_effective_at, true).unwrap();

    // After maturity, schedule a second: the matured first must fold into the current slot.
    let now = U256::from(150u64);
    set_now(&mut tok, now);
    assert_eq!(LOGIC.multiplier(&tok).unwrap(), first, "first has matured");
    let second = wad() * U256::from(3u64);
    let second_effective_at = U256::from(300u64);
    LOGIC.update_ui_multiplier(&mut tok, ALICE, second, second_effective_at, true).unwrap();

    // `old` in the emitted event is the folded (matured) value, not the pre-fold WAD.
    assert_eq!(
        last_event(&tok),
        IB20Asset::UIMultiplierUpdated {
            oldMultiplier: first,
            newMultiplier: second,
            effectiveAtTimestamp: second_effective_at,
        }
        .encode_log_data()
    );
    // Slot 1 (current) now holds the folded matured multiplier and is still effective.
    assert_eq!(tok.accounting().multiplier().unwrap(), first);
    assert_eq!(LOGIC.multiplier(&tok).unwrap(), first);
    // The second flips in on maturity.
    set_now(&mut tok, second_effective_at);
    assert_eq!(LOGIC.multiplier(&tok).unwrap(), second);
}

#[test]
fn cancel_clears_pending_and_emits() {
    let mut tok = token();
    let target = wad() * U256::from(2u64);
    let effective_at = U256::from(1_000u64);
    set_now(&mut tok, U256::from(1u64));
    LOGIC.update_ui_multiplier(&mut tok, ALICE, target, effective_at, true).unwrap();

    LOGIC.cancel_ui_multiplier_update(&mut tok, ALICE, true).unwrap();

    assert_eq!(
        last_event(&tok),
        IB20Asset::UIMultiplierUpdateCancelled {
            cancelledMultiplier: target,
            cancelledEffectiveAt: effective_at,
        }
        .encode_log_data()
    );
    assert_eq!(LOGIC.effective_at(&tok).unwrap(), U256::ZERO);
    // No-live-pending invariant.
    assert_eq!(LOGIC.new_ui_multiplier(&tok).unwrap(), LOGIC.ui_multiplier(&tok).unwrap());
}

#[test]
fn cancel_reverts_without_live_pending() {
    let mut tok = token();
    set_now(&mut tok, U256::from(1u64));
    let none = LOGIC.cancel_ui_multiplier_update(&mut tok, ALICE, true).unwrap_err();
    assert_eq!(none, BasePrecompileError::revert(IB20Asset::UIMultiplierUpdateDoesNotExist {}));

    // A matured pending is no longer "live", so cancel still reverts.
    LOGIC
        .update_ui_multiplier(&mut tok, ALICE, wad() * U256::from(2u64), U256::from(100u64), true)
        .unwrap();
    set_now(&mut tok, U256::from(100u64));
    let matured = LOGIC.cancel_ui_multiplier_update(&mut tok, ALICE, true).unwrap_err();
    assert_eq!(matured, BasePrecompileError::revert(IB20Asset::UIMultiplierUpdateDoesNotExist {}));
}

#[test]
fn update_multiplier_emits_ui_event_at_now() {
    let mut tok = token();
    let now = U256::from(42u64);
    let target = wad() * U256::from(5u64);
    set_now(&mut tok, now);
    LOGIC.update_multiplier(&mut tok, ALICE, target, true).unwrap();
    assert_eq!(
        last_event(&tok),
        IB20Asset::UIMultiplierUpdated {
            oldMultiplier: wad(),
            newMultiplier: target,
            effectiveAtTimestamp: now,
        }
        .encode_log_data()
    );
    assert_eq!(LOGIC.multiplier(&tok).unwrap(), target);
}

#[test]
fn update_multiplier_clears_live_pending_with_cancel_event() {
    let mut tok = token();
    let pending = wad() * U256::from(2u64);
    let pending_effective_at = U256::from(1_000u64);
    set_now(&mut tok, U256::from(1u64));
    LOGIC.update_ui_multiplier(&mut tok, ALICE, pending, pending_effective_at, true).unwrap();

    let now = U256::from(10u64);
    let instant = wad() * U256::from(5u64);
    set_now(&mut tok, now);
    LOGIC.update_multiplier(&mut tok, ALICE, instant, true).unwrap();

    let events = &tok.accounting().events;
    assert_eq!(
        events[events.len() - 3],
        IB20Asset::UIMultiplierUpdateCancelled {
            cancelledMultiplier: pending,
            cancelledEffectiveAt: pending_effective_at,
        }
        .encode_log_data()
    );
    assert_eq!(
        events[events.len() - 2],
        IB20Asset::MultiplierUpdated { multiplier: instant }.encode_log_data()
    );
    assert_eq!(
        events[events.len() - 1],
        IB20Asset::UIMultiplierUpdated {
            oldMultiplier: wad(),
            newMultiplier: instant,
            effectiveAtTimestamp: now,
        }
        .encode_log_data()
    );
    assert_eq!(LOGIC.effective_at(&tok).unwrap(), U256::ZERO);
    assert_eq!(LOGIC.multiplier(&tok).unwrap(), instant);
}

#[test]
fn update_multiplier_clears_matured_pending_without_cancel_event() {
    let mut tok = token();
    let matured = wad() * U256::from(2u64);
    set_now(&mut tok, U256::from(1u64));
    LOGIC.update_ui_multiplier(&mut tok, ALICE, matured, U256::from(100u64), true).unwrap();

    let now = U256::from(150u64); // matured
    let instant = wad() * U256::from(5u64);
    set_now(&mut tok, now);
    LOGIC.update_multiplier(&mut tok, ALICE, instant, true).unwrap();

    // MultiplierUpdated + UIMultiplierUpdated are emitted (no cancellation for a matured
    // pending, which folds into `old` silently); `old` is the matured effective value.
    let events = &tok.accounting().events;
    assert_eq!(
        events[events.len() - 2],
        IB20Asset::MultiplierUpdated { multiplier: instant }.encode_log_data()
    );
    assert_eq!(
        events[events.len() - 1],
        IB20Asset::UIMultiplierUpdated {
            oldMultiplier: matured,
            newMultiplier: instant,
            effectiveAtTimestamp: now,
        }
        .encode_log_data()
    );
    let cancelled_sig = IB20Asset::UIMultiplierUpdateCancelled::SIGNATURE_HASH;
    assert!(
        !tok.accounting().events.iter().any(|log| log.topics()[0] == cancelled_sig),
        "no cancellation event for a matured pending"
    );
    assert_eq!(LOGIC.effective_at(&tok).unwrap(), U256::ZERO);
}

#[test]
fn update_multiplier_rejects_above_uint128() {
    let mut tok = token();
    set_now(&mut tok, U256::from(1u64));
    let over = LOGIC
        .update_multiplier(&mut tok, ADMIN, U256::from(u128::MAX) + U256::ONE, true)
        .unwrap_err();
    assert_eq!(over, BasePrecompileError::revert(IB20Asset::InvalidMultiplier {}));
}

#[test]
fn new_ui_multiplier_matured_mirrors_ui_multiplier_and_keeps_past_effective_at() {
    let mut tok = token();
    let target = wad() * U256::from(2u64);
    let effective_at = U256::from(100u64);
    set_now(&mut tok, U256::from(1u64));
    LOGIC.update_ui_multiplier(&mut tok, ALICE, target, effective_at, true).unwrap();

    let now = U256::from(150u64);
    set_now(&mut tok, now);
    assert_eq!(LOGIC.new_ui_multiplier(&tok).unwrap(), LOGIC.ui_multiplier(&tok).unwrap());
    assert_eq!(LOGIC.new_ui_multiplier(&tok).unwrap(), target);
    // A matured pending keeps its (now past) effectiveAt until a set/cancel materializes it.
    assert_eq!(LOGIC.effective_at(&tok).unwrap(), effective_at);
}

#[test]
fn scaled_reads_use_effective_multiplier() {
    let mut tok = token();
    tok.accounting_mut().set_balance(ALICE, U256::from(100u64)).unwrap();
    tok.accounting_mut().set_total_supply(U256::from(100u64)).unwrap();
    let target = wad() * U256::from(2u64);
    let effective_at = U256::from(100u64);
    set_now(&mut tok, U256::from(1u64));
    LOGIC.update_ui_multiplier(&mut tok, ALICE, target, effective_at, true).unwrap();

    // Before maturity: 1:1.
    set_now(&mut tok, U256::from(50u64));
    assert_eq!(LOGIC.to_scaled_balance(&tok, U256::from(10u64)).unwrap(), U256::from(10u64));
    assert_eq!(LOGIC.scaled_balance_of(&tok, ALICE).unwrap(), U256::from(100u64));
    assert_eq!(LOGIC.balance_of_ui(&tok, ALICE).unwrap(), U256::from(100u64));
    assert_eq!(LOGIC.total_supply_ui(&tok).unwrap(), U256::from(100u64));

    // After maturity: doubled.
    set_now(&mut tok, U256::from(100u64));
    assert_eq!(LOGIC.to_scaled_balance(&tok, U256::from(10u64)).unwrap(), U256::from(20u64));
    assert_eq!(LOGIC.to_raw_balance(&tok, U256::from(20u64)).unwrap(), U256::from(10u64));
    assert_eq!(LOGIC.scaled_balance_of(&tok, ALICE).unwrap(), U256::from(200u64));
    assert_eq!(LOGIC.balance_of_ui(&tok, ALICE).unwrap(), U256::from(200u64));
    assert_eq!(LOGIC.total_supply_ui(&tok).unwrap(), U256::from(200u64));
}
