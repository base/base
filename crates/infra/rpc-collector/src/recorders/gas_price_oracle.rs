use alloy_consensus::BlockHeader;
use alloy_network::Network;
use alloy_provider::RootProvider;
use anyhow::Context;
use async_trait::async_trait;
use base_common_consensus::Predeploys;
use base_common_network::Base;

use crate::{IGasPriceOracle, MetricNames, Metrics, Recorder};

/// Reports the L1 fees known to the gas price oracle as of each L2 block.
#[derive(Debug, Clone)]
pub struct GasPriceOracleRecorder {
    oracle: IGasPriceOracle::IGasPriceOracleInstance<RootProvider<Base>, Base>,
}

impl GasPriceOracleRecorder {
    /// Creates a recorder reading the gas price oracle predeploy.
    pub const fn new(l2: RootProvider<Base>) -> Self {
        Self { oracle: IGasPriceOracle::new(Predeploys::GAS_PRICE_ORACLE, l2) }
    }
}

#[async_trait]
impl Recorder<Base> for GasPriceOracleRecorder {
    fn name(&self) -> &'static str {
        "gas_price_oracle"
    }

    async fn record(
        &mut self,
        block: &<Base as Network>::BlockResponse,
        metrics: &Metrics,
    ) -> anyhow::Result<()> {
        let number = block.header.number().into();
        let base_fee = self.oracle.l1BaseFee().block(number).call().await;
        if let Ok(fee) = &base_fee {
            metrics.gauge(MetricNames::L1_BASE_FEE, fee.into(), &[]);
        }
        let blob_base_fee = self.oracle.blobBaseFee().block(number).call().await;
        if let Ok(fee) = &blob_base_fee {
            metrics.gauge(MetricNames::L1_BLOB_BASE_FEE, fee.into(), &[]);
        }
        base_fee.context("failed to read L1 base fee")?;
        blob_base_fee.context("failed to read L1 blob base fee")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{B256, U256};
    use alloy_transport::mock::Asserter;
    use rstest::rstest;

    use super::*;
    use crate::test_utils::{L2Fixtures, MetricsCapture, MockRpc};

    #[rstest]
    #[case(Some(100), Some(200), &["base.l1.base.fee:100|g", "base.l1.blob.base.fee:200|g"])]
    #[case(None, Some(200), &["base.l1.blob.base.fee:200|g"])]
    #[case(Some(100), None, &["base.l1.base.fee:100|g"])]
    #[case(None, None, &[])]
    #[tokio::test]
    async fn reports_each_available_fee_at_the_block(
        #[case] base_fee: Option<u64>,
        #[case] blob_base_fee: Option<u64>,
        #[case] expected: &[&str],
    ) {
        let asserter = Asserter::new();
        let capture = MetricsCapture::new();
        for fee in [base_fee, blob_base_fee] {
            match fee {
                Some(fee) => asserter.push_success(&B256::from(U256::from(fee))),
                None => asserter.push_failure_msg("unavailable"),
            }
        }
        let mut block = L2Fixtures::block(4, vec![]);
        block.header.inner.inner.number = 10;

        let result = GasPriceOracleRecorder::new(MockRpc::provider(&asserter))
            .record(&block, &capture.metrics)
            .await;

        assert_eq!(result.is_ok(), base_fee.is_some() && blob_base_fee.is_some());
        assert_eq!(capture.lines(), expected);
        for _ in 0..2 {
            let (to, block) = MockRpc::pop_call(&asserter);
            assert_eq!(to, Predeploys::GAS_PRICE_ORACLE);
            assert_eq!(block, "0xa");
        }
    }
}
