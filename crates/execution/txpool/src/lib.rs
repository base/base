#![doc = include_str!("../README.md")]
#![doc(
    html_logo_url = "https://avatars.githubusercontent.com/u/16627100?s=200&v=4",
    html_favicon_url = "https://avatars.githubusercontent.com/u/16627100?s=200&v=4",
    issue_tracker_base_url = "https://github.com/base/base/issues/"
)]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![cfg_attr(docsrs, feature(doc_cfg))]

mod guard;
pub use guard::{
    Admission, AdmissionRecord, DEFAULT_ALLOWLISTED_PAYMENT_LIMIT, DEFAULT_PAYMENT_LIMIT,
    GuardLimits, LimitClass, LimitRejection, MempoolGuard,
};

mod invalidation;
pub use invalidation::{InvalidationIndex, InvalidationKey, WatchSet, Watchers};

mod manifest;
pub use manifest::{ManifestStale, WatchManifest};

mod unix_millis;
pub use unix_millis::UnixMillis;

mod limits;
pub use limits::{InflightCounters, PayerBook};

mod validator;
pub use validator::{BaseL1BlockInfo, BaseTransactionValidator, BaseTxPoolError};

mod best;

mod conditions;
pub use conditions::{ValidityBounds, ValidityConditions};

mod validity_signature_mode;
pub use validity_signature_mode::ValiditySignatureMode;

mod validity_signing;
pub use validity_signing::{
    ValidityAuthorization as Eip712ValidityAuthorization,
    ValidityPredicate as Eip712ValidityPredicate,
};

mod validity_authorization;
pub use validity_authorization::{ValidityAuthorization, ValidityAuthorizationError};

mod validity;
pub use validity::{
    DEFAULT_MAX_VALIDITY_EXPIRY_SECS, DEFAULT_MAX_VALIDITY_PREDICATES, PredicateContext,
    TransactionValidity, ValidityOperator, ValidityPredicate, ValidityPredicateError,
    ValidityPredicateKind, deserialize_bounded_predicates,
};

mod block_expiry;
pub use block_expiry::BlockExpiryIndex;

mod transaction;
pub use transaction::{
    BasePooledTransaction, BasePooledTx, CoinbaseTipBacking, TimestampedTransaction,
    unix_time_millis,
};

mod ordering;
pub use ordering::{
    BaseOrdering, BasePriority, BestTransactionPriority, TimestampOrdering, UnifiedTipOrdering,
    UnifiedTipPriority,
};

mod parking;
pub use parking::{
    BestTransactionLane, BestTransactionLaneState, BestTransactionsHold, HOLD_INTERRUPT_INTERVAL,
    ParkableBestTransactions, ParkableTransactionPool, ParkedBestTransactions,
};

mod pool;
pub use pool::{AccountStateDiff, BaseTransactionPool};

mod state_diff_maintain;
pub use state_diff_maintain::{
    InvalidationCause, StateDiffInvalidation, maintain_state_diff_invalidation,
};

mod pool_error_label;
pub use pool_error_label::PoolRejectionLabel;

mod builder;
pub use builder::{
    BuilderApiImpl, BuilderApiMetrics, BuilderApiServer, InsertMetering,
    MAX_VALIDATED_INSERT_BATCH, is_already_imported_rejection,
};

mod wire;
pub use wire::{
    ExtensionError, NoExtensions, ValidatedTransaction, ValidatedTransactionExtensions,
};

mod code_change_history;

mod two_d_nonce_pool;
pub use two_d_nonce_pool::SidecarSenderIds;

mod store;
pub use store::PoolStore;

mod validity_limits;
pub use validity_limits::ValidityPoolLimits;

mod metrics;
pub use metrics::{
    GuardMetrics, ValidatorMetrics, ValidityGuardMetrics, ValidityPoolMetrics,
    ValiditySignatureMetrics,
};

mod readmission;
pub use readmission::{
    FastSettleOutcome, MAX_ABANDONED, MAX_CONTIGUOUS_HEADERS, MAX_MINED_BLOCKS, MAX_MINED_ENTRIES,
    MAX_PENDING_MINED_RACE, MAX_SETTLE_LOOKUPS_PER_UPDATE, MAX_TIER2_UNMINED, MAX_UNVERIFIED_JUMP,
    Tier, ValidityReadmissionGuard,
};

pub mod estimated_da_size;
