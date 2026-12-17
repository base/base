use alloy_consensus::Receipt;
use base_common_consensus::{BaseReceipt, DepositReceipt, OpTxType};

/// Constructs Base receipts from execution outcomes, including fork-specific deposit metadata.
pub trait BaseReceiptBuilder: core::fmt::Debug {
    /// Wraps the transaction's receipt according to its envelope type.
    fn build_receipt(
        &self,
        ty: OpTxType,
        inner: Receipt,
        deposit_nonce: Option<u64>,
        deposit_receipt_version: Option<u64>,
    ) -> BaseReceipt;
}

/// Receipt builder for the Base node.
#[derive(Debug, Default, Clone, Copy)]
#[non_exhaustive]
pub struct BaseRethReceiptBuilder;

impl BaseReceiptBuilder for BaseRethReceiptBuilder {
    fn build_receipt(
        &self,
        ty: OpTxType,
        inner: Receipt,
        deposit_nonce: Option<u64>,
        deposit_receipt_version: Option<u64>,
    ) -> BaseReceipt {
        match ty {
            OpTxType::Legacy => BaseReceipt::Legacy(inner),
            OpTxType::Eip1559 => BaseReceipt::Eip1559(inner),
            OpTxType::Eip2930 => BaseReceipt::Eip2930(inner),
            OpTxType::Eip7702 => BaseReceipt::Eip7702(inner),
            OpTxType::Eip8141 => unreachable!("frame receipts require the native frame result"),
            OpTxType::Deposit => BaseReceipt::Deposit(DepositReceipt {
                inner,
                deposit_nonce,
                deposit_receipt_version,
            }),
        }
    }
}
