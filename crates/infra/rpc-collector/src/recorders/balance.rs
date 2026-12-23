use alloy_consensus::BlockHeader;
use alloy_network::{BlockResponse, Network, TransactionBuilder};
use alloy_primitives::{Address, Bytes, U256};
use alloy_provider::{Provider, RootProvider};
use anyhow::Context;
use async_trait::async_trait;

use crate::{ContractBalanceCall, Metrics, Recorder, Wei};

/// Reports a balance in ether as of each block, read natively or from a contract call.
#[derive(Debug, Clone)]
pub struct BalanceRecorder<N: Network> {
    provider: RootProvider<N>,
    metric: String,
    address: Address,
    calldata: Bytes,
}

impl<N: Network> BalanceRecorder<N> {
    /// Reports the native balance of `address` as `metric`.
    pub fn native(provider: RootProvider<N>, metric: &str, address: Address) -> Self {
        Self { provider, metric: metric.to_string(), address, calldata: Bytes::new() }
    }

    /// Reports a configured balance.
    pub fn from_call(provider: RootProvider<N>, call: ContractBalanceCall) -> Self {
        Self { provider, metric: call.metric, address: call.address, calldata: call.calldata }
    }

    /// Reads the balance in wei at a block.
    pub async fn balance_at(&self, number: u64) -> anyhow::Result<U256> {
        if self.calldata.is_empty() {
            return Ok(self.provider.get_balance(self.address).number(number).await?);
        }
        let request = N::TransactionRequest::default()
            .with_to(self.address)
            .with_input(self.calldata.clone());
        let output = self.provider.call(request).block(number.into()).await?;
        U256::try_from_be_slice(&output).context("contract returned more than 32 bytes")
    }
}

#[async_trait]
impl<N: Network> Recorder<N> for BalanceRecorder<N> {
    fn name(&self) -> &'static str {
        "balance"
    }

    async fn record(&mut self, block: &N::BlockResponse, metrics: &Metrics) -> anyhow::Result<()> {
        let balance = self
            .balance_at(block.header().number())
            .await
            .with_context(|| format!("failed to read {} of {}", self.metric, self.address))?;
        metrics.gauge(&self.metric, Wei::to_ether(balance), &[]);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloy_network::Ethereum;
    use alloy_primitives::bytes;
    use alloy_transport::mock::Asserter;
    use rstest::rstest;
    use serde_json::json;

    use super::*;
    use crate::test_utils::{MetricsCapture, MockRpc, TestBlock};

    const ADDRESS: Address = Address::repeat_byte(0x12);

    fn contract(asserter: &Asserter) -> BalanceRecorder<Ethereum> {
        BalanceRecorder::from_call(
            MockRpc::provider(asserter),
            ContractBalanceCall {
                metric: "test.contract".to_string(),
                address: ADDRESS,
                calldata: bytes!("1234"),
            },
        )
    }

    #[tokio::test]
    async fn reports_native_balance_at_the_block() {
        let asserter = Asserter::new();
        let capture = MetricsCapture::new();
        asserter.push_success(&U256::from(1_500_000_000_000_000_000u64));

        BalanceRecorder::<Ethereum>::native(MockRpc::provider(&asserter), "test.native", ADDRESS)
            .record(&TestBlock::l1(10), &capture.metrics)
            .await
            .unwrap();

        assert_eq!(capture.lines(), ["test.native:1.5|g"]);
        let expected = ("eth_getBalance".to_string(), json!([ADDRESS, "0xa"]));
        assert_eq!(MockRpc::requests(&asserter), [expected]);
    }

    #[rstest]
    #[case(U256::from(2_000_000_000_000_000_000u64).to_be_bytes_vec().into(), "test.contract:2|g")]
    #[case(Bytes::new(), "test.contract:0|g")]
    #[tokio::test]
    async fn reports_contract_balance_at_the_block(#[case] output: Bytes, #[case] line: &str) {
        let asserter = Asserter::new();
        let capture = MetricsCapture::new();
        asserter.push_success(&output);

        contract(&asserter).record(&TestBlock::l1(10), &capture.metrics).await.unwrap();

        assert_eq!(capture.lines(), [line]);
        assert_eq!(MockRpc::calls(&asserter), [(ADDRESS, bytes!("1234"), "0xa".to_string())]);
    }

    #[tokio::test]
    async fn emits_nothing_on_error() {
        let asserter = Asserter::new();
        let capture = MetricsCapture::new();
        asserter.push_failure_msg("unavailable");
        contract(&asserter).record(&TestBlock::l1(10), &capture.metrics).await.unwrap_err();
        assert!(capture.lines().is_empty());
    }
}
