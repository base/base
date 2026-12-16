//! Golden tests pinning Stablecoin **V2** behavior of the B-20 precompile (Cobalt).
//!
//! V2 activates at Cobalt as a behavior-identical copy of V1 (a scaffold seam for future
//! Cobalt-era changes) with one addition: `seizeWithMemo` (and its 3 common-surface getters)
//! move from the trait's default `reject_frozen_selector!()` body to a real implementation.
//! Every op that does not touch that addition carries V1's verbatim body, and storage is
//! append-only, so — following the same precedent as `b20_policy_v2_golden.rs` and
//! `b20_asset_v2_golden.rs` — the behavior-preserving ops below pin their own roots
//! independently: this suite locks V2's behavior on its own (a future edit to V2 that changes
//! state, events, or gas must re-bless these roots). Because these goldens run production Cobalt
//! storage features (see below) while the V1 suite runs Legacy, a behavior-preserving op's root
//! matches V1's only when the op does not trigger Cobalt's dynamic tail cleanup; ops that write
//! shrinking dynamic values (name/symbol/contract-URI) can legitimately diverge from V1's Legacy
//! pin. `seizeWithMemo` is genuinely new at V2 and gets its own fresh roots.
//!
//! Every op is driven through the **version-resolver-gated** dispatch path
//! (`BaseUpgrade::Cobalt` -> `StablecoinVersion::V2`) against the real EVM-backed
//! `B20StablecoinStorage` over `HashMapStorageProvider` configured with `StorageFeatures::Cobalt`
//! (the production storage config at Cobalt), with a `FakePolicyAccounting` for deterministic
//! allow/block decisions. Each case asserts:
//!   1. exact returned ABI bytes (or the typed revert),
//!   2. resulting state (balances / supply / roles / allowances / storage),
//!   3. emitted events, and
//!   4. a per-case keccak storage **hash** snapshot (the frozen-manifest baseline).
//!
//! ## Blessing storage hashes
//! State-root constants below are pinned. To (re)generate them after an intentional change, run:
//! `BLESS_GOLDEN=1 cargo test -p base-common-precompiles --features test-utils \
//!    --test b20_stablecoin_v2_golden -- --nocapture` and copy the printed `GOLDEN_ROOT` values.

use IB20::IB20Calls as C;
use IB20Stablecoin::IB20StablecoinCalls as SC;
use alloy_primitives::{Address, B256, Bytes, U256, b256};
use alloy_sol_types::{SolCall, SolError, SolEvent, SolValue};
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    B20_MAX_SUPPLY_CAP, B20PolicyType, B20StablecoinInit, B20StablecoinStorage as TokenStorage,
    B20StablecoinToken as TokenInstance, B20TokenRole, FakePolicyAccounting, IB20, IB20Stablecoin,
    NoopPrecompileCallObserver, PolicyVersion, Stablecoin, StablecoinV2, StablecoinVersion,
    StablecoinVersions as TokenVersions, TokenAccounting,
};
use base_precompile_storage::{BasePrecompileError, HashMapStorageProvider, StorageCtx};

mod common;
use common::{
    ADMIN, ALICE, BOB, CAROL, CHAIN_ID, MEMO, POLICY_ID, POLICY_ID_2, TOKEN, allow0, anvil_owner,
    assert_token_root as assert_root, bless_or_assert_gas, fund, give_role, last_topic0, ok_true,
    seize_receiver_policy, signed_permit, storage_at, u,
};

// --- fixtures ---------------------------------------------------------------

const UPGRADE: BaseUpgrade = BaseUpgrade::Cobalt;
const TOKEN_VERSION: StablecoinVersion = StablecoinVersion::V2;
const POLICY_VERSION: PolicyVersion = PolicyVersion::V2;

const NAME: &str = "Base Dollar";
const SYMBOL: &str = "bUSD";
const CURRENCY: &str = "USD";
const LOGIC: StablecoinV2 = StablecoinV2;

// --- pinned storage hashes (bless with BLESS_GOLDEN=1; see module docs) --------
//
// These ops carry V1's unmodified body at V2 and storage is append-only, so their snapshots track
// V1's — but pinned independently here: these goldens run `StorageFeatures::Cobalt` while the V1
// suite runs Legacy, so an op that triggers Cobalt dynamic tail cleanup (name/symbol/contract-URI)
// can diverge from its V1 pin. Re-blessing reflects the true Cobalt snapshot for each.

const ROOT_FRESH: B256 = b256!("bf580eac849e894561daeeecac9e412373430ad50b65434c0dca29025b00fdd7");
const ROOT_TRANSFER_PRIV: B256 =
    b256!("0ee1464bf7b842fec4fca6802f1fb3397087a99171c3da757d8aafa27322eda1");
const ROOT_TRANSFER_UNPRIV: B256 =
    b256!("94535be95a5043e812a723a89d80632b6455091c93049601afc5ead6b3237a65");
const ROOT_TRANSFER_WITH_MEMO: B256 =
    b256!("9424567f766f42badffca4e54588a67091a583400c9bdb881bc74d9df81f6428");
const ROOT_TRANSFER_FROM_FINITE: B256 =
    b256!("2924377d5e2d504195dfd71a19563ba6a390af8fe58e2a1950aa8baed03703c5");
const ROOT_TRANSFER_FROM_INFINITE: B256 =
    b256!("2ad40ca237386a1e6fb2ca314b7eba660d58b8f97724c385c42c2eb9676713a7");
const ROOT_TRANSFER_FROM_WITH_MEMO: B256 =
    b256!("96bcdc5001debd10e63f42a4dfe0430eb05ac44ac80390aa4b3e42f2e364577c");
const ROOT_APPROVE: B256 =
    b256!("c53db8b6c550d1dd55943584f5e0beaaac8553368beeb3c56243498d6fb1cbe7");
const ROOT_MINT_PRIV: B256 =
    b256!("e3ff114e985b47774ef4291604546e2ebd1f0d208b3e58dd054232767760ffaf");
const ROOT_MINT_UNPRIV: B256 =
    b256!("e6764fa78f04eb3cc3f64658600a11353e6d8a7822f6219fb5f7817eb4349c28");
const ROOT_MINT_WITH_MEMO: B256 =
    b256!("b573c425885d631f1dc025c72190dca8af773bd08ea08a1201f500efbad07dc9");
const ROOT_BURN: B256 = b256!("dbafa7df680e7c0f9314a08d133d92467c39e90d3000f020f6a0887f69dceaaa");
const ROOT_BURN_WITH_MEMO: B256 =
    b256!("8e498187967c8c4a9b44731b97cff8371df4fe878b21d87c79d53663dff9a574");
const ROOT_BURN_BLOCKED: B256 =
    b256!("8c0903882ce06f44f39f712095e04fe4043dee99ff9a0ea7dd4d29f59bdb92dc");
const ROOT_PAUSE: B256 = b256!("bd750dfb76762b748ead6ec237eac189bda7ff7d2ef3e315b9c65003c5d6ed6d");
const ROOT_UNPAUSE: B256 =
    b256!("46c5e87f7aa51dab8813d94294dfc2586f4d6ec6444f3c3180e4023297f95074");
const ROOT_UPDATE_SUPPLY_CAP: B256 =
    b256!("db5b9601b07844e2a2b0f65c77b923e61b4760ae12193fd18157743587190797");
const ROOT_UPDATE_NAME: B256 =
    b256!("b03cee01b5a69496527aab9a87371b6e32048271d1a37d9f4a85275decbf4f00");
const ROOT_UPDATE_SYMBOL: B256 =
    b256!("b13fcaa2a3805825974cb5ccf27a7c78ac28794c3797ebbff1f0ce75bb36755a");
const ROOT_UPDATE_CONTRACT_URI: B256 =
    b256!("dcb77fabcbb0ef4c32ccb66e79f8d9b6ff6c12215acba7fb790d6a40add7bf03");
const ROOT_GRANT_ROLE: B256 =
    b256!("4fef96b846b5c7ea29959887578d2df0b55cfe9609f4e84c8f0d126bf40e3489");
const ROOT_REVOKE_ROLE: B256 =
    b256!("b60badc66c4ae9e16a4e3d9cd2e44af737b2d48035533c8162afbf4aa4965b80");
const ROOT_RENOUNCE_ROLE: B256 =
    b256!("b5e95421f5739bda693e190082faa6f91fd880356efea89fcf72793eb70714fd");
const ROOT_RENOUNCE_LAST_ADMIN: B256 =
    b256!("9ebc86ddc23454c7fa99cc88d8e1d1c546d11aa3740906178e3258d488c561dc");
const ROOT_SET_ROLE_ADMIN: B256 =
    b256!("e3da1c91ceb11ba3b0384052609b85c946ba9cd2832ab857ff154dad0130b1fc");
const ROOT_UPDATE_POLICY: B256 =
    b256!("e5bbb9b1b1bda4eb1fb180508c911c51f45162554bd36bfac773ee45ad32ba02");
const ROOT_PERMIT: B256 = b256!("24182d9464353e2ab9200272dd2ec1efe319e0bf29998e4d65e04a75b66ffd34");
const ROOT_GRANT_DEFAULT_ADMIN: B256 =
    b256!("0b14e2c61be5bd28090aeaa21c1dcade5f8ce590daf9ed548ae41ad0f35cc8aa");
const ROOT_GRANT_IDEMPOTENT: B256 =
    b256!("0899e7aa92d9ada391e535276cc089dc8f3a231511284ec623e22d00e05b4b3c");

// --- pinned storage hashes: V2-only (bless with BLESS_GOLDEN=1) --------------
//
// `seizeWithMemo` is genuinely new at V2 (V1's default trait body rejects it), so it gets its
// own fresh pin.

const ROOT_SEIZE: B256 = b256!("9314f58649ea21b77a277a7ac8a0cd455286315bd0454fd7ec1a03ab306354d1");

// --- harness ----------------------------------------------------------------

include!("common/token.rs");
include!("common/token_v2_plus.rs");
include!("common/memo.rs");
include!("common/token_v2.rs");
include!("common/stablecoin.rs");
include!("common/stablecoin_v2_plus.rs");

// version resolver / dispatch envelope

#[test]
fn resolver_activates_v2_at_cobalt() {
    assert_eq!(TokenVersions::from_base_upgrade(BaseUpgrade::Cobalt), Some(StablecoinVersion::V2));
}
