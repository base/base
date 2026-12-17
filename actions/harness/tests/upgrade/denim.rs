//! Action tests for derivation across the Denim block cadence.

use base_action_harness::{BatcherConfig, DerivationEnv, TestRollupConfigBuilder};
use base_common_genesis::{BaseUpgradeConfig, UpgradeConfig};

/// A historical Span fixture may derive its pre-Denim prefix, but the cached
/// tail must be discarded before the first Denim block. Resubmitting that tail
/// through the production `SingleBatch` batcher must derive across Denim's 200ms
/// block cadence.
#[tokio::test]
async fn span_batch_stops_at_denim_and_recovers_with_single_batches() {
    let batcher_cfg = BatcherConfig::calldata();
    let upgrades = UpgradeConfig {
        regolith_time: Some(0),
        canyon_time: Some(0),
        delta_time: Some(0),
        ecotone_time: Some(0),
        fjord_time: Some(0),
        granite_time: Some(0),
        holocene_time: Some(0),
        isthmus_time: Some(0),
        jovian_time: Some(0),
        base: BaseUpgradeConfig {
            azul: Some(0),
            beryl: Some(0),
            cobalt: Some(0),
            denim: Some(6),
            ..Default::default()
        },
        ..Default::default()
    };
    let rollup_cfg =
        TestRollupConfigBuilder::base_mainnet(&batcher_cfg).with_upgrades(upgrades).build();
    assert_eq!(
        (3..=8).map(|number| rollup_cfg.l2_block_timestamp_parts(number)).collect::<Vec<_>>(),
        vec![(6, 0), (6, 200), (6, 400), (6, 600), (6, 800), (7, 0)]
    );
    let mut env = DerivationEnv::new(rollup_cfg, batcher_cfg);

    let blocks = env.sequencer.build_next_blocks_with_single_transactions(8).await;

    env.harness
        .submit_span_batch_brotli_calldata(&env.batcher_cfg, &blocks, 100)
        .expect("span fixture submission");
    env.chain.push(env.harness.l1.tip().clone());

    env.verifier.initialize().await;
    env.verifier.run_until_idle().await;
    assert_eq!(
        env.verifier.l2_safe_number(),
        2,
        "only blocks before Denim activation at block 3 may derive from the span"
    );

    let tail = blocks.into_iter().skip(2);
    env.harness.submit_l2_blocks(&env.chain, env.batcher_cfg.clone(), tail).await;

    let recovered = env.verifier.run_until_idle().await;
    assert_eq!(recovered, 6, "the SingleBatch path must recover all post-Denim blocks");
    assert_eq!(env.verifier.l2_safe_number(), 8, "safe head must advance across Denim");
}
