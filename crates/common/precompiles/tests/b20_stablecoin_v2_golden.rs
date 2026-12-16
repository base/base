//! Golden tests pinning Stablecoin **V2** behavior of the B-20 precompile (Cobalt).
//! See `common` for storage features and how to refresh intentional changes.

use IB20Stablecoin::IB20StablecoinCalls as SC;
use alloy_primitives::{B256, b256};
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    IB20Stablecoin, PolicyVersion, StablecoinVersion, StablecoinVersions as TokenVersions,
};

mod common;
use common::{
    stablecoin::{StablecoinSuite, StablecoinVariant, V2_ROOTS},
    token::Suite,
};

const ROOT_SEIZE: B256 = b256!("9314f58649ea21b77a277a7ac8a0cd455286315bd0454fd7ec1a03ab306354d1");

const SUITE: StablecoinSuite = StablecoinSuite(Suite {
    upgrade: BaseUpgrade::Cobalt,
    variant: StablecoinVariant { version: StablecoinVersion::V2, policy: PolicyVersion::V2 },
    name: "Base Dollar",
    symbol: "bUSD",
    roots: V2_ROOTS,
});

token_v2!();

golden_tests!(token, SUITE);
golden_tests!(token_v2_plus, SUITE);
golden_tests!(memo, SUITE);
golden_tests!(stablecoin, SUITE);
golden_tests!(stablecoin_v2_plus, SUITE);
golden_tests!(SUITE;
    golden_seize_moves_balance_emits_transfer_memo_seized(ROOT_SEIZE),
);

// version resolver / dispatch envelope

#[test]
fn resolver_activates_v2_at_cobalt() {
    assert_eq!(TokenVersions::from_base_upgrade(BaseUpgrade::Cobalt), Some(StablecoinVersion::V2));
}

const _: fn(SC) = |ext| match ext {
    SC::currency(_) => common::covered(&[golden_read_currency]),
};
