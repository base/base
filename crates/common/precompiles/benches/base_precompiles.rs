//! Benchmarks for Base-native token and token-factory precompile logic.

use std::hint::black_box;

use alloy_primitives::{Address, B256, U256};
use alloy_sol_types::SolValue;
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    Asset, AssetV1, B20AssetStorage, B20AssetToken, B20FactoryStorage, B20TokenRole, B20Variant,
    BaseEvm2Precompiles, IB20, IB20Factory, PolicyRegistryStorage, PolicyVersion, Token,
    TokenAccounting,
};
use base_precompile_storage::{HashMapStorageProvider, StorageCtx};
use criterion::{Criterion, criterion_group, criterion_main};
use evm2::{BaseEvmTypes, SpecId, evm::precompile::PrecompileProvider, precompiles::Precompiles};

struct BaseTokenBenchSetup;

impl BaseTokenBenchSetup {
    const fn admin() -> Address {
        Address::repeat_byte(0xad)
    }

    const fn caller() -> Address {
        Address::repeat_byte(0xca)
    }

    const fn initial_supply_recipient() -> Address {
        Address::repeat_byte(0xcd)
    }

    fn token_params(name: &str, symbol: &str) -> IB20Factory::B20AssetCreateParams {
        IB20Factory::B20AssetCreateParams {
            version: B20Variant::Asset.supported_version(),
            name: name.to_string(),
            symbol: symbol.to_string(),
            initialAdmin: Self::admin(),
            decimals: 6,
        }
    }

    fn create_b20(
        ctx: StorageCtx<'_>,
        caller: Address,
        params: IB20Factory::B20AssetCreateParams,
        salt: B256,
        _initial_supply: U256,
    ) -> Address {
        let call = IB20Factory::createB20Call {
            variant: IB20Factory::B20Variant::ASSET,
            salt,
            params: params.abi_encode().into(),
            initCalls: Vec::new(),
        };
        let mut factory = B20FactoryStorage::new(ctx);
        factory.create_b20(caller, call, BaseUpgrade::Beryl).unwrap()
    }

    fn create_token<'a>(
        ctx: StorageCtx<'a>,
        salt: B256,
        initial_supply: U256,
    ) -> B20AssetToken<B20AssetStorage<'a>, PolicyRegistryStorage<'a>> {
        let params = Self::token_params("BaseToken", "BASE");

        let token_address = Self::create_b20(ctx, Self::caller(), params, salt, initial_supply);
        let mut token = Self::token_at(ctx, token_address);
        if initial_supply > U256::ZERO {
            AssetV1
                .mint(
                    &mut token,
                    Self::admin(),
                    Self::initial_supply_recipient(),
                    initial_supply,
                    true,
                )
                .unwrap();
        }
        token
    }

    fn token_at<'a>(
        ctx: StorageCtx<'a>,
        token_address: Address,
    ) -> B20AssetToken<B20AssetStorage<'a>, PolicyRegistryStorage<'a>> {
        B20AssetToken::with_storage_and_policy(
            B20AssetStorage::from_address(token_address, ctx),
            PolicyRegistryStorage::new(ctx),
            PolicyVersion::V1,
        )
    }
}

fn base_token_metadata(c: &mut Criterion) {
    c.bench_function("base_token_name", |b| {
        let mut storage = HashMapStorageProvider::new(1);
        StorageCtx::enter(&mut storage, |ctx| {
            let token = BaseTokenBenchSetup::create_token(ctx, B256::repeat_byte(0x01), U256::ZERO);

            b.iter(|| {
                let token = black_box(&token);
                let result = token.accounting().name().unwrap();
                black_box(result);
            });
        });
    });

    c.bench_function("base_token_symbol", |b| {
        let mut storage = HashMapStorageProvider::new(1);
        StorageCtx::enter(&mut storage, |ctx| {
            let token = BaseTokenBenchSetup::create_token(ctx, B256::repeat_byte(0x02), U256::ZERO);

            b.iter(|| {
                let token = black_box(&token);
                let result = token.accounting().symbol().unwrap();
                black_box(result);
            });
        });
    });

    c.bench_function("base_token_decimals", |b| {
        let mut storage = HashMapStorageProvider::new(1);
        StorageCtx::enter(&mut storage, |ctx| {
            let token = BaseTokenBenchSetup::create_token(ctx, B256::repeat_byte(0x03), U256::ZERO);

            b.iter(|| {
                let token = black_box(&token);
                let result = token.accounting().decimals().unwrap();
                black_box(result);
            });
        });
    });

    c.bench_function("base_token_contract_uri", |b| {
        let mut storage = HashMapStorageProvider::new(1);
        StorageCtx::enter(&mut storage, |ctx| {
            let token = BaseTokenBenchSetup::create_token(ctx, B256::repeat_byte(0x04), U256::ZERO);

            b.iter(|| {
                let token = black_box(&token);
                let result = token.accounting().contract_uri().unwrap();
                black_box(result);
            });
        });
    });
}

fn base_token_view(c: &mut Criterion) {
    c.bench_function("base_token_total_supply", |b| {
        let mut storage = HashMapStorageProvider::new(1);
        StorageCtx::enter(&mut storage, |ctx| {
            let token = BaseTokenBenchSetup::create_token(
                ctx,
                B256::repeat_byte(0x05),
                U256::from(1_000u64),
            );

            b.iter(|| {
                let token = black_box(&token);
                let result = token.accounting().total_supply().unwrap();
                black_box(result);
            });
        });
    });

    c.bench_function("base_token_balance_of", |b| {
        let mut storage = HashMapStorageProvider::new(1);
        StorageCtx::enter(&mut storage, |ctx| {
            let account = BaseTokenBenchSetup::initial_supply_recipient();
            let token = BaseTokenBenchSetup::create_token(
                ctx,
                B256::repeat_byte(0x06),
                U256::from(1_000u64),
            );

            b.iter(|| {
                let token = black_box(&token);
                let account = black_box(account);
                let result = token.accounting().balance_of(account).unwrap();
                black_box(result);
            });
        });
    });

    c.bench_function("base_token_allowance", |b| {
        let mut storage = HashMapStorageProvider::new(1);
        StorageCtx::enter(&mut storage, |ctx| {
            let owner = Address::repeat_byte(0x01);
            let spender = Address::repeat_byte(0x02);
            let mut token =
                BaseTokenBenchSetup::create_token(ctx, B256::repeat_byte(0x07), U256::ZERO);
            AssetV1.approve(&mut token, owner, spender, U256::from(500u64)).unwrap();

            b.iter(|| {
                let token = black_box(&token);
                let owner = black_box(owner);
                let spender = black_box(spender);
                let result = token.accounting().allowance(owner, spender).unwrap();
                black_box(result);
            });
        });
    });

    c.bench_function("base_token_supply_cap", |b| {
        let mut storage = HashMapStorageProvider::new(1);
        StorageCtx::enter(&mut storage, |ctx| {
            let token = BaseTokenBenchSetup::create_token(ctx, B256::repeat_byte(0x08), U256::ZERO);

            b.iter(|| {
                let token = black_box(&token);
                let result = token.accounting().supply_cap().unwrap();
                black_box(result);
            });
        });
    });

    c.bench_function("base_token_paused", |b| {
        let mut storage = HashMapStorageProvider::new(1);
        StorageCtx::enter(&mut storage, |ctx| {
            let token = BaseTokenBenchSetup::create_token(ctx, B256::repeat_byte(0x09), U256::ZERO);

            b.iter(|| {
                let token = black_box(&token);
                let result = token.accounting().paused().unwrap();
                black_box(result);
            });
        });
    });
}

fn base_token_mutate(c: &mut Criterion) {
    c.bench_function("base_token_mint", |b| {
        let mut storage = HashMapStorageProvider::new(1);
        StorageCtx::enter(&mut storage, |ctx| {
            let user = Address::repeat_byte(0x01);
            let mut token =
                BaseTokenBenchSetup::create_token(ctx, B256::repeat_byte(0x0c), U256::ZERO);

            b.iter(|| {
                let token = black_box(&mut token);
                let user = black_box(user);
                AssetV1.mint(token, user, user, U256::ONE, true).unwrap();
            });
        });
    });

    c.bench_function("base_token_burn", |b| {
        let mut storage = HashMapStorageProvider::new(1);
        StorageCtx::enter(&mut storage, |ctx| {
            let holder = BaseTokenBenchSetup::initial_supply_recipient();
            let mut token = BaseTokenBenchSetup::create_token(
                ctx,
                B256::repeat_byte(0x0d),
                U256::from(u128::MAX),
            );
            // Self-burn checks the Burn role (the production path never privileges burn), so grant
            // it once during setup rather than skipping it.
            token.accounting_mut().set_role(B20TokenRole::Burn.id(), holder, true).unwrap();

            b.iter(|| {
                let token = black_box(&mut token);
                let holder = black_box(holder);
                AssetV1.burn(token, holder, U256::ONE).unwrap();
            });
        });
    });

    c.bench_function("base_token_approve", |b| {
        let mut storage = HashMapStorageProvider::new(1);
        StorageCtx::enter(&mut storage, |ctx| {
            let owner = Address::repeat_byte(0x01);
            let spender = Address::repeat_byte(0x02);
            let mut token =
                BaseTokenBenchSetup::create_token(ctx, B256::repeat_byte(0x0e), U256::ZERO);

            b.iter(|| {
                let token = black_box(&mut token);
                let owner = black_box(owner);
                let spender = black_box(spender);
                AssetV1.approve(token, owner, spender, U256::from(500u64)).unwrap();
            });
        });
    });

    c.bench_function("base_token_transfer", |b| {
        let mut storage = HashMapStorageProvider::new(1);
        StorageCtx::enter(&mut storage, |ctx| {
            let from = BaseTokenBenchSetup::initial_supply_recipient();
            let to = Address::repeat_byte(0x02);
            let mut token = BaseTokenBenchSetup::create_token(
                ctx,
                B256::repeat_byte(0x0f),
                U256::from(u128::MAX),
            );

            b.iter(|| {
                let token = black_box(&mut token);
                let from = black_box(from);
                AssetV1.transfer(token, from, to, U256::ONE, false).unwrap();
            });
        });
    });

    c.bench_function("base_token_transfer_from", |b| {
        let mut storage = HashMapStorageProvider::new(1);
        StorageCtx::enter(&mut storage, |ctx| {
            let owner = BaseTokenBenchSetup::initial_supply_recipient();
            let spender = Address::repeat_byte(0x02);
            let recipient = Address::repeat_byte(0x03);
            let mut token = BaseTokenBenchSetup::create_token(
                ctx,
                B256::repeat_byte(0x10),
                U256::from(u128::MAX),
            );
            AssetV1.approve(&mut token, owner, spender, U256::MAX).unwrap();

            b.iter(|| {
                let token = black_box(&mut token);
                let spender = black_box(spender);
                AssetV1.transfer_from(token, spender, owner, recipient, U256::ONE, false).unwrap();
            });
        });
    });

    c.bench_function("base_token_transfer_with_memo", |b| {
        let mut storage = HashMapStorageProvider::new(1);
        StorageCtx::enter(&mut storage, |ctx| {
            let from = BaseTokenBenchSetup::initial_supply_recipient();
            let to = Address::repeat_byte(0x02);
            let memo = B256::repeat_byte(0x42);
            let mut token = BaseTokenBenchSetup::create_token(
                ctx,
                B256::repeat_byte(0x11),
                U256::from(u128::MAX),
            );

            b.iter(|| {
                let token = black_box(&mut token);
                let from = black_box(from);
                AssetV1.transfer(token, from, to, U256::ONE, false).unwrap();
                AssetV1.emit_memo(token, from, memo).unwrap();
            });
        });
    });

    c.bench_function("base_token_transfer_from_with_memo", |b| {
        let mut storage = HashMapStorageProvider::new(1);
        StorageCtx::enter(&mut storage, |ctx| {
            let owner = BaseTokenBenchSetup::initial_supply_recipient();
            let spender = Address::repeat_byte(0x02);
            let recipient = Address::repeat_byte(0x03);
            let memo = B256::repeat_byte(0x43);
            let mut token = BaseTokenBenchSetup::create_token(
                ctx,
                B256::repeat_byte(0x12),
                U256::from(u128::MAX),
            );
            AssetV1.approve(&mut token, owner, spender, U256::MAX).unwrap();

            b.iter(|| {
                let token = black_box(&mut token);
                let spender = black_box(spender);
                AssetV1.transfer_from(token, spender, owner, recipient, U256::ONE, false).unwrap();
                AssetV1.emit_memo(token, spender, memo).unwrap();
            });
        });
    });

    c.bench_function("base_token_pause", |b| {
        let mut storage = HashMapStorageProvider::new(1);
        StorageCtx::enter(&mut storage, |ctx| {
            let admin = BaseTokenBenchSetup::admin();
            let mut token =
                BaseTokenBenchSetup::create_token(ctx, B256::repeat_byte(0x13), U256::ZERO);

            b.iter(|| {
                let token = black_box(&mut token);
                let admin = black_box(admin);
                AssetV1.pause(token, admin, vec![IB20::PausableFeature::TRANSFER], true).unwrap();
            });
        });
    });

    c.bench_function("base_token_unpause", |b| {
        let mut storage = HashMapStorageProvider::new(1);
        StorageCtx::enter(&mut storage, |ctx| {
            let admin = BaseTokenBenchSetup::admin();
            let mut token =
                BaseTokenBenchSetup::create_token(ctx, B256::repeat_byte(0x14), U256::ZERO);
            AssetV1.pause(&mut token, admin, vec![IB20::PausableFeature::TRANSFER], true).unwrap();

            b.iter(|| {
                let token = black_box(&mut token);
                let admin = black_box(admin);
                AssetV1.unpause(token, admin, vec![IB20::PausableFeature::TRANSFER], true).unwrap();
            });
        });
    });

    c.bench_function("base_token_update_supply_cap", |b| {
        let mut storage = HashMapStorageProvider::new(1);
        StorageCtx::enter(&mut storage, |ctx| {
            let admin = BaseTokenBenchSetup::admin();
            let mut token = BaseTokenBenchSetup::create_token(
                ctx,
                B256::repeat_byte(0x15),
                U256::from(1_000u64),
            );

            b.iter(|| {
                let token = black_box(&mut token);
                let admin = black_box(admin);
                AssetV1.update_supply_cap(token, admin, U256::from(10_000u64), true).unwrap();
            });
        });
    });
}

fn base_b20_factory_mutate(c: &mut Criterion) {
    c.bench_function("base_b20_factory_create_b20", |b| {
        let mut storage = HashMapStorageProvider::new(1);
        StorageCtx::enter(&mut storage, |ctx| {
            let caller = BaseTokenBenchSetup::caller();
            let mut counter = 0u64;

            b.iter(|| {
                counter += 1;
                let salt = B256::from(U256::from(counter));
                let params = BaseTokenBenchSetup::token_params("FactoryToken", "FACT");
                let token = BaseTokenBenchSetup::create_b20(ctx, caller, params, salt, U256::ZERO);
                black_box(token);
            });
        });
    });
}

fn base_b20_factory_view(c: &mut Criterion) {
    c.bench_function("base_b20_factory_predict_b20_address", |b| {
        let caller = BaseTokenBenchSetup::caller();
        let salt = B256::repeat_byte(0x21);

        b.iter(|| {
            let caller = black_box(caller);
            let salt = black_box(salt);
            let result = B20Variant::Asset.compute_address(caller, salt);
            black_box(result);
        });
    });

    c.bench_function("base_b20_factory_predict_stablecoin_address", |b| {
        let caller = BaseTokenBenchSetup::caller();
        let salt = B256::repeat_byte(0x22);

        b.iter(|| {
            let caller = black_box(caller);
            let salt = black_box(salt);
            let result = B20Variant::Stablecoin.compute_address(caller, salt);
            black_box(result);
        });
    });

    c.bench_function("base_b20_factory_predict_security_address", |b| {
        let caller = BaseTokenBenchSetup::caller();
        let salt = B256::repeat_byte(0x23);

        b.iter(|| {
            let caller = black_box(caller);
            let salt = black_box(salt);
            let result = B20Variant::Asset.compute_address(caller, salt);
            black_box(result);
        });
    });

    c.bench_function("base_b20_factory_is_b20", |b| {
        let mut storage = HashMapStorageProvider::new(1);
        StorageCtx::enter(&mut storage, |ctx| {
            let params = BaseTokenBenchSetup::token_params("FactoryToken", "FACT");
            let token_address = BaseTokenBenchSetup::create_b20(
                ctx,
                BaseTokenBenchSetup::caller(),
                params,
                B256::repeat_byte(0x24),
                U256::ZERO,
            );
            let factory = B20FactoryStorage::new(ctx);

            b.iter(|| {
                let factory = black_box(&factory);
                let token_address = black_box(token_address);
                let result = factory.is_b20(token_address).unwrap();
                black_box(result);
            });
        });
    });

    c.bench_function("base_b20_factory_get_token_variant", |b| {
        let (token_address, _) = B20Variant::Asset
            .compute_address(BaseTokenBenchSetup::caller(), B256::repeat_byte(0x25));

        b.iter(|| {
            let token_address = black_box(token_address);
            let result = B20Variant::from_address(token_address);
            black_box(result);
        });
    });
}

fn base_b20_dynamic_lookup(c: &mut Criterion) {
    for (name, variant) in [
        ("base_b20_dynamic_lookup_asset", B20Variant::Asset),
        ("base_b20_dynamic_lookup_stablecoin", B20Variant::Stablecoin),
    ] {
        c.bench_function(name, |b| {
            let precompiles = BaseEvm2Precompiles::<BaseEvmTypes>::new(
                Precompiles::base(SpecId::OSAKA),
                BaseUpgrade::Cobalt,
            );
            let (token_address, _) =
                variant.compute_address(BaseTokenBenchSetup::caller(), B256::repeat_byte(0x26));

            b.iter(|| {
                let token_address = black_box(token_address);
                let result = precompiles.contains(&token_address);
                black_box(result);
            });
        });
    }
}

criterion_group!(
    benches,
    base_b20_dynamic_lookup,
    base_token_metadata,
    base_token_view,
    base_token_mutate,
    base_b20_factory_mutate,
    base_b20_factory_view,
);
criterion_main!(benches);
