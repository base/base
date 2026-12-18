//! Action tests for batches of one sender that switches from calldata to blobs.

use base_action_harness::{
    ActionL2Source, Batcher, BatcherConfig, DerivationEnv, TestRollupConfigBuilder,
};

/// Batches one sender posts as calldata, then as blobs, derive in order.
#[tokio::test]
async fn calldata_then_blob_batches_derive_in_order() {
    let calldata_cfg = BatcherConfig::calldata();
    let rollup_cfg = TestRollupConfigBuilder::base_mainnet(&calldata_cfg)
        .all_forks_active()
        .with_cobalt_at(0)
        .build();
    let mut env = DerivationEnv::new(rollup_cfg, calldata_cfg);

    // Blocks 1-3: submit as calldata.
    for _ in 1..=3u64 {
        let block = env.sequencer.build_next_block_with_single_transaction().await;
        env.submit_l2_blocks([block]).await;
    }

    // Blocks 4-6: submit as blobs, from a second batcher that starts after block 3.
    let blob_cfg = BatcherConfig {
        initial_safe_head: Some(env.sequencer.head().block_info),
        ..BatcherConfig::default() // DaType::Blob by default
    };
    let blob_batcher = Batcher::new(ActionL2Source::new(), &env.harness.rollup_config, blob_cfg);
    for _ in 4..=6u64 {
        blob_batcher.push_block(env.sequencer.build_next_block_with_single_transaction().await);
        blob_batcher.advance(&mut env.harness.l1).await;
        env.chain.push(env.harness.l1.tip().clone());
    }

    env.verifier.initialize().await;

    assert_eq!(env.verifier.run_until_idle().await, 6, "the calldata and blob batches derive");
    assert_eq!(env.verifier.l2_safe_number(), 6, "safe head should reach L2 block 6");
}
