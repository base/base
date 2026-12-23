use alloy_network::Ethereum;
use alloy_primitives::{Address, U256};
use alloy_provider::RootProvider;
use alloy_rpc_types_eth::Block;
use anyhow::Context;
use async_trait::async_trait;
use tracing::{debug, warn};

use crate::{
    IDisputeGameFactory, IFaultDisputeGame, IL2OutputOracle, MetricNames, Metrics, OutputSource,
    Recorder,
};

/// Reports the L2 block of the latest output proposal on L1.
#[derive(Debug, Clone)]
pub struct OutputRecorder {
    provider: RootProvider<Ethereum>,
    source: OutputSource,
}

impl OutputRecorder {
    /// Creates a recorder reading proposals from `source`.
    pub const fn new(provider: RootProvider<Ethereum>, source: OutputSource) -> Self {
        Self { provider, source }
    }

    /// Reads the latest proposed L2 block of an output oracle as of L1 block `number`.
    pub async fn latest_output(&self, oracle: Address, number: u64) -> anyhow::Result<U256> {
        IL2OutputOracle::new(oracle, &self.provider)
            .latestBlockNumber()
            .block(number.into())
            .call()
            .await
            .context("failed to read latest output block")
    }

    /// Reads the L2 block proposed by the latest dispute game of type `game_type` as of L1 block
    /// `number`, or `None` when there is no such game.
    pub async fn latest_game(
        &self,
        factory: Address,
        game_type: u32,
        number: u64,
    ) -> anyhow::Result<Option<U256>> {
        let factory = IDisputeGameFactory::new(factory, &self.provider);
        let count = factory
            .gameCount()
            .block(number.into())
            .call()
            .await
            .context("failed to read game count")?;
        let Some(last) = count.checked_sub(U256::ONE) else {
            debug!(block = number, "no dispute games found");
            return Ok(None);
        };
        let games = factory
            .findLatestGames(game_type, last, U256::ONE)
            .block(number.into())
            .call()
            .await
            .context("failed to find latest game")?;
        let Some(latest) = games.first() else {
            warn!(
                block = number,
                game_type,
                games = %count,
                "no dispute games of the configured type found"
            );
            return Ok(None);
        };
        let game = factory
            .gameAtIndex(latest.index)
            .block(number.into())
            .call()
            .await
            .context("failed to read game at index")?;
        IFaultDisputeGame::new(game.proxy, &self.provider)
            .l2SequenceNumber()
            .block(number.into())
            .call()
            .await
            .context("failed to read game L2 block")
            .map(Some)
    }
}

#[async_trait]
impl Recorder<Ethereum> for OutputRecorder {
    fn name(&self) -> &'static str {
        "output"
    }

    async fn record(&mut self, block: &Block, metrics: &Metrics) -> anyhow::Result<()> {
        let number = block.header.number;
        let latest = match self.source {
            OutputSource::DisputeGameFactory { factory, game_type } => {
                self.latest_game(factory, game_type, number).await?
            }
            OutputSource::OutputOracle(oracle) => Some(self.latest_output(oracle, number).await?),
        };
        if let Some(latest) = latest {
            metrics.gauge(MetricNames::OUTPUT_ORACLE_LATEST_BLOCK, f64::from(latest), &[]);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{B256, Bytes};
    use alloy_sol_types::SolCall;
    use alloy_transport::mock::Asserter;

    use super::*;
    use crate::test_utils::{MetricsCapture, MockRpc, TestBlock};

    const CONTRACT: Address = Address::repeat_byte(0x0f);
    const GAME: Address = Address::repeat_byte(0x9a);
    const GAMES: OutputSource =
        OutputSource::DisputeGameFactory { factory: CONTRACT, game_type: 621 };

    async fn record(asserter: &Asserter, source: OutputSource) -> anyhow::Result<Vec<String>> {
        let capture = MetricsCapture::new();
        OutputRecorder::new(MockRpc::provider(asserter), source)
            .record(&TestBlock::l1(10), &capture.metrics)
            .await?;
        Ok(capture.lines())
    }

    #[tokio::test]
    async fn reports_the_latest_oracle_output() {
        let asserter = Asserter::new();
        MockRpc::push_output(&asserter, U256::from(1234));
        assert_eq!(
            record(&asserter, OutputSource::OutputOracle(CONTRACT)).await.unwrap(),
            ["base.output.latest.block:1234|g"]
        );
        let input = IL2OutputOracle::latestBlockNumberCall {}.abi_encode().into();
        assert_eq!(MockRpc::calls(&asserter), [(CONTRACT, input, "0xa".to_string())]);
    }

    #[tokio::test]
    async fn reports_the_block_of_the_latest_game() {
        let asserter = Asserter::new();
        MockRpc::push_output(&asserter, U256::from(8));
        MockRpc::push_output(
            &asserter,
            vec![IDisputeGameFactory::GameSearchResult {
                index: U256::from(5),
                metadata: B256::ZERO,
                timestamp: 0,
                rootClaim: B256::ZERO,
                extraData: Bytes::new(),
            }],
        );
        MockRpc::push_output(&asserter, (621u32, 0u64, GAME));
        MockRpc::push_output(&asserter, U256::from(5678));
        assert_eq!(record(&asserter, GAMES).await.unwrap(), ["base.output.latest.block:5678|g"]);

        let search = IDisputeGameFactory::findLatestGamesCall {
            gameType: 621,
            start: U256::from(7),
            n: U256::ONE,
        };
        let at_index = IDisputeGameFactory::gameAtIndexCall { index: U256::from(5) };
        let expected = [
            (CONTRACT, IDisputeGameFactory::gameCountCall {}.abi_encode()),
            (CONTRACT, search.abi_encode()),
            (CONTRACT, at_index.abi_encode()),
            (GAME, IFaultDisputeGame::l2SequenceNumberCall {}.abi_encode()),
        ];
        assert_eq!(
            MockRpc::calls(&asserter),
            expected.map(|(to, input)| (to, input.into(), "0xa".to_string()))
        );
    }

    #[tokio::test]
    async fn emits_nothing_without_games_of_the_type() {
        let asserter = Asserter::new();
        MockRpc::push_output(&asserter, U256::ZERO);
        assert!(record(&asserter, GAMES).await.unwrap().is_empty());

        MockRpc::push_output(&asserter, U256::from(8));
        MockRpc::push_output(&asserter, Vec::<IDisputeGameFactory::GameSearchResult>::new());
        assert!(record(&asserter, GAMES).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn call_failures_are_errors() {
        let asserter = Asserter::new();
        asserter.push_failure_msg("unavailable");
        record(&asserter, OutputSource::OutputOracle(CONTRACT)).await.unwrap_err();
        asserter.push_failure_msg("unavailable");
        record(&asserter, GAMES).await.unwrap_err();
    }
}
