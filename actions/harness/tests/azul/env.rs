//! Shared test environment for Base Azul action tests.

use base_action_harness::{BatcherConfig, DerivationEnv, TestRollupConfigBuilder};

/// Creates a derivation environment with all forks through Jovian active at genesis and
/// Base Azul active at timestamp 6, so the activation block is L2 block 3.
pub(crate) fn azul_env() -> DerivationEnv {
    let batcher_cfg = BatcherConfig::calldata();
    let rollup_cfg = TestRollupConfigBuilder::base_mainnet(&batcher_cfg)
        .through_isthmus()
        .with_jovian_at(0)
        .with_azul_at(6)
        .build();
    DerivationEnv::new(rollup_cfg, batcher_cfg)
}
