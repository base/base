//! Nonce allocation and tracking.

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex as StdMutex, PoisonError},
    time::Duration,
};

use alloy_primitives::Address;
use alloy_provider::Provider;
use base_runtime::{Runtime, RuntimeTimeout, TokioRuntime};
use tokio::sync::{Mutex, OwnedMutexGuard};
use tracing::{debug, trace, warn};

use crate::{SendState, TxManagerError};

/// Internal state tracked by [`NonceManager`].
///
/// Pairs the optional cached nonce with a generation counter that
/// distinguishes "never initialized" (`generation == 0`) from
/// "cleared by [`NonceManager::reset`]" (`generation > 0`).
#[derive(Debug, Default)]
pub struct NonceState {
    /// The cached nonce value, or `None` if uninitialized / reset.
    pub nonce: Option<u64>,
    /// Monotonically increasing counter bumped on every
    /// [`NonceManager::reset`].
    ///
    /// Uses [`u64::wrapping_add`] so the counter cannot panic. A
    /// generation collision (wrapping all the way around to the same
    /// snapshot value) would require 2^64 calls to `reset()`, which
    /// is infeasible in practice.
    pub generation: u64,
    /// Tracks the highest nonce consumed by [`NonceManager::reserve_nonce`].
    ///
    /// After a [`NonceManager::reset`], the nonce cache is cleared and
    /// re-fetched from the chain. The high-water mark ensures that nonce
    /// allocation never re-issues a nonce that was previously reserved by a
    /// concurrent `send_async()` task. The effective starting nonce after
    /// reset is `max(chain_nonce, reserved_high_water)`.
    pub reserved_high_water: u64,
    /// Nonces that were reserved via [`NonceManager::reserve_nonce`] but
    /// never published. These are recycled on subsequent nonce requests,
    /// filling gaps left by failed `send_async` tasks.
    ///
    /// Not cleared by [`NonceManager::reset`] — the nonces were never
    /// published and must persist for reuse.
    pub returned_nonces: BTreeSet<u64>,
}

/// Manages nonce allocation and tracking.
///
/// Wraps a [`tokio::sync::Mutex`] around a [`NonceState`], lazily
/// fetching the initial nonce from chain state via
/// [`Provider::get_transaction_count`] on first use. Subsequent calls
/// increment locally without making RPC calls.
///
/// The mutex is held for the duration of transaction signing via the
/// returned [`NonceGuard`], ensuring sequential nonce assignment even
/// under concurrent access.
#[derive(Debug, Clone)]
pub struct NonceManager<P, R = TokioRuntime> {
    inner: Arc<Mutex<NonceState>>,
    /// Unpublished nonces synchronously queued from drop paths where awaiting
    /// the async `inner` mutex is not possible. Drained into
    /// [`NonceState::returned_nonces`] on every [`NonceManager`] operation.
    pending_returned: Arc<StdMutex<BTreeSet<u64>>>,
    runtime: R,
    provider: P,
    address: Address,
    rpc_timeout: Duration,
    /// When `true`, the initial nonce fetch uses the `pending` block tag
    /// (counting both confirmed and mempool transactions). When `false`
    /// (the default), `latest` is used (confirmed transactions only).
    use_pending_tag: bool,
}

impl<P: Provider> NonceManager<P, TokioRuntime> {
    /// Creates a new [`NonceManager`] with no cached nonce.
    ///
    /// The `rpc_timeout` bounds the `get_transaction_count` RPC call
    /// performed during lazy nonce initialization.
    ///
    /// The first call to [`next_nonce`](Self::next_nonce) will fetch the
    /// current transaction count from the provider.
    pub fn new(provider: P, address: Address, rpc_timeout: Duration) -> Self {
        Self::with_runtime(TokioRuntime::new(), provider, address, rpc_timeout)
    }
}

impl<P, R> NonceManager<P, R>
where
    P: Provider,
    R: Runtime,
{
    /// Creates a new [`NonceManager`] with an injected runtime.
    pub fn with_runtime(runtime: R, provider: P, address: Address, rpc_timeout: Duration) -> Self {
        Self {
            inner: Arc::new(Mutex::new(NonceState::default())),
            pending_returned: Arc::new(StdMutex::new(BTreeSet::new())),
            runtime,
            provider,
            address,
            rpc_timeout,
            use_pending_tag: false,
        }
    }

    /// Configures the nonce manager to use the `pending` block tag when
    /// fetching the initial nonce from chain.
    pub const fn with_pending_tag(mut self) -> Self {
        self.use_pending_tag = true;
        self
    }

    /// Configures the nonce manager to use the `latest` block tag when fetching the
    /// initial nonce from chain, undoing [`with_pending_tag`](Self::with_pending_tag).
    pub const fn without_pending_tag(mut self) -> Self {
        self.use_pending_tag = false;
        self
    }

    /// Returns whether the nonce manager fetches the initial nonce with the `pending`
    /// block tag.
    pub const fn uses_pending_tag(&self) -> bool {
        self.use_pending_tag
    }

    /// Maximum number of retry attempts when `reset()` races with
    /// `next_nonce()`, clearing the cache between the RPC fetch and
    /// lock re-acquisition.
    const MAX_RETRY_ATTEMPTS: u8 = 5;

    /// Reserves the next nonce for transaction signing.
    ///
    /// On the first call (or after [`reset`](Self::reset)), fetches the
    /// current transaction count from the provider. Subsequent calls
    /// increment the cached value locally without making RPC calls.
    ///
    /// The RPC fetch (when needed) is performed without holding the
    /// lock, so concurrent callers are not blocked by the network
    /// round-trip. Once a nonce is reserved, the returned
    /// [`NonceGuard`] holds the lock for its entire lifetime,
    /// serializing all nonce assignment until the guard is dropped or
    /// rolled back.
    ///
    /// Returns a [`NonceGuard`] that holds the mutex lock for the duration
    /// of transaction signing. Drop the guard on success, or call
    /// [`NonceGuard::rollback`] on failure to restore the nonce.
    ///
    /// # Errors
    ///
    /// Returns [`TxManagerError::Rpc`] if the provider call fails,
    /// [`TxManagerError::NonceAcquisitionFailed`] if the nonce cache is
    /// repeatedly cleared by concurrent [`reset`](Self::reset) calls during
    /// acquisition, or [`TxManagerError::NonceOverflow`] if the nonce
    /// exceeds `u64::MAX`.
    pub async fn next_nonce(&self) -> Result<NonceGuard, TxManagerError> {
        for attempt in 0..Self::MAX_RETRY_ATTEMPTS {
            // Acquire the owned lock once upfront.
            let mut guard = Arc::clone(&self.inner).lock_owned().await;
            self.drain_pending_returns(&mut guard);

            // Fast path: cache is populated — read-and-increment in a
            // single lock round-trip.
            if let Some(n) = guard.nonce {
                return Self::advance_nonce(guard, n);
            }

            // Cache miss: snapshot the generation, then drop the lock so
            // the RPC fetch doesn't block concurrent callers.
            let generation = guard.generation;
            drop(guard);

            // Phase 2: fetch from chain *without* holding the lock so
            // concurrent callers are not blocked by the RPC round-trip.
            // Multiple concurrent callers may fetch redundantly; only
            // the first writer's value is used.
            let count_fut = if self.use_pending_tag {
                self.provider.get_transaction_count(self.address).pending()
            } else {
                self.provider.get_transaction_count(self.address)
            };
            let fetched = RuntimeTimeout::run(&self.runtime, self.rpc_timeout, count_fut)
                .await
                .map_err(|_| {
                    warn!(
                        address = %self.address,
                        timeout = ?self.rpc_timeout,
                        "nonce fetch timed out",
                    );
                    TxManagerError::Rpc("nonce fetch timed out".into())
                })?
                .map_err(|_| {
                    // The raw transport error may embed credential-bearing
                    // RPC URLs, so neither log nor propagate it.
                    warn!(address = %self.address, "failed to fetch nonce from chain");
                    TxManagerError::Rpc("nonce fetch failed".into())
                })?;

            // Phase 3: re-acquire the lock and populate only if still
            // unset AND the generation has not changed. If reset()
            // was called mid-flight the generation will have been
            // bumped — discard the stale fetch and retry.
            let mut guard = Arc::clone(&self.inner).lock_owned().await;
            self.drain_pending_returns(&mut guard);

            if guard.generation != generation {
                drop(guard);
                debug!(attempt, "nonce cache reset during RPC fetch, retrying");
                continue;
            }

            let nonce = *guard.nonce.get_or_insert_with(|| {
                debug!(nonce = fetched, "nonce fetched from chain");
                fetched
            });

            // Prune returned nonces that the chain has already confirmed.
            // `split_off(fetched)` moves elements >= fetched into `kept`;
            // the original set retains elements < fetched (stale).
            let kept = guard.returned_nonces.split_off(&fetched);
            if !guard.returned_nonces.is_empty() {
                debug!(
                    pruned = guard.returned_nonces.len(),
                    chain_nonce = fetched,
                    "pruned stale returned nonces"
                );
            }
            guard.returned_nonces = kept;

            return Self::advance_nonce(guard, nonce);
        }

        warn!(attempts = Self::MAX_RETRY_ATTEMPTS, "nonce acquisition failed after max retries",);
        Err(TxManagerError::NonceAcquisitionFailed)
    }

    /// Advances the cached nonce by one and returns a [`NonceGuard`]
    /// holding the lock and the reserved value.
    ///
    /// Both the fast path (cache hit) and Phase 3 (after RPC fetch) use
    /// this single call-site for the `checked_add` overflow check,
    /// ensuring consistent behavior.
    fn advance_nonce(
        mut guard: OwnedMutexGuard<NonceState>,
        nonce: u64,
    ) -> Result<NonceGuard, TxManagerError> {
        // Priority: reissue a returned nonce before allocating a fresh one.
        // BTreeSet::pop_first gives the smallest gap, filling holes
        // left-to-right so the chain can make forward progress.
        //
        // `reserved_high_water` is NOT updated here because the two call
        // paths handle it differently:
        // • `reserve_nonce` path (`send_async`): the caller's
        //   `consume_reserved()` updates `reserved_high_water`, covering
        //   recycled nonces.
        // • `next_nonce` guard path (`send`): the mutex is held for the
        //   entire signing duration, so concurrent collision is impossible
        //   and `reserved_high_water` is irrelevant.
        //
        // Ensure the nonce is at least as high as the high-water mark set
        // by previous reserve_nonce() calls. After a reset(), the chain
        // may return a nonce below reserved values; skipping past them
        // prevents duplicate nonce assignment.
        let effective = nonce.max(guard.reserved_high_water);

        // A returned nonce at or above the cursor will be issued by the
        // cursor itself. Reissuing it from the set would not advance the
        // cursor, so the cursor would later hand out the same nonce again.
        // This happens after a reset() re-fetches a chain nonce equal to an
        // unpublished returned nonce.
        let duplicates = guard.returned_nonces.split_off(&effective);
        if !duplicates.is_empty() {
            debug!(
                dropped = duplicates.len(),
                cursor = effective,
                "dropped returned nonces at or above cursor"
            );
        }

        if let Some(returned) = guard.returned_nonces.pop_first() {
            debug!(nonce = returned, "reissuing returned nonce");
            return Ok(NonceGuard { guard: Some(guard), nonce: returned, recycled: true });
        }

        if effective != nonce {
            debug!(
                chain_nonce = nonce,
                high_water = guard.reserved_high_water,
                effective,
                "high-water mark advanced nonce past chain value",
            );
        }
        let next = effective.checked_add(1).ok_or(TxManagerError::NonceOverflow)?;
        guard.nonce = Some(next);
        debug!(nonce = effective, "nonce reserved");
        Ok(NonceGuard { guard: Some(guard), nonce: effective, recycled: false })
    }

    /// Reserves the next nonce and immediately releases the lock, returning
    /// the raw `u64` value.
    ///
    /// Unlike [`next_nonce`](Self::next_nonce), this method does **not** hold
    /// the mutex for the lifetime of a guard — it acquires, increments, and
    /// releases in a single call. This makes the reserved nonce irrevocable:
    /// there is no [`NonceGuard`] to roll back on failure.
    ///
    /// This is used by [`send_async`](crate::TxManager::send_async) to
    /// pre-assign nonces **before** `tokio::spawn`, guaranteeing that
    /// sequential `send_async()` calls receive monotonically increasing nonces
    /// regardless of task scheduling order.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`next_nonce`](Self::next_nonce).
    pub async fn reserve_nonce(&self) -> Result<u64, TxManagerError> {
        let guard = self.next_nonce().await?;
        guard.consume_reserved()
    }

    /// Clears the cached nonce, forcing a fresh chain fetch on the next
    /// call to [`next_nonce`](Self::next_nonce).
    ///
    /// # Caution
    ///
    /// Unless [`with_pending_tag`](Self::with_pending_tag) was set, the
    /// fresh fetch uses the `latest` block tag, so pending-but-unconfirmed
    /// transactions are not counted. Callers should avoid calling `reset()`
    /// while transactions are still in-flight, as the freshly fetched nonce
    /// may conflict with pending transactions in the mempool.
    pub async fn reset(&self) {
        let mut guard = self.inner.lock().await;
        self.drain_pending_returns(&mut guard);
        guard.nonce = None;
        // Wrapping add is intentional: a full u64 wrap-around (2^64 resets)
        // is infeasible, and wrapping avoids a panic on overflow.
        guard.generation = guard.generation.wrapping_add(1);
        // `returned_nonces` is intentionally NOT cleared — these nonces
        // were never published and must persist for reuse.
        trace!(address = %self.address, "nonce cache reset");
    }

    /// Returns a previously reserved nonce for reuse.
    ///
    /// Called when a `send_async` task fails before publishing, making the
    /// pre-reserved nonce available for reissue by the next
    /// [`next_nonce`](Self::next_nonce) or [`reserve_nonce`](Self::reserve_nonce)
    /// call.
    ///
    /// The returned nonce is stored in [`NonceState::returned_nonces`] and
    /// is not cleared by [`reset`](Self::reset), since it was never
    /// published to the network.
    pub async fn return_reserved_nonce(&self, nonce: u64) {
        let mut guard = self.inner.lock().await;
        self.drain_pending_returns(&mut guard);
        guard.returned_nonces.insert(nonce);
        debug!(nonce, "reserved nonce returned for reuse");
    }

    /// Creates an [`UnpublishedNonceGuard`] that synchronously queues an
    /// unpublished nonce for reuse if dropped before
    /// [`UnpublishedNonceGuard::disarm`] is called.
    pub fn guard_unpublished_nonce(
        &self,
        send_state: Arc<SendState>,
        nonce_override: Option<u64>,
    ) -> UnpublishedNonceGuard {
        UnpublishedNonceGuard {
            pending_returned: Arc::clone(&self.pending_returned),
            send_state,
            nonce_override,
            armed: true,
        }
    }

    /// Moves any nonces synchronously queued from drop paths into
    /// [`NonceState::returned_nonces`].
    fn drain_pending_returns(&self, state: &mut NonceState) {
        let mut pending = self.pending_returned.lock().unwrap_or_else(PoisonError::into_inner);
        if !pending.is_empty() {
            state.returned_nonces.append(&mut pending);
        }
    }
}

/// RAII guard holding a reserved nonce and the nonce mutex lock.
///
/// The lock is held for the duration of transaction signing to prevent
/// concurrent nonce conflicts. Drop the guard after successful signing
/// to release the lock, or call [`rollback`](Self::rollback) on failure
/// to restore the nonce for reuse.
#[derive(Debug)]
pub struct NonceGuard {
    guard: Option<OwnedMutexGuard<NonceState>>,
    nonce: u64,
    /// Whether this guard's nonce was recycled from
    /// [`NonceState::returned_nonces`]. Affects rollback behavior:
    /// recycled nonces are returned to the set rather than restoring the
    /// cache.
    recycled: bool,
}

impl NonceGuard {
    /// Returns the reserved nonce value.
    pub const fn nonce(&self) -> u64 {
        self.nonce
    }

    /// Consumes the reserved nonce and updates the high-water mark.
    ///
    /// Records `self.nonce + 1` as the high-water mark so that nonce
    /// allocation will never re-issue this nonce after a
    /// [`NonceManager::reset`]. The guard is consumed (dropped), releasing
    /// the mutex lock.
    ///
    /// # Errors
    ///
    /// Returns [`TxManagerError::NonceOverflow`] if the high-water mark
    /// computation would overflow `u64`.
    pub fn consume_reserved(mut self) -> Result<u64, TxManagerError> {
        let nonce = self.nonce;
        if let Some(mut guard) = self.guard.take() {
            let next = nonce.checked_add(1).ok_or(TxManagerError::NonceOverflow)?;
            guard.reserved_high_water = guard.reserved_high_water.max(next);
        }
        Ok(nonce)
    }

    /// Rolls back the nonce reservation, restoring the cached nonce to
    /// the value that was reserved.
    ///
    /// For recycled nonces (from [`NonceState::returned_nonces`]), the
    /// nonce is re-inserted into the returned set rather than restoring
    /// the cache, since the cache was never advanced for these nonces.
    ///
    /// This allows the next call to [`NonceManager::next_nonce`] to reuse
    /// the same nonce value. Consumes the guard, releasing the lock.
    pub fn rollback(mut self) {
        if let Some(mut guard) = self.guard.take() {
            if self.recycled {
                guard.returned_nonces.insert(self.nonce);
                debug!(nonce = self.nonce, "recycled nonce returned to reuse set");
            } else {
                guard.nonce = Some(self.nonce);
                debug!(nonce = self.nonce, "nonce rolled back");
            }
        }
    }

    /// Converts this guard into a [`NonceRollbackGuard`] that rolls back the
    /// reserved nonce if dropped before [`NonceRollbackGuard::commit`] is
    /// called.
    pub const fn rollback_on_drop(self) -> NonceRollbackGuard {
        NonceRollbackGuard { guard: Some(self) }
    }
}

impl Drop for NonceGuard {
    fn drop(&mut self) {
        if self.guard.is_some() {
            debug!(nonce = self.nonce, "nonce consumed");
        }
    }
}

/// RAII wrapper around [`NonceGuard`] that rolls back the reserved nonce on
/// drop unless explicitly committed via [`commit`](Self::commit).
///
/// Use [`NonceGuard::rollback_on_drop`] when holding a reserved nonce across an
/// `.await` point (such as asynchronous signing) so dropping the future
/// mid-flight restores the nonce synchronously without leaking a gap.
#[derive(Debug)]
pub struct NonceRollbackGuard {
    guard: Option<NonceGuard>,
}

impl NonceRollbackGuard {
    /// Returns the reserved nonce value.
    pub const fn nonce(&self) -> u64 {
        self.guard.as_ref().expect("NonceRollbackGuard is active until commit or drop").nonce()
    }

    /// Commits the reserved nonce, releasing the lock without rolling back.
    pub fn commit(mut self) {
        drop(self.guard.take());
    }

    /// Explicitly rolls back the reserved nonce, releasing the lock.
    pub fn rollback(mut self) {
        if let Some(guard) = self.guard.take() {
            guard.rollback();
        }
    }
}

impl Drop for NonceRollbackGuard {
    fn drop(&mut self) {
        if let Some(guard) = self.guard.take() {
            guard.rollback();
        }
    }
}

/// Synchronous drop guard that returns an unpublished transaction nonce to a
/// [`NonceManager`]'s reuse pool if a send future is dropped mid-flight.
///
/// Normal completion disarms the guard via [`disarm`](Self::disarm) after async
/// cleanup runs. On drop while armed, the guard inspects [`SendState`] and
/// queues the nonce for synchronous recycling only when the transaction is
/// known never to have reached the network
/// (`send_state.can_return_nonce()`).
#[derive(Debug)]
pub struct UnpublishedNonceGuard {
    pending_returned: Arc<StdMutex<BTreeSet<u64>>>,
    send_state: Arc<SendState>,
    nonce_override: Option<u64>,
    armed: bool,
}

impl UnpublishedNonceGuard {
    /// Disarms the guard so dropping it performs no nonce cleanup.
    pub const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for UnpublishedNonceGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Some(nonce) = self.nonce_override.or_else(|| self.send_state.assigned_nonce()) else {
            return;
        };
        if !self.send_state.can_return_nonce() {
            return;
        }
        self.pending_returned.lock().unwrap_or_else(PoisonError::into_inner).insert(nonce);
        debug!(nonce, "unpublished nonce queued for reuse on drop");
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::{Future, poll_fn},
        task::Poll,
    };

    use alloy_node_bindings::Anvil;
    use alloy_provider::RootProvider;

    use super::*;

    impl NonceManager<RootProvider> {
        /// Creates a [`NonceManager`] with the cache pre-seeded to `nonce`.
        ///
        /// Test-only: allows exercising edge-case nonce values (e.g.
        /// `u64::MAX`) without a real chain fetch.
        fn new_with_nonce(provider: RootProvider, address: Address, nonce: u64) -> Self {
            Self {
                inner: Arc::new(Mutex::new(NonceState {
                    nonce: Some(nonce),
                    ..Default::default()
                })),
                pending_returned: Arc::new(StdMutex::new(BTreeSet::new())),
                runtime: TokioRuntime::new(),
                provider,
                address,
                rpc_timeout: Duration::from_secs(10),
                use_pending_tag: false,
            }
        }
    }

    #[test]
    fn nonce_state_default_is_none_and_generation_zero() {
        let state = NonceState::default();
        assert_eq!(state.nonce, None);
        assert_eq!(state.generation, 0);
        assert_eq!(state.reserved_high_water, 0);
        assert!(state.returned_nonces.is_empty());
    }

    #[tokio::test]
    async fn next_nonce_returns_overflow_at_u64_max() {
        let anvil = Anvil::new().spawn();
        let url = anvil.endpoint_url();
        let provider = RootProvider::new_http(url);
        let address = anvil.addresses()[0];

        let manager = NonceManager::new_with_nonce(provider, address, u64::MAX);

        let err = manager.next_nonce().await.expect_err("should overflow");
        assert_eq!(err, TxManagerError::NonceOverflow);
    }

    #[tokio::test]
    async fn reset_stays_pending_while_nonce_guard_holds_mutex() {
        let anvil = Anvil::new().spawn();
        let url = anvil.endpoint_url();
        let provider = RootProvider::new_http(url);
        let address = anvil.addresses()[0];

        let manager = NonceManager::new_with_nonce(provider, address, 0);

        let guard = manager.next_nonce().await.expect("should reserve nonce");
        assert_eq!(guard.nonce(), 0);

        let mut reset = std::pin::pin!(manager.reset());
        let reset_is_pending =
            poll_fn(|cx| Poll::Ready(matches!(reset.as_mut().poll(cx), Poll::Pending))).await;
        assert!(reset_is_pending, "reset() must stay pending while a NonceGuard holds the mutex",);

        drop(guard);
        reset.await;

        let guard = manager.next_nonce().await.expect("should re-fetch after reset");
        assert_eq!(guard.nonce(), 0);
    }

    #[tokio::test]
    async fn unpublished_nonce_guard_does_not_recycle_after_nonce_too_low() {
        let provider = RootProvider::new_http("http://127.0.0.1:1".parse().expect("valid url"));
        let manager = NonceManager::new_with_nonce(provider, Address::ZERO, 0);

        // Reserve nonce 0 (advancing cached cursor to 1).
        let guard = manager.next_nonce().await.expect("should reserve nonce 0");
        assert_eq!(guard.nonce(), 0);
        drop(guard);

        // Control: dropping an armed guard without publish or NonceTooLow recycles nonce 0.
        let send_state = Arc::new(SendState::new(3).unwrap());
        send_state.record_assigned_nonce(0);
        let unpublished_guard = manager.guard_unpublished_nonce(Arc::clone(&send_state), None);
        drop(unpublished_guard);

        let recycled = manager.next_nonce().await.expect("should recycle nonce 0");
        assert_eq!(recycled.nonce(), 0);
        drop(recycled);

        // After a NonceTooLow rejection, dropping an armed guard must not recycle nonce 0.
        send_state.process_send_error(&TxManagerError::NonceTooLow);
        assert!(!send_state.can_return_nonce());
        let guarded_after_low = manager.guard_unpublished_nonce(Arc::clone(&send_state), None);
        drop(guarded_after_low);

        // Same check when the guard carries an explicit pre-reserved nonce override.
        let guarded_override = manager.guard_unpublished_nonce(Arc::clone(&send_state), Some(0));
        drop(guarded_override);

        let next = manager.next_nonce().await.expect("should allocate next fresh nonce");
        assert_eq!(
            next.nonce(),
            1,
            "NonceTooLow must prevent UnpublishedNonceGuard from recycling"
        );
    }
}
