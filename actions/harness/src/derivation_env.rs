use base_common_consensus::BaseBlock;
use base_common_genesis::RollupConfig;
use base_protocol::BlockInfo;

use crate::{
    ActionL2Source, ActionTestHarness, Batcher, BatcherConfig, L1MinerConfig, L2Sequencer,
    SharedL1Chain, TestRollupNode, VerifierPipeline,
};

/// The standard topology of a derivation test: one sequencer and one verifier.
///
/// Construction wires the actors most derivation tests repeat by hand. The sequencer and the
/// verifier each get their own snapshot of the harness's L1 chain at that moment:
///
/// - The sequencer keeps its snapshot, so it picks L1 origins only from the L1 blocks that
///   existed when the environment was created. Mine L1 blocks on [`harness`](Self::harness)
///   before calling [`from_harness`](Self::from_harness) to give the sequencer later epochs.
/// - [`chain`](Self::chain) is the verifier's view of L1. It grows only when a test pushes
///   mined blocks to it, which lets tests decide exactly when the verifier sees each block.
///
/// The verifier shares the sequencer's block-hash registry and gossip channel, and is not
/// initialized; tests call `env.verifier.initialize().await` once their setup is done.
///
/// Batches go to L1 through [`submit_l2_blocks`](Self::submit_l2_blocks), which uses a
/// one-shot batcher per call. Tests that drive one batcher across several frames or L1 blocks
/// get it from [`create_batcher`](Self::create_batcher).
///
/// Tests with another topology, such as several verifiers or a sequencer reading a modified L1
/// view, build those actors from [`harness`](Self::harness) directly.
#[derive(Debug)]
pub struct DerivationEnv {
    /// The L1 miner and the rollup config shared by every actor.
    pub harness: ActionTestHarness,
    /// The config of the batchers this environment creates.
    pub batcher_cfg: BatcherConfig,
    /// The sequencer building L2 blocks from L2 genesis.
    pub sequencer: L2Sequencer,
    /// The verifier deriving L2 blocks from [`chain`](Self::chain).
    pub verifier: TestRollupNode<VerifierPipeline>,
    /// The L1 chain the verifier reads.
    pub chain: SharedL1Chain,
}

impl DerivationEnv {
    /// Creates the actors on a fresh harness with a default [`L1MinerConfig`].
    ///
    /// `batcher_cfg` must use the batcher and inbox addresses `rollup_config` was built with.
    pub fn new(rollup_config: RollupConfig, batcher_cfg: BatcherConfig) -> Self {
        Self::from_harness(
            ActionTestHarness::new(L1MinerConfig::default(), rollup_config),
            batcher_cfg,
        )
    }

    /// Creates the actors on an existing harness, snapshotting its current L1 chain.
    pub fn from_harness(harness: ActionTestHarness, batcher_cfg: BatcherConfig) -> Self {
        let mut sequencer =
            harness.create_l2_sequencer(SharedL1Chain::from_blocks(harness.l1.chain().to_vec()));
        let (verifier, chain) = harness.create_test_rollup_node_from_sequencer(
            &mut sequencer,
            SharedL1Chain::from_blocks(harness.l1.chain().to_vec()),
        );
        Self { harness, batcher_cfg, sequencer, verifier, chain }
    }

    /// Creates a batcher for [`batcher_cfg`](Self::batcher_cfg) that starts from L2 genesis.
    ///
    /// The batcher spawns its background `BatchDriver` task, so this must be called from
    /// within a Tokio runtime.
    pub fn create_batcher(&self) -> Batcher {
        Batcher::new(ActionL2Source::new(), &self.harness.rollup_config, self.batcher_cfg.clone())
    }

    /// Batches `blocks` with a one-shot batcher, mines the L1 block carrying them, pushes it to
    /// [`chain`](Self::chain) and returns it.
    pub async fn submit_l2_blocks(
        &mut self,
        blocks: impl IntoIterator<Item = BaseBlock>,
    ) -> BlockInfo {
        self.harness.submit_l2_blocks(&self.chain, self.batcher_cfg.clone(), blocks).await
    }

    /// Submits `block` in its own L1 block, then runs the verifier until idle and returns the
    /// number of L2 blocks it derived.
    pub async fn mine_and_derive(&mut self, block: BaseBlock) -> usize {
        self.submit_l2_blocks([block]).await;
        self.verifier.run_until_idle().await
    }

    /// Submits and derives each block in its own L1 block, asserting that every L1 block
    /// derives exactly one L2 block.
    pub async fn derive_blocks(&mut self, blocks: impl IntoIterator<Item = BaseBlock>) {
        for block in blocks {
            let derived = self.mine_and_derive(block).await;
            let l1_number = self.harness.l1.latest_number();
            assert_eq!(derived, 1, "L1 block {l1_number} should derive exactly one L2 block");
        }
    }
}
