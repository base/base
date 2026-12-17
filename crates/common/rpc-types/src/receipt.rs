//! Receipt types for RPC

use alloy_consensus::{ReceiptWithBloom, TxReceipt};
use alloy_serde::OtherFields;
use base_common_consensus::{BaseReceipt, BaseReceiptEnvelope};
use serde::{Deserialize, Serialize};

use crate::BaseLogResponse;

/// Base transaction receipt type
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[doc(alias = "BaseTxReceipt")]
pub struct BaseTransactionReceipt {
    /// Regular eth transaction receipt including deposit receipts
    #[serde(flatten, serialize_with = "serialize_receipt")]
    pub inner:
        alloy_rpc_types_eth::TransactionReceipt<ReceiptWithBloom<BaseReceipt<BaseLogResponse>>>,
    /// L1 block info of the transaction.
    #[serde(flatten)]
    pub l1_block_info: L1BlockInfo,
}

// The frame envelope already emits `logsBloom` alongside the nested frame receipts.
fn serialize_receipt<S: serde::Serializer>(
    receipt: &alloy_rpc_types_eth::TransactionReceipt<
        ReceiptWithBloom<BaseReceipt<BaseLogResponse>>,
    >,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    if matches!(receipt.inner.receipt, BaseReceipt::Eip8141(_)) {
        receipt.clone().map_inner(|inner| inner.receipt).serialize(serializer)
    } else {
        receipt.serialize(serializer)
    }
}

impl alloy_network_primitives::ReceiptResponse for BaseTransactionReceipt {
    fn contract_address(&self) -> Option<alloy_primitives::Address> {
        self.inner.contract_address
    }

    fn status(&self) -> bool {
        self.inner.inner.status()
    }

    fn block_hash(&self) -> Option<alloy_primitives::BlockHash> {
        self.inner.block_hash
    }

    fn block_number(&self) -> Option<u64> {
        self.inner.block_number
    }

    fn transaction_hash(&self) -> alloy_primitives::TxHash {
        self.inner.transaction_hash
    }

    fn transaction_index(&self) -> Option<u64> {
        self.inner.transaction_index
    }

    fn gas_used(&self) -> u64 {
        self.inner.gas_used
    }

    fn effective_gas_price(&self) -> alloy_primitives::U256 {
        self.inner.effective_gas_price
    }

    fn blob_gas_used(&self) -> Option<u64> {
        self.inner.blob_gas_used
    }

    fn blob_gas_price(&self) -> Option<u128> {
        self.inner.blob_gas_price
    }

    fn from(&self) -> alloy_primitives::Address {
        self.inner.from
    }

    fn to(&self) -> Option<alloy_primitives::Address> {
        self.inner.to
    }

    fn cumulative_gas_used(&self) -> u64 {
        self.inner.inner.cumulative_gas_used()
    }

    fn state_root(&self) -> Option<alloy_primitives::B256> {
        self.inner.inner.status_or_post_state().as_post_state()
    }
}

/// Additional fields for Base chain transaction receipts: <https://github.com/ethereum-optimism/op-geth/blob/f2e69450c6eec9c35d56af91389a1c47737206ca/core/types/receipt.go#L87-L87>
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransactionReceiptFields {
    /// L1 block info.
    #[serde(flatten)]
    pub l1_block_info: L1BlockInfo,
    /* --------------------------------------- Regolith --------------------------------------- */
    /// Deposit nonce for deposit transactions.
    ///
    /// Always null prior to the Regolith upgrade.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "alloy_serde::quantity::opt")]
    pub deposit_nonce: Option<u64>,
    /* ---------------------------------------- Canyon ---------------------------------------- */
    /// Deposit receipt version for deposit transactions.
    ///
    /// Always null prior to the Canyon upgrade.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "alloy_serde::quantity::opt")]
    pub deposit_receipt_version: Option<u64>,
}

/// Serialize/Deserialize l1FeeScalar to/from string
mod l1_fee_scalar_serde {
    use serde::{Deserialize, de};

    pub(super) fn serialize<S>(value: &Option<f64>, s: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use alloc::string::ToString;
        if let Some(v) = value {
            return s.serialize_str(&v.to_string());
        }
        s.serialize_none()
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use alloc::string::String;
        let s: Option<String> = Option::deserialize(deserializer)?;
        if let Some(s) = s {
            return Ok(Some(s.parse::<f64>().map_err(de::Error::custom)?));
        }

        Ok(None)
    }
}

impl TryFrom<TransactionReceiptFields> for OtherFields {
    type Error = serde_json::Error;

    fn try_from(value: TransactionReceiptFields) -> Result<Self, Self::Error> {
        serde_json::to_value(value)?.try_into()
    }
}

/// L1 block info extracted from input of first transaction in every block.
///
/// The subset of [`TransactionReceiptFields`], that encompasses L1 block
/// info:
/// <https://github.com/ethereum-optimism/op-geth/blob/f2e69450c6eec9c35d56af91389a1c47737206ca/core/types/receipt.go#L87-L87>
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct L1BlockInfo {
    /// L1 base fee is the minimum price per unit of gas.
    ///
    /// Present from pre-bedrock as de facto L1 price per unit of gas. L1 base fee after Bedrock.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "alloy_serde::quantity::opt")]
    pub l1_gas_price: Option<u128>,
    /// L1 gas used.
    ///
    /// Present from pre-bedrock, deprecated as of Fjord.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "alloy_serde::quantity::opt")]
    pub l1_gas_used: Option<u128>,
    /// L1 fee for the transaction.
    ///
    /// Present from pre-bedrock.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "alloy_serde::quantity::opt")]
    pub l1_fee: Option<u128>,
    /// L1 fee scalar for the transaction
    ///
    /// Present from pre-bedrock to Ecotone. Null after Ecotone.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "l1_fee_scalar_serde")]
    pub l1_fee_scalar: Option<f64>,
    /* ---------------------------------------- Ecotone ---------------------------------------- */
    /// L1 base fee scalar. Applied to base fee to compute weighted gas price multiplier.
    ///
    /// Always null prior to the Ecotone upgrade.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "alloy_serde::quantity::opt")]
    pub l1_base_fee_scalar: Option<u128>,
    /// L1 blob base fee.
    ///
    /// Always null prior to the Ecotone upgrade.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "alloy_serde::quantity::opt")]
    pub l1_blob_base_fee: Option<u128>,
    /// L1 blob base fee scalar. Applied to blob base fee to compute weighted gas price multiplier.
    ///
    /// Always null prior to the Ecotone upgrade.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "alloy_serde::quantity::opt")]
    pub l1_blob_base_fee_scalar: Option<u128>,
    /* ---------------------------------------- Isthmus ---------------------------------------- */
    /// Operator fee scalar.
    ///
    /// Always null prior to the Isthmus upgrade.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "alloy_serde::quantity::opt")]
    pub operator_fee_scalar: Option<u128>,
    /// Operator fee constant.
    ///
    /// Always null prior to the Isthmus upgrade.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "alloy_serde::quantity::opt")]
    pub operator_fee_constant: Option<u128>,
    /* ---------------------------------------- Jovian ---------------------------------------- */
    /// DA footprint gas scalar. Used to set the DA footprint block limit on the L2.
    ///
    /// Always null prior to the Jovian upgrade.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "alloy_serde::quantity::opt")]
    pub da_footprint_gas_scalar: Option<u16>,
}

impl Eq for L1BlockInfo {}

impl From<BaseTransactionReceipt> for BaseReceiptEnvelope {
    fn from(value: BaseTransactionReceipt) -> Self {
        value.inner.inner.map_receipt(|receipt| receipt.map_logs(|log| log.inner.inner)).into()
    }
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;

    use alloy_primitives::{Address, B256, Bloom, U256};
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn frame_receipt_preserves_nested_status_and_logs() {
        let log = BaseLogResponse { block_timestamp_ms: Some(1234), ..Default::default() };
        let receipt: BaseTransactionReceipt = serde_json::from_value(json!({
            "type": "0x6", "transactionHash": B256::ZERO, "from": Address::ZERO,
            "effectiveGasPrice": U256::MAX, "gasUsed": "0x3", "cumulativeGasUsed": "0x3",
            "payer": Address::ZERO, "logsBloom": Bloom::ZERO,
            "frameReceipts": [
                {"status": "0x1", "gasUsed": "0x3", "executionGasUsed": "0x2", "stateGasUsed": "0x1", "logs": [log]},
                {"status": "0x2", "gasUsed": "0x0", "executionGasUsed": "0x0", "stateGasUsed": "0x0", "logs": []}
            ]
        })).unwrap();
        let encoded = serde_json::to_string(&receipt).unwrap();
        assert_eq!(encoded.matches("\"logsBloom\"").count(), 1);
        let json: Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(json["effectiveGasPrice"], json!(U256::MAX));
        assert_eq!(json["frameReceipts"][1]["status"], "0x2");
        assert_eq!(json["logs"], json["frameReceipts"][0]["logs"]);
        assert_eq!(json["logs"][0]["blockTimestampMs"], "0x4d2");
        let consensus = BaseReceiptEnvelope::from(receipt);
        assert_eq!(consensus.as_eip8141().unwrap().frame_receipts.len(), 2);
        assert_eq!(consensus.logs().len(), 1);
    }

    // <https://github.com/alloy-rs/op-alloy/issues/18>
    #[test]
    fn parse_rpc_receipt() {
        let s = r#"{
        "blockHash": "0x9e6a0fb7e22159d943d760608cc36a0fb596d1ab3c997146f5b7c55c8c718c67",
        "blockNumber": "0x6cfef89",
        "contractAddress": null,
        "cumulativeGasUsed": "0xfa0d",
        "depositNonce": "0x8a2d11",
        "effectiveGasPrice": "0x0",
        "from": "0xdeaddeaddeaddeaddeaddeaddeaddeaddead0001",
        "gasUsed": "0xfa0d",
        "logs": [{
            "address": "0x4200000000000000000000000000000000000015",
            "topics": [],
            "data": "0x",
            "blockHash": "0x9e6a0fb7e22159d943d760608cc36a0fb596d1ab3c997146f5b7c55c8c718c67",
            "blockNumber": "0x6cfef89",
            "blockTimestamp": "0x2a",
            "blockTimestampMs": "0xa4d8",
            "transactionHash": "0xb7c74afdeb7c89fb9de2c312f49b38cb7a850ba36e064734c5223a477e83fdc9",
            "transactionIndex": "0x0",
            "logIndex": "0x0",
            "removed": false
        }],
        "logsBloom": "0x00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
        "status": "0x1",
        "to": "0x4200000000000000000000000000000000000015",
        "transactionHash": "0xb7c74afdeb7c89fb9de2c312f49b38cb7a850ba36e064734c5223a477e83fdc9",
        "transactionIndex": "0x0",
        "type": "0x7e",
        "l1GasPrice": "0x3ef12787",
        "l1GasUsed": "0x1177",
        "l1Fee": "0x5bf1ab43d",
        "l1BaseFeeScalar": "0x1",
        "l1BlobBaseFee": "0x600ab8f05e64",
        "l1BlobBaseFeeScalar": "0x1",
        "operatorFeeScalar": "0x1",
        "operatorFeeConstant": "0x1",
        "daFootprintGasScalar": "0x1"
    }"#;

        let receipt: BaseTransactionReceipt = serde_json::from_str(s).unwrap();
        let value = serde_json::to_value(&receipt).unwrap();
        let expected_value = serde_json::from_str::<serde_json::Value>(s).unwrap();
        assert_eq!(value, expected_value);
        assert!(value.get("blockTimestampMs").is_none());
        assert_eq!(value["logs"][0]["blockTimestamp"], "0x2a");
        assert_eq!(value["logs"][0]["blockTimestampMs"], "0xa4d8");
    }

    #[test]
    fn serialize_empty_base_chain_transaction_receipt_fields_struct() {
        let base_fields = TransactionReceiptFields::default();

        let json = serde_json::to_value(base_fields).unwrap();
        assert_eq!(json, json!({}));
    }

    #[test]
    fn serialize_l1_fee_scalar() {
        let base_fields = TransactionReceiptFields {
            l1_block_info: L1BlockInfo { l1_fee_scalar: Some(0.678), ..Default::default() },
            ..Default::default()
        };

        let json = serde_json::to_value(base_fields).unwrap();

        assert_eq!(json["l1FeeScalar"], serde_json::Value::String("0.678".to_string()));
    }

    #[test]
    fn deserialize_l1_fee_scalar() {
        let json = json!({
            "l1FeeScalar": "0.678"
        });

        let base_fields: TransactionReceiptFields = serde_json::from_value(json).unwrap();
        assert_eq!(base_fields.l1_block_info.l1_fee_scalar, Some(0.678f64));

        let json = json!({
            "l1FeeScalar": Value::Null
        });

        let base_fields: TransactionReceiptFields = serde_json::from_value(json).unwrap();
        assert_eq!(base_fields.l1_block_info.l1_fee_scalar, None);

        let json = json!({});

        let base_fields: TransactionReceiptFields = serde_json::from_value(json).unwrap();
        assert_eq!(base_fields.l1_block_info.l1_fee_scalar, None);
    }
}
