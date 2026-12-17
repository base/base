use alloy_primitives::{Bytes, TxKind, U256};
use base_common_consensus::{BaseBlock, BaseReceipt, BaseTxEnvelope};
use base_common_genesis::RollupConfig;
use base_protocol::BlockInfo;

use crate::{
    ActionL2Source, ActionTestHarness, Batcher, BatcherConfig, L1MinerConfig, L2Sequencer,
    SharedL1Chain, TestRollupNode, VerifierPipeline,
};

/// The standard topology of a derivation test: one sequencer, one batcher and one verifier.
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
/// Tests with another topology, such as several verifiers or a sequencer reading a modified L1
/// view, build those actors from [`harness`](Self::harness) directly. So do tests on rollup
/// configs whose batcher config production would refuse, such as pre-Fjord configs with legacy
/// zlib fixtures, because [`Batcher::new`] panics on them.
#[derive(Debug)]
pub struct DerivationEnv {
    /// The L1 miner and the rollup config shared by every actor.
    pub harness: ActionTestHarness,
    /// The config of [`batcher`](Self::batcher), for tests that build more batchers.
    pub batcher_cfg: BatcherConfig,
    /// A persistent batcher posting to the harness's L1 miner, starting from L2 genesis.
    pub batcher: Batcher,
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
    /// Spawns the batcher's background `BatchDriver` task, so it must be called from within a
    /// Tokio runtime.
    pub fn new(rollup_config: RollupConfig, batcher_cfg: BatcherConfig) -> Self {
        Self::from_harness(
            ActionTestHarness::new(L1MinerConfig::default(), rollup_config),
            batcher_cfg,
        )
    }

    /// Creates the actors on an existing harness, snapshotting its current L1 chain.
    ///
    /// Spawns the batcher's background `BatchDriver` task, so it must be called from within a
    /// Tokio runtime.
    pub fn from_harness(harness: ActionTestHarness, batcher_cfg: BatcherConfig) -> Self {
        let mut sequencer =
            harness.create_l2_sequencer(SharedL1Chain::from_blocks(harness.l1.chain().to_vec()));
        let (verifier, chain) = harness.create_test_rollup_node_from_sequencer(
            &mut sequencer,
            SharedL1Chain::from_blocks(harness.l1.chain().to_vec()),
        );
        let batcher =
            Batcher::new(ActionL2Source::new(), &harness.rollup_config, batcher_cfg.clone());
        Self { harness, batcher_cfg, batcher, sequencer, verifier, chain }
    }

    /// Batches `blocks` with a fresh batcher built from [`batcher_cfg`](Self::batcher_cfg),
    /// mines the L1 block carrying them, pushes it to [`chain`](Self::chain) and returns it.
    pub async fn submit_l2_blocks(
        &mut self,
        blocks: impl IntoIterator<Item = BaseBlock>,
    ) -> BlockInfo {
        self.harness.submit_l2_blocks(&self.chain, self.batcher_cfg.clone(), blocks).await
    }

    /// Batches `block` with [`batcher`](Self::batcher), mines the L1 block carrying the batch
    /// and pushes it to [`chain`](Self::chain).
    pub async fn batch_and_mine(&mut self, block: BaseBlock) {
        self.batcher.push_block(block);
        self.batcher.advance(&mut self.harness.l1).await;
        self.chain.push(self.harness.l1.tip().clone());
    }

    /// Batches and mines `block` like [`batch_and_mine`](Self::batch_and_mine), then runs the
    /// verifier until idle and returns the number of L2 blocks it derived.
    pub async fn mine_and_derive(&mut self, block: BaseBlock) -> usize {
        self.batch_and_mine(block).await;
        self.verifier.run_until_idle().await
    }

    /// Initializes the verifier, then mines and derives each block in its own L1 block.
    ///
    /// Asserts that every L1 block derives exactly one L2 block and that the safe head ends at
    /// `expected_safe_head`. `boundary` names the upgrade the blocks cross, for the message.
    pub async fn derive_blocks(
        &mut self,
        blocks: impl IntoIterator<Item = BaseBlock>,
        expected_safe_head: u64,
        boundary: &str,
    ) {
        self.verifier.initialize().await;

        for (i, block) in (1u64..).zip(blocks) {
            let derived = self.mine_and_derive(block).await;
            assert_eq!(derived, 1, "L1 block {i} should derive exactly one L2 block");
        }

        assert_eq!(
            self.verifier.l2_safe_number(),
            expected_safe_head,
            "all {expected_safe_head} L2 blocks must derive through the {boundary} boundary"
        );
    }

    /// Creates and signs a transaction from the sequencer's test account.
    pub fn create_tx(
        &self,
        to: TxKind,
        input: Bytes,
        value: U256,
        gas_limit: u64,
    ) -> BaseTxEnvelope {
        let account = self.sequencer.test_account();
        let mut account = account.lock().expect("test account lock");
        account.create_tx(self.harness.rollup_config.l2_chain_id.id(), to, input, value, gas_limit)
    }

    /// Returns the receipts of `block`, split into its leading deposits and its user
    /// transactions.
    pub fn receipts(&self, block: &BaseBlock) -> (Vec<BaseReceipt>, Vec<BaseReceipt>) {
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

    /// Returns the receipt of the user transaction at `user_tx_index` in `block`.
    pub fn user_tx_receipt(&self, block: &BaseBlock, user_tx_index: usize) -> BaseReceipt {
        self.receipts(block)
            .1
            .into_iter()
            .nth(user_tx_index)
            .unwrap_or_else(|| panic!("user tx receipt {user_tx_index} must exist"))
    }
}
