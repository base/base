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
pub use limits::{FeeCaps, InflightCounters, PayerBook};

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

mod predicate_index;
#[cfg(test)]
pub use predicate_index::test_utils;
pub use predicate_index::{
    DEFAULT_PREDICATE_BUCKET_ORDERED_THRESHOLD, MAX_ORDERED_BUCKET_MASKS, ParkedPredicateIndex,
    StateChangeEffects, ValidityPredicateEvaluation, ValidityPredicateKey,
};

mod validity_clock;
pub use validity_clock::ValidityClock;

mod dormancy;
pub use dormancy::{BuildParks, DormancyBuild, SealedBuild};

mod classification;
pub use classification::{CLASSIFICATION_HISTORY, Classification, WrittenKeys};

mod top_heap;
pub use top_heap::TopHeap;

mod ready_index;
pub use ready_index::{
    CappedKey, GAS_BUCKETS, ReadyId, ReadyIndex, ReadyIndexBest, ReadyRun, UncappedKey,
};

mod dormancy_advance;
pub use dormancy_advance::{AccountWrite, DormancyAdvance};

mod block_expiry;
pub use block_expiry::BlockExpiryIndex;

mod transaction;
pub use transaction::{
    BasePooledTransaction, BasePooledTx, CoinbaseTipBacking, TimestampedTransaction,
    ValidityClassification, unix_time_millis,
};

mod ordering;
pub use ordering::{
    BaseOrdering, BasePriority, BestTransactionPriority, TimestampOrdering, UnifiedTipOrdering,
    UnifiedTipPriority,
};

mod parking;
pub use parking::{
    BestTransactionLane, BestTransactionLaneState, BucketedEntries, DormancyWake, DormancyWakes,
    OFFER_CHUNK, OFFER_HEAPED, OfferRoots, PARALLEL_OFFER_MIN, PENDING_CHECK_BATCH,
    ParkableBestTransactions, ParkableTransactionPool, ParkedBestTransactions, StillPending,
    WokenOffer, WokenRun,
};

mod pool;
#[cfg(test)]
pub use pool::test_utils::{FeeUpdatePause, FeeUpdatePauseState};
pub use pool::{
    AccountStateDiff, BUILD_END_CHUNK, BaseTransactionPool, DORMANCY_SEAL_WAIT, DORMANCY_TIP_WAIT,
    PendingOffer, REMOVAL_CHUNK, VALIDITY_CLASSIFIER_BATCH, VALIDITY_CLASSIFIER_IDLE,
    VALIDITY_CLASSIFIER_PANIC_BACKOFF, VALIDITY_CLASSIFIER_THREADS, VALIDITY_WAKE_BATCH,
    ValidationSnapshot, ValidityClassifier, ValidityDeparture, WOKEN_OFFER_MIN, WokenOfferSlot,
};
#[cfg(test)]
pub use pool::{FinalizedIntegrationPool, FinalizedMockProvider, MockProvider};

mod state_diff_maintain;
pub use state_diff_maintain::{
    InvalidationCause, StateDiffInvalidation, maintain_state_diff_invalidation,
};

mod pool_error_label;
pub use pool_error_label::PoolRejectionLabel;

mod builder;
#[cfg(test)]
pub use builder::MockBuilderHead;
pub use builder::{
    BuilderApiImpl, BuilderApiMetrics, BuilderApiServer, BuilderBuildTarget, BuilderHead,
    BuilderHeadError, CanonicalBuilderHead, InsertMetering, MAX_VALIDATED_INSERT_BATCH,
    REJECTED_INSERT_CAPACITY, REJECTED_INSERT_TTL, is_already_imported_rejection,
};

mod wire;
pub use wire::{
    ExtensionError, NoExtensions, ValidatedTransaction, ValidatedTransactionExtensions,
};

mod code_change_history;
pub use code_change_history::{
    CodeChangeHistory, MAX_RECENT_CODE_CHANGES, RECENT_CODE_CHANGE_BATCHES,
};

mod two_d_nonce_pool;
pub use two_d_nonce_pool::{PENDING_LOG_LIMIT, SidecarSenderIds};

mod store;
pub use store::PoolStore;

mod validity_limits;
pub use validity_limits::ValidityPoolLimits;

mod validity_admission;
pub use validity_admission::ValidityPoolFullReason;

mod metrics;
pub use metrics::{
    GuardMetrics, ValidatorMetrics, ValidityGuardMetrics, ValidityPoolMetrics,
    ValiditySignatureMetrics,
};

mod readmission;
pub use readmission::{
    FastSettleOutcome, MAX_ABANDONED, MAX_CONTIGUOUS_HEADERS, MAX_MINED_BLOCKS, MAX_MINED_ENTRIES,
    MAX_PENDING_MINED_RACE, MAX_SETTLE_LOOKUPS_PER_UPDATE, MAX_TIER2_UNMINED, MAX_UNVERIFIED_JUMP,
    Tier, ValidityReadmissionEntry, ValidityReadmissionGuard,
};

pub mod estimated_da_size;
