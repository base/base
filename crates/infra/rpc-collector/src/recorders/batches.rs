use alloy_consensus::Transaction;
use alloy_eips::eip4844::BYTES_PER_BLOB;
use alloy_network::{Ethereum, TransactionResponse};
use alloy_primitives::Address;
use alloy_rpc_types_eth::Block;
use async_trait::async_trait;

use crate::{MetricNames, Metrics, Recorder};

/// Counts bytes posted to the batch inbox, separating the batcher from other senders.
#[derive(Debug, Clone, Copy)]
pub struct BatchRecorder {
    /// Account that batches are sent to.
    pub inbox: Address,
    /// Account that batches are expected from.
    pub batcher: Address,
}

#[async_trait]
impl Recorder<Ethereum> for BatchRecorder {
    fn name(&self) -> &'static str {
        "batches"
    }

    async fn record(&mut self, block: &Block, metrics: &Metrics) -> anyhow::Result<()> {
        for tx in block.transactions.txns() {
            if tx.to() != Some(self.inbox) {
                continue;
            }
            let bytes = tx
                .blob_versioned_hashes()
                .map_or_else(|| tx.input().len(), |blobs| blobs.len() * BYTES_PER_BLOB);
            let metric = if tx.from() == self.batcher {
                MetricNames::BATCH_SENT_BY_BATCH_SENDER
            } else {
                MetricNames::BATCH_SENT_BY_NON_BATCH_SENDER
            };
            metrics.count(metric, bytes as i64, &[]);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloy_consensus::{
        SignableTransaction, TxEip1559, TxEip4844, TxEnvelope, transaction::Recovered,
    };
    use alloy_primitives::{B256, Bytes, Signature, TxKind};
    use alloy_rpc_types_eth::{BlockTransactions, Header, Transaction as RpcTransaction};

    use super::*;
    use crate::test_utils::MetricsCapture;

    const INBOX: Address = Address::repeat_byte(0x01);
    const BATCHER: Address = Address::repeat_byte(0x02);
    const OTHER: Address = Address::repeat_byte(0x03);

    fn sent(from: Address, tx: impl Into<TxEnvelope>) -> RpcTransaction {
        RpcTransaction {
            inner: Recovered::new_unchecked(tx.into(), from),
            block_hash: None,
            block_number: None,
            transaction_index: None,
            effective_gas_price: None,
            block_timestamp: None,
        }
    }

    fn calldata(from: Address, to: TxKind, bytes: usize) -> RpcTransaction {
        let tx = TxEip1559 { to, input: Bytes::from(vec![1; bytes]), ..Default::default() };
        sent(from, tx.into_signed(Signature::test_signature()))
    }

    fn blobs(from: Address, to: Address, count: usize) -> RpcTransaction {
        let tx = TxEip4844 {
            to,
            blob_versioned_hashes: vec![B256::ZERO; count],
            input: Bytes::from(vec![1; 7]),
            ..Default::default()
        };
        sent(from, tx.into_signed(Signature::test_signature()))
    }

    #[tokio::test]
    async fn counts_inbox_bytes_by_sender() {
        let capture = MetricsCapture::new();
        let block = Block::new(
            Header::default(),
            BlockTransactions::Full(vec![
                calldata(BATCHER, INBOX.into(), 100),
                calldata(OTHER, INBOX.into(), 5),
                calldata(BATCHER, OTHER.into(), 9),
                calldata(BATCHER, TxKind::Create, 9),
                blobs(BATCHER, INBOX, 6),
                blobs(OTHER, INBOX, 1),
            ]),
        );
        BatchRecorder { inbox: INBOX, batcher: BATCHER }
            .record(&block, &capture.metrics)
            .await
            .unwrap();
        assert_eq!(
            capture.lines(),
            [
                "base.batch.inbox.batcher:100|c",
                "base.batch.inbox.unknown:5|c",
                "base.batch.inbox.batcher:786432|c",
                "base.batch.inbox.unknown:131072|c",
            ]
        );
    }
}
