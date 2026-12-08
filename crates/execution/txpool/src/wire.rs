use core::fmt::Debug;

use alloy_primitives::{Address, Bytes, Signature};
use base_bundles::MeterBundleResponse;
use base_mempool_actor::Verdict;
use base_mempool_check::{PooledTx, Submission, Validity};
use reth_transaction_pool::{PoolTransaction, ValidPoolTransaction};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    BasePooledTransaction, TransactionValidity, ValidityPredicate, deserialize_bounded_predicates,
};

/// Default extension payload for [`ValidatedTransaction`], contributing no
/// additional wire fields.
///
/// This must remain a braced empty struct. A unit struct (`struct NoExtensions;`)
/// serializes to `null`, which `#[serde(flatten)]` rejects at runtime rather than
/// at compile time.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct NoExtensions {}

/// Error returned when applying extension data to a pooled transaction fails.
#[derive(Debug, thiserror::Error)]
#[error("failed to apply transaction extensions: {0}")]
pub struct ExtensionError(pub String);

/// Pluggable extension payload carried alongside a [`ValidatedTransaction`].
///
/// `T` is the pooled transaction type the extensions decorate. This crate only
/// ever names [`NoExtensions`]; downstream node builds substitute their own
/// payload type to carry additional per-transaction data over the builder RPC.
///
/// Implementors are constrained by `#[serde(flatten)]`: the payload must
/// serialize as a JSON map, and it must not use `u128`/`i128` fields, which
/// `serde_json` cannot represent through flattening.
pub trait ValidatedTransactionExtensions<T: PoolTransaction>:
    Serialize + DeserializeOwned + Debug + Clone + Send + Sync + Unpin + 'static
{
    /// Returns whether the payload carries no extension data.
    ///
    /// Builders use this to preserve legacy transaction handling while rejecting
    /// or privately inserting non-empty extension payloads.
    fn is_empty(&self) -> bool {
        false
    }

    /// Validates the payload against the configured maximum number of extension items.
    ///
    /// Called by the builder before decoding and applying the payload. Each extension
    /// type defines what constitutes one item.
    fn validate(&self, _max_items: usize) -> Result<(), ExtensionError> {
        Ok(())
    }

    /// The validity predicates, and their signature, the mempool checks with the transaction.
    fn mempool_validity(&self) -> Validity {
        Validity::default()
    }

    /// Extracts extension data from an outbound pooled transaction.
    ///
    /// Called by the forwarder for each transaction it relays to a builder.
    fn extract(tx: &ValidPoolTransaction<T>) -> Self;

    /// Applies extension data to an inbound pooled transaction.
    ///
    /// Called by the builder RPC handler before the transaction is inserted
    /// into the pool.
    fn apply(self, tx: T) -> Result<T, ExtensionError>;
}

impl<T: PoolTransaction> ValidatedTransactionExtensions<T> for NoExtensions {
    fn is_empty(&self) -> bool {
        true
    }

    fn extract(_tx: &ValidPoolTransaction<T>) -> Self {
        Self {}
    }

    fn apply(self, tx: T) -> Result<T, ExtensionError> {
        Ok(tx)
    }
}

/// Pre-validated transaction for the builder RPC wire format.
///
/// Carries the recovered sender address so the builder can skip signer
/// recovery, and the EIP-2718 encoded transaction envelope.
///
/// The `E` parameter carries additional wire fields, flattened into the
/// top-level JSON object. It defaults to [`NoExtensions`], which serializes to
/// exactly the same bytes as a struct without the field at all, so the default
/// instantiation is wire-compatible in both directions with peers that predate
/// this parameter.
///
/// Legacy [`NoExtensions`] readers silently ignore extension fields. Any future
/// behavior that relies on extension enforcement must therefore negotiate peer
/// support instead of relying on this compatibility fallback.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidatedTransaction<E = NoExtensions> {
    /// Recovered signer address.
    pub sender: Address,
    /// EIP-2718 encoded transaction bytes.
    pub raw: Bytes,
    /// Optional `meter_bundle` result. Nested so `u128` timing fields do not go
    /// through `#[serde(flatten)]`, which `serde_json` cannot represent.
    ///
    /// Omitted when `None`, so payloads without metering stay byte-compatible.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub metering: Option<MeterBundleResponse>,
    /// Extension fields, inlined into the top-level JSON object.
    ///
    /// Deliberately not `#[serde(default)]`: that would force an `E: Default`
    /// bound onto the generated `Deserialize` impl. Flattening already handles
    /// an absent payload, since `E` is deserialized from whatever keys remain.
    #[serde(flatten)]
    pub extensions: E,
}

impl<E: ValidatedTransactionExtensions<BasePooledTransaction>> ValidatedTransaction<E> {
    /// The transaction as the mempool checks it, with the sender the forwarding node recovered.
    pub fn submission(&self) -> Submission {
        Submission {
            raw: self.raw.clone(),
            sender: Some(self.sender),
            validity: self.extensions.mempool_validity(),
        }
    }
}

impl From<&PooledTx> for ValidatedTransaction<TransactionValidity> {
    fn from(tx: &PooledTx) -> Self {
        Self {
            sender: tx.sender(),
            raw: tx.raw().clone(),
            metering: None,
            extensions: TransactionValidity::from(tx.validity()),
        }
    }
}

/// Options for `base_sendRawTransactionValidity` accompanying the raw transaction.
///
/// Unknown fields are rejected so a caller cannot pad the request body with
/// irrelevant data, and `validity` is deserialized with a bounded visitor that
/// aborts once the batch exceeds [`crate::DEFAULT_MAX_VALIDITY_PREDICATES`], capping the
/// allocation before the count is enforced by [`ValidityPredicate::validate_batch`].
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(deny_unknown_fields)]
pub struct SendRawTransactionValidityOptions {
    /// Experimental predicates transported to builders alongside the transaction.
    #[serde(deserialize_with = "deserialize_bounded_predicates")]
    pub validity: Vec<ValidityPredicate>,
    /// EIP-712 signature authorizing these predicates for the signed transaction hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validity_signature: Option<Signature>,
}

impl From<SendRawTransactionValidityOptions> for TransactionValidity {
    fn from(options: SendRawTransactionValidityOptions) -> Self {
        Self { validity: options.validity, validity_signature: options.validity_signature }
    }
}

/// A page of a copy's pool, as `base_mempoolSnapshot` answers it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MempoolSnapshot {
    /// The transactions, by sender, each sender's in admission order.
    pub txs: Vec<ValidatedTransaction<TransactionValidity>>,
    /// Where the next page starts, or `None` on the last page.
    pub next: Option<Address>,
}

/// What `base_insertValidatedTransactionsV2` answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InsertResponse {
    /// Whether this copy's sequencer was the active one when the batch was answered: only a
    /// leader's verdicts are the ones to give users.
    pub leader: bool,
    /// One verdict per transaction, in order.
    pub verdicts: Vec<WireVerdict>,
}

/// The mempool's verdict on one transaction, with the reason of a refusal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "reason", rename_all = "camelCase")]
pub enum WireVerdict {
    /// The mempool holds it.
    Held,
    /// Refused for now; the same bytes may be accepted later.
    NotNow(String),
    /// Refused for good.
    Final(String),
}

impl From<Verdict> for WireVerdict {
    fn from(verdict: Verdict) -> Self {
        match verdict {
            Verdict::Held => Self::Held,
            Verdict::NotNow(why) => Self::NotNow(why.to_string()),
            Verdict::Final(why) => Self::Final(why.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::U256;
    use base_bundles::MeterBundleResponse;

    use super::*;
    use crate::{TransactionValidity, ValidityOperator, ValidityPredicate};

    /// Mirrors the field layout this type had before `extensions` was added, so
    /// the tests below can assert byte-identical encoding against it.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    struct LegacyValidatedTransaction {
        sender: Address,
        raw: Bytes,
    }

    #[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
    struct TestExtensions {
        #[serde(skip_serializing_if = "Option::is_none", default)]
        extra: Option<u64>,
    }

    fn sender() -> Address {
        Address::repeat_byte(0x42)
    }

    fn raw() -> Bytes {
        Bytes::from_static(&[0x02, 0xff, 0x00])
    }

    #[test]
    fn no_extensions_encoding_matches_legacy_layout() {
        let legacy = LegacyValidatedTransaction { sender: sender(), raw: raw() };
        let current = ValidatedTransaction {
            sender: sender(),
            raw: raw(),
            metering: None,
            extensions: NoExtensions {},
        };
        assert_eq!(
            serde_json::to_string(&legacy).unwrap(),
            serde_json::to_string(&current).unwrap(),
            "default instantiation must be byte-identical to the pre-generic layout"
        );
    }

    #[test]
    fn empty_validity_encoding_matches_legacy_layout() {
        let legacy = LegacyValidatedTransaction { sender: sender(), raw: raw() };
        let current = ValidatedTransaction {
            sender: sender(),
            raw: raw(),
            metering: None,
            extensions: TransactionValidity::default(),
        };

        assert_eq!(serde_json::to_value(legacy).unwrap(), serde_json::to_value(current).unwrap());
    }

    #[test]
    fn storage_validity_is_flattened_and_round_trips() {
        let predicate = ValidityPredicate::Storage {
            address: sender(),
            slot: U256::from(1),
            mask: U256::MAX,
            op: ValidityOperator::Equal,
            value: U256::from(2),
        };
        let tx = ValidatedTransaction {
            sender: sender(),
            raw: raw(),
            metering: None,
            extensions: TransactionValidity {
                validity: vec![predicate.clone()],
                validity_signature: None,
            },
        };

        let value = serde_json::to_value(&tx).unwrap();
        assert_eq!(value["validity"][0]["type"], "storage");
        assert_eq!(value["validity"][0]["params"]["slot"], "0x1");
        assert!(value.get("extensions").is_none());

        let decoded: ValidatedTransaction<TransactionValidity> =
            serde_json::from_value(value).unwrap();
        assert_eq!(decoded.extensions.validity, vec![predicate]);
        assert!(decoded.metering.is_none());
    }

    #[test]
    fn metering_is_nested_and_round_trips() {
        let metering = MeterBundleResponse {
            total_gas_used: 21_000,
            total_execution_time_us: 500,
            ..MeterBundleResponse::default()
        };
        let tx = ValidatedTransaction {
            sender: sender(),
            raw: raw(),
            metering: Some(metering.clone()),
            extensions: NoExtensions {},
        };

        let value = serde_json::to_value(&tx).unwrap();
        assert!(value.get("extensions").is_none());
        assert_eq!(value["metering"]["totalExecutionTimeUs"], 500);

        let decoded: ValidatedTransaction = serde_json::from_value(value).unwrap();
        assert_eq!(decoded.metering, Some(metering));
    }

    #[test]
    fn default_reader_keeps_metering_when_present() {
        let extended = ValidatedTransaction {
            sender: sender(),
            raw: raw(),
            metering: Some(MeterBundleResponse::default()),
            extensions: NoExtensions {},
        };
        let json = serde_json::to_string(&extended).unwrap();

        let decoded: ValidatedTransaction = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.sender, sender());
        assert!(decoded.metering.is_some());
        assert_eq!(decoded.extensions, NoExtensions {});
    }

    #[test]
    fn no_extensions_adds_no_json_fields() {
        let tx = ValidatedTransaction {
            sender: sender(),
            raw: raw(),
            metering: None,
            extensions: NoExtensions {},
        };
        let json = serde_json::to_string(&tx).unwrap();
        assert!(!json.contains("extensions"), "flattened marker must not emit a key: {json}");
        assert_eq!(
            json,
            r#"{"sender":"0x4242424242424242424242424242424242424242","raw":"0x02ff00"}"#
        );
    }

    #[test]
    fn extension_fields_inline_at_top_level() {
        let tx = ValidatedTransaction {
            sender: sender(),
            raw: raw(),
            metering: None,
            extensions: TestExtensions { extra: Some(9) },
        };

        let json = serde_json::to_string(&tx).unwrap();
        assert!(json.contains(r#""extra":9"#), "extension field must be inlined: {json}");
    }

    #[test]
    fn default_reader_accepts_payload_carrying_extensions() {
        let extended = ValidatedTransaction {
            sender: sender(),
            raw: raw(),
            metering: None,
            extensions: TestExtensions { extra: Some(9) },
        };
        let json = serde_json::to_string(&extended).unwrap();

        let decoded: ValidatedTransaction = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.sender, sender());
        assert_eq!(decoded.extensions, NoExtensions {});
    }

    #[test]
    fn extension_reader_accepts_payload_without_extensions() {
        let legacy = LegacyValidatedTransaction { sender: sender(), raw: raw() };
        let json = serde_json::to_string(&legacy).unwrap();

        let decoded: ValidatedTransaction<TestExtensions> = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.sender, sender());
        assert_eq!(decoded.extensions, TestExtensions { extra: None });
    }

    #[test]
    fn large_u64_survives_flatten_buffering() {
        let tx = ValidatedTransaction {
            sender: sender(),
            raw: raw(),
            metering: None,
            extensions: TestExtensions { extra: Some(u64::MAX) },
        };
        let json = serde_json::to_string(&tx).unwrap();

        let decoded: ValidatedTransaction<TestExtensions> = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.extensions.extra, Some(u64::MAX));
    }

    #[test]
    fn an_insert_response_names_each_verdict_and_its_reason() {
        let response = InsertResponse {
            leader: true,
            verdicts: vec![
                WireVerdict::Held,
                WireVerdict::NotNow("the mempool is busy".to_owned()),
                WireVerdict::Final("nonce too low".to_owned()),
            ],
        };
        let json = serde_json::json!({
            "leader": true,
            "verdicts": [
                { "status": "held" },
                { "status": "notNow", "reason": "the mempool is busy" },
                { "status": "final", "reason": "nonce too low" },
            ],
        });
        assert_eq!(serde_json::to_value(&response).unwrap(), json);
        assert_eq!(serde_json::from_value::<InsertResponse>(json).unwrap(), response);
    }
}
