//! A submission: the stateless check, the fan-out to every replica, and the leader's verdict.

use core::fmt;
use std::{sync::Arc, time::Instant};

use alloy_primitives::{Bytes, TxHash, U128};
use base_mempool_check::{CheckFinal, Submission};
use base_mempool_rpc::{
    ReplicaTx, TransactionValidity, ValidityAuthorizationError, ValidityPredicateError,
    ValiditySignatureMetrics, WireVerdict,
};
use jsonrpsee::types::ErrorObjectOwned;
use serde_json::{
    json,
    value::{RawValue, to_raw_value},
};
use tokio::sync::mpsc;

use crate::{Ingress, IngressJournal, IngressMetrics};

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

/// The verdict on a submission that was not held, as the user is told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The leader refused it for good.
    Final(String),
    /// The ingress's stateless check refused it for good, before any replica saw it. The user
    /// is told the same as for [`Self::Final`].
    FinalAtIngress(String),
    /// The leader refused it for now; the same bytes may be accepted later.
    NotNow {
        /// Why.
        reason: String,
        /// For a full pool, a lower bound on the effective tip per gas, in wei, that could have
        /// admitted it when the leader refused it, if a tip can help.
        min_priority_fee_per_gas: Option<U128>,
    },
    /// The answer is unknown: no replica answered as the leader. The reason is `no_leader` when
    /// every replica that may lead let the transaction go, since none leads at the moment or none
    /// that may lead could take it, and `timeout` when no verdict came within one call timeout.
    Unknown(&'static str),
}

impl Verdict {
    /// The code for a final refusal.
    pub const FINAL: i32 = -32003;
    /// The code for a refusal for now: retry later.
    pub const NOT_NOW: i32 = -32005;
    /// The code for an answer the ingress does not have.
    pub const UNKNOWN: i32 = -32002;

    /// Its label in `verdicts_total`.
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Final(_) => "final",
            Self::FinalAtIngress(_) => "final_at_ingress",
            Self::NotNow { .. } => "not_now",
            Self::Unknown(_) => "unknown",
        }
    }
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let held = "the transaction may be held; resubmitting the same bytes is safe";
        match self {
            Self::Final(reason) | Self::FinalAtIngress(reason) => {
                write!(f, "transaction rejected: {reason}")
            }
            Self::NotNow { reason, min_priority_fee_per_gas: None } => {
                write!(f, "{reason}; retry later")
            }
            Self::NotNow { reason, min_priority_fee_per_gas: Some(fee) } => {
                write!(
                    f,
                    "{reason}; retry later with an effective tip per gas of at least {fee} wei (priority fee plus coinbase tip, with the fee cap at least that far above the base fee)"
                )
            }
            Self::Unknown(_) => write!(f, "no replica answered as the leader: {held}"),
        }
    }
}

impl From<Verdict> for ErrorObjectOwned {
    fn from(verdict: Verdict) -> Self {
        let message = verdict.to_string();
        let (code, data) = match verdict {
            Verdict::Final(reason) | Verdict::FinalAtIngress(reason) => {
                (Verdict::FINAL, json!({ "status": "final", "reason": reason }))
            }
            Verdict::NotNow { reason, min_priority_fee_per_gas: None } => {
                (Verdict::NOT_NOW, json!({ "status": "notNow", "reason": reason }))
            }
            Verdict::NotNow { reason, min_priority_fee_per_gas: Some(fee) } => (
                Verdict::NOT_NOW,
                json!({ "status": "notNow", "reason": reason, "minPriorityFeePerGas": fee }),
            ),
            Verdict::Unknown(reason) => {
                (Verdict::UNKNOWN, json!({ "status": "unknown", "reason": reason }))
            }
        };
        Self::owned(code, message, Some(data))
    }
}

impl Ingress {
    /// Submits `raw` with `validity`: refuses what needs no state to refuse, sends the rest to
    /// every replica, and answers with the first verdict of a replica that leads, or once every
    /// replica that may lead has let the transaction go: it answered without leading, or its call
    /// failed. With no verdict within one call timeout, the answer is unknown.
    pub async fn submit(
        &self,
        raw: Bytes,
        validity: TransactionValidity,
        method: Method,
    ) -> Result<TxHash, ErrorObjectOwned> {
        let started = Instant::now();
        let answer = self.answer(raw, validity, method).await;
        let label = answer.as_ref().map_or_else(Verdict::label, |_| "held");
        IngressMetrics::verdicts_total(label).increment(1);
        IngressMetrics::verdict_seconds().record(started.elapsed().as_secs_f64());
        answer.map_err(Into::into)
    }

    async fn answer(
        &self,
        raw: Bytes,
        validity: TransactionValidity,
        method: Method,
    ) -> Result<TxHash, Verdict> {
        if method == Method::Validity && validity.validity.is_empty() {
            // As a node refuses it: without predicates it is a transaction sent
            // through the wrong method.
            return Err(Verdict::FinalAtIngress(ValidityPredicateError::Empty.to_string()));
        }
        let submission = Submission { raw, sender: None, validity: (&validity).into() };
        let shaped = self.check.shape(&submission).map_err(|why| {
            if let CheckFinal::Validity(error) = &why
                && let Some(error) = ValidityAuthorizationError::from_validity_error(error)
            {
                ValiditySignatureMetrics::rejected("ingress", error.as_label()).increment(1);
            }
            Verdict::FinalAtIngress(why.to_string())
        })?;
        if !validity.validity.is_empty() {
            let signed = if validity.validity_signature.is_some() { "signed" } else { "unsigned" };
            ValiditySignatureMetrics::accepted("ingress", signed).increment(1);
        }
        let hash = *shaped.tx.hash();
        IngressJournal::received(hash, method, &validity.validity);

        let tx = ReplicaTx { sender: shaped.sender, raw: submission.raw, validity };
        let tx: Arc<RawValue> = to_raw_value(&tx).expect("a transaction encodes to JSON").into();
        // Only the first verdict is read, and a replica never waits to answer.
        let (reply, mut verdicts) = mpsc::channel(1);
        for replica in &self.replicas {
            replica.send(hash, &tx, &reply);
        }
        drop(reply);
        // A slow leader may have several calls queued ahead of this one: wait for one at most.
        match tokio::time::timeout(self.limits.request, verdicts.recv()).await {
            Ok(Some(WireVerdict::Held)) => Ok(hash),
            Ok(Some(WireVerdict::NotNow { reason, min_priority_fee_per_gas })) => {
                Err(Verdict::NotNow { reason, min_priority_fee_per_gas })
            }
            Ok(Some(WireVerdict::Final { reason })) => Err(Verdict::Final(reason)),
            Ok(None) => Err(Verdict::Unknown("no_leader")),
            Err(_) => Err(Verdict::Unknown("timeout")),
        }
    }
}
