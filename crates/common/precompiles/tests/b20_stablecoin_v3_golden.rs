//! Golden tests pinning Stablecoin **V3** behavior of the B-20 precompile.
//! See `common` for storage features and how to refresh intentional changes.

use IB20Stablecoin::IB20StablecoinCalls as SC;
use alloy_primitives::{B256, b256};
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    IB20Stablecoin, PolicyVersion, StablecoinV3, StablecoinVersion,
    StablecoinVersions as TokenVersions,
};

mod common;
#[path = "common/token_v3_coverage.rs"]
mod coverage;
#[path = "common/stablecoin.rs"]
#[doc(hidden)]
pub mod stablecoin;

use stablecoin::token::{Roots, Suite};
const ROOT_SEIZE: B256 = b256!("9314f58649ea21b77a277a7ac8a0cd455286315bd0454fd7ec1a03ab306354d1");

const SUITE: Suite<StablecoinV3> = Suite {
    upgrade: BaseUpgrade::Denim,
    logic: StablecoinV3,
    version: StablecoinVersion::V3,
    policy: PolicyVersion::V3,
    name: "Base Dollar",
    symbol: "bUSD",
    roots: Roots {
        approve: b256!("c53db8b6c550d1dd55943584f5e0beaaac8553368beeb3c56243498d6fb1cbe7"),
        burn: b256!("dbafa7df680e7c0f9314a08d133d92467c39e90d3000f020f6a0887f69dceaaa"),
        burn_blocked: b256!("8c0903882ce06f44f39f712095e04fe4043dee99ff9a0ea7dd4d29f59bdb92dc"),
        burn_with_memo: b256!("8e498187967c8c4a9b44731b97cff8371df4fe878b21d87c79d53663dff9a574"),
        fresh: b256!("bf580eac849e894561daeeecac9e412373430ad50b65434c0dca29025b00fdd7"),
        grant_default_admin: b256!(
            "0b14e2c61be5bd28090aeaa21c1dcade5f8ce590daf9ed548ae41ad0f35cc8aa"
        ),
        grant_idempotent: b256!("0899e7aa92d9ada391e535276cc089dc8f3a231511284ec623e22d00e05b4b3c"),
        grant_role: b256!("4fef96b846b5c7ea29959887578d2df0b55cfe9609f4e84c8f0d126bf40e3489"),
        mint_priv: b256!("e3ff114e985b47774ef4291604546e2ebd1f0d208b3e58dd054232767760ffaf"),
        mint_unpriv: b256!("e6764fa78f04eb3cc3f64658600a11353e6d8a7822f6219fb5f7817eb4349c28"),
        mint_with_memo: b256!("b573c425885d631f1dc025c72190dca8af773bd08ea08a1201f500efbad07dc9"),
        pause: b256!("bd750dfb76762b748ead6ec237eac189bda7ff7d2ef3e315b9c65003c5d6ed6d"),
        permit: b256!("24182d9464353e2ab9200272dd2ec1efe319e0bf29998e4d65e04a75b66ffd34"),
        renounce_last_admin: b256!(
            "9ebc86ddc23454c7fa99cc88d8e1d1c546d11aa3740906178e3258d488c561dc"
        ),
        renounce_role: b256!("b5e95421f5739bda693e190082faa6f91fd880356efea89fcf72793eb70714fd"),
        revoke_role: b256!("b60badc66c4ae9e16a4e3d9cd2e44af737b2d48035533c8162afbf4aa4965b80"),
        set_role_admin: b256!("e3da1c91ceb11ba3b0384052609b85c946ba9cd2832ab857ff154dad0130b1fc"),
        transfer_from_finite: b256!(
            "2924377d5e2d504195dfd71a19563ba6a390af8fe58e2a1950aa8baed03703c5"
        ),
        transfer_from_infinite: b256!(
            "2ad40ca237386a1e6fb2ca314b7eba660d58b8f97724c385c42c2eb9676713a7"
        ),
        transfer_from_with_memo: b256!(
            "96bcdc5001debd10e63f42a4dfe0430eb05ac44ac80390aa4b3e42f2e364577c"
        ),
        transfer_priv: b256!("0ee1464bf7b842fec4fca6802f1fb3397087a99171c3da757d8aafa27322eda1"),
        transfer_unpriv: b256!("94535be95a5043e812a723a89d80632b6455091c93049601afc5ead6b3237a65"),
        transfer_with_memo: b256!(
            "9424567f766f42badffca4e54588a67091a583400c9bdb881bc74d9df81f6428"
        ),
        unpause: b256!("46c5e87f7aa51dab8813d94294dfc2586f4d6ec6444f3c3180e4023297f95074"),
        update_contract_uri: b256!(
            "dcb77fabcbb0ef4c32ccb66e79f8d9b6ff6c12215acba7fb790d6a40add7bf03"
        ),
        update_name: b256!("b03cee01b5a69496527aab9a87371b6e32048271d1a37d9f4a85275decbf4f00"),
        update_policy: b256!("e5bbb9b1b1bda4eb1fb180508c911c51f45162554bd36bfac773ee45ad32ba02"),
        update_supply_cap: b256!(
            "db5b9601b07844e2a2b0f65c77b923e61b4760ae12193fd18157743587190797"
        ),
        update_symbol: b256!("b13fcaa2a3805825974cb5ccf27a7c78ac28794c3797ebbff1f0ce75bb36755a"),
    },
};

golden_tests!(token, SUITE);
golden_tests!(token_v2_plus, SUITE);
golden_tests!(memo, SUITE);
golden_tests!(token_v3, SUITE);
golden_tests!(stablecoin, SUITE);
golden_tests!(stablecoin_v2_plus, SUITE);
golden_tests!(SUITE;
    golden_seize_moves_balance_emits_transfer_memo_seized(ROOT_SEIZE),
);

// version resolver / dispatch envelope

#[test]
fn resolver_activates_v3_from_denim() {
    assert_eq!(TokenVersions::from_base_upgrade(BaseUpgrade::Denim), Some(StablecoinVersion::V3));
}

const _: fn(SC) = |ext| match ext {
    SC::currency(_) => common::covered(&[golden_read_currency]),
};
