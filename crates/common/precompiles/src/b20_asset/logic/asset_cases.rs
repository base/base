/// Accounting seeded with the asset metadata and WAD multiplier these tests assume.
fn accounting() -> InMemoryTokenAccounting {
    let mut accounting = InMemoryTokenAccounting::new(TOKEN);
    accounting.name = "Real World Asset".to_string();
    accounting.symbol = "RWA".to_string();
    accounting.decimals = 6;
    accounting.multiplier = B20AssetStorage::WAD;
    accounting
}

type Tok = B20AssetToken<InMemoryTokenAccounting, FakePolicyAccounting>;

fn token() -> Tok {
    B20AssetToken::with_storage_and_policy(
        accounting(),
        FakePolicyAccounting::with_caller(ADMIN),
        PolicyVersion::V1,
    )
}

// --- mint ---

#[test]
fn mint_privileged_increases_supply_and_balance() {
    let mut tok = token();
    LOGIC.mint(&mut tok, ADMIN, BOB, U256::from(100u64), true).unwrap();
    assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(100u64));
    assert_eq!(tok.accounting().total_supply().unwrap(), U256::from(100u64));
}

// --- burn ---

#[test]
fn burn_requires_role_then_decreases_supply() {
    let mut tok = token();
    fund(&mut tok, ALICE, U256::from(100u64));
    let err = LOGIC.burn(&mut tok, ALICE, U256::from(1u64)).unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
            account: ALICE,
            neededRole: B20TokenRole::Burn.id(),
        })
    );
    grant(&mut tok, B20TokenRole::Burn.id(), ALICE);
    LOGIC.burn(&mut tok, ALICE, U256::from(40u64)).unwrap();
    assert_eq!(tok.accounting().balance_of(ALICE).unwrap(), U256::from(60u64));
    assert_eq!(tok.accounting().total_supply().unwrap(), U256::from(60u64));
}

// --- pause ---

#[test]
fn pause_and_unpause_toggle_feature_bit() {
    let mut tok = token();
    LOGIC.pause(&mut tok, ADMIN, vec![IB20::PausableFeature::MINT], true).unwrap();
    assert!(LOGIC.is_paused(&tok, IB20::PausableFeature::MINT).unwrap());
    LOGIC.unpause(&mut tok, ADMIN, vec![IB20::PausableFeature::MINT], true).unwrap();
    assert!(!LOGIC.is_paused(&tok, IB20::PausableFeature::MINT).unwrap());
}

// --- asset: multiplier ---

#[test]
fn to_scaled_balance_one_to_one_multiplier() {
    let tok = token();
    assert_eq!(LOGIC.to_scaled_balance(&tok, U256::from(100u64)).unwrap(), U256::from(100u64));
}

#[test]
fn to_scaled_balance_two_to_one_multiplier() {
    let mut tok = token();
    tok.accounting_mut().set_multiplier(B20AssetStorage::WAD * U256::from(2u64)).unwrap();
    assert_eq!(LOGIC.to_scaled_balance(&tok, U256::from(50u64)).unwrap(), U256::from(100u64));
}

#[test]
fn scaled_balance_of_derives_from_balance() {
    let mut tok = token();
    tok.accounting_mut().set_balance(ALICE, U256::from(75u64)).unwrap();
    assert_eq!(LOGIC.scaled_balance_of(&tok, ALICE).unwrap(), U256::from(75u64));
}

#[test]
fn to_scaled_balance_overflows_when_product_exceeds_u256_max() {
    let mut tok = token();
    tok.accounting_mut().set_multiplier(U256::MAX / U256::from(2u64) + U256::ONE).unwrap();
    assert_eq!(
        LOGIC.to_scaled_balance(&tok, U256::from(2u64)).unwrap_err(),
        BasePrecompileError::under_overflow()
    );
}

#[test]
fn update_multiplier_rejects_zero() {
    let mut tok = token();
    let err = LOGIC.update_multiplier(&mut tok, ADMIN, U256::ZERO, true).unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IB20Asset::InvalidMultiplier {}));
}

// --- asset: batch mint ---

#[test]
fn batch_mint_increases_balances() {
    let mut tok = token();
    grant(&mut tok, B20TokenRole::Mint.id(), ALICE);
    // The inner mints enforce the MintReceiver policy even when privileged.
    LOGIC
        .batch_mint(
            &mut tok,
            ALICE,
            vec![ALICE, BOB],
            vec![U256::from(100u64), U256::from(200u64)],
            false,
        )
        .unwrap();
    assert_eq!(tok.accounting().balance_of(ALICE).unwrap(), U256::from(100u64));
    assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(200u64));
    assert_eq!(tok.accounting().total_supply().unwrap(), U256::from(300u64));
}

#[test]
fn batch_mint_rejects_empty() {
    let mut tok = token();
    grant(&mut tok, B20TokenRole::Mint.id(), ALICE);
    let err = LOGIC.batch_mint(&mut tok, ALICE, vec![], vec![], false).unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IB20Asset::EmptyBatch {}));
}

#[test]
fn batch_mint_rejects_length_mismatch() {
    let mut tok = token();
    grant(&mut tok, B20TokenRole::Mint.id(), ALICE);
    let err = LOGIC
        .batch_mint(&mut tok, ALICE, vec![ALICE], vec![U256::ONE, U256::ONE], false)
        .unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20Asset::LengthMismatch {
            leftLen: U256::ONE,
            rightLen: U256::from(2u64),
        })
    );
}

/// PAUSE fires before the role check.
#[test]
fn batch_mint_paused_gets_pause_error() {
    let mut tok = token();
    LOGIC.pause(&mut tok, ADMIN, vec![IB20::PausableFeature::MINT], true).unwrap();
    let err =
        LOGIC.batch_mint(&mut tok, ALICE, vec![ALICE, BOB], vec![U256::ONE], false).unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20::ContractPaused { feature: IB20::PausableFeature::MINT })
    );
}

// --- asset: extra metadata ---

#[test]
fn update_extra_metadata_roundtrip_and_clear() {
    let mut tok = token();
    grant(&mut tok, B20TokenRole::Metadata.id(), ADMIN);
    LOGIC
        .update_extra_metadata(
            &mut tok,
            ADMIN,
            "category".to_string(),
            "real-world-asset".to_string(),
            false,
        )
        .unwrap();
    assert_eq!(LOGIC.extra_metadata(&tok, "category").unwrap(), "real-world-asset");
    assert_eq!(last_event_sig(&tok), IB20Asset::ExtraMetadataUpdated::SIGNATURE_HASH);
    // Empty value clears the entry.
    LOGIC
        .update_extra_metadata(&mut tok, ADMIN, "category".to_string(), String::new(), false)
        .unwrap();
    assert_eq!(LOGIC.extra_metadata(&tok, "category").unwrap(), "");
}

#[test]
fn update_extra_metadata_rejects_empty_key() {
    let mut tok = token();
    let err = LOGIC
        .update_extra_metadata(&mut tok, ADMIN, String::new(), "v".to_string(), true)
        .unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IB20Asset::InvalidMetadataKey {}));
}

// --- asset: announcements ---

#[test]
fn begin_announce_marks_id_and_emits() {
    let mut tok = token();
    let id = "2026-Q1-split".to_string();
    assert!(!LOGIC.is_announcement_id_used(&tok, &id).unwrap());
    LOGIC
        .begin_announce(&mut tok, ADMIN, id.clone(), "split".to_string(), String::new(), true)
        .unwrap();
    assert!(LOGIC.is_announcement_id_used(&tok, &id).unwrap());
    assert_eq!(last_event_sig(&tok), IB20Asset::Announcement::SIGNATURE_HASH);
}

#[test]
fn begin_announce_rejects_reused_id() {
    let mut tok = token();
    let id = "dup".to_string();
    tok.accounting_mut().mark_announcement_id_used(&id).unwrap();
    let err = LOGIC
        .begin_announce(&mut tok, ADMIN, id.clone(), String::new(), String::new(), true)
        .unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IB20Asset::AnnouncementIdAlreadyUsed { id }));
}

#[test]
fn end_announce_emits_end_event() {
    let mut tok = token();
    LOGIC.end_announce(&mut tok, "id".to_string()).unwrap();
    assert_eq!(last_event_sig(&tok), IB20Asset::EndAnnouncement::SIGNATURE_HASH);
}

// --- reads ---

#[test]
fn decimals_reads_storage() {
    let mut tok = token();
    assert_eq!(LOGIC.decimals(&tok).unwrap(), 6);
    tok.accounting_mut().decimals = 18;
    assert_eq!(LOGIC.decimals(&tok).unwrap(), 18);
}
