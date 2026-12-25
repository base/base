//! Trait abstraction for resource metering providers.

use std::{fmt::Debug, sync::Arc};

use alloy_primitives::TxHash;
use base_bundles::MeterBundleResponse;

/// Trait abstracting resource metering data retrieval and management for the builder.
#[cfg_attr(test, mockall::automock)]
pub trait MeteringProvider: Debug + Send + Sync + 'static {
    /// Retrieves the metering data for a given transaction hash.
    ///
    /// The response is shared rather than copied because lookups run once per
    /// candidate transaction and most callers read only a few scalar fields.
    fn get(&self, tx_hash: &TxHash) -> Option<Arc<MeterBundleResponse>>;

    /// Returns whether resource metering is currently enabled.
    fn is_enabled(&self) -> bool {
        false
    }

    /// Inserts metering information for a transaction.
    fn insert(&self, _tx_hash: TxHash, _metering: MeterBundleResponse) {}

    /// Signals that a transaction was committed without metering data.
    ///
    /// Implementations can use this to track metering data that arrives after
    /// payload inclusion.
    fn mark_included_without_metering(&self, _tx_hash: &TxHash) {}

    /// Signals that a transaction was skipped (e.g. `MeteringDataPending`) and
    /// will be retried later, clearing any pending late-arrival tracking.
    fn skip(&self, _tx_hash: &TxHash) {}

    /// Removes metering data for the given transaction hashes.
    ///
    /// Used to eagerly evict entries for transactions that have been included in
    /// a payload or permanently rejected so they don't occupy LRU slots that
    /// should go to pending transactions.
    fn remove(&self, _tx_hashes: &[TxHash]) {}

    /// Clears all stored metering data.
    fn clear(&self) {}

    /// Enables or disables resource metering.
    fn set_enabled(&self, _enabled: bool) {}
}

/// A no-op provider that always returns no metering data.
#[derive(Debug, Clone, Default)]
pub struct NoopMeteringProvider;

impl MeteringProvider for NoopMeteringProvider {
    fn get(&self, _tx_hash: &TxHash) -> Option<Arc<MeterBundleResponse>> {
        None
    }
}

/// Type alias for the shared, type-erased metering provider.
pub type SharedMeteringProvider = Arc<dyn MeteringProvider>;
