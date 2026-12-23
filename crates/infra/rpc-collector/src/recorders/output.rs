use alloy_network::Ethereum;
use alloy_primitives::{Address, U256};
use alloy_provider::RootProvider;
use alloy_rpc_types_eth::Block;
use anyhow::Context;
use async_trait::async_trait;
use tracing::debug;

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
    /// Game type searched for in the dispute game factory.
    pub const GAME_TYPE: u32 = 0;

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
            .context("failed to call latestBlockNumber")
    }

    /// Reads the L2 block proposed by the latest dispute game as of L1 block `number`, or `None`
    /// when there is no game.
    pub async fn latest_game(&self, factory: Address, number: u64) -> anyhow::Result<Option<U256>> {
        let factory = IDisputeGameFactory::new(factory, &self.provider);
        let count = factory
            .gameCount()
            .block(number.into())
            .call()
            .await
            .context("failed to call gameCount")?;
        let Some(last) = count.checked_sub(U256::ONE) else {
            return Ok(None);
        };
        let games = factory
            .findLatestGames(Self::GAME_TYPE, last, U256::ONE)
            .block(number.into())
            .call()
            .await
            .context("failed to call findLatestGames")?;
        let Some(latest) = games.first() else {
            return Ok(None);
        };
        let game = factory
            .gameAtIndex(latest.index)
            .block(number.into())
            .call()
            .await
            .context("failed to call gameAtIndex")?;
        IFaultDisputeGame::new(game.proxy, &self.provider)
            .l2BlockNumber()
            .block(number.into())
            .call()
            .await
            .context("failed to call l2BlockNumber")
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
            OutputSource::DisputeGameFactory(factory) => self.latest_game(factory, number).await?,
            OutputSource::OutputOracle(oracle) => Some(self.latest_output(oracle, number).await?),
        };
        match latest {
            Some(latest) => {
                metrics.gauge(MetricNames::OUTPUT_ORACLE_LATEST_BLOCK, f64::from(latest), &[]);
            }
            None => debug!(block = number, "no dispute games found"),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{B256, Bytes};
    use alloy_rpc_types_eth::Header;
    use alloy_sol_types::{SolCall, SolValue};
    use alloy_transport::mock::Asserter;
    use serde_json::Value;

    use super::*;
    use crate::test_utils::{MetricsCapture, MockRpc};

    const CONTRACT: Address = Address::repeat_byte(0x0f);
    const GAME: Address = Address::repeat_byte(0x9a);

    async fn record(asserter: &Asserter, source: OutputSource) -> anyhow::Result<Vec<String>> {
        let capture = MetricsCapture::new();
        let mut header: Header = Header::default();
        header.inner.number = 10;
        OutputRecorder::new(MockRpc::provider(asserter), source)
            .record(&Block::empty(header), &capture.metrics)
            .await?;
        Ok(capture.lines())
    }

    fn push(asserter: &Asserter, output: impl SolValue) {
        asserter.push_success(&Bytes::from(output.abi_encode()));
    }

    /// Contract, calldata and block of each call made.
    fn calls(asserter: &Asserter) -> Vec<(Address, Bytes, String)> {
        asserter
            .take_requests()
            .iter()
            .map(|request| {
                let params: Value = serde_json::from_str(request.params().unwrap().get()).unwrap();
                (
                    params[0]["to"].as_str().unwrap().parse().unwrap(),
                    params[0]["input"].as_str().unwrap().parse().unwrap(),
                    params[1].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn reports_the_latest_oracle_output() {
        let asserter = Asserter::new();
        push(&asserter, U256::from(1234));
        assert_eq!(
            record(&asserter, OutputSource::OutputOracle(CONTRACT)).await.unwrap(),
            ["base.output.latest.block:1234|g"]
        );
        let input = IL2OutputOracle::latestBlockNumberCall {}.abi_encode().into();
        assert_eq!(calls(&asserter), [(CONTRACT, input, "0xa".to_string())]);
    }

    #[tokio::test]
    async fn reports_the_block_of_the_latest_game() {
        let asserter = Asserter::new();
        push(&asserter, U256::from(8));
        push(
            &asserter,
            vec![IDisputeGameFactory::GameSearchResult {
                index: U256::from(5),
                metadata: B256::ZERO,
                timestamp: 0,
                rootClaim: B256::ZERO,
                extraData: Bytes::new(),
            }],
        );
        push(&asserter, (0u32, 0u64, GAME));
        push(&asserter, U256::from(5678));
        assert_eq!(
            record(&asserter, OutputSource::DisputeGameFactory(CONTRACT)).await.unwrap(),
            ["base.output.latest.block:5678|g"]
        );

        let search = IDisputeGameFactory::findLatestGamesCall {
            gameType: 0,
            start: U256::from(7),
            n: U256::ONE,
        };
        let at_index = IDisputeGameFactory::gameAtIndexCall { index: U256::from(5) };
        let expected = [
            (CONTRACT, IDisputeGameFactory::gameCountCall {}.abi_encode()),
            (CONTRACT, search.abi_encode()),
            (CONTRACT, at_index.abi_encode()),
            (GAME, IFaultDisputeGame::l2BlockNumberCall {}.abi_encode()),
        ];
        assert_eq!(
            calls(&asserter),
            expected.map(|(to, input)| (to, input.into(), "0xa".to_string()))
        );
    }

    #[tokio::test]
    async fn emits_nothing_without_games() {
        let source = OutputSource::DisputeGameFactory(CONTRACT);
        let asserter = Asserter::new();
        push(&asserter, U256::ZERO);
        assert!(record(&asserter, source).await.unwrap().is_empty());

        push(&asserter, U256::from(8));
        push(&asserter, Vec::<IDisputeGameFactory::GameSearchResult>::new());
        assert!(record(&asserter, source).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn call_failures_are_errors() {
        let asserter = Asserter::new();
        asserter.push_failure_msg("unavailable");
        record(&asserter, OutputSource::OutputOracle(CONTRACT)).await.unwrap_err();
        asserter.push_failure_msg("unavailable");
        record(&asserter, OutputSource::DisputeGameFactory(CONTRACT)).await.unwrap_err();
    }
}
