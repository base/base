//! Stablecoin fixtures and variant-specific golden cases.
use alloy_primitives::{B256, Bytes, U256, b256};
use alloy_sol_types::{SolCall, SolValue};
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    B20_MAX_SUPPLY_CAP, B20StablecoinInit, B20StablecoinStorage, B20StablecoinToken, B20TokenRole,
    FakePolicyAccounting, IB20, IB20Stablecoin, NoopPrecompileCallObserver, PolicyVersion,
    StablecoinVersion, StablecoinVersions, TokenAccounting,
};
use base_precompile_storage::{
    BasePrecompileError, HashMapStorageProvider, PrecompileResult, StorageCtx,
};

use super::token::{Roots, Suite, TokenVariant, make_seizable};
use crate::common::{
    ADMIN, ALICE, BOB, CHAIN_ID, MEMO, TOKEN, allow0, anvil_owner,
    assert_token_root as assert_root, bless_or_assert_gas, fund, give_role, seize_receiver_policy,
    signed_permit, storage_at, u,
};

pub const V1_ROOTS: Roots = Roots {
    approve: b256!("9837570caf42d864a0bac32087df15d3666a0de714567d951564b145b2b5a41e"),
    burn: b256!("e292d12852ea52c48bf7869feac153e12aff28fdc301d0c641fa3629d258dcef"),
    burn_blocked: b256!("adc5a77aca0c7da11dd25ff69d2434badf8d0f035eacd2de7cdf5592efc31c2a"),
    burn_with_memo: b256!("a261f181fb9c7b7143307339be3844de4584275bac4bc002a1cdbc2547757898"),
    fresh: b256!("7f52ac593dc5c5de5e040f65148db8c081010c85db757516d9eb2c19e8903951"),
    grant_default_admin: b256!("c828bb784b6ca1d7a3a255a7e5264350ce4293acc38820a57bcc93853abea9f4"),
    grant_idempotent: b256!("76f5d7e14530b4534e18e2e3c4a3a3035da857704c314ccfc7f9445ecfe90da8"),
    grant_role: b256!("e8ec8239f7b10e736151fc068e82a2d0940a4f6ebf184bf71616d9058467570f"),
    mint_priv: b256!("749a0f706e60853de51cd87c7312c104b0783c731b39d34016be07f9c76c0c50"),
    mint_unpriv: b256!("1d5cf40eb04aafe96b4a32c9734f58a94ee0eca0ddbffbc3d6ab9f45db9cc587"),
    mint_with_memo: b256!("aea0744daa897ae140dc5fdabbd66bd520815e87c75086f1caf5bd5d8db45455"),
    pause: b256!("8fc4e227c8dcc72faebe02a2f0154ff0834d5a99cf472e15ea6e49d742c299ef"),
    permit: b256!("7c710860355d6a906d9342a724549a59f7359b2d8aff6bf8b5039562c93c71a6"),
    renounce_last_admin: b256!("143ade4c83f79a0ebc2bbc75c7d6e8a4ce7ace0235c0ffce003e5f6518276826"),
    renounce_role: b256!("4de44c01372b636686247aea8724576df6e778f2a94535a2efd71b6b81625441"),
    revoke_role: b256!("9cd346a450843658a0d04ec37a78709b1faf2a973cbdcf796b44f03643243bad"),
    set_role_admin: b256!("fd229bb98a9695f489f482515f62a4389565473c86517c76de97e7731a60c5fe"),
    transfer_from_finite: b256!("9f644119a7130cd4fabba18dae6980e4b9a48f5416819c1954e9e932e514e6e7"),
    transfer_from_infinite: b256!(
        "82e62dc5394bea0ebfe17dd63a093c52b4ceae8facf063b44ccc0597480cc49c"
    ),
    transfer_from_with_memo: b256!(
        "982762526afaf9b37c8bc0090352cb27d2150603791690d7344ea19ae7143269"
    ),
    transfer_priv: b256!("55bdd0b008a5e28bd9dee4572766a7bce75b0147fb614c9b4874963fc18ef390"),
    transfer_unpriv: b256!("dc5dfb01848c6061b25b98deee929c2bc9dd05191e1892186254aedef4445ace"),
    transfer_with_memo: b256!("8c9923a10e52e0dd795aed030a844bcff443ee66d4908caf897a525e1de4f867"),
    unpause: b256!("67f1ec70420578aafb490cdc86a5e450211342259aa79b0fb18944bffe3de1e8"),
    update_contract_uri: b256!("2678f67a192fd017125a2b1b9616a894a156018956e7bb99a15ac8bdf475a7a1"),
    update_name: b256!("a9b4b1d35935031022f5f9da53db1b75cca0f290cd0c477d88452806abfb802c"),
    update_policy: b256!("b2c704ab3f2d4cb586548ef9374a83d1727515c33d599295904056fcecd97775"),
    update_supply_cap: b256!("18b9e262e9471a0013e0600b698ef9c74bcfccefcfcad83a46251c9f8e817e27"),
    update_symbol: b256!("aad153e419c17753d3bf730d6183164458c858379a81e4eb35687b08005617ad"),
};

// Cobalt and Denim use Base Dollar instead of USD Coin, changing every snapshot.
pub const V2_ROOTS: Roots = Roots {
    approve: b256!("c53db8b6c550d1dd55943584f5e0beaaac8553368beeb3c56243498d6fb1cbe7"),
    burn: b256!("dbafa7df680e7c0f9314a08d133d92467c39e90d3000f020f6a0887f69dceaaa"),
    burn_blocked: b256!("8c0903882ce06f44f39f712095e04fe4043dee99ff9a0ea7dd4d29f59bdb92dc"),
    burn_with_memo: b256!("8e498187967c8c4a9b44731b97cff8371df4fe878b21d87c79d53663dff9a574"),
    fresh: b256!("bf580eac849e894561daeeecac9e412373430ad50b65434c0dca29025b00fdd7"),
    grant_default_admin: b256!("0b14e2c61be5bd28090aeaa21c1dcade5f8ce590daf9ed548ae41ad0f35cc8aa"),
    grant_idempotent: b256!("0899e7aa92d9ada391e535276cc089dc8f3a231511284ec623e22d00e05b4b3c"),
    grant_role: b256!("4fef96b846b5c7ea29959887578d2df0b55cfe9609f4e84c8f0d126bf40e3489"),
    mint_priv: b256!("e3ff114e985b47774ef4291604546e2ebd1f0d208b3e58dd054232767760ffaf"),
    mint_unpriv: b256!("e6764fa78f04eb3cc3f64658600a11353e6d8a7822f6219fb5f7817eb4349c28"),
    mint_with_memo: b256!("b573c425885d631f1dc025c72190dca8af773bd08ea08a1201f500efbad07dc9"),
    pause: b256!("bd750dfb76762b748ead6ec237eac189bda7ff7d2ef3e315b9c65003c5d6ed6d"),
    permit: b256!("24182d9464353e2ab9200272dd2ec1efe319e0bf29998e4d65e04a75b66ffd34"),
    renounce_last_admin: b256!("9ebc86ddc23454c7fa99cc88d8e1d1c546d11aa3740906178e3258d488c561dc"),
    renounce_role: b256!("b5e95421f5739bda693e190082faa6f91fd880356efea89fcf72793eb70714fd"),
    revoke_role: b256!("b60badc66c4ae9e16a4e3d9cd2e44af737b2d48035533c8162afbf4aa4965b80"),
    set_role_admin: b256!("e3da1c91ceb11ba3b0384052609b85c946ba9cd2832ab857ff154dad0130b1fc"),
    transfer_from_finite: b256!("2924377d5e2d504195dfd71a19563ba6a390af8fe58e2a1950aa8baed03703c5"),
    transfer_from_infinite: b256!(
        "2ad40ca237386a1e6fb2ca314b7eba660d58b8f97724c385c42c2eb9676713a7"
    ),
    transfer_from_with_memo: b256!(
        "96bcdc5001debd10e63f42a4dfe0430eb05ac44ac80390aa4b3e42f2e364577c"
    ),
    transfer_priv: b256!("0ee1464bf7b842fec4fca6802f1fb3397087a99171c3da757d8aafa27322eda1"),
    transfer_unpriv: b256!("94535be95a5043e812a723a89d80632b6455091c93049601afc5ead6b3237a65"),
    transfer_with_memo: b256!("9424567f766f42badffca4e54588a67091a583400c9bdb881bc74d9df81f6428"),
    unpause: b256!("46c5e87f7aa51dab8813d94294dfc2586f4d6ec6444f3c3180e4023297f95074"),
    update_contract_uri: b256!("dcb77fabcbb0ef4c32ccb66e79f8d9b6ff6c12215acba7fb790d6a40add7bf03"),
    update_name: b256!("b03cee01b5a69496527aab9a87371b6e32048271d1a37d9f4a85275decbf4f00"),
    update_policy: b256!("e5bbb9b1b1bda4eb1fb180508c911c51f45162554bd36bfac773ee45ad32ba02"),
    update_supply_cap: b256!("db5b9601b07844e2a2b0f65c77b923e61b4760ae12193fd18157743587190797"),
    update_symbol: b256!("b13fcaa2a3805825974cb5ccf27a7c78ac28794c3797ebbff1f0ce75bb36755a"),
};

const CURRENCY: &str = "USD";

#[derive(Clone, Copy, Debug)]
pub struct StablecoinVariant {
    pub version: StablecoinVersion,
    pub policy: PolicyVersion,
}

impl StablecoinVariant {
    fn token<'a>(
        self,
        ctx: StorageCtx<'a>,
        policy: FakePolicyAccounting,
    ) -> B20StablecoinToken<B20StablecoinStorage<'a>, FakePolicyAccounting> {
        B20StablecoinToken::with_storage_and_policy(Self::storage(ctx), policy, self.policy)
    }
}

impl TokenVariant for StablecoinVariant {
    type Storage<'a> = B20StablecoinStorage<'a>;

    fn storage(ctx: StorageCtx<'_>) -> Self::Storage<'_> {
        B20StablecoinStorage::from_address(TOKEN, ctx)
    }

    fn fresh(upgrade: BaseUpgrade, name: &str, symbol: &str) -> HashMapStorageProvider {
        let mut storage = storage_at(upgrade);
        StorageCtx::enter(&mut storage, |ctx| {
            let mut token = Self::storage(ctx);
            token
                .initialize(B20StablecoinInit {
                    name: name.into(),
                    symbol: symbol.into(),
                    supply_cap: B20_MAX_SUPPLY_CAP,
                    currency: CURRENCY.into(),
                })
                .expect("initialize stablecoin");
        });
        storage
    }

    fn resolve(self, upgrade: BaseUpgrade) -> Option<Self> {
        StablecoinVersions::from_base_upgrade(upgrade).map(|version| Self { version, ..self })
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

pub struct StablecoinSuite(pub Suite<StablecoinVariant>);

impl std::ops::Deref for StablecoinSuite {
    type Target = Suite<StablecoinVariant>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl StablecoinSuite {
    // computed reads

    pub fn golden_read_currency(&self) {
        let mut s = self.fresh();
        let out = self
            .op(
                &mut s,
                ALICE,
                FakePolicyAccounting::new(),
                IB20Stablecoin::currencyCall {}.abi_encode(),
            )
            .unwrap();
        assert_eq!(out, Bytes::from(CURRENCY.abi_encode()));
        assert_root("read_currency", s, self.roots.fresh);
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
                "transfer_with_memo",
                self.gas(
                    |t| fund(t, ALICE, u(100)),
                    ALICE,
                    FakePolicyAccounting::new(),
                    IB20::transferWithMemoCall { to: BOB, amount: u(30), memo: MEMO }.abi_encode(),
                ),
            ),
            (
                "transfer_from_with_memo",
                self.gas(
                    |t| {
                        fund(t, ALICE, u(100));
                        t.set_allowance(ALICE, BOB, u(40)).unwrap();
                    },
                    BOB,
                    FakePolicyAccounting::new(),
                    IB20::transferFromWithMemoCall {
                        from: ALICE,
                        to: BOB,
                        amount: u(30),
                        memo: MEMO,
                    }
                    .abi_encode(),
                ),
            ),
            (
                "mint_with_memo",
                self.gas(
                    |_t| {},
                    ADMIN,
                    allow0(BOB),
                    IB20::mintWithMemoCall { to: BOB, amount: u(100), memo: MEMO }.abi_encode(),
                ),
            ),
            (
                "burn_with_memo",
                self.gas(
                    |t| {
                        fund(t, ALICE, u(100));
                        give_role(t, B20TokenRole::Burn.id(), ALICE);
                    },
                    ALICE,
                    FakePolicyAccounting::new(),
                    IB20::burnWithMemoCall { amount: u(40), memo: MEMO }.abi_encode(),
                ),
            ),
            (
                "renounce_role",
                self.gas(
                    |t| give_role(t, B20TokenRole::Mint.id(), ALICE),
                    ALICE,
                    FakePolicyAccounting::new(),
                    IB20::renounceRoleCall {
                        role: B20TokenRole::Mint.id(),
                        callerConfirmation: ALICE,
                    }
                    .abi_encode(),
                ),
            ),
            (
                "renounce_last_admin",
                self.gas(
                    |t| give_role(t, B20TokenRole::DefaultAdmin.id(), ADMIN),
                    ADMIN,
                    FakePolicyAccounting::new(),
                    IB20::renounceLastAdminCall {}.abi_encode(),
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
            ("transfer_with_memo", (3, 2, 0)),
            ("transfer_from_with_memo", (4, 3, 0)),
            ("mint_with_memo", (5, 2, 0)),
            ("burn_with_memo", (4, 2, 0)),
            ("renounce_role", (1, 1, 0)),
            ("renounce_last_admin", (4, 2, 0)),
            ("permit", (3, 2, 5)),
        ];

        bless_or_assert_gas(&actual, expected);
    }

    /// `emit_memo` only pushes a `Memo` event — no SLOAD/SSTORE/KECCAK256 — so every `*WithMemo` op's
    /// storage-access footprint must exactly match its base op's. Checked as a live relationship
    /// (not just two pinned tuples that happen to agree): a future change that makes `emit_memo`
    /// storage-touching would fail this even if both `golden_gas_footprints` pins were updated
    /// consistently but incorrectly.
    pub fn golden_gas_footprint_memo_variants_add_no_storage_cost(&self) {
        let transfer = self.gas(
            |t| fund(t, ALICE, u(100)),
            ALICE,
            FakePolicyAccounting::new(),
            IB20::transferCall { to: BOB, amount: u(30) }.abi_encode(),
        );
        let transfer_with_memo = self.gas(
            |t| fund(t, ALICE, u(100)),
            ALICE,
            FakePolicyAccounting::new(),
            IB20::transferWithMemoCall { to: BOB, amount: u(30), memo: MEMO }.abi_encode(),
        );
        assert_eq!(transfer, transfer_with_memo, "transferWithMemo must cost exactly transfer");

        let mint_setup = |_t: &mut B20StablecoinStorage<'_>| {};
        let mint = self.gas(
            mint_setup,
            ADMIN,
            allow0(BOB),
            IB20::mintCall { to: BOB, amount: u(100) }.abi_encode(),
        );
        let mint_with_memo = self.gas(
            mint_setup,
            ADMIN,
            allow0(BOB),
            IB20::mintWithMemoCall { to: BOB, amount: u(100), memo: MEMO }.abi_encode(),
        );
        assert_eq!(mint, mint_with_memo, "mintWithMemo must cost exactly mint");

        let burn_setup = |t: &mut B20StablecoinStorage<'_>| {
            fund(t, ALICE, u(100));
            give_role(t, B20TokenRole::Burn.id(), ALICE);
        };
        let burn = self.gas(
            burn_setup,
            ALICE,
            FakePolicyAccounting::new(),
            IB20::burnCall { amount: u(40) }.abi_encode(),
        );
        let burn_with_memo = self.gas(
            burn_setup,
            ALICE,
            FakePolicyAccounting::new(),
            IB20::burnWithMemoCall { amount: u(40), memo: MEMO }.abi_encode(),
        );
        assert_eq!(burn, burn_with_memo, "burnWithMemo must cost exactly burn");
    }

    /// `seize_with_memo` shares `move_balance` with `transfer` — both write exactly the two balance
    /// slots and nothing else — so their SSTORE counts must match even though `seize` performs
    /// strictly more SLOADs (role + seizable + receiver-policy guards on top of the balance reads).
    /// A future change that made seize write anything beyond the balance move (e.g. an extra
    /// per-account counter) would silently escape `golden_gas_footprints`' independent pins but
    /// fail this relationship.
    pub fn golden_gas_footprint_seize_writes_no_more_than_transfer(&self) {
        let transfer = self.gas(
            |t| fund(t, ALICE, u(100)),
            ALICE,
            FakePolicyAccounting::new(),
            IB20::transferCall { to: BOB, amount: u(30) }.abi_encode(),
        );
        let seize = self.gas(
            |t| {
                fund(t, ALICE, u(100));
                give_role(t, B20TokenRole::Seize.id(), ADMIN);
                make_seizable(t);
            },
            ADMIN,
            seize_receiver_policy(BOB),
            IB20::seizeWithMemoCall { from: ALICE, to: BOB, amount: u(30), memo: MEMO }
                .abi_encode(),
        );
        assert_eq!(seize.1, transfer.1, "seize and transfer must write the same number of slots");
        assert!(
            seize.0 >= transfer.0,
            "seize must read at least as much as transfer (extra guards)"
        );
    }
}
