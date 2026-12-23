use std::collections::VecDeque;

use alloy_consensus::BlockHeader;
use alloy_network::{BlockResponse, Network, primitives::HeaderResponse};
use alloy_primitives::B256;
use alloy_provider::RootProvider;
use anyhow::Context;
use async_trait::async_trait;
use tracing::warn;

use crate::{MetricNames, Metrics, Recorder, Rpc};

/// Reports the depth of each reorg, detected when a block does not extend the previous one.
#[derive(Debug, Clone)]
pub struct ReorgRecorder<N: Network> {
    provider: RootProvider<N>,
    /// Hashes of the latest consecutive blocks, oldest first.
    hashes: VecDeque<B256>,
}

impl<N: Network> ReorgRecorder<N> {
    /// Blocks remembered, and so the largest depth reported.
    pub const MAX_HASHES: usize = 10_000;

    /// Creates a recorder without history.
    pub const fn new(provider: RootProvider<N>) -> Self {
        Self { provider, hashes: VecDeque::new() }
    }

    /// Appends the hash of the next block, forgetting the oldest one when full.
    pub fn remember(&mut self, hash: B256) {
        self.hashes.push_back(hash);
        if self.hashes.len() > Self::MAX_HASHES {
            self.hashes.pop_front();
        }
    }

    /// Counts the remembered blocks below `number` that were replaced and stores their new hashes.
    /// Returns the length of the history if no remembered block is still canonical. The first
    /// header that cannot be fetched ends the walk with an error.
    pub async fn replaced_blocks(&mut self, number: u64) -> anyhow::Result<usize> {
        let ancestors = (0..number).rev().zip(self.hashes.iter_mut().rev());
        for (depth, (ancestor, known)) in ancestors.enumerate() {
            let hash = Rpc::header(&self.provider, ancestor.into())
                .await
                .with_context(|| format!("failed to fetch header of block {ancestor}"))?
                .hash();
            if hash == *known {
                return Ok(depth);
            }
            *known = hash;
        }
        Ok(self.hashes.len())
    }
}

#[async_trait]
impl<N: Network> Recorder<N> for ReorgRecorder<N> {
    fn name(&self) -> &'static str {
        "reorg"
    }

    async fn record(&mut self, block: &N::BlockResponse, metrics: &Metrics) -> anyhow::Result<()> {
        let header = block.header();
        let parent = self.hashes.back().copied();
        let Some(old_parent) = parent.filter(|parent| *parent != header.parent_hash()) else {
            self.remember(header.hash());
            return Ok(());
        };

        let depth = self.replaced_blocks(header.number()).await;
        // The history must stay consecutive even when the depth is unknown.
        self.remember(header.hash());
        let depth = depth.context("failed to measure reorg depth")?;
        warn!(
            depth,
            block = header.number(),
            hash = %header.hash(),
            new_parent = %header.parent_hash(),
            old_parent = %old_parent,
            "reorg detected"
        );
        metrics.histogram(MetricNames::REORG_DEPTH, depth as f64, &[]);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloy_network::Ethereum;
    use alloy_rpc_types_eth::{Block, Header};
    use alloy_transport::mock::Asserter;

    use super::*;
    use crate::test_utils::{MetricsCapture, MockRpc};

    /// `fork` tells apart blocks with the same parent.
    fn block(number: u64, parent_hash: B256, fork: u64) -> Block {
        let header =
            alloy_consensus::Header { number, parent_hash, gas_limit: fork, ..Default::default() };
        Block::empty(Header::new(header))
    }

    async fn record(recorder: &mut ReorgRecorder<Ethereum>, blocks: &[&Block]) -> Vec<String> {
        let capture = MetricsCapture::new();
        for block in blocks {
            recorder.record(block, &capture.metrics).await.unwrap();
        }
        capture.lines()
    }

    #[tokio::test]
    async fn consecutive_blocks_are_not_a_reorg() {
        let asserter = Asserter::new();
        let mut recorder = ReorgRecorder::new(MockRpc::provider(&asserter));
        let first = block(10, B256::ZERO, 0);
        let second = block(11, first.header.hash, 0);
        let third = block(12, second.header.hash, 0);
        assert!(record(&mut recorder, &[&first, &second, &third]).await.is_empty());
        assert!(MockRpc::requests(&asserter).is_empty());
    }

    #[tokio::test]
    async fn reports_depth_and_follows_the_new_chain() {
        let asserter = Asserter::new();
        let mut recorder = ReorgRecorder::new(MockRpc::provider(&asserter));
        let first = block(10, B256::ZERO, 0);
        let second = block(11, first.header.hash, 0);
        let new_second = block(11, first.header.hash, 1);
        let new_third = block(12, new_second.header.hash, 1);
        asserter.push_success(&new_second);
        asserter.push_success(&first);
        assert_eq!(
            record(&mut recorder, &[&first, &second, &new_third]).await,
            ["base.reorg.depth:1|h"]
        );

        // Only block 12 is replaced: the walk must recognise the new block 11.
        let newer_third = block(12, new_second.header.hash, 2);
        let fourth = block(13, newer_third.header.hash, 2);
        asserter.push_success(&newer_third);
        asserter.push_success(&new_second);
        assert_eq!(record(&mut recorder, &[&fourth]).await, ["base.reorg.depth:1|h"]);
    }

    #[tokio::test]
    async fn a_failed_header_fetch_stops_the_walk_without_reporting_a_depth() {
        let asserter = Asserter::new();
        let mut recorder = ReorgRecorder::new(MockRpc::provider(&asserter));
        let capture = MetricsCapture::new();
        let first = block(10, B256::ZERO, 0);
        let second = block(11, first.header.hash, 0);
        record(&mut recorder, &[&first, &second]).await;

        let new_third = block(12, B256::repeat_byte(1), 1);
        asserter.push_failure_msg("unavailable");
        recorder.record(&new_third, &capture.metrics).await.unwrap_err();
        assert!(capture.lines().is_empty());
        assert_eq!(MockRpc::requests(&asserter).len(), 1);

        // The next reorg is still measured against the right heights.
        let newer_third = block(12, B256::repeat_byte(1), 2);
        let fourth = block(13, newer_third.header.hash, 2);
        asserter.push_success(&newer_third);
        asserter.push_success(&second);
        assert_eq!(record(&mut recorder, &[&fourth]).await, ["base.reorg.depth:1|h"]);
    }

    #[tokio::test]
    async fn a_reorg_to_genesis_reports_the_whole_history() {
        let asserter = Asserter::new();
        let mut recorder = ReorgRecorder::new(MockRpc::provider(&asserter));
        let genesis = block(0, B256::ZERO, 0);
        let first = block(1, genesis.header.hash, 0);
        let new_genesis = block(0, B256::ZERO, 1);
        let new_first = block(1, new_genesis.header.hash, 1);
        asserter.push_success(&new_first);
        asserter.push_success(&new_genesis);
        assert_eq!(
            record(&mut recorder, &[&genesis, &first, &block(2, new_first.header.hash, 1)]).await,
            ["base.reorg.depth:2|h"]
        );
    }

    #[tokio::test]
    async fn history_is_bounded() {
        let asserter = Asserter::new();
        let mut recorder = ReorgRecorder::new(MockRpc::provider(&asserter));
        let history = ReorgRecorder::<Ethereum>::MAX_HASHES as u64;
        let blocks = history + 5;
        let mut parent = B256::ZERO;
        for number in 0..blocks {
            let block = block(number, parent, 0);
            parent = block.header.hash;
            assert!(record(&mut recorder, &[&block]).await.is_empty());
        }
        for number in (0..blocks).rev().take(history as usize) {
            asserter.push_success(&block(number, B256::ZERO, 1));
        }
        assert_eq!(
            record(&mut recorder, &[&block(blocks, B256::ZERO, 1)]).await,
            ["base.reorg.depth:10000|h"]
        );
    }
}
