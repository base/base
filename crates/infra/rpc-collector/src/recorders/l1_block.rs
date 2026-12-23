use alloy_network::Ethereum;
use alloy_rpc_types_eth::Block;
use async_trait::async_trait;

use crate::{MetricNames, Metrics, Recorder};

/// Reports the number of the latest processed L1 block.
#[derive(Debug, Clone, Copy)]
pub struct L1BlockRecorder;

#[async_trait]
impl Recorder<Ethereum> for L1BlockRecorder {
    fn name(&self) -> &'static str {
        "l1_block"
    }

    async fn record(&mut self, block: &Block, metrics: &Metrics) -> anyhow::Result<()> {
        metrics.gauge(MetricNames::L1_LATEST_BLOCK, block.header.number as f64, &[]);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{MetricsCapture, TestBlock};

    #[tokio::test]
    async fn reports_block_number() {
        let capture = MetricsCapture::new();
        L1BlockRecorder.record(&TestBlock::l1(1234), &capture.metrics).await.unwrap();
        assert_eq!(capture.lines(), ["base.l1.collector.block:1234|g"]);
    }
}
