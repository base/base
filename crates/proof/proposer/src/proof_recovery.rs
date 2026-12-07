//! Recovers proposer onchain state from submitted dispute games.

use std::sync::Arc;

use alloy_primitives::Address;
use base_proof_contracts::{
    AnchorStateRegistryClient, DisputeGameFactoryClient, GameLookupKey, game_lookup_key,
};
use base_proof_rpc::{RollupProvider, RpcError};
use futures::{StreamExt, TryStreamExt, stream};
use tracing::{debug, info, warn};

use crate::{driver::RecoveredState, error::ProposerError, proposal_intervals::IntervalResolver};

/// Runtime settings for proposer recovery.
#[derive(Debug, Clone, Copy)]
pub struct ProofRecoveryConfig {
    /// Dispute game type used for proposals.
    pub game_type: u32,
    /// Address used as the parent sentinel when the anchor has no game.
    pub anchor_state_registry_address: Address,
    /// Maximum number of concurrent rollup RPC calls during root fetching.
    pub scan_concurrency: usize,
}

/// Cached result from the last recovery walk.
///
/// Tracks the `AnchorStateRegistry` anchor at the base of the walk, the
/// strictly ascending chain of verified post-anchor games, and the
/// `DisputeGameFactory` lookup key for the tip game whenever the chain is
/// non-empty. Keeping these fields private enforces chain ordering and
/// tip-key consistency by construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProofRecoveryCache {
    anchor: RecoveredState,
    chain: Vec<RecoveredState>,
    tip_key: Option<GameLookupKey>,
}

impl ProofRecoveryCache {
    /// Returns the anchor state at the base of the cached chain.
    pub const fn anchor(&self) -> RecoveredState {
        self.anchor
    }

    /// Returns the latest verified state in the cache, or the anchor if no
    /// post-anchor games have been walked.
    pub fn tip(&self) -> RecoveredState {
        self.chain.last().copied().unwrap_or(self.anchor)
    }

    /// Returns the `DisputeGameFactory` lookup key for [`Self::tip`], or `None`
    /// when the cache is positioned directly at [`Self::anchor`].
    pub const fn tip_key(&self) -> Option<&GameLookupKey> {
        self.tip_key.as_ref()
    }

    const fn at_anchor(anchor: RecoveredState) -> Self {
        Self { anchor, chain: Vec::new(), tip_key: None }
    }

    fn push_game(&mut self, game_address: Address, key: GameLookupKey) {
        debug_assert!(
            key.target_block > self.tip().l2_block_number,
            "cached game chain must strictly advance in L2 block number"
        );
        self.chain.push(RecoveredState {
            parent_address: game_address,
            output_root: key.root_claim,
            l2_block_number: key.target_block,
        });
        self.tip_key = Some(key);
    }

    fn find_in_chain(&self, state: &RecoveredState) -> Option<usize> {
        self.chain
            .binary_search_by_key(&state.l2_block_number, |entry| entry.l2_block_number)
            .ok()
            .filter(|&idx| self.chain[idx] == *state)
    }

    fn advance_anchor(&mut self, chain_index: usize) {
        self.anchor = self.chain[chain_index];
        self.chain.drain(..=chain_index);
        if self.chain.is_empty() {
            self.tip_key = None;
        }
    }
}

/// Recovers the latest submitted proposer state from L1 and rollup RPCs.
pub struct ProofRecovery {
    config: ProofRecoveryConfig,
    rollup_client: Arc<dyn RollupProvider>,
    anchor_registry: Arc<dyn AnchorStateRegistryClient>,
    factory_client: Arc<dyn DisputeGameFactoryClient>,
    intervals: Arc<IntervalResolver>,
}

impl std::fmt::Debug for ProofRecovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProofRecovery").field("config", &self.config).finish_non_exhaustive()
    }
}

impl ProofRecovery {
    /// Creates a proposer recovery helper.
    pub fn new(
        config: ProofRecoveryConfig,
        rollup_client: Arc<dyn RollupProvider>,
        anchor_registry: Arc<dyn AnchorStateRegistryClient>,
        factory_client: Arc<dyn DisputeGameFactoryClient>,
        intervals: Arc<IntervalResolver>,
    ) -> Self {
        Self { config, rollup_client, anchor_registry, factory_client, intervals }
    }

    /// Attempts to recover onchain state and fetch the finalized head.
    ///
    /// Returns `None` if either step fails (logged as warnings), allowing the
    /// caller to fall through to the poll-tick sleep.
    pub async fn try_recover_and_plan(
        &self,
        cache: &mut Option<ProofRecoveryCache>,
    ) -> Option<(RecoveredState, u64)> {
        let sync_status = match self.rollup_client.sync_status().await {
            Ok(status) => status,
            Err(e) => {
                warn!(error = %e, "Failed to fetch sync status, retrying next tick");
                return None;
            }
        };
        let finalized_head = sync_status.finalized_l2.number;

        let state = match self.recover_latest_state(cache, finalized_head).await {
            Ok(s) => s,
            Err(e) => {
                warn!(error = %e, "Failed to recover onchain state, retrying next tick");
                return None;
            }
        };

        Some((state, finalized_head))
    }

    /// Recovers the latest onchain state using a deterministic forward walk
    /// from the anchor root, bounded by `finalized_head`.
    pub async fn recover_latest_state(
        &self,
        cache: &mut Option<ProofRecoveryCache>,
        finalized_head: u64,
    ) -> Result<RecoveredState, ProposerError> {
        // Read the anchor root and anchor game from one L1 snapshot so
        // recovery cannot combine an old root with a newer anchor game.
        let anchor_snapshot = self
            .anchor_registry
            .anchor_snapshot()
            .await
            .map_err(|e| ProposerError::Contract(format!("anchor_snapshot failed: {e}")))?;
        let anchor = anchor_snapshot.anchor_root;
        let anchor_state = RecoveredState {
            parent_address: if anchor_snapshot.anchor_game.is_zero() {
                self.config.anchor_state_registry_address
            } else {
                anchor_snapshot.anchor_game
            },
            output_root: anchor.root,
            l2_block_number: anchor.l2_block_number,
        };

        let (mut working, had_verified_cache) =
            self.verify_cached_tip(cache, anchor_state, finalized_head).await?.map_or_else(
                || (ProofRecoveryCache::at_anchor(anchor_state), false),
                |verified| {
                    let tip = verified.tip();
                    debug!(
                        cached_block = tip.l2_block_number,
                        cached_address = %tip.parent_address,
                        "Verified cached recovery tip on L1"
                    );
                    (verified, true)
                },
            );
        let start_block = working.tip().l2_block_number;

        if let Err(err) = self.forward_walk(&mut working, finalized_head).await {
            let progressed = working.tip().l2_block_number > start_block;
            if progressed {
                let tip = working.tip();
                debug!(
                    cached_block = tip.l2_block_number,
                    cached_address = %tip.parent_address,
                    "Preserving partial forward walk progress after transient error"
                );
                *cache = Some(working);
            } else if had_verified_cache {
                *cache = Some(working);
            }
            return Err(err);
        }

        let tip = working.tip();
        *cache = Some(working);
        Ok(tip)
    }

    /// Verifies that a cached recovery chain still connects to `anchor_state`,
    /// is bounded by `finalized_head`, and has its tip game present at the same
    /// proxy address in `DisputeGameFactory`.
    ///
    /// When `AnchorStateRegistry` advances along the cached chain:
    /// - if `anchor_state` reaches the cached tip, resets `cache` directly to
    ///   `anchor_state` with zero `games()` lookups;
    /// - if `anchor_state` matches an earlier node in the chain, verifies the
    ///   cached tip on L1 before trimming the prefix so transient RPC errors
    ///   leave `cache` untouched.
    ///
    /// Clears `cache` when the anchor diverges from the cached chain or the
    /// cached tip is stale or reorged out; preserves `cache` on transient L1
    /// RPC errors.
    async fn verify_cached_tip(
        &self,
        cache: &mut Option<ProofRecoveryCache>,
        anchor_state: RecoveredState,
        finalized_head: u64,
    ) -> Result<Option<ProofRecoveryCache>, ProposerError> {
        let Some(cached) = cache.as_ref() else {
            return Ok(None);
        };

        let advance_index = if cached.anchor == anchor_state {
            None
        } else if let Some(idx) = cached.find_in_chain(&anchor_state) {
            if idx + 1 == cached.chain.len() {
                info!(
                    cached_anchor_block = cached.anchor.l2_block_number,
                    anchor_block = anchor_state.l2_block_number,
                    anchor_address = %anchor_state.parent_address,
                    "Anchor snapshot advanced to cached recovery tip"
                );
                *cache = Some(ProofRecoveryCache::at_anchor(anchor_state));
                return Ok(None);
            }
            Some(idx)
        } else {
            info!(
                cached_anchor_block = cached.anchor.l2_block_number,
                cached_anchor_address = %cached.anchor.parent_address,
                anchor_block = anchor_state.l2_block_number,
                anchor_address = %anchor_state.parent_address,
                "Anchor snapshot changed outside cached chain, restarting recovery walk from anchor"
            );
            *cache = None;
            return Ok(None);
        };

        let Some(tip_key) = cached.tip_key.as_ref() else {
            return Ok(None);
        };

        let cached_tip = cached.tip();
        if cached_tip.l2_block_number > finalized_head {
            debug!(
                cached_block = cached_tip.l2_block_number,
                finalized_head,
                "Cached recovery tip exceeds finalized head, restarting walk from anchor"
            );
            *cache = None;
            return Ok(None);
        }

        let onchain_address = self
            .factory_client
            .games(self.config.game_type, tip_key.root_claim, tip_key.extra_data.clone())
            .await
            .map_err(|e| {
                ProposerError::Contract(format!(
                    "cached tip lookup failed at block {}: {e}",
                    tip_key.target_block
                ))
            })?;

        if onchain_address == Address::ZERO || onchain_address != cached_tip.parent_address {
            warn!(
                cached_block = cached_tip.l2_block_number,
                cached_address = %cached_tip.parent_address,
                onchain_address = %onchain_address,
                "Cached recovery tip no longer matches canonical L1 state, restarting walk from anchor"
            );
            *cache = None;
            return Ok(None);
        }

        let mut verified = cache.take().expect("cache verified as Some above");
        if let Some(idx) = advance_index {
            let prev_anchor_block = verified.anchor.l2_block_number;
            verified.advance_anchor(idx);
            info!(
                prev_anchor_block,
                anchor_block = verified.anchor.l2_block_number,
                anchor_address = %verified.anchor.parent_address,
                cached_block = cached_tip.l2_block_number,
                "Anchor snapshot advanced along cached chain, resuming from cached tip"
            );
        }

        Ok(Some(verified))
    }

    /// Performs a deterministic forward walk to find the latest verified game
    /// using UUID-based `games()` lookups, stopping at `finalized_head` so the
    /// recovered cursor never anchors on a non-finalized game.
    async fn forward_walk(
        &self,
        cache: &mut ProofRecoveryCache,
        finalized_head: u64,
    ) -> Result<(), ProposerError> {
        let start_block = cache.tip().l2_block_number;

        loop {
            let state = cache.tip();
            // Resolved per step so the walk keeps reconstructing games across the
            // Denim activation block, where the verifier switches cadence.
            let Some(target) =
                self.intervals.next_target(state.l2_block_number, finalized_head).await?
            else {
                debug!(
                    parent_block = state.l2_block_number,
                    finalized_head, "Reached finalized head, ending walk"
                );
                break;
            };
            let expected_block = target.block;
            let intervals = target.intervals;

            // Fetch all intermediate roots, including the canonical root for
            // `expected_block`, from the rollup node in one batch.
            let intermediate_blocks =
                intervals.intermediate_block_numbers(state.l2_block_number)?;
            let rollup = &self.rollup_client;
            let intermediate_roots = match stream::iter(intermediate_blocks.iter().copied())
                .map(|block_number| async move {
                    rollup
                        .output_at_block(block_number)
                        .await
                        .map(|out| out.output_root)
                        .map_err(ProposerError::Rpc)
                })
                .buffered(self.config.scan_concurrency)
                .try_collect::<Vec<_>>()
                .await
            {
                Ok(roots) => roots,
                Err(ProposerError::Rpc(RpcError::BlockNotFound(_))) => {
                    debug!(
                        block = expected_block,
                        "Block not available yet, treating as end of walk"
                    );
                    break;
                }
                Err(e) => {
                    warn!(
                        expected_block,
                        parent_block = state.l2_block_number,
                        error = %e,
                        "Forward walk failed to fetch canonical roots"
                    );
                    return Err(e);
                }
            };

            let key = game_lookup_key(
                state.l2_block_number,
                state.parent_address,
                intervals.block_interval.get(),
                intervals.intermediate_block_interval.get(),
                &intermediate_roots,
            )
            .map_err(|e| ProposerError::Config(e.to_string()))?;

            let lookup = self
                .factory_client
                .games(self.config.game_type, key.root_claim, key.extra_data.clone())
                .await
                .map_err(|e| {
                    ProposerError::Contract(format!(
                        "games lookup failed at block {}: {e}",
                        key.target_block
                    ))
                })?;

            if lookup == Address::ZERO {
                info!(
                    gap_block = expected_block,
                    parent_block = state.l2_block_number,
                    parent_address = %state.parent_address,
                    "No game found at expected block, will propose from here"
                );
                break;
            }

            cache.push_game(lookup, key);
        }

        let tip = cache.tip();
        if tip.l2_block_number != start_block {
            info!(
                latest_block = tip.l2_block_number,
                parent_address = %tip.parent_address,
                "Recovery forward walk complete"
            );
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        num::NonZeroU64,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use alloy_primitives::{Address, B256};
    use async_trait::async_trait;
    use base_common_genesis::RollupConfig;
    use base_optimism_rpc::{OutputAtBlock, SyncStatus};
    use base_proof_contracts::{AnchorRoot, AnchorSnapshot};
    use base_proof_rpc::RpcResult;

    use super::*;
    use crate::{
        proposal_intervals::Intervals,
        test_utils::{
            MockAggregateVerifier, MockAnchorStateRegistry, MockDisputeGameFactory,
            MockRollupClient, StatefulAnchorStateRegistry, StatefulDisputeGameFactory,
            test_anchor_root, test_fixed_interval_resolver, test_interval_resolver,
            test_sync_status,
        },
    };

    const TEST_GAME_TYPE: u32 = 42;
    const TEST_BLOCK_INTERVAL: u64 = 512;
    const TEST_ANCHOR_BLOCK: u64 = 0;

    fn proxy_addr(index: u64) -> Address {
        Address::with_last_byte((index + 1) as u8)
    }

    fn game_chain(n: usize) -> (MockDisputeGameFactory, HashMap<u64, B256>) {
        game_chain_full(n, TEST_ANCHOR_BLOCK, TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL)
    }

    fn game_chain_full(
        n: usize,
        anchor_block: u64,
        block_interval: u64,
        intermediate_block_interval: u64,
    ) -> (MockDisputeGameFactory, HashMap<u64, B256>) {
        let mut uuid_games = HashMap::new();
        let mut output_roots = HashMap::new();
        let mut parent = Address::ZERO;
        for i in 0..n {
            let block = anchor_block + block_interval * (i as u64 + 1);
            let root_claim = B256::repeat_byte((i as u8) + 1);
            let parent_block = block - block_interval;
            let intermediate_roots = Intervals {
                block_interval: NonZeroU64::new(block_interval).unwrap(),
                intermediate_block_interval: NonZeroU64::new(intermediate_block_interval).unwrap(),
            }
            .intermediate_block_numbers(parent_block)
            .unwrap()
            .into_iter()
            .map(|intermediate_block| match intermediate_block {
                n if n == block => root_claim,
                n => B256::repeat_byte(n as u8),
            })
            .collect::<Vec<_>>();
            output_roots.insert(block, root_claim);
            let key = game_lookup_key(
                parent_block,
                parent,
                block_interval,
                intermediate_block_interval,
                &intermediate_roots,
            )
            .unwrap();
            let proxy = proxy_addr(i as u64);

            uuid_games.insert((TEST_GAME_TYPE, key.root_claim, key.extra_data), proxy);

            parent = proxy;
        }

        let factory =
            MockDisputeGameFactory { game_count: n as u64, uuid_games, ..Default::default() };

        (factory, output_roots)
    }

    fn recovery(
        factory: MockDisputeGameFactory,
        output_roots: HashMap<u64, B256>,
    ) -> ProofRecovery {
        recovery_full(
            factory,
            output_roots,
            test_anchor_root(TEST_ANCHOR_BLOCK),
            Address::ZERO,
            TEST_BLOCK_INTERVAL,
            TEST_BLOCK_INTERVAL,
            None,
        )
    }

    fn recovery_full(
        factory: MockDisputeGameFactory,
        output_roots: HashMap<u64, B256>,
        anchor_root: AnchorRoot,
        anchor_game: Address,
        block_interval: u64,
        intermediate_block_interval: u64,
        max_safe_block: Option<u64>,
    ) -> ProofRecovery {
        recovery_with_intervals(
            factory,
            output_roots,
            anchor_root,
            anchor_game,
            test_fixed_interval_resolver(block_interval, intermediate_block_interval),
            max_safe_block,
        )
    }

    fn recovery_with_intervals(
        factory: MockDisputeGameFactory,
        output_roots: HashMap<u64, B256>,
        anchor_root: AnchorRoot,
        anchor_game: Address,
        intervals: Arc<IntervalResolver>,
        max_safe_block: Option<u64>,
    ) -> ProofRecovery {
        ProofRecovery::new(
            ProofRecoveryConfig {
                game_type: TEST_GAME_TYPE,
                anchor_state_registry_address: Address::ZERO,
                scan_concurrency: 8,
            },
            Arc::new(MockRollupClient {
                sync_status: test_sync_status(0, B256::ZERO),
                output_roots,
                max_safe_block,
            }),
            Arc::new(MockAnchorStateRegistry { anchor_root, anchor_game }),
            Arc::new(factory),
            intervals,
        )
    }

    async fn recover_uncached(
        recovery: &ProofRecovery,
    ) -> (RecoveredState, Option<ProofRecoveryCache>) {
        let mut cache: Option<ProofRecoveryCache> = None;
        let state = recovery.recover_latest_state(&mut cache, u64::MAX).await.unwrap();
        (state, cache)
    }

    fn test_anchor_state(block_number: u64) -> RecoveredState {
        RecoveredState {
            parent_address: Address::ZERO,
            output_root: B256::ZERO,
            l2_block_number: block_number,
        }
    }

    #[tokio::test]
    async fn test_recovery_returns_anchor_when_no_games() {
        let factory = MockDisputeGameFactory::default();
        let recovery = recovery(factory, HashMap::new());

        let (state, cache) = recover_uncached(&recovery).await;

        assert_eq!(state.parent_address, Address::ZERO, "should return anchor state registry");
        assert_eq!(state.l2_block_number, TEST_ANCHOR_BLOCK, "should return anchor block");
        assert!(cache.is_some(), "cache should still be populated");
    }

    #[tokio::test]
    async fn test_recovery_reads_anchor_root_and_game_from_one_snapshot() {
        let anchor_game = proxy_addr(0);
        let anchor_root = B256::repeat_byte(0xAA);
        let anchor_block = TEST_BLOCK_INTERVAL;
        let factory = MockDisputeGameFactory { game_count: 1, ..Default::default() };

        let recovery = recovery_full(
            factory,
            HashMap::new(),
            AnchorRoot { root: anchor_root, l2_block_number: anchor_block },
            anchor_game,
            TEST_BLOCK_INTERVAL,
            TEST_BLOCK_INTERVAL,
            None,
        );

        let (state, _) = recover_uncached(&recovery).await;

        assert_eq!(state.parent_address, anchor_game);
        assert_eq!(state.output_root, anchor_root);
        assert_eq!(state.l2_block_number, anchor_block);
    }

    #[tokio::test]
    async fn test_recovery_forward_walk_chain() {
        for (game_count, expected_proxy_index, expected_block) in [
            (1, 0, TEST_BLOCK_INTERVAL),
            (2, 1, TEST_BLOCK_INTERVAL * 2),
            (5, 4, TEST_BLOCK_INTERVAL * 5),
        ] {
            let (factory, output_roots) = game_chain(game_count);
            let recovery = recovery(factory, output_roots);

            let (state, cache) = recover_uncached(&recovery).await;

            assert_eq!(state.parent_address, proxy_addr(expected_proxy_index));
            assert_eq!(state.l2_block_number, expected_block);
            assert_eq!(state.output_root, B256::repeat_byte((expected_proxy_index + 1) as u8));
            assert!(cache.is_some());
        }
    }

    /// The verifier switches to the fast-cadence interval pair at
    /// `FAST_ACTIVATION_BLOCK`, so the walk has to reconstruct 100-block games
    /// before it and 200-block games after it. A proposer that resolved the
    /// interval once at startup would look for a 100-block game at 400, find
    /// `Address::ZERO`, and re-propose over three games that already exist.
    #[tokio::test]
    async fn test_recovery_forward_walk_crosses_fast_activation_block() {
        const SLOW_INTERVAL: NonZeroU64 = NonZeroU64::new(100).unwrap();
        const SLOW_INTERMEDIATE: NonZeroU64 = NonZeroU64::new(50).unwrap();
        const FAST_ACTIVATION_BLOCK: u64 = 300;
        const FAST_INTERVAL: NonZeroU64 = NonZeroU64::new(200).unwrap();
        const FAST_INTERMEDIATE: NonZeroU64 = NonZeroU64::new(100).unwrap();

        // Starting blocks either side of the boundary: 0/100/200 are slow-cadence,
        // 300/500 are fast-cadence.
        let mut uuid_games = HashMap::new();
        let mut output_roots = HashMap::new();
        let mut parent = Address::ZERO;
        let mut starting_block = TEST_ANCHOR_BLOCK;
        for index in 0..5u64 {
            let intervals = if starting_block < FAST_ACTIVATION_BLOCK {
                Intervals {
                    block_interval: SLOW_INTERVAL,
                    intermediate_block_interval: SLOW_INTERMEDIATE,
                }
            } else {
                Intervals {
                    block_interval: FAST_INTERVAL,
                    intermediate_block_interval: FAST_INTERMEDIATE,
                }
            };
            let target_block = starting_block + intervals.block_interval.get();
            let root_claim = B256::repeat_byte((index + 1) as u8);
            let intermediate_blocks = intervals.intermediate_block_numbers(starting_block).unwrap();
            let intermediate_roots = intermediate_blocks
                .iter()
                .map(|&block| {
                    if block == target_block { root_claim } else { B256::repeat_byte(block as u8) }
                })
                .collect::<Vec<_>>();
            output_roots
                .extend(intermediate_blocks.into_iter().zip(intermediate_roots.iter().copied()));

            let key = game_lookup_key(
                starting_block,
                parent,
                intervals.block_interval.get(),
                intervals.intermediate_block_interval.get(),
                &intermediate_roots,
            )
            .unwrap();
            let proxy = proxy_addr(index);
            uuid_games.insert((TEST_GAME_TYPE, key.root_claim, key.extra_data), proxy);

            parent = proxy;
            starting_block = target_block;
        }
        assert_eq!(starting_block, 700, "fixture should span both interval regimes");

        let fixture = |intervals| {
            recovery_with_intervals(
                MockDisputeGameFactory {
                    game_count: 5,
                    uuid_games: uuid_games.clone(),
                    ..Default::default()
                },
                output_roots.clone(),
                test_anchor_root(TEST_ANCHOR_BLOCK),
                Address::ZERO,
                intervals,
                None,
            )
        };

        let denim_aware = fixture(test_interval_resolver(MockAggregateVerifier {
            block_interval: SLOW_INTERVAL.get(),
            intermediate_block_interval: SLOW_INTERMEDIATE.get(),
            fast_activation_block: FAST_ACTIVATION_BLOCK,
            fast_block_interval: FAST_INTERVAL.get(),
            fast_intermediate_block_interval: FAST_INTERMEDIATE.get(),
            ..Default::default()
        }));
        let (state, _) = recover_uncached(&denim_aware).await;
        assert_eq!(state.l2_block_number, 700, "walk must not stall at the cadence boundary");
        assert_eq!(state.parent_address, proxy_addr(4));

        // The slow-cadence pair applied everywhere is the bug this guards against:
        // the walk looks for a 100-block game at 400 and stops at the boundary.
        let stale =
            fixture(test_fixed_interval_resolver(SLOW_INTERVAL.get(), SLOW_INTERMEDIATE.get()));
        let (state, _) = recover_uncached(&stale).await;
        assert_eq!(state.l2_block_number, FAST_ACTIVATION_BLOCK);
    }

    #[tokio::test]
    async fn test_recovery_propagates_games_lookup_failure() {
        let (mut factory, output_roots) = game_chain(2);
        factory.games_should_fail = true;

        let recovery = recovery(factory, output_roots);

        let mut cache: Option<ProofRecoveryCache> = None;
        let result = recovery.recover_latest_state(&mut cache, u64::MAX).await;

        assert!(matches!(result, Err(ProposerError::Contract(_))));
    }

    #[tokio::test]
    async fn test_recovery_forward_walk_stops_at_safe_head() {
        let (factory, output_roots) = game_chain(3);

        let recovery = recovery_full(
            factory,
            output_roots,
            test_anchor_root(TEST_ANCHOR_BLOCK),
            Address::ZERO,
            TEST_BLOCK_INTERVAL,
            TEST_BLOCK_INTERVAL,
            Some(TEST_BLOCK_INTERVAL * 2),
        );

        let (state, _) = recover_uncached(&recovery).await;

        assert_eq!(state.parent_address, proxy_addr(1), "should stop at game 1");
        assert_eq!(state.l2_block_number, TEST_BLOCK_INTERVAL * 2);
    }

    #[tokio::test]
    async fn test_recovery_walk_bounded_by_finalized_head() {
        // Games exist on-chain for blocks 1..=4, but finalized only covers block 2.
        let (factory, output_roots) = game_chain(4);
        let recovery = recovery(factory, output_roots);

        let mut cache: Option<ProofRecoveryCache> = None;
        let state =
            recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 2).await.unwrap();
        assert_eq!(state.l2_block_number, TEST_BLOCK_INTERVAL * 2, "walk stops at finalized head");
        assert_eq!(state.parent_address, proxy_addr(1), "cursor is the last finalized game");

        // Finalized rises to cover every game. game_count is unchanged, yet the
        // cursor must still advance over the games that already existed.
        let state =
            recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 4).await.unwrap();
        assert_eq!(
            state.l2_block_number,
            TEST_BLOCK_INTERVAL * 4,
            "cursor advances when finalized rises, without any new game"
        );
        assert_eq!(state.parent_address, proxy_addr(3));
    }

    #[tokio::test]
    async fn test_recovery_cache_hit_verifies_tip_on_l1() {
        let (mock_factory, output_roots) = game_chain(1);
        let game_proxy = proxy_addr(0);
        let factory = Arc::new(StatefulDisputeGameFactory {
            game_count: std::sync::Mutex::new(mock_factory.game_count),
            uuid_games: std::sync::Mutex::new(mock_factory.uuid_games),
            games_should_fail: std::sync::atomic::AtomicBool::new(false),
            ..Default::default()
        });
        let recovery = ProofRecovery::new(
            ProofRecoveryConfig {
                game_type: TEST_GAME_TYPE,
                anchor_state_registry_address: Address::ZERO,
                scan_concurrency: 8,
            },
            Arc::new(MockRollupClient {
                sync_status: test_sync_status(TEST_BLOCK_INTERVAL, B256::ZERO),
                output_roots,
                max_safe_block: None,
            }),
            Arc::new(MockAnchorStateRegistry {
                anchor_root: test_anchor_root(TEST_ANCHOR_BLOCK),
                anchor_game: Address::ZERO,
            }),
            Arc::<StatefulDisputeGameFactory>::clone(&factory),
            test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL),
        );

        let (state1, mut cache) = recover_uncached(&recovery).await;
        assert!(cache.is_some(), "cache should be populated after first call");
        assert_eq!(state1.parent_address, game_proxy);
        assert_eq!(state1.l2_block_number, TEST_BLOCK_INTERVAL);
        assert_eq!(
            cache.as_ref().unwrap().tip_key().map(|key| key.target_block),
            Some(TEST_BLOCK_INTERVAL),
        );
        let saved_cache = cache.clone();

        // Transient L1 RPC failure while verifying the cached tip returns an error and preserves cache.
        factory.games_should_fail.store(true, Ordering::SeqCst);
        let err = recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL).await;
        assert!(matches!(err, Err(ProposerError::Contract(_))));
        assert_eq!(cache, saved_cache, "transient L1 error must preserve cache");

        // Once L1 responds, verifying the tip returns the cached state at a quiet head.
        factory.games_should_fail.store(false, Ordering::SeqCst);
        let state2 = recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL).await.unwrap();
        assert_eq!(state2, state1);
    }

    #[tokio::test]
    async fn test_recovery_cache_incremental_resumes_mid_chain() {
        let (mock_factory, output_roots) = game_chain(5);
        let first_key = game_lookup_key(
            TEST_ANCHOR_BLOCK,
            Address::ZERO,
            TEST_BLOCK_INTERVAL,
            TEST_BLOCK_INTERVAL,
            &[output_roots[&TEST_BLOCK_INTERVAL]],
        )
        .unwrap();
        let factory = Arc::new(StatefulDisputeGameFactory {
            game_count: std::sync::Mutex::new(mock_factory.game_count),
            uuid_games: std::sync::Mutex::new(mock_factory.uuid_games),
            games_should_fail: std::sync::atomic::AtomicBool::new(false),
            ..Default::default()
        });
        let recovery = ProofRecovery::new(
            ProofRecoveryConfig {
                game_type: TEST_GAME_TYPE,
                anchor_state_registry_address: Address::ZERO,
                scan_concurrency: 8,
            },
            Arc::new(MockRollupClient {
                sync_status: test_sync_status(0, B256::ZERO),
                output_roots,
                max_safe_block: None,
            }),
            Arc::new(MockAnchorStateRegistry {
                anchor_root: test_anchor_root(TEST_ANCHOR_BLOCK),
                anchor_game: Address::ZERO,
            }),
            Arc::<StatefulDisputeGameFactory>::clone(&factory),
            test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL),
        );

        let mut cache: Option<ProofRecoveryCache> = None;
        let mid_state =
            recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 3).await.unwrap();
        assert_eq!(mid_state.parent_address, proxy_addr(2));
        assert_eq!(mid_state.l2_block_number, TEST_BLOCK_INTERVAL * 3);

        // Remove game 0 so a full walk from anchor would stop at block 0, proving recovery
        // actually verified game 2 and resumed incrementally from the cached tip.
        factory.reorg_replace(TEST_GAME_TYPE, &first_key, None, 5);

        let state = recovery.recover_latest_state(&mut cache, u64::MAX).await.unwrap();

        assert_eq!(state.parent_address, proxy_addr(4), "should reach game 4 from cached tip");
        assert_eq!(state.l2_block_number, TEST_BLOCK_INTERVAL * 5);
        assert_eq!(
            cache.as_ref().unwrap().tip_key().map(|key| key.target_block),
            Some(TEST_BLOCK_INTERVAL * 5),
        );
    }

    #[tokio::test]
    async fn test_recovery_cache_incremental_unrelated_games() {
        let (factory, output_roots) = game_chain(1);
        let mut factory_with_extra_count = factory;
        factory_with_extra_count.game_count = 2;

        let recovery = recovery(factory_with_extra_count, output_roots);
        let (state1, mut cache) = recover_uncached(&recovery).await;
        assert_eq!(state1.parent_address, proxy_addr(0));

        let state = recovery.recover_latest_state(&mut cache, u64::MAX).await.unwrap();

        assert_eq!(state.parent_address, proxy_addr(0), "should remain at game 0");
        assert_eq!(state.l2_block_number, TEST_BLOCK_INTERVAL);
        assert_eq!(
            cache.as_ref().unwrap().tip_key().map(|key| key.target_block),
            Some(TEST_BLOCK_INTERVAL),
        );
    }

    #[tokio::test]
    async fn test_recovery_cache_invalidated_when_cached_tip_missing() {
        let (factory, output_roots) = game_chain(1);
        let missing_key = game_lookup_key(
            TEST_BLOCK_INTERVAL * 4,
            proxy_addr(98),
            TEST_BLOCK_INTERVAL,
            TEST_BLOCK_INTERVAL,
            &[B256::repeat_byte(0xDD)],
        )
        .unwrap();
        let mut seed = ProofRecoveryCache::at_anchor(test_anchor_state(TEST_ANCHOR_BLOCK));
        seed.push_game(proxy_addr(99), missing_key);
        let mut cache = Some(seed);

        let recovery = recovery(factory, output_roots);
        let state = recovery.recover_latest_state(&mut cache, u64::MAX).await.unwrap();

        assert_eq!(state.parent_address, proxy_addr(0), "reorg: should find the 1 remaining game");
        assert_eq!(state.l2_block_number, TEST_BLOCK_INTERVAL);
        assert_eq!(
            cache.as_ref().unwrap().tip_key().map(|key| key.target_block),
            Some(TEST_BLOCK_INTERVAL),
        );
    }

    #[tokio::test]
    async fn test_recovery_cache_full_walk_when_anchor_past_tip() {
        let anchor_block = TEST_BLOCK_INTERVAL * 4;
        let (factory, output_roots) =
            game_chain_full(1, anchor_block, TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL);
        let stale_key = game_lookup_key(
            TEST_ANCHOR_BLOCK,
            Address::ZERO,
            TEST_BLOCK_INTERVAL,
            TEST_BLOCK_INTERVAL,
            &[B256::repeat_byte(0xDD)],
        )
        .unwrap();
        let mut seed = ProofRecoveryCache::at_anchor(test_anchor_state(TEST_ANCHOR_BLOCK));
        seed.push_game(proxy_addr(99), stale_key);
        let mut cache = Some(seed);

        let recovery = recovery_full(
            factory,
            output_roots,
            test_anchor_root(anchor_block),
            Address::ZERO,
            TEST_BLOCK_INTERVAL,
            TEST_BLOCK_INTERVAL,
            None,
        );
        let state = recovery.recover_latest_state(&mut cache, u64::MAX).await.unwrap();

        assert_eq!(state.parent_address, proxy_addr(0));
        assert_eq!(state.l2_block_number, anchor_block + TEST_BLOCK_INTERVAL);
    }

    #[tokio::test]
    async fn test_recovery_forward_walk_with_intermediate_roots() {
        const RECOVERY_BI: u64 = 4;
        const RECOVERY_IBI: u64 = 2;

        let (factory, output_roots) =
            game_chain_full(2, TEST_ANCHOR_BLOCK, RECOVERY_BI, RECOVERY_IBI);

        let recovery = recovery_full(
            factory,
            output_roots,
            test_anchor_root(TEST_ANCHOR_BLOCK),
            Address::ZERO,
            RECOVERY_BI,
            RECOVERY_IBI,
            None,
        );

        let (state, _) = recover_uncached(&recovery).await;

        assert_eq!(state.parent_address, proxy_addr(1));
        assert_eq!(state.l2_block_number, RECOVERY_BI * 2);
    }

    #[tokio::test]
    async fn test_try_recover_and_plan_detects_orphaned_cached_tip_at_quiet_head() {
        let target_block = TEST_BLOCK_INTERVAL;
        let root = B256::repeat_byte(0x01);
        let orphaned_game = proxy_addr(0);
        let key = game_lookup_key(
            TEST_ANCHOR_BLOCK,
            Address::ZERO,
            TEST_BLOCK_INTERVAL,
            TEST_BLOCK_INTERVAL,
            &[root],
        )
        .unwrap();
        let factory = Arc::new(StatefulDisputeGameFactory::default());
        factory.insert_game(TEST_GAME_TYPE, &key, orphaned_game);

        let recovery = ProofRecovery::new(
            ProofRecoveryConfig {
                game_type: TEST_GAME_TYPE,
                anchor_state_registry_address: Address::ZERO,
                scan_concurrency: 8,
            },
            Arc::new(MockRollupClient {
                sync_status: test_sync_status(target_block, B256::ZERO),
                output_roots: HashMap::from([(target_block, root)]),
                max_safe_block: None,
            }),
            Arc::new(MockAnchorStateRegistry {
                anchor_root: test_anchor_root(TEST_ANCHOR_BLOCK),
                anchor_game: Address::ZERO,
            }),
            Arc::clone(&factory) as Arc<dyn DisputeGameFactoryClient>,
            test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL),
        );

        let mut cache: Option<ProofRecoveryCache> = None;
        let (state1, head1) = recovery.try_recover_and_plan(&mut cache).await.unwrap();
        assert_eq!(head1, target_block);
        assert_eq!(state1.parent_address, orphaned_game);
        assert_eq!(state1.l2_block_number, target_block);

        // Pre-finality L1 reorg orphans the cached game while finalized_head stays quiet.
        factory.reorg_clear(0);

        let (state2, head2) = recovery.try_recover_and_plan(&mut cache).await.unwrap();
        assert_eq!(head2, target_block);
        assert_eq!(
            state2.l2_block_number, TEST_ANCHOR_BLOCK,
            "quiet-head recovery must detect orphaned cached tip and roll back to anchor"
        );
        assert_eq!(state2.parent_address, Address::ZERO);
    }

    #[tokio::test]
    async fn test_recovery_reorg_with_unchanged_or_higher_game_count_invalidates_cached_tip() {
        let block1 = TEST_BLOCK_INTERVAL;
        let block2 = TEST_BLOCK_INTERVAL * 2;
        let root1 = B256::repeat_byte(0x01);
        let root2 = B256::repeat_byte(0x02);
        let orphaned_game = proxy_addr(0);
        let canonical_game = proxy_addr(9);
        let key1 = game_lookup_key(
            TEST_ANCHOR_BLOCK,
            Address::ZERO,
            TEST_BLOCK_INTERVAL,
            TEST_BLOCK_INTERVAL,
            &[root1],
        )
        .unwrap();
        let factory = Arc::new(StatefulDisputeGameFactory::default());
        factory.insert_game(TEST_GAME_TYPE, &key1, orphaned_game);

        let recovery = ProofRecovery::new(
            ProofRecoveryConfig {
                game_type: TEST_GAME_TYPE,
                anchor_state_registry_address: Address::ZERO,
                scan_concurrency: 8,
            },
            Arc::new(MockRollupClient {
                sync_status: test_sync_status(block2, B256::ZERO),
                output_roots: HashMap::from([(block1, root1), (block2, root2)]),
                max_safe_block: None,
            }),
            Arc::new(MockAnchorStateRegistry {
                anchor_root: test_anchor_root(TEST_ANCHOR_BLOCK),
                anchor_game: Address::ZERO,
            }),
            Arc::clone(&factory) as Arc<dyn DisputeGameFactoryClient>,
            test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL),
        );

        // Populate cache with orphaned_game at block1.
        let mut cache: Option<ProofRecoveryCache> = None;
        let state = recovery.recover_latest_state(&mut cache, block1).await.unwrap();
        assert_eq!(state.parent_address, orphaned_game);
        assert_eq!(state.l2_block_number, block1);

        // Case 1: L1 reorg removes orphaned_game, but another unrelated game keeps game_count == 1.
        // At a quiet head (block1), recovery must still roll back to anchor.
        factory.reorg_clear(1);
        let state_quiet = recovery.recover_latest_state(&mut cache, block1).await.unwrap();
        assert_eq!(state_quiet.l2_block_number, TEST_ANCHOR_BLOCK);
        assert_eq!(state_quiet.parent_address, Address::ZERO);

        // Re-seed orphaned_game, cache it, then reorg with higher game_count and an advancing head.
        factory.insert_game(TEST_GAME_TYPE, &key1, orphaned_game);
        let state = recovery.recover_latest_state(&mut cache, block1).await.unwrap();
        assert_eq!(state.parent_address, orphaned_game);

        // Case 2: L1 reorg removes orphaned_game while game_count increases; advancing finalized_head
        // must not resume from orphaned_game (which would cause InvalidParentGame for block2).
        factory.reorg_clear(5);
        let state_advancing = recovery.recover_latest_state(&mut cache, block2).await.unwrap();
        assert_eq!(state_advancing.l2_block_number, TEST_ANCHOR_BLOCK);
        assert_eq!(state_advancing.parent_address, Address::ZERO);

        // Case 3: L1 reorg replaces orphaned_game with canonical_game at a different proxy address
        // with the same game_count; advancing finalized_head must recover canonical_game, not orphaned_game.
        factory.reorg_clear(0);
        factory.insert_game(TEST_GAME_TYPE, &key1, orphaned_game);
        let state = recovery.recover_latest_state(&mut cache, block1).await.unwrap();
        assert_eq!(state.parent_address, orphaned_game);

        factory.reorg_replace(TEST_GAME_TYPE, &key1, Some(canonical_game), 1);
        let state_replaced = recovery.recover_latest_state(&mut cache, block2).await.unwrap();
        assert_eq!(state_replaced.l2_block_number, block1);
        assert_eq!(state_replaced.parent_address, canonical_game);
    }

    #[tokio::test]
    async fn test_recovery_detects_anchor_reorg_when_cached_state_is_anchor() {
        let anchor_v1 = AnchorSnapshot {
            anchor_root: AnchorRoot { root: B256::repeat_byte(0x11), l2_block_number: 0 },
            anchor_game: proxy_addr(1),
        };
        let anchor_v2 = AnchorSnapshot {
            anchor_root: AnchorRoot { root: B256::repeat_byte(0x22), l2_block_number: 0 },
            anchor_game: proxy_addr(2),
        };
        let anchor_registry = Arc::new(StatefulAnchorStateRegistry::new(anchor_v1));
        let recovery = ProofRecovery::new(
            ProofRecoveryConfig {
                game_type: TEST_GAME_TYPE,
                anchor_state_registry_address: Address::ZERO,
                scan_concurrency: 8,
            },
            Arc::new(MockRollupClient {
                sync_status: test_sync_status(0, B256::ZERO),
                output_roots: HashMap::new(),
                max_safe_block: None,
            }),
            Arc::clone(&anchor_registry) as Arc<dyn AnchorStateRegistryClient>,
            Arc::new(MockDisputeGameFactory::default()),
            test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL),
        );

        let mut cache: Option<ProofRecoveryCache> = None;
        let (state1, _) = recovery.try_recover_and_plan(&mut cache).await.unwrap();
        assert_eq!(state1.parent_address, anchor_v1.anchor_game);
        assert_eq!(state1.output_root, anchor_v1.anchor_root.root);

        // Pre-finality setAnchorState reorg changes the anchor at the same block.
        anchor_registry.set_snapshot(anchor_v2);
        let (state2, _) = recovery.try_recover_and_plan(&mut cache).await.unwrap();
        assert_eq!(state2.parent_address, anchor_v2.anchor_game);
        assert_eq!(state2.output_root, anchor_v2.anchor_root.root);
    }

    #[tokio::test]
    async fn test_recovery_invalidates_cache_when_anchor_changes_below_tip() {
        let block1 = TEST_BLOCK_INTERVAL;
        let root1 = B256::repeat_byte(0x01);
        let anchor_v1 = AnchorSnapshot {
            anchor_root: test_anchor_root(TEST_ANCHOR_BLOCK),
            anchor_game: proxy_addr(1),
        };
        let anchor_v2 = AnchorSnapshot {
            anchor_root: AnchorRoot {
                root: B256::repeat_byte(0x99),
                l2_block_number: TEST_ANCHOR_BLOCK,
            },
            anchor_game: proxy_addr(2),
        };
        let key1 = game_lookup_key(
            TEST_ANCHOR_BLOCK,
            anchor_v1.anchor_game,
            TEST_BLOCK_INTERVAL,
            TEST_BLOCK_INTERVAL,
            &[root1],
        )
        .unwrap();
        let factory = Arc::new(StatefulDisputeGameFactory::default());
        factory.insert_game(TEST_GAME_TYPE, &key1, proxy_addr(10));
        let anchor_registry = Arc::new(StatefulAnchorStateRegistry::new(anchor_v1));

        let recovery = ProofRecovery::new(
            ProofRecoveryConfig {
                game_type: TEST_GAME_TYPE,
                anchor_state_registry_address: Address::ZERO,
                scan_concurrency: 8,
            },
            Arc::new(MockRollupClient {
                sync_status: test_sync_status(block1, B256::ZERO),
                output_roots: HashMap::from([(block1, root1)]),
                max_safe_block: None,
            }),
            Arc::clone(&anchor_registry) as Arc<dyn AnchorStateRegistryClient>,
            Arc::clone(&factory) as Arc<dyn DisputeGameFactoryClient>,
            test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL),
        );

        let mut cache: Option<ProofRecoveryCache> = None;
        let state1 = recovery.recover_latest_state(&mut cache, block1).await.unwrap();
        assert_eq!(state1.parent_address, proxy_addr(10));
        assert_eq!(state1.l2_block_number, block1);

        // Anchor switches to a different anchor game at block 0 while the old game still exists in factory.
        anchor_registry.set_snapshot(anchor_v2);
        let state2 = recovery.recover_latest_state(&mut cache, block1).await.unwrap();
        assert_eq!(state2.parent_address, anchor_v2.anchor_game);
        assert_eq!(state2.l2_block_number, TEST_ANCHOR_BLOCK);
    }

    #[derive(Debug)]
    struct CountingRollupClient {
        inner: MockRollupClient,
        output_at_block_calls: AtomicUsize,
    }

    impl CountingRollupClient {
        fn new(inner: MockRollupClient) -> Self {
            Self { inner, output_at_block_calls: AtomicUsize::new(0) }
        }

        fn output_at_block_calls(&self) -> usize {
            self.output_at_block_calls.load(Ordering::SeqCst)
        }

        fn reset_output_at_block_calls(&self) {
            self.output_at_block_calls.store(0, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl RollupProvider for CountingRollupClient {
        async fn rollup_config(&self) -> RpcResult<RollupConfig> {
            self.inner.rollup_config().await
        }

        async fn sync_status(&self) -> RpcResult<SyncStatus> {
            self.inner.sync_status().await
        }

        async fn output_at_block(&self, block_number: u64) -> RpcResult<OutputAtBlock> {
            self.output_at_block_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.output_at_block(block_number).await
        }

        async fn fresh_output_at_block(&self, block_number: u64) -> RpcResult<OutputAtBlock> {
            self.output_at_block(block_number).await
        }
    }

    #[tokio::test]
    async fn test_recovery_anchor_advance_along_cached_chain_resumes_in_o1() {
        let (mock_factory, output_roots) = game_chain(5);
        let factory = Arc::new(StatefulDisputeGameFactory {
            game_count: std::sync::Mutex::new(mock_factory.game_count),
            uuid_games: std::sync::Mutex::new(mock_factory.uuid_games),
            ..Default::default()
        });
        let rollup = Arc::new(CountingRollupClient::new(MockRollupClient {
            sync_status: test_sync_status(TEST_BLOCK_INTERVAL * 5, B256::ZERO),
            output_roots: output_roots.clone(),
            max_safe_block: None,
        }));
        let anchor_registry = Arc::new(StatefulAnchorStateRegistry::new(AnchorSnapshot {
            anchor_root: test_anchor_root(TEST_ANCHOR_BLOCK),
            anchor_game: Address::ZERO,
        }));
        let recovery = ProofRecovery::new(
            ProofRecoveryConfig {
                game_type: TEST_GAME_TYPE,
                anchor_state_registry_address: Address::ZERO,
                scan_concurrency: 8,
            },
            Arc::clone(&rollup) as Arc<dyn RollupProvider>,
            Arc::clone(&anchor_registry) as Arc<dyn AnchorStateRegistryClient>,
            Arc::clone(&factory) as Arc<dyn DisputeGameFactoryClient>,
            test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL),
        );

        let mut cache: Option<ProofRecoveryCache> = None;
        let mid_tip =
            recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 4).await.unwrap();
        assert_eq!(mid_tip.l2_block_number, TEST_BLOCK_INTERVAL * 4);
        assert_eq!(mid_tip.parent_address, proxy_addr(3));

        // Anchor advances to intermediate game 1 (block 1024) while finalized_head advances
        // to game 4 (block 2560): recovery must verify the cached tip (1 games() call),
        // trim the prefix, and walk only game 4 (1 games() call, 1 rollup fetch).
        factory.reset_games_calls();
        rollup.reset_output_at_block_calls();
        let game1_anchor = AnchorSnapshot {
            anchor_root: AnchorRoot {
                root: output_roots[&(TEST_BLOCK_INTERVAL * 2)],
                l2_block_number: TEST_BLOCK_INTERVAL * 2,
            },
            anchor_game: proxy_addr(1),
        };
        anchor_registry.set_snapshot(game1_anchor);

        let tip = recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 5).await.unwrap();
        assert_eq!(tip.l2_block_number, TEST_BLOCK_INTERVAL * 5);
        assert_eq!(tip.parent_address, proxy_addr(4));
        assert_eq!(
            factory.games_calls(),
            2,
            "advancing anchor along chain should verify cached tip (1) and walk only new game 4 (1)"
        );
        assert_eq!(
            rollup.output_at_block_calls(),
            1,
            "advancing anchor along chain must fetch roots only for the new game beyond tip"
        );
        assert_eq!(cache.as_ref().unwrap().anchor().parent_address, proxy_addr(1));
        assert_eq!(cache.as_ref().unwrap().anchor().l2_block_number, TEST_BLOCK_INTERVAL * 2);

        // Anchor advances to intermediate game 2 (block 1536) at a quiet head: recovery must
        // verify only the cached tip in 1 L1 games() call and fetch 0 rollup roots.
        factory.reset_games_calls();
        rollup.reset_output_at_block_calls();
        anchor_registry.set_snapshot(AnchorSnapshot {
            anchor_root: AnchorRoot {
                root: output_roots[&(TEST_BLOCK_INTERVAL * 3)],
                l2_block_number: TEST_BLOCK_INTERVAL * 3,
            },
            anchor_game: proxy_addr(2),
        });

        let state_after_mid =
            recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 5).await.unwrap();
        assert_eq!(state_after_mid, tip);
        assert_eq!(
            factory.games_calls(),
            1,
            "advancing anchor to an intermediate cached game should only verify the cached tip"
        );
        assert_eq!(
            rollup.output_at_block_calls(),
            0,
            "advancing anchor to an intermediate cached game must not refetch intermediate roots"
        );
        assert_eq!(cache.as_ref().unwrap().anchor().parent_address, proxy_addr(2));
        assert_eq!(cache.as_ref().unwrap().anchor().l2_block_number, TEST_BLOCK_INTERVAL * 3);

        // Anchor advances all the way to the cached tip (game 4, block 2560): recovery must
        // update the cache to the anchor directly with 0 games() calls and 0 rollup fetches.
        factory.reset_games_calls();
        rollup.reset_output_at_block_calls();
        anchor_registry.set_snapshot(AnchorSnapshot {
            anchor_root: AnchorRoot {
                root: output_roots[&(TEST_BLOCK_INTERVAL * 5)],
                l2_block_number: TEST_BLOCK_INTERVAL * 5,
            },
            anchor_game: proxy_addr(4),
        });

        let state_at_tip =
            recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 5).await.unwrap();
        assert_eq!(state_at_tip, tip);
        assert_eq!(
            factory.games_calls(),
            0,
            "advancing anchor to the cached tip should require zero games() RPCs"
        );
        assert_eq!(
            rollup.output_at_block_calls(),
            0,
            "advancing anchor to the cached tip should require zero rollup root fetches"
        );
        assert_eq!(cache.as_ref().unwrap().anchor(), tip);
        assert!(cache.as_ref().unwrap().tip_key().is_none());
    }

    #[tokio::test]
    async fn test_recovery_mid_walk_transient_rpc_error_preserves_partial_progress() {
        let (mock_factory, output_roots) = game_chain(5);
        let first_key = game_lookup_key(
            TEST_ANCHOR_BLOCK,
            Address::ZERO,
            TEST_BLOCK_INTERVAL,
            TEST_BLOCK_INTERVAL,
            &[output_roots[&TEST_BLOCK_INTERVAL]],
        )
        .unwrap();
        let factory = Arc::new(StatefulDisputeGameFactory {
            game_count: std::sync::Mutex::new(mock_factory.game_count),
            uuid_games: std::sync::Mutex::new(mock_factory.uuid_games),
            ..Default::default()
        });
        let rollup = Arc::new(CountingRollupClient::new(MockRollupClient {
            sync_status: test_sync_status(TEST_BLOCK_INTERVAL * 5, B256::ZERO),
            output_roots,
            max_safe_block: None,
        }));
        let anchor_registry = Arc::new(StatefulAnchorStateRegistry::new(AnchorSnapshot {
            anchor_root: test_anchor_root(TEST_ANCHOR_BLOCK),
            anchor_game: Address::ZERO,
        }));
        let recovery = ProofRecovery::new(
            ProofRecoveryConfig {
                game_type: TEST_GAME_TYPE,
                anchor_state_registry_address: Address::ZERO,
                scan_concurrency: 8,
            },
            Arc::clone(&rollup) as Arc<dyn RollupProvider>,
            Arc::clone(&anchor_registry) as Arc<dyn AnchorStateRegistryClient>,
            Arc::clone(&factory) as Arc<dyn DisputeGameFactoryClient>,
            test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL),
        );

        // Step-1 transient error on a cold start returns Err and leaves cache empty.
        let mut cache: Option<ProofRecoveryCache> = None;
        factory.set_fail_games_after(Some(0));
        let err = recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 5).await;
        assert!(matches!(err, Err(ProposerError::Contract(_))));
        assert!(cache.is_none(), "step-1 cold-start failure must not populate cache");

        // Mid-walk transient error after verifying games 0 and 1 returns Err so callers
        // never act on partial state, while saving progress up to game 1 in cache.
        factory.reset_games_calls();
        factory.set_fail_games_after(Some(2));
        let err = recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 5).await;
        assert!(matches!(err, Err(ProposerError::Contract(_))));
        let partial = cache.as_ref().expect("mid-walk failure should save verified progress");
        assert_eq!(partial.tip().l2_block_number, TEST_BLOCK_INTERVAL * 2);
        assert_eq!(partial.tip().parent_address, proxy_addr(1));

        // Next tick verifies game 1 in 1 RPC and resumes from game 2..=4 without re-walking
        // games 0..=1. Remove game 0 so a full re-walk from anchor would stop at block 0.
        factory.reorg_replace(TEST_GAME_TYPE, &first_key, None, 5);
        factory.set_fail_games_after(None);
        factory.reset_games_calls();
        rollup.reset_output_at_block_calls();

        let state =
            recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 5).await.unwrap();
        assert_eq!(state.l2_block_number, TEST_BLOCK_INTERVAL * 5);
        assert_eq!(state.parent_address, proxy_addr(4));
        assert_eq!(
            factory.games_calls(),
            4,
            "resume should verify game 1 (1 call) and walk games 2..=4 (3 calls)"
        );
        assert_eq!(
            rollup.output_at_block_calls(),
            3,
            "resume should fetch roots only for games 2..=4"
        );

        // Transient error on the first forward_walk step after a verified cached tip must
        // preserve the verified cache instead of dropping it.
        let saved_cache = cache.clone();
        factory.reset_games_calls();
        factory.set_fail_games_after(Some(1)); // Allow tip verification, fail next step.
        let err = recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 6).await;
        assert!(matches!(err, Err(ProposerError::Contract(_))));
        assert_eq!(
            cache, saved_cache,
            "transient error on first forward_walk step must preserve verified cache"
        );
    }

    #[tokio::test]
    async fn test_recovery_anchor_advance_with_reorged_tip_invalidates_and_walks_from_new_anchor() {
        let (mock_factory, output_roots) = game_chain(5);
        let tip_key = game_lookup_key(
            TEST_BLOCK_INTERVAL * 4,
            proxy_addr(3),
            TEST_BLOCK_INTERVAL,
            TEST_BLOCK_INTERVAL,
            &[output_roots[&(TEST_BLOCK_INTERVAL * 5)]],
        )
        .unwrap();
        let factory = Arc::new(StatefulDisputeGameFactory {
            game_count: std::sync::Mutex::new(mock_factory.game_count),
            uuid_games: std::sync::Mutex::new(mock_factory.uuid_games),
            ..Default::default()
        });
        let anchor_registry = Arc::new(StatefulAnchorStateRegistry::new(AnchorSnapshot {
            anchor_root: test_anchor_root(TEST_ANCHOR_BLOCK),
            anchor_game: Address::ZERO,
        }));
        let recovery = ProofRecovery::new(
            ProofRecoveryConfig {
                game_type: TEST_GAME_TYPE,
                anchor_state_registry_address: Address::ZERO,
                scan_concurrency: 8,
            },
            Arc::new(MockRollupClient {
                sync_status: test_sync_status(TEST_BLOCK_INTERVAL * 5, B256::ZERO),
                output_roots: output_roots.clone(),
                max_safe_block: None,
            }),
            Arc::clone(&anchor_registry) as Arc<dyn AnchorStateRegistryClient>,
            Arc::clone(&factory) as Arc<dyn DisputeGameFactoryClient>,
            test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL),
        );

        let mut cache: Option<ProofRecoveryCache> = None;
        let tip = recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 5).await.unwrap();
        assert_eq!(tip.parent_address, proxy_addr(4));

        // Anchor advances to intermediate game 2 while cached tip (game 4) is simultaneously
        // reorged out of DisputeGameFactory. Recovery must invalidate and walk from game 2.
        anchor_registry.set_snapshot(AnchorSnapshot {
            anchor_root: AnchorRoot {
                root: output_roots[&(TEST_BLOCK_INTERVAL * 3)],
                l2_block_number: TEST_BLOCK_INTERVAL * 3,
            },
            anchor_game: proxy_addr(2),
        });
        factory.reorg_replace(TEST_GAME_TYPE, &tip_key, None, 4);

        let state =
            recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 5).await.unwrap();
        assert_eq!(
            state.l2_block_number,
            TEST_BLOCK_INTERVAL * 4,
            "should roll back to game 3 after walking from new anchor game 2"
        );
        assert_eq!(state.parent_address, proxy_addr(3));
        assert_eq!(cache.as_ref().unwrap().anchor().parent_address, proxy_addr(2));
    }

    #[tokio::test]
    async fn test_recovery_non_ancestor_anchor_change_invalidates_and_walks_from_new_anchor() {
        let (mock_factory, output_roots) = game_chain(5);
        let factory = Arc::new(StatefulDisputeGameFactory {
            game_count: std::sync::Mutex::new(mock_factory.game_count),
            uuid_games: std::sync::Mutex::new(mock_factory.uuid_games),
            ..Default::default()
        });
        let rollup = Arc::new(CountingRollupClient::new(MockRollupClient {
            sync_status: test_sync_status(TEST_BLOCK_INTERVAL * 6, B256::ZERO),
            output_roots: output_roots.clone(),
            max_safe_block: None,
        }));
        let anchor_registry = Arc::new(StatefulAnchorStateRegistry::new(AnchorSnapshot {
            anchor_root: test_anchor_root(TEST_ANCHOR_BLOCK),
            anchor_game: Address::ZERO,
        }));
        let recovery = ProofRecovery::new(
            ProofRecoveryConfig {
                game_type: TEST_GAME_TYPE,
                anchor_state_registry_address: Address::ZERO,
                scan_concurrency: 8,
            },
            Arc::clone(&rollup) as Arc<dyn RollupProvider>,
            Arc::clone(&anchor_registry) as Arc<dyn AnchorStateRegistryClient>,
            Arc::clone(&factory) as Arc<dyn DisputeGameFactoryClient>,
            test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL),
        );

        let mut cache: Option<ProofRecoveryCache> = None;
        let tip = recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 5).await.unwrap();
        assert_eq!(tip.parent_address, proxy_addr(4));

        // Case 1: Same block and root as cached game 2, but a different anchor game address.
        let different_addr_anchor = AnchorSnapshot {
            anchor_root: AnchorRoot {
                root: output_roots[&(TEST_BLOCK_INTERVAL * 3)],
                l2_block_number: TEST_BLOCK_INTERVAL * 3,
            },
            anchor_game: proxy_addr(90),
        };
        anchor_registry.set_snapshot(different_addr_anchor);
        let state =
            recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 5).await.unwrap();
        assert_eq!(state.l2_block_number, TEST_BLOCK_INTERVAL * 3);
        assert_eq!(state.parent_address, proxy_addr(90));

        // Re-populate full 5-game chain from block 0.
        anchor_registry.set_snapshot(AnchorSnapshot {
            anchor_root: test_anchor_root(TEST_ANCHOR_BLOCK),
            anchor_game: Address::ZERO,
        });
        let _ = recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 5).await.unwrap();

        // Case 2: Same block and game address as cached game 2, but a different output root.
        // Must invalidate the cache and walk from the new anchor rather than taking the O(1)
        // cached-chain path.
        let different_root_anchor = AnchorSnapshot {
            anchor_root: AnchorRoot {
                root: B256::repeat_byte(0xFE),
                l2_block_number: TEST_BLOCK_INTERVAL * 3,
            },
            anchor_game: proxy_addr(2),
        };
        factory.reset_games_calls();
        rollup.reset_output_at_block_calls();
        anchor_registry.set_snapshot(different_root_anchor);
        let state =
            recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 5).await.unwrap();
        assert_eq!(state.l2_block_number, TEST_BLOCK_INTERVAL * 5);
        assert_eq!(
            factory.games_calls(),
            2,
            "different anchor root must invalidate cache and walk games 3..=4 from new anchor"
        );
        assert_eq!(
            rollup.output_at_block_calls(),
            2,
            "different anchor root must invalidate cache and refetch roots from new anchor"
        );
        assert_eq!(cache.as_ref().unwrap().anchor().output_root, B256::repeat_byte(0xFE));

        // Case 3: Anchor jumps past cached tip (cached tip at block 1024, anchor jumps to 2048).
        anchor_registry.set_snapshot(AnchorSnapshot {
            anchor_root: test_anchor_root(TEST_ANCHOR_BLOCK),
            anchor_game: Address::ZERO,
        });
        let _ = recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 2).await.unwrap();
        anchor_registry.set_snapshot(AnchorSnapshot {
            anchor_root: AnchorRoot {
                root: output_roots[&(TEST_BLOCK_INTERVAL * 4)],
                l2_block_number: TEST_BLOCK_INTERVAL * 4,
            },
            anchor_game: proxy_addr(3),
        });
        let state =
            recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 5).await.unwrap();
        assert_eq!(state.l2_block_number, TEST_BLOCK_INTERVAL * 5);
        assert_eq!(state.parent_address, proxy_addr(4));

        // Case 4: Anchor reverts to an earlier block before cached.anchor (2048 -> 0).
        anchor_registry.set_snapshot(AnchorSnapshot {
            anchor_root: test_anchor_root(TEST_ANCHOR_BLOCK),
            anchor_game: Address::ZERO,
        });
        let state =
            recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 2).await.unwrap();
        assert_eq!(state.l2_block_number, TEST_BLOCK_INTERVAL * 2);
        assert_eq!(state.parent_address, proxy_addr(1));
        assert_eq!(cache.as_ref().unwrap().anchor().l2_block_number, TEST_ANCHOR_BLOCK);
    }

    #[tokio::test]
    async fn test_recovery_transient_rpc_error_during_anchor_advance_tip_verify_preserves_cache() {
        let (mock_factory, output_roots) = game_chain(5);
        let factory = Arc::new(StatefulDisputeGameFactory {
            game_count: std::sync::Mutex::new(mock_factory.game_count),
            uuid_games: std::sync::Mutex::new(mock_factory.uuid_games),
            ..Default::default()
        });
        let rollup = Arc::new(CountingRollupClient::new(MockRollupClient {
            sync_status: test_sync_status(TEST_BLOCK_INTERVAL * 5, B256::ZERO),
            output_roots: output_roots.clone(),
            max_safe_block: None,
        }));
        let anchor_registry = Arc::new(StatefulAnchorStateRegistry::new(AnchorSnapshot {
            anchor_root: test_anchor_root(TEST_ANCHOR_BLOCK),
            anchor_game: Address::ZERO,
        }));
        let recovery = ProofRecovery::new(
            ProofRecoveryConfig {
                game_type: TEST_GAME_TYPE,
                anchor_state_registry_address: Address::ZERO,
                scan_concurrency: 8,
            },
            Arc::clone(&rollup) as Arc<dyn RollupProvider>,
            Arc::clone(&anchor_registry) as Arc<dyn AnchorStateRegistryClient>,
            Arc::clone(&factory) as Arc<dyn DisputeGameFactoryClient>,
            test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL),
        );

        let mut cache: Option<ProofRecoveryCache> = None;
        let tip = recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 5).await.unwrap();
        let saved_cache = cache.clone();

        // Advance anchor to intermediate game 2 while L1 tip verification fails transiently.
        anchor_registry.set_snapshot(AnchorSnapshot {
            anchor_root: AnchorRoot {
                root: output_roots[&(TEST_BLOCK_INTERVAL * 3)],
                l2_block_number: TEST_BLOCK_INTERVAL * 3,
            },
            anchor_game: proxy_addr(2),
        });
        factory.games_should_fail.store(true, Ordering::SeqCst);

        let err = recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 5).await;
        assert!(matches!(err, Err(ProposerError::Contract(_))));
        assert_eq!(
            cache, saved_cache,
            "transient L1 error during anchor-advance tip verify must preserve cache unchanged"
        );

        // Once L1 recovers, tip verification succeeds in O(1) RPCs and trims the anchor prefix.
        factory.games_should_fail.store(false, Ordering::SeqCst);
        factory.reset_games_calls();
        rollup.reset_output_at_block_calls();

        let state =
            recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 5).await.unwrap();
        assert_eq!(state, tip);
        assert_eq!(factory.games_calls(), 1);
        assert_eq!(rollup.output_at_block_calls(), 0);
        assert_eq!(cache.as_ref().unwrap().anchor().parent_address, proxy_addr(2));
    }
}
