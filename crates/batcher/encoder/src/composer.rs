//! Block-to-batch composition.

use alloy_eips::eip2718::Encodable2718;
use base_common_consensus::{BaseBlock, BaseTxEnvelope};
use base_protocol::{L1BlockInfoTx, SingleBatch};

/// Errors returned by [`BatchComposer::block_to_single_batch`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BatchComposeError {
    /// Block has no transactions.
    #[error("block has no transactions")]
    EmptyBlock,
    /// The first transaction is not a deposit.
    #[error("first transaction is not a deposit")]
    NotDepositTx,
    /// Failed to decode the L1 info deposit calldata.
    #[error("failed to decode L1 info deposit calldata")]
    L1InfoDecode,
}

/// Converts L2 blocks into [`SingleBatch`]es.
#[derive(Debug)]
pub struct BatchComposer;

impl BatchComposer {
    /// Convert an L2 [`BaseBlock`] into a [`SingleBatch`].
    ///
    /// 1. The first transaction must be a deposit carrying L1 block info calldata.
    /// 2. All deposit transactions are filtered out; remaining user transactions
    ///    are EIP-2718-encoded.
    /// 3. [`SingleBatch`] fields are populated from the block header and decoded
    ///    L1 block info.
    pub fn block_to_single_batch(block: &BaseBlock) -> Result<SingleBatch, BatchComposeError> {
        if block.body.transactions.is_empty() {
            return Err(BatchComposeError::EmptyBlock);
        }

        let deposit =
            block.body.transactions[0].as_deposit().ok_or(BatchComposeError::NotDepositTx)?;

        let l1_info = L1BlockInfoTx::decode_calldata(&deposit.input)
            .map_err(|_| BatchComposeError::L1InfoDecode)?;
        let epoch = l1_info.id();

        let transactions = block
            .body
            .transactions
            .iter()
            .filter(|tx| !matches!(tx, BaseTxEnvelope::Deposit(_)))
            .map(|tx| tx.encoded_2718().into())
            .collect();

        Ok(SingleBatch {
            parent_hash: block.header.parent_hash,
            epoch_num: epoch.number,
            epoch_hash: epoch.hash,
            timestamp: block.header.timestamp,
            transactions,
        })
    }
}

#[cfg(test)]
mod tests {
    use alloy_consensus::{BlockBody, Header, SignableTransaction, TxEip8141, TxLegacy};
    use alloy_eips::{
        eip2718::Encodable2718,
        eip8141::{Frame, FrameLimits, FrameMode, TransactionFees},
    };
    use alloy_primitives::{Address, B256, Bytes, Sealed, Signature, U256};
    use base_common_consensus::{BaseBlock, BaseTxEnvelope, TxDeposit};
    use base_common_genesis::RollupConfig;
    use base_protocol::{Batch, L1BlockInfoBedrock, L1BlockInfoTx, SpanBatch};
    use rstest::rstest;

    use super::{BatchComposeError, BatchComposer};

    fn make_block(transactions: Vec<BaseTxEnvelope>) -> BaseBlock {
        BaseBlock {
            header: Header::default(),
            body: BlockBody { transactions, ..Default::default() },
        }
    }

    fn deposit_tx(calldata: Bytes) -> BaseTxEnvelope {
        BaseTxEnvelope::Deposit(Sealed::new(TxDeposit { input: calldata, ..Default::default() }))
    }

    fn valid_deposit_tx() -> BaseTxEnvelope {
        let calldata = L1BlockInfoTx::Bedrock(L1BlockInfoBedrock::default()).encode_calldata();
        deposit_tx(calldata)
    }

    fn non_deposit_tx() -> BaseTxEnvelope {
        let signed = TxLegacy::default().into_signed(Signature::test_signature());
        BaseTxEnvelope::Legacy(signed)
    }

    /// A block with no transaction, a first transaction that is not a deposit, or an L1-info
    /// deposit whose calldata does not decode cannot become a batch, each with its own error.
    #[rstest]
    #[case::empty_block(make_block(vec![]), BatchComposeError::EmptyBlock)]
    #[case::not_deposit(make_block(vec![non_deposit_tx()]), BatchComposeError::NotDepositTx)]
    #[case::bad_calldata(make_block(vec![deposit_tx(Bytes::new())]), BatchComposeError::L1InfoDecode)]
    fn test_errors(#[case] block: BaseBlock, #[case] expected: BatchComposeError) {
        assert_eq!(BatchComposer::block_to_single_batch(&block).unwrap_err(), expected);
    }

    /// Deposits are left out of the batch, since derivation rebuilds them from L1.
    #[test]
    fn test_deposits_filtered() {
        let block = make_block(vec![valid_deposit_tx(), deposit_tx(Bytes::new())]);
        let batch = BatchComposer::block_to_single_batch(&block).unwrap();
        assert!(batch.transactions.is_empty());
    }

    /// User transactions go into the batch in their EIP-2718 encoding.
    #[test]
    fn test_user_txs_encoded() {
        let user_tx = non_deposit_tx();
        let expected: Bytes = user_tx.encoded_2718().into();
        let block = make_block(vec![valid_deposit_tx(), user_tx]);
        let batch = BatchComposer::block_to_single_batch(&block).unwrap();
        assert_eq!(batch.transactions, vec![expected]);
    }

    #[test]
    fn frame_transaction_round_trips_through_single_and_span_batches() {
        let cfg = RollupConfig::default();
        let chain_id = cfg.l2_chain_id.id();
        let tx = TxEip8141 {
            chain_id,
            nonce: 37,
            sender: Address::repeat_byte(0x42),
            frames: vec![
                Frame {
                    mode: FrameMode::Verify,
                    limits: FrameLimits { execution: 50_000, state: 0 },
                    data: Bytes::from_static(b"verify"),
                    ..Default::default()
                },
                Frame {
                    mode: FrameMode::Sender,
                    limits: FrameLimits { execution: 20_000, state: 10_000 },
                    value: U256::from(7),
                    data: Bytes::from_static(b"transfer"),
                    ..Default::default()
                },
            ],
            fees: TransactionFees {
                max_fee: U256::from(1) << 160,
                max_priority_fee_per_gas: U256::from(3),
            },
            ..Default::default()
        };
        let expected = vec![Bytes::from(tx.encoded_2718())];
        let block = make_block(vec![valid_deposit_tx(), BaseTxEnvelope::Eip8141(Sealed::new(tx))]);
        let single = BatchComposer::block_to_single_batch(&block).unwrap();
        let mut buf = Vec::new();
        Batch::Single(single).encode(&mut buf).unwrap();
        let Batch::Single(decoded) = Batch::decode(&mut buf.as_slice(), &cfg).unwrap() else {
            panic!("expected singular batch")
        };
        assert_eq!(decoded.transactions, expected);

        let mut span = SpanBatch { chain_id, ..Default::default() };
        span.append_singular_batch(decoded, 0).unwrap();
        assert!(span.txs.full_txs(chain_id ^ 1).is_err());
        let mut inconsistent = span.txs.clone();
        inconsistent.tx_sigs[0] = Signature::test_signature();
        assert!(inconsistent.full_txs(chain_id).is_err());
        inconsistent.tx_sigs[0] = span.txs.tx_sigs[0];
        inconsistent.tx_gases[0] += 1;
        assert!(inconsistent.full_txs(chain_id).is_err());
        buf.clear();
        Batch::Span(span).encode(&mut buf).unwrap();
        let Batch::Span(decoded) = Batch::decode(&mut buf.as_slice(), &cfg).unwrap() else {
            panic!("expected span batch")
        };
        assert_eq!(decoded.batches[0].transactions, expected);
    }

    /// The batch takes its parent hash and timestamp from the block header, and its epoch from
    /// the L1 origin the L1-info deposit names.
    #[test]
    fn test_fields_match_block() {
        let parent_hash = B256::repeat_byte(0xab);
        let timestamp = 1_234_567;
        let epoch_hash = B256::repeat_byte(0xcd);
        let info =
            L1BlockInfoBedrock::new(42, 0, 0, epoch_hash, 0, Address::ZERO, U256::ZERO, U256::ZERO);
        let mut block =
            make_block(vec![deposit_tx(L1BlockInfoTx::Bedrock(info).encode_calldata())]);
        block.header.parent_hash = parent_hash;
        block.header.timestamp = timestamp;

        let batch = BatchComposer::block_to_single_batch(&block).unwrap();

        assert_eq!(batch.parent_hash, parent_hash);
        assert_eq!(batch.timestamp, timestamp);
        assert_eq!(batch.epoch_num, 42);
        assert_eq!(batch.epoch_hash, epoch_hash);
    }
}
