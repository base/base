//! Nonce allocation and tracking.

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use alloy_primitives::Address;
use alloy_provider::Provider;
use base_runtime::{Runtime, RuntimeTimeout, TokioRuntime};
use tracing::{debug, trace, warn};

use crate::TxManagerError;

/// Internal state tracked by [`NonceManager`].
#[derive(Debug, Default)]
struct NonceState {
    /// Cached next fresh nonce, or `None` when uninitialized or reset.
    nonce: Option<u64>,
    /// Monotonically increasing counter bumped on every [`NonceManager::reset`].
    ///
    /// Uses [`u64::wrapping_add`] so the counter cannot panic.
    generation: u64,
    /// Highest `nonce + 1` ever reserved via [`NonceManager::reserve_nonce`].
    ///
    /// Preserved across [`NonceManager::reset`] so concurrent `send_async()`
    /// reservations are never reallocated by post-reset chain fetches.
    reserved_high_water: u64,
    /// Latest `get_transaction_count` observed on a cache-miss fetch.
    chain_nonce: u64,
    /// Unpublished nonces returned for reuse, reissued smallest-first.
    returned_nonces: BTreeSet<u64>,
    /// Live unpublished [`NonceLease`] nonces.
    ///
    /// Preserved across [`NonceManager::reset`] because resetting the cache
    /// cannot cancel an in-flight caller holding a live lease. `allocate` skips
    /// nonces present in this set so no two live leases can ever share a nonce.
    unpublished: BTreeSet<u64>,
    /// Nonces committed after a [`NonceManager::reset`] (or ahead of a lowered
    /// post-reorg cache) that the cached sequence has not yet passed.
    ///
    /// Prevents a post-reset `latest` fetch from reallocating a live lease that
    /// finished publishing after `reset()` ran. Cleared on the next `reset()`
    /// and drained automatically as allocations advance past each entry.
    committed_ahead: BTreeSet<u64>,
}

impl NonceState {
    /// Maximum number of nonces behind `chain_nonce` retained in
    /// `returned_nonces` for reorg or pending-tx eviction recovery.
    ///
    /// Keeps `returned_nonces` bounded in long-lived daemons while preserving
    /// recovery across realistic reorg depths and mempool evictions.
    const RETURNED_NONCE_REORG_WINDOW: u64 = 1024;

    /// Lowest nonce retained in `returned_nonces` relative to `chain_nonce`.
    const fn retention_floor(&self) -> u64 {
        self.chain_nonce.saturating_sub(Self::RETURNED_NONCE_REORG_WINDOW)
    }

    /// Allocates the next nonce (reissuing the smallest returned gap first)
    /// and records an unpublished lease for it.
    fn allocate(&mut self, cached: u64, reserve: bool) -> Result<u64, TxManagerError> {
        let effective = cached.max(self.reserved_high_water);

        // Drop returned nonces covered by the fresh sequence starting at `effective`
        // and stale entries further behind `chain_nonce` than the reorg window.
        let floor = self.retention_floor();
        if self.returned_nonces.first().is_some_and(|&n| n < floor) {
            self.returned_nonces = self.returned_nonces.split_off(&floor);
        }
        if self.returned_nonces.last().is_some_and(|&n| n >= effective) {
            self.returned_nonces.split_off(&effective);
        }
        if self.committed_ahead.first().is_some_and(|&n| n < effective) {
            self.committed_ahead = self.committed_ahead.split_off(&effective);
        }

        let returned = (self.chain_nonce < effective)
            .then(|| self.returned_nonces.range(self.chain_nonce..effective).next().copied())
            .flatten();

        let (allocated, next) = if let Some(returned) = returned {
            self.returned_nonces.remove(&returned);
            debug!(nonce = returned, "reissuing returned nonce");
            // `returned < effective <= u64::MAX`, so `returned + 1` cannot overflow.
            (returned, returned + 1)
        } else {
            if effective != cached {
                debug!(
                    chain_nonce = cached,
                    high_water = self.reserved_high_water,
                    effective,
                    "high-water mark advanced nonce past chain value",
                );
            }
            let mut candidate = effective;
            while self.unpublished.contains(&candidate) || self.committed_ahead.contains(&candidate)
            {
                candidate = candidate.checked_add(1).ok_or(TxManagerError::NonceOverflow)?;
            }
            let next = candidate.checked_add(1).ok_or(TxManagerError::NonceOverflow)?;
            if self.committed_ahead.first().is_some_and(|&n| n < next) {
                self.committed_ahead = self.committed_ahead.split_off(&next);
            }
            self.nonce = Some(next);
            debug!(nonce = candidate, "nonce reserved");
            (candidate, next)
        };

        if reserve {
            self.reserved_high_water = self.reserved_high_water.max(next);
        }

        let inserted = self.unpublished.insert(allocated);
        debug_assert!(inserted, "allocated nonce {allocated} already has a live unpublished lease");

        Ok(allocated)
    }

    /// Commits a live lease so it is no longer eligible to be returned.
    fn commit(&mut self, nonce: u64) {
        let removed = self.unpublished.remove(&nonce);
        debug_assert!(removed, "committed nonce {nonce} was not tracked as unpublished");
        if nonce >= self.reserved_high_water && self.nonce.is_none_or(|next| nonce >= next) {
            self.committed_ahead.insert(nonce);
        }
        debug!(nonce, "nonce committed");
    }

    /// Releases an unpublished lease back to the cache or reuse set.
    fn release(&mut self, nonce: u64) {
        let removed = self.unpublished.remove(&nonce);
        debug_assert!(removed, "released nonce {nonce} was not tracked as unpublished");

        if nonce.checked_add(1) == self.nonce
            && nonce >= self.reserved_high_water
            && nonce >= self.chain_nonce
        {
            self.nonce = Some(nonce);
            debug!(nonce, "nonce rolled back");
        } else if (nonce < self.reserved_high_water && nonce >= self.retention_floor())
            || self.nonce.is_some_and(|next| nonce >= self.chain_nonce && nonce < next)
        {
            self.returned_nonces.insert(nonce);
            debug!(nonce, "nonce returned for reuse");
        } else {
            debug!(nonce, "dropped uncached nonce");
        }
    }

    /// Clears the cached nonce, bumps the generation, and drops returned nonces
    /// at or above `reserved_high_water` while preserving live unpublished leases.
    fn reset(&mut self) {
        self.nonce = None;
        self.generation = self.generation.wrapping_add(1);
        let high_water = self.reserved_high_water;
        if self.returned_nonces.last().is_some_and(|&n| n >= high_water) {
            self.returned_nonces.split_off(&high_water);
        }
        self.committed_ahead.clear();
    }
}

/// Manages nonce allocation and tracking.
///
/// Lazily fetches the initial nonce from chain state via
/// [`Provider::get_transaction_count`] on first use (and after
/// [`reset`](Self::reset)), then increments locally without RPC calls.
///
/// The internal [`std::sync::Mutex`] is never held across `.await` points, so
/// [`NonceLease`] drops synchronously return unpublished nonces without
/// blocking concurrent allocations or RPC fetches.
#[derive(Debug, Clone)]
pub struct NonceManager<P, R = TokioRuntime> {
    inner: Arc<Mutex<NonceState>>,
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

    /// Locks the internal state, recovering from poison so `Drop` paths cannot
    /// double-panic.
    fn lock_state(&self) -> MutexGuard<'_, NonceState> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Allocates the next nonce and returns a [`NonceLease`].
    ///
    /// On the first call (or after [`reset`](Self::reset)), fetches the
    /// current transaction count from the provider without holding the lock.
    /// Subsequent calls increment locally without RPC calls.
    ///
    /// Call [`NonceLease::commit`] once the transaction is published or handed
    /// off; dropping the lease before committing returns the nonce
    /// synchronously for reuse without rewinding concurrent allocations.
    ///
    /// # Errors
    ///
    /// Returns [`TxManagerError::Rpc`] if the provider call fails,
    /// [`TxManagerError::NonceAcquisitionFailed`] if the nonce cache is
    /// repeatedly cleared by concurrent [`reset`](Self::reset) calls during
    /// acquisition, or [`TxManagerError::NonceOverflow`] if the nonce
    /// exceeds `u64::MAX`.
    pub async fn next_nonce(&self) -> Result<NonceLease, TxManagerError> {
        self.acquire(false).await
    }

    /// Reserves the next nonce for a background send and advances the
    /// high-water mark so concurrent [`reset`](Self::reset) calls cannot
    /// reallocate it.
    ///
    /// Used by [`send_async`](crate::TxManager::send_async) before spawning so
    /// sequential calls receive monotonically increasing nonces regardless of
    /// task scheduling order. Dropping the returned [`NonceLease`] before
    /// publication returns the nonce to the reuse pool, where it survives
    /// resets until the chain advances past it.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`next_nonce`](Self::next_nonce).
    pub async fn reserve_nonce(&self) -> Result<NonceLease, TxManagerError> {
        self.acquire(true).await
    }

    async fn acquire(&self, reserve: bool) -> Result<NonceLease, TxManagerError> {
        for attempt in 0..Self::MAX_RETRY_ATTEMPTS {
            let generation = {
                let mut state = self.lock_state();
                if let Some(cached) = state.nonce {
                    let nonce = state.allocate(cached, reserve)?;
                    return Ok(NonceLease { state: Some(Arc::clone(&self.inner)), nonce });
                }
                state.generation
            };

            // Fetch from chain without holding the lock so concurrent callers
            // are not blocked by the network round-trip.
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

            let mut state = self.lock_state();
            if state.generation != generation {
                drop(state);
                debug!(attempt, "nonce cache reset during RPC fetch, retrying");
                continue;
            }

            let cached = state.nonce.unwrap_or_else(|| {
                debug!(nonce = fetched, "nonce fetched from chain");
                state.nonce = Some(fetched);
                state.chain_nonce = fetched;
                fetched
            });
            let nonce = state.allocate(cached, reserve)?;
            return Ok(NonceLease { state: Some(Arc::clone(&self.inner)), nonce });
        }

        warn!(attempts = Self::MAX_RETRY_ATTEMPTS, "nonce acquisition failed after max retries");
        Err(TxManagerError::NonceAcquisitionFailed)
    }

    /// Clears the cached nonce, forcing a fresh chain fetch on the next
    /// allocation.
    ///
    /// Preserves the high-water mark from [`reserve_nonce`](Self::reserve_nonce),
    /// all live unpublished [`NonceLease`]s, and returned nonces strictly below
    /// the high-water mark, while clearing cached fresh nonces and returned
    /// nonces at or above the high-water mark for the next chain fetch.
    ///
    /// # Caution
    ///
    /// Unless [`with_pending_tag`](Self::with_pending_tag) was set, the fresh
    /// fetch uses the `latest` block tag, so pending-but-unconfirmed
    /// transactions are not counted. Avoid calling `reset()` while
    /// transactions are in flight unless they may have been evicted.
    pub fn reset(&self) {
        self.lock_state().reset();
        trace!(address = %self.address, "nonce cache reset");
    }
}

/// Move-only RAII lease on an allocated nonce.
///
/// Returned by [`NonceManager::next_nonce`] and
/// [`NonceManager::reserve_nonce`]. Call [`commit`](Self::commit) once the
/// nonce has been published (or handed off to an external caller); dropping the
/// lease without committing synchronously rolls back or returns the nonce for
/// reuse without rewinding concurrent allocations.
#[derive(Debug)]
#[must_use = "call commit() once the nonce is used; dropping returns it for reuse"]
pub struct NonceLease {
    state: Option<Arc<Mutex<NonceState>>>,
    nonce: u64,
}

impl NonceLease {
    /// Returns the leased nonce value.
    pub const fn nonce(&self) -> u64 {
        self.nonce
    }

    /// Commits the nonce so dropping no longer returns it, and returns the raw
    /// nonce value.
    pub fn commit(mut self) -> u64 {
        if let Some(state) = self.state.take() {
            state.lock().unwrap_or_else(PoisonError::into_inner).commit(self.nonce);
        }
        self.nonce
    }
}

impl Drop for NonceLease {
    fn drop(&mut self) {
        if let Some(state) = self.state.take() {
            state.lock().unwrap_or_else(PoisonError::into_inner).release(self.nonce);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, BTreeSet},
        sync::atomic::{AtomicU64, Ordering},
        task::{Context, Poll},
    };

    use alloy_json_rpc::{RequestPacket, ResponsePacket};
    use alloy_node_bindings::Anvil;
    use alloy_provider::{ProviderBuilder, RootProvider};
    use alloy_rpc_client::RpcClient;
    use alloy_transport::{TransportError, TransportFut, mock::Asserter};
    use proptest::prelude::*;
    use rstest::rstest;

    use super::*;

    impl NonceManager<RootProvider> {
        /// Creates a [`NonceManager`] with the cache pre-seeded to `nonce`.
        fn new_with_nonce(provider: RootProvider, address: Address, nonce: u64) -> Self {
            Self {
                inner: Arc::new(Mutex::new(NonceState {
                    nonce: Some(nonce),
                    ..Default::default()
                })),
                runtime: TokioRuntime::new(),
                provider,
                address,
                rpc_timeout: Duration::from_secs(10),
                use_pending_tag: false,
            }
        }
    }

    #[test]
    fn nonce_state_default_is_empty() {
        let state = NonceState::default();
        assert_eq!(state.nonce, None);
        assert_eq!(state.generation, 0);
        assert_eq!(state.reserved_high_water, 0);
        assert_eq!(state.chain_nonce, 0);
        assert!(state.returned_nonces.is_empty());
        assert!(state.unpublished.is_empty());
        assert!(state.committed_ahead.is_empty());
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
    async fn dropping_lease_rolls_back_fresh_and_recycled_nonces() {
        let asserter = Asserter::new();
        asserter.push_success(&0u64);
        let provider = ProviderBuilder::new().connect_mocked_client(asserter);
        let manager = NonceManager::new(provider, Address::ZERO, Duration::from_secs(10));

        // Dropping a fresh lease rolls the cache back cleanly.
        let l0 = manager.next_nonce().await.unwrap();
        assert_eq!(l0.nonce(), 0);
        drop(l0);

        let l0_again = manager.next_nonce().await.unwrap();
        assert_eq!(l0_again.nonce(), 0);
        l0_again.commit();

        // Reserve 1 and 2, drop 1 so it enters `returned_nonces`.
        let r1 = manager.reserve_nonce().await.unwrap();
        let r2 = manager.reserve_nonce().await.unwrap();
        assert_eq!((r1.nonce(), r2.nonce()), (1, 2));
        drop(r1);

        // Dropping a recycled lease re-inserts it into `returned_nonces`.
        let recycled = manager.next_nonce().await.unwrap();
        assert_eq!(recycled.nonce(), 1);
        drop(recycled);

        let recycled_again = manager.next_nonce().await.unwrap();
        assert_eq!(recycled_again.nonce(), 1);
        recycled_again.commit();

        let next = manager.next_nonce().await.unwrap();
        assert_eq!(next.nonce(), 3);
        next.commit();
        r2.commit();
    }

    #[tokio::test]
    async fn dropping_lease_does_not_rewind_past_concurrent_allocations() {
        let asserter = Asserter::new();
        asserter.push_success(&0u64);
        let provider = ProviderBuilder::new().connect_mocked_client(asserter);
        let manager = NonceManager::new(provider, Address::ZERO, Duration::from_secs(10));

        let l0 = manager.next_nonce().await.unwrap();
        let l1 = manager.next_nonce().await.unwrap();
        assert_eq!((l0.nonce(), l1.nonce()), (0, 1));

        // Dropping l0 returns 0 without rewinding past l1.
        drop(l0);

        let recovered = manager.next_nonce().await.unwrap();
        assert_eq!(recovered.nonce(), 0);
        recovered.commit();

        let l2 = manager.next_nonce().await.unwrap();
        assert_eq!(l2.nonce(), 2);
        l2.commit();
        l1.commit();
    }

    /// `reset()` while a `next_nonce()` lease is still live must not hand its
    /// nonce to a post-reset caller; if the pre-reset lease commits there is no
    /// collision, and if it later drops its nonce is recovered without a gap.
    #[rstest]
    #[case::pre_reset_lease_commits(true)]
    #[case::pre_reset_lease_drops(false)]
    #[tokio::test]
    async fn reset_preserves_live_unpublished_lease_above_high_water(#[case] commit_live: bool) {
        let asserter = Asserter::new();
        asserter.push_success(&0u64);
        asserter.push_success(&0u64);
        let provider = ProviderBuilder::new().connect_mocked_client(asserter.clone());
        let manager = NonceManager::new(provider, Address::ZERO, Duration::from_secs(10));

        let live = manager.next_nonce().await.unwrap();
        assert_eq!(live.nonce(), 0);

        manager.reset();

        let fresh = manager.next_nonce().await.unwrap();
        assert_eq!(fresh.nonce(), 1, "post-reset allocation must skip live unpublished nonce 0");
        fresh.commit();

        if commit_live {
            assert_eq!(live.commit(), 0);
        } else {
            drop(live);
            let recovered = manager.next_nonce().await.unwrap();
            assert_eq!(recovered.nonce(), 0, "dropping pre-reset lease must recover nonce 0");
            recovered.commit();
        }
        let next = manager.next_nonce().await.unwrap();
        assert_eq!(next.nonce(), 2);
        next.commit();
        assert!(asserter.read_q().is_empty());
    }

    /// If a live pre-reset lease finishes publishing and commits *after*
    /// `reset()` but before the next chain fetch, the post-reset fetch (which
    /// uses `latest` by default and has not seen the new mempool tx yet) must
    /// still skip that committed nonce.
    #[tokio::test]
    async fn commit_after_reset_before_fetch_is_not_reallocated() {
        let asserter = Asserter::new();
        asserter.push_success(&0u64);
        asserter.push_success(&0u64);
        let provider = ProviderBuilder::new().connect_mocked_client(asserter.clone());
        let manager = NonceManager::new(provider, Address::ZERO, Duration::from_secs(10));

        let l0 = manager.next_nonce().await.unwrap();
        let l1 = manager.next_nonce().await.unwrap();
        assert_eq!((l0.nonce(), l1.nonce()), (0, 1));

        // Reset while both leases are still live; l1 then finishes publishing
        // before the post-reset fetch observes it on chain.
        manager.reset();
        assert_eq!(l1.commit(), 1);

        // Post-reset allocation must skip live l0 (0) and newly committed l1 (1).
        assert_eq!(manager.next_nonce().await.unwrap().commit(), 2);

        drop(l0);
        assert_eq!(manager.next_nonce().await.unwrap().commit(), 0);
        assert_eq!(manager.next_nonce().await.unwrap().commit(), 3);
        assert!(asserter.read_q().is_empty());
    }

    /// When a reorg lowers `chain_nonce` below a live unpublished lease,
    /// post-reset allocations must fill the lower nonces and skip only the
    /// live lease rather than jumping past it.
    #[tokio::test]
    async fn reset_after_reorg_skips_only_live_unpublished_lease() {
        let asserter = Asserter::new();
        asserter.push_success(&3u64);
        asserter.push_success(&1u64);
        let provider = ProviderBuilder::new().connect_mocked_client(asserter.clone());
        let manager = NonceManager::new(provider, Address::ZERO, Duration::from_secs(10));

        let live_3 = manager.next_nonce().await.unwrap();
        assert_eq!(live_3.nonce(), 3);

        manager.reset();

        assert_eq!(manager.next_nonce().await.unwrap().commit(), 1);
        assert_eq!(manager.next_nonce().await.unwrap().commit(), 2);
        assert_eq!(manager.next_nonce().await.unwrap().commit(), 4);

        drop(live_3);
        assert_eq!(manager.next_nonce().await.unwrap().commit(), 3);
        assert_eq!(manager.next_nonce().await.unwrap().commit(), 5);
        assert!(asserter.read_q().is_empty());
    }

    #[tokio::test]
    async fn late_drop_below_high_water_survives_reset() {
        let asserter = Asserter::new();
        asserter.push_success(&0u64);
        asserter.push_success(&0u64);
        let provider = ProviderBuilder::new().connect_mocked_client(asserter);
        let manager = NonceManager::new(provider, Address::ZERO, Duration::from_secs(10));

        let l0 = manager.next_nonce().await.unwrap();
        let r1 = manager.reserve_nonce().await.unwrap();
        assert_eq!((l0.nonce(), r1.nonce()), (0, 1));

        manager.reset();

        let l2 = manager.next_nonce().await.unwrap();
        assert_eq!(l2.nonce(), 2);
        l2.commit();

        // l0 is below reserved_high_water (2), so post-reset allocations could
        // not have reused it; dropping l0 recovers 0 cleanly.
        drop(l0);

        let recovered = manager.next_nonce().await.unwrap();
        assert_eq!(recovered.nonce(), 0);
        recovered.commit();

        let l3 = manager.next_nonce().await.unwrap();
        assert_eq!(l3.nonce(), 3);
        l3.commit();
        r1.commit();
    }

    #[tokio::test]
    async fn late_drop_below_chain_nonce_is_rejected_even_when_high_water_is_higher() {
        let asserter = Asserter::new();
        asserter.push_success(&0u64);
        asserter.push_success(&2u64);
        let provider = ProviderBuilder::new().connect_mocked_client(asserter.clone());
        let manager = NonceManager::new(provider, Address::ZERO, Duration::from_secs(10));

        let r0 = manager.reserve_nonce().await.unwrap();
        let r1 = manager.reserve_nonce().await.unwrap();
        let r2 = manager.reserve_nonce().await.unwrap();
        assert_eq!((r0.nonce(), r2.nonce()), (0, 2));
        r1.commit();

        manager.reset();

        let g3 = manager.next_nonce().await.unwrap();
        assert_eq!(g3.nonce(), 3);
        g3.commit();
        assert!(asserter.read_q().is_empty());

        drop(r0);
        drop(r2);

        let recovered = manager.next_nonce().await.unwrap();
        assert_eq!(
            recovered.nonce(),
            2,
            "unconfirmed nonce 2 must be recycled while confirmed nonce 0 is skipped",
        );
        recovered.commit();

        let next = manager.next_nonce().await.unwrap();
        assert_eq!(next.nonce(), 4, "confirmed nonce 0 must not be reissued");
        next.commit();
    }

    #[tokio::test]
    async fn drop_after_reorg_lowers_chain_nonce_is_recycled() {
        let asserter = Asserter::new();
        asserter.push_success(&2u64);
        asserter.push_success(&0u64);
        let provider = ProviderBuilder::new().connect_mocked_client(asserter.clone());
        let manager = NonceManager::new(provider, Address::ZERO, Duration::from_secs(10));

        let g2 = manager.next_nonce().await.unwrap();
        assert_eq!(g2.nonce(), 2);
        g2.commit();
        manager.reset();

        let g0 = manager.next_nonce().await.unwrap();
        assert_eq!(g0.nonce(), 0);
        assert!(asserter.read_q().is_empty());

        drop(g0);
        let recovered = manager.next_nonce().await.unwrap();
        assert_eq!(recovered.nonce(), 0, "post-reorg unpublished nonce 0 must be recycled");
        recovered.commit();

        let next = manager.next_nonce().await.unwrap();
        assert_eq!(next.nonce(), 1);
        next.commit();
    }

    #[rstest]
    #[case::after_reset(false)]
    #[case::before_reset(true)]
    #[tokio::test]
    async fn drop_around_reset_before_reorg_fetch_is_recycled(#[case] drop_before_reset: bool) {
        let asserter = Asserter::new();
        asserter.push_success(&0u64);
        asserter.push_success(&2u64);
        asserter.push_success(&1u64);
        let provider = ProviderBuilder::new().connect_mocked_client(asserter.clone());
        let manager = NonceManager::new(provider, Address::ZERO, Duration::from_secs(10));

        let r0 = manager.reserve_nonce().await.unwrap();
        let r1 = manager.reserve_nonce().await.unwrap();
        let r2 = manager.reserve_nonce().await.unwrap();
        assert_eq!(r1.nonce(), 1);
        r0.commit();
        r2.commit();
        manager.reset();

        let g3 = manager.next_nonce().await.unwrap();
        assert_eq!(g3.nonce(), 3);
        g3.commit();

        if drop_before_reset {
            drop(r1);
            manager.reset();
        } else {
            manager.reset();
            drop(r1);
        }

        let recovered = manager.next_nonce().await.unwrap();
        assert_eq!(
            recovered.nonce(),
            1,
            "lease released around reset must be checked against the fresh post-reset chain_nonce",
        );
        recovered.commit();
        assert!(asserter.read_q().is_empty());
    }

    /// Even when `chain_nonce` temporarily reaches `reserved_high_water` (e.g.
    /// from a pending tx under `with_pending_tag()` that is later evicted, or
    /// an external tx later reorged out), an unpublished lease below
    /// `reserved_high_water` must still be recovered once `chain_nonce` drops
    /// back below it — whether the lease drops before or after the reset, and
    /// even if another allocation runs while `chain_nonce` is elevated.
    #[rstest]
    #[case::drop_after_reorg_reset(false)]
    #[case::drop_before_reorg_with_intervening_allocation(true)]
    #[tokio::test]
    async fn lease_survives_temporary_chain_nonce_reaching_high_water_before_reorg(
        #[case] drop_before_reorg: bool,
    ) {
        let asserter = Asserter::new();
        asserter.push_success(&0u64); // initial fetch
        asserter.push_success(&1u64); // chain_nonce temporarily reaches hw (1)
        asserter.push_success(&0u64); // reorg / pending eviction drops chain_nonce back to 0
        let provider = ProviderBuilder::new().connect_mocked_client(asserter.clone());
        let manager = NonceManager::new(provider, Address::ZERO, Duration::from_secs(10));

        let r0 = manager.reserve_nonce().await.unwrap();
        assert_eq!(r0.nonce(), 0);
        manager.reset();

        let g1 = manager.next_nonce().await.unwrap();
        assert_eq!(g1.nonce(), 1);
        g1.commit();

        if drop_before_reorg {
            // Drop r0 while chain_nonce is still 1, then allocate again before the reorg.
            drop(r0);
            let g2 = manager.next_nonce().await.unwrap();
            assert_eq!(g2.nonce(), 2, "must not reissue 0 while chain_nonce is 1");
            g2.commit();
            manager.reset();
        } else {
            manager.reset();
            drop(r0);
        }

        let recovered = manager.next_nonce().await.unwrap();
        assert_eq!(
            recovered.nonce(),
            0,
            "unpublished lease below high_water must still recover after chain_nonce drops back",
        );
        recovered.commit();
        assert!(asserter.read_q().is_empty());
    }

    #[tokio::test]
    async fn returned_nonces_beyond_reorg_window_are_pruned() {
        let window = NonceState::RETURNED_NONCE_REORG_WINDOW;
        let asserter = Asserter::new();
        asserter.push_success(&0u64); // initial fetch
        asserter.push_success(&(window + 2)); // chain advances past window for nonce 0, keeps 2
        let provider = ProviderBuilder::new().connect_mocked_client(asserter.clone());
        let manager = NonceManager::new(provider, Address::ZERO, Duration::from_secs(10));

        let r0 = manager.reserve_nonce().await.unwrap();
        let r1 = manager.reserve_nonce().await.unwrap();
        let r2 = manager.reserve_nonce().await.unwrap();
        assert_eq!((r0.nonce(), r1.nonce(), r2.nonce()), (0, 1, 2));

        // Drop r0 before reset so it enters `returned_nonces`, keep r1 live for a late drop.
        drop(r0);
        drop(r2);
        manager.reset();

        let fresh = manager.next_nonce().await.unwrap();
        assert_eq!(fresh.nonce(), window + 2);
        fresh.commit();

        // Late drop of r1 is also outside the reorg window and must not be retained.
        drop(r1);

        let state = manager.lock_state();
        assert!(
            !state.returned_nonces.contains(&0) && !state.returned_nonces.contains(&1),
            "nonces beyond the reorg window must be pruned, got {:?}",
            state.returned_nonces,
        );
        assert!(
            state.returned_nonces.contains(&2),
            "nonce at the reorg window boundary must be retained, got {:?}",
            state.returned_nonces,
        );
        assert!(asserter.read_q().is_empty());
    }

    #[test]
    fn allocate_overflow_does_not_mutate_committed_ahead() {
        let mut state = NonceState::default();
        state.committed_ahead.insert(u64::MAX);

        let err = state.allocate(u64::MAX, false).expect_err("u64::MAX must overflow");
        assert_eq!(err, TxManagerError::NonceOverflow);
        assert!(
            state.committed_ahead.contains(&u64::MAX),
            "overflow error must leave committed_ahead intact",
        );
    }

    /// Minimal in-memory transport serving `eth_getTransactionCount` from an
    /// `AtomicU64` so proptest state-machine runs can advance or reorg chain
    /// nonces without spawning Anvil.
    #[derive(Debug, Clone)]
    struct ChainNonceTransport {
        chain_nonce: Arc<AtomicU64>,
    }

    impl tower::Service<RequestPacket> for ChainNonceTransport {
        type Response = ResponsePacket;
        type Error = TransportError;
        type Future = TransportFut<'static>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: RequestPacket) -> Self::Future {
            let count = self.chain_nonce.load(Ordering::SeqCst);
            let id = match request {
                RequestPacket::Single(req) => req.id().clone(),
                RequestPacket::Batch(_) => unreachable!("single RPC requests only"),
            };
            let raw = serde_json::value::RawValue::from_string(format!("\"0x{count:x}\""))
                .expect("valid hex quantity");
            let response = alloy_json_rpc::Response {
                id,
                payload: alloy_json_rpc::ResponsePayload::Success(raw),
            };
            Box::pin(async move { Ok(ResponsePacket::Single(response)) })
        }
    }

    #[derive(Debug, Clone, Copy)]
    enum NonceOp {
        SendAllocate,
        SendDropImmediately,
        ReserveAsync,
        Publish(usize),
        DropUnpublished(usize),
        Reset,
        MineSequential,
        /// Advances `chain_nonce` past an allocated nonce below `reserved_high_water`
        /// (e.g. a temporary pending tx under `with_pending_tag()` or an external tx
        /// that may later be reorged out).
        ExternalAdvance,
        ReorgBack(u64),
    }

    fn nonce_op_strategy() -> impl Strategy<Value = NonceOp> {
        prop_oneof![
            3 => Just(NonceOp::SendAllocate),
            2 => Just(NonceOp::SendDropImmediately),
            3 => Just(NonceOp::ReserveAsync),
            3 => (0usize..8).prop_map(NonceOp::Publish),
            3 => (0usize..8).prop_map(NonceOp::DropUnpublished),
            2 => Just(NonceOp::Reset),
            3 => Just(NonceOp::MineSequential),
            1 => Just(NonceOp::ExternalAdvance),
            1 => (1u64..=3).prop_map(NonceOp::ReorgBack),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        /// Verifies across arbitrary interleavings of `next_nonce`,
        /// `reserve_nonce`, `commit`, `Drop`, `reset`, sequential mining, and
        /// reorgs that:
        /// 1. No two active leases ever receive the same nonce (safety).
        /// 2. Dropping all remaining unpublished leases recovers every
        ///    unpublished nonce in the current epoch before reset and in
        ///    `chain_nonce..reserved_high_water` after reset without gaps or
        ///    duplicates (liveness).
        #[test]
        fn nonce_manager_state_machine_preserves_uniqueness_and_liveness(
            ops in prop::collection::vec(nonce_op_strategy(), 1..80),
        ) {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime");

            rt.block_on(async move {
                let chain_nonce = Arc::new(AtomicU64::new(0));
                let provider = RootProvider::new(RpcClient::new(
                    ChainNonceTransport { chain_nonce: Arc::clone(&chain_nonce) },
                    true,
                ));
                let manager = NonceManager::new(provider, Address::ZERO, Duration::from_secs(10));

                let mut reserved_high_water: u64 = 0;
                // Live unpublished leases keyed by nonce; `reset()` must never
                // allow a second lease for any nonce in this map.
                let mut live_unpublished: BTreeMap<u64, NonceLease> = BTreeMap::new();
                // Committed nonces that must not be reallocated in the current
                // epoch (pruned above `reserved_high_water` on `Reset`).
                let mut committed_active: BTreeSet<u64> = BTreeSet::new();
                let mut published: BTreeSet<u64> = BTreeSet::new();
                // First chain_nonce fetched in the current epoch (None until an
                // allocation runs after start or Reset) and highest allocated + 1.
                let mut epoch_base: Option<u64> = None;
                let mut epoch_max: u64 = 0;

                for op in ops {
                    match op {
                        NonceOp::SendAllocate => {
                            let base = *epoch_base
                                .get_or_insert_with(|| chain_nonce.load(Ordering::SeqCst));
                            let lease = manager.next_nonce().await.unwrap();
                            let n = lease.nonce();
                            epoch_max = epoch_max.max(n + 1).max(base);
                            assert!(
                                !live_unpublished.contains_key(&n),
                                "duplicate live unpublished lease for nonce {n}",
                            );
                            assert!(
                                !committed_active.contains(&n),
                                "reallocated active committed nonce {n}",
                            );
                            live_unpublished.insert(n, lease);
                        }
                        NonceOp::SendDropImmediately => {
                            let base = *epoch_base
                                .get_or_insert_with(|| chain_nonce.load(Ordering::SeqCst));
                            let lease = manager.next_nonce().await.unwrap();
                            let n = lease.nonce();
                            epoch_max = epoch_max.max(n + 1).max(base);
                            assert!(
                                !live_unpublished.contains_key(&n),
                                "duplicate live unpublished lease on dropped nonce {n}",
                            );
                            assert!(
                                !committed_active.contains(&n),
                                "reallocated active committed nonce on drop {n}",
                            );
                            drop(lease);
                        }
                        NonceOp::ReserveAsync => {
                            let base = *epoch_base
                                .get_or_insert_with(|| chain_nonce.load(Ordering::SeqCst));
                            let lease = manager.reserve_nonce().await.unwrap();
                            let n = lease.nonce();
                            epoch_max = epoch_max.max(n + 1).max(base);
                            assert!(
                                !live_unpublished.contains_key(&n),
                                "duplicate live unpublished lease for reserved nonce {n}",
                            );
                            assert!(
                                !committed_active.contains(&n),
                                "reallocated active committed nonce for reserve {n}",
                            );
                            reserved_high_water = reserved_high_water.max(n + 1);
                            live_unpublished.insert(n, lease);
                        }
                        NonceOp::Publish(idx) => {
                            if !live_unpublished.is_empty() {
                                let i = idx % live_unpublished.len();
                                let n = *live_unpublished.keys().nth(i).unwrap();
                                let lease = live_unpublished.remove(&n).unwrap();
                                let committed = lease.commit();
                                assert_eq!(committed, n);
                                assert!(
                                    committed_active.insert(committed),
                                    "duplicate publish for active nonce {committed}",
                                );
                                published.insert(committed);
                            }
                        }
                        NonceOp::DropUnpublished(idx) => {
                            if !live_unpublished.is_empty() {
                                let i = idx % live_unpublished.len();
                                let n = *live_unpublished.keys().nth(i).unwrap();
                                let lease = live_unpublished.remove(&n).unwrap();
                                drop(lease);
                            }
                        }
                        NonceOp::Reset => {
                            manager.reset();
                            epoch_base = None;
                            epoch_max = 0;
                            // Reset may only surrender already-committed nonces at or
                            // above `reserved_high_water`; live unpublished leases stay
                            // exclusively owned until committed or dropped.
                            committed_active.retain(|&n| n < reserved_high_water);
                        }
                        NonceOp::MineSequential => {
                            let cur = chain_nonce.load(Ordering::SeqCst);
                            if published.contains(&cur) {
                                chain_nonce.store(cur + 1, Ordering::SeqCst);
                            }
                        }
                        NonceOp::ExternalAdvance => {
                            let cur = chain_nonce.load(Ordering::SeqCst);
                            if cur < reserved_high_water {
                                chain_nonce.store(cur + 1, Ordering::SeqCst);
                            }
                        }
                        NonceOp::ReorgBack(delta) => {
                            let cur = chain_nonce.load(Ordering::SeqCst);
                            chain_nonce.store(cur.saturating_sub(delta), Ordering::SeqCst);
                        }
                    }
                }

                live_unpublished.clear();

                // Verify pre-reset liveness across the current epoch (including
                // nonces above `reserved_high_water`) without committing the
                // temporary drain leases.
                if let Some(base) = epoch_base {
                    let target_end = epoch_max.max(reserved_high_water);
                    let mut expected_epoch: BTreeSet<u64> = (base..target_end)
                        .filter(|&n| {
                            if n < reserved_high_water {
                                !published.contains(&n)
                            } else {
                                !committed_active.contains(&n)
                            }
                        })
                        .collect();
                    let mut pre_drained = BTreeSet::new();
                    let mut held = Vec::new();
                    let pre_limit = target_end.saturating_sub(base).saturating_add(32);
                    for _ in 0..pre_limit {
                        if expected_epoch.is_empty() {
                            break;
                        }
                        let lease = manager.next_nonce().await.unwrap();
                        let n = lease.nonce();
                        assert!(pre_drained.insert(n), "pre-reset drain reissued duplicate {n}");
                        assert!(
                            !committed_active.contains(&n),
                            "pre-reset drain reissued active committed nonce {n}",
                        );
                        expected_epoch.remove(&n);
                        held.push(lease);
                    }
                    assert!(
                        expected_epoch.is_empty(),
                        "pre-reset nonce gap in {base}..{target_end}: {expected_epoch:?}",
                    );
                    drop(held);
                }

                // Reset once so the manager observes the latest `chain_nonce`
                // (e.g. after a reorg).
                manager.reset();
                committed_active.retain(|&n| n < reserved_high_water);

                let cur_chain = chain_nonce.load(Ordering::SeqCst);
                let mut expected_below_hw: BTreeSet<u64> = (cur_chain..reserved_high_water)
                    .filter(|n| !published.contains(n))
                    .collect();

                let mut drained = BTreeSet::new();
                let limit = reserved_high_water.saturating_add(32);
                for _ in 0..limit {
                    let n = manager.next_nonce().await.unwrap().commit();
                    assert!(drained.insert(n), "drain reissued duplicate nonce {n}");
                    assert!(
                        !committed_active.contains(&n),
                        "drain reissued active published nonce {n}",
                    );
                    expected_below_hw.remove(&n);
                    if n >= reserved_high_water.max(cur_chain) && expected_below_hw.is_empty() {
                        break;
                    }
                }

                assert!(
                    expected_below_hw.is_empty(),
                    "permanent nonce gap below reserved_high_water={reserved_high_water} \
                     (chain_nonce={cur_chain}): {expected_below_hw:?}",
                );
            });
        }
    }
}
