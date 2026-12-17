//! Action tests for a channel whose frames land in several L1 blocks.

use base_action_harness::{BatcherConfig, DerivationEnv, TestRollupConfigBuilder};

/// A channel whose frames are spread across two consecutive L1 blocks derives once its last
/// frame lands.
#[tokio::test]
async fn multi_block_channel_assembles_across_l1_blocks() {
    let mut batcher_cfg = BatcherConfig::calldata();
    batcher_cfg.encoder.max_frame_size = 80;
    let rollup_cfg = TestRollupConfigBuilder::base_mainnet(&batcher_cfg)
        .all_forks_active()
        .with_cobalt_at(0)
        .build();
    let mut env = DerivationEnv::new(rollup_cfg, batcher_cfg);

    let block = env.sequencer.build_next_block_with_single_transaction().await;
    let batcher = env.create_batcher();
    batcher.push_block(block);
    batcher.encode_only().await;
    let frame_count = batcher.pending_count();
    assert!(frame_count >= 2, "the block must span several frames");

    // L1 block 1 carries frame 0 only.
    batcher.stage_n_submissions(&mut env.harness.l1, 1);
    env.harness.mine_and_push(&env.chain);
    batcher.observe_l1_block(env.harness.l1.tip()).await;

    env.verifier.initialize().await;
    env.verifier.run_until_idle().await;
    assert_eq!(env.verifier.l2_safe_number(), 0, "the channel is incomplete");

    // L1 block 2 carries the rest, well within the channel timeout.
    batcher.stage_n_submissions(&mut env.harness.l1, frame_count - 1);
    env.harness.mine_and_push(&env.chain);
    batcher.observe_l1_block(env.harness.l1.tip()).await;

    assert_eq!(env.verifier.run_until_idle().await, 1, "the complete channel derives the block");
    assert_eq!(env.verifier.l2_safe_number(), 1);
}
