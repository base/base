//! Historical account, storage, and bytecode resolution (`0x03`, `0x14`, `0x15`) and
//! changeset prefetch windows.
//!
//! Resolves state at block `B` by finding the first change in `(B, H]` via `0x03` state-history
//! postings (or the execution prefetch window) and returning its pre-change value, falling back
//! to local node state at archive head `H` when unchanged in `(B, H]` (T2/T4).

use std::sync::{Arc, PoisonError};

use alloy_consensus::constants::KECCAK_EMPTY;
use alloy_primitives::{Address, B256, Bytes as AlloyBytes, U256};
use bytes::Bytes;
use exoware_sdk::RangeMode;
use tracing::debug;

use super::{ArchiveReader, ArchiveRequest};
use crate::{
    AccountChange, AccountInfo, ArchiveDomain, ArchiveError, ArchiveKey, ArchiveMetrics,
    ArchiveStore, CacheEntry, CacheKey, ChangeRow, ChangesetWindow, ExecutionState, ExowareMetrics,
    Family, KeyPostings, NodeState, OffsetSet, StateKey, StorageChange, StoreSession,
    VALUE_PART_LEN,
};

impl<S: ArchiveStore, N: NodeState + ?Sized> ArchiveReader<S, N> {
    /// First block `c` with `block < c ≤ H` where `key` changed, using [`Self::cache`] when its
    /// byte budget is non-zero. Cached postings covering `seg(block)..=seg(H)` avoid store
    /// calls; postings cached up to an older head scan only the newly published segments.
    pub async fn first_change_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        key: &StateKey,
        block: u64,
    ) -> Result<Option<u64>, ArchiveError> {
        let snapshot = self.check_range(request, block)?;
        let highest = snapshot.highest_segment;
        let first_segment = self.config.segment_of(block);
        let cache_key = CacheKey::Postings(*key);
        let cached = match self.cache.get(&cache_key) {
            Some(CacheEntry::Postings(known)) => Some(known),
            _ => None,
        };
        let scan_from = match &cached {
            Some(known) if known.from <= first_segment && first_segment <= known.to => {
                if let Some(change) = known.first_change_after(&self.config, block, highest) {
                    ExowareMetrics::posting_cache_hits().increment(1);
                    return Ok(Some(change));
                }
                if known.to >= highest {
                    ExowareMetrics::posting_cache_hits().increment(1);
                    return Ok(None);
                }
                known.to + 1
            }
            _ => first_segment,
        };
        let rows = request
            .session
            .range(
                &ArchiveKey::state(key, scan_from),
                &ArchiveKey::state(key, highest),
                2,
                RangeMode::Forward,
            )
            .await?;
        let family = Family::StateHistory;
        let mut postings = Vec::with_capacity(rows.len());
        for (row_key, value) in &rows {
            let segment = ArchiveKey::number(row_key)
                .filter(|s| (scan_from..=highest).contains(s))
                .filter(|_| ArchiveKey::fields(row_key) == Some(&key.fields()[..]))
                .filter(|s| postings.last().is_none_or(|(prev, _)| prev < s))
                .ok_or_else(|| {
                    ArchiveError::unavailable(family.domain(), "state range returned a foreign key")
                })?;
            let set = OffsetSet::decode(family, value).map_err(Self::integrity)?;
            if set.is_empty() || set.iter().any(|o| u64::from(o) >= self.config.blocks_per_segment)
            {
                return Err(ArchiveError::unavailable(
                    family.domain(),
                    format!("invalid posting in segment {segment}"),
                ));
            }
            postings.push((segment, set));
        }
        let to = if rows.len() < 2 { highest } else { postings[1].0 };
        let fresh = KeyPostings { from: scan_from, to, postings };
        let merged = match &cached {
            Some(old) => old.merge(fresh),
            None => fresh,
        };
        let change = merged.first_change_after(&self.config, block, highest);
        let bytes = merged.bytes();
        self.cache.insert(cache_key, CacheEntry::Postings(Arc::new(merged)), bytes);
        Ok(change)
    }

    /// Requires the node's canonical hash of block `H` to equal the highest marker's
    /// `last_hash`, proving that the node's state at `H` continues the archive's history.
    pub async fn require_node_at_highest(
        &self,
        request: &ArchiveRequest<S::Session>,
    ) -> Result<u64, ArchiveError> {
        let snapshot =
            request.snapshot.ok_or(ArchiveError::NotArchived { block: 0, highest: None })?;
        let highest = self.config.last_block(snapshot.highest_segment);
        ArchiveMetrics::node_head_checks().increment(1);
        let node_hash = self.node.canonical_hash(highest).await?;
        if node_hash != Some(snapshot.marker.last_hash) {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::Marker,
                format!(
                    "node hash of block {highest} is {node_hash:?}, marker says {}",
                    snapshot.marker.last_hash
                ),
            ));
        }
        Ok(highest)
    }

    /// The archive head, verified against the node's canonical hash once per execution.
    pub async fn node_head(
        &self,
        request: &ArchiveRequest<S::Session>,
        state: &ExecutionState,
    ) -> Result<u64, ArchiveError> {
        if let Some(highest) = state.node_head.get() {
            return Ok(*highest);
        }
        let highest = self.require_node_at_highest(request).await?;
        Ok(*state.node_head.get_or_init(|| highest))
    }

    /// Unified state lookup for account and storage keys, with optional execution prefetch
    /// window and memoization.
    async fn resolve_state_in<T: ChangeRow>(
        &self,
        request: &ArchiveRequest<S::Session>,
        state: Option<&ExecutionState>,
        base: u64,
        key: T::Key,
    ) -> Result<T::Value, ArchiveError> {
        self.check_range(request, base)?;
        let Some(state) = state else {
            return self.lookup_state_in::<T>(request, None, base, base, key).await;
        };
        let window = T::window(state);
        if let Some(change) = window.find(|c| c.cmp_key(&key)) {
            return Ok(change.before());
        }
        let cell = Arc::clone(
            T::memo(state).lock().unwrap_or_else(PoisonError::into_inner).entry(key).or_default(),
        );
        cell.get_or_try_init(|| {
            self.lookup_state_in::<T>(request, Some(state), base, window.frontier, key)
        })
        .await
        .copied()
    }

    /// Resolves `key` at `base` given no change occurred in `base + 1..=frontier`.
    async fn lookup_state_in<T: ChangeRow>(
        &self,
        request: &ArchiveRequest<S::Session>,
        state: Option<&ExecutionState>,
        base: u64,
        frontier: u64,
        key: T::Key,
    ) -> Result<T::Value, ArchiveError> {
        let state_key = T::state_key(key);
        let Some(change) = self.first_change_in(request, &state_key, frontier).await? else {
            let highest = match state {
                Some(state) => self.node_head(request, state).await?,
                None => self.require_node_at_highest(request).await?,
            };
            ArchiveMetrics::node_state_reads().increment(1);
            return match T::read_node(self.node.as_ref(), highest, key).await {
                Err(ArchiveError::Local { .. }) if request.cached_head => {
                    let fresh = self.begin_fresh().await?;
                    let res =
                        Box::pin(self.lookup_state_in::<T>(&fresh, None, base, base, key)).await;
                    self.conclude(&fresh, res).await
                }
                result => result,
            };
        };
        let changes = self.changes_cached::<T>(request, change).await?;
        let index = changes.binary_search_by(|c| c.cmp_key(&key)).map_err(|_| {
            ArchiveError::unavailable(
                T::FAMILY.domain(),
                format!(
                    "block {change} is indexed as changing {} but its changeset lacks it",
                    T::describe_key(&key)
                ),
            )
        })?;
        Ok(changes[index].before())
    }

    /// Account at the end of block `block`.
    pub async fn account_at_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        address: Address,
        block: u64,
    ) -> Result<Option<AccountInfo>, ArchiveError> {
        self.resolve_state_in::<AccountChange>(request, None, block, address).await
    }

    /// Storage slot at the end of block `block`.
    pub async fn storage_at_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        address: Address,
        slot: B256,
        block: u64,
    ) -> Result<U256, ArchiveError> {
        self.resolve_state_in::<StorageChange>(request, None, block, (address, slot)).await
    }

    /// Account at the end of `state.base`, using its prefetched window and per-execution memo.
    pub async fn account_at_cached(
        &self,
        request: &ArchiveRequest<S::Session>,
        state: &ExecutionState,
        address: Address,
    ) -> Result<Option<AccountInfo>, ArchiveError> {
        self.resolve_state_in::<AccountChange>(request, Some(state), state.base, address).await
    }

    /// Storage slot at the end of `state.base`, using its prefetched window and memo.
    pub async fn storage_at_cached(
        &self,
        request: &ArchiveRequest<S::Session>,
        state: &ExecutionState,
        address: Address,
        slot: B256,
    ) -> Result<U256, ArchiveError> {
        self.resolve_state_in::<StorageChange>(request, Some(state), state.base, (address, slot))
            .await
    }

    /// Code of `address` at the end of block `block`. Missing non-empty bytecode is an error.
    pub async fn code_at_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        address: Address,
        block: u64,
    ) -> Result<AlloyBytes, ArchiveError> {
        let Some(account) = self.account_at_in(request, address, block).await? else {
            return Ok(AlloyBytes::new());
        };
        if account.code_hash == KECCAK_EMPTY || account.code_hash == B256::ZERO {
            return Ok(AlloyBytes::new());
        }
        self.node.bytecode(account.code_hash).await?.ok_or_else(|| ArchiveError::Local {
            reason: format!("bytecode {} of {address} is missing", account.code_hash),
        })
    }

    /// Verified hash of block `number`'s archived header, through [`Self::cache`].
    pub async fn header_hash_cached(
        &self,
        request: &ArchiveRequest<S::Session>,
        number: u64,
    ) -> Result<B256, ArchiveError> {
        self.check_range(request, number)?;
        let key = CacheKey::HeaderHash(number);
        if let Some(CacheEntry::HeaderHash(hash)) = self.cache.get(&key) {
            return Ok(hash);
        }
        let (_, hash) = self.header_in(request, number).await?;
        Ok(hash)
    }

    /// Prefetches account and storage changesets of blocks `base + 1..=min(base + prefetch_blocks, H)`
    /// within `budget` bytes. Missing, continued, corrupt, or over-budget rows stop the window
    /// cleanly without failing execution.
    pub async fn prefetch_in(
        &self,
        request: &ArchiveRequest<S::Session>,
        base: u64,
        budget: usize,
    ) -> ExecutionState {
        let mut state = ExecutionState::unprefetched(base);
        let Some(highest) = self.highest_block(request) else { return state };
        let last = base.saturating_add(self.limits.prefetch_blocks).min(highest);
        if budget == 0 || last <= base || self.check_range(request, base).is_err() {
            return state;
        }
        let mut used = 0usize;
        let mut accounts = self.cached_window::<AccountChange>(base, last, &mut used, budget);
        let mut storage = self.cached_window::<StorageChange>(base, last, &mut used, budget);
        let remaining = budget.saturating_sub(used);
        let (account_rows, storage_rows) = tokio::join!(
            self.window_rest(request, &accounts, last, remaining),
            self.window_rest(request, &storage, last, remaining),
        );
        self.admit_rows(&mut accounts, account_rows, &mut used, budget);
        self.admit_rows(&mut storage, storage_rows, &mut used, budget);
        state.accounts = accounts;
        state.storage = storage;
        state
    }

    /// Longest contiguous prefix of cached `T` rows in `base + 1..=last` fitting in `budget`.
    pub fn cached_window<T: ChangeRow>(
        &self,
        base: u64,
        last: u64,
        used: &mut usize,
        budget: usize,
    ) -> ChangesetWindow<T> {
        let mut window = ChangesetWindow::empty(base);
        for block in base + 1..=last {
            let Some(row) = self.cache.get(&T::cache_key(block)).and_then(T::from_entry) else {
                break;
            };
            let cost = T::bytes(&row);
            if used.saturating_add(cost) > budget {
                break;
            }
            *used += cost;
            window.rows.push(row);
            window.frontier = block;
        }
        window
    }

    /// Reads base `T` rows for `(window.frontier + 1)..=last` bounded by `budget` bytes.
    pub async fn window_rest<T: ChangeRow>(
        &self,
        request: &ArchiveRequest<S::Session>,
        window: &ChangesetWindow<T>,
        last: u64,
        budget: usize,
    ) -> Vec<(Bytes, Bytes)> {
        if window.frontier >= last || budget == 0 {
            return Vec::new();
        }
        let family = T::FAMILY;
        let start = ArchiveKey::block(family, window.frontier + 1);
        let end = ArchiveKey::block(family, last);
        let limit = (last - window.frontier) as usize;
        match request.session.range_within(&start, &end, limit, budget).await {
            Ok((rows, _)) => rows,
            Err(err) => {
                debug!(family = family.name(), error = %err, "changeset prefetch failed");
                Vec::new()
            }
        }
    }

    /// Extends `window` with the longest contiguous decodable prefix of `rows` within `budget`.
    pub fn admit_rows<T: ChangeRow>(
        &self,
        window: &mut ChangesetWindow<T>,
        rows: Vec<(Bytes, Bytes)>,
        used: &mut usize,
        budget: usize,
    ) {
        for (key, value) in rows {
            let expected = window.frontier + 1;
            if ArchiveKey::family(&key) != Some(T::FAMILY)
                || ArchiveKey::part(&key).is_some()
                || ArchiveKey::number(&key) != Some(expected)
                || value.len() >= VALUE_PART_LEN
            {
                break;
            }
            let Ok(row) = T::decode(&value) else { break };
            let cost = T::bytes(&row);
            if used.saturating_add(cost) > budget {
                break;
            }
            *used += cost;
            let row = Arc::new(row);
            self.cache.insert(T::cache_key(expected), T::entry(Arc::clone(&row)), cost);
            window.rows.push(row);
            window.frontier = expected;
        }
    }

    /// Account at the end of block `block`, in its own request.
    pub async fn account_at(
        &self,
        address: Address,
        block: u64,
    ) -> Result<Option<AccountInfo>, ArchiveError> {
        self.with_request(async |request| self.account_at_in(request, address, block).await).await
    }

    /// Storage slot at the end of block `block`, in its own request.
    pub async fn storage_at(
        &self,
        address: Address,
        slot: B256,
        block: u64,
    ) -> Result<U256, ArchiveError> {
        self.with_request(async |request| self.storage_at_in(request, address, slot, block).await)
            .await
    }

    /// Code at the end of block `block`, in its own request.
    pub async fn code_at(&self, address: Address, block: u64) -> Result<AlloyBytes, ArchiveError> {
        self.with_request(async |request| self.code_at_in(request, address, block).await).await
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::{
        ArchiveHead, DEFAULT_PREFETCH_BYTES, ExowareArchive, ExowareStore, HighestMarker,
        ReaderLimits,
        test_utils::{
            CONTRACT_CODE, ChainFixture, FaultyStore, FixtureNode, SPARSE_BLOCKS, SPARSE_SLOT,
            TEST_N, TestSimulator, bounded, fixture_config, publish_through, published, reader,
            reader_with,
        },
    };

    fn every_key(fixture: &ChainFixture) -> (Vec<Address>, Vec<(Address, B256)>) {
        let final_state = fixture.states.last().expect("non-empty fixture");
        let mut accounts: Vec<Address> = final_state.accounts.keys().copied().collect();
        accounts.push(Address::repeat_byte(0xfe));
        let mut slots: Vec<(Address, B256)> = final_state.storage.keys().copied().collect();
        slots.push((Address::repeat_byte(0xfe), SPARSE_SLOT));
        (accounts, slots)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn state_reads_prefetch_and_cache_coherence() {
        bounded(async {
            let sim = TestSimulator::start().await;
            let (fixture, archive) = published(&sim, "t-state/").await;
            let faulty = Arc::new(FaultyStore::new(Arc::clone(&archive.store), vec![]));
            let cached_reader = reader(
                ExowareArchive::new(Arc::clone(&faulty)),
                FixtureNode::new(Arc::clone(&fixture)),
            )
            .await;
            let uncached_reader = reader_with(
                archive.clone(),
                FixtureNode::new(Arc::clone(&fixture)),
                ReaderLimits { cache_bytes: 0, head_ttl: Duration::ZERO, ..Default::default() },
            )
            .await;

            // Every account, storage slot, and bytecode at representative historical blocks
            // (segment start, mid-segment, boundary before H, and H) matches the fixture oracle.
            let (accounts, slots) = every_key(&fixture);
            for base in [0u64, 7, 8, 12, 22, 30, 31] {
                let req = cached_reader.begin().await.unwrap();
                let ureq = uncached_reader.begin().await.unwrap();
                let state = cached_reader.prefetch_in(&req, base, DEFAULT_PREFETCH_BYTES).await;
                let expected_state = &fixture.states[base as usize];
                for &addr in &accounts {
                    let via_cached =
                        cached_reader.account_at_cached(&req, &state, addr).await.unwrap();
                    let via_uncached =
                        uncached_reader.account_at_in(&ureq, addr, base).await.unwrap();
                    assert_eq!(via_cached, expected_state.accounts.get(&addr).copied());
                    assert_eq!(via_cached, via_uncached);
                }
                for &(addr, slot) in &slots {
                    let via_cached =
                        cached_reader.storage_at_cached(&req, &state, addr, slot).await.unwrap();
                    let via_uncached =
                        uncached_reader.storage_at_in(&ureq, addr, slot, base).await.unwrap();
                    let expected =
                        expected_state.storage.get(&(addr, slot)).copied().unwrap_or(U256::ZERO);
                    assert_eq!(via_cached, expected);
                    assert_eq!(via_cached, via_uncached);
                }
                cached_reader.conclude(&req, Ok(())).await.unwrap();
                uncached_reader.conclude(&ureq, Ok(())).await.unwrap();
            }

            // Contract bytecode reads back from node; EOA returns empty.
            assert_eq!(
                cached_reader.code_at(fixture.contracts[1], 10).await.unwrap().as_ref(),
                &CONTRACT_CODE
            );
            assert!(
                cached_reader.code_at(Address::repeat_byte(0xfe), 10).await.unwrap().is_empty()
            );

            // Repeated execution over the same base hits cache: only the marker range runs.
            let req1 = cached_reader.begin().await.unwrap();
            let state1 = cached_reader.prefetch_in(&req1, 5, DEFAULT_PREFETCH_BYTES).await;
            let _ = cached_reader
                .account_at_cached(&req1, &state1, fixture.contracts[1])
                .await
                .unwrap();
            let _ = cached_reader
                .storage_at_cached(&req1, &state1, fixture.contracts[1], SPARSE_SLOT)
                .await
                .unwrap();
            cached_reader.conclude(&req1, Ok(())).await.unwrap();

            faulty.take_gets();
            faulty.take_ranges();
            let req2 = cached_reader.begin().await.unwrap();
            let state2 = cached_reader.prefetch_in(&req2, 5, DEFAULT_PREFETCH_BYTES).await;
            let _ = cached_reader
                .account_at_cached(&req2, &state2, fixture.contracts[1])
                .await
                .unwrap();
            let _ = cached_reader
                .storage_at_cached(&req2, &state2, fixture.contracts[1], SPARSE_SLOT)
                .await
                .unwrap();
            cached_reader.conclude(&req2, Ok(())).await.unwrap();
            assert!(faulty.take_gets().is_empty(), "repeated execution makes zero get calls");
            assert_eq!(faulty.take_ranges().len(), 1, "only highest_marker range runs");

            // Publishing segment 4 extends cached postings by reading only segment 4, then zero.
            let config = fixture_config(&fixture, TEST_N, 0, None);
            publish_through(&archive, &fixture, config, 4).await;
            faulty.take_ranges();
            let req3 = cached_reader.begin().await.unwrap();
            let change = cached_reader
                .first_change_in(&req3, &StateKey::storage(fixture.contracts[1], SPARSE_SLOT), 31)
                .await
                .unwrap();
            assert_eq!(change, Some(SPARSE_BLOCKS[3]));
            let ranges = faulty.take_ranges();
            assert_eq!(ranges.len(), 2, "highest_marker + incremental segment-4 scan");
            assert_eq!(ArchiveKey::number(&ranges[1].0), Some(4));

            // A lagging snapshot head (segment 2) ignores cached postings from segment 4.
            let marker2 = ExowareArchive::<ExowareStore>::marker(&archive.store.session(), 2)
                .await
                .unwrap()
                .unwrap();
            let lagging_req = cached_reader.request_at(
                faulty.session(),
                ArchiveHead {
                    read_at: Instant::now(),
                    highest: Some(HighestMarker { segment: 2, marker: marker2 }),
                    floor: None,
                },
                false,
            );
            assert_eq!(
                cached_reader
                    .storage_at_in(&lagging_req, fixture.contracts[1], SPARSE_SLOT, 12)
                    .await
                    .unwrap(),
                fixture.states[12]
                    .storage
                    .get(&(fixture.contracts[1], SPARSE_SLOT))
                    .copied()
                    .unwrap_or(U256::ZERO)
            );

            // Corrupt prefetched changeset truncates the window without failing unrelated keys.
            let archive_bad = sim.archive("t-bad-prefetch/", &config).await;
            publish_through(&archive_bad, &fixture, config, 1).await;
            archive_bad
                .store
                .put(&[(
                    ArchiveKey::block(Family::AccountChanges, 3),
                    Bytes::from_static(&[0xff, 0xff]),
                )])
                .await
                .unwrap();
            let r_bad = reader(archive_bad, FixtureNode::new(Arc::clone(&fixture))).await;
            let req = r_bad.begin().await.unwrap();
            let state = r_bad.prefetch_in(&req, 1, DEFAULT_PREFETCH_BYTES).await;
            assert_eq!(state.accounts.frontier, 2, "corrupt block 3 ends window at 2");
            // Unrelated key that changes at block 8 (not block 3) still succeeds via fallback.
            assert_eq!(
                r_bad
                    .storage_at_cached(&req, &state, fixture.contracts[1], SPARSE_SLOT)
                    .await
                    .unwrap(),
                fixture.states[1]
                    .storage
                    .get(&(fixture.contracts[1], SPARSE_SLOT))
                    .copied()
                    .unwrap_or(U256::ZERO)
            );
        })
        .await;
    }
}
