//! Action tests for how the batcher closes channels.

use base_action_harness::{BatcherConfig, DerivationEnv, TestRollupConfigBuilder};
use base_batcher_encoder::{DaType, EncoderConfig};

/// A compressed size target of one byte closes a channel after every block, so each block
/// goes out in its own calldata transaction, and derivation reads them in order.
#[tokio::test]
async fn soft_channel_target_closes_a_channel_per_block() {
    const BLOCK_COUNT: usize = 4;
    let batcher_cfg = BatcherConfig {
        encoder: EncoderConfig {
            da_type: DaType::Calldata,
            compressed_size_target: Some(1),
            ..EncoderConfig::default()
        },
        ..BatcherConfig::default()
    };
    let rollup_cfg = TestRollupConfigBuilder::base_mainnet(&batcher_cfg)
        .all_forks_active()
        .with_cobalt_at(0)
        .build();
    let mut env = DerivationEnv::new(rollup_cfg, batcher_cfg);
    let blocks = env.sequencer.build_next_blocks_with_single_transactions(BLOCK_COUNT as u64).await;

    env.submit_l2_blocks(blocks.clone()).await;
    assert_eq!(env.harness.l1.tip().transactions.len(), BLOCK_COUNT, "one channel per block");

    env.verifier.initialize().await;
    assert_eq!(env.verifier.run_until_idle().await, BLOCK_COUNT);
    assert_eq!(env.verifier.l2_safe().block_info.hash, blocks[BLOCK_COUNT - 1].header.hash_slow());
}
