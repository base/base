//! Reth compatibility implementations for RPC types.

use core::convert::Infallible;

use alloy_consensus::{SignableTransaction, error::ValueError, transaction::Recovered};
use alloy_network::TxSigner;
use alloy_primitives::{Address, Sealable};
use alloy_signer::Signature;
use base_common_consensus::{BaseTransactionInfo, BaseTxEnvelope};
use base_common_evm2::BaseTxEnvelope as ExecutionTx;
use evm2::ethereum::{RecoveredTxEnvelope, TxEnvelope};
use reth_evm::EvmEnv;
use reth_rpc_convert::{
    EthTxEnvError, FromConsensusTx, SignTxRequestError, SignableTxRequest, TryIntoSimTx,
    TryIntoTxEnv,
};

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

impl<Env: EvmEnv> TryIntoTxEnv<Recovered<ExecutionTx>, Env> for BaseTransactionRequest {
    type Err = EthTxEnvError;
    fn try_into_tx_env(self, env: &Env) -> Result<Recovered<ExecutionTx>, Self::Err> {
        let request = self.as_ref();
        let converted: RecoveredTxEnvelope = request.clone().try_into_tx_env(env)?;
        // Preserve the cap for affordability checks, even when the effective price is lower.
        let (mut tx, caller) = converted.into_parts();
        if let Some(cap) = request.max_fee_per_gas {
            let tip = request.max_priority_fee_per_gas.unwrap_or_default();
            match &mut tx {
                TxEnvelope::Eip1559(inner) => {
                    inner.max_fee_per_gas = cap;
                    inner.max_priority_fee_per_gas = tip;
                }
                TxEnvelope::Eip4844(inner) => {
                    let blob: &mut alloy_consensus::TxEip4844 = inner.as_mut();
                    blob.max_fee_per_gas = cap;
                    blob.max_priority_fee_per_gas = tip;
                }
                TxEnvelope::Eip7702(inner) => {
                    inner.max_fee_per_gas = cap;
                    inner.max_priority_fee_per_gas = tip;
                }
                _ => {}
            }
        }
        // RPC calls have no posted L1 data.
        Ok(Recovered::new_unchecked(ExecutionTx::simulation(tx), caller))
    }
}

impl TryIntoSimTx<BaseTxEnvelope> for BaseTransactionRequest {
    fn try_into_sim_tx(self) -> Result<BaseTxEnvelope, ValueError<Self>> {
        let tx = self
            .build_typed_tx()
            .map_err(|request| ValueError::new(request, "Required fields missing"))?;

        if let base_common_consensus::BaseTypedTransaction::Eip8141(frame) = tx {
            return Ok(BaseTxEnvelope::Eip8141(frame.seal_slow()));
        }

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
        if self.as_ref().preferred_type().is_eip8141() {
            // Reth signs proof placeholders rather than adding an outer signature.
            let signed: alloy_consensus::EthereumTxEnvelope<alloy_consensus::TxEip4844> =
                Into::<alloy_rpc_types_eth::TransactionRequest>::into(self)
                    .try_build_and_sign(signer)
                    .await?;
            return match signed {
                alloy_consensus::EthereumTxEnvelope::Eip8141(frame) => {
                    Ok(BaseTxEnvelope::Eip8141(frame))
                }
                _ => Err(SignTxRequestError::InvalidTransactionRequest),
            };
        }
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
    use alloy_consensus::Transaction as _;
    use alloy_primitives::address;
    use reth_evm_ethereum::EthEvmEnv;
    use serde_json::json;

    use super::*;

    const SENDER: Address = address!("0x00000000000000000000000000000000000000a1");

    /// An EIP-1559 request keeps its fee cap as the price, which bounds the gas the sender
    /// can afford, while the EVM charges base fee + tip, or the base fee when no tip is given.
    #[test]
    fn standard_tx_env_keeps_the_fee_cap_as_price() {
        let mut env = EthEvmEnv::<evm2::BaseEvmTypes>::default();
        env.block.basefee = alloy_primitives::U256::from(7);
        let convert = |request: serde_json::Value| {
            let request: BaseTransactionRequest = serde_json::from_value(request).unwrap();
            TryIntoTxEnv::<Recovered<ExecutionTx>, _>::try_into_tx_env(request, &env)
                .unwrap()
                .inner()
                .as_standard()
                .unwrap()
                .clone()
        };

        let tx = convert(
            json!({ "to": SENDER, "maxFeePerGas": "0x100", "maxPriorityFeePerGas": "0x2" }),
        );
        assert_eq!(tx.max_fee_per_gas(), 0x100);
        assert_eq!(tx.effective_gas_price(Some(7)), 9);

        let tx = convert(json!({ "to": SENDER, "maxFeePerGas": "0x100" }));
        assert_eq!(tx.max_fee_per_gas(), 0x100);
        assert_eq!(tx.effective_gas_price(Some(7)), 7);

        // A legacy gas price is unchanged.
        let tx = convert(json!({ "to": SENDER, "gasPrice": "0x10" }));
        assert_eq!(tx.max_fee_per_gas(), 0x10);
        assert_eq!(tx.effective_gas_price(Some(7)), 0x10);
    }
}
