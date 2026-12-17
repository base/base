//! Types related to transactions for Base chains.

use alloy_consensus::{Transaction as TransactionTrait, Typed2718, transaction::Recovered};
use alloy_eips::{eip2930::AccessList, eip7702::SignedAuthorization};
use alloy_primitives::{Address, B256, BlockHash, Bytes, ChainId, TxKind, U256};
use alloy_serde::OtherFields;
use base_common_consensus::{BaseTransactionInfo, BaseTxEnvelope};
use serde::{Deserialize, Serialize};

mod request;
pub use request::BaseTransactionRequest;

/// Base transaction type
#[derive(
    Clone, Debug, PartialEq, Eq, Serialize, Deserialize, derive_more::Deref, derive_more::DerefMut,
)]
#[cfg_attr(all(any(test, feature = "arbitrary"), feature = "k256"), derive(arbitrary::Arbitrary))]
#[serde(try_from = "tx_serde::TransactionSerdeHelper", into = "tx_serde::TransactionSerdeHelper")]
pub struct Transaction {
    /// Ethereum Transaction Types
    #[deref]
    #[deref_mut]
    pub inner: alloy_rpc_types_eth::Transaction<BaseTxEnvelope>,

    /// Full block timestamp in milliseconds when sub-second timing is available.
    pub block_timestamp_ms: Option<u64>,

    /// Nonce for deposit transactions. Only present in RPC responses.
    pub deposit_nonce: Option<u64>,

    /// Deposit receipt version for deposit transactions post-canyon
    pub deposit_receipt_version: Option<u64>,
}

impl Transaction {
    /// Converts a consensus `tx` with an additional context `tx_info` into an RPC [`Transaction`].
    pub fn from_transaction(tx: Recovered<BaseTxEnvelope>, tx_info: BaseTransactionInfo) -> Self {
        let base_fee = tx_info.inner.base_fee;
        let effective_gas_price = if tx.is_deposit() {
            // For deposits, we must always set the `gasPrice` field to 0 in rpc
            // deposit tx don't have a gas price field, but serde of `Transaction` will take care of
            // it
            U256::ZERO
        } else {
            base_fee
                .map(|base_fee| {
                    tx.effective_tip_per_gas_u256(base_fee)
                        .unwrap_or_default()
                        .saturating_add(U256::from(base_fee))
                })
                .unwrap_or_else(|| tx.max_fee_per_gas_u256())
        };

        Self {
            inner: alloy_rpc_types_eth::Transaction {
                inner: tx,
                block_hash: tx_info.inner.block_hash,
                block_number: tx_info.inner.block_number,
                block_timestamp: tx_info.inner.block_timestamp,
                transaction_index: tx_info.inner.index,
                effective_gas_price: Some(effective_gas_price),
            },
            block_timestamp_ms: tx_info.block_timestamp_ms,
            deposit_nonce: tx_info.deposit_meta.deposit_nonce,
            deposit_receipt_version: tx_info.deposit_meta.deposit_receipt_version,
        }
    }
}

impl Typed2718 for Transaction {
    fn ty(&self) -> u8 {
        self.inner.ty()
    }
}

impl TransactionTrait for Transaction {
    fn frame_transaction(&self) -> Option<&alloy_consensus::TxEip8141> {
        self.inner.frame_transaction()
    }

    fn max_fee_per_gas_u256(&self) -> U256 {
        self.inner.max_fee_per_gas_u256()
    }

    fn max_priority_fee_per_gas_u256(&self) -> Option<U256> {
        self.inner.max_priority_fee_per_gas_u256()
    }

    fn max_fee_per_blob_gas_u256(&self) -> Option<U256> {
        self.inner.max_fee_per_blob_gas_u256()
    }

    fn priority_fee_or_price_u256(&self) -> U256 {
        self.inner.priority_fee_or_price_u256()
    }

    fn effective_gas_price_u256(&self, base_fee: Option<u64>) -> U256 {
        self.inner.effective_gas_price_u256(base_fee)
    }

    fn effective_tip_per_gas_u256(&self, base_fee: u64) -> Option<U256> {
        self.inner.effective_tip_per_gas_u256(base_fee)
    }

    fn chain_id(&self) -> Option<ChainId> {
        self.inner.chain_id()
    }

    fn nonce(&self) -> u64 {
        self.inner.nonce()
    }

    fn gas_limit(&self) -> u64 {
        self.inner.gas_limit()
    }

    fn gas_price(&self) -> Option<u128> {
        self.inner.gas_price()
    }

    fn max_fee_per_gas(&self) -> u128 {
        self.inner.max_fee_per_gas()
    }

    fn max_priority_fee_per_gas(&self) -> Option<u128> {
        self.inner.max_priority_fee_per_gas()
    }

    fn max_fee_per_blob_gas(&self) -> Option<u128> {
        self.inner.max_fee_per_blob_gas()
    }

    fn priority_fee_or_price(&self) -> u128 {
        self.inner.priority_fee_or_price()
    }

    fn effective_gas_price(&self, base_fee: Option<u64>) -> u128 {
        self.inner.effective_gas_price(base_fee)
    }

    fn is_dynamic_fee(&self) -> bool {
        self.inner.is_dynamic_fee()
    }

    fn kind(&self) -> TxKind {
        self.inner.kind()
    }

    fn is_create(&self) -> bool {
        self.inner.is_create()
    }

    fn to(&self) -> Option<Address> {
        self.inner.to()
    }

    fn value(&self) -> U256 {
        self.inner.value()
    }

    fn input(&self) -> &Bytes {
        self.inner.input()
    }

    fn access_list(&self) -> Option<&AccessList> {
        self.inner.access_list()
    }

    fn blob_versioned_hashes(&self) -> Option<&[B256]> {
        self.inner.blob_versioned_hashes()
    }

    fn authorization_list(&self) -> Option<&[SignedAuthorization]> {
        self.inner.authorization_list()
    }
}

impl alloy_network_primitives::TransactionResponse for Transaction {
    fn tx_hash(&self) -> alloy_primitives::TxHash {
        self.inner.tx_hash()
    }

    fn block_hash(&self) -> Option<BlockHash> {
        self.inner.block_hash()
    }

    fn block_number(&self) -> Option<u64> {
        self.inner.block_number()
    }

    fn transaction_index(&self) -> Option<u64> {
        self.inner.transaction_index()
    }

    fn from(&self) -> Address {
        self.inner.from()
    }
}

/// Base chain-specific transaction fields
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BaseTransactionFields {
    /// The ETH value to mint on L2
    #[serde(default, skip_serializing_if = "Option::is_none", with = "alloy_serde::quantity::opt")]
    pub mint: Option<u128>,
    /// Hash that uniquely identifies the source of the deposit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_hash: Option<B256>,
    /// Field indicating whether the transaction is a system transaction, and therefore
    /// exempt from the L2 gas limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_system_tx: Option<bool>,
    /// Deposit receipt version for deposit transactions post-canyon
    #[serde(default, skip_serializing_if = "Option::is_none", with = "alloy_serde::quantity::opt")]
    pub deposit_receipt_version: Option<u64>,
}

impl TryFrom<BaseTransactionFields> for OtherFields {
    type Error = serde_json::Error;

    fn try_from(value: BaseTransactionFields) -> Result<Self, Self::Error> {
        serde_json::to_value(value)?.try_into()
    }
}

impl AsRef<BaseTxEnvelope> for Transaction {
    fn as_ref(&self) -> &BaseTxEnvelope {
        self.inner.as_ref()
    }
}

mod tx_serde {
    //! Helper module for serializing and deserializing Base [`Transaction`].
    //!
    //! This is needed because we might need to deserialize the `from` field into both
    //! [`alloy_consensus::transaction::Recovered::signer`] which resides in
    //! [`alloy_rpc_types_eth::Transaction::inner`] and [`base_common_consensus::TxDeposit::from`].
    //!
    //! Additionally, we need similar logic for the `gasPrice` field
    use alloy_consensus::{Transaction as TransactionTrait, transaction::Recovered};
    use base_common_consensus::BaseTxEnvelope;
    use serde::{Deserialize, Serialize, de::Error};

    use super::{Address, BlockHash, Transaction, U256};

    /// Helper struct which will be flattened into the transaction and will only contain `from`
    /// field if inner [`BaseTxEnvelope`] did not consume it.
    #[derive(Serialize, Deserialize)]
    struct OptionalFields {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<Address>,
        #[serde(default, rename = "gasPrice", skip_serializing_if = "Option::is_none")]
        effective_gas_price: Option<U256>,
        #[serde(
            default,
            rename = "nonce",
            skip_serializing_if = "Option::is_none",
            with = "alloy_serde::quantity::opt"
        )]
        deposit_nonce: Option<u64>,
    }

    #[derive(Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub(crate) struct TransactionSerdeHelper {
        #[serde(flatten)]
        inner: BaseTxEnvelope,
        #[serde(default)]
        block_hash: Option<BlockHash>,
        #[serde(default, with = "alloy_serde::quantity::opt")]
        block_number: Option<u64>,
        #[serde(default, with = "alloy_serde::quantity::opt")]
        transaction_index: Option<u64>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "alloy_serde::quantity::opt"
        )]
        block_timestamp: Option<u64>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "alloy_serde::quantity::opt"
        )]
        block_timestamp_ms: Option<u64>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "alloy_serde::quantity::opt"
        )]
        deposit_receipt_version: Option<u64>,

        #[serde(flatten)]
        other: OptionalFields,
    }

    impl From<Transaction> for TransactionSerdeHelper {
        fn from(value: Transaction) -> Self {
            let Transaction {
                inner:
                    alloy_rpc_types_eth::Transaction {
                        inner,
                        block_hash,
                        block_number,
                        block_timestamp,
                        transaction_index,
                        effective_gas_price,
                    },
                block_timestamp_ms,
                deposit_receipt_version,
                deposit_nonce,
            } = value;

            // Deposits and frames carry their own `from`.
            let from = if inner.as_deposit().is_some() || inner.frame_transaction().is_some() {
                None
            } else {
                Some(inner.signer())
            };

            // if inner transaction has its own `gasPrice` don't serialize it in this struct.
            let effective_gas_price = effective_gas_price.filter(|_| inner.gas_price().is_none());

            Self {
                inner: inner.into_inner(),
                block_hash,
                block_number,
                transaction_index,
                block_timestamp,
                block_timestamp_ms,
                deposit_receipt_version,
                other: OptionalFields { from, effective_gas_price, deposit_nonce },
            }
        }
    }

    impl TryFrom<TransactionSerdeHelper> for Transaction {
        type Error = serde_json::Error;

        fn try_from(value: TransactionSerdeHelper) -> Result<Self, Self::Error> {
            let TransactionSerdeHelper {
                inner,
                block_hash,
                block_number,
                transaction_index,
                block_timestamp,
                block_timestamp_ms,
                deposit_receipt_version,
                other,
            } = value;

            // Try to get `from` field from inner envelope or from `MaybeFrom`, otherwise return
            // error
            let from = if let Some(from) = other.from {
                from
            } else {
                inner
                    .as_deposit()
                    .map(|v| v.from)
                    .or_else(|| inner.frame_transaction().map(|tx| tx.sender))
                    .ok_or_else(|| serde_json::Error::custom("missing `from` field"))?
            };

            // Only serialize deposit_nonce if inner transaction is deposit to avoid duplicated keys
            let deposit_nonce = other.deposit_nonce.filter(|_| inner.is_deposit());

            let effective_gas_price =
                other.effective_gas_price.or_else(|| inner.gas_price().map(U256::from));

            Ok(Self {
                inner: alloy_rpc_types_eth::Transaction {
                    inner: Recovered::new_unchecked(inner, from),
                    block_hash,
                    block_number,
                    block_timestamp,
                    transaction_index,
                    effective_gas_price,
                },
                block_timestamp_ms,
                deposit_receipt_version,
                deposit_nonce,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use alloy_consensus::TxEip8141;
    use alloy_eips::eip8141::Frame;
    use alloy_primitives::Sealable;

    use super::*;

    #[test]
    fn frame_response_has_one_sender_and_full_width_gas_price() {
        let sender = Address::repeat_byte(1);
        let mut frame = TxEip8141 { sender, frames: vec![Frame::default()], ..Default::default() };
        frame.fees.max_fee = U256::MAX;
        frame.fees.max_priority_fee_per_gas = U256::MAX;
        let tx = Transaction::from_transaction(
            Recovered::new_unchecked(BaseTxEnvelope::Eip8141(frame.seal_slow()), sender),
            BaseTransactionInfo::default(),
        );
        assert!(tx.inner.effective_gas_price.unwrap() > U256::from(u128::MAX));
        let encoded = serde_json::to_string(&tx).unwrap();
        assert_eq!(encoded.matches("\"from\"").count(), 1);
        assert_eq!(serde_json::from_str::<Transaction>(&encoded).unwrap(), tx);
    }

    #[test]
    fn can_deserialize_deposit() {
        // cast rpc eth_getTransactionByHash
        // 0xbc9329afac05556497441e2b3ee4c5d4da7ca0b2a4c212c212d0739e94a24df9
        let rpc_tx = r#"{"blockHash":"0x9d86bb313ebeedf4f9f82bf8a19b426be656a365648a7c089b618771311db9f9","blockNumber":"0x798ad0b","hash":"0xbc9329afac05556497441e2b3ee4c5d4da7ca0b2a4c212c212d0739e94a24df9","transactionIndex":"0x0","type":"0x7e","nonce":"0x152ea95","input":"0x440a5e200000146b000f79c50000000000000003000000006725333f000000000141e287000000000000000000000000000000000000000000000000000000012439ee7e0000000000000000000000000000000000000000000000000000000063f363e973e96e7145ff001c81b9562cba7b6104eeb12a2bc4ab9f07c27d45cd81a986620000000000000000000000006887246668a3b87f54deb3b94ba47a6f63f32985","mint":"0x0","sourceHash":"0x04e9a69416471ead93b02f0c279ab11ca0b635db5c1726a56faf22623bafde52","r":"0x0","s":"0x0","v":"0x0","yParity":"0x0","gas":"0xf4240","from":"0xdeaddeaddeaddeaddeaddeaddeaddeaddead0001","to":"0x4200000000000000000000000000000000000015","depositReceiptVersion":"0x1","value":"0x0","gasPrice":"0x0"}"#;

        let tx = serde_json::from_str::<Transaction>(rpc_tx).unwrap();

        let BaseTxEnvelope::Deposit(inner) = tx.as_ref() else {
            panic!("Expected deposit transaction");
        };
        assert_eq!(tx.inner.inner.signer(), inner.from);
        assert_eq!(tx.deposit_nonce, Some(22211221));
        assert_eq!(tx.inner.effective_gas_price, Some(U256::ZERO));

        let deserialized = serde_json::to_value(&tx).unwrap();
        let expected = serde_json::from_str::<serde_json::Value>(rpc_tx).unwrap();
        similar_asserts::assert_eq!(deserialized, expected);
    }

    #[test]
    fn ordinary_transaction_serialization_is_unchanged() {
        let rpc_tx = r#"{"blockHash":"0x7e5d03caac4eb2b613ae9c919ef3afcc8ed0e384f31ee746381d3c8739475d2a","blockNumber":"0x4","from":"0x7435ed30a8b4aeb0877cef0c6e8cffe834eb865f","gas":"0x5208","gasPrice":"0x23237dee","hash":"0x3f38cdc805c02e152bfed34471a3a13a786fed436b3aec0c3eca35d23e2cdd2c","input":"0x","nonce":"0xc","to":"0x4dde844b71bcdf95512fb4dc94e84fb67b512ed8","transactionIndex":"0x0","value":"0x1","type":"0x0","chainId":"0xc72dd9d5e883e","v":"0x18e5bb3abd10a0","r":"0x3d61f5d7e93eecd0669a31eb640ab3349e9e5868a44c2be1337c90a893b51990","s":"0xc55f44ba123af37d0e73ed75e578647c3f473805349936f64ea902ea9e03bc7"}"#;

        let tx = serde_json::from_str::<Transaction>(rpc_tx).unwrap();
        let serialized = serde_json::to_string(&tx).unwrap();

        assert_eq!(serialized.matches("\"hash\":").count(), 1);
        let actual = serde_json::from_str::<serde_json::Value>(&serialized).unwrap();
        let expected = serde_json::from_str::<serde_json::Value>(rpc_tx).unwrap();
        similar_asserts::assert_eq!(actual, expected);
    }
}
