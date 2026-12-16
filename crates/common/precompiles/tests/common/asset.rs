//! Asset fixtures and variant-specific golden cases.
use alloy_primitives::{Address, B256, Bytes, U256, b256, keccak256};
use alloy_sol_types::{SolCall, SolEvent, SolValue};
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    AssetAccounting, AssetVersion, AssetVersions, B20_MAX_SUPPLY_CAP, B20AssetInit,
    B20AssetStorage, B20AssetToken, B20TokenRole, ERC165_INTERFACE_ID, ERC8056_INTERFACE_IDS,
    FakePolicyAccounting, IB20, IB20Asset, NoopPrecompileCallObserver, PolicyVersion,
    TokenAccounting,
};
use base_precompile_storage::{
    BasePrecompileError, Handler, HashMapStorageProvider, PrecompileResult, StorageCtx,
};

use super::token::{Roots, Suite, TokenVariant, make_seizable};
use crate::common::{
    ADMIN, ALICE, BOB, CAROL, CHAIN_ID, MEMO, TOKEN, allow0, anvil_owner,
    assert_token_root as assert_root, bless_or_assert_gas, fund, give_role, seize_receiver_policy,
    signed_permit, storage_at, u,
};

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

pub struct AssetSuite(pub Suite<AssetVariant>);

impl std::ops::Deref for AssetSuite {
    type Target = Suite<AssetVariant>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AssetSuite {
    // asset reads: OPERATOR_ROLE / WAD / multiplier / scaled balances / metadata

    pub fn golden_read_operator_role_and_wad(&self) {
        let mut s = self.fresh();
        let role = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::OPERATOR_ROLECall {}.abi_encode(),
            )
            .unwrap();
        assert_eq!(role, Bytes::from(operator_role().abi_encode()));
        let wad = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::WAD_PRECISIONCall {}.abi_encode(),
            )
            .unwrap();
        assert_eq!(wad, Bytes::from(B20AssetStorage::WAD.abi_encode()));
        assert_root("read_operator_wad", s, self.roots.fresh);
    }

    pub fn golden_read_multiplier_and_scaled_balances(&self, expected_root: B256) {
        let mut s = self.fresh();
        // A doubled multiplier exercises the `* multiplier / WAD` and `* WAD / multiplier` paths.
        self.seed(&mut s, |t| {
            fund(t, ALICE, u(100));
            t.set_multiplier(B20AssetStorage::WAD * u(2)).unwrap();
        });
        let m = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::multiplierCall {}.abi_encode(),
            )
            .unwrap();
        assert_eq!(m, Bytes::from((B20AssetStorage::WAD * u(2)).abi_encode()));

        let scaled = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::toScaledBalanceCall { rawBalance: u(100) }.abi_encode(),
            )
            .unwrap();
        assert_eq!(scaled, Bytes::from(u(200).abi_encode()));

        let raw = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::toRawBalanceCall { scaledBalance: u(200) }.abi_encode(),
            )
            .unwrap();
        assert_eq!(raw, Bytes::from(u(100).abi_encode()));

        let sbo = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::scaledBalanceOfCall { account: ALICE }.abi_encode(),
            )
            .unwrap();
        assert_eq!(sbo, Bytes::from(u(200).abi_encode()));

        assert_root("read_multiplier_scaled", s, expected_root);
    }

    pub fn golden_read_is_announcement_id_used(&self, expected_root: B256) {
        let mut s = self.fresh();
        let unused = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::isAnnouncementIdUsedCall { id: "evt-1".into() }.abi_encode(),
            )
            .unwrap();
        assert_eq!(unused, Bytes::from(false.abi_encode()));

        self.seed(&mut s, |t| t.mark_announcement_id_used("evt-1").unwrap());
        let used = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::isAnnouncementIdUsedCall { id: "evt-1".into() }.abi_encode(),
            )
            .unwrap();
        assert_eq!(used, Bytes::from(true.abi_encode()));
        assert_root("read_announcement_id_used", s, expected_root);
    }

    pub fn golden_read_extra_metadata(&self, expected_root: B256) {
        let mut s = self.fresh();
        let empty = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::extraMetadataCall { key: "category".into() }.abi_encode(),
            )
            .unwrap();
        assert_eq!(empty, Bytes::from(String::new().abi_encode()));

        self.seed(&mut s, |t| t.set_extra_metadata_value("category", "commodity".into()).unwrap());
        let set = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::extraMetadataCall { key: "category".into() }.abi_encode(),
            )
            .unwrap();
        assert_eq!(set, Bytes::from("commodity".abi_encode()));
        assert_root("read_extra_metadata", s, expected_root);
    }

    // updateMultiplier

    // Guards `self.fresh()` against drifting back to a physical-WAD prestate: a factory-bootstrapped
    // token leaves the multiplier slot physically zero, and the getter normalizes it to WAD.
    pub fn golden_fresh_multiplier_slot_is_physical_zero(&self) {
        let mut s = self.fresh();
        self.read(&mut s, |t| {
            assert_eq!(t.asset.multiplier.read().unwrap(), U256::ZERO); // raw slot
            assert_eq!(t.multiplier().unwrap(), B20AssetStorage::WAD); // normalized getter
        });
    }

    pub fn golden_update_multiplier_reverts_zero(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, operator_role(), ALICE));
        let err = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::updateMultiplierCall { newMultiplier: U256::ZERO }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20Asset::InvalidMultiplier {}));
    }

    // batchMint

    pub fn golden_batch_mint(&self, expected_root: B256) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, B20TokenRole::Mint.id(), ALICE));
        let mut policy = FakePolicyAccounting::new();
        policy.allow(0, BOB);
        policy.allow(0, CAROL);
        let out = self
            .op(
                &mut s,
                ALICE,
                policy,
                IB20Asset::batchMintCall {
                    recipients: vec![BOB, CAROL],
                    amounts: vec![u(30), u(70)],
                }
                .abi_encode(),
            )
            .unwrap();
        assert!(out.is_empty());
        self.read(&mut s, |t| {
            assert_eq!(t.balance_of(BOB).unwrap(), u(30));
            assert_eq!(t.balance_of(CAROL).unwrap(), u(70));
            assert_eq!(t.total_supply().unwrap(), u(100));
        });
        assert_root("batch_mint", s, expected_root);
    }

    pub fn golden_batch_mint_reverts_length_mismatch(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, B20TokenRole::Mint.id(), ALICE));
        let err = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::batchMintCall { recipients: vec![BOB, CAROL], amounts: vec![u(30)] }
                    .abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20Asset::LengthMismatch {
                leftLen: u(2),
                rightLen: u(1)
            })
        );
    }

    pub fn golden_batch_mint_reverts_empty(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, B20TokenRole::Mint.id(), ALICE));
        let err = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::batchMintCall { recipients: vec![], amounts: vec![] }.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20Asset::EmptyBatch {}));
    }

    pub fn golden_batch_mint_reverts_when_paused(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, B20TokenRole::Mint.id(), ALICE));
        self.op_privileged(
            &mut s,
            ADMIN,
            FakePolicyAccounting::new(),
            IB20::pauseCall { features: vec![IB20::PausableFeature::MINT] }.abi_encode(),
        )
        .unwrap();
        let err = self
            .op(
                &mut s,
                ALICE,
                allow0(BOB),
                IB20Asset::batchMintCall { recipients: vec![BOB], amounts: vec![u(1)] }
                    .abi_encode(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::ContractPaused {
                feature: IB20::PausableFeature::MINT
            })
        );
    }

    pub fn golden_batch_mint_unprivileged_requires_role(&self) {
        self.assert_unprivileged_requires_role(
            IB20Asset::batchMintCall { recipients: vec![BOB], amounts: vec![u(1)] }.abi_encode(),
            B20TokenRole::Mint.id(),
        );
    }

    // updateExtraMetadata

    pub fn golden_update_extra_metadata_set(&self, expected_root: B256) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, B20TokenRole::Metadata.id(), ALICE));
        let out = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::updateExtraMetadataCall {
                    key: "category".into(),
                    value: "commodity".into(),
                }
                .abi_encode(),
            )
            .unwrap();
        assert!(out.is_empty());
        self.read(&mut s, |t| assert_eq!(t.extra_metadata("category").unwrap(), "commodity"));
        assert_eq!(
            *s.get_events(TOKEN).last().unwrap(),
            IB20Asset::ExtraMetadataUpdated { key: "category".into(), value: "commodity".into() }
                .encode_log_data()
        );
        assert_root("update_extra_metadata_set", s, expected_root);
    }

    pub fn golden_update_extra_metadata_reverts_empty_key(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, B20TokenRole::Metadata.id(), ALICE));
        let err = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::updateExtraMetadataCall { key: String::new(), value: "x".into() }
                    .abi_encode(),
            )
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20Asset::InvalidMetadataKey {}));
    }

    pub fn golden_update_extra_metadata_unprivileged_requires_role(&self) {
        self.assert_unprivileged_requires_role(
            IB20Asset::updateExtraMetadataCall { key: "category".into(), value: "x".into() }
                .abi_encode(),
            B20TokenRole::Metadata.id(),
        );
    }

    pub fn golden_announce_reverts_id_already_used(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            give_role(t, operator_role(), ALICE);
            t.mark_announcement_id_used("dup").unwrap();
        });
        let err = self
            .op(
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

    pub fn golden_announce_reverts_internal_call_malformed(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, operator_role(), ALICE));
        let malformed = Bytes::from(vec![0x01u8, 0x02]);
        let err = self
            .op(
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

    pub fn golden_announce_reverts_nested_announce(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, operator_role(), ALICE));
        let nested = Bytes::from(
            IB20Asset::announceCall {
                internalCalls: vec![],
                id: "inner".into(),
                description: String::new(),
                uri: String::new(),
            }
            .abi_encode(),
        );
        let err = self
            .op(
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

    pub fn golden_announce_reverts_internal_call_failed(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, operator_role(), ALICE));
        // A valid selector whose business logic reverts (zero multiplier) => wrapped.
        let inner =
            Bytes::from(IB20Asset::updateMultiplierCall { newMultiplier: U256::ZERO }.abi_encode());
        let err = self
            .op(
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

    // seizeWithMemo (new at V2)

    pub fn golden_seize_reverts_zero_from(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            give_role(t, B20TokenRole::Seize.id(), ADMIN);
            // A non-default `SeizeExempt` treats the zero address as seizable; the `from != 0` guard
            // still rejects a zero-amount seize that would otherwise emit a mint-like Transfer(0x0,..).
            make_seizable(t);
        });
        let err = self
            .op(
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
    pub fn golden_permit_charges_recovery_gas(&self) {
        let mut s = self.fresh();
        let owner = anvil_owner();
        let calldata = signed_permit(
            self.domain_separator(&mut self.fresh()),
            U256::ZERO,
            owner,
            BOB,
            u(500),
            U256::MAX,
        )
        .abi_encode();
        s.set_caller(owner);
        s.set_timestamp(U256::ZERO);
        StorageCtx::enter(&mut s, |ctx| {
            self.variant.route(ctx, FakePolicyAccounting::new(), &calldata, true)
        })
        .expect("permit must succeed");
        assert_eq!(
            s.gas_deducted(),
            3000,
            "permit must charge the fixed ECRECOVER-equivalent cost"
        );
    }

    pub fn golden_update_extra_metadata_remove(&self, expected_root: B256) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            give_role(t, B20TokenRole::Metadata.id(), ALICE);
            t.set_extra_metadata_value("category", "commodity".into()).unwrap();
        });
        let out = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::updateExtraMetadataCall { key: "category".into(), value: String::new() }
                    .abi_encode(),
            )
            .unwrap();
        assert!(out.is_empty());
        self.read(&mut s, |t| assert_eq!(t.extra_metadata("category").unwrap(), ""));
        assert_root("update_extra_metadata_remove", s, expected_root);
    }

    pub fn golden_update_multiplier_emits_ui_multiplier_updated(&self, expected_root: B256) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, operator_role(), ALICE));
        warp(&mut s, U256::ZERO);
        let out = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::updateMultiplierCall { newMultiplier: B20AssetStorage::WAD * u(2) }
                    .abi_encode(),
            )
            .unwrap();
        assert!(out.is_empty());
        self.read(&mut s, |t| assert_eq!(t.multiplier().unwrap(), B20AssetStorage::WAD * u(2)));
        assert_eq!(
            *s.get_events(TOKEN).last().unwrap(),
            IB20Asset::UIMultiplierUpdated {
                oldMultiplier: B20AssetStorage::WAD,
                newMultiplier: B20AssetStorage::WAD * u(2),
                effectiveAtTimestamp: U256::ZERO,
            }
            .encode_log_data()
        );
        assert_root("update_multiplier_v2", s, expected_root);
    }

    pub fn golden_update_multiplier_unprivileged_requires_role(&self) {
        let mut s = self.fresh();
        let err = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::updateMultiplierCall { newMultiplier: B20AssetStorage::WAD }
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

    pub fn golden_update_multiplier_clears_live_pending_and_emits_cancellation(
        &self,
        expected_root: B256,
    ) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, operator_role(), ALICE));
        warp(&mut s, u(1));
        self.op(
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

        let out = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::updateMultiplierCall { newMultiplier: B20AssetStorage::WAD * u(5) }
                    .abi_encode(),
            )
            .unwrap();

        assert!(out.is_empty());
        self.read(&mut s, |t| {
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
            IB20Asset::MultiplierUpdated { multiplier: B20AssetStorage::WAD * u(5) }
                .encode_log_data()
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
        assert_root("update_multiplier_clears_pending", s, expected_root);
    }

    // updateUIMultiplier / cancelUIMultiplierUpdate / lazy multiplier reads (new at V2)

    pub fn golden_update_ui_multiplier_schedules_pending(&self, expected_root: B256) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, operator_role(), ALICE));
        warp(&mut s, u(1));
        let target = B20AssetStorage::WAD * u(3);
        let effective_at = u(1_000);

        let out = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::updateUIMultiplierCall {
                    newMultiplier: target,
                    effectiveAt: effective_at,
                }
                .abi_encode(),
            )
            .unwrap();

        assert!(out.is_empty());
        self.read(&mut s, |t| {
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
        assert_root("update_ui_multiplier", s, expected_root);
    }

    pub fn golden_multiplier_lazily_flips_at_maturity(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, operator_role(), ALICE));
        warp(&mut s, u(1));
        let target = B20AssetStorage::WAD * u(3);
        let effective_at = u(1_000);
        self.op(
            &mut s,
            ALICE,
            FakePolicyAccounting::new(),
            IB20Asset::updateUIMultiplierCall { newMultiplier: target, effectiveAt: effective_at }
                .abi_encode(),
        )
        .unwrap();

        warp(&mut s, u(999));
        let before = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::multiplierCall {}.abi_encode(),
            )
            .unwrap();
        assert_eq!(before, Bytes::from(B20AssetStorage::WAD.abi_encode()));

        warp(&mut s, effective_at);
        let after = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::multiplierCall {}.abi_encode(),
            )
            .unwrap();
        assert_eq!(after, Bytes::from(target.abi_encode()));

        let ui_alias = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::uiMultiplierCall {}.abi_encode(),
            )
            .unwrap();
        assert_eq!(ui_alias, after);
    }

    pub fn golden_new_ui_multiplier_and_effective_at_reads(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, operator_role(), ALICE));
        warp(&mut s, u(1));

        let no_pending = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::newUIMultiplierCall {}.abi_encode(),
            )
            .unwrap();
        assert_eq!(no_pending, Bytes::from(B20AssetStorage::WAD.abi_encode()));
        let no_effective_at = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::effectiveAtCall {}.abi_encode(),
            )
            .unwrap();
        assert_eq!(no_effective_at, Bytes::from(U256::ZERO.abi_encode()));

        let target = B20AssetStorage::WAD * u(3);
        let effective_at = u(1_000);
        self.op(
            &mut s,
            ALICE,
            FakePolicyAccounting::new(),
            IB20Asset::updateUIMultiplierCall { newMultiplier: target, effectiveAt: effective_at }
                .abi_encode(),
        )
        .unwrap();

        let pending = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::newUIMultiplierCall {}.abi_encode(),
            )
            .unwrap();
        assert_eq!(pending, Bytes::from(target.abi_encode()));
        let effective_at_read = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::effectiveAtCall {}.abi_encode(),
            )
            .unwrap();
        assert_eq!(effective_at_read, Bytes::from(effective_at.abi_encode()));

        warp(&mut s, effective_at);
        let matured = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::newUIMultiplierCall {}.abi_encode(),
            )
            .unwrap();
        assert_eq!(matured, Bytes::from(target.abi_encode()));
    }

    pub fn golden_balance_of_ui_and_total_supply_ui_scale_by_effective_multiplier(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            fund(t, ALICE, u(100));
            give_role(t, operator_role(), ADMIN);
        });
        warp(&mut s, u(1));
        self.op(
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

        let pre_maturity = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::balanceOfUICall { account: ALICE }.abi_encode(),
            )
            .unwrap();
        assert_eq!(pre_maturity, Bytes::from(u(100).abi_encode()));

        warp(&mut s, u(1_000));
        let post_maturity = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::balanceOfUICall { account: ALICE }.abi_encode(),
            )
            .unwrap();
        assert_eq!(post_maturity, Bytes::from(u(200).abi_encode()));

        let supply_ui = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::totalSupplyUICall {}.abi_encode(),
            )
            .unwrap();
        assert_eq!(supply_ui, Bytes::from(u(200).abi_encode()));
    }

    pub fn golden_update_ui_multiplier_reverts_invalid_multiplier(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, operator_role(), ALICE));
        warp(&mut s, u(1));
        let err = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::updateUIMultiplierCall {
                    newMultiplier: U256::ZERO,
                    effectiveAt: u(1_000),
                }
                .abi_encode(),
            )
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20Asset::InvalidMultiplier {}));
    }

    pub fn golden_update_ui_multiplier_reverts_effective_at_in_past(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, operator_role(), ALICE));
        warp(&mut s, u(1_000));
        let err = self
            .op(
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

    pub fn golden_update_ui_multiplier_reverts_effective_at_too_far(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, operator_role(), ALICE));
        warp(&mut s, u(1));
        let too_far = U256::from(u64::MAX) + U256::ONE;
        let err = self
            .op(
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

    pub fn golden_update_ui_multiplier_reverts_schedule_overlap(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, operator_role(), ALICE));
        warp(&mut s, u(1));
        self.op(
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

        let err = self
            .op(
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
            BasePrecompileError::revert(IB20Asset::UIMultiplierUpdateExists {
                effectiveAt: u(1_000)
            })
        );
    }

    pub fn golden_update_ui_multiplier_folds_matured_pending_before_rescheduling(
        &self,
        expected_root: B256,
    ) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, operator_role(), ALICE));
        warp(&mut s, u(1));
        self.op(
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
        let out = self
            .op(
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
        self.read(&mut s, |t| {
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
        assert_root("update_ui_multiplier_folds_matured", s, expected_root);
    }

    pub fn golden_update_ui_multiplier_unprivileged_requires_role(&self) {
        let mut s = self.fresh();
        let err = self
            .op(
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

    pub fn golden_cancel_ui_multiplier_update(&self, expected_root: B256) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, operator_role(), ALICE));
        warp(&mut s, u(1));
        self.op(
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

        let out = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::cancelUIMultiplierUpdateCall {}.abi_encode(),
            )
            .unwrap();

        assert!(out.is_empty());
        self.read(&mut s, |t| {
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
        assert_root("cancel_ui_multiplier_update", s, expected_root);
    }

    pub fn golden_cancel_ui_multiplier_update_reverts_when_none(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, operator_role(), ALICE));
        let err = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::cancelUIMultiplierUpdateCall {}.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20Asset::UIMultiplierUpdateDoesNotExist {}));
    }

    pub fn golden_cancel_ui_multiplier_update_reverts_when_already_matured(&self) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, operator_role(), ALICE));
        warp(&mut s, u(1));
        self.op(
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
        let err = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::cancelUIMultiplierUpdateCall {}.abi_encode(),
            )
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20Asset::UIMultiplierUpdateDoesNotExist {}));
    }

    pub fn golden_cancel_ui_multiplier_update_unprivileged_requires_role(&self) {
        let mut s = self.fresh();
        let err = self
            .op(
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

    pub fn golden_supports_interface_true_for_erc165_and_erc8056_ids(&self) {
        let mut s = self.fresh();
        for interface_id in
            core::iter::once(ERC165_INTERFACE_ID).chain(ERC8056_INTERFACE_IDS.iter().copied())
        {
            let out = self
                .op(
                    &mut s,
                    ALICE,
                    FakePolicyAccounting::new(),
                    IB20Asset::supportsInterfaceCall { interfaceId: interface_id }.abi_encode(),
                )
                .unwrap();
            assert_eq!(
                out,
                Bytes::from(true.abi_encode()),
                "interface {interface_id:?} must be true"
            );
        }
    }

    pub fn golden_supports_interface_false_for_unrelated_id(&self) {
        let mut s = self.fresh();
        let out = self
            .op(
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

    pub fn golden_supports_interface_true_for_conversion_extension_id(&self) {
        // The ERC-8056 Conversion extension id (0x57854fc3) is advertised after the interface review.
        let mut s = self.fresh();
        let out = self
            .op(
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

    pub fn golden_to_ui_amount_and_from_ui_amount_alias_conversions(&self) {
        // The ERC-8056 Conversion aliases behave exactly like toScaledBalance / toRawBalance.
        let mut s = self.fresh();
        self.seed(&mut s, |t| {
            fund(t, ALICE, u(100));
            t.set_multiplier(B20AssetStorage::WAD * u(2)).unwrap();
        });
        let ui = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::toUIAmountCall { rawAmount: u(100) }.abi_encode(),
            )
            .unwrap();
        assert_eq!(ui, Bytes::from(u(200).abi_encode()));

        let raw = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::fromUIAmountCall { uiAmount: u(200) }.abi_encode(),
            )
            .unwrap();
        assert_eq!(raw, Bytes::from(u(100).abi_encode()));
    }

    pub fn golden_max_ui_multiplier_returns_uint128_max(&self) {
        let mut s = self.fresh();
        let out = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Asset::MAX_UI_MULTIPLIERCall {}.abi_encode(),
            )
            .unwrap();
        assert_eq!(out, Bytes::from(U256::from(u128::MAX).abi_encode()));
    }

    // announce (V2 semantics: inner updateMultiplier now emits UIMultiplierUpdated)

    pub fn golden_announce_emits_and_runs_internal_calls(&self, expected_root: B256) {
        let mut s = self.fresh();
        self.seed(&mut s, |t| give_role(t, operator_role(), ALICE));
        // The inner `updateMultiplier` call's `UIMultiplierUpdated` event carries `now`, so the
        // timestamp must be pinned for the root hash below to be deterministic.
        warp(&mut s, U256::ZERO);
        let inner = IB20Asset::updateMultiplierCall { newMultiplier: B20AssetStorage::WAD * u(2) }
            .abi_encode();
        let out = self
            .op(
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
        self.read(&mut s, |t| {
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
        assert_eq!(
            events[events.len() - 3].topics()[0],
            IB20Asset::MultiplierUpdated::SIGNATURE_HASH
        );
        assert_eq!(
            events[events.len() - 2].topics()[0],
            IB20Asset::UIMultiplierUpdated::SIGNATURE_HASH
        );
        assert_eq!(
            *events.last().unwrap(),
            IB20Asset::EndAnnouncement { id: "2026-split".into() }.encode_log_data()
        );
        assert_root("announce_v2", s, expected_root);
    }

    pub fn golden_announce_unprivileged_requires_role(&self) {
        let mut s = self.fresh();
        let err = self
            .op(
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

    pub fn golden_gas_footprints(&self) {
        let mut actual = self.balance_gas();
        actual.push((
            "seize",
            self.gas(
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
        actual.extend(self.config_gas());
        actual.extend([
            (
                "update_multiplier",
                self.gas(
                    |_t| {},
                    ADMIN,
                    FakePolicyAccounting::new(),
                    IB20Asset::updateMultiplierCall { newMultiplier: B20AssetStorage::WAD * u(2) }
                        .abi_encode(),
                ),
            ),
            (
                "update_ui_multiplier",
                self.gas(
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
                self.gas(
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
                self.gas(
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
                self.gas(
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
                self.gas(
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
                self.gas(
                    |_t| {},
                    anvil_owner(),
                    FakePolicyAccounting::new(),
                    signed_permit(
                        self.domain_separator(&mut self.fresh()),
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
}
