use alloy_consensus::BlockHeader;
use alloy_network::Network;
use alloy_provider::RootProvider;
use anyhow::Context;
use async_trait::async_trait;
use base_common_consensus::Predeploys;
use base_common_network::Base;

use crate::{IL1Block, MetricNames, Metrics, Recorder};

/// Reports the data availability footprint gas scalar active as of each L2 block.
#[derive(Debug, Clone)]
pub struct DaFootprintScalarRecorder {
    l1_block: IL1Block::IL1BlockInstance<RootProvider<Base>, Base>,
}

impl DaFootprintScalarRecorder {
    /// Creates a recorder reading the L1 block predeploy.
    pub const fn new(l2: RootProvider<Base>) -> Self {
        Self { l1_block: IL1Block::new(Predeploys::L1_BLOCK_INFO, l2) }
    }
}

#[async_trait]
impl Recorder<Base> for DaFootprintScalarRecorder {
    fn name(&self) -> &'static str {
        "da_footprint_scalar"
    }

    async fn record(
        &mut self,
        block: &<Base as Network>::BlockResponse,
        metrics: &Metrics,
    ) -> anyhow::Result<()> {
        let scalar = self
            .l1_block
            .daFootprintGasScalar()
            .block(block.header.number().into())
            .call()
            .await
            .context("failed to read DA footprint gas scalar")?;
        metrics.gauge(MetricNames::DA_FOOTPRINT_GAS_SCALAR, scalar.into(), &[]);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::U256;
    use alloy_sol_types::SolCall;
    use alloy_transport::mock::Asserter;

    use super::*;
    use crate::test_utils::{MetricsCapture, MockRpc, TestBlock};

    #[tokio::test]
    async fn reports_the_scalar_at_the_block() {
        let asserter = Asserter::new();
        let capture = MetricsCapture::new();
        MockRpc::push_output(&asserter, U256::from(400));
        DaFootprintScalarRecorder::new(MockRpc::provider(&asserter))
            .record(&TestBlock::l2(10, 0), &capture.metrics)
            .await
            .unwrap();
        assert_eq!(capture.lines(), ["base.gas.dafootprintscalar:400|g"]);
        let input = IL1Block::daFootprintGasScalarCall {}.abi_encode().into();
        let expected = (Predeploys::L1_BLOCK_INFO, input, "0xa".to_string());
        assert_eq!(MockRpc::calls(&asserter), [expected]);
    }
}
