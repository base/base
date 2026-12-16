/// Fresh provider with an initialized `Base Asset` at [`TOKEN`], matching the factory
/// bootstrap: the multiplier slot is left physically zero and the getter normalizes it to WAD.
fn fresh() -> HashMapStorageProvider {
    let mut storage = storage_at(UPGRADE);
    StorageCtx::enter(&mut storage, |ctx| {
        let mut token = TokenStorage::from_address(TOKEN, ctx);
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

/// The asset operator role id: `keccak256("OPERATOR_ROLE")` (V1 pins this equality).
fn operator_role() -> B256 {
    keccak256("OPERATOR_ROLE")
}

// asset reads: OPERATOR_ROLE / WAD / multiplier / scaled balances / metadata

#[test]
fn golden_read_operator_role_and_wad() {
    let mut s = fresh();
    let role = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::OPERATOR_ROLECall {}.abi_encode(),
    )
    .unwrap();
    assert_eq!(role, Bytes::from(operator_role().abi_encode()));
    let wad = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::WAD_PRECISIONCall {}.abi_encode(),
    )
    .unwrap();
    assert_eq!(wad, Bytes::from(TokenStorage::WAD.abi_encode()));
    assert_root("read_operator_wad", s, ROOT_FRESH);
}

#[test]
fn golden_read_multiplier_and_scaled_balances() {
    let mut s = fresh();
    // A doubled multiplier exercises the `* multiplier / WAD` and `* WAD / multiplier` paths.
    seed(&mut s, |t| {
        fund(t, ALICE, u(100));
        t.set_multiplier(TokenStorage::WAD * u(2)).unwrap();
    });
    let m =
        op(&mut s, ALICE, FakePolicyAccounting::new(), IB20Asset::multiplierCall {}.abi_encode())
            .unwrap();
    assert_eq!(m, Bytes::from((TokenStorage::WAD * u(2)).abi_encode()));

    let scaled = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::toScaledBalanceCall { rawBalance: u(100) }.abi_encode(),
    )
    .unwrap();
    assert_eq!(scaled, Bytes::from(u(200).abi_encode()));

    let raw = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::toRawBalanceCall { scaledBalance: u(200) }.abi_encode(),
    )
    .unwrap();
    assert_eq!(raw, Bytes::from(u(100).abi_encode()));

    let sbo = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::scaledBalanceOfCall { account: ALICE }.abi_encode(),
    )
    .unwrap();
    assert_eq!(sbo, Bytes::from(u(200).abi_encode()));

    assert_root("read_multiplier_scaled", s, ROOT_MULTIPLIER_SCALED);
}

#[test]
fn golden_read_is_announcement_id_used() {
    let mut s = fresh();
    let unused = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::isAnnouncementIdUsedCall { id: "evt-1".into() }.abi_encode(),
    )
    .unwrap();
    assert_eq!(unused, Bytes::from(false.abi_encode()));

    seed(&mut s, |t| t.mark_announcement_id_used("evt-1").unwrap());
    let used = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::isAnnouncementIdUsedCall { id: "evt-1".into() }.abi_encode(),
    )
    .unwrap();
    assert_eq!(used, Bytes::from(true.abi_encode()));
    assert_root("read_announcement_id_used", s, ROOT_ANNOUNCE_ID_USED);
}

#[test]
fn golden_read_extra_metadata() {
    let mut s = fresh();
    let empty = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::extraMetadataCall { key: "category".into() }.abi_encode(),
    )
    .unwrap();
    assert_eq!(empty, Bytes::from(String::new().abi_encode()));

    seed(&mut s, |t| t.set_extra_metadata_value("category", "commodity".into()).unwrap());
    let set = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::extraMetadataCall { key: "category".into() }.abi_encode(),
    )
    .unwrap();
    assert_eq!(set, Bytes::from("commodity".abi_encode()));
    assert_root("read_extra_metadata", s, ROOT_EXTRA_METADATA_READ);
}

// updateMultiplier

// Guards `fresh()` against drifting back to a physical-WAD prestate: a factory-bootstrapped
// token leaves the multiplier slot physically zero, and the getter normalizes it to WAD.
#[test]
fn golden_fresh_multiplier_slot_is_physical_zero() {
    let mut s = fresh();
    read(&mut s, |t| {
        assert_eq!(t.asset.multiplier.read().unwrap(), U256::ZERO); // raw slot
        assert_eq!(t.multiplier().unwrap(), TokenStorage::WAD); // normalized getter
    });
}

#[test]
fn golden_update_multiplier_reverts_zero() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    let err = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateMultiplierCall { newMultiplier: U256::ZERO }.abi_encode(),
    )
    .unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IB20Asset::InvalidMultiplier {}));
}

// batchMint

#[test]
fn golden_batch_mint() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, B20TokenRole::Mint.id(), ALICE));
    let mut policy = FakePolicyAccounting::new();
    policy.allow(0, BOB);
    policy.allow(0, CAROL);
    let out = op(
        &mut s,
        ALICE,
        policy,
        IB20Asset::batchMintCall { recipients: vec![BOB, CAROL], amounts: vec![u(30), u(70)] }
            .abi_encode(),
    )
    .unwrap();
    assert!(out.is_empty());
    read(&mut s, |t| {
        assert_eq!(t.balance_of(BOB).unwrap(), u(30));
        assert_eq!(t.balance_of(CAROL).unwrap(), u(70));
        assert_eq!(t.total_supply().unwrap(), u(100));
    });
    assert_root("batch_mint", s, ROOT_BATCH_MINT);
}

#[test]
fn golden_batch_mint_reverts_length_mismatch() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, B20TokenRole::Mint.id(), ALICE));
    let err = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::batchMintCall { recipients: vec![BOB, CAROL], amounts: vec![u(30)] }
            .abi_encode(),
    )
    .unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20Asset::LengthMismatch { leftLen: u(2), rightLen: u(1) })
    );
}

#[test]
fn golden_batch_mint_reverts_empty() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, B20TokenRole::Mint.id(), ALICE));
    let err = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::batchMintCall { recipients: vec![], amounts: vec![] }.abi_encode(),
    )
    .unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IB20Asset::EmptyBatch {}));
}

#[test]
fn golden_batch_mint_reverts_when_paused() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, B20TokenRole::Mint.id(), ALICE));
    op_privileged(
        &mut s,
        ADMIN,
        FakePolicyAccounting::new(),
        IB20::pauseCall { features: vec![IB20::PausableFeature::MINT] }.abi_encode(),
    )
    .unwrap();
    let err = op(
        &mut s,
        ALICE,
        allow0(BOB),
        IB20Asset::batchMintCall { recipients: vec![BOB], amounts: vec![u(1)] }.abi_encode(),
    )
    .unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IB20::ContractPaused { feature: IB20::PausableFeature::MINT })
    );
}

#[test]
fn golden_batch_mint_unprivileged_requires_role() {
    assert_unprivileged_requires_role(
        IB20Asset::batchMintCall { recipients: vec![BOB], amounts: vec![u(1)] }.abi_encode(),
        B20TokenRole::Mint.id(),
    );
}

// updateExtraMetadata

#[test]
fn golden_update_extra_metadata_set() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, B20TokenRole::Metadata.id(), ALICE));
    let out = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateExtraMetadataCall { key: "category".into(), value: "commodity".into() }
            .abi_encode(),
    )
    .unwrap();
    assert!(out.is_empty());
    read(&mut s, |t| assert_eq!(t.extra_metadata("category").unwrap(), "commodity"));
    assert_eq!(
        *s.get_events(TOKEN).last().unwrap(),
        IB20Asset::ExtraMetadataUpdated { key: "category".into(), value: "commodity".into() }
            .encode_log_data()
    );
    assert_root("update_extra_metadata_set", s, ROOT_METADATA_SET);
}

#[test]
fn golden_update_extra_metadata_reverts_empty_key() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, B20TokenRole::Metadata.id(), ALICE));
    let err = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateExtraMetadataCall { key: String::new(), value: "x".into() }.abi_encode(),
    )
    .unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IB20Asset::InvalidMetadataKey {}));
}

#[test]
fn golden_update_extra_metadata_unprivileged_requires_role() {
    assert_unprivileged_requires_role(
        IB20Asset::updateExtraMetadataCall { key: "category".into(), value: "x".into() }
            .abi_encode(),
        B20TokenRole::Metadata.id(),
    );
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
