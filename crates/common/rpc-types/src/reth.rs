//! Reth compatibility implementations for RPC types.

use core::convert::Infallible;

use alloy_consensus::{SignableTransaction, error::ValueError};
use alloy_evm::{
    EvmEnv,
    env::BlockEnvironment,
    rpc::{EthTxEnvError, TryIntoTxEnv},
};
use alloy_network::TxSigner;
use alloy_primitives::{Address, Bytes};
use alloy_signer::Signature;
use base_common_consensus::{BaseTransactionInfo, BaseTxEnvelope};
use base_common_evm::BaseTransaction as BaseRevm;
use reth_rpc_convert::{FromConsensusTx, SignTxRequestError, SignableTxRequest, TryIntoSimTx};
use revm::context::TxEnv;

use crate::{
    BaseHeaderResponse, BaseLogResponse, BaseTransactionReceipt, BaseTransactionRequest,
    Transaction,
};

/// Base response types used by Reth's `eth_` RPC implementation.
#[derive(Clone, Copy, Debug, Default)]
pub struct BaseRpcTypes;

impl reth_rpc_convert::RpcTypes for BaseRpcTypes {
    type Header = BaseHeaderResponse;
    type Receipt = BaseTransactionReceipt;
    type Log = BaseLogResponse;
    type TransactionResponse = Transaction;
    type TransactionRequest = BaseTransactionRequest;
}

impl FromConsensusTx<BaseTxEnvelope> for Transaction {
    type TxInfo = BaseTransactionInfo;
    type Err = Infallible;

    fn from_consensus_tx(
        tx: BaseTxEnvelope,
        signer: Address,
        tx_info: BaseTransactionInfo,
    ) -> Result<Self, Infallible> {
        Ok(Self::from_transaction(
            alloy_consensus::transaction::Recovered::new_unchecked(tx, signer),
            tx_info,
        ))
    }
}

impl<Spec, Block: BlockEnvironment> TryIntoTxEnv<BaseRevm<TxEnv>, Spec, Block>
    for BaseTransactionRequest
{
    type Err = EthTxEnvError;

    fn try_into_tx_env(self, evm_env: &EvmEnv<Spec, Block>) -> Result<BaseRevm<TxEnv>, Self::Err> {
        let max_fee_per_gas = self.as_ref().max_fee_per_gas;
        let mut base: TxEnv = self.as_ref().clone().try_into_tx_env(evm_env)?;
        // The standard conversion prices an EIP-1559 request at its effective gas price.
        // Keep the fee cap as the price instead, as a signed transaction carries it, so the
        // gas the sender can afford is bounded by `gas * maxFeePerGas + value`, the same
        // balance the transaction pool requires. The EVM still charges
        // `min(maxFeePerGas, baseFee + maxPriorityFeePerGas)`; a missing tip is zero, since
        // revm would otherwise charge the full cap.
        if let Some(max_fee_per_gas) = max_fee_per_gas {
            base.gas_price = max_fee_per_gas;
            base.gas_priority_fee.get_or_insert(0);
        }
        Ok(BaseRevm {
            base,
            enveloped_tx: Some(Bytes::new()),
            enveloped_tx_fastlz_size: None,
            deposit: Default::default(),
        })
    }
}

impl TryIntoSimTx<BaseTxEnvelope> for BaseTransactionRequest {
    fn try_into_sim_tx(self) -> Result<BaseTxEnvelope, ValueError<Self>> {
        let tx = self
            .build_typed_tx()
            .map_err(|request| ValueError::new(request, "Required fields missing"))?;

        // Create an empty signature for the transaction.
        let signature = Signature::new(Default::default(), Default::default(), false);

        Ok(tx.into_signed(signature).into())
    }
}

impl SignableTxRequest<BaseTxEnvelope> for BaseTransactionRequest {
    async fn try_build_and_sign(
        self,
        signer: impl TxSigner<Signature> + Send,
    ) -> Result<BaseTxEnvelope, SignTxRequestError> {
        let mut tx =
            self.build_typed_tx().map_err(|_| SignTxRequestError::InvalidTransactionRequest)?;

        // sanity check: deposit transactions must not be signed by the user
        if tx.is_deposit() {
            return Err(SignTxRequestError::InvalidTransactionRequest);
        }

        let signature = signer.sign_transaction(&mut tx).await?;

        Ok(tx.into_signed(signature).into())
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::address;
    use revm::context_interface::Transaction as RevmTransaction;
    use serde_json::json;

    use super::*;

    const SENDER: Address = address!("0x00000000000000000000000000000000000000a1");

    /// An EIP-1559 request keeps its fee cap as the price, which bounds the gas the sender
    /// can afford, while the EVM charges base fee + tip, or the base fee when no tip is given.
    #[test]
    fn standard_tx_env_keeps_the_fee_cap_as_price() {
        let mut env = EvmEnv::<revm::primitives::hardfork::SpecId>::default();
        env.block_env.basefee = 7;
        let convert = |request: serde_json::Value| {
            let request: BaseTransactionRequest = serde_json::from_value(request).unwrap();
            TryIntoTxEnv::<BaseRevm<TxEnv>, _, _>::try_into_tx_env(request, &env).unwrap()
        };

        let tx = convert(
            json!({ "to": SENDER, "maxFeePerGas": "0x100", "maxPriorityFeePerGas": "0x2" }),
        );
        assert_eq!(tx.base.gas_price, 0x100);
        assert_eq!(RevmTransaction::effective_gas_price(&tx, 7), 9);

        let tx = convert(json!({ "to": SENDER, "maxFeePerGas": "0x100" }));
        assert_eq!(tx.base.gas_price, 0x100);
        assert_eq!(RevmTransaction::effective_gas_price(&tx, 7), 7);

        // A legacy gas price is unchanged.
        let tx = convert(json!({ "to": SENDER, "gasPrice": "0x10" }));
        assert_eq!(tx.base.gas_price, 0x10);
        assert_eq!(RevmTransaction::effective_gas_price(&tx, 7), 0x10);
    }
}
