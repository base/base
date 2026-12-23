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
        let base_fee = self.oracle.l1BaseFee().block(number);
        let blob_base_fee = self.oracle.blobBaseFee().block(number);
        let (base_fee, blob_base_fee) = tokio::join!(base_fee.call(), blob_base_fee.call());
        if let Ok(fee) = &base_fee {
            metrics.gauge(MetricNames::L1_BASE_FEE, fee.into(), &[]);
        }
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
    use alloy_primitives::U256;
    use alloy_sol_types::SolCall;
    use alloy_transport::mock::Asserter;
    use rstest::rstest;

    use super::*;
    use crate::test_utils::{MetricsCapture, MockRpc, TestBlock};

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
                Some(fee) => MockRpc::push_output(&asserter, U256::from(fee)),
                None => asserter.push_failure_msg("unavailable"),
            }
        }

        let result = GasPriceOracleRecorder::new(MockRpc::provider(&asserter))
            .record(&TestBlock::l2(10, 0), &capture.metrics)
            .await;

        assert_eq!(result.is_ok(), base_fee.is_some() && blob_base_fee.is_some());
        assert_eq!(capture.lines(), expected);
        let inputs = [
            IGasPriceOracle::l1BaseFeeCall {}.abi_encode(),
            IGasPriceOracle::blobBaseFeeCall {}.abi_encode(),
        ];
        assert_eq!(
            MockRpc::calls(&asserter),
            inputs.map(|input| (Predeploys::GAS_PRICE_ORACLE, input.into(), "0xa".to_string()))
        );
    }
}
