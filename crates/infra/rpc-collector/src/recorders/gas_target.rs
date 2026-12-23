use alloy_consensus::BlockHeader;
use alloy_network::{Ethereum, Network};
use alloy_primitives::Address;
use alloy_provider::RootProvider;
use anyhow::{Context, ensure};
use async_trait::async_trait;
use base_common_network::Base;

use crate::{ISystemConfig, MetricNames, Metrics, Recorder};

/// Reports the EIP-1559 elasticity and the gas target it implies for each L2 block.
#[derive(Debug, Clone)]
pub struct GasTargetRecorder {
    system_config: ISystemConfig::ISystemConfigInstance<RootProvider<Ethereum>>,
}

impl GasTargetRecorder {
    /// Creates a recorder reading the latest elasticity from the system config on L1.
    pub const fn new(l1: RootProvider<Ethereum>, system_config: Address) -> Self {
        Self { system_config: ISystemConfig::new(system_config, l1) }
    }
}

#[async_trait]
impl Recorder<Base> for GasTargetRecorder {
    fn name(&self) -> &'static str {
        "gas_target"
    }

    async fn record(
        &mut self,
        block: &<Base as Network>::BlockResponse,
        metrics: &Metrics,
    ) -> anyhow::Result<()> {
        let elasticity = self
            .system_config
            .eip1559Elasticity()
            .call()
            .await
            .context("failed to read EIP-1559 elasticity")?;
        ensure!(elasticity > 0, "EIP-1559 elasticity is zero");
        let elasticity = f64::from(elasticity);
        let target = block.header.gas_limit() as f64 / elasticity;
        metrics.gauge(MetricNames::BLOCK_GAS_TARGET, target, &[]);
        metrics.gauge(MetricNames::ELASTICITY, elasticity, &[]);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloy_consensus::Header;
    use alloy_primitives::U256;
    use alloy_sol_types::SolCall;
    use alloy_transport::mock::Asserter;

    use super::*;
    use crate::test_utils::{MetricsCapture, MockRpc, TestBlock};

    const SYSTEM_CONFIG: Address = Address::repeat_byte(0x12);

    async fn record(asserter: &Asserter) -> (anyhow::Result<()>, Vec<String>) {
        let capture = MetricsCapture::new();
        let block = TestBlock::l2_with(Header { gas_limit: 15, ..Default::default() }, vec![]);
        let result = GasTargetRecorder::new(MockRpc::provider(asserter), SYSTEM_CONFIG)
            .record(&block, &capture.metrics)
            .await;
        (result, capture.lines())
    }

    #[tokio::test]
    async fn divides_the_gas_limit_by_the_latest_elasticity() {
        let asserter = Asserter::new();
        MockRpc::push_output(&asserter, U256::from(2));
        let (result, lines) = record(&asserter).await;
        result.unwrap();
        assert_eq!(lines, ["base.gas.target:7.5|g", "base.elasticity:2|g"]);
        let input = ISystemConfig::eip1559ElasticityCall {}.abi_encode().into();
        assert_eq!(MockRpc::calls(&asserter), [(SYSTEM_CONFIG, input, "latest".to_string())]);
    }

    #[tokio::test]
    async fn emits_nothing_without_an_elasticity() {
        let asserter = Asserter::new();
        MockRpc::push_output(&asserter, U256::ZERO);
        asserter.push_failure_msg("unavailable");
        for expected in ["EIP-1559 elasticity is zero", "failed to read EIP-1559 elasticity"] {
            let (result, lines) = record(&asserter).await;
            assert_eq!(result.unwrap_err().to_string(), expected);
            assert!(lines.is_empty());
        }
    }
}
