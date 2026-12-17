#![doc = include_str!("../README.md")]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

mod metrics;
pub use metrics::{ReplicaApiMetrics, ValiditySignatureMetrics};

mod rpc;
pub use rpc::{
    LEADER_POLL_INTERVAL, MAX_BATCH_TXS, MAX_MESSAGE_BYTES, REQUEST_TIMEOUT, ReplicaApiImpl,
    ReplicaApiServer,
};

mod validity;
pub use validity::{
    DEFAULT_MAX_VALIDITY_PREDICATES, InadmissibleValidity, PredicateContext, TransactionValidity,
    ValidityOperator, ValidityPredicate, ValidityPredicateError, ValidityPredicateKind,
    deserialize_bounded_predicates,
};

mod validity_authorization;
pub use validity_authorization::{ValidityAuthorization, ValidityAuthorizationError};

mod submit_error;
pub use submit_error::{RefusalData, SubmitError};

mod wire;
pub use wire::{
    InsertResponse, MempoolPage, ReplicaTx, SendRawTransactionValidityOptions, WireVerdict,
};
