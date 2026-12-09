#![doc = include_str!("../README.md")]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

mod metrics;
pub use metrics::{BuilderApiMetrics, ValiditySignatureMetrics};

mod rpc;
pub use rpc::{
    BuilderApiImpl, BuilderApiServer, MAX_SNAPSHOT_PAGE, MAX_SNAPSHOT_PAGE_BYTES,
    MAX_VALIDATED_INSERT_BATCH,
};

mod validity;
pub use validity::{
    DEFAULT_MAX_VALIDITY_PREDICATES, InadmissibleValidity, PredicateContext, TransactionValidity,
    ValidityOperator, ValidityPredicate, ValidityPredicateError, ValidityPredicateKind,
    deserialize_bounded_predicates,
};

mod validity_authorization;
pub use validity_authorization::{ValidityAuthorization, ValidityAuthorizationError};

mod wire;
pub use wire::{
    InsertResponse, MempoolSnapshot, SendRawTransactionValidityOptions, ValidatedTransaction,
    WireVerdict,
};
