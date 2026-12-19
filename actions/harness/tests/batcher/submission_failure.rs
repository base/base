//! Action tests for a batcher whose L1 submission fails.

use base_action_harness::{
    ActionL2Source, Batcher, BatcherConfig, DerivationEnv, TestRollupConfigBuilder,
};

/// Failed submissions are retried until one goes through, and derivation reads the block
/// from the one that did.
#[tokio::test]
async fn failed_submissions_are_retried_until_one_lands() {
    let batcher_cfg = BatcherConfig::calldata();
    let rollup_cfg = TestRollupConfigBuilder::base_mainnet(&batcher_cfg)
        .all_forks_active()
        .with_cobalt_at(0)
        .build();
    let mut env = DerivationEnv::new(rollup_cfg, batcher_cfg.clone());

    let block = env.sequencer.build_next_block_with_single_transaction().await;

    let batcher =
        Batcher::new(ActionL2Source::from_blocks([block]), &env.harness.rollup_config, batcher_cfg);
    batcher.fail_next_n_submissions(3);
    batcher.encode_only().await;
    assert_eq!(batcher.pending_count(), 1, "the frame is resubmitted after every failure");

    batcher.mine_pending(&mut env.harness.l1).await;
    env.chain.push(env.harness.l1.tip().clone());

    env.verifier.initialize().await;
    assert_eq!(env.verifier.run_until_idle().await, 1, "the retry derives the block");
    assert_eq!(env.verifier.l2_safe_number(), 1);
}
