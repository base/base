//! Shared test environment for Base Everest action tests.

use base_action_harness::{
    ActionL2Source, ActionTestHarness, Batcher, BatcherConfig, L1MinerConfig, L2Sequencer,
    SharedL1Chain, TestRollupConfigBuilder, TestRollupNode, VerifierPipeline,
};
use base_batcher_encoder::{DaType, EncoderConfig};
use base_common_consensus::{BaseBlock, BaseReceipt, BaseTxEnvelope};

/// L2 timestamp where the Everest fork activates in these tests.
pub(crate) const EVEREST_ACTIVATION_TIMESTAMP: u64 = 4;

/// Test environment preconfigured to cross the Base Everest activation at L2 block 2.
pub(crate) struct EverestTestEnv {
    /// Sequencer used to build Everest test blocks.
    pub(crate) sequencer: L2Sequencer,
    harness: ActionTestHarness,
    batcher_cfg: BatcherConfig,
    node: TestRollupNode<VerifierPipeline>,
    chain: SharedL1Chain,
    /// Chain id of the L2 these blocks are built for.
    pub(crate) chain_id: u64,
}

impl EverestTestEnv {
    /// Creates an environment with all forks through Jovian active at genesis
    /// and Base Everest active at timestamp 4.
    pub(crate) fn new() -> Self {
        let batcher_cfg = BatcherConfig {
            encoder: EncoderConfig { da_type: DaType::Calldata, ..EncoderConfig::default() },
            ..Default::default()
        };

        let rollup_cfg = TestRollupConfigBuilder::base_mainnet(&batcher_cfg)
            .through_isthmus()
            .with_jovian_at(0)
            .with_azul_at(0)
            .with_beryl_at(0)
            .with_cobalt_at(EVEREST_ACTIVATION_TIMESTAMP)
            .with_everest_at(EVEREST_ACTIVATION_TIMESTAMP)
            .build();
        let chain_id = rollup_cfg.l2_chain_id.id();
        let harness = ActionTestHarness::new(L1MinerConfig::default(), rollup_cfg);

        let l1_chain = SharedL1Chain::from_blocks(harness.l1.chain().to_vec());
        let mut sequencer = harness.create_l2_sequencer(l1_chain);

        let (node, chain) = harness.create_test_rollup_node_from_sequencer(
            &mut sequencer,
            SharedL1Chain::from_blocks(harness.l1.chain().to_vec()),
        );

        Self { sequencer, harness, batcher_cfg, node, chain, chain_id }
    }

    /// Batches the supplied L2 blocks, derives each one, and asserts the final safe head.
    pub(crate) async fn derive_blocks<const N: usize>(
        &mut self,
        blocks: [(BaseBlock, u64); N],
        expected_safe_head: u64,
    ) {
        let batcher = Batcher::new(
            ActionL2Source::new(),
            &self.harness.rollup_config,
            self.batcher_cfg.clone(),
        );
        self.node.initialize().await;

        for (block, i) in blocks {
            batcher.push_block(block);
            batcher.advance(&mut self.harness.l1).await;
            self.chain.push(self.harness.l1.tip().clone());
            let derived = self.node.run_until_idle().await;
            assert_eq!(derived, 1, "L1 block {i} should derive exactly one L2 block");
        }

        assert_eq!(
            self.node.l2_safe_number(),
            expected_safe_head,
            "all {expected_safe_head} L2 blocks must derive through the Everest boundary"
        );
    }

    /// Receipts of `block`, split into the leading deposits and the user transactions.
    pub(crate) fn receipts(&self, block: &BaseBlock) -> (Vec<BaseReceipt>, Vec<BaseReceipt>) {
        let deposit_count = block
            .body
            .transactions
            .iter()
            .take_while(|tx| matches!(tx, BaseTxEnvelope::Deposit(_)))
            .count();
        let mut receipts = self
            .sequencer
            .receipts_at(block.header.number)
            .unwrap_or_else(|| panic!("receipts must exist for L2 block {}", block.header.number));
        let user = receipts.split_off(deposit_count);
        (receipts, user)
    }
}

impl Default for EverestTestEnv {
    fn default() -> Self {
        Self::new()
    }
}
