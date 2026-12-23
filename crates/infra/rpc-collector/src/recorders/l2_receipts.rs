use alloy_consensus::{BlockHeader, Transaction};
use alloy_json_rpc::RpcError;
use alloy_network::{Network, ReceiptResponse};
use alloy_primitives::U256;
use alloy_provider::{Provider, RootProvider};
use anyhow::{Context, ensure};
use async_trait::async_trait;
use base_common_network::Base;

use crate::{MetricNames, Metrics, Recorder, Rpc, Wei};

/// Reports the status and paid fees of the transactions in each L2 block.
#[derive(Debug, Clone)]
pub struct L2ReceiptsRecorder {
    provider: RootProvider<Base>,
}

impl L2ReceiptsRecorder {
    /// Creates a recorder reading receipts from `provider`.
    pub const fn new(provider: RootProvider<Base>) -> Self {
        Self { provider }
    }

    /// Reports the L1 and L2 fees of a transaction that is not a deposit.
    pub fn record_fees(receipt: &<Base as Network>::ReceiptResponse, metrics: &Metrics) {
        let l1 = &receipt.l1_block_info;
        let l1_fee = Wei::to_gwei(U256::from(l1.l1_fee.unwrap_or_default()));
        metrics.histogram(MetricNames::L1_FEE, l1_fee, &[]);
        metrics.count(MetricNames::L1_FEE_TOTAL, l1_fee as i64, &[]);
        if let Some(gas_used) = l1.l1_gas_used {
            metrics.histogram(MetricNames::L1_GAS_USED_BY_TXN, gas_used as f64, &[]);
        }
        let l2_fee = U256::from(receipt.effective_gas_price()) * U256::from(receipt.gas_used());
        metrics.histogram(MetricNames::TRANSACTION_L2_FEES, Wei::to_gwei(l2_fee), &[]);
    }
}

#[async_trait]
impl Recorder<Base> for L2ReceiptsRecorder {
    fn name(&self) -> &'static str {
        "l2_receipts"
    }

    async fn record(
        &mut self,
        block: &<Base as Network>::BlockResponse,
        metrics: &Metrics,
    ) -> anyhow::Result<()> {
        let transactions = block.transactions.as_transactions().context("missing transactions")?;
        let base_fee = block.header.base_fee_per_gas().context("missing base fee")?;
        let receipts = Rpc::retry(self.name(), &block.header, async || {
            let receipts = self.provider.get_block_receipts(block.header.hash.into()).await?;
            receipts.ok_or(RpcError::NullResp)
        })
        .await
        .context("failed to fetch receipts")?;
        ensure!(
            receipts.len() == transactions.len(),
            "got {} receipts for {} transactions",
            receipts.len(),
            transactions.len()
        );

        let mut total_priority_fees = U256::ZERO;
        for (transaction, receipt) in transactions.iter().zip(&receipts) {
            if !transaction.as_ref().is_deposit() {
                Self::record_fees(receipt, metrics);
                if let Some(tip) = transaction.effective_tip_per_gas(base_fee) {
                    total_priority_fees += U256::from(tip) * U256::from(receipt.gas_used());
                }
            }
            let status = if receipt.status() {
                MetricNames::TRANSACTIONS_SUCCESS
            } else {
                MetricNames::TRANSACTIONS_FAILED
            };
            metrics.count(status, 1, &[]);
        }
        metrics.gauge(
            MetricNames::TRANSACTION_TOTAL_PRI_FEES,
            Wei::to_gwei(total_priority_fees),
            &[],
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloy_consensus::Header;
    use alloy_primitives::{Address, B256, Bloom, Bytes};
    use alloy_transport::mock::Asserter;
    use base_common_consensus::BaseTxEnvelope;
    use rstest::rstest;
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        UnixTime,
        test_utils::{MetricsCapture, MockRpc, TestBlock, TestTransaction},
    };

    const GWEI: u128 = 1_000_000_000;

    fn receipt(ty: &str, status: &str, gas_price: u128, l1: Value) -> Value {
        let mut receipt = json!({
            "type": ty,
            "status": status,
            "gasUsed": "0x5208",
            "effectiveGasPrice": format!("{gas_price:#x}"),
            "cumulativeGasUsed": "0x5208",
            "transactionHash": B256::ZERO,
            "transactionIndex": "0x0",
            "blockHash": B256::ZERO,
            "blockNumber": "0x1",
            "from": Address::ZERO,
            "to": Address::ZERO,
            "contractAddress": null,
            "logs": [],
            "logsBloom": Bloom::ZERO,
        });
        receipt.as_object_mut().unwrap().extend(l1.as_object().unwrap().clone());
        receipt
    }

    fn block(transactions: Vec<BaseTxEnvelope>) -> <Base as Network>::BlockResponse {
        let header = Header { base_fee_per_gas: Some(GWEI as u64), ..Default::default() };
        TestBlock::l2_with(header, transactions)
    }

    #[tokio::test]
    async fn reports_status_and_fees_from_one_request() {
        let asserter = Asserter::new();
        let capture = MetricsCapture::new();
        let mut block = block(vec![
            TestTransaction::deposit(Address::ZERO, Bytes::new()),
            TestTransaction::legacy(3 * GWEI),
            TestTransaction::legacy(4 * GWEI),
            TestTransaction::legacy(GWEI - 1),
        ]);
        block.header.inner.hash = B256::repeat_byte(0xab);
        let l1 = json!({ "l1Fee": "0xee6b2800", "l1GasUsed": "0x640" });
        asserter.push_success(&json!([
            receipt("0x7e", "0x1", 0, json!({ "l1Fee": "0x0", "l1GasUsed": "0x0" })),
            receipt("0x0", "0x1", 3 * GWEI, l1),
            receipt("0x0", "0x0", 4 * GWEI, json!({ "l1Fee": "0x59682f00", "l1GasUsed": "0x0" })),
            receipt("0x0", "0x1", 0, json!({})),
        ]));

        L2ReceiptsRecorder::new(MockRpc::provider(&asserter))
            .record(&block, &capture.metrics)
            .await
            .unwrap();

        assert_eq!(
            capture.lines(),
            [
                "base.l2.txn.success:1|c",
                "base.l2.da.fee:4|h",
                "base.l2.da.total.fee:4|c",
                "base.txn.l1.gas.used:1600|h",
                "base.txn.l2.fees:63000|h",
                "base.l2.txn.success:1|c",
                "base.l2.da.fee:1.5|h",
                "base.l2.da.total.fee:1|c",
                "base.txn.l1.gas.used:0|h",
                "base.txn.l2.fees:84000|h",
                "base.l2.txn.failed:1|c",
                "base.l2.da.fee:0|h",
                "base.l2.da.total.fee:0|c",
                "base.txn.l2.fees:0|h",
                "base.l2.txn.success:1|c",
                "base.txn.gas.totalpriorityfee:105000|g",
            ]
        );
        let expected = ("eth_getBlockReceipts".to_string(), json!([B256::repeat_byte(0xab)]));
        assert_eq!(MockRpc::requests(&asserter), [expected]);
    }

    #[rstest]
    #[case::not_found(Value::Null)]
    #[case::incomplete(json!([]))]
    #[case::malformed(json!([{ "status": "0x1" }]))]
    #[tokio::test]
    async fn emits_nothing_without_all_receipts(#[case] response: Value) {
        let asserter = Asserter::new();
        let capture = MetricsCapture::new();
        asserter.push_success(&response);
        L2ReceiptsRecorder::new(MockRpc::provider(&asserter))
            .record(&block(vec![TestTransaction::legacy(3 * GWEI)]), &capture.metrics)
            .await
            .unwrap_err();
        assert!(capture.lines().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn waits_for_the_receipts_of_a_recent_block() {
        let asserter = Asserter::new();
        let capture = MetricsCapture::new();
        let mut block = block(vec![TestTransaction::deposit(Address::ZERO, Bytes::new())]);
        block.header.inner.inner.timestamp = UnixTime::now().as_secs();
        asserter.push_failure_msg("header not found");
        asserter.push_success(&Value::Null);
        asserter.push_success(&json!([receipt("0x7e", "0x1", 0, json!({}))]));
        L2ReceiptsRecorder::new(MockRpc::provider(&asserter))
            .record(&block, &capture.metrics)
            .await
            .unwrap();
        assert_eq!(
            capture.lines(),
            ["base.l2.txn.success:1|c", "base.txn.gas.totalpriorityfee:0|g"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn does_not_retry_a_receipt_count_mismatch() {
        let asserter = Asserter::new();
        let mut block = block(vec![TestTransaction::legacy(3 * GWEI)]);
        block.header.inner.inner.timestamp = UnixTime::now().as_secs();
        asserter.push_success(&json!([]));
        L2ReceiptsRecorder::new(MockRpc::provider(&asserter))
            .record(&block, &MetricsCapture::new().metrics)
            .await
            .unwrap_err();
        assert_eq!(MockRpc::requests(&asserter).len(), 1);
    }

    #[tokio::test]
    async fn emits_nothing_when_the_request_fails() {
        let asserter = Asserter::new();
        let capture = MetricsCapture::new();
        asserter.push_failure_msg("unavailable");
        L2ReceiptsRecorder::new(MockRpc::provider(&asserter))
            .record(&block(vec![TestTransaction::legacy(3 * GWEI)]), &capture.metrics)
            .await
            .unwrap_err();
        assert!(capture.lines().is_empty());
    }
}
