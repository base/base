use alloc::vec::Vec;

use alloy_consensus::{
    Sealed, SignableTransaction, Signed, TxEip1559, TxEip4844, TypedTransaction,
};
use alloy_eips::{
    eip4844::{Blob, BlobTransactionSidecar, Bytes48},
    eip7594::{BlobTransactionSidecarEip7594, BlobTransactionSidecarVariant},
    eip7702::SignedAuthorization,
};
#[cfg(feature = "network")]
use alloy_network::TransactionBuilder;
use alloy_network_primitives::TransactionBuilder7702;
use alloy_primitives::{Address, B256, Bytes, ChainId, Signature, TxKind, U256};
use alloy_rpc_types_eth::{AccessList, FrameRequest, TransactionInput, TransactionRequest};
use base_common_consensus::{BaseTxEnvelope, BaseTypedTransaction, TxDeposit};
use serde::{Deserialize, Deserializer, Serialize};

use crate::Transaction;

/// Builder for [`BaseTypedTransaction`].
///
/// Deserialization is a single pass over the JSON object rather than
/// `#[serde(flatten)]`, which would buffer the whole object before decoding
/// the fields. Every key decodes straight into its typed field, so a value of
/// the wrong type fails at its first token, and unknown keys are
/// skipped without being buffered.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct BaseTransactionRequest {
    inner: TransactionRequest,
}

impl<'de> Deserialize<'de> for BaseTransactionRequest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        /// Blobs decoded through alloy's helper, which keeps each blob off the stack
        /// in debug builds.
        #[derive(Deserialize)]
        struct Blobs(
            #[serde(deserialize_with = "alloy_eips::eip4844::deserialize_blobs")] Vec<Blob>,
        );

        /// Every request key, so unknown keys are skipped rather than
        /// buffered. The [`TransactionRequest`] keys (including those of its
        /// flattened `input` and blob `sidecar`) use its own field types.
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Wire {
            from: Option<Address>,
            to: Option<TxKind>,
            #[serde(default, with = "alloy_serde::quantity::opt")]
            gas_price: Option<u128>,
            #[serde(default, with = "alloy_serde::quantity::opt")]
            max_fee_per_gas: Option<u128>,
            max_priority_fee_per_gas: Option<U256>,
            nonce_keys: Option<Vec<U256>>,
            frames: Option<Vec<FrameRequest>>,
            max_fee: Option<U256>,
            #[serde(default, with = "alloy_serde::quantity::opt")]
            max_fee_per_blob_gas: Option<u128>,
            #[serde(default, with = "alloy_serde::quantity::opt")]
            gas: Option<u64>,
            value: Option<U256>,
            input: Option<Bytes>,
            data: Option<Bytes>,
            #[serde(default, with = "alloy_serde::quantity::opt")]
            nonce: Option<u64>,
            #[serde(default, with = "alloy_serde::quantity::opt")]
            chain_id: Option<ChainId>,
            access_list: Option<AccessList>,
            #[serde(default, rename = "type", with = "alloy_serde::quantity::opt")]
            transaction_type: Option<u8>,
            blob_versioned_hashes: Option<Vec<B256>>,
            blobs: Option<Blobs>,
            commitments: Option<Vec<Bytes48>>,
            proofs: Option<Vec<Bytes48>>,
            cell_proofs: Option<Vec<Bytes48>>,
            authorization_list: Option<Vec<SignedAuthorization>>,
        }

        let wire = Wire::deserialize(deserializer)?;
        let eip8141_priority_fee =
            wire.max_priority_fee_per_gas.filter(|fee| *fee > U256::from(u128::MAX));
        if eip8141_priority_fee.is_some()
            && wire.transaction_type != Some(alloy_consensus::TxType::Eip8141 as u8)
            && wire.max_fee.is_none()
            && wire.frames.is_none()
            && wire.nonce_keys.is_none()
        {
            return Err(serde::de::Error::custom(
                "maxPriorityFeePerGas exceeds u128 for an ordinary transaction",
            ));
        }
        // Match Alloy: ignore incomplete sidecars, but reject ambiguous proof formats.
        let sidecar =
            match (wire.blobs, wire.commitments, wire.proofs, wire.cell_proofs) {
                (Some(Blobs(blobs)), Some(commitments), Some(proofs), None) => {
                    Some(BlobTransactionSidecarVariant::Eip4844(BlobTransactionSidecar::new(
                        blobs,
                        commitments,
                        proofs,
                    )))
                }
                (Some(Blobs(blobs)), Some(commitments), None, Some(cell_proofs)) => {
                    Some(BlobTransactionSidecarVariant::Eip7594(
                        BlobTransactionSidecarEip7594::new(blobs, commitments, cell_proofs),
                    ))
                }
                (_, _, Some(_), Some(_)) => {
                    return Err(serde::de::Error::custom(
                        "Both 'cellProofs' and 'proofs' cannot be present",
                    ));
                }
                _ => None,
            };
        let inner = TransactionRequest {
            from: wire.from,
            to: wire.to,
            gas_price: wire.gas_price,
            max_fee_per_gas: wire.max_fee_per_gas,
            max_priority_fee_per_gas: wire
                .max_priority_fee_per_gas
                .and_then(|fee| fee.try_into().ok()),
            nonce_keys: wire.nonce_keys,
            frames: wire.frames,
            max_fee: wire.max_fee,
            eip8141_priority_fee,
            max_fee_per_blob_gas: wire.max_fee_per_blob_gas,
            gas: wire.gas,
            value: wire.value,
            input: TransactionInput { input: wire.input, data: wire.data },
            nonce: wire.nonce,
            chain_id: wire.chain_id,
            access_list: wire.access_list,
            transaction_type: wire.transaction_type,
            blob_versioned_hashes: wire.blob_versioned_hashes,
            sidecar,
            authorization_list: wire.authorization_list,
        };
        Ok(Self { inner })
    }
}

impl AsRef<TransactionRequest> for BaseTransactionRequest {
    fn as_ref(&self) -> &TransactionRequest {
        &self.inner
    }
}

impl AsMut<TransactionRequest> for BaseTransactionRequest {
    fn as_mut(&mut self) -> &mut TransactionRequest {
        &mut self.inner
    }
}

impl From<TransactionRequest> for BaseTransactionRequest {
    fn from(inner: TransactionRequest) -> Self {
        Self { inner }
    }
}

impl BaseTransactionRequest {
    /// Sets the `from` field in the call to the provided address
    #[inline]
    pub const fn from(mut self, from: Address) -> Self {
        self.inner.from = Some(from);
        self
    }

    /// Sets the transactions type for the transactions.
    #[doc(alias = "tx_type")]
    pub const fn transaction_type(mut self, transaction_type: u8) -> Self {
        self.inner.transaction_type = Some(transaction_type);
        self
    }

    /// Sets the gas limit for the transaction.
    pub const fn gas_limit(mut self, gas_limit: u64) -> Self {
        self.inner.gas = Some(gas_limit);
        self
    }

    /// Sets the nonce for the transaction.
    pub const fn nonce(mut self, nonce: u64) -> Self {
        self.inner.nonce = Some(nonce);
        self
    }

    /// Sets the maximum fee per gas for the transaction.
    pub const fn max_fee_per_gas(mut self, max_fee_per_gas: u128) -> Self {
        self.inner.max_fee_per_gas = Some(max_fee_per_gas);
        self
    }

    /// Sets the maximum priority fee per gas for the transaction.
    pub const fn max_priority_fee_per_gas(mut self, max_priority_fee_per_gas: u128) -> Self {
        self.inner.max_priority_fee_per_gas = Some(max_priority_fee_per_gas);
        self
    }

    /// Sets the recipient address for the transaction.
    #[inline]
    pub const fn to(mut self, to: Address) -> Self {
        self.inner.to = Some(TxKind::Call(to));
        self
    }

    /// Sets the value (amount) for the transaction.
    pub const fn value(mut self, value: U256) -> Self {
        self.inner.value = Some(value);
        self
    }

    /// Sets the chain ID for the transaction.
    pub const fn chain_id(mut self, chain_id: ChainId) -> Self {
        self.inner.chain_id = Some(chain_id);
        self
    }

    /// Sets the input data as deploy (CREATE) bytecode.
    pub fn deploy_code(mut self, code: impl Into<Bytes>) -> Self {
        self.inner.to = Some(TxKind::Create);
        self.inner.input.input = Some(code.into());
        self
    }

    /// Sets the access list for the transaction.
    pub fn access_list(mut self, access_list: AccessList) -> Self {
        self.inner.access_list = Some(access_list);
        self
    }

    /// Sets the input data for the transaction.
    pub fn input(mut self, input: TransactionInput) -> Self {
        self.inner.input = input;
        self
    }

    /// Builds [`BaseTypedTransaction`] from this builder. See [`TransactionRequest::build_typed_tx`]
    /// for more info.
    ///
    /// Note that EIP-4844 transactions are not supported on Base chains and will be converted into
    /// EIP-1559 transactions.
    #[allow(clippy::result_large_err)]
    pub fn build_typed_tx(self) -> Result<BaseTypedTransaction, Self> {
        let tx = self.inner.build_typed_tx()?;
        match tx {
            TypedTransaction::Legacy(tx) => Ok(BaseTypedTransaction::Legacy(tx)),
            TypedTransaction::Eip1559(tx) => Ok(BaseTypedTransaction::Eip1559(tx)),
            TypedTransaction::Eip2930(tx) => Ok(BaseTypedTransaction::Eip2930(tx)),
            TypedTransaction::Eip4844(tx) => {
                let tx: TxEip4844 = tx.into();
                Ok(BaseTypedTransaction::Eip1559(TxEip1559 {
                    chain_id: tx.chain_id,
                    nonce: tx.nonce,
                    gas_limit: tx.gas_limit,
                    max_priority_fee_per_gas: tx.max_priority_fee_per_gas,
                    max_fee_per_gas: tx.max_fee_per_gas,
                    to: TxKind::Call(tx.to),
                    value: tx.value,
                    access_list: tx.access_list,
                    input: tx.input,
                }))
            }
            TypedTransaction::Eip8141(tx) => Ok(BaseTypedTransaction::Eip8141(tx)),
            TypedTransaction::Eip7702(tx) => Ok(BaseTypedTransaction::Eip7702(tx)),
        }
    }
}

impl From<BaseTransactionRequest> for TransactionRequest {
    fn from(value: BaseTransactionRequest) -> Self {
        value.inner
    }
}

impl From<TxDeposit> for BaseTransactionRequest {
    fn from(tx: TxDeposit) -> Self {
        let TxDeposit {
            source_hash: _,
            from,
            to,
            mint: _,
            value,
            gas_limit,
            is_system_transaction: _,
            input,
        } = tx;

        TransactionRequest {
            from: Some(from),
            to: Some(to),
            value: Some(value),
            gas: Some(gas_limit),
            input: input.into(),
            ..Default::default()
        }
        .into()
    }
}

impl From<Sealed<TxDeposit>> for BaseTransactionRequest {
    fn from(value: Sealed<TxDeposit>) -> Self {
        value.into_inner().into()
    }
}

impl<T> From<Signed<T, Signature>> for BaseTransactionRequest
where
    T: SignableTransaction<Signature> + Into<TransactionRequest>,
{
    fn from(value: Signed<T, Signature>) -> Self {
        #[cfg(feature = "k256")]
        let from = value.recover_signer().ok();
        #[cfg(not(feature = "k256"))]
        let from = None;

        let mut inner: TransactionRequest = value.strip_signature().into();
        inner.from = from;

        inner.into()
    }
}

impl From<BaseTypedTransaction> for BaseTransactionRequest {
    fn from(tx: BaseTypedTransaction) -> Self {
        match tx {
            BaseTypedTransaction::Legacy(tx) => Into::<TransactionRequest>::into(tx).into(),
            BaseTypedTransaction::Eip2930(tx) => Into::<TransactionRequest>::into(tx).into(),
            BaseTypedTransaction::Eip1559(tx) => Into::<TransactionRequest>::into(tx).into(),
            BaseTypedTransaction::Eip7702(tx) => Into::<TransactionRequest>::into(tx).into(),
            BaseTypedTransaction::Eip8141(tx) => Into::<TransactionRequest>::into(tx).into(),
            BaseTypedTransaction::Deposit(tx) => tx.into(),
        }
    }
}

impl From<BaseTxEnvelope> for BaseTransactionRequest {
    fn from(value: BaseTxEnvelope) -> Self {
        match value {
            BaseTxEnvelope::Legacy(tx) => tx.into(),
            BaseTxEnvelope::Eip2930(tx) => tx.into(),
            BaseTxEnvelope::Eip1559(tx) => tx.into(),
            BaseTxEnvelope::Eip7702(tx) => tx.into(),
            BaseTxEnvelope::Eip8141(tx) => Into::<TransactionRequest>::into(tx.into_inner()).into(),
            BaseTxEnvelope::Deposit(tx) => tx.into(),
        }
    }
}

impl From<Transaction> for BaseTransactionRequest {
    fn from(value: Transaction) -> Self {
        let (tx, signer) = value.inner.inner.into_parts();
        let mut request: Self = tx.into();
        request.as_mut().from = Some(signer);
        request
    }
}

impl TransactionBuilder7702 for BaseTransactionRequest {
    fn authorization_list(&self) -> Option<&Vec<SignedAuthorization>> {
        self.as_ref().authorization_list()
    }

    fn set_authorization_list(&mut self, authorization_list: Vec<SignedAuthorization>) {
        self.as_mut().set_authorization_list(authorization_list);
    }
}

#[cfg(feature = "network")]
impl TransactionBuilder for BaseTransactionRequest {
    fn chain_id(&self) -> Option<ChainId> {
        self.as_ref().chain_id()
    }

    fn set_chain_id(&mut self, chain_id: ChainId) {
        self.as_mut().set_chain_id(chain_id);
    }

    fn nonce(&self) -> Option<u64> {
        self.as_ref().nonce()
    }

    fn set_nonce(&mut self, nonce: u64) {
        self.as_mut().set_nonce(nonce);
    }

    fn take_nonce(&mut self) -> Option<u64> {
        self.as_mut().nonce.take()
    }

    fn input(&self) -> Option<&Bytes> {
        self.as_ref().input()
    }

    fn set_input<T: Into<Bytes>>(&mut self, input: T) {
        self.as_mut().set_input(input);
    }

    fn from(&self) -> Option<Address> {
        self.as_ref().from()
    }

    fn set_from(&mut self, from: Address) {
        self.as_mut().set_from(from);
    }

    fn kind(&self) -> Option<TxKind> {
        self.as_ref().kind()
    }

    fn clear_kind(&mut self) {
        self.as_mut().clear_kind();
    }

    fn set_kind(&mut self, kind: TxKind) {
        self.as_mut().set_kind(kind);
    }

    fn value(&self) -> Option<U256> {
        self.as_ref().value()
    }

    fn set_value(&mut self, value: U256) {
        self.as_mut().set_value(value);
    }

    fn gas_price(&self) -> Option<u128> {
        self.as_ref().gas_price()
    }

    fn set_gas_price(&mut self, gas_price: u128) {
        self.as_mut().set_gas_price(gas_price);
    }

    fn max_fee_per_gas(&self) -> Option<u128> {
        self.as_ref().max_fee_per_gas()
    }

    fn set_max_fee_per_gas(&mut self, max_fee_per_gas: u128) {
        self.as_mut().set_max_fee_per_gas(max_fee_per_gas);
    }

    fn max_priority_fee_per_gas(&self) -> Option<u128> {
        self.as_ref().max_priority_fee_per_gas()
    }

    fn set_max_priority_fee_per_gas(&mut self, max_priority_fee_per_gas: u128) {
        self.as_mut().set_max_priority_fee_per_gas(max_priority_fee_per_gas);
    }

    fn gas_limit(&self) -> Option<u64> {
        self.as_ref().gas_limit()
    }

    fn set_gas_limit(&mut self, gas_limit: u64) {
        self.as_mut().set_gas_limit(gas_limit);
    }

    fn access_list(&self) -> Option<&AccessList> {
        self.as_ref().access_list()
    }

    fn set_access_list(&mut self, access_list: AccessList) {
        self.as_mut().set_access_list(access_list);
    }
}

#[cfg(test)]
mod tests {
    use alloy_eips::{
        eip2930::AccessListItem,
        eip4844::{BlobTransactionSidecar, Bytes48},
        eip7594::{BlobTransactionSidecarEip7594, BlobTransactionSidecarVariant},
    };
    use alloy_primitives::{B256, address};
    use serde_json::json;

    use super::*;

    const SENDER: Address = address!("0x00000000000000000000000000000000000000a1");

    /// A request with every [`TransactionRequest`] field set (an exhaustive
    /// literal, so a field added upstream fails to compile here).
    fn full_request(sidecar: BlobTransactionSidecarVariant) -> BaseTransactionRequest {
        let inner = TransactionRequest {
            from: Some(SENDER),
            to: Some(TxKind::Call(Address::repeat_byte(0x02))),
            gas_price: Some(1),
            max_fee_per_gas: Some(2),
            max_priority_fee_per_gas: Some(3),
            max_fee_per_blob_gas: Some(4),
            gas: Some(21_000),
            value: Some(U256::from(5)),
            input: TransactionInput::both(Bytes::from_static(&[0xab])),
            nonce: Some(6),
            chain_id: Some(8453),
            access_list: Some(AccessList(vec![AccessListItem {
                address: Address::repeat_byte(0x03),
                storage_keys: vec![B256::repeat_byte(0x04)],
            }])),
            transaction_type: Some(alloy_consensus::TxType::Eip4844 as u8),
            blob_versioned_hashes: Some(vec![B256::repeat_byte(0x05)]),
            sidecar: Some(sidecar),
            authorization_list: Some(Vec::new()),
            nonce_keys: None,
            frames: None,
            max_fee: None,
            eip8141_priority_fee: None,
        };
        BaseTransactionRequest { inner }
    }

    #[test]
    fn every_field_survives_a_json_round_trip() {
        let eip4844 = BlobTransactionSidecarVariant::Eip4844(BlobTransactionSidecar {
            blobs: Vec::new(),
            commitments: vec![Bytes48::repeat_byte(0x0a)],
            proofs: vec![Bytes48::repeat_byte(0x0b)],
        });
        let eip7594 = BlobTransactionSidecarVariant::Eip7594(BlobTransactionSidecarEip7594 {
            blobs: Vec::new(),
            commitments: vec![Bytes48::repeat_byte(0x0a)],
            cell_proofs: vec![Bytes48::repeat_byte(0x0c)],
        });
        for sidecar in [eip4844, eip7594] {
            let request = full_request(sidecar);
            let json = serde_json::to_string(&request).unwrap();
            assert_eq!(serde_json::from_str::<BaseTransactionRequest>(&json).unwrap(), request);
        }
    }

    #[test]
    fn frame_request_preserves_full_width_fees() {
        let mut request = BaseTransactionRequest::default().from(SENDER).nonce(0).chain_id(8453);
        request.inner.frames = Some(vec![alloy_eips::eip8141::Frame::default().into()]);
        request.inner.nonce_keys = Some(Vec::new());
        request.inner.max_fee = Some(U256::MAX);
        request.inner.eip8141_priority_fee = Some(U256::MAX);
        let json = serde_json::to_value(&request).unwrap();
        let decoded: BaseTransactionRequest = serde_json::from_value(json).unwrap();
        assert_eq!(decoded, request);
        let BaseTypedTransaction::Eip8141(tx) = decoded.build_typed_tx().unwrap() else {
            panic!("expected frame transaction")
        };
        assert_eq!(tx.sender, SENDER);
        assert_eq!(tx.fees.max_priority_fee_per_gas, U256::MAX);
        assert!(
            serde_json::from_value::<BaseTransactionRequest>(
                json!({"maxPriorityFeePerGas": U256::MAX})
            )
            .is_err()
        );
    }

    #[test]
    fn unknown_keys_are_ignored() {
        let request: BaseTransactionRequest = serde_json::from_value(json!({
            "from": SENDER,
            "unknown": [[], [], {"nested": [1, 2, 3]}],
        }))
        .unwrap();
        assert_eq!(
            request,
            serde_json::from_value::<BaseTransactionRequest>(json!({ "from": SENDER })).unwrap()
        );
    }

    #[test]
    fn mistyped_standard_field_is_rejected_without_reading_the_rest() {
        let element = json!({ "": { "": 0 } });
        for key in ["from", "accessList"] {
            let body = json!({ key: vec![element.clone(); 10_000] }).to_string();
            let mut reader = body.as_bytes();
            serde_json::from_reader::<_, BaseTransactionRequest>(&mut reader).unwrap_err();
            let read = body.len() - reader.len();
            assert!(read < 64, "{key}: read {read} of {} bytes before rejecting", body.len());
        }
    }

    #[test]
    fn standard_fields_decode_like_transaction_request() {
        let blob = format!("0x{}", "01".repeat(131_072));
        let point = format!("0x{}", "02".repeat(48));
        for body in [
            json!({ "blobs": [blob], "commitments": [point], "proofs": [point] }),
            json!({ "blobs": [blob], "commitments": [point], "cellProofs": [point, point] }),
            json!({ "from": SENDER, "to": null, "type": "0x2", "gas": "0x5208" }),
            json!({ "input": "0x01", "data": "0x02", "nonce": null }),
            json!({ "blobs": [], "commitments": [] }),
            json!({ "blobs": [], "commitments": [], "proofs": [] }),
            json!({ "blobs": [], "commitments": [], "cellProofs": [] }),
        ] {
            let expected: TransactionRequest = serde_json::from_value(body.clone()).unwrap();
            let request: BaseTransactionRequest = serde_json::from_value(body).unwrap();
            assert_eq!(request.inner, expected);
        }
    }

    #[test]
    fn conflicting_sidecar_proofs_are_rejected() {
        let body = json!({ "blobs": [], "commitments": [], "proofs": [], "cellProofs": [] });
        assert!(serde_json::from_value::<TransactionRequest>(body.clone()).is_err());
        assert!(serde_json::from_value::<BaseTransactionRequest>(body).is_err());
    }

    #[test]
    fn null_opposite_proof_key_keeps_a_complete_sidecar() {
        let blob = format!("0x{}", "01".repeat(131_072));
        let point = format!("0x{}", "02".repeat(48));
        let eip4844 = json!({ "blobs": [blob], "commitments": [point], "proofs": [point] });
        let eip7594 = json!({ "blobs": [blob], "commitments": [point], "cellProofs": [point] });
        for (body, null_key, is_eip7594) in
            [(eip4844, "cellProofs", false), (eip7594, "proofs", true)]
        {
            let mut with_null = body.clone();
            with_null[null_key] = serde_json::Value::Null;
            let expected: BaseTransactionRequest = serde_json::from_value(body).unwrap();
            let request: BaseTransactionRequest = serde_json::from_value(with_null).unwrap();
            let sidecar = request.inner.sidecar.as_ref().expect("complete sidecar is kept");
            assert_eq!(matches!(sidecar, BlobTransactionSidecarVariant::Eip7594(_)), is_eip7594);
            assert_eq!(request, expected);
        }
    }

    #[test]
    fn mistyped_sidecar_field_is_rejected() {
        assert!(serde_json::from_value::<BaseTransactionRequest>(json!({ "blobs": 5 })).is_err());
    }

    #[test]
    fn blob_sidecar_decodes_on_a_tokio_worker_sized_stack() {
        let blob = format!("0x{}", "01".repeat(131_072));
        let point = format!("0x{}", "02".repeat(48));
        let body =
            json!({ "blobs": [blob], "commitments": [point], "proofs": [point] }).to_string();
        let request = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(move || serde_json::from_str::<BaseTransactionRequest>(&body).unwrap())
            .unwrap()
            .join()
            .unwrap();
        assert!(request.inner.sidecar.is_some());
    }
}
