//! A submission: the stateless check, the fan-out to every replica, and the leader's verdict.

use std::{sync::Arc, time::Instant};

use alloy_primitives::{Bytes, TxHash};
use base_mempool_check::{CheckRefusal, Submission};
use base_mempool_rpc::{
    ReplicaTx, SubmitError, TransactionValidity, ValidityAuthorizationError,
    ValidityPredicateError, ValiditySignatureMetrics, WireVerdict,
};
use jsonrpsee::types::ErrorObjectOwned;
use serde_json::value::{RawValue, to_raw_value};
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

/// Why a submission was not held, as the user is told: the error, and where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unheld {
    /// The leader refused it.
    Refused(SubmitError),
    /// The ingress's stateless check refused it, before any replica saw it.
    RefusedAtIngress(SubmitError),
    /// The leader took no decision on it.
    Failed(SubmitError),
    /// No replica answered as the leader: every replica that may lead let the transaction go
    /// ([`SubmitError::NO_LEADER`]), as during a handover, or no verdict came within one call
    /// timeout ([`SubmitError::TIMEOUT`]).
    Unknown(&'static str),
}

impl Unheld {
    /// Its label in `verdicts_total`.
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Refused(_) => "refused",
            Self::RefusedAtIngress(_) => "refused_at_ingress",
            Self::Failed(_) => "failed",
            Self::Unknown(_) => "unknown",
        }
    }
}

impl From<Unheld> for ErrorObjectOwned {
    fn from(unheld: Unheld) -> Self {
        match unheld {
            Unheld::Refused(error) | Unheld::RefusedAtIngress(error) | Unheld::Failed(error) => {
                error.into()
            }
            Unheld::Unknown(reason) => SubmitError::unknown(reason).into(),
        }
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
        let label = answer.as_ref().map_or_else(Unheld::label, |_| "held");
        IngressMetrics::verdicts_total(label).increment(1);
        IngressMetrics::verdict_seconds().record(started.elapsed().as_secs_f64());
        answer.map_err(Into::into)
    }

    async fn answer(
        &self,
        raw: Bytes,
        validity: TransactionValidity,
        method: Method,
    ) -> Result<TxHash, Unheld> {
        if method == Method::Validity && validity.validity.is_empty() {
            // As a node refuses it: without predicates it is a transaction sent
            // through the wrong method.
            return Err(Unheld::RefusedAtIngress((&ValidityPredicateError::Empty).into()));
        }
        let submission = Submission { raw, sender: None, validity: (&validity).into() };
        let shaped = self.check.shape(&submission).map_err(|why| {
            if let CheckRefusal::Validity(error) = &why
                && let Some(error) = ValidityAuthorizationError::from_validity_error(error)
            {
                ValiditySignatureMetrics::rejected("ingress", error.as_label()).increment(1);
            }
            Unheld::RefusedAtIngress((&why).into())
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
            Ok(Some(WireVerdict::Refused { error })) => Err(Unheld::Refused(error)),
            Ok(Some(WireVerdict::Failed { error })) => Err(Unheld::Failed(error)),
            Ok(None) => Err(Unheld::Unknown(SubmitError::NO_LEADER)),
            Err(_) => Err(Unheld::Unknown(SubmitError::TIMEOUT)),
        }
    }
}
