//! Asset fixtures and variant-specific golden cases.
use alloy_primitives::{Address, B256, Bytes, U256, keccak256};
use alloy_sol_types::{SolCall, SolEvent, SolValue};
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    AssetAccounting, AssetVersions, B20_MAX_SUPPLY_CAP, B20AssetInit, B20AssetStorage,
    B20AssetToken, B20TokenRole, FakePolicyAccounting, IB20, IB20Asset, NoopPrecompileCallObserver,
    PolicyVersions, TokenAccounting,
};
use base_precompile_storage::{
    BasePrecompileError, Handler, HashMapStorageProvider, PrecompileResult, StorageCtx,
};

use super::token::{Suite, TokenVariant, make_seizable};
use crate::common::{
    ADMIN, ALICE, BOB, CAROL, CHAIN_ID, MEMO, TOKEN, allow0, anvil_owner,
    assert_token_root as assert_root, fund, give_role, signed_permit, storage_at, u,
};

const DECIMALS: u8 = 6;

/// The asset operator role id: `keccak256("OPERATOR_ROLE")` (V1 pins this equality).
pub(crate) fn operator_role() -> B256 {
    keccak256("OPERATOR_ROLE")
}

/// Advances the provider's block timestamp, for maturity/scheduling assertions.
pub(crate) const fn warp(storage: &mut HashMapStorageProvider, ts: U256) {
    storage.set_timestamp(ts);
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct AssetVariant;

impl AssetVariant {
    fn token<'a>(
        ctx: StorageCtx<'a>,
        upgrade: BaseUpgrade,
        policy: FakePolicyAccounting,
    ) -> B20AssetToken<B20AssetStorage<'a>, FakePolicyAccounting> {
        let policy_version = PolicyVersions::from_base_upgrade(upgrade)
            .expect("the suite's upgrade activates a policy version");
        B20AssetToken::with_storage_and_policy(Self::storage(ctx), policy, policy_version)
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

    fn route(
        self,
        ctx: StorageCtx<'_>,
        upgrade: BaseUpgrade,
        policy: FakePolicyAccounting,
        calldata: &[u8],
        privileged: bool,
    ) -> Result<Bytes, BasePrecompileError> {
        let Some(version) = AssetVersions::from_base_upgrade(upgrade) else {
            return Err(BasePrecompileError::Revert(Bytes::new()));
        };
        Self::token(ctx, upgrade, policy).route(
            ctx,
            calldata,
            version,
            privileged,
            NoopPrecompileCallObserver,
        )
    }

    fn dispatch(
        self,
        ctx: StorageCtx<'_>,
        upgrade: BaseUpgrade,
        calldata: &[u8],
        at: BaseUpgrade,
    ) -> PrecompileResult {
        Self::token(ctx, upgrade, FakePolicyAccounting::new()).dispatch(ctx, calldata, at)
    }

    fn dispatch_with_observer(
        self,
        ctx: StorageCtx<'_>,
        upgrade: BaseUpgrade,
        calldata: &[u8],
        at: BaseUpgrade,
    ) -> PrecompileResult {
        Self::token(ctx, upgrade, FakePolicyAccounting::new()).dispatch_with_observer(
            ctx,
            calldata,
            at,
            NoopPrecompileCallObserver,
        )
    }

    fn domain_separator(self, ctx: StorageCtx<'_>, upgrade: BaseUpgrade) -> B256 {
        let token = Self::token(ctx, upgrade, FakePolicyAccounting::new());
        let version = AssetVersions::from_base_upgrade(upgrade)
            .expect("the suite's upgrade activates a token version");
        version.implementation().domain_separator(&token, CHAIN_ID).unwrap()
    }

    fn grant_first_admin(self, ctx: StorageCtx<'_>, upgrade: BaseUpgrade) {
        Self::token(ctx, upgrade, FakePolicyAccounting::new())
            .grant_role_unchecked(B20TokenRole::DefaultAdmin.id(), ADMIN, TOKEN, upgrade)
            .unwrap();
    }
}

impl Suite<AssetVariant> {
    // asset reads: OPERATOR_ROLE / WAD / multiplier / scaled balances / metadata

    pub(crate) fn golden_read_operator_role_and_wad(&self) {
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

    pub(crate) fn golden_read_multiplier_and_scaled_balances(&self, expected_root: B256) {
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

    pub(crate) fn golden_read_is_announcement_id_used(&self, expected_root: B256) {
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

    pub(crate) fn golden_read_extra_metadata(&self, expected_root: B256) {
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

    // Guards `self.fresh()` against drifting back to a physical-WAD prestate: a factory-bootstrapped
    // token leaves the multiplier slot physically zero, and the getter normalizes it to WAD.
    pub(crate) fn golden_fresh_multiplier_slot_is_physical_zero(&self) {
        let mut s = self.fresh();
        self.read(&mut s, |t| {
            assert_eq!(t.asset.multiplier.read().unwrap(), U256::ZERO); // raw slot
            assert_eq!(t.multiplier().unwrap(), B20AssetStorage::WAD); // normalized getter
        });
    }

    pub(crate) fn golden_update_multiplier_reverts_zero(&self) {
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

    pub(crate) fn golden_batch_mint(&self, expected_root: B256) {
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

    pub(crate) fn golden_batch_mint_reverts_length_mismatch(&self) {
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

    pub(crate) fn golden_batch_mint_reverts_empty(&self) {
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

    pub(crate) fn golden_batch_mint_reverts_when_paused(&self) {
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

    pub(crate) fn golden_batch_mint_unprivileged_requires_role(&self) {
        self.assert_unprivileged_requires_role(
            IB20Asset::batchMintCall { recipients: vec![BOB], amounts: vec![u(1)] }.abi_encode(),
            B20TokenRole::Mint.id(),
        );
    }

    // updateExtraMetadata

    pub(crate) fn golden_update_extra_metadata_set(&self, expected_root: B256) {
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

    pub(crate) fn golden_update_extra_metadata_reverts_empty_key(&self) {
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

    pub(crate) fn golden_update_extra_metadata_unprivileged_requires_role(&self) {
        self.assert_unprivileged_requires_role(
            IB20Asset::updateExtraMetadataCall { key: "category".into(), value: "x".into() }
                .abi_encode(),
            B20TokenRole::Metadata.id(),
        );
    }

    // seizeWithMemo (new at V2)

    pub(crate) fn golden_seize_reverts_zero_from(&self) {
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
    pub(crate) fn golden_permit_charges_recovery_gas(&self) {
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
            self.variant.route(ctx, self.upgrade, FakePolicyAccounting::new(), &calldata, true)
        })
        .expect("permit must succeed");
        assert_eq!(
            s.gas_deducted(),
            3000,
            "permit must charge the fixed ECRECOVER-equivalent cost"
        );
    }

    pub(crate) fn golden_update_extra_metadata_remove(&self, expected_root: B256) {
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
}
