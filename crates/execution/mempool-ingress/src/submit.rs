//! A submission: the stateless check, the fan-out to every copy, and the leader's verdict.

use core::fmt;
use std::{sync::Arc, time::Instant};

use alloy_primitives::{Bytes, TxHash, U128};
use base_mempool_check::Submission;
use base_mempool_rpc::{
    TransactionValidity, ValidatedTransaction, ValidityPredicateError, WireVerdict,
};
use jsonrpsee::types::ErrorObjectOwned;
use serde_json::{
    json,
    value::{RawValue, to_raw_value},
};
use tokio::sync::mpsc;

use crate::{Ingress, IngressEvents, IngressMetrics};

/// The method a transaction was submitted through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// `eth_sendRawTransaction`.
    Raw,
    /// `base_sendRawTransactionValidity`, with predicates.
    Validity,
}

impl Method {
    /// Its JSON-RPC name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Raw => "eth_sendRawTransaction",
            Self::Validity => "base_sendRawTransactionValidity",
        }
    }
}

/// Why a submission was not held, as the user is told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The stateless check refused it; no copy saw it.
    Invalid(String),
    /// The leader refused it for good.
    Final(String),
    /// The leader refused it for now; the same bytes may be accepted later.
    NotNow {
        /// Why.
        reason: String,
        /// For a full pool, a lower bound on the effective tip per gas, in wei, that could have
        /// admitted it when the leader refused it, if a tip can help.
        min_priority_fee_per_gas: Option<U128>,
    },
    /// No copy answered as the leader: none leads at the moment, or none that may lead could
    /// take it.
    NoLeader,
}

impl Refusal {
    /// The rejection code: the transaction is refused.
    pub const REJECTED: i32 = -32003;
    /// The code for a refusal that may change: retry later.
    pub const LATER: i32 = -32005;
    /// The code for an answer the ingress does not have.
    pub const UNKNOWN: i32 = -32002;

    /// Its label in `verdicts_total`.
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Invalid(_) => "invalid",
            Self::Final(_) => "final",
            Self::NotNow { .. } => "not_now",
            Self::NoLeader => "no_leader",
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let held = "the transaction may be held; resubmitting the same bytes is safe";
        match self {
            Self::Invalid(reason) | Self::Final(reason) => {
                write!(f, "transaction rejected: {reason}")
            }
            Self::NotNow { reason, min_priority_fee_per_gas: None } => {
                write!(f, "{reason}; retry later")
            }
            Self::NotNow { reason, min_priority_fee_per_gas: Some(fee) } => {
                write!(f, "{reason}; retry later with a priority fee per gas of at least {fee} wei")
            }
            Self::NoLeader => write!(f, "no copy answered as the leader: {held}"),
        }
    }
}

impl From<Refusal> for ErrorObjectOwned {
    fn from(refusal: Refusal) -> Self {
        let message = refusal.to_string();
        let (code, data) = match refusal {
            Refusal::Invalid(reason) | Refusal::Final(reason) => {
                (Refusal::REJECTED, json!({ "status": "final", "reason": reason }))
            }
            Refusal::NotNow { reason, min_priority_fee_per_gas: None } => {
                (Refusal::LATER, json!({ "status": "notNow", "reason": reason }))
            }
            Refusal::NotNow { reason, min_priority_fee_per_gas: Some(fee) } => (
                Refusal::LATER,
                json!({ "status": "notNow", "reason": reason, "minPriorityFeePerGas": fee }),
            ),
            Refusal::NoLeader => {
                (Refusal::UNKNOWN, json!({ "status": "unknown", "reason": refusal.label() }))
            }
        };
        Self::owned(code, message, Some(data))
    }
}

impl Ingress {
    /// Submits `raw` with `validity`: refuses what needs no state to refuse, sends the rest to
    /// every copy, and answers with the first verdict of a copy that leads, or once every copy
    /// that may lead has let the transaction go: it answered without leading, or its call
    /// failed.
    pub async fn submit(
        &self,
        raw: Bytes,
        validity: TransactionValidity,
        method: Method,
    ) -> Result<TxHash, ErrorObjectOwned> {
        let started = Instant::now();
        let answer = self.answer(raw, validity, method).await;
        let label = answer.as_ref().map_or_else(Refusal::label, |_| "held");
        IngressMetrics::verdicts_total(label).increment(1);
        IngressMetrics::verdict_seconds().record(started.elapsed().as_secs_f64());
        answer.map_err(Into::into)
    }

    async fn answer(
        &self,
        raw: Bytes,
        validity: TransactionValidity,
        method: Method,
    ) -> Result<TxHash, Refusal> {
        if method == Method::Validity && validity.validity.is_empty() {
            // As a node refuses it: without predicates it would be a plain transaction sent
            // through the wrong method.
            return Err(Refusal::Invalid(ValidityPredicateError::Empty.to_string()));
        }
        let submission = Submission { raw, sender: None, validity: (&validity).into() };
        let shaped =
            self.check.shape(&submission).map_err(|why| Refusal::Invalid(why.to_string()))?;
        let hash = *shaped.tx.hash();
        IngressEvents::received(hash, method, &validity.validity);

        let tx = ValidatedTransaction { sender: shaped.sender, raw: submission.raw, validity };
        let tx: Arc<RawValue> = to_raw_value(&tx).expect("a transaction encodes to JSON").into();
        // Room for every copy that may lead, so none waits to answer.
        let (reply, mut verdicts) = mpsc::channel(self.copies.len().max(1));
        for copy in &self.copies {
            copy.send(hash, &tx, &reply);
        }
        drop(reply);
        match verdicts.recv().await {
            Some(WireVerdict::Held) => Ok(hash),
            Some(WireVerdict::NotNow { reason, min_priority_fee_per_gas }) => {
                Err(Refusal::NotNow { reason, min_priority_fee_per_gas })
            }
            Some(WireVerdict::Final { reason }) => Err(Refusal::Final(reason)),
            None => Err(Refusal::NoLeader),
        }
    }
}
