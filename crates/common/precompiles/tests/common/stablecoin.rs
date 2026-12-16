fn fresh() -> HashMapStorageProvider {
    let mut storage = storage_at(UPGRADE);
    StorageCtx::enter(&mut storage, |ctx| {
        let mut token = TokenStorage::from_address(TOKEN, ctx);
        token
            .initialize(B20StablecoinInit {
                name: NAME.into(),
                symbol: SYMBOL.into(),
                supply_cap: B20_MAX_SUPPLY_CAP,
                currency: CURRENCY.into(),
            })
            .expect("initialize stablecoin");
    });
    storage
}

// computed reads

#[test]
fn golden_read_currency() {
    let mut s = fresh();
    let out = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Stablecoin::currencyCall {}.abi_encode(),
    )
    .unwrap();
    assert_eq!(out, Bytes::from(CURRENCY.abi_encode()));
    assert_root("read_currency", s, ROOT_FRESH);
}

const _: fn(SC) = |ext| match ext {
    SC::currency(_) => common::covered(&[golden_read_currency]),
};
