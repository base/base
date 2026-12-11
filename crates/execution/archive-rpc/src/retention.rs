//! Local node retention checkpoints for routing reads between the node and the archive.

use std::{
    num::NonZeroUsize,
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

use alloy_eips::{BlockId, BlockNumberOrTag};
use alloy_primitives::B256;
use lru::LruCache;
use reth_prune_types::PruneSegment;
use reth_storage_api::{BlockNumReader, PruneCheckpointReader};

/// Default capacity of [`NegativeTxCache`].
pub const NEGATIVE_TX_HASH_CAPACITY: NonZeroUsize = NonZeroUsize::new(4_096).expect("non-zero");

/// Default TTL of [`NegativeTxCache`].
pub const NEGATIVE_TX_HASH_TTL: Duration = Duration::from_secs(5);

/// History domain a state read requires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateDomain {
    /// Account history: balance, nonce, code.
    Account,
    /// Storage history: storage slots.
    Storage,
}

/// Local data a successful local answer depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnswerNeeds {
    /// Headers and bodies only: hashes-only blocks and transaction counts.
    Body,
    /// Bodies plus receipts and transaction lookup: anything carrying Base deposit fields.
    Deposits,
}

/// Routing decision for a transaction-hash read that returned `null` locally.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashMiss {
    /// Keep the node's answer without consulting the archive.
    Local,
    /// The node's lookup places the transaction in this block; serve that block's copy.
    Mined(u64),
    /// Resolve the hash through the archive's locator.
    Archive,
}

/// The node's earliest body and prune checkpoints.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LocalRetention {
    /// Earliest block whose body the node holds.
    pub earliest_body: u64,
    /// Highest block whose account history is pruned.
    pub account_history_pruned: Option<u64>,
    /// Highest block whose storage history is pruned.
    pub storage_history_pruned: Option<u64>,
    /// Highest block whose receipts are pruned.
    pub receipts_pruned: Option<u64>,
    /// Highest block whose transaction-hash lookup is pruned.
    pub tx_lookup_pruned: Option<u64>,
}

impl LocalRetention {
    /// Reads the node's earliest body and prune checkpoints. Failed reads default to unpruned,
    /// keeping the request local.
    pub fn read<P: BlockNumReader + PruneCheckpointReader>(provider: &P) -> Self {
        let pruned = |segment| {
            provider.get_prune_checkpoint(segment).ok().flatten().and_then(|c| c.block_number)
        };
        Self {
            earliest_body: provider.earliest_block_number().unwrap_or_default(),
            account_history_pruned: pruned(PruneSegment::AccountHistory),
            storage_history_pruned: pruned(PruneSegment::StorageHistory),
            receipts_pruned: pruned(PruneSegment::Receipts),
            tx_lookup_pruned: pruned(PruneSegment::TransactionLookup),
        }
    }

    /// Whether state at `block` can lie outside local retention. Head and forkchoice tags (or
    /// omitted `latest`) are always retained.
    pub const fn may_be_pruned(block: Option<BlockId>) -> bool {
        !matches!(
            block,
            None | Some(BlockId::Number(
                BlockNumberOrTag::Latest
                    | BlockNumberOrTag::Pending
                    | BlockNumberOrTag::Safe
                    | BlockNumberOrTag::Finalized
            ))
        )
    }

    /// Whether the node lacks `domain` history at `number`.
    pub fn state_pruned(&self, number: u64, domain: StateDomain) -> bool {
        let pruned = match domain {
            StateDomain::Account => self.account_history_pruned,
            StateDomain::Storage => self.storage_history_pruned,
        };
        pruned.is_some_and(|pruned| number <= pruned)
    }

    /// Whether a local answer of kind `needs` for block `number` may be incomplete.
    pub fn incomplete(&self, number: u64, needs: AnswerNeeds) -> bool {
        let covered = |pruned: Option<u64>| pruned.is_some_and(|pruned| number <= pruned);
        number < self.earliest_body
            || (needs == AnswerNeeds::Deposits
                && (covered(self.receipts_pruned) || covered(self.tx_lookup_pruned)))
    }

    /// Lowest block whose body and receipts are both retained locally.
    pub fn first_complete(&self) -> u64 {
        self.earliest_body.max(self.receipts_pruned.map_or(0, |pruned| pruned.saturating_add(1)))
    }

    /// Routes a transaction-hash read that returned `null` locally.
    pub const fn hash_miss(&self, pooled: bool, located: Option<u64>, indexed: bool) -> HashMiss {
        if pooled {
            return HashMiss::Local;
        }
        if let Some(number) = located {
            return HashMiss::Mined(number);
        }
        if self.tx_lookup_pruned.is_none() && !indexed {
            return HashMiss::Local;
        }
        HashMiss::Archive
    }
}

/// TTL cache for [`LocalRetention`] so high-volume RPCs avoid repeated provider transactions.
#[derive(Debug)]
pub struct RetentionCache {
    /// How long one read is reused.
    pub ttl: Duration,
    /// Last read and timestamp.
    pub cached: Mutex<Option<(Instant, LocalRetention)>>,
}

impl RetentionCache {
    /// Creates an empty cache with `ttl`.
    pub const fn new(ttl: Duration) -> Self {
        Self { ttl, cached: Mutex::new(None) }
    }

    /// Whether a visibly incomplete local answer for block `number` must be replaced from the
    /// archive. Complete answers never consult retention.
    pub fn replace_local(
        &self,
        visibly_incomplete: bool,
        number: u64,
        needs: AnswerNeeds,
        read: impl Fn() -> LocalRetention,
    ) -> bool {
        visibly_incomplete
            && (self.get(&read).incomplete(number, needs)
                || self.refresh(read).incomplete(number, needs))
    }

    /// Routes a transaction-hash read that returned `null` locally, refreshing retention before
    /// accepting [`HashMiss::Local`] when `lookup_pruning` is configured so the first
    /// `TransactionLookup` prune cannot hide behind a warm cache.
    ///
    /// Returns `(route, lookup_pruned)`.
    pub fn hash_miss(
        &self,
        pooled: bool,
        located: Option<u64>,
        indexed: bool,
        lookup_pruning: bool,
        read: impl Fn() -> LocalRetention,
    ) -> (HashMiss, bool) {
        let cached = self.get(&read);
        let route = cached.hash_miss(pooled, located, indexed);
        if route != HashMiss::Local {
            return (
                route,
                !pooled && located.is_none() && !indexed && cached.tx_lookup_pruned.is_some(),
            );
        }
        if lookup_pruning && !pooled && located.is_none() && !indexed {
            let fresh = self.refresh(read);
            if fresh.tx_lookup_pruned.is_some() {
                return (fresh.hash_miss(pooled, located, indexed), true);
            }
        }
        (HashMiss::Local, false)
    }

    /// Reads fresh retention immediately, bypassing the TTL, and updates the cache.
    pub fn refresh(&self, read: impl FnOnce() -> LocalRetention) -> LocalRetention {
        let retention = read();
        *self.cached.lock().unwrap_or_else(PoisonError::into_inner) =
            Some((Instant::now(), retention));
        retention
    }

    /// Returns cached retention if younger than [`Self::ttl`], else reads and caches fresh.
    pub fn get(&self, read: impl FnOnce() -> LocalRetention) -> LocalRetention {
        let mut cached = self.cached.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((at, retention)) = *cached
            && at.elapsed() < self.ttl
        {
            return retention;
        }
        let retention = read();
        *cached = Some((Instant::now(), retention));
        retention
    }
}

/// Bounded short-TTL negative cache of transaction hashes recently confirmed absent from the
/// archive. Collapses repeated polling for unmined or unknown hashes once local
/// `TransactionLookup` is pruned; newly mined transactions are found locally before this cache is
/// consulted.
#[derive(Debug)]
pub struct NegativeTxCache {
    /// Entry lifetime.
    pub ttl: Duration,
    /// Recently confirmed missing hashes with insertion timestamps.
    pub misses: Mutex<LruCache<B256, Instant>>,
}

impl NegativeTxCache {
    /// Creates a cache holding up to `capacity` hashes for `ttl`.
    pub fn new(capacity: NonZeroUsize, ttl: Duration) -> Self {
        Self { ttl, misses: Mutex::new(LruCache::new(capacity)) }
    }

    /// Returns `true` if `hash` was confirmed absent within [`Self::ttl`].
    pub fn contains(&self, hash: B256) -> bool {
        let mut misses = self.misses.lock().unwrap_or_else(PoisonError::into_inner);
        match misses.get(&hash).copied() {
            Some(at) if at.elapsed() < self.ttl => true,
            Some(_) => {
                misses.pop(&hash);
                false
            }
            None => false,
        }
    }

    /// Records that `hash` was authoritatively absent from the archive now.
    pub fn record(&self, hash: B256) {
        self.misses.lock().unwrap_or_else(PoisonError::into_inner).put(hash, Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[test]
    fn routing_boundaries_and_cache_refresh_behavior() {
        for tag in [
            BlockNumberOrTag::Latest,
            BlockNumberOrTag::Pending,
            BlockNumberOrTag::Safe,
            BlockNumberOrTag::Finalized,
        ] {
            assert!(!LocalRetention::may_be_pruned(Some(BlockId::Number(tag))));
        }
        assert!(!LocalRetention::may_be_pruned(None));
        assert!(LocalRetention::may_be_pruned(Some(BlockId::number(5))));
        assert!(LocalRetention::may_be_pruned(Some(BlockId::Number(BlockNumberOrTag::Earliest))));

        let retention = LocalRetention {
            earliest_body: 10,
            account_history_pruned: None,
            storage_history_pruned: Some(100),
            receipts_pruned: Some(40),
            tx_lookup_pruned: Some(30),
        };
        assert!(!retention.state_pruned(50, StateDomain::Account));
        assert!(retention.state_pruned(100, StateDomain::Storage));
        assert!(!retention.state_pruned(101, StateDomain::Storage));
        assert!(retention.incomplete(40, AnswerNeeds::Deposits));
        assert!(!retention.incomplete(40, AnswerNeeds::Body));
        assert!(retention.incomplete(9, AnswerNeeds::Body));
        assert_eq!(retention.first_complete(), 41);

        // Pooled hashes and unpruned non-indexed hashes never consult the archive.
        let unpruned_lookup = LocalRetention { earliest_body: 100, ..Default::default() };
        assert_eq!(retention.hash_miss(true, Some(5), true), HashMiss::Local);
        assert_eq!(unpruned_lookup.hash_miss(false, None, false), HashMiss::Local);
        assert_eq!(unpruned_lookup.hash_miss(false, None, true), HashMiss::Archive);
        assert_eq!(retention.hash_miss(false, Some(5), true), HashMiss::Mined(5));
        assert_eq!(retention.hash_miss(false, None, false), HashMiss::Archive);

        // Complete answers never read retention; visibly incomplete answers refresh on cache miss.
        let cache = RetentionCache::new(Duration::from_secs(60));
        let reads = Cell::new(0u64);
        let read = |receipts_pruned| {
            let reads = &reads;
            move || {
                reads.set(reads.get() + 1);
                LocalRetention { receipts_pruned, ..Default::default() }
            }
        };
        assert!(!cache.replace_local(false, 10, AnswerNeeds::Deposits, read(Some(100))));
        assert_eq!(reads.get(), 0);
        assert!(!cache.replace_local(true, 50, AnswerNeeds::Deposits, read(None)));
        assert_eq!(reads.get(), 2);
        assert!(cache.replace_local(true, 50, AnswerNeeds::Deposits, read(Some(60))));
        assert_eq!(reads.get(), 3);
        assert!(cache.replace_local(true, 40, AnswerNeeds::Deposits, read(Some(0))));
        assert_eq!(reads.get(), 3, "cached pruned boundary needs no fresh read");

        // Negative tx-hash cache bounds capacity and expires entries after TTL.
        let neg = NegativeTxCache::new(NonZeroUsize::new(2).unwrap(), Duration::from_secs(60));
        let (a, b, c) = (B256::repeat_byte(1), B256::repeat_byte(2), B256::repeat_byte(3));
        assert!(!neg.contains(a));
        neg.record(a);
        neg.record(b);
        assert!(neg.contains(a));
        neg.record(c);
        assert!(!neg.contains(b), "LRU evicts least recently used hash when full");
        assert!(neg.contains(a) && neg.contains(c));
        let expired = NegativeTxCache::new(NonZeroUsize::new(2).unwrap(), Duration::ZERO);
        expired.record(a);
        assert!(!expired.contains(a), "expired entry is evicted on lookup");
    }

    #[test]
    fn hash_miss_refreshes_stale_checkpoint_when_lookup_pruning_enabled() {
        let cache = RetentionCache::new(Duration::from_secs(60));
        let reads = Cell::new(0u64);
        let pruned = Cell::new(None);
        let read = || {
            reads.set(reads.get() + 1);
            LocalRetention { tx_lookup_pruned: pruned.get(), ..Default::default() }
        };

        // Prime cache while lookup is unpruned.
        assert_eq!(cache.get(read).tx_lookup_pruned, None);
        assert_eq!(reads.get(), 1);

        // Lookup pruner now advances past block 10 while cache is still warm.
        pruned.set(Some(10));

        // When lookup pruning is off, warm cache keeps HashMiss::Local without re-reading.
        assert_eq!(cache.hash_miss(false, None, false, false, read), (HashMiss::Local, false));
        assert_eq!(reads.get(), 1, "lookup_pruning=false must reuse warm cache");

        // When lookup pruning is on, hash_miss refreshes before accepting HashMiss::Local.
        assert_eq!(cache.hash_miss(false, None, false, true, read), (HashMiss::Archive, true));
        assert_eq!(reads.get(), 2, "lookup_pruning=true must refresh stale unpruned checkpoint");

        // Once cached as pruned, subsequent misses hit the warm cache with zero extra reads.
        assert_eq!(cache.hash_miss(false, None, false, true, read), (HashMiss::Archive, true));
        assert_eq!(reads.get(), 2, "cached pruned checkpoint needs no extra read");
    }
}
