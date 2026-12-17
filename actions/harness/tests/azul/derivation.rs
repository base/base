//! Derivation test across the Base Azul activation boundary.

use base_action_harness::{BatcherConfig, DerivationEnv, TestRollupConfigBuilder};

/// Derives 4 L2 blocks across the Base Azul activation boundary (ts=4, block 2)
/// and asserts each block includes 1 user transaction.
#[tokio::test]
async fn azul_derivation_crosses_activation_boundary() {
    let batcher_cfg = BatcherConfig::calldata();

    // All inherited rollup forks through Jovian active from genesis; Base Azul at ts=4.
    // With block_time=2 and L2 genesis at ts=0:
    //   block 1 → ts=2  (pre-Base Azul)
    //   block 2 → ts=4  (first Base Azul block)
    //   block 3 → ts=6  (post-Base Azul)
    //   block 4 → ts=8  (post-Base Azul)
    let base_azul_time = 4u64;
    let rollup_cfg = TestRollupConfigBuilder::base_mainnet(&batcher_cfg)
        .through_isthmus()
        .with_jovian_at(0)
        .with_azul_at(base_azul_time)
        .build();
    let mut env = DerivationEnv::new(rollup_cfg, batcher_cfg);
    env.verifier.initialize().await;

    for i in 1..=4u64 {
        let block = env.sequencer.build_next_block_with_single_transaction().await;
        let derived = env.mine_and_derive(block).await;
        assert_eq!(derived, 1, "L1 block {i} should derive exactly one L2 block");

        let block = env.verifier.derived_block(i).expect("derived block must be recorded");
        assert_eq!(block.user_tx_count, 1, "L2 block {i} should contain 1 user transaction");
    }

    assert_eq!(
        env.verifier.l2_safe().block_info.number,
        4,
        "safe head should advance past the Base Azul activation boundary"
    );
}
