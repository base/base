use alloy_consensus::BlockHeader;
use alloy_network::{BlockResponse, Network};
use async_trait::async_trait;

use crate::{MetricNames, Metrics, Recorder};

/// Reports the number of the latest processed L1 block.
#[derive(Debug, Clone, Copy)]
pub struct LatestBlockRecorder;

#[async_trait]
impl<N: Network> Recorder<N> for LatestBlockRecorder {
    fn name(&self) -> &'static str {
        "latest_block"
    }

    async fn record(&mut self, block: &N::BlockResponse, metrics: &Metrics) -> anyhow::Result<()> {
        metrics.gauge(MetricNames::L1_LATEST_BLOCK, block.header().number() as f64, &[]);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloy_network::Ethereum;
    use alloy_rpc_types_eth::{Block, Header};

    use super::*;
    use crate::test_utils::MetricsCapture;

    #[tokio::test]
    async fn reports_block_number() {
        let capture = MetricsCapture::new();
        let mut header: Header = Header::default();
        header.inner.number = 1234;
        let block = Block::empty(header);
        Recorder::<Ethereum>::record(&mut LatestBlockRecorder, &block, &capture.metrics)
            .await
            .unwrap();
        assert_eq!(capture.lines(), ["base.l1.collector.block:1234|g"]);
    }
}
