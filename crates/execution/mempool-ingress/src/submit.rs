//! A submission: the stateless check, the fan-out to every copy, and the leader's verdict.

use core::fmt;
use std::{sync::Arc, time::Instant};

use alloy_consensus::Transaction;
use alloy_primitives::{Bytes, TxHash, U256};
use base_execution_txpool::{
    TransactionValidity, ValidatedTransaction, ValidityPredicateError, WireVerdict,
};
use base_mempool_check::Submission;
use jsonrpsee::types::ErrorObjectOwned;
use serde_json::{
    json,
    value::{RawValue, to_raw_value},
};
use tokio::sync::mpsc;

use crate::{Ingress, IngressEvents, IngressMetrics};

/// Most a transaction may cost in fees, its gas limit times its fee cap: 1 ETH. Above it a
/// submission is refused here, as a node refuses a local one.
pub const FEE_CAP: U256 = U256::from_limbs([1_000_000_000_000_000_000, 0, 0, 0]);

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
    /// The stateless check refused it, or it pays over [`FEE_CAP`]; no copy saw it.
    Invalid(String),
    /// The leader refused it for good.
    Final(String),
    /// The leader refused it for now; the same bytes may be accepted later.
    NotNow(String),
    /// No verdict in time: the leader may still hold it.
    Timeout,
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
            Self::NotNow(_) => "not_now",
            Self::Timeout => "timeout",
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
            Self::NotNow(reason) => write!(f, "{reason}; retry later"),
            Self::Timeout => write!(f, "no verdict in time: {held}"),
            Self::NoLeader => write!(f, "no copy answered as the leader: {held}"),
        }
    }
}

impl From<Refusal> for ErrorObjectOwned {
    fn from(refusal: Refusal) -> Self {
        let message = refusal.to_string();
        let (code, status, reason) = match refusal {
            Refusal::Invalid(reason) | Refusal::Final(reason) => {
                (Refusal::REJECTED, "final", reason)
            }
            Refusal::NotNow(reason) => (Refusal::LATER, "notNow", reason),
            Refusal::Timeout | Refusal::NoLeader => {
                (Refusal::UNKNOWN, "unknown", refusal.label().to_owned())
            }
        };
        Self::owned(code, message, Some(json!({ "status": status, "reason": reason })))
    }
}

impl Ingress {
    /// Submits `raw` with `validity`: refuses what needs no state to refuse, sends the rest to
    /// every copy, and answers with the first verdict of a copy that leads.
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
        let fee = U256::from(shaped.tx.gas_limit())
            .saturating_mul(U256::from(shaped.tx.max_fee_per_gas()));
        if fee > FEE_CAP {
            return Err(Refusal::Invalid(format!("fee {fee} exceeds the cap of {FEE_CAP}")));
        }
        let hash = *shaped.tx.hash();
        IngressEvents::received(hash, method, &validity.validity);

        let tx = ValidatedTransaction {
            sender: shaped.sender,
            raw: submission.raw,
            metering: None,
            extensions: validity,
        };
        let tx: Arc<RawValue> = to_raw_value(&tx).expect("a transaction encodes to JSON").into();
        // Room for every copy that may lead, so none waits to answer.
        let (reply, mut verdicts) = mpsc::channel(self.copies.len().max(1));
        for copy in &self.copies {
            copy.send(hash, &tx, &reply);
        }
        drop(reply);
        match tokio::time::timeout(self.limits.verdict, verdicts.recv()).await {
            Ok(Some(WireVerdict::Held)) => Ok(hash),
            Ok(Some(WireVerdict::NotNow(reason))) => Err(Refusal::NotNow(reason)),
            Ok(Some(WireVerdict::Final(reason))) => Err(Refusal::Final(reason)),
            Ok(None) => Err(Refusal::NoLeader),
            Err(_) => Err(Refusal::Timeout),
        }
    }
}
