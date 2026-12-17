//! Base transaction tests across the Base Everest boundary.
use alloy_consensus::TxReceipt;
use base_common_consensus::BaseReceipt;

use crate::env::{base_tx_user_tx, everest_env, user_tx_receipt};

#[tokio::test]
async fn base_tx_executes_and_derives_at_everest() {
    let mut env = everest_env();

    // Block 1 has timestamp 2, before Everest.
    let pre_everest = env.sequencer.build_empty_block().await;

    // Block 2 has timestamp 4, exactly when Everest activates.
    let tx = base_tx_user_tx(env.harness.rollup_config.l2_chain_id.id(), 0);
    let everest_block = env.sequencer.build_next_block_with_transactions(vec![tx]).await;

    // The Base transaction must produce a successful account-abstraction
    // receipt with a single committed call phase.
    let receipt = user_tx_receipt(&env.sequencer, &everest_block, 0);
    let BaseReceipt::Base(receipt) = receipt else {
        panic!("expected a Base transaction receipt");
    };
    assert!(receipt.inner.status());
    assert_eq!(receipt.committed_phases, 1);

    // Send both blocks through the batcher and verifier, asserting the verifier
    // re-derives them with matching state.
    env.verifier.initialize().await;
    env.derive_blocks([pre_everest, everest_block]).await;
    assert_eq!(
        env.verifier.l2_safe_number(),
        2,
        "all 2 L2 blocks must derive through the Everest boundary"
    );
}
