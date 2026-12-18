//! Action tests for L2 finalization via the verifier pipeline.

use base_action_harness::{
    ActionTestHarness, BatcherConfig, DerivationEnv, L1MinerConfig, SharedL1Chain,
    TestRollupConfigBuilder,
};
use rstest::rstest;

/// When multiple L2 blocks share the same L1 epoch (`l1_origin`), finalizing the
/// L1 inclusion block causes ALL L2 blocks in that epoch to become finalized
/// together. The finalized head should advance to the highest L2 block whose
/// L1 origin is at or before the finalized L1 number.
#[tokio::test]
async fn finalization_advances_with_multiple_l2_blocks_per_epoch() {
    let batcher_cfg = BatcherConfig::calldata();
    let rollup_cfg = TestRollupConfigBuilder::base_mainnet(&batcher_cfg).build();
    let mut env = DerivationEnv::new(rollup_cfg, batcher_cfg);

    // Build 3 L2 blocks, all referencing L1 epoch 0 (genesis).
    let blocks = env.sequencer.build_next_blocks_with_single_transactions(3).await;
    // All blocks should reference epoch 0.
    assert_eq!(env.sequencer.head().l1_origin.number, 0, "all blocks should be in epoch 0");

    // Submit each block in a separate L1 inclusion block.
    for block in blocks {
        env.submit_l2_blocks([block]).await;
    }
    env.verifier.initialize().await;

    // Finalized head starts at genesis.
    assert_eq!(env.verifier.l2_finalized_number(), 0);

    // Derive all 3 L2 blocks.
    for _ in 1..=3u64 {
        env.verifier.run_until_idle().await;
    }
    assert_eq!(env.verifier.l2_safe_number(), 3, "safe head should reach L2 block 3");

    // Signal that L1 block 1 is finalized. All 3 L2 blocks have l1_origin = 0,
    // so l1_origin(0) <= finalized_l1(1) and all become finalized together.
    let l1_block_1 = env.harness.l1.block_info_at(1);
    env.verifier.act_l1_finalized_signal(l1_block_1).await;

    assert_eq!(
        env.verifier.l2_finalized_number(),
        3,
        "all 3 L2 blocks in epoch 0 should finalize when L1 block 1 is finalized"
    );

    // SafeDB: each batch landed in its own L1 inclusion block (1, 2, 3).
    // Verify every individual L1→L2 mapping.
    for i in 1u64..=3 {
        let safe = env.verifier.safe_head_at_l1(i).await.unwrap();
        assert_eq!(safe.safe_head.number, i, "safedb: safe head at L1#{i} should be L2#{i}");
        assert_eq!(safe.l1_block.number, i, "safedb: l1_block at L1#{i} should be {i}");
    }
}

/// L2 finalization follows L1 epochs: signalling an L1 block as finalized
/// advances the finalized L2 head through the last L2 block whose `l1_origin`
/// is at or before that block, and the head never regresses when an older L1
/// block is signalled afterwards.
///
/// Builds 6 L2 blocks across two L1 epochs (blocks 1-5 in epoch 0, block 6 in
/// epoch 1) and derives them all, then signals the two L1 epochs in the order
/// given by the case.
#[rstest]
// Finalize epoch 0 first, then epoch 1: the head advances one epoch at a time.
#[case::advances_incrementally(&[0, 1])]
// Finalize epoch 1 first, then the older epoch 0: the head must not regress.
#[case::does_not_regress(&[1, 0])]
#[tokio::test]
async fn finalization_advances_with_l1_epochs(#[case] signals: &[u64]) {
    let batcher_cfg = BatcherConfig::calldata();
    let rollup_cfg = TestRollupConfigBuilder::base_mainnet(&batcher_cfg).build();
    let mut h = ActionTestHarness::new(L1MinerConfig::default(), rollup_cfg);

    // Mine L1 block 1 so the sequencer can advance to epoch 1.
    // L1 block_time = 12, so L1 block 1 has timestamp 12.
    // With L2 block_time = 2, L2 blocks 1-5 (ts 2-10) reference epoch 0,
    // and L2 block 6 (ts 12) advances to epoch 1.
    h.mine_l1_blocks(1);
    let mut env = DerivationEnv::from_harness(h, batcher_cfg);

    // Build 6 L2 blocks: blocks 1-5 in epoch 0, block 6 in epoch 1.
    let mut blocks = Vec::new();
    let mut last_epoch_0_number = 0u64;
    for i in 1..=6u64 {
        let block = env.sequencer.build_next_block_with_single_transaction().await;
        let head = env.sequencer.head();
        blocks.push(block);
        if head.l1_origin.number == 0 {
            last_epoch_0_number = i;
        }
    }
    assert_eq!(env.sequencer.head().l1_origin.number, 1, "last L2 block should reference epoch 1");
    assert!(last_epoch_0_number > 0, "at least one L2 block should reference epoch 0");

    for block in blocks {
        env.submit_l2_blocks([block]).await;
    }

    env.verifier.initialize().await;

    // Signal and derive all L1 blocks: block 1 is the epoch-providing block,
    // blocks 2-7 contain batches.
    for _ in 1..=(1 + 6) {
        env.verifier.run_until_idle().await;
    }
    assert_eq!(env.verifier.l2_safe_number(), 6, "safe head should reach L2 block 6");

    // Signal each L1 epoch as finalized, in the order given by the case. The
    // finalized head advances to the last L2 block of the signalled epoch, but
    // must never move backwards.
    let mut finalized = 0u64;
    for &l1_number in signals {
        env.verifier.act_l1_finalized_signal(env.harness.l1.block_info_at(l1_number)).await;

        let epoch_head = if l1_number == 0 { last_epoch_0_number } else { 6 };
        finalized = finalized.max(epoch_head);
        assert_eq!(
            env.verifier.l2_finalized_number(),
            finalized,
            "finalizing L1 block {l1_number} should advance the finalized head to {finalized}"
        );
    }
    assert_eq!(finalized, 6, "finalized head should reach the safe head");
}

/// The finalized L2 head must never exceed the safe head, even when the L1
/// finalized signal references a block far ahead of what has been derived.
#[tokio::test]
async fn finalization_does_not_exceed_safe_head() {
    let batcher_cfg = BatcherConfig::calldata();
    let rollup_cfg = TestRollupConfigBuilder::base_mainnet(&batcher_cfg).build();
    let mut env = DerivationEnv::new(rollup_cfg, batcher_cfg);

    // Build 2 L2 blocks in epoch 0 and submit each via the batcher.
    for _ in 0..2 {
        let block = env.sequencer.build_next_block_with_single_transaction().await;
        env.submit_l2_blocks([block]).await;
    }

    // Mine many more L1 blocks without any corresponding L2 derivation data.
    for _ in 0..10 {
        env.harness.mine_and_push(&env.chain);
    }
    env.verifier.initialize().await;

    // Derive only 2 L2 blocks.
    for _ in 1..=2u64 {
        env.verifier.run_until_idle().await;
    }
    assert_eq!(env.verifier.l2_safe_number(), 2, "safe head should be 2");

    // Signal an L1 finalized block FAR beyond what's been derived (block 12).
    // The finalization logic only looks at safe_head_history, so it cannot
    // finalize anything beyond what has been derived.
    let l1_far_ahead = env.harness.l1.block_info_at(12);
    env.verifier.act_l1_finalized_signal(l1_far_ahead).await;

    assert!(
        env.verifier.l2_finalized_number() <= env.verifier.l2_safe_number(),
        "finalized head ({}) must never exceed safe head ({})",
        env.verifier.l2_finalized_number(),
        env.verifier.l2_safe_number(),
    );
    // Both L2 blocks have l1_origin = 0, which is <= 12, so they should
    // finalize to the highest derived block.
    assert_eq!(
        env.verifier.l2_finalized_number(),
        2,
        "finalized head should be capped at safe head (2)"
    );
}

/// After a pipeline reset (simulating a reorg), the finalized L2 head and
/// reset-sensitive candidate state return to genesis. After re-deriving blocks,
/// finalization can proceed again.
#[tokio::test]
async fn finalization_reorg_clears_state() {
    let batcher_cfg = BatcherConfig::calldata();
    let rollup_cfg = TestRollupConfigBuilder::base_mainnet(&batcher_cfg).build();
    let mut env = DerivationEnv::new(rollup_cfg, batcher_cfg);

    // Build 2 L2 blocks, then submit and mine them.
    for _ in 0..2 {
        let block = env.sequencer.build_next_block_with_single_transaction().await;
        env.submit_l2_blocks([block]).await;
    }
    env.verifier.initialize().await;

    // Derive both L2 blocks.
    for _ in 1..=2u64 {
        env.verifier.run_until_idle().await;
    }
    assert_eq!(env.verifier.l2_safe_number(), 2);

    // SafeDB pre-reset: L2#2 was derived from L1#2.
    let safe_pre = env.verifier.safe_head_at_l1(2).await.unwrap();
    assert_eq!(safe_pre.safe_head.number, 2, "safedb pre-reset: safe head at L1#2 should be L2#2");
    assert_eq!(safe_pre.l1_block.number, 2, "safedb pre-reset: l1_block at L1#2 should be 2");

    // Finalize L1 block 1 → L2 finalized should advance.
    let l1_block_1 = env.harness.l1.block_info_at(1);
    env.verifier.act_l1_finalized_signal(l1_block_1).await;
    assert_eq!(env.verifier.l2_finalized_number(), 2, "pre-reset finalized = 2");

    // Simulate a reorg by resetting the pipeline to genesis.
    let l2_genesis = env.harness.l2_genesis();

    env.verifier.act_reset(l2_genesis).await;

    // After reset, finalized head should be back to genesis (block 0).
    assert_eq!(
        env.verifier.l2_finalized_number(),
        0,
        "finalized head should reset to genesis after pipeline reset"
    );

    // Re-mine a new fork block for the reset pipeline.
    env.harness.l1.reorg_to(0).expect("reorg to genesis");
    env.chain.truncate_to(0);
    // Build a new L2 block on the fresh fork.
    let l1_chain_fresh = SharedL1Chain::from_blocks(env.harness.l1.chain().to_vec());
    let mut sequencer_fresh = env.harness.create_l2_sequencer(l1_chain_fresh);
    let block1_fresh = sequencer_fresh.build_next_block_with_single_transaction().await;

    // Register the block hash before mining so the node can validate it.
    env.verifier.register_block_hash(1, block1_fresh.header.hash_slow());

    // Mine the new fork block and push it to the shared chain.
    env.submit_l2_blocks([block1_fresh]).await;

    let l1_block_1_new = env.harness.l1.block_info_at(1);
    env.verifier.run_until_idle().await;

    assert_eq!(env.verifier.l2_safe_number(), 1, "safe head re-derived to 1");

    // SafeDB post-reset: DB was truncated on reset and re-anchored at genesis.
    // After re-deriving L2#1 from new L1#1 the DB reflects the new mapping.
    let safe_post = env.verifier.safe_head_at_l1(1).await.unwrap();
    assert_eq!(
        safe_post.safe_head.number, 1,
        "safedb post-reset: safe head at L1#1 should be L2#1"
    );
    assert_eq!(safe_post.l1_block.number, 1, "safedb post-reset: l1_block at L1#1 should be 1");

    // The old L1#2 entry must be gone — querying L1#2 should resolve to the
    // reset anchor (L1#1 → L2#1), not the pre-reset L2#2 entry.
    let safe_l1_2 = env.verifier.safe_head_at_l1(2).await.unwrap();
    assert_eq!(
        safe_l1_2.l1_block.number, 1,
        "safedb post-reset: L1#2 query must resolve to reset anchor at L1#1, not stale pre-reset entry"
    );
    assert_eq!(
        safe_l1_2.safe_head.number, 1,
        "safedb post-reset: L1#2 query must return reset L2#1, not stale pre-reset L2#2"
    );

    // Finalize the new L1 block 1 → finalization works again.
    env.verifier.act_l1_finalized_signal(l1_block_1_new).await;
    assert_eq!(
        env.verifier.l2_finalized_number(),
        1,
        "finalization should work cleanly after reset and re-derivation"
    );
}

/// Finalization resumes after a derivation reset without receiving the unchanged
/// finalized-L1 signal again.
#[tokio::test]
async fn finalization_resumes_after_reset_without_new_l1_signal() {
    let batcher_cfg = BatcherConfig::calldata();
    let rollup_cfg = TestRollupConfigBuilder::base_mainnet(&batcher_cfg).build();
    let mut env = DerivationEnv::new(rollup_cfg, batcher_cfg);

    for _ in 0..2 {
        let block = env.sequencer.build_next_block_with_single_transaction().await;
        env.submit_l2_blocks([block]).await;
    }

    env.verifier.initialize().await;
    for _ in 1..=2u64 {
        env.verifier.run_until_idle().await;
    }
    assert_eq!(env.verifier.l2_safe_number(), 2);

    env.verifier.act_l1_finalized_signal(env.harness.l1.block_info_at(1)).await;
    assert_eq!(env.verifier.l2_finalized_number(), 2);

    env.verifier.act_reset(env.harness.l2_genesis()).await;
    assert_eq!(env.verifier.l2_finalized_number(), 0);

    env.verifier.run_until_idle().await;

    assert_eq!(env.verifier.l2_safe_number(), 2);
    assert_eq!(
        env.verifier.l2_finalized_number(),
        2,
        "re-derived safe blocks should use the retained finalized L1 signal"
    );
}
