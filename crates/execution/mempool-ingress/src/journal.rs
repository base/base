//! Transaction events: one on receipt, one per transaction dropped for a replica.

use alloy_primitives::TxHash;
use base_mempool_rpc::ValidityPredicate;
use base_observability_events::{
    TransactionEventProducer, TransactionEventType, transaction_event,
};

use crate::Method;

/// The ingress's transaction events. Each is a no-op unless the process configured a journal.
#[derive(Debug, Clone, Copy)]
pub struct IngressJournal;

impl IngressJournal {
    /// A submission passed the stateless check and goes to the replicas.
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

    /// `hash` did not reach `replica`, for `kind`: a full outbox, a transport failure, a timeout or
    /// a refusal.
    pub fn dropped(hash: TxHash, replica: &str, kind: &str) {
        let _ = transaction_event!(
            producer: TransactionEventProducer::BaseIngress,
            event_type: TransactionEventType::TxpoolBuilderForwardDropped,
            tx_hash: hash,
            id: { "copy" => replica },
            data: { "copy" => replica, "kind" => kind },
        );
    }
}
