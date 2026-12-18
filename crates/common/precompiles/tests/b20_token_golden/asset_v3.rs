//! Golden tests pinning Asset **V3** behavior of the B-20 precompile.
//! See the crate docs for storage features and how to refresh intentional changes.

use IB20Asset::IB20AssetCalls as SC;
use alloy_primitives::{B256, Bytes, U256, b256};
use alloy_sol_types::{SolCall, SolEvent, SolValue};
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    Asset, AssetAccounting, AssetV3, AssetVersion, AssetVersions, B20_MAX_SUPPLY_CAP, B20AssetInit,
    B20AssetStorage, B20AssetToken, B20PolicyType, B20TokenRole, ERC165_INTERFACE_ID,
    ERC8056_INTERFACE_IDS, FakePolicyAccounting, IB20, IB20Asset, PolicyVersion, TokenAccounting,
};
use base_precompile_storage::{BasePrecompileError, HashMapStorageProvider, StorageCtx};

use crate::{
    asset::{AssetVariant, operator_role, warp},
    common::{
        ADMIN, ALICE, BOB, CAROL, CHAIN_ID, MEMO, POLICY_ID, POLICY_ID_2, TOKEN, allow0,
        anvil_owner, assert_token_root as assert_root, bless_or_assert_gas, fund, give_role,
        seize_receiver_policy, signed_permit, storage_at, u,
    },
    token::{Roots, Suite},
};

/// Asset V3 storage roots at Denim. After an intentional change, refresh them with
/// `BLESS_GOLDEN=1 cargo test -p base-common-precompiles --features test-utils --test
/// b20_token_golden asset_v3 -- --nocapture` and review the printed `GOLDEN_ROOT` values.
const ROOTS: Roots = Roots {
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

const SUITE: Suite<AssetVariant> = Suite {
    upgrade: BaseUpgrade::Denim,
    variant: AssetVariant,
    name: "Base Asset",
    symbol: "bASSET",
    roots: ROOTS,
};

crate::coverage::token_v3!();

#[test]
fn golden_read_operator_role_and_wad() {
    SUITE.golden_read_operator_role_and_wad();
}

#[test]
fn golden_fresh_multiplier_slot_is_physical_zero() {
    SUITE.golden_fresh_multiplier_slot_is_physical_zero();
}

#[test]
fn golden_update_multiplier_reverts_zero() {
    SUITE.golden_update_multiplier_reverts_zero();
}

#[test]
fn golden_batch_mint_reverts_length_mismatch() {
    SUITE.golden_batch_mint_reverts_length_mismatch();
}

#[test]
fn golden_batch_mint_reverts_empty() {
    SUITE.golden_batch_mint_reverts_empty();
}

#[test]
fn golden_batch_mint_reverts_when_paused() {
    SUITE.golden_batch_mint_reverts_when_paused();
}

#[test]
fn golden_batch_mint_unprivileged_requires_role() {
    SUITE.golden_batch_mint_unprivileged_requires_role();
}

#[test]
fn golden_update_extra_metadata_reverts_empty_key() {
    SUITE.golden_update_extra_metadata_reverts_empty_key();
}

#[test]
fn golden_update_extra_metadata_unprivileged_requires_role() {
    SUITE.golden_update_extra_metadata_unprivileged_requires_role();
}
#[test]
fn golden_read_multiplier_and_scaled_balances() {
    SUITE.golden_read_multiplier_and_scaled_balances(ROOT_MULTIPLIER_SCALED);
}

#[test]
fn golden_read_is_announcement_id_used() {
    SUITE.golden_read_is_announcement_id_used(ROOT_ANNOUNCE_ID_USED);
}

#[test]
fn golden_read_extra_metadata() {
    SUITE.golden_read_extra_metadata(ROOT_EXTRA_METADATA_READ);
}

#[test]
fn golden_batch_mint() {
    SUITE.golden_batch_mint(ROOT_BATCH_MINT);
}

#[test]
fn golden_update_extra_metadata_set() {
    SUITE.golden_update_extra_metadata_set(ROOT_METADATA_SET);
}
#[test]
fn golden_transfer_privileged() {
    SUITE.golden_transfer_privileged();
}

#[test]
fn golden_transfer_unprivileged_allowed() {
    SUITE.golden_transfer_unprivileged_allowed();
}

#[test]
fn golden_transfer_unprivileged_blocked_sender_reverts() {
    SUITE.golden_transfer_unprivileged_blocked_sender_reverts();
}

#[test]
fn golden_transfer_reverts_zero_receiver() {
    SUITE.golden_transfer_reverts_zero_receiver();
}

#[test]
fn golden_transfer_reverts_insufficient_balance() {
    SUITE.golden_transfer_reverts_insufficient_balance();
}

#[test]
fn golden_transfer_reverts_when_paused() {
    SUITE.golden_transfer_reverts_when_paused();
}

#[test]
fn golden_transfer_from_finite_allowance_decrements() {
    SUITE.golden_transfer_from_finite_allowance_decrements();
}

#[test]
fn golden_transfer_from_infinite_allowance_not_decremented() {
    SUITE.golden_transfer_from_infinite_allowance_not_decremented();
}

#[test]
fn golden_transfer_from_reverts_insufficient_allowance() {
    SUITE.golden_transfer_from_reverts_insufficient_allowance();
}

#[test]
fn golden_transfer_from_unprivileged_enforces_executor_policy() {
    SUITE.golden_transfer_from_unprivileged_enforces_executor_policy();
}

#[test]
fn golden_approve_sets_allowance_and_emits() {
    SUITE.golden_approve_sets_allowance_and_emits();
}

#[test]
fn golden_approve_reverts_zero_spender() {
    SUITE.golden_approve_reverts_zero_spender();
}

#[test]
fn golden_mint_privileged_still_enforces_receiver_policy() {
    SUITE.golden_mint_privileged_still_enforces_receiver_policy();
}

#[test]
fn golden_mint_unprivileged_requires_role_and_policy() {
    SUITE.golden_mint_unprivileged_requires_role_and_policy();
}

#[test]
fn golden_mint_reverts_over_supply_cap() {
    SUITE.golden_mint_reverts_over_supply_cap();
}

#[test]
fn golden_burn_requires_role_then_reduces_supply() {
    SUITE.golden_burn_requires_role_then_reduces_supply();
}

#[test]
fn golden_burn_blocked_destroys_from_blocked_account() {
    SUITE.golden_burn_blocked_destroys_from_blocked_account();
}

#[test]
fn golden_burn_blocked_reverts_when_not_blocked() {
    SUITE.golden_burn_blocked_reverts_when_not_blocked();
}

#[test]
fn golden_pause_sets_feature_bit() {
    SUITE.golden_pause_sets_feature_bit();
}

#[test]
fn golden_unpause_clears_feature_bit() {
    SUITE.golden_unpause_clears_feature_bit();
}

#[test]
fn golden_pause_reverts_empty_feature_set() {
    SUITE.golden_pause_reverts_empty_feature_set();
}

#[test]
fn golden_pause_unprivileged_requires_role() {
    SUITE.golden_pause_unprivileged_requires_role();
}

#[test]
fn golden_update_supply_cap() {
    SUITE.golden_update_supply_cap();
}

#[test]
fn golden_update_supply_cap_reverts_below_supply() {
    SUITE.golden_update_supply_cap_reverts_below_supply();
}

#[test]
fn golden_update_name_emits_name_and_domain_changed() {
    SUITE.golden_update_name_emits_name_and_domain_changed();
}

#[test]
fn golden_update_symbol() {
    SUITE.golden_update_symbol();
}

#[test]
fn golden_update_contract_uri() {
    SUITE.golden_update_contract_uri();
}

#[test]
fn golden_grant_role() {
    SUITE.golden_grant_role();
}

#[test]
fn golden_revoke_role() {
    SUITE.golden_revoke_role();
}

#[test]
fn golden_revoke_last_admin_rejected() {
    SUITE.golden_revoke_last_admin_rejected();
}

#[test]
fn golden_renounce_role() {
    SUITE.golden_renounce_role();
}

#[test]
fn golden_renounce_role_bad_confirmation() {
    SUITE.golden_renounce_role_bad_confirmation();
}

#[test]
fn golden_renounce_last_admin() {
    SUITE.golden_renounce_last_admin();
}

#[test]
fn golden_renounce_last_admin_reverts_when_not_sole() {
    SUITE.golden_renounce_last_admin_reverts_when_not_sole();
}

#[test]
fn golden_set_role_admin() {
    SUITE.golden_set_role_admin();
}

#[test]
fn golden_update_policy() {
    SUITE.golden_update_policy();
}

#[test]
fn golden_update_policy_reverts_missing_policy() {
    SUITE.golden_update_policy_reverts_missing_policy();
}

#[test]
fn golden_permit_sets_allowance_and_increments_nonce() {
    SUITE.golden_permit_sets_allowance_and_increments_nonce();
}

#[test]
fn golden_permit_reverts_when_expired() {
    SUITE.golden_permit_reverts_when_expired();
}

#[test]
fn golden_read_policy_id_and_unsupported_scope() {
    SUITE.golden_read_policy_id_and_unsupported_scope();
}

#[test]
fn golden_read_domain_separator() {
    SUITE.golden_read_domain_separator();
}

#[test]
fn golden_read_eip712_domain() {
    SUITE.golden_read_eip712_domain();
}

#[test]
fn golden_read_metadata_and_supply() {
    SUITE.golden_read_metadata_and_supply();
}

#[test]
fn golden_read_role_and_policy_constants() {
    SUITE.golden_read_role_and_policy_constants();
}

#[test]
fn dispatch_rejects_nonzero_value() {
    SUITE.dispatch_rejects_nonzero_value();
}

#[test]
fn dispatch_reverts_when_uninitialized() {
    SUITE.dispatch_reverts_when_uninitialized();
}

#[test]
fn golden_dispatch_no_observer_wrapper_reverts_uninitialized() {
    SUITE.golden_dispatch_no_observer_wrapper_reverts_uninitialized();
}

#[test]
fn golden_transfer_reverts_zero_sender() {
    SUITE.golden_transfer_reverts_zero_sender();
}

#[test]
fn golden_transfer_from_reverts_zero_receiver() {
    SUITE.golden_transfer_from_reverts_zero_receiver();
}

#[test]
fn golden_transfer_from_reverts_zero_sender() {
    SUITE.golden_transfer_from_reverts_zero_sender();
}

#[test]
fn golden_approve_reverts_zero_approver() {
    SUITE.golden_approve_reverts_zero_approver();
}

#[test]
fn golden_mint_reverts_zero_receiver() {
    SUITE.golden_mint_reverts_zero_receiver();
}

#[test]
fn golden_burn_reverts_insufficient_balance() {
    SUITE.golden_burn_reverts_insufficient_balance();
}

#[test]
fn golden_burn_blocked_unprivileged_requires_role() {
    SUITE.golden_burn_blocked_unprivileged_requires_role();
}

#[test]
fn golden_unpause_reverts_empty_feature_set() {
    SUITE.golden_unpause_reverts_empty_feature_set();
}

#[test]
fn golden_unpause_unprivileged_requires_role() {
    SUITE.golden_unpause_unprivileged_requires_role();
}

#[test]
fn golden_update_supply_cap_unprivileged_requires_role() {
    SUITE.golden_update_supply_cap_unprivileged_requires_role();
}

#[test]
fn golden_update_name_unprivileged_requires_role() {
    SUITE.golden_update_name_unprivileged_requires_role();
}

#[test]
fn golden_update_symbol_unprivileged_requires_role() {
    SUITE.golden_update_symbol_unprivileged_requires_role();
}

#[test]
fn golden_update_contract_uri_unprivileged_requires_role() {
    SUITE.golden_update_contract_uri_unprivileged_requires_role();
}

#[test]
fn golden_update_policy_unprivileged_requires_role() {
    SUITE.golden_update_policy_unprivileged_requires_role();
}

#[test]
fn golden_grant_role_unprivileged_no_admin_reverts() {
    SUITE.golden_grant_role_unprivileged_no_admin_reverts();
}

#[test]
fn golden_grant_role_unprivileged_non_admin_caller_reverts() {
    SUITE.golden_grant_role_unprivileged_non_admin_caller_reverts();
}

#[test]
fn golden_revoke_role_unprivileged_non_admin_caller_reverts() {
    SUITE.golden_revoke_role_unprivileged_non_admin_caller_reverts();
}

#[test]
fn golden_set_role_admin_unprivileged_non_admin_caller_reverts() {
    SUITE.golden_set_role_admin_unprivileged_non_admin_caller_reverts();
}

#[test]
fn golden_renounce_role_reverts_last_admin() {
    SUITE.golden_renounce_role_reverts_last_admin();
}

#[test]
fn golden_grant_default_admin_bumps_member_count() {
    SUITE.golden_grant_default_admin_bumps_member_count();
}

#[test]
fn golden_grant_role_idempotent_when_already_held() {
    SUITE.golden_grant_role_idempotent_when_already_held();
}

#[test]
fn golden_revoke_role_noop_when_not_held() {
    SUITE.golden_revoke_role_noop_when_not_held();
}
#[test]
fn golden_seize_reverts_zero_from() {
    SUITE.golden_seize_reverts_zero_from();
}

#[test]
fn golden_permit_charges_recovery_gas() {
    SUITE.golden_permit_charges_recovery_gas();
}
#[test]
fn golden_seize_moves_balance_emits_transfer_memo_seized() {
    SUITE.golden_seize_moves_balance_emits_transfer_memo_seized(ROOT_SEIZE);
}

#[test]
fn golden_update_extra_metadata_remove() {
    SUITE.golden_update_extra_metadata_remove(ROOT_METADATA_REMOVE);
}
#[test]
fn golden_seize_reverts_missing_role() {
    SUITE.golden_seize_reverts_missing_role();
}

#[test]
fn golden_seize_reverts_zero_receiver() {
    SUITE.golden_seize_reverts_zero_receiver();
}

#[test]
fn golden_seize_reverts_account_not_seizable() {
    SUITE.golden_seize_reverts_account_not_seizable();
}

#[test]
fn golden_seize_reverts_insufficient_balance() {
    SUITE.golden_seize_reverts_insufficient_balance();
}

#[test]
fn golden_seize_reverts_when_paused() {
    SUITE.golden_seize_reverts_when_paused();
}

#[test]
fn golden_seize_enforces_receiver_policy() {
    SUITE.golden_seize_enforces_receiver_policy();
}

#[test]
fn golden_seize_privileged_still_enforces_role_and_seizable() {
    SUITE.golden_seize_privileged_still_enforces_role_and_seizable();
}

#[test]
fn golden_read_seize_role_and_policy_constants() {
    SUITE.golden_read_seize_role_and_policy_constants();
}

#[test]
fn golden_read_is_paused_and_paused_features_includes_seize() {
    SUITE.golden_read_is_paused_and_paused_features_includes_seize();
}

#[test]
fn golden_transfer_unprivileged_zero_receiver_storage_access() {
    SUITE.golden_transfer_unprivileged_zero_receiver_storage_access();
}
#[test]
fn golden_transfer_with_memo_emits_transfer_then_memo() {
    SUITE.golden_transfer_with_memo_emits_transfer_then_memo();
}

#[test]
fn golden_transfer_from_with_memo() {
    SUITE.golden_transfer_from_with_memo();
}

#[test]
fn golden_mint_with_memo() {
    SUITE.golden_mint_with_memo();
}

#[test]
fn golden_burn_with_memo() {
    SUITE.golden_burn_with_memo();
}
#[test]
fn golden_transfer_unprivileged_enforces_executor_policy() {
    SUITE.golden_transfer_unprivileged_enforces_executor_policy();
}

#[test]
fn golden_transfer_reverts_token_receiver() {
    SUITE.golden_transfer_reverts_token_receiver();
}

#[test]
fn golden_transfer_with_memo_unprivileged_enforces_executor_policy() {
    SUITE.golden_transfer_with_memo_unprivileged_enforces_executor_policy();
}

#[test]
fn golden_transfer_from_self_unprivileged_enforces_executor_policy() {
    SUITE.golden_transfer_from_self_unprivileged_enforces_executor_policy();
}

#[test]
fn golden_transfer_from_with_memo_self_unprivileged_enforces_executor_policy() {
    SUITE.golden_transfer_from_with_memo_self_unprivileged_enforces_executor_policy();
}

#[test]
fn golden_transfer_from_reverts_token_receiver_before_sender_validation() {
    SUITE.golden_transfer_from_reverts_token_receiver_before_sender_validation();
}

#[test]
fn golden_mint_reverts_token_receiver() {
    SUITE.golden_mint_reverts_token_receiver();
}

#[test]
fn golden_seize_reverts_token_receiver_before_sender_validation() {
    SUITE.golden_seize_reverts_token_receiver_before_sender_validation();
}

#[test]
fn golden_seize_recovers_a_balance_from_token_source() {
    SUITE.golden_seize_recovers_a_balance_from_token_source();
}

// --- fixtures ---------------------------------------------------------------

const NAME: &str = "Base Asset";
const SYMBOL: &str = "bASSET";
const DECIMALS: u8 = 6;
const LOGIC: AssetV3 = AssetV3;

// --- pinned storage hashes (bless with BLESS_GOLDEN=1; see module docs) --------
//
// V3 is a behavior- and layout-preserving copy of V2, so these track V2's roots — but pinned
// independently here: these goldens run `StorageFeatures::Cobalt` (inherited at Denim) while the
// V1 suite runs Legacy, so an op that triggers Cobalt dynamic tail cleanup can diverge from its
// V1 pin. Re-blessing reflects the true Denim snapshot for each.

const ROOT_MULTIPLIER_SCALED: B256 =
    b256!("686201a1ea687d57677c2b0bbf82da29be8e43b7028935651294f77cbd4e32e2");
const ROOT_ANNOUNCE_ID_USED: B256 =
    b256!("37d104dac2c6bafec2e0eb2ad0c48e463dfae4d239102367249be33c55446cdb");
const ROOT_EXTRA_METADATA_READ: B256 =
    b256!("a7235b360a5c2cf33b1706c9c37c25aff8cf029b6072335922e9bda7616c632f");
const ROOT_BATCH_MINT: B256 =
    b256!("f3c6787115aee5f808fae895bc4a6f1eb895a476e273de0e4e2e35de70bc84e8");
const ROOT_METADATA_SET: B256 =
    b256!("eb23e81c02299fc34cf9471b38d9f606e59fcf6dd6d0aff446b9f831e90eba8a");
const ROOT_METADATA_REMOVE: B256 =
    b256!("28c8bef2b1b23198ab03bef1cae027031f9e993be2630f16218f0cf8a73422eb");

// --- pinned storage hashes: V2-only (bless with BLESS_GOLDEN=1) --------------
//
// Genuinely new at V2, or diverging from V1's pinned behavior (updateMultiplier's event changed;
// announce's inner updateMultiplier call therefore emits a different event too).

const ROOT_UPDATE_MULTIPLIER_V2: B256 =
    b256!("fedb235aa7953b3224856747a42ef936f814559763791f14126249a05f5f9a6b");
const ROOT_UPDATE_MULTIPLIER_CLEARS_PENDING: B256 =
    b256!("1bcd7dd7a84d36e144d3f9a4547acda2eb80f6622ed7eec9a8cd6ad3a021f0ba");
const ROOT_UPDATE_UI_MULTIPLIER: B256 =
    b256!("45900c3ea027f3f8b2943b15ce566961186a69b2b0ce8b0f4a1578cad75f6ee9");
const ROOT_UPDATE_UI_MULTIPLIER_FOLDS_MATURED: B256 =
    b256!("a0942971f4c3b38bd0d2ebd19730bda7585f517774ffaf8d7c5ba21c5cf63475");
const ROOT_CANCEL_UI_MULTIPLIER_UPDATE: B256 =
    b256!("7473a102f829e2eeea1b73c3458a4b88422d022a8faea4189ac91cb20793a81c");
const ROOT_SEIZE: B256 = b256!("1aba53dba437cfde3f7938c1d4c02cce8c3df5b629dfa49637edaac20e052a6a");
const ROOT_ANNOUNCE_V2: B256 =
    b256!("5b3ea1fe17f441ce9e5d82f0764ce177f818fad8118cd1358fe74cbfafcde5e1");

// --- harness ----------------------------------------------------------------

/// Fresh provider with an initialized `Base Asset` at [`TOKEN`], matching the factory
/// bootstrap: the multiplier slot is left physically zero and the getter normalizes it to WAD.
fn fresh() -> HashMapStorageProvider {
    let mut storage = storage_at(BaseUpgrade::Denim);
    StorageCtx::enter(&mut storage, |ctx| {
        let mut token = B20AssetStorage::from_address(TOKEN, ctx);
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

crate::token_golden_harness! {
    storage: B20AssetStorage,
    token: B20AssetToken,
    versions: AssetVersions,
    version: AssetVersion::V3,
    upgrade: BaseUpgrade::Denim,
    policy: PolicyVersion::V3,
}

/// The V2 EIP-712 domain separator for the token at [`TOKEN`] on [`CHAIN_ID`].
fn domain_separator(storage: &mut HashMapStorageProvider) -> B256 {
    StorageCtx::enter(storage, |ctx| {
        let token = B20AssetToken::with_storage_and_policy(
            B20AssetStorage::from_address(TOKEN, ctx),
            FakePolicyAccounting::new(),
            PolicyVersion::V3,
        );
        LOGIC.domain_separator(&token, CHAIN_ID).unwrap()
    })
}

/// Configures `from` as seizable (not authorized by `SeizeExempt`) and `to` as an authorized
/// `SeizeReceiver`, using two distinct policy ids so the two scopes are independently exercised.
fn make_seizable(token: &mut B20AssetStorage<'_>) {
    token.set_policy_id(B20PolicyType::SeizeExempt.id(), POLICY_ID).unwrap();
    token.set_policy_id(B20PolicyType::SeizeReceiver.id(), POLICY_ID_2).unwrap();
}

// ============================================================================
// version resolver / dispatch envelope
// ============================================================================

#[test]
fn resolver_resolves_v3_from_denim() {
    assert_eq!(AssetVersions::from_base_upgrade(BaseUpgrade::Denim), Some(AssetVersion::V3));
}

// ============================================================================
// batchMint / updateExtraMetadata (behavior-preserving: V1 roots reused)
// ============================================================================

#[test]
fn golden_batch_mint_reverts_token_recipient() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, B20TokenRole::Mint.id(), ALICE));
    let mut policy = FakePolicyAccounting::new();
    policy.allow(0, BOB);
    let err = op(
        &mut s,
        ALICE,
        policy,
        IB20Asset::batchMintCall { recipients: vec![BOB, TOKEN], amounts: vec![u(1), u(1)] }
            .abi_encode(),
    )
    .unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IB20::InvalidReceiver { receiver: TOKEN }));
}

// ============================================================================
// updateMultiplier (V2 semantics: emits UIMultiplierUpdated; clears a live pending)
// ============================================================================

#[test]
fn golden_update_multiplier_emits_ui_multiplier_updated() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    warp(&mut s, U256::ZERO);
    let out = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateMultiplierCall { newMultiplier: B20AssetStorage::WAD * u(2) }.abi_encode(),
    )
    .unwrap();
    assert!(out.is_empty());
    read(&mut s, |t| assert_eq!(t.multiplier().unwrap(), B20AssetStorage::WAD * u(2)));
    assert_eq!(
        *s.get_events(TOKEN).last().unwrap(),
        IB20Asset::UIMultiplierUpdated {
            oldMultiplier: B20AssetStorage::WAD,
            newMultiplier: B20AssetStorage::WAD * u(2),
            effectiveAtTimestamp: U256::ZERO,
        }
        .encode_log_data()
    );
    assert_root("update_multiplier_v2", s, ROOT_UPDATE_MULTIPLIER_V2);
}

#[test]
fn golden_update_multiplier_unprivileged_requires_role() {
    let mut s = fresh();
    let err = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateMultiplierCall { newMultiplier: B20AssetStorage::WAD }.abi_encode(),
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

#[test]
fn golden_update_multiplier_clears_live_pending_and_emits_cancellation() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    warp(&mut s, u(1));
    op(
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

    let out = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateMultiplierCall { newMultiplier: B20AssetStorage::WAD * u(5) }.abi_encode(),
    )
    .unwrap();

    assert!(out.is_empty());
    read(&mut s, |t| {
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
        IB20Asset::MultiplierUpdated { multiplier: B20AssetStorage::WAD * u(5) }.encode_log_data()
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
    assert_root("update_multiplier_clears_pending", s, ROOT_UPDATE_MULTIPLIER_CLEARS_PENDING);
}

// ============================================================================
// updateUIMultiplier / cancelUIMultiplierUpdate / lazy multiplier reads (new at V2)
// ============================================================================

#[test]
fn golden_update_ui_multiplier_schedules_pending() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    warp(&mut s, u(1));
    let target = B20AssetStorage::WAD * u(3);
    let effective_at = u(1_000);

    let out = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateUIMultiplierCall { newMultiplier: target, effectiveAt: effective_at }
            .abi_encode(),
    )
    .unwrap();

    assert!(out.is_empty());
    read(&mut s, |t| {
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
    assert_root("update_ui_multiplier", s, ROOT_UPDATE_UI_MULTIPLIER);
}

#[test]
fn golden_multiplier_lazily_flips_at_maturity() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    warp(&mut s, u(1));
    let target = B20AssetStorage::WAD * u(3);
    let effective_at = u(1_000);
    op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateUIMultiplierCall { newMultiplier: target, effectiveAt: effective_at }
            .abi_encode(),
    )
    .unwrap();

    warp(&mut s, u(999));
    let before =
        op(&mut s, ALICE, FakePolicyAccounting::new(), IB20Asset::multiplierCall {}.abi_encode())
            .unwrap();
    assert_eq!(before, Bytes::from(B20AssetStorage::WAD.abi_encode()));

    warp(&mut s, effective_at);
    let after =
        op(&mut s, ALICE, FakePolicyAccounting::new(), IB20Asset::multiplierCall {}.abi_encode())
            .unwrap();
    assert_eq!(after, Bytes::from(target.abi_encode()));

    let ui_alias =
        op(&mut s, ALICE, FakePolicyAccounting::new(), IB20Asset::uiMultiplierCall {}.abi_encode())
            .unwrap();
    assert_eq!(ui_alias, after);
}

#[test]
fn golden_new_ui_multiplier_and_effective_at_reads() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    warp(&mut s, u(1));

    let no_pending = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::newUIMultiplierCall {}.abi_encode(),
    )
    .unwrap();
    assert_eq!(no_pending, Bytes::from(B20AssetStorage::WAD.abi_encode()));
    let no_effective_at =
        op(&mut s, ALICE, FakePolicyAccounting::new(), IB20Asset::effectiveAtCall {}.abi_encode())
            .unwrap();
    assert_eq!(no_effective_at, Bytes::from(U256::ZERO.abi_encode()));

    let target = B20AssetStorage::WAD * u(3);
    let effective_at = u(1_000);
    op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateUIMultiplierCall { newMultiplier: target, effectiveAt: effective_at }
            .abi_encode(),
    )
    .unwrap();

    let pending = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::newUIMultiplierCall {}.abi_encode(),
    )
    .unwrap();
    assert_eq!(pending, Bytes::from(target.abi_encode()));
    let effective_at_read =
        op(&mut s, ALICE, FakePolicyAccounting::new(), IB20Asset::effectiveAtCall {}.abi_encode())
            .unwrap();
    assert_eq!(effective_at_read, Bytes::from(effective_at.abi_encode()));

    warp(&mut s, effective_at);
    let matured = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::newUIMultiplierCall {}.abi_encode(),
    )
    .unwrap();
    assert_eq!(matured, Bytes::from(target.abi_encode()));
}

#[test]
fn golden_balance_of_ui_and_total_supply_ui_scale_by_effective_multiplier() {
    let mut s = fresh();
    seed(&mut s, |t| {
        fund(t, ALICE, u(100));
        give_role(t, operator_role(), ADMIN);
    });
    warp(&mut s, u(1));
    op(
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

    let pre_maturity = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::balanceOfUICall { account: ALICE }.abi_encode(),
    )
    .unwrap();
    assert_eq!(pre_maturity, Bytes::from(u(100).abi_encode()));

    warp(&mut s, u(1_000));
    let post_maturity = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::balanceOfUICall { account: ALICE }.abi_encode(),
    )
    .unwrap();
    assert_eq!(post_maturity, Bytes::from(u(200).abi_encode()));

    let supply_ui = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::totalSupplyUICall {}.abi_encode(),
    )
    .unwrap();
    assert_eq!(supply_ui, Bytes::from(u(200).abi_encode()));
}

#[test]
fn golden_update_ui_multiplier_reverts_invalid_multiplier() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    warp(&mut s, u(1));
    let err = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::updateUIMultiplierCall { newMultiplier: U256::ZERO, effectiveAt: u(1_000) }
            .abi_encode(),
    )
    .unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IB20Asset::InvalidMultiplier {}));
}

#[test]
fn golden_update_ui_multiplier_reverts_effective_at_in_past() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    warp(&mut s, u(1_000));
    let err = op(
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

#[test]
fn golden_update_ui_multiplier_reverts_effective_at_too_far() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    warp(&mut s, u(1));
    let too_far = U256::from(u64::MAX) + U256::ONE;
    let err = op(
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

#[test]
fn golden_update_ui_multiplier_reverts_schedule_overlap() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    warp(&mut s, u(1));
    op(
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

    let err = op(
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
        BasePrecompileError::revert(IB20Asset::UIMultiplierUpdateExists { effectiveAt: u(1_000) })
    );
}

#[test]
fn golden_update_ui_multiplier_folds_matured_pending_before_rescheduling() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    warp(&mut s, u(1));
    op(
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
    let out = op(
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
    read(&mut s, |t| {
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
    assert_root("update_ui_multiplier_folds_matured", s, ROOT_UPDATE_UI_MULTIPLIER_FOLDS_MATURED);
}

#[test]
fn golden_update_ui_multiplier_unprivileged_requires_role() {
    let mut s = fresh();
    let err = op(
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

#[test]
fn golden_cancel_ui_multiplier_update() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    warp(&mut s, u(1));
    op(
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

    let out = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::cancelUIMultiplierUpdateCall {}.abi_encode(),
    )
    .unwrap();

    assert!(out.is_empty());
    read(&mut s, |t| {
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
    assert_root("cancel_ui_multiplier_update", s, ROOT_CANCEL_UI_MULTIPLIER_UPDATE);
}

#[test]
fn golden_cancel_ui_multiplier_update_reverts_when_none() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    let err = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::cancelUIMultiplierUpdateCall {}.abi_encode(),
    )
    .unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IB20Asset::UIMultiplierUpdateDoesNotExist {}));
}

#[test]
fn golden_cancel_ui_multiplier_update_reverts_when_already_matured() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    warp(&mut s, u(1));
    op(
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
    let err = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::cancelUIMultiplierUpdateCall {}.abi_encode(),
    )
    .unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IB20Asset::UIMultiplierUpdateDoesNotExist {}));
}

#[test]
fn golden_cancel_ui_multiplier_update_unprivileged_requires_role() {
    let mut s = fresh();
    let err = op(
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

// ============================================================================
// supportsInterface (ERC-165 / ERC-8056, new at V2)
// ============================================================================

#[test]
fn golden_supports_interface_true_for_erc165_and_erc8056_ids() {
    let mut s = fresh();
    for interface_id in
        core::iter::once(ERC165_INTERFACE_ID).chain(ERC8056_INTERFACE_IDS.iter().copied())
    {
        let out = op(
            &mut s,
            ALICE,
            FakePolicyAccounting::new(),
            IB20Asset::supportsInterfaceCall { interfaceId: interface_id }.abi_encode(),
        )
        .unwrap();
        assert_eq!(out, Bytes::from(true.abi_encode()), "interface {interface_id:?} must be true");
    }
}

#[test]
fn golden_supports_interface_false_for_unrelated_id() {
    let mut s = fresh();
    let out = op(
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

#[test]
fn golden_supports_interface_true_for_conversion_extension_id() {
    // The ERC-8056 Conversion extension id (0x57854fc3) is advertised after the interface review.
    let mut s = fresh();
    let out = op(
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

#[test]
fn golden_to_ui_amount_and_from_ui_amount_alias_conversions() {
    // The ERC-8056 Conversion aliases behave exactly like toScaledBalance / toRawBalance.
    let mut s = fresh();
    seed(&mut s, |t| {
        fund(t, ALICE, u(100));
        t.set_multiplier(B20AssetStorage::WAD * u(2)).unwrap();
    });
    let ui = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::toUIAmountCall { rawAmount: u(100) }.abi_encode(),
    )
    .unwrap();
    assert_eq!(ui, Bytes::from(u(200).abi_encode()));

    let raw = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::fromUIAmountCall { uiAmount: u(200) }.abi_encode(),
    )
    .unwrap();
    assert_eq!(raw, Bytes::from(u(100).abi_encode()));
}

#[test]
fn golden_max_ui_multiplier_returns_uint128_max() {
    let mut s = fresh();
    let out = op(
        &mut s,
        ALICE,
        FakePolicyAccounting::new(),
        IB20Asset::MAX_UI_MULTIPLIERCall {}.abi_encode(),
    )
    .unwrap();
    assert_eq!(out, Bytes::from(U256::from(u128::MAX).abi_encode()));
}

// ============================================================================
// announce (V2 semantics: inner updateMultiplier now emits UIMultiplierUpdated)
// ============================================================================

#[test]
fn golden_announce_emits_and_runs_internal_calls() {
    let mut s = fresh();
    seed(&mut s, |t| give_role(t, operator_role(), ALICE));
    // The inner `updateMultiplier` call's `UIMultiplierUpdated` event carries `now`, so the
    // timestamp must be pinned for the root hash below to be deterministic.
    warp(&mut s, U256::ZERO);
    let inner =
        IB20Asset::updateMultiplierCall { newMultiplier: B20AssetStorage::WAD * u(2) }.abi_encode();
    let out = op(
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
    read(&mut s, |t| {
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
    assert_eq!(events[events.len() - 3].topics()[0], IB20Asset::MultiplierUpdated::SIGNATURE_HASH);
    assert_eq!(
        events[events.len() - 2].topics()[0],
        IB20Asset::UIMultiplierUpdated::SIGNATURE_HASH
    );
    assert_eq!(
        *events.last().unwrap(),
        IB20Asset::EndAnnouncement { id: "2026-split".into() }.encode_log_data()
    );
    assert_root("announce_v2", s, ROOT_ANNOUNCE_V2);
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

/// Cantina #16 follow-up: the same malformed `announce` (invalid UTF-8 in `id`) short-circuits at
/// V3/Denim (inherited from V2/Cobalt) with a cheap, calldata-size-independent rejection instead
/// of paying the owned decoder's O(aliases · `tail_bytes`) diagnostic construction. Contrast with
/// `golden_announce_malformed_id_stays_on_owned_diagnostic_at_v1` in the V1 suite, which pins the
/// opposite: the frozen version must never take this path.
#[test]
fn golden_announce_malformed_id_short_circuits_at_v3() {
    let mut s = fresh();
    let marker = "malformed-id-marker";
    let mut calldata = IB20Asset::announceCall {
        internalCalls: vec![],
        id: marker.into(),
        description: String::new(),
        uri: String::new(),
    }
    .abi_encode();
    let at = calldata.windows(marker.len()).position(|w| w == marker.as_bytes()).unwrap();
    calldata[at..at + marker.len()].fill(0xff);

    let err = op(&mut s, ALICE, FakePolicyAccounting::new(), calldata).unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::AbiDecodeFailed {
            selector: IB20Asset::announceCall::SELECTOR,
            error: "announce: malformed bytes[] payload".to_string(),
        },
        "V2 must reject with the bounded, calldata-size-independent error",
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

#[test]
fn golden_announce_unprivileged_requires_role() {
    let mut s = fresh();
    let err = op(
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
            "update_multiplier",
            gas(
                |_t| {},
                ADMIN,
                FakePolicyAccounting::new(),
                IB20Asset::updateMultiplierCall { newMultiplier: B20AssetStorage::WAD * u(2) }
                    .abi_encode(),
            ),
        ),
        (
            "update_ui_multiplier",
            gas(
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
            gas(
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
            gas(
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
            gas(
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
            gas(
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

crate::coverage::asset_v2_plus!(golden_batch_mint_reverts_token_recipient);
