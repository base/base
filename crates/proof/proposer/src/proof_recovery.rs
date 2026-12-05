//! Recovers proposer onchain state from submitted dispute games.

use std::sync::Arc;

use alloy_primitives::Address;
use base_optimism_rpc::SyncStatus;
use base_proof_contracts::{AnchorStateRegistryClient, DisputeGameFactoryClient, game_lookup_key};
use base_proof_rpc::{RollupProvider, RpcError};
use futures::{StreamExt, TryStreamExt, stream};
use tracing::{debug, info, warn};

use crate::{
    Metrics, driver::RecoveredState, error::ProposerError, proposal_intervals::IntervalResolver,
};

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

/// Cached result from the last successful recovery walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProofRecoveryCache {
    /// Factory `game_count` at the time of the walk.
    pub game_count: u64,
    /// Recovered onchain state from the walk.
    pub state: RecoveredState,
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

    /// Attempts to recover onchain state and fetch the latest rollup sync status.
    ///
    /// Returns `None` if any step fails (logged as warnings), allowing the
    /// caller to fall through to the poll-tick sleep.
    pub async fn try_recover_and_plan(
        &self,
        cache: &mut Option<ProofRecoveryCache>,
    ) -> Option<(RecoveredState, SyncStatus)> {
        let sync_status = match self.rollup_client.sync_status().await {
            Ok(status) => status,
            Err(e) => {
                warn!(error = %e, "Failed to fetch sync status, retrying next tick");
                Metrics::errors_total(ProposerError::Rpc(e).metric_label()).increment(1);
                return None;
            }
        };
        let finalized_head = sync_status.finalized_l2.number;

        if let Some(cached) = cache.as_ref() {
            match self.intervals.next_target(cached.state.l2_block_number, finalized_head).await {
                Ok(Some(_)) => {}
                Ok(None) => {
                    debug!(
                        finalized_head,
                        cached_block = cached.state.l2_block_number,
                        "Finalized head below next proposal target, skipping recovery"
                    );
                    return Some((cached.state, sync_status));
                }
                Err(e) => {
                    warn!(error = %e, "Failed to resolve proposal intervals, retrying next tick");
                    Metrics::errors_total(e.metric_label()).increment(1);
                    return None;
                }
            }
        }

        let state = match self.recover_latest_state(cache, finalized_head).await {
            Ok(s) => s,
            Err(e) => {
                warn!(error = %e, "Failed to recover onchain state, retrying next tick");
                Metrics::errors_total(e.metric_label()).increment(1);
                return None;
            }
        };

        Some((state, sync_status))
    }

    /// Recovers the latest onchain state using a deterministic forward walk
    /// from the anchor root, bounded by `finalized_head`.
    pub async fn recover_latest_state(
        &self,
        cache: &mut Option<ProofRecoveryCache>,
        finalized_head: u64,
    ) -> Result<RecoveredState, ProposerError> {
        let count = self
            .factory_client
            .game_count()
            .await
            .map_err(|e| ProposerError::Contract(format!("recovery game_count failed: {e}")))?;

        // Read the anchor root and anchor game from one L1 snapshot so
        // recovery cannot combine an old root with a newer anchor game.
        let anchor_snapshot = self
            .anchor_registry
            .anchor_snapshot()
            .await
            .map_err(|e| ProposerError::Contract(format!("anchor_snapshot failed: {e}")))?;
        let anchor = anchor_snapshot.anchor_root;
        let usable_cache =
            cache.as_ref().filter(|cached| anchor.l2_block_number <= cached.state.l2_block_number);

        // Trust the cache only when no new games appeared AND finalized has not
        // advanced far enough to admit the next already-existing game. The walk
        // is bounded by finalized_head, so a rising finalized head can extend the
        // cursor over games that already existed (game_count unchanged).
        if let Some(cached) = usable_cache
            && cached.game_count == count
            && self
                .intervals
                .next_target(cached.state.l2_block_number, finalized_head)
                .await?
                .is_none()
        {
            debug!(game_count = count, "No changes since last recovery, returning cached state");
            return Ok(cached.state);
        }

        let start = match usable_cache {
            Some(cached) if count >= cached.game_count => {
                debug!(
                    cached_block = cached.state.l2_block_number,
                    old_count = cached.game_count,
                    new_count = count,
                    "Resuming forward walk from cached tip"
                );
                cached.state
            }
            _ => {
                let parent_address = if anchor_snapshot.anchor_game.is_zero() {
                    self.config.anchor_state_registry_address
                } else {
                    anchor_snapshot.anchor_game
                };

                RecoveredState {
                    parent_address,
                    output_root: anchor.root,
                    l2_block_number: anchor.l2_block_number,
                }
            }
        };

        let state = self.forward_walk(&start, finalized_head).await?;

        *cache = Some(ProofRecoveryCache { game_count: count, state });
        Ok(state)
    }

    /// Performs a deterministic forward walk to find the latest verified game
    /// using UUID-based `games()` lookups, stopping at `finalized_head` so the
    /// recovered cursor never anchors on a non-finalized game.
    async fn forward_walk(
        &self,
        start: &RecoveredState,
        finalized_head: u64,
    ) -> Result<RecoveredState, ProposerError> {
        let mut state = *start;

        loop {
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
                .games(self.config.game_type, key.root_claim, key.extra_data)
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

            state = RecoveredState {
                parent_address: lookup,
                output_root: key.root_claim,
                l2_block_number: key.target_block,
            };
        }

        if state.l2_block_number != start.l2_block_number {
            info!(
                latest_block = state.l2_block_number,
                parent_address = %state.parent_address,
                "Recovery forward walk complete"
            );
        }

        Ok(state)
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, num::NonZeroU64, sync::Arc};

    use alloy_primitives::{Address, B256};
    #[cfg(feature = "metrics")]
    use async_trait::async_trait;
    #[cfg(feature = "metrics")]
    use base_common_genesis::RollupConfig;
    #[cfg(feature = "metrics")]
    use base_optimism_rpc::{OutputAtBlock, SyncStatus};
    use base_proof_contracts::AnchorRoot;
    #[cfg(feature = "metrics")]
    use base_proof_rpc::RpcResult;
    #[cfg(feature = "metrics")]
    use metrics_util::{
        MetricKind,
        debugging::{DebugValue, DebuggingRecorder},
    };

    use super::*;
    use crate::{
        proposal_intervals::Intervals,
        test_utils::{
            MockAggregateVerifier, MockAnchorStateRegistry, MockDisputeGameFactory,
            MockRollupClient, test_anchor_root, test_fixed_interval_resolver,
            test_interval_resolver, test_sync_status,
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

    fn cache(
        game_count: u64,
        parent_address: Address,
        output_root: B256,
        l2_block_number: u64,
    ) -> Option<ProofRecoveryCache> {
        Some(ProofRecoveryCache {
            game_count,
            state: RecoveredState { parent_address, output_root, l2_block_number },
        })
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
    async fn test_recovery_cache_hit_equal_game_count() {
        let (factory, output_roots) = game_chain(1);
        let game_proxy = proxy_addr(0);

        let recovery = recovery(factory, output_roots);

        let (state1, mut cache) = recover_uncached(&recovery).await;
        assert!(cache.is_some(), "cache should be populated after first call");
        assert_eq!(state1.parent_address, game_proxy);
        assert_eq!(state1.l2_block_number, TEST_BLOCK_INTERVAL);
        assert_eq!(cache.as_ref().unwrap().game_count, 1);

        // finalized_head leaves no room past the cached tip, so the short-circuit
        // returns the cached state without re-walking.
        let state2 = recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL).await.unwrap();
        assert_eq!(state2, state1);
    }

    #[tokio::test]
    async fn test_recovery_cache_incremental_resumes_mid_chain() {
        let (factory, output_roots) = game_chain(5);

        let mut cache = cache(3, proxy_addr(2), B256::repeat_byte(0x03), TEST_BLOCK_INTERVAL * 3);

        let recovery = recovery(factory, output_roots);
        let state = recovery.recover_latest_state(&mut cache, u64::MAX).await.unwrap();

        assert_eq!(state.parent_address, proxy_addr(4), "should reach game 4 from cached tip");
        assert_eq!(state.l2_block_number, TEST_BLOCK_INTERVAL * 5);
        assert_eq!(cache.as_ref().unwrap().game_count, 5);
    }

    #[tokio::test]
    async fn test_recovery_cache_incremental_unrelated_games() {
        let (factory, output_roots) = game_chain(1);
        let mut factory_with_extra_count = factory;
        factory_with_extra_count.game_count = 2;

        let recovery = recovery(factory_with_extra_count, output_roots);

        let mut cache = cache(1, proxy_addr(0), B256::repeat_byte(0x01), TEST_BLOCK_INTERVAL);

        let state = recovery.recover_latest_state(&mut cache, u64::MAX).await.unwrap();

        assert_eq!(state.parent_address, proxy_addr(0), "should remain at game 0");
        assert_eq!(state.l2_block_number, TEST_BLOCK_INTERVAL);
        assert_eq!(cache.as_ref().unwrap().game_count, 2, "cache updated to new count");
    }

    #[tokio::test]
    async fn test_recovery_cache_invalidated_by_count_decrease() {
        let (factory, output_roots) = game_chain(1);

        let mut cache = cache(5, proxy_addr(99), B256::repeat_byte(0xDD), 5 * TEST_BLOCK_INTERVAL);

        let recovery = recovery(factory, output_roots);
        let state = recovery.recover_latest_state(&mut cache, u64::MAX).await.unwrap();

        assert_eq!(state.parent_address, proxy_addr(0), "reorg: should find the 1 remaining game");
        assert_eq!(state.l2_block_number, TEST_BLOCK_INTERVAL);
        assert_eq!(cache.as_ref().unwrap().game_count, 1, "reorg: cache should reflect new count");
    }

    #[tokio::test]
    async fn test_recovery_cache_full_walk_when_anchor_past_tip() {
        let anchor_block = TEST_BLOCK_INTERVAL * 4;
        let (factory, output_roots) =
            game_chain_full(1, anchor_block, TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL);

        let mut cache = cache(0, proxy_addr(99), B256::repeat_byte(0xDD), TEST_BLOCK_INTERVAL);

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

    #[cfg(feature = "metrics")]
    struct FailingSyncStatusRollup;

    #[cfg(feature = "metrics")]
    #[async_trait]
    impl RollupProvider for FailingSyncStatusRollup {
        async fn rollup_config(&self) -> RpcResult<RollupConfig> {
            unimplemented!()
        }
        async fn sync_status(&self) -> RpcResult<SyncStatus> {
            Err(RpcError::Connection("mock sync_status failure".into()))
        }
        async fn output_at_block(&self, _: u64) -> RpcResult<OutputAtBlock> {
            unimplemented!()
        }
        async fn fresh_output_at_block(&self, _: u64) -> RpcResult<OutputAtBlock> {
            unimplemented!()
        }
    }

    #[cfg(feature = "metrics")]
    fn error_counter(
        snapshot: &[(
            metrics_util::CompositeKey,
            Option<::metrics::Unit>,
            Option<::metrics::SharedString>,
            DebugValue,
        )],
        error_type: &str,
    ) -> u64 {
        snapshot
            .iter()
            .find_map(|(ck, _, _, value)| {
                (ck.kind() == MetricKind::Counter
                    && ck.key().name() == "base_proposer.errors_total"
                    && ck
                        .key()
                        .labels()
                        .any(|l| l.key() == "error_type" && l.value() == error_type))
                .then_some(value)
            })
            .and_then(|value| match value {
                DebugValue::Counter(count) => Some(*count),
                _ => None,
            })
            .unwrap_or(0)
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn try_recover_and_plan_records_error_metrics() {
        let recorder = DebuggingRecorder::new();

        ::metrics::with_local_recorder(&recorder, || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async {
                // 1. sync_status failure -> "rpc"
                let sync_fail = ProofRecovery::new(
                    ProofRecoveryConfig {
                        game_type: TEST_GAME_TYPE,
                        anchor_state_registry_address: Address::ZERO,
                        scan_concurrency: 8,
                    },
                    Arc::new(FailingSyncStatusRollup),
                    Arc::new(MockAnchorStateRegistry {
                        anchor_root: test_anchor_root(TEST_ANCHOR_BLOCK),
                        anchor_game: Address::ZERO,
                    }),
                    Arc::new(MockDisputeGameFactory::default()),
                    test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL),
                );
                let mut cache_none = None;
                assert!(sync_fail.try_recover_and_plan(&mut cache_none).await.is_none());

                // 2. next_target failure on cached path -> "contract"
                let interval_fail = recovery_with_intervals(
                    MockDisputeGameFactory::default(),
                    HashMap::new(),
                    test_anchor_root(TEST_ANCHOR_BLOCK),
                    Address::ZERO,
                    test_fixed_interval_resolver(0, 50),
                    None,
                );
                let mut populated = cache(0, Address::ZERO, B256::ZERO, TEST_ANCHOR_BLOCK);
                assert!(interval_fail.try_recover_and_plan(&mut populated).await.is_none());

                // 3. recover_latest_state failure -> "contract"
                let (mut factory, output_roots) = game_chain(1);
                factory.games_should_fail = true;
                let recover_fail = ProofRecovery::new(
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
                    Arc::new(factory),
                    test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL),
                );
                let mut cache_none = None;
                assert!(recover_fail.try_recover_and_plan(&mut cache_none).await.is_none());
            });
        });

        let snapshot = recorder.snapshotter().snapshot().into_vec();
        assert_eq!(error_counter(&snapshot, "rpc"), 1);
        assert_eq!(error_counter(&snapshot, "contract"), 2);
    }
}
