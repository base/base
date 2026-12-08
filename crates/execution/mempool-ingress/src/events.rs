//! Transaction events: one on receipt, one per retried or dropped delivery to a copy.

use alloy_primitives::TxHash;
use base_execution_txpool::ValidityPredicate;
use base_observability_events::{
    TransactionEventProducer, TransactionEventType, transaction_event,
};

use crate::Method;

/// The ingress's transaction events. Each is a no-op unless the process configured a journal.
#[derive(Debug, Clone, Copy)]
pub struct IngressEvents;

impl IngressEvents {
    /// A submission passed the stateless check and goes to the copies.
    pub fn received(hash: TxHash, method: Method, predicates: &[ValidityPredicate]) {
        let event_type = match method {
            Method::Raw => TransactionEventType::TxpoolSendRawTransaction,
            Method::Validity => TransactionEventType::TxpoolSendRawTransactionValidity,
        };
        let _ = transaction_event!(
            producer: TransactionEventProducer::BaseIngress,
            event_type: event_type,
            tx_hash: hash,
            data: {
                "rpc_method" => method.name(),
                "validity_predicates" => predicates,
            },
        );
    }

    /// The call carrying `hash` to `copy` failed to connect, and is tried again.
    pub fn retried(hash: TxHash, copy: &str) {
        let _ = transaction_event!(
            producer: TransactionEventProducer::BaseIngress,
            event_type: TransactionEventType::TxpoolBuilderForwardAttempt,
            tx_hash: hash,
            id: { "copy" => copy },
            data: { "copy" => copy },
        );
    }

    /// `hash` did not reach `copy`, for `kind`: a full outbox, a timeout or a refusal.
    pub fn dropped(hash: TxHash, copy: &str, kind: &str) {
        let _ = transaction_event!(
            producer: TransactionEventProducer::BaseIngress,
            event_type: TransactionEventType::TxpoolBuilderForwardDropped,
            tx_hash: hash,
            id: { "copy" => copy },
            data: { "copy" => copy, "kind" => kind },
        );
    }
}
