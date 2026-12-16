//! Asset fixtures and variant-specific golden cases.
use alloy_primitives::{B256, Bytes, U256, b256, keccak256};
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    AssetVersion, AssetVersions, B20_MAX_SUPPLY_CAP, B20AssetInit, B20AssetStorage, B20AssetToken,
    B20TokenRole, FakePolicyAccounting, NoopPrecompileCallObserver, PolicyVersion,
};
use base_precompile_storage::{
    BasePrecompileError, HashMapStorageProvider, PrecompileResult, StorageCtx,
};

use super::token::{Roots, TokenVariant};
use crate::common::{ADMIN, CHAIN_ID, TOKEN, storage_at};

pub const V1_ROOTS: Roots = Roots {
    approve: b256!("eb54df6e31bdfe6ff3b9c898e776c7a9aa6249604c421c247014bfe38c5320d5"),
    burn: b256!("ade155c4138f7b71f96ace7ac3a5804c10e94c421d79331c790867ba79bf66c1"),
    burn_blocked: b256!("5249765fc1a60e0cca911b0dfca10bcc7c4afd23e15b1b7dbc3d4e91bb9e4603"),
    burn_with_memo: b256!("f2dc0e262f62cde4e299e8d2bba339f9cd2d28cc25607a327553d324db6e7596"),
    fresh: b256!("e29cabf2f5d0e0eedebf4697b61ad93a4a24fa2d911d4004d641bb0b123fa091"),
    grant_default_admin: b256!("e47421a3157f752161dd7daaa3a042639cb27e92a7d6045a0a541f014feb03ec"),
    grant_idempotent: b256!("05e26defbbd563cd07319fe3155331476630d5ea43ff8da11ac2283c01253cb8"),
    grant_role: b256!("db7327c728187786e000a33766fc33d14f6e990b40b467388e46bf92fe1270f4"),
    mint_priv: b256!("9028416ca6edfb4e75add6f4f9a93b5bf19fe6a04d5b57c5a49ded3009cf3f39"),
    mint_unpriv: b256!("3374c9af2e12ba5ec092f1c4f1f52142110af23ac420f0eb5153bc18b2788666"),
    mint_with_memo: b256!("7d1fce256019cc70fd7f68fb4f6070aca3fb313f4a31ed99aa42acacc65affe8"),
    pause: b256!("1c2af409faaa966d7e866226209ad6e34784c8f6b34771a5857f3592cdd269fa"),
    permit: b256!("073a87de0e60125aeb9df668b6d9462d33559bd8696360dc0fc87ad062545803"),
    renounce_last_admin: b256!("4e3aaeac81242cb1de6434972071d768a40283dc2b428b915125db89b5a35d5d"),
    renounce_role: b256!("d51de5372be373c54b010cf92edd87a100b94142641b251e1cc0d3a38d35a50a"),
    revoke_role: b256!("bae23d9d6012567505cb15687219c903a7f6264221ae1ce651b157f796116791"),
    set_role_admin: b256!("8b9c7bb4b91bea8469409833f010f0e7d599bec804863b28f8d7c643d2e8f9ee"),
    transfer_from_finite: b256!("826132aed4b216cb6157dfbe2eee15c5529b40c640532dc1edd39023d7bfe43e"),
    transfer_from_infinite: b256!(
        "c7c98558f1eefd845c4c8ae6994cfe27921f7e1f75b32a06b1042aea23eedbed"
    ),
    transfer_from_with_memo: b256!(
        "d8a423aeeb838ccf840c3304426a44affa08f7e4c73dab6b6d0355ea9a93cb55"
    ),
    transfer_priv: b256!("8a8c95a5a46fd1968f924479897846bdd2a1cc88c8365741c782c47b0d3ffa81"),
    transfer_unpriv: b256!("63c542ccf49f3be8d67a0e5fc4d1d0f6126e81157d1b1b53b969154ddf9a4f8b"),
    transfer_with_memo: b256!("1373d29ddaf8cf795c185c179ccd72a3be6a518eaf6e909bc660f0d9c430faa2"),
    unpause: b256!("6487edf62f45d0209b1d93e668a6d7b7879133062927908c2fd2addd0d7c649f"),
    update_contract_uri: b256!("b9110c98a36b52516f37b6e7b2f1ca7bf45a7a69d882bd73fbd12307d0c24aa7"),
    update_name: b256!("1d4993119f19447ea2738eafadf0dd6fd4d9843ebff11af78f6140c60522f3cd"),
    update_policy: b256!("17c384f3c7009cde9c64520ca48e735f0e74ff44a1c20f5f835252ed5316d633"),
    update_supply_cap: b256!("b7da26ed4139cc7f730792550ee8ce46e0c1d9d7fe480e580d6772ea5000d09b"),
    update_symbol: b256!("5948dd0afd2cfe783d54fa684a0e79f74afb28ebf3a699868f0e43a607039b9d"),
};

const DECIMALS: u8 = 6;

/// The asset operator role id: `keccak256("OPERATOR_ROLE")` (V1 pins this equality).
pub fn operator_role() -> B256 {
    keccak256("OPERATOR_ROLE")
}

/// Advances the provider's block timestamp, for maturity/scheduling assertions.
pub const fn warp(storage: &mut HashMapStorageProvider, ts: U256) {
    storage.set_timestamp(ts);
}

#[derive(Clone, Copy, Debug)]
pub struct AssetVariant {
    pub version: AssetVersion,
    pub policy: PolicyVersion,
}

impl AssetVariant {
    fn token<'a>(
        self,
        ctx: StorageCtx<'a>,
        policy: FakePolicyAccounting,
    ) -> B20AssetToken<B20AssetStorage<'a>, FakePolicyAccounting> {
        B20AssetToken::with_storage_and_policy(Self::storage(ctx), policy, self.policy)
    }
}

impl TokenVariant for AssetVariant {
    type Storage<'a> = B20AssetStorage<'a>;

    fn storage(ctx: StorageCtx<'_>) -> Self::Storage<'_> {
        B20AssetStorage::from_address(TOKEN, ctx)
    }

    fn fresh(upgrade: BaseUpgrade, name: &str, symbol: &str) -> HashMapStorageProvider {
        let mut storage = storage_at(upgrade);
        StorageCtx::enter(&mut storage, |ctx| {
            let mut token = Self::storage(ctx);
            token
                .initialize(B20AssetInit {
                    name: name.into(),
                    symbol: symbol.into(),
                    supply_cap: B20_MAX_SUPPLY_CAP,
                    multiplier: U256::ZERO, // factory INITIAL_MULTIPLIER: physical zero, getter returns WAD
                    decimals: DECIMALS,
                })
                .expect("initialize asset");
        });
        storage
    }

    fn resolve(self, upgrade: BaseUpgrade) -> Option<Self> {
        AssetVersions::from_base_upgrade(upgrade).map(|version| Self { version, ..self })
    }

    fn route(
        self,
        ctx: StorageCtx<'_>,
        policy: FakePolicyAccounting,
        calldata: &[u8],
        privileged: bool,
    ) -> Result<Bytes, BasePrecompileError> {
        self.token(ctx, policy).route(
            ctx,
            calldata,
            self.version,
            privileged,
            NoopPrecompileCallObserver,
        )
    }

    fn dispatch(
        self,
        ctx: StorageCtx<'_>,
        calldata: &[u8],
        upgrade: BaseUpgrade,
    ) -> PrecompileResult {
        self.token(ctx, FakePolicyAccounting::new()).dispatch(ctx, calldata, upgrade)
    }

    fn dispatch_with_observer(
        self,
        ctx: StorageCtx<'_>,
        calldata: &[u8],
        upgrade: BaseUpgrade,
    ) -> PrecompileResult {
        self.token(ctx, FakePolicyAccounting::new()).dispatch_with_observer(
            ctx,
            calldata,
            upgrade,
            NoopPrecompileCallObserver,
        )
    }

    fn domain_separator(self, ctx: StorageCtx<'_>) -> B256 {
        let token = self.token(ctx, FakePolicyAccounting::new());
        self.version.implementation().domain_separator(&token, CHAIN_ID).unwrap()
    }

    fn grant_first_admin(self, ctx: StorageCtx<'_>, upgrade: BaseUpgrade) {
        self.token(ctx, FakePolicyAccounting::new())
            .grant_role_unchecked(B20TokenRole::DefaultAdmin.id(), ADMIN, TOKEN, upgrade)
            .unwrap();
    }
}
