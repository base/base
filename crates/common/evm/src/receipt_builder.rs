//! Abstraction over receipt building logic to allow plugging different primitive types into
//! [`super::BaseBlockExecutor`].

use alloc::boxed::Box;
use core::fmt::Debug;

use alloy_consensus::{Eip658Value, TransactionEnvelope};
use alloy_evm::{Evm, eth::receipt_builder::ReceiptBuilderCtx};
use base_common_consensus::{
    BaseReceiptEnvelope, BaseTxEnvelope, DepositReceipt, OpTxType, TxBaseReceipt,
};

use crate::SimulationEncoding;

/// Boxed receipt-builder context returned for deposit transactions.
pub(crate) type ReceiptBuilderError<'a, Tx, E> = Box<ReceiptBuilderCtx<'a, Tx, E>>;

/// Type that knows how to build a receipt based on execution result.
#[auto_impl::auto_impl(&, Arc)]
pub trait BaseReceiptBuilder: Debug {
    /// Transaction type.
    type Transaction: TransactionEnvelope<TxType: Send + 'static> + SimulationEncoding;
    /// Receipt type.
    type Receipt;

    /// Builds a receipt given a transaction and the result of the execution.
    ///
    /// `base_tx_committed_phases` is the number of leading call phases that committed when
    /// executing a Base transaction (see [`crate::BaseTxResult::base_tx_committed_phases`]);
    /// it is zero for every other transaction type.
    ///
    /// Note: this method should return `Err` if the transaction is a deposit transaction. In that
    /// case, the `build_deposit_receipt` method will be called.
    fn build_receipt<'a, E: Evm>(
        &self,
        ctx: ReceiptBuilderCtx<'a, <Self::Transaction as TransactionEnvelope>::TxType, E>,
        base_tx_committed_phases: u64,
    ) -> Result<
        Self::Receipt,
        ReceiptBuilderError<'a, <Self::Transaction as TransactionEnvelope>::TxType, E>,
    >;

    /// Builds receipt for a deposit transaction.
    fn build_deposit_receipt(&self, inner: DepositReceipt) -> Self::Receipt;
}

/// Receipt builder operating on base-alloy types.
#[derive(Debug, Default, Clone, Copy)]
#[non_exhaustive]
pub struct AlloyReceiptBuilder;

impl BaseReceiptBuilder for AlloyReceiptBuilder {
    type Transaction = BaseTxEnvelope;
    type Receipt = BaseReceiptEnvelope;

    fn build_receipt<'a, E: Evm>(
        &self,
        ctx: ReceiptBuilderCtx<'a, OpTxType, E>,
        base_tx_committed_phases: u64,
    ) -> Result<Self::Receipt, ReceiptBuilderError<'a, OpTxType, E>> {
        match ctx.tx_type {
            OpTxType::Deposit => Err(Box::new(ctx)),
            ty => {
                let receipt = alloy_consensus::Receipt {
                    status: Eip658Value::Eip658(ctx.result.is_success()),
                    cumulative_gas_used: ctx.cumulative_gas_used,
                    logs: ctx.result.into_logs(),
                }
                .with_bloom();

                Ok(match ty {
                    OpTxType::Legacy => BaseReceiptEnvelope::Legacy(receipt),
                    OpTxType::Eip2930 => BaseReceiptEnvelope::Eip2930(receipt),
                    OpTxType::Eip1559 => BaseReceiptEnvelope::Eip1559(receipt),
                    OpTxType::Eip7702 => BaseReceiptEnvelope::Eip7702(receipt),
                    OpTxType::Deposit => unreachable!(),
                    OpTxType::Base => BaseReceiptEnvelope::Base(
                        receipt.map_receipt(|r| TxBaseReceipt::new(r, base_tx_committed_phases)),
                    ),
                })
            }
        }
    }

    fn build_deposit_receipt(&self, inner: DepositReceipt) -> Self::Receipt {
        BaseReceiptEnvelope::Deposit(inner.with_bloom())
    }
}
