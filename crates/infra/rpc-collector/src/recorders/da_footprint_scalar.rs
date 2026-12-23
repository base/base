use alloy_network::Network;
use alloy_provider::RootProvider;
use anyhow::Context;
use async_trait::async_trait;
use base_common_consensus::Predeploys;
use base_common_network::Base;

use crate::{IL1Block, MetricNames, Metrics, Recorder};

/// Reports the active data availability footprint gas scalar with each L2 block.
#[derive(Debug, Clone)]
pub struct DaFootprintScalarRecorder {
    l1_block: IL1Block::IL1BlockInstance<RootProvider<Base>, Base>,
}

impl DaFootprintScalarRecorder {
    /// Creates a recorder reading the latest scalar from the L1 block predeploy.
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
        _: &<Base as Network>::BlockResponse,
        metrics: &Metrics,
    ) -> anyhow::Result<()> {
        let scalar = self
            .l1_block
            .daFootprintGasScalar()
            .call()
            .await
            .context("failed to read DA footprint gas scalar")?;
        metrics.gauge(MetricNames::DA_FOOTPRINT_GAS_SCALAR, scalar.into(), &[]);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{B256, U256};
    use alloy_transport::mock::Asserter;

    use super::*;
    use crate::test_utils::{L2Fixtures, MetricsCapture, MockRpc};

    #[tokio::test]
    async fn reports_the_latest_scalar() {
        let asserter = Asserter::new();
        let capture = MetricsCapture::new();
        asserter.push_success(&B256::from(U256::from(400)));
        DaFootprintScalarRecorder::new(MockRpc::provider(&asserter))
            .record(&L2Fixtures::block(4, vec![]), &capture.metrics)
            .await
            .unwrap();
        assert_eq!(capture.lines(), ["base.gas.dafootprintscalar:400|g"]);
        let (to, block) = MockRpc::pop_call(&asserter);
        assert_eq!(to, Predeploys::L1_BLOCK_INFO);
        assert_eq!(block, "latest");
    }
}
