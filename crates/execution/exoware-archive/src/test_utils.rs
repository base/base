//! Hermetic fixtures for Exoware archive tests layered over [`base_archive::test_utils`].

pub use base_archive::test_utils::{
    BLOCK_TIME, CONTRACT_CODE, ChainFixture, FixtureNode, FixtureState, GENESIS_TIMESTAMP,
    SPARSE_BLOCKS, SPARSE_SLOT, TEST_N, TEST_TIMEOUT,
};

use crate::ArchiveConfig;

/// Builds an [`ArchiveConfig`] matching `fixture`.
pub fn fixture_config(
    fixture: &ChainFixture,
    blocks_per_segment: u64,
    start_segment: u64,
    retain: Option<u64>,
) -> ArchiveConfig {
    ArchiveConfig::new(
        fixture.chain_spec.chain.id(),
        fixture.blocks[0].hash(),
        blocks_per_segment,
        start_segment,
        retain,
    )
    .expect("valid config")
}
