use alloy_primitives::{Address, Bytes, Signature, TxHash};
use base_mempool_actor::Verdict;
use base_mempool_check::{PooledTx, Submission, Validity};
use serde::{Deserialize, Serialize};

use crate::{SubmitError, TransactionValidity, ValidityPredicate, deserialize_bounded_predicates};

/// Pre-validated transaction for the replica RPC wire format.
///
/// Carries the recovered sender address so the builder can skip signer
/// recovery, the EIP-2718 encoded transaction envelope, and its validity
/// predicates with their signature, flattened into the top-level JSON object.
/// Without predicates it encodes as `{"sender", "raw"}` alone.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplicaTx {
    /// Recovered signer address.
    pub sender: Address,
    /// EIP-2718 encoded transaction bytes.
    pub raw: Bytes,
    /// Validity predicates and their signature, inlined into the top-level JSON object.
    #[serde(flatten)]
    pub validity: TransactionValidity,
}

impl ReplicaTx {
    /// The transaction as the mempool checks it, with the sender the ingress recovered.
    pub fn submission(&self) -> Submission {
        Submission {
            raw: self.raw.clone(),
            sender: Some(self.sender),
            validity: Validity::from(&self.validity),
        }
    }
}

impl From<&PooledTx> for ReplicaTx {
    fn from(tx: &PooledTx) -> Self {
        Self {
            sender: tx.sender(),
            raw: tx.raw().clone(),
            validity: TransactionValidity::from(&tx.validity()),
        }
    }
}

/// Options for `base_sendRawTransactionValidity` accompanying the raw transaction.
///
/// Unknown fields are rejected so a caller cannot pad the request body with
/// irrelevant data, and `validity` is deserialized with a bounded visitor that
/// aborts once the batch exceeds [`crate::DEFAULT_MAX_VALIDITY_PREDICATES`], capping the
/// allocation before the count is enforced: by [`ValidityPredicate::validate_batch`] on the old
/// pool's path, and by [`crate::TransactionValidity::admit`] on a replica of the mempool.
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

/// A page of a replica's pool, as `base_mempoolPage` answers it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MempoolPage {
    /// The transactions, by hash.
    pub txs: Vec<ReplicaTx>,
    /// Where the next page starts, or `None` on the last page.
    pub next: Option<TxHash>,
    /// The number of the replica's pool head when it served the page: its transactions were
    /// checked against that block's state.
    pub head: u64,
}

/// What `base_insertValidatedTransactionsV2` answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InsertResponse {
    /// One verdict per transaction, in submission order.
    Leader(Vec<WireVerdict>),
    /// Number of transactions processed, including refusals and failures.
    Follower(usize),
}

impl InsertResponse {
    /// Number of transactions the replica answered, whatever their outcome.
    pub const fn processed(&self) -> usize {
        match self {
            Self::Leader(verdicts) => verdicts.len(),
            Self::Follower(count) => *count,
        }
    }
}

/// The mempool's verdict on one transaction. A transaction not held carries the error its sender
/// is to see, built once from the typed cause ([`SubmitError`]), so the ingress passes it on
/// without reading it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum WireVerdict {
    /// The mempool holds it.
    Held,
    /// The check, the pool or the replica RPC refused it.
    Refused {
        /// The error the sender sees.
        error: SubmitError,
    },
    /// The mempool took no decision on it ([`base_mempool_actor::Failure`]): an unknown answer.
    Failed {
        /// The error the sender sees.
        error: SubmitError,
    },
}

impl From<&Verdict> for WireVerdict {
    fn from(verdict: &Verdict) -> Self {
        match verdict {
            Verdict::Held => Self::Held,
            Verdict::Refused(why) => Self::Refused { error: why.into() },
            Verdict::Failed(why) => Self::Failed { error: (*why).into() },
        }
    }
}
