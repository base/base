use alloy_consensus::{BlockHeader, Transaction, Typed2718};
use alloy_network::Network;
use alloy_primitives::U256;
use anyhow::Context;
use async_trait::async_trait;
use base_common_consensus::{BaseTimeUpdateTx, JovianExtraData, Predeploys};
use base_common_network::Base;
use tracing::{error, warn};

use crate::{MetricNames, Metrics, Recorder, Wei};

/// Reports the gas, fees and transactions of each L2 block from the block itself.
#[derive(Debug, Clone, Copy)]
pub struct L2BlockRecorder;

impl L2BlockRecorder {
    /// Whether a block holds only the transactions the protocol inserts: the L1 info deposit and,
    /// from the Denim network upgrade, the `BaseTime` deposit right after it.
    pub fn is_empty(transactions: &[<Base as Network>::TransactionResponse]) -> bool {
        match transactions {
            [] | [_] => true,
            [_, second] => {
                second.as_ref().is_deposit()
                    && second.to() == Some(Predeploys::BASE_TIME)
                    && second.input().starts_with(&BaseTimeUpdateTx::SELECTOR)
            }
            _ => false,
        }
    }

    /// Reports the type and gas prices of a transaction.
    pub fn record_transaction(
        transaction: &<Base as Network>::TransactionResponse,
        base_fee: u64,
        metrics: &Metrics,
    ) {
        let ty = transaction.ty();
        let ty_tag = ty.to_string();
        let tags = [("txnType", ty_tag.as_str())];
        metrics.count(MetricNames::TRANSACTION_TYPE, ty.into(), &tags);

        let tip = if transaction.as_ref().is_deposit() {
            0
        } else if let Some(tip) = transaction.effective_tip_per_gas(base_fee) {
            tip
        } else {
            error!(
                transaction = %transaction.as_ref().tx_hash(),
                base_fee,
                "transaction fee cap is below the base fee"
            );
            return;
        };
        for (metric, price) in [
            (MetricNames::TRANSACTION_GAS_PRICE_MAX, transaction.max_fee_per_gas()),
            (MetricNames::TRANSACTION_MAX_PRIORITY_FEE, transaction.priority_fee_or_price()),
            (MetricNames::TRANSACTION_GAS_PRICE, u128::from(base_fee) + tip),
        ] {
            metrics.histogram(metric, Wei::to_gwei(U256::from(price)), &tags);
        }
    }
}

#[async_trait]
impl Recorder<Base> for L2BlockRecorder {
    fn name(&self) -> &'static str {
        "l2_block"
    }

    async fn record(
        &mut self,
        block: &<Base as Network>::BlockResponse,
        metrics: &Metrics,
    ) -> anyhow::Result<()> {
        let header = &block.header;
        let transactions = block.transactions.as_transactions().context("missing transactions")?;
        let base_fee = header.base_fee_per_gas().context("missing base fee")?;

        metrics.gauge(MetricNames::L2_LATEST_BLOCK, header.number() as f64, &[]);
        metrics.gauge(MetricNames::BLOCK_GAS_LIMIT, header.gas_limit() as f64, &[]);
        metrics.histogram(MetricNames::BLOCK_GAS_USED, header.gas_used() as f64, &[]);
        metrics.count(MetricNames::TRANSACTION_COUNT, transactions.len() as i64, &[]);
        metrics.histogram(MetricNames::BLOCK_BASE_GAS_FEE, base_fee as f64, &[]);
        if let Ok((elasticity, _, min_base_fee)) = JovianExtraData::decode(header.extra_data()) {
            metrics.gauge(MetricNames::MIN_BASE_FEE, min_base_fee as f64, &[]);
            if elasticity > 0 {
                let elasticity = f64::from(elasticity);
                let target = header.gas_limit() as f64 / elasticity;
                metrics.gauge(MetricNames::BLOCK_GAS_TARGET, target, &[]);
                metrics.gauge(MetricNames::ELASTICITY, elasticity, &[]);
            }
        }
        // The Jovian network upgrade repurposes this field for the data availability footprint.
        if let Some(footprint) = header.blob_gas_used() {
            metrics.gauge(MetricNames::DA_FOOTPRINT, footprint as f64, &[]);
        }
        if Self::is_empty(transactions) {
            warn!(
                block = header.number(),
                transactions = transactions.len(),
                "empty block detected"
            );
            metrics.count(MetricNames::EMPTY_BLOCKS, 1, &[]);
        }

        for transaction in transactions {
            Self::record_transaction(transaction, base_fee, metrics);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloy_consensus::Header;
    use alloy_primitives::{Address, Bytes, bytes};
    use base_common_consensus::BaseTxEnvelope;
    use rstest::rstest;

    use super::*;
    use crate::test_utils::{MetricsCapture, TestBlock, TestTransaction};

    async fn record(block: &<Base as Network>::BlockResponse) -> Vec<String> {
        let capture = MetricsCapture::new();
        L2BlockRecorder.record(block, &capture.metrics).await.unwrap();
        capture.lines()
    }

    fn block(base_fee: u64, transactions: Vec<BaseTxEnvelope>) -> <Base as Network>::BlockResponse {
        let header = Header { base_fee_per_gas: Some(base_fee), ..Default::default() };
        TestBlock::l2_with(header, transactions)
    }

    #[tokio::test]
    async fn reports_header_fields() {
        let header = Header {
            number: 10,
            gas_limit: 60_000_003,
            gas_used: 5,
            base_fee_per_gas: Some(4),
            blob_gas_used: Some(777),
            // Version 1, denominator 250, elasticity 6, minimum base fee 257.
            extra_data: bytes!("01000000fa000000060000000000000101"),
            ..Default::default()
        };
        let transactions = vec![TestTransaction::legacy(12), TestTransaction::legacy(16)];
        let block = TestBlock::l2_with(header, transactions);

        assert_eq!(
            record(&block).await[..9],
            [
                "base.l2.collector.block:10|g",
                "base.gas.limit:60000003|g",
                "base.gas.used:5|h",
                "base.transactions:2|c",
                "base.gas.base.fee:4|h",
                "base.gas.minbasefee:257|g",
                "base.gas.target:10000000.5|g",
                "base.elasticity:6|g",
                "base.gas.dafootprint:777|g",
            ]
        );
    }

    #[tokio::test]
    async fn omits_only_the_gas_target_and_elasticity_when_elasticity_is_zero() {
        let header = Header {
            number: 10,
            gas_limit: 60_000_000,
            gas_used: 5,
            base_fee_per_gas: Some(4),
            blob_gas_used: Some(777),
            // Version 1, denominator 250, elasticity 0, minimum base fee 257.
            extra_data: bytes!("01000000fa000000000000000000000101"),
            ..Default::default()
        };

        assert_eq!(
            record(&TestBlock::l2_with(header, vec![])).await,
            [
                "base.l2.collector.block:10|g",
                "base.gas.limit:60000000|g",
                "base.gas.used:5|h",
                "base.transactions:0|c",
                "base.gas.base.fee:4|h",
                "base.gas.minbasefee:257|g",
                "base.gas.dafootprint:777|g",
                "base.blocks.empty:1|c",
            ]
        );
    }

    #[tokio::test]
    async fn omits_fields_missing_before_jovian() {
        let lines = record(&block(4, vec![TestTransaction::legacy(12)])).await;
        for metric in [
            MetricNames::MIN_BASE_FEE,
            MetricNames::BLOCK_GAS_TARGET,
            MetricNames::ELASTICITY,
            MetricNames::DA_FOOTPRINT,
        ] {
            assert!(!lines.iter().any(|line| line.starts_with(metric)), "{lines:?}");
        }
    }

    #[rstest]
    #[case::legacy(TestTransaction::legacy(12_000_000_000), &[
        "base.txn.type:0|c|#txnType:0",
        "base.txn.gas.maximum:12|h|#txnType:0",
        "base.txn.gas.priorityfee:12|h|#txnType:0",
        "base.txn.gas.price:12|h|#txnType:0",
    ])]
    #[case::full_priority_fee(TestTransaction::dynamic_fee(9_000_000_000, 3_000_000_000), &[
        "base.txn.type:2|c|#txnType:2",
        "base.txn.gas.maximum:9|h|#txnType:2",
        "base.txn.gas.priorityfee:3|h|#txnType:2",
        "base.txn.gas.price:7|h|#txnType:2",
    ])]
    #[case::capped_priority_fee(TestTransaction::dynamic_fee(6_000_000_000, 3_000_000_000), &[
        "base.txn.type:2|c|#txnType:2",
        "base.txn.gas.maximum:6|h|#txnType:2",
        "base.txn.gas.priorityfee:3|h|#txnType:2",
        "base.txn.gas.price:6|h|#txnType:2",
    ])]
    #[case::deposit(TestTransaction::deposit(Address::ZERO, Bytes::new()), &[
        "base.txn.type:126|c|#txnType:126",
        "base.txn.gas.maximum:0|h|#txnType:126",
        "base.txn.gas.priorityfee:0|h|#txnType:126",
        "base.txn.gas.price:4|h|#txnType:126",
    ])]
    #[case::fee_cap_below_base_fee(TestTransaction::dynamic_fee(3_000_000_000, 0), &[
        "base.txn.type:2|c|#txnType:2",
    ])]
    #[tokio::test]
    async fn reports_transaction_prices(
        #[case] transaction: BaseTxEnvelope,
        #[case] expected: &[&str],
    ) {
        let lines = record(&block(4_000_000_000, vec![transaction])).await;
        let tagged: Vec<_> = lines.iter().filter(|line| line.contains("txnType")).collect();
        assert_eq!(tagged, expected);
    }

    fn l1_info() -> BaseTxEnvelope {
        TestTransaction::deposit(Predeploys::L1_BLOCK_INFO, Bytes::new())
    }

    fn base_time() -> BaseTxEnvelope {
        let update = BaseTimeUpdateTx::new(200).unwrap();
        TestTransaction::deposit(Predeploys::BASE_TIME, update.encode_calldata())
    }

    #[rstest]
    #[case::no_transactions(vec![], true)]
    #[case::l1_info(vec![l1_info()], true)]
    #[case::l1_info_and_base_time(vec![l1_info(), base_time()], true)]
    #[case::user_transaction(vec![l1_info(), TestTransaction::legacy(12)], false)]
    #[case::user_transaction_after_base_time(
        vec![l1_info(), base_time(), TestTransaction::legacy(12)],
        false
    )]
    #[case::user_deposit(vec![l1_info(), TestTransaction::deposit(Address::ZERO, Bytes::new())], false)]
    #[case::other_base_time_call(
        vec![l1_info(), TestTransaction::deposit(Predeploys::BASE_TIME, Bytes::from([1, 2, 3, 4]))],
        false
    )]
    #[tokio::test]
    async fn counts_blocks_with_only_system_transactions(
        #[case] transactions: Vec<BaseTxEnvelope>,
        #[case] empty: bool,
    ) {
        let lines = record(&block(4, transactions)).await;
        assert_eq!(lines.contains(&"base.blocks.empty:1|c".to_string()), empty, "{lines:?}");
    }
}
