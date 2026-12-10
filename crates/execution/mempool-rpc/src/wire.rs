use alloy_primitives::{Address, Bytes, Signature, TxHash, U128};
use base_mempool::NotNow;
use base_mempool_actor::{Later, Verdict};
use base_mempool_check::{PooledTx, Submission, Validity};
use serde::{Deserialize, Serialize};

use crate::{TransactionValidity, ValidityPredicate, deserialize_bounded_predicates};

/// Pre-validated transaction for the builder RPC wire format.
///
/// Carries the recovered sender address so the builder can skip signer
/// recovery, the EIP-2718 encoded transaction envelope, and its validity
/// predicates with their signature, flattened into the top-level JSON object.
/// Without predicates it encodes as `{"sender", "raw"}` alone.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidatedTransaction {
    /// Recovered signer address.
    pub sender: Address,
    /// EIP-2718 encoded transaction bytes.
    pub raw: Bytes,
    /// Validity predicates and their signature, inlined into the top-level JSON object.
    #[serde(flatten)]
    pub validity: TransactionValidity,
}

impl ValidatedTransaction {
    /// The transaction as the mempool checks it, with the sender the ingress recovered.
    pub fn submission(&self) -> Submission {
        Submission {
            raw: self.raw.clone(),
            sender: Some(self.sender),
            validity: Validity::from(&self.validity),
        }
    }
}

impl From<&PooledTx> for ValidatedTransaction {
    fn from(tx: &PooledTx) -> Self {
        Self {
            sender: tx.sender(),
            raw: tx.raw().clone(),
            validity: TransactionValidity::from(tx.validity()),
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
    /// The transactions, by hash.
    pub txs: Vec<ValidatedTransaction>,
    /// Where the next page starts, or `None` on the last page.
    pub next: Option<TxHash>,
    /// The number of the copy's pool head when it served the page: its transactions were
    /// checked against that block's state.
    pub head: u64,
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
#[serde(tag = "status", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum WireVerdict {
    /// The mempool holds it.
    Held,
    /// Refused for now; the same bytes may be accepted later.
    NotNow {
        /// Why.
        reason: String,
        /// For a full pool, a lower bound on the effective tip per gas that could admit it
        /// ([`NotNow::PoolFull`]), when a tip can help.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_priority_fee_per_gas: Option<U128>,
    },
    /// Refused for good.
    Final {
        /// Why.
        reason: String,
    },
}

impl From<Verdict> for WireVerdict {
    fn from(verdict: Verdict) -> Self {
        match verdict {
            Verdict::Held => Self::Held,
            Verdict::NotNow(why) => {
                let min_priority_fee_per_gas = match why {
                    Later::Pool(NotNow::PoolFull { min_tip }) => min_tip.map(U128::from),
                    _ => None,
                };
                Self::NotNow { reason: why.to_string(), min_priority_fee_per_gas }
            }
            Verdict::Final(why) => Self::Final { reason: why.to_string() },
        }
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::U256;

    use super::*;
    use crate::ValidityOperator;

    fn sender() -> Address {
        Address::repeat_byte(0x42)
    }

    fn raw() -> Bytes {
        Bytes::from_static(&[0x02, 0xff, 0x00])
    }

    #[test]
    fn a_transaction_without_predicates_encodes_sender_and_raw_only() {
        let tx =
            ValidatedTransaction { sender: sender(), raw: raw(), validity: Default::default() };
        assert_eq!(
            serde_json::to_string(&tx).unwrap(),
            r#"{"sender":"0x4242424242424242424242424242424242424242","raw":"0x02ff00"}"#
        );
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
            validity: TransactionValidity {
                validity: vec![predicate.clone()],
                validity_signature: None,
            },
        };

        let value = serde_json::to_value(&tx).unwrap();
        assert_eq!(value["validity"][0]["type"], "storage");
        assert_eq!(value["validity"][0]["params"]["slot"], "0x1");

        let decoded: ValidatedTransaction = serde_json::from_value(value).unwrap();
        assert_eq!(decoded.validity.validity, vec![predicate]);
    }

    #[test]
    fn an_insert_response_names_each_verdict_and_its_reason() {
        let response = InsertResponse {
            leader: true,
            verdicts: vec![
                WireVerdict::Held,
                WireVerdict::NotNow {
                    reason: "the mempool is busy".to_owned(),
                    min_priority_fee_per_gas: None,
                },
                WireVerdict::Final { reason: "nonce too low".to_owned() },
                WireVerdict::from(Verdict::NotNow(Later::Pool(NotNow::PoolFull {
                    min_tip: Some(1_000_000_001),
                }))),
            ],
        };
        let json = serde_json::json!({
            "leader": true,
            "verdicts": [
                { "status": "held" },
                { "status": "notNow", "reason": "the mempool is busy" },
                { "status": "final", "reason": "nonce too low" },
                {
                    "status": "notNow",
                    "reason": "the pool is full of transactions that rank at or above it",
                    "minPriorityFeePerGas": "0x3b9aca01",
                },
            ],
        });
        assert_eq!(serde_json::to_value(&response).unwrap(), json);
        assert_eq!(serde_json::from_value::<InsertResponse>(json).unwrap(), response);
    }
}
