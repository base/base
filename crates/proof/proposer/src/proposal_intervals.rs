//! Per-game resolution of the proposal checkpoint intervals.
//!
//! The `AggregateVerifier` switches to a shorter cadence at the Denim
//! activation block, so `BLOCK_INTERVAL` / `INTERMEDIATE_BLOCK_INTERVAL` are a
//! function of the block a game's range starts at, not process-wide constants.
//! Every consumer resolves them from the starting block of the game it is
//! about to create, reconstruct, or look up.

use std::{
    collections::BTreeMap,
    num::NonZeroU64,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use alloy_primitives::Address;
use base_proof_contracts::{
    AggregateVerifierClient, ContractError, DisputeGameFactoryClient, game_lookup_blocks,
};
use tokio::time::Instant;

use crate::{error::ProposerError, proof_target::ProofTarget};

/// The checkpoint intervals a game starting at a given block is created with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Intervals {
    /// Number of L2 blocks covered by one proposal.
    pub block_interval: NonZeroU64,
    /// Number of L2 blocks between intermediate output root checkpoints.
    pub intermediate_block_interval: NonZeroU64,
}

impl Intervals {
    /// Computes the intermediate checkpoint block numbers for a game starting
    /// at `starting_block_number`, including the target block.
    pub fn intermediate_block_numbers(
        &self,
        starting_block_number: u64,
    ) -> Result<Vec<u64>, ProposerError> {
        game_lookup_blocks(
            starting_block_number,
            self.block_interval.get(),
            self.intermediate_block_interval.get(),
        )
        .map_err(|e| ProposerError::Config(e.to_string()))
    }
}

/// Resolves [`Intervals`] from the onchain `AggregateVerifier`.
///
/// Caches `DisputeGameFactory.gameImpls(game_type)` for a short TTL (30 seconds by
/// default) so governance `setImplementation` upgrades propagate without restarting,
/// and caches `(impl_address, starting_block) -> Intervals` in a bounded FIFO cache
/// (up to 1024 entries) because `intervalsForStartingBlock` is pure for an immutable
/// implementation address. Zero addresses, zero intervals, and RPC errors are never
/// cached.
pub struct IntervalResolver {
    verifier_client: Arc<dyn AggregateVerifierClient>,
    factory_client: Arc<dyn DisputeGameFactoryClient>,
    game_type: u32,
    impl_cache_ttl: Duration,
    impl_cache: Mutex<Option<(Address, Instant)>>,
    intervals_cache: Mutex<BTreeMap<(Address, u64), (Intervals, u64)>>,
    next_interval_seq: AtomicU64,
}

impl std::fmt::Debug for IntervalResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IntervalResolver")
            .field("game_type", &self.game_type)
            .field("impl_cache_ttl", &self.impl_cache_ttl)
            .finish_non_exhaustive()
    }
}

impl IntervalResolver {
    /// Default TTL for caching `DisputeGameFactory.gameImpls(game_type)`.
    pub const DEFAULT_IMPL_CACHE_TTL: Duration = Duration::from_secs(30);

    /// Maximum number of `(impl_address, starting_block)` interval entries retained.
    pub const MAX_CACHED_INTERVALS: usize = 1024;

    /// Creates an interval resolver for `game_type` using [`Self::DEFAULT_IMPL_CACHE_TTL`].
    pub const fn new(
        verifier_client: Arc<dyn AggregateVerifierClient>,
        factory_client: Arc<dyn DisputeGameFactoryClient>,
        game_type: u32,
    ) -> Self {
        Self::with_impl_cache_ttl(
            verifier_client,
            factory_client,
            game_type,
            Self::DEFAULT_IMPL_CACHE_TTL,
        )
    }

    /// Creates an interval resolver for `game_type` with a custom `gameImpls` cache TTL.
    ///
    /// Passing [`Duration::ZERO`] disables `gameImpls` caching so every lookup queries
    /// the factory directly.
    pub const fn with_impl_cache_ttl(
        verifier_client: Arc<dyn AggregateVerifierClient>,
        factory_client: Arc<dyn DisputeGameFactoryClient>,
        game_type: u32,
        impl_cache_ttl: Duration,
    ) -> Self {
        Self {
            verifier_client,
            factory_client,
            game_type,
            impl_cache_ttl,
            impl_cache: Mutex::new(None),
            intervals_cache: Mutex::new(BTreeMap::new()),
            next_interval_seq: AtomicU64::new(0),
        }
    }

    async fn resolve_impl_address(&self) -> Result<Address, ContractError> {
        if !self.impl_cache_ttl.is_zero() {
            let now = Instant::now();
            let guard = self.impl_cache.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((address, cached_at)) = *guard
                && now.saturating_duration_since(cached_at) < self.impl_cache_ttl
            {
                return Ok(address);
            }
        }

        let fetched_at = Instant::now();
        let impl_address = self.factory_client.game_impls(self.game_type).await?;
        if impl_address.is_zero() {
            return Err(ContractError::validation(format!(
                "no AggregateVerifier implementation registered for game type {}",
                self.game_type
            )));
        }

        if !self.impl_cache_ttl.is_zero() {
            let mut guard = self.impl_cache.lock().unwrap_or_else(PoisonError::into_inner);
            if guard.is_none_or(|(_, cached_at)| fetched_at >= cached_at) {
                *guard = Some((impl_address, fetched_at));
            }
        }

        Ok(impl_address)
    }

    fn cache_intervals(&self, key: (Address, u64), intervals: Intervals) {
        let mut cache = self.intervals_cache.lock().unwrap_or_else(PoisonError::into_inner);
        if cache.contains_key(&key) {
            return;
        }
        if cache.len() >= Self::MAX_CACHED_INTERVALS
            && let Some(&oldest_key) =
                cache.iter().min_by_key(|&(_, &(_, seq))| seq).map(|(k, _)| k)
        {
            cache.remove(&oldest_key);
        }
        let seq = self.next_interval_seq.fetch_add(1, Ordering::Relaxed);
        cache.insert(key, (intervals, seq));
    }

    /// Returns the intervals the verifier applies to a game whose range starts
    /// at `starting_block`.
    ///
    /// Reuses the cached `gameImpls` implementation address while its TTL is fresh
    /// and returns any cached [`Intervals`] for `(impl_address, starting_block)`.
    pub async fn for_starting_block(
        &self,
        starting_block: u64,
    ) -> Result<Intervals, ProposerError> {
        let impl_address = self.resolve_impl_address().await.map_err(|e| {
            ProposerError::Contract(format!(
                "interval lookup for block {starting_block} failed: {e}"
            ))
        })?;

        let cache_key = (impl_address, starting_block);
        if let Some(&(intervals, _)) =
            self.intervals_cache.lock().unwrap_or_else(PoisonError::into_inner).get(&cache_key)
        {
            return Ok(intervals);
        }

        let (block_interval, intermediate_block_interval) = self
            .verifier_client
            .read_intervals_for_starting_block(impl_address, starting_block)
            .await
            .map_err(|e| {
                ProposerError::Contract(format!(
                    "interval lookup for block {starting_block} failed: {e}"
                ))
            })?;
        let block_interval = NonZeroU64::new(block_interval).ok_or_else(|| {
            ProposerError::Contract(format!("block interval for block {starting_block} is zero"))
        })?;
        let intermediate_block_interval =
            NonZeroU64::new(intermediate_block_interval).ok_or_else(|| {
                ProposerError::Contract(format!(
                    "intermediate block interval for block {starting_block} is zero"
                ))
            })?;

        let intervals = Intervals { block_interval, intermediate_block_interval };
        self.cache_intervals(cache_key, intervals);

        Ok(intervals)
    }

    /// Returns the proposal that follows a game chain ending at `current_block`, or `None`
    /// when its target block would be past `finalized_head`.
    pub async fn next_target(
        &self,
        current_block: u64,
        finalized_head: u64,
    ) -> Result<Option<ProofTarget>, ProposerError> {
        let intervals = self.for_starting_block(current_block).await?;
        Ok(current_block
            .checked_add(intervals.block_interval.get())
            .filter(|block| *block <= finalized_head)
            .map(|block| ProofTarget { block, intervals }))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        num::NonZeroU64,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use alloy_primitives::{Address, B256, Bytes, U256};
    use async_trait::async_trait;
    use base_proof_contracts::{
        ContractError, DisputeGameFactoryClient, GameAtIndex, MockAggregateVerifierClient,
    };
    use mockall::Sequence;

    use super::{IntervalResolver, Intervals};
    use crate::{ProposerError, test_utils::test_fixed_interval_resolver};

    mockall::mock! {
        Factory {}

        #[async_trait]
        impl DisputeGameFactoryClient for Factory {
            async fn game_count(&self) -> Result<u64, ContractError>;
            async fn game_at_index(&self, index: u64) -> Result<GameAtIndex, ContractError>;
            async fn init_bonds(&self, game_type: u32) -> Result<U256, ContractError>;
            async fn game_impls(&self, game_type: u32) -> Result<Address, ContractError>;
            async fn games(
                &self,
                game_type: u32,
                root_claim: B256,
                extra_data: Bytes,
            ) -> Result<Address, ContractError>;
        }
    }

    fn intervals(block: u64, intermediate: u64) -> Intervals {
        Intervals {
            block_interval: NonZeroU64::new(block).unwrap(),
            intermediate_block_interval: NonZeroU64::new(intermediate).unwrap(),
        }
    }

    #[tokio::test]
    async fn next_target_stops_at_finalized_head() {
        let resolver = test_fixed_interval_resolver(100, 50);
        for (current_block, finalized_head, expected) in [
            (100, 300, Some(200)),
            (100, 200, Some(200)),
            (100, 199, None),
            (u64::MAX - 10, u64::MAX, None),
        ] {
            let target = resolver.next_target(current_block, finalized_head).await.unwrap();
            assert_eq!(
                target.map(|target| target.block),
                expected,
                "next_target({current_block}, {finalized_head})"
            );
        }
    }

    #[tokio::test]
    async fn zero_block_interval_is_rejected() {
        let result = test_fixed_interval_resolver(0, 50).next_target(100, 300).await;
        assert!(matches!(result, Err(ProposerError::Contract(_))));
    }

    #[tokio::test(start_paused = true)]
    async fn cache_hits_avoid_repeat_rpcs() {
        let impl_addr = Address::repeat_byte(0x11);
        let mut factory = MockFactory::new();
        factory.expect_game_impls().times(1).returning(move |_| Ok(impl_addr));

        let mut verifier = MockAggregateVerifierClient::new();
        verifier
            .expect_read_intervals_for_starting_block()
            .withf(move |addr, start| *addr == impl_addr && *start == 100)
            .times(1)
            .returning(|_, _| Ok((100, 50)));
        verifier
            .expect_read_intervals_for_starting_block()
            .withf(move |addr, start| *addr == impl_addr && *start == 200)
            .times(1)
            .returning(|_, _| Ok((20, 10)));

        let resolver = IntervalResolver::new(Arc::new(verifier), Arc::new(factory), 0);

        assert_eq!(resolver.for_starting_block(100).await.unwrap(), intervals(100, 50));
        assert_eq!(resolver.for_starting_block(100).await.unwrap(), intervals(100, 50));
        assert_eq!(resolver.for_starting_block(200).await.unwrap(), intervals(20, 10));
        assert_eq!(resolver.for_starting_block(200).await.unwrap(), intervals(20, 10));
    }

    #[tokio::test(start_paused = true)]
    async fn ttl_expiry_picks_up_changed_impl_address() {
        let impl_v1 = Address::repeat_byte(0x11);
        let impl_v2 = Address::repeat_byte(0x22);
        let mut seq = Sequence::new();

        let mut factory = MockFactory::new();
        factory.expect_game_impls().times(1).in_sequence(&mut seq).returning(move |_| Ok(impl_v1));
        factory.expect_game_impls().times(1).in_sequence(&mut seq).returning(move |_| Ok(impl_v2));

        let mut verifier = MockAggregateVerifierClient::new();
        verifier
            .expect_read_intervals_for_starting_block()
            .withf(move |addr, start| *addr == impl_v1 && *start == 100)
            .times(1)
            .returning(|_, _| Ok((100, 50)));
        verifier
            .expect_read_intervals_for_starting_block()
            .withf(move |addr, start| *addr == impl_v2 && *start == 100)
            .times(1)
            .returning(|_, _| Ok((20, 10)));

        let resolver = IntervalResolver::with_impl_cache_ttl(
            Arc::new(verifier),
            Arc::new(factory),
            0,
            Duration::from_secs(5),
        );

        assert_eq!(resolver.for_starting_block(100).await.unwrap(), intervals(100, 50));

        // Still fresh before the TTL boundary.
        tokio::time::advance(Duration::from_secs(4)).await;
        assert_eq!(resolver.for_starting_block(100).await.unwrap(), intervals(100, 50));

        // At the TTL boundary the resolver re-reads gameImpls and queries the new implementation.
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(resolver.for_starting_block(100).await.unwrap(), intervals(20, 10));

        // Repeat lookup on the upgraded implementation is served from cache.
        assert_eq!(resolver.for_starting_block(100).await.unwrap(), intervals(20, 10));
    }

    #[tokio::test(start_paused = true)]
    async fn zero_ttl_queries_factory_every_lookup() {
        let impl_v1 = Address::repeat_byte(0x11);
        let impl_v2 = Address::repeat_byte(0x22);
        let mut seq = Sequence::new();

        let mut factory = MockFactory::new();
        factory.expect_game_impls().times(2).in_sequence(&mut seq).returning(move |_| Ok(impl_v1));
        factory.expect_game_impls().times(1).in_sequence(&mut seq).returning(move |_| Ok(impl_v2));

        let mut verifier = MockAggregateVerifierClient::new();
        verifier
            .expect_read_intervals_for_starting_block()
            .withf(move |addr, start| *addr == impl_v1 && *start == 100)
            .times(1)
            .returning(|_, _| Ok((100, 50)));
        verifier
            .expect_read_intervals_for_starting_block()
            .withf(move |addr, start| *addr == impl_v2 && *start == 100)
            .times(1)
            .returning(|_, _| Ok((40, 20)));

        let resolver = IntervalResolver::with_impl_cache_ttl(
            Arc::new(verifier),
            Arc::new(factory),
            0,
            Duration::ZERO,
        );

        assert_eq!(resolver.for_starting_block(100).await.unwrap(), intervals(100, 50));
        // Second call re-reads gameImpls (still impl_v1) and hits the intervals cache.
        assert_eq!(resolver.for_starting_block(100).await.unwrap(), intervals(100, 50));
        // Third call observes impl_v2 and queries the new implementation.
        assert_eq!(resolver.for_starting_block(100).await.unwrap(), intervals(40, 20));
    }

    #[tokio::test(start_paused = true)]
    async fn intervals_cache_evicts_oldest_entries_at_capacity() {
        let impl_addr = Address::repeat_byte(0x11);
        let mut factory = MockFactory::new();
        factory.expect_game_impls().times(1).returning(move |_| Ok(impl_addr));

        let verifier_calls = Arc::new(AtomicUsize::new(0));
        let calls_counter = Arc::clone(&verifier_calls);
        let mut verifier = MockAggregateVerifierClient::new();
        verifier.expect_read_intervals_for_starting_block().returning(move |_, _| {
            calls_counter.fetch_add(1, Ordering::Relaxed);
            Ok((100, 50))
        });

        let resolver = IntervalResolver::new(Arc::new(verifier), Arc::new(factory), 0);
        let capacity = IntervalResolver::MAX_CACHED_INTERVALS as u64;

        for starting_block in 0..capacity {
            resolver.for_starting_block(starting_block).await.unwrap();
        }
        assert_eq!(verifier_calls.load(Ordering::Relaxed), IntervalResolver::MAX_CACHED_INTERVALS);

        // Oldest entry is still cached at exact capacity.
        resolver.for_starting_block(0).await.unwrap();
        assert_eq!(verifier_calls.load(Ordering::Relaxed), IntervalResolver::MAX_CACHED_INTERVALS);

        // Inserting one more entry evicts the oldest entry (block 0).
        resolver.for_starting_block(capacity).await.unwrap();
        assert_eq!(
            verifier_calls.load(Ordering::Relaxed),
            IntervalResolver::MAX_CACHED_INTERVALS + 1
        );

        // Entry 1 and the newest entry remain cached.
        resolver.for_starting_block(1).await.unwrap();
        resolver.for_starting_block(capacity).await.unwrap();
        assert_eq!(
            verifier_calls.load(Ordering::Relaxed),
            IntervalResolver::MAX_CACHED_INTERVALS + 1
        );

        // Block 0 was evicted and triggers a fresh RPC.
        resolver.for_starting_block(0).await.unwrap();
        assert_eq!(
            verifier_calls.load(Ordering::Relaxed),
            IntervalResolver::MAX_CACHED_INTERVALS + 2
        );
    }

    #[tokio::test(start_paused = true)]
    async fn errors_zero_impl_and_zero_intervals_are_not_cached() {
        let impl_addr = Address::repeat_byte(0x11);
        let mut factory_seq = Sequence::new();
        let mut factory = MockFactory::new();
        factory
            .expect_game_impls()
            .times(1)
            .in_sequence(&mut factory_seq)
            .returning(|_| Err(ContractError::validation("transient factory error")));
        factory
            .expect_game_impls()
            .times(1)
            .in_sequence(&mut factory_seq)
            .returning(|_| Ok(Address::ZERO));
        factory
            .expect_game_impls()
            .times(1)
            .in_sequence(&mut factory_seq)
            .returning(move |_| Ok(impl_addr));

        let mut verifier_seq = Sequence::new();
        let mut verifier = MockAggregateVerifierClient::new();
        verifier
            .expect_read_intervals_for_starting_block()
            .times(1)
            .in_sequence(&mut verifier_seq)
            .returning(|_, _| Err(ContractError::validation("transient verifier error")));
        verifier
            .expect_read_intervals_for_starting_block()
            .times(1)
            .in_sequence(&mut verifier_seq)
            .returning(|_, _| Ok((0, 50)));
        verifier
            .expect_read_intervals_for_starting_block()
            .times(1)
            .in_sequence(&mut verifier_seq)
            .returning(|_, _| Ok((100, 0)));
        verifier
            .expect_read_intervals_for_starting_block()
            .times(1)
            .in_sequence(&mut verifier_seq)
            .returning(|_, _| Ok((100, 50)));

        let resolver = IntervalResolver::new(Arc::new(verifier), Arc::new(factory), 0);

        // Factory RPC error is not cached.
        assert!(matches!(resolver.for_starting_block(100).await, Err(ProposerError::Contract(_))));
        // Address::ZERO is not cached.
        assert!(matches!(resolver.for_starting_block(100).await, Err(ProposerError::Contract(_))));
        // Verifier RPC error is not cached (impl_addr IS cached from this call onward).
        assert!(matches!(resolver.for_starting_block(100).await, Err(ProposerError::Contract(_))));
        // Zero block_interval is not cached.
        assert!(matches!(resolver.for_starting_block(100).await, Err(ProposerError::Contract(_))));
        // Zero intermediate_block_interval is not cached.
        assert!(matches!(resolver.for_starting_block(100).await, Err(ProposerError::Contract(_))));

        // First valid response succeeds and is cached.
        assert_eq!(resolver.for_starting_block(100).await.unwrap(), intervals(100, 50));
        assert_eq!(resolver.for_starting_block(100).await.unwrap(), intervals(100, 50));
    }

    #[tokio::test(start_paused = true)]
    async fn failed_refresh_after_ttl_expiry_does_not_serve_stale_impl() {
        let impl_v1 = Address::repeat_byte(0x11);
        let impl_v2 = Address::repeat_byte(0x22);
        let mut seq = Sequence::new();

        let mut factory = MockFactory::new();
        factory.expect_game_impls().times(1).in_sequence(&mut seq).returning(move |_| Ok(impl_v1));
        factory
            .expect_game_impls()
            .times(1)
            .in_sequence(&mut seq)
            .returning(|_| Err(ContractError::validation("transient refresh failure")));
        factory.expect_game_impls().times(1).in_sequence(&mut seq).returning(|_| Ok(Address::ZERO));
        factory.expect_game_impls().times(1).in_sequence(&mut seq).returning(move |_| Ok(impl_v2));

        let mut verifier = MockAggregateVerifierClient::new();
        verifier
            .expect_read_intervals_for_starting_block()
            .withf(move |addr, start| *addr == impl_v1 && *start == 100)
            .times(1)
            .returning(|_, _| Ok((100, 50)));
        verifier
            .expect_read_intervals_for_starting_block()
            .withf(move |addr, start| *addr == impl_v2 && *start == 100)
            .times(1)
            .returning(|_, _| Ok((20, 10)));

        let resolver = IntervalResolver::new(Arc::new(verifier), Arc::new(factory), 0);

        assert_eq!(resolver.for_starting_block(100).await.unwrap(), intervals(100, 50));

        // After the default 30s TTL expires, failed and zero refreshes must fail without
        // serving the stale impl_v1 or refreshing the TTL.
        tokio::time::advance(IntervalResolver::DEFAULT_IMPL_CACHE_TTL).await;
        assert!(matches!(resolver.for_starting_block(100).await, Err(ProposerError::Contract(_))));
        assert!(matches!(resolver.for_starting_block(100).await, Err(ProposerError::Contract(_))));

        // Subsequent recovery immediately picks up impl_v2.
        assert_eq!(resolver.for_starting_block(100).await.unwrap(), intervals(20, 10));
    }
}
