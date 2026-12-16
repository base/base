//! Golden tests pinning Stablecoin **V3** behavior of the B-20 precompile.
//! See `common` for storage features and how to refresh intentional changes.

use IB20Stablecoin::IB20StablecoinCalls as SC;
use alloy_primitives::{B256, U256, b256};
use alloy_sol_types::{SolCall, SolEvent};
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    B20_MAX_SUPPLY_CAP, B20PolicyType, B20StablecoinInit, B20StablecoinStorage, B20StablecoinToken,
    B20TokenRole, FakePolicyAccounting, IB20, IB20Stablecoin, PolicyVersion, Stablecoin,
    StablecoinV3, StablecoinVersion, StablecoinVersions, TokenAccounting,
};
use base_precompile_storage::{HashMapStorageProvider, StorageCtx};

mod common;
use common::{
    ADMIN, ALICE, BOB, CHAIN_ID, MEMO, POLICY_ID, POLICY_ID_2, TOKEN, allow0, anvil_owner,
    assert_token_root as assert_root, bless_or_assert_gas, fund, give_role, last_topic0,
    seize_receiver_policy, signed_permit,
    stablecoin::{StablecoinVariant, V2_ROOTS},
    storage_at,
    token::Suite,
    u,
};

const SUITE: Suite<StablecoinVariant> = Suite {
    upgrade: BaseUpgrade::Denim,
    variant: StablecoinVariant { version: StablecoinVersion::V3, policy: PolicyVersion::V3 },
    name: "Base Dollar",
    symbol: "bUSD",
    roots: V2_ROOTS,
};

token_v3!();

golden_tests!(token, SUITE);
golden_tests!(token_v2_plus, SUITE);
golden_tests!(memo, SUITE);
golden_tests!(token_v3, SUITE);
golden_tests!(stablecoin, SUITE);
golden_tests!(stablecoin_v2_plus, SUITE);
golden_tests!(SUITE;
    golden_seize_moves_balance_emits_transfer_memo_seized(ROOT_SEIZE),
);

// --- fixtures ---------------------------------------------------------------

const NAME: &str = "Base Dollar";
const SYMBOL: &str = "bUSD";
const CURRENCY: &str = "USD";
const LOGIC: StablecoinV3 = StablecoinV3;

// --- pinned storage hashes (bless with BLESS_GOLDEN=1; see module docs) --------
//
// V3 is a behavior- and layout-preserving copy of V2, so these track V2's roots — but pinned
// independently here: these goldens run `StorageFeatures::Cobalt` (inherited at Denim) while the
// V1 suite runs Legacy, so an op that triggers Cobalt dynamic tail cleanup (name/symbol/contract-URI)
// can diverge from its V1 pin. Re-blessing reflects the true Denim snapshot for each.

const ROOT_PERMIT: B256 = b256!("24182d9464353e2ab9200272dd2ec1efe319e0bf29998e4d65e04a75b66ffd34");

// --- pinned storage hashes: V2-only (bless with BLESS_GOLDEN=1) --------------
//
// `seizeWithMemo` is genuinely new at V2 (V1's default trait body rejects it), so it gets its
// own fresh pin.

const ROOT_SEIZE: B256 = b256!("9314f58649ea21b77a277a7ac8a0cd455286315bd0454fd7ec1a03ab306354d1");

// --- harness ----------------------------------------------------------------

/// Fresh provider with an initialized `Base Dollar` stablecoin at [`TOKEN`].
fn fresh() -> HashMapStorageProvider {
    let mut storage = storage_at(BaseUpgrade::Denim);
    StorageCtx::enter(&mut storage, |ctx| {
        let mut token = B20StablecoinStorage::from_address(TOKEN, ctx);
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

crate::token_golden_harness! {
    storage: B20StablecoinStorage,
    token: B20StablecoinToken,
    versions: StablecoinVersions,
    version: StablecoinVersion::V3,
    upgrade: BaseUpgrade::Denim,
    policy: PolicyVersion::V3,
}

/// The V2 EIP-712 domain separator for the token at [`TOKEN`] on [`CHAIN_ID`].
fn domain_separator(storage: &mut HashMapStorageProvider) -> B256 {
    StorageCtx::enter(storage, |ctx| {
        let token = B20StablecoinToken::with_storage_and_policy(
            B20StablecoinStorage::from_address(TOKEN, ctx),
            FakePolicyAccounting::new(),
            PolicyVersion::V3,
        );
        LOGIC.domain_separator(&token, CHAIN_ID).unwrap()
    })
}

/// Configures `from` as seizable (not authorized by `SeizeExempt`) and `to` as an authorized
/// `SeizeReceiver`, using two distinct policy ids so the two scopes are independently exercised.
fn make_seizable(token: &mut B20StablecoinStorage<'_>) {
    token.set_policy_id(B20PolicyType::SeizeExempt.id(), POLICY_ID).unwrap();
    token.set_policy_id(B20PolicyType::SeizeReceiver.id(), POLICY_ID_2).unwrap();
}

// ============================================================================
// version resolver / dispatch envelope
// ============================================================================

#[test]
fn resolver_activates_v3_from_denim() {
    assert_eq!(
        StablecoinVersions::from_base_upgrade(BaseUpgrade::Denim),
        Some(StablecoinVersion::V3)
    );
}

// ============================================================================
// permit (behavior-preserving: V1 roots reused)
// ============================================================================

#[test]
fn golden_permit_sets_allowance_and_increments_nonce() {
    let mut s = fresh();
    let owner = anvil_owner();
    let domain = domain_separator(&mut s);
    let call = signed_permit(domain, U256::ZERO, owner, BOB, u(500), U256::MAX);
    s.set_timestamp(U256::ZERO);
    let out = op(&mut s, owner, FakePolicyAccounting::new(), call.abi_encode()).unwrap();

    assert!(out.is_empty());
    read(&mut s, |t| {
        assert_eq!(t.allowance(owner, BOB).unwrap(), u(500));
        assert_eq!(t.nonce(owner).unwrap(), U256::ONE);
    });
    assert_eq!(last_topic0(&s), IB20::Approval::SIGNATURE_HASH);
    assert_root("permit", s, ROOT_PERMIT);
}

// ============================================================================
// gas: storage-access footprint per op
// ============================================================================
//
// `gas_deducted` is 0 under the test gas schedule, so we pin the deterministic,
// schedule-independent signal instead: the SLOAD / SSTORE / KECCAK256 op counts a
// call performs. These are the storage-access footprint that drives real gas, so a
// change here (e.g. an extra SLOAD in V2) is caught even when bytes/state/events match.

#[test]
fn golden_gas_footprints() {
    let actual: Vec<(&str, (u64, u64, u64))> = vec![
        (
            "transfer",
            gas(
                |t| fund(t, ALICE, u(100)),
                ALICE,
                FakePolicyAccounting::new(),
                IB20::transferCall { to: BOB, amount: u(30) }.abi_encode(),
            ),
        ),
        (
            "transfer_from",
            gas(
                |t| {
                    fund(t, ALICE, u(100));
                    t.set_allowance(ALICE, BOB, u(40)).unwrap();
                },
                BOB,
                FakePolicyAccounting::new(),
                IB20::transferFromCall { from: ALICE, to: BOB, amount: u(30) }.abi_encode(),
            ),
        ),
        (
            "approve",
            gas(
                |_t| {},
                ALICE,
                FakePolicyAccounting::new(),
                IB20::approveCall { spender: BOB, amount: u(50) }.abi_encode(),
            ),
        ),
        (
            "mint",
            gas(
                |_t| {},
                ADMIN,
                allow0(BOB),
                IB20::mintCall { to: BOB, amount: u(100) }.abi_encode(),
            ),
        ),
        (
            "burn",
            gas(
                |t| {
                    fund(t, ALICE, u(100));
                    give_role(t, B20TokenRole::Burn.id(), ALICE);
                },
                ALICE,
                FakePolicyAccounting::new(),
                IB20::burnCall { amount: u(40) }.abi_encode(),
            ),
        ),
        (
            "burn_blocked",
            gas(
                |t| {
                    fund(t, ALICE, u(100));
                    t.set_policy_id(B20PolicyType::TransferSender.id(), POLICY_ID).unwrap();
                },
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::burnBlockedCall { from: ALICE, amount: u(40) }.abi_encode(),
            ),
        ),
        (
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
        ),
        (
            "pause",
            gas(
                |_t| {},
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::pauseCall { features: vec![IB20::PausableFeature::MINT] }.abi_encode(),
            ),
        ),
        (
            "unpause",
            gas(
                |_t| {},
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::unpauseCall { features: vec![IB20::PausableFeature::MINT] }.abi_encode(),
            ),
        ),
        (
            "update_supply_cap",
            gas(
                |_t| {},
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::updateSupplyCapCall { newSupplyCap: u(1_000) }.abi_encode(),
            ),
        ),
        (
            "update_name",
            gas(
                |_t| {},
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::updateNameCall { newName: "New Name".into() }.abi_encode(),
            ),
        ),
        (
            "update_symbol",
            gas(
                |_t| {},
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::updateSymbolCall { newSymbol: "USDX".into() }.abi_encode(),
            ),
        ),
        (
            "update_contract_uri",
            gas(
                |_t| {},
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::updateContractURICall { newURI: "ipfs://x".into() }.abi_encode(),
            ),
        ),
        (
            "grant_role",
            gas(
                |_t| {},
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::grantRoleCall { role: B20TokenRole::Mint.id(), account: ALICE }.abi_encode(),
            ),
        ),
        (
            "revoke_role",
            gas(
                |t| give_role(t, B20TokenRole::Mint.id(), ALICE),
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::revokeRoleCall { role: B20TokenRole::Mint.id(), account: ALICE }.abi_encode(),
            ),
        ),
        (
            "set_role_admin",
            gas(
                |_t| {},
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::setRoleAdminCall {
                    role: B20TokenRole::Mint.id(),
                    newAdminRole: B20TokenRole::Metadata.id(),
                }
                .abi_encode(),
            ),
        ),
        (
            "update_policy",
            gas(
                |_t| {},
                ADMIN,
                {
                    let mut p = FakePolicyAccounting::new();
                    p.create_existing_policy(7);
                    p
                },
                IB20::updatePolicyCall {
                    policyScope: B20PolicyType::TransferSender.id(),
                    newPolicyId: 7,
                }
                .abi_encode(),
            ),
        ),
        (
            "transfer_with_memo",
            gas(
                |t| fund(t, ALICE, u(100)),
                ALICE,
                FakePolicyAccounting::new(),
                IB20::transferWithMemoCall { to: BOB, amount: u(30), memo: MEMO }.abi_encode(),
            ),
        ),
        (
            "transfer_from_with_memo",
            gas(
                |t| {
                    fund(t, ALICE, u(100));
                    t.set_allowance(ALICE, BOB, u(40)).unwrap();
                },
                BOB,
                FakePolicyAccounting::new(),
                IB20::transferFromWithMemoCall { from: ALICE, to: BOB, amount: u(30), memo: MEMO }
                    .abi_encode(),
            ),
        ),
        (
            "mint_with_memo",
            gas(
                |_t| {},
                ADMIN,
                allow0(BOB),
                IB20::mintWithMemoCall { to: BOB, amount: u(100), memo: MEMO }.abi_encode(),
            ),
        ),
        (
            "burn_with_memo",
            gas(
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
            gas(
                |t| give_role(t, B20TokenRole::Mint.id(), ALICE),
                ALICE,
                FakePolicyAccounting::new(),
                IB20::renounceRoleCall { role: B20TokenRole::Mint.id(), callerConfirmation: ALICE }
                    .abi_encode(),
            ),
        ),
        (
            "renounce_last_admin",
            gas(
                |t| give_role(t, B20TokenRole::DefaultAdmin.id(), ADMIN),
                ADMIN,
                FakePolicyAccounting::new(),
                IB20::renounceLastAdminCall {}.abi_encode(),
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
    ];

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
#[test]
fn golden_gas_footprint_memo_variants_add_no_storage_cost() {
    let transfer = gas(
        |t| fund(t, ALICE, u(100)),
        ALICE,
        FakePolicyAccounting::new(),
        IB20::transferCall { to: BOB, amount: u(30) }.abi_encode(),
    );
    let transfer_with_memo = gas(
        |t| fund(t, ALICE, u(100)),
        ALICE,
        FakePolicyAccounting::new(),
        IB20::transferWithMemoCall { to: BOB, amount: u(30), memo: MEMO }.abi_encode(),
    );
    assert_eq!(transfer, transfer_with_memo, "transferWithMemo must cost exactly transfer");

    let mint_setup = |_t: &mut B20StablecoinStorage<'_>| {};
    let mint = gas(
        mint_setup,
        ADMIN,
        allow0(BOB),
        IB20::mintCall { to: BOB, amount: u(100) }.abi_encode(),
    );
    let mint_with_memo = gas(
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
    let burn = gas(
        burn_setup,
        ALICE,
        FakePolicyAccounting::new(),
        IB20::burnCall { amount: u(40) }.abi_encode(),
    );
    let burn_with_memo = gas(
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
#[test]
fn golden_gas_footprint_seize_writes_no_more_than_transfer() {
    let transfer = gas(
        |t| fund(t, ALICE, u(100)),
        ALICE,
        FakePolicyAccounting::new(),
        IB20::transferCall { to: BOB, amount: u(30) }.abi_encode(),
    );
    let seize = gas(
        |t| {
            fund(t, ALICE, u(100));
            give_role(t, B20TokenRole::Seize.id(), ADMIN);
            make_seizable(t);
        },
        ADMIN,
        seize_receiver_policy(BOB),
        IB20::seizeWithMemoCall { from: ALICE, to: BOB, amount: u(30), memo: MEMO }.abi_encode(),
    );
    assert_eq!(seize.1, transfer.1, "seize and transfer must write the same number of slots");
    assert!(seize.0 >= transfer.0, "seize must read at least as much as transfer (extra guards)");
}

const _: fn(SC) = |ext| match ext {
    SC::currency(_) => common::covered(&[golden_read_currency]),
};
