//! Recovers proposer onchain state from submitted dispute games.

use std::{num::NonZeroUsize, sync::Arc};

use alloy_primitives::{Address, Bytes};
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
    pub scan_concurrency: NonZeroUsize,
}

/// Cached result from the last recovery walk that verified at least one game or completed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProofRecoveryCache {
    /// Verified path from the anchor (`chain[0]`) to the recovered tip (`chain.last()`).
    chain: Vec<RecoveredState>,
    /// Packed `extraData` for the tip game when the tip is above the anchor.
    tip_extra_data: Option<Bytes>,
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
        // Read the anchor root and anchor game from one L1 snapshot so
        // recovery cannot combine an old root with a newer anchor game.
        let anchor_snapshot = self
            .anchor_registry
            .anchor_snapshot()
            .await
            .map_err(|e| ProposerError::Contract(format!("anchor_snapshot failed: {e}")))?;
        let anchor = anchor_snapshot.anchor_root;
        let anchor_parent = if anchor_snapshot.anchor_game.is_zero() {
            self.config.anchor_state_registry_address
        } else {
            anchor_snapshot.anchor_game
        };
        let anchor_state = RecoveredState {
            parent_address: anchor_parent,
            output_root: anchor.root,
            l2_block_number: anchor.l2_block_number,
        };

        let mut resume_anchor_index = None;
        let mut start = anchor_state;

        if let Some(cached) = cache.as_ref() {
            match cached.chain.iter().position(|state| *state == anchor_state) {
                Some(anchor_index) if anchor_index + 1 < cached.chain.len() => {
                    if let Some((&tip, extra_data)) =
                        cached.chain.last().zip(cached.tip_extra_data.as_ref())
                    {
                        if tip.l2_block_number > finalized_head {
                            // The walk never anchors on a non-finalized game, so a cached
                            // tip above the finalized head is not resumed from either.
                            debug!(
                                cached_block = tip.l2_block_number,
                                finalized_head,
                                "Cached tip exceeds finalized head, restarting recovery from anchor"
                            );
                        } else {
                            // Verify the cached tip game still exists at the same address so L1
                            // reorgs (including same-depth parent swaps) cannot poison the cache.
                            let onchain_tip = self
                                .factory_client
                                .games(self.config.game_type, tip.output_root, extra_data.clone())
                                .await
                                .map_err(|e| {
                                    ProposerError::Contract(format!(
                                        "cached tip game lookup failed at block {}: {e}",
                                        tip.l2_block_number
                                    ))
                                })?;

                            if onchain_tip == tip.parent_address {
                                debug!(
                                    cached_block = tip.l2_block_number,
                                    pruned_games = anchor_index,
                                    "Resuming forward walk from cached tip"
                                );
                                resume_anchor_index = Some(anchor_index);
                                start = tip;
                            } else {
                                info!(
                                    cached_block = tip.l2_block_number,
                                    cached_parent = %tip.parent_address,
                                    onchain_parent = %onchain_tip,
                                    "Cached tip game changed or missing onchain, restarting recovery from anchor"
                                );
                            }
                        }
                    }
                }
                Some(anchor_index) => {
                    if anchor_index > 0 {
                        debug!(
                            anchor_block = anchor_state.l2_block_number,
                            anchor_parent = %anchor_state.parent_address,
                            pruned_games = anchor_index,
                            "Anchor caught up to cached tip"
                        );
                    }
                    resume_anchor_index = Some(anchor_index);
                }
                None => {
                    if let Some(cached_anchor) = cached.chain.first() {
                        info!(
                            cached_anchor_block = cached_anchor.l2_block_number,
                            cached_anchor_parent = %cached_anchor.parent_address,
                            anchor_block = anchor_state.l2_block_number,
                            anchor_parent = %anchor_state.parent_address,
                            "Anchor state left cached chain, restarting recovery from anchor"
                        );
                    }
                }
            }
        }

        let mut walked = Vec::new();
        let mut new_tip_extra_data = None;
        let walk_result =
            self.forward_walk(start, finalized_head, &mut walked, &mut new_tip_extra_data).await;
        let state = walked.last().copied().unwrap_or(start);

        // A walk that fails after verifying some games still caches them, so the next
        // tick resumes from the last verified game instead of walking from the anchor
        // again. A walk that fails before verifying any game leaves the cache untouched.
        if walk_result.is_ok() || !walked.is_empty() {
            if walk_result.is_err() {
                debug!(
                    cached_block = state.l2_block_number,
                    cached_parent = %state.parent_address,
                    "Preserving partial forward walk progress after error"
                );
            }
            match (resume_anchor_index, cache.as_mut()) {
                (Some(anchor_index), Some(cached)) => {
                    if anchor_index > 0 {
                        cached.chain.drain(..anchor_index);
                        if cached.chain.len() == 1 {
                            cached.tip_extra_data = None;
                        }
                    }
                    if !walked.is_empty() {
                        cached.chain.extend(walked);
                        cached.tip_extra_data = new_tip_extra_data;
                    }
                }
                _ => {
                    let mut chain = Vec::with_capacity(1 + walked.len());
                    chain.push(anchor_state);
                    chain.extend(walked);
                    *cache = Some(ProofRecoveryCache { chain, tip_extra_data: new_tip_extra_data });
                }
            }
        }

        walk_result?;
        Ok(state)
    }

    /// Performs a deterministic forward walk to find the latest verified game
    /// using UUID-based `games()` lookups, stopping at `finalized_head` so the
    /// recovered cursor never anchors on a non-finalized game.
    ///
    /// Appends each verified game to `walked` and stores the packed `extraData` of
    /// the last one in `tip_extra_data`, so the games verified before an error are
    /// still available to the caller.
    async fn forward_walk(
        &self,
        start: RecoveredState,
        finalized_head: u64,
        walked: &mut Vec<RecoveredState>,
        tip_extra_data: &mut Option<Bytes>,
    ) -> Result<(), ProposerError> {
        let mut state = start;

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
                .buffered(self.config.scan_concurrency.get())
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

            state = RecoveredState {
                parent_address: lookup,
                output_root: key.root_claim,
                l2_block_number: key.target_block,
            };
            walked.push(state);
            *tip_extra_data = Some(key.extra_data);
        }

        if state.l2_block_number != start.l2_block_number {
            info!(
                latest_block = state.l2_block_number,
                parent_address = %state.parent_address,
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
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use alloy_primitives::{Address, B256};
    use async_trait::async_trait;
    use base_optimism_rpc::{OutputAtBlock, SyncStatus};
    use base_proof_contracts::{AnchorRoot, AnchorSnapshot};
    use base_proof_rpc::RpcResult;
    #[cfg(feature = "metrics")]
    use metrics_util::debugging::DebuggingRecorder;

    use super::*;
    #[cfg(feature = "metrics")]
    use crate::test_utils::recorded_error_counts;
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
        recovery_with_factory(
            Arc::new(factory),
            output_roots,
            anchor_root,
            anchor_game,
            intervals,
            max_safe_block,
            0,
        )
    }

    fn recovery_with_factory(
        factory: Arc<MockDisputeGameFactory>,
        output_roots: HashMap<u64, B256>,
        anchor_root: AnchorRoot,
        anchor_game: Address,
        intervals: Arc<IntervalResolver>,
        max_safe_block: Option<u64>,
        finalized_head: u64,
    ) -> ProofRecovery {
        ProofRecovery::new(
            ProofRecoveryConfig {
                game_type: TEST_GAME_TYPE,
                anchor_state_registry_address: Address::ZERO,
                scan_concurrency: crate::DriverConfig::DEFAULT_RECOVERY_SCAN_CONCURRENCY,
            },
            Arc::new(MockRollupClient {
                sync_status: test_sync_status(finalized_head, B256::ZERO),
                output_roots,
                max_safe_block,
            }),
            Arc::new(MockAnchorStateRegistry { anchor_root, anchor_game }),
            factory,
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
    async fn test_recovery_cache_hit_verifies_only_tip() {
        let (factory, output_roots) = game_chain(3);
        let factory = Arc::new(factory);
        let recovery = recovery_with_factory(
            Arc::clone(&factory),
            output_roots,
            test_anchor_root(TEST_ANCHOR_BLOCK),
            Address::ZERO,
            test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL),
            None,
            0,
        );

        let (state1, mut cache) = recover_uncached(&recovery).await;
        assert!(cache.is_some(), "cache should be populated after first call");
        assert_eq!(state1.parent_address, proxy_addr(2));
        assert_eq!(state1.l2_block_number, TEST_BLOCK_INTERVAL * 3);
        // 3 games found + 1 missing game at block 4 * TEST_BLOCK_INTERVAL.
        assert_eq!(factory.games_calls.swap(0, Ordering::Relaxed), 4);

        // finalized_head leaves no room past the cached tip, so recovery
        // verifies only the tip onchain without re-walking the 3-game chain.
        let state2 =
            recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 3).await.unwrap();
        assert_eq!(state2, state1);
        assert_eq!(factory.games_calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn test_recovery_cache_incremental_resumes_mid_chain() {
        let (factory_before, output_roots_before) = game_chain(3);
        let (_, mut cache) = recover_uncached(&recovery(factory_before, output_roots_before)).await;
        assert_eq!(
            cache.as_ref().unwrap().chain.last().unwrap().l2_block_number,
            TEST_BLOCK_INTERVAL * 3
        );

        let (factory, output_roots) = game_chain(5);
        let factory = Arc::new(factory);
        let recovery = recovery_with_factory(
            Arc::clone(&factory),
            output_roots,
            test_anchor_root(TEST_ANCHOR_BLOCK),
            Address::ZERO,
            test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL),
            None,
            0,
        );
        let state = recovery.recover_latest_state(&mut cache, u64::MAX).await.unwrap();

        assert_eq!(state.parent_address, proxy_addr(4), "should reach game 4 from cached tip");
        assert_eq!(state.l2_block_number, TEST_BLOCK_INTERVAL * 5);
        // 1 tip verification (game 2) + game 3 + game 4 + 1 missing game 5 (not a full 6-call walk).
        assert_eq!(factory.games_calls.load(Ordering::Relaxed), 4);
    }

    #[tokio::test]
    async fn test_recovery_cache_kept_when_unrelated_game_count_changes() {
        let (factory, output_roots) = game_chain(2);
        let (_, mut cache) = recover_uncached(&recovery(factory, output_roots)).await;

        // Unrelated game added (game_count increases) and unrelated game reorged out
        // (game_count decreases) both keep the cache as long as our tip still resolves.
        for game_count in [3, 1] {
            let (mut factory_after, output_roots) = game_chain(2);
            factory_after.game_count = game_count;
            let factory_after = Arc::new(factory_after);
            let recovery = recovery_with_factory(
                Arc::clone(&factory_after),
                output_roots,
                test_anchor_root(TEST_ANCHOR_BLOCK),
                Address::ZERO,
                test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL),
                None,
                0,
            );

            let state = recovery.recover_latest_state(&mut cache, u64::MAX).await.unwrap();

            assert_eq!(state.parent_address, proxy_addr(1), "should remain at game 1");
            assert_eq!(state.l2_block_number, TEST_BLOCK_INTERVAL * 2);
            // 1 tip verification (game 1) + 1 probe for game 2 (missing); did not re-walk game 0.
            assert_eq!(factory_after.games_calls.load(Ordering::Relaxed), 2);
        }
    }

    #[tokio::test]
    async fn test_recovery_cache_invalidated_when_tip_dropped() {
        let (factory_before, output_roots_before) = game_chain(2);
        let (_, mut cache) = recover_uncached(&recovery(factory_before, output_roots_before)).await;

        // Reorg drops game 1 while game 0 remains onchain.
        let (factory_after, output_roots_after) = game_chain(1);
        let factory_after = Arc::new(factory_after);
        let recovery = recovery_with_factory(
            Arc::clone(&factory_after),
            output_roots_after,
            test_anchor_root(TEST_ANCHOR_BLOCK),
            Address::ZERO,
            test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL),
            None,
            0,
        );
        let state = recovery.recover_latest_state(&mut cache, u64::MAX).await.unwrap();

        assert_eq!(state.parent_address, proxy_addr(0), "reorg: should find the 1 remaining game");
        assert_eq!(state.l2_block_number, TEST_BLOCK_INTERVAL);
        // 1 tip verification (game 1 missing) + restart from anchor: game 0 + missing game 1.
        assert_eq!(factory_after.games_calls.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn test_recovery_cache_full_walk_when_anchor_past_tip() {
        let (factory_before, output_roots_before) = game_chain(1);
        let (_, mut cache) = recover_uncached(&recovery(factory_before, output_roots_before)).await;

        let anchor_block = TEST_BLOCK_INTERVAL * 4;
        let (factory, output_roots) =
            game_chain_full(1, anchor_block, TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL);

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
    async fn test_try_recover_and_plan_invalidates_cache_when_tip_dropped_at_finalized_head() {
        let (factory, output_roots) = game_chain(1);
        let intervals = test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL);
        let recovery_before = recovery_with_factory(
            Arc::new(factory),
            output_roots.clone(),
            test_anchor_root(TEST_ANCHOR_BLOCK),
            Address::ZERO,
            Arc::clone(&intervals),
            None,
            TEST_BLOCK_INTERVAL,
        );

        let mut cache: Option<ProofRecoveryCache> = None;
        let (state, sync_status) = recovery_before.try_recover_and_plan(&mut cache).await.unwrap();
        assert_eq!(sync_status.finalized_l2.number, TEST_BLOCK_INTERVAL);
        assert_eq!(state.l2_block_number, TEST_BLOCK_INTERVAL);
        assert!(cache.as_ref().unwrap().tip_extra_data.is_some());

        // Reorg drops game 0 while keeping game_count == 1 (e.g. an unrelated game exists)
        // and finalized_head stays below the next proposal target (2 * TEST_BLOCK_INTERVAL).
        let reorged_factory =
            Arc::new(MockDisputeGameFactory { game_count: 1, ..Default::default() });
        let recovery_after = recovery_with_factory(
            reorged_factory,
            output_roots,
            test_anchor_root(TEST_ANCHOR_BLOCK),
            Address::ZERO,
            intervals,
            None,
            TEST_BLOCK_INTERVAL,
        );
        let (state, sync_status) = recovery_after.try_recover_and_plan(&mut cache).await.unwrap();
        assert_eq!(sync_status.finalized_l2.number, TEST_BLOCK_INTERVAL);
        assert_eq!(state.l2_block_number, TEST_ANCHOR_BLOCK);
        assert_eq!(state.parent_address, Address::ZERO);
    }

    #[tokio::test]
    async fn test_recovery_cache_invalidated_on_same_depth_parent_swap() {
        let (factory_before, output_roots) = game_chain(1);
        let recovery_before = recovery(factory_before, output_roots.clone());

        let mut cache: Option<ProofRecoveryCache> = None;
        let state =
            recovery_before.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL).await.unwrap();
        assert_eq!(state.parent_address, proxy_addr(0));

        // Same-depth reorg replaces game 0 with a different deployment address while keeping
        // game_count unchanged.
        let (mut factory_after, _) = game_chain(1);
        let replacement = proxy_addr(99);
        for addr in factory_after.uuid_games.values_mut() {
            *addr = replacement;
        }
        let recovery_after = recovery(factory_after, output_roots);
        let state =
            recovery_after.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL).await.unwrap();
        assert_eq!(state.l2_block_number, TEST_BLOCK_INTERVAL);
        assert_eq!(state.parent_address, replacement);
    }

    #[tokio::test]
    async fn test_recovery_cache_kept_when_anchor_advances_along_cached_chain() {
        let (factory_before, output_roots) = game_chain(4);
        let (_, mut cache) =
            recover_uncached(&recovery(factory_before, output_roots.clone())).await;
        assert_eq!(cache.as_ref().unwrap().chain.len(), 5);

        let intervals = test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL);

        // Anchor advances to game 1 (block 2 * TEST_BLOCK_INTERVAL), which is on the cached chain.
        let (factory_step1, _) = game_chain(4);
        let factory_step1 = Arc::new(factory_step1);
        let recovery_step1 = recovery_with_factory(
            Arc::clone(&factory_step1),
            output_roots.clone(),
            AnchorRoot { root: B256::repeat_byte(2), l2_block_number: TEST_BLOCK_INTERVAL * 2 },
            proxy_addr(1),
            Arc::clone(&intervals),
            None,
            0,
        );
        let state =
            recovery_step1.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 4).await.unwrap();
        assert_eq!(state.l2_block_number, TEST_BLOCK_INTERVAL * 4);
        assert_eq!(state.parent_address, proxy_addr(3));
        // Only the tip verification call ran; games 2 and 3 were not re-walked.
        assert_eq!(factory_step1.games_calls.load(Ordering::Relaxed), 1);
        // Pruned prefix: [game 1, game 2, game 3].
        assert_eq!(cache.as_ref().unwrap().chain.len(), 3);

        // Anchor advances again to game 2 (block 3 * TEST_BLOCK_INTERVAL).
        let (factory_step2, _) = game_chain(4);
        let factory_step2 = Arc::new(factory_step2);
        let recovery_step2 = recovery_with_factory(
            Arc::clone(&factory_step2),
            output_roots.clone(),
            AnchorRoot { root: B256::repeat_byte(3), l2_block_number: TEST_BLOCK_INTERVAL * 3 },
            proxy_addr(2),
            Arc::clone(&intervals),
            None,
            0,
        );
        let state =
            recovery_step2.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 4).await.unwrap();
        assert_eq!(state.l2_block_number, TEST_BLOCK_INTERVAL * 4);
        assert_eq!(state.parent_address, proxy_addr(3));
        assert_eq!(factory_step2.games_calls.load(Ordering::Relaxed), 1);
        assert_eq!(cache.as_ref().unwrap().chain.len(), 2);

        // Anchor catches up to the cached tip (game 3): no tip lookup needed.
        let (factory_step3, _) = game_chain(4);
        let factory_step3 = Arc::new(factory_step3);
        let recovery_step3 = recovery_with_factory(
            Arc::clone(&factory_step3),
            output_roots,
            AnchorRoot { root: B256::repeat_byte(4), l2_block_number: TEST_BLOCK_INTERVAL * 4 },
            proxy_addr(3),
            intervals,
            None,
            0,
        );
        let state =
            recovery_step3.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 4).await.unwrap();
        assert_eq!(state.l2_block_number, TEST_BLOCK_INTERVAL * 4);
        assert_eq!(state.parent_address, proxy_addr(3));
        assert_eq!(factory_step3.games_calls.load(Ordering::Relaxed), 0);
        assert_eq!(cache.as_ref().unwrap().chain.len(), 1);
        assert!(cache.as_ref().unwrap().tip_extra_data.is_none());
    }

    #[tokio::test]
    async fn test_recovery_cache_invalidated_when_anchor_changes_at_same_block() {
        let recovery_before = recovery(MockDisputeGameFactory::default(), HashMap::new());
        let mut cache: Option<ProofRecoveryCache> = None;
        let state =
            recovery_before.recover_latest_state(&mut cache, TEST_ANCHOR_BLOCK).await.unwrap();
        assert_eq!(state.parent_address, Address::ZERO);

        let updated_anchor_game = proxy_addr(7);
        let recovery_after = recovery_full(
            MockDisputeGameFactory::default(),
            HashMap::new(),
            test_anchor_root(TEST_ANCHOR_BLOCK),
            updated_anchor_game,
            TEST_BLOCK_INTERVAL,
            TEST_BLOCK_INTERVAL,
            None,
        );
        let state =
            recovery_after.recover_latest_state(&mut cache, TEST_ANCHOR_BLOCK).await.unwrap();
        assert_eq!(state.parent_address, updated_anchor_game);
    }

    #[tokio::test]
    async fn test_recovery_cache_invalidated_when_anchor_switches_branch_below_tip() {
        let (factory_before, output_roots) = game_chain(2);
        let (_, mut cache) =
            recover_uncached(&recovery(factory_before, output_roots.clone())).await;
        assert_eq!(
            cache.as_ref().unwrap().chain.last().unwrap().l2_block_number,
            TEST_BLOCK_INTERVAL * 2
        );
        assert_eq!(cache.as_ref().unwrap().chain.last().unwrap().parent_address, proxy_addr(1));

        // DisputeGameFactory is append-only, so the old branch's game 1 still exists onchain,
        // while AnchorStateRegistry advances to a different resolved anchor game at block 512.
        let (factory_after, _) = game_chain(2);
        let alt_anchor_game = proxy_addr(77);
        let alt_anchor_root =
            AnchorRoot { root: B256::repeat_byte(0x77), l2_block_number: TEST_BLOCK_INTERVAL };
        let recovery_after = recovery_full(
            factory_after,
            output_roots,
            alt_anchor_root,
            alt_anchor_game,
            TEST_BLOCK_INTERVAL,
            TEST_BLOCK_INTERVAL,
            None,
        );
        let state = recovery_after.recover_latest_state(&mut cache, u64::MAX).await.unwrap();
        assert_eq!(state.l2_block_number, TEST_BLOCK_INTERVAL);
        assert_eq!(state.parent_address, alt_anchor_game);
        assert_eq!(state.output_root, alt_anchor_root.root);
    }

    #[tokio::test]
    async fn test_recovery_cache_restarts_from_anchor_when_tip_exceeds_finalized_head() {
        let (factory, output_roots) = game_chain(3);
        let recovery = recovery(factory, output_roots);

        let mut cache: Option<ProofRecoveryCache> = None;
        let state =
            recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 3).await.unwrap();
        assert_eq!(state.l2_block_number, TEST_BLOCK_INTERVAL * 3);

        // The finalized head now reported is below the cached tip, so the cursor must
        // fall back to the last game at or below it instead of the cached tip.
        let state = recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL).await.unwrap();
        assert_eq!(state.l2_block_number, TEST_BLOCK_INTERVAL);
        assert_eq!(state.parent_address, proxy_addr(0));
        assert_eq!(cache.as_ref().unwrap().chain.last(), Some(&state));
    }

    /// Rollup client that counts `output_at_block` calls, so tests can tell a resumed
    /// walk from a walk that starts again at the anchor.
    #[derive(Debug)]
    struct CountingRollupClient {
        inner: MockRollupClient,
        output_at_block_calls: AtomicUsize,
    }

    impl CountingRollupClient {
        fn new(inner: MockRollupClient) -> Self {
            Self { inner, output_at_block_calls: AtomicUsize::new(0) }
        }
    }

    #[async_trait]
    impl RollupProvider for CountingRollupClient {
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

    /// Recovery over a five-game chain whose factory and anchor registry can be changed
    /// between recovery calls.
    struct StatefulRecovery {
        recovery: ProofRecovery,
        factory: Arc<StatefulDisputeGameFactory>,
        anchor_registry: Arc<StatefulAnchorStateRegistry>,
        rollup: Arc<CountingRollupClient>,
        output_roots: HashMap<u64, B256>,
    }

    fn stateful_recovery() -> StatefulRecovery {
        let (mock_factory, output_roots) = game_chain(5);
        let factory = Arc::new(StatefulDisputeGameFactory {
            game_count: Mutex::new(mock_factory.game_count),
            uuid_games: Mutex::new(mock_factory.uuid_games),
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
                scan_concurrency: crate::DriverConfig::DEFAULT_RECOVERY_SCAN_CONCURRENCY,
            },
            Arc::clone(&rollup) as Arc<dyn RollupProvider>,
            Arc::clone(&anchor_registry) as Arc<dyn AnchorStateRegistryClient>,
            Arc::clone(&factory) as Arc<dyn DisputeGameFactoryClient>,
            test_fixed_interval_resolver(TEST_BLOCK_INTERVAL, TEST_BLOCK_INTERVAL),
        );
        StatefulRecovery { recovery, factory, anchor_registry, rollup, output_roots }
    }

    #[tokio::test]
    async fn test_recovery_mid_walk_transient_rpc_error_preserves_partial_progress() {
        let harness = stateful_recovery();
        let first_key = game_lookup_key(
            TEST_ANCHOR_BLOCK,
            Address::ZERO,
            TEST_BLOCK_INTERVAL,
            TEST_BLOCK_INTERVAL,
            &[harness.output_roots[&TEST_BLOCK_INTERVAL]],
        )
        .unwrap();

        // Step-1 transient error on a cold start returns Err and leaves cache empty.
        let mut cache: Option<ProofRecoveryCache> = None;
        harness.factory.set_fail_games_after(Some(0));
        let err = harness.recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 5).await;
        assert!(matches!(err, Err(ProposerError::Contract(_))));
        assert!(cache.is_none(), "step-1 cold-start failure must not populate cache");

        // Mid-walk transient error after verifying games 0 and 1 returns Err so callers
        // never act on partial state, while saving progress up to game 1 in cache.
        harness.factory.reset_games_calls();
        harness.factory.set_fail_games_after(Some(2));
        let err = harness.recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 5).await;
        assert!(matches!(err, Err(ProposerError::Contract(_))));
        let partial_tip = *cache
            .as_ref()
            .expect("mid-walk failure should save verified progress")
            .chain
            .last()
            .unwrap();
        assert_eq!(partial_tip.l2_block_number, TEST_BLOCK_INTERVAL * 2);
        assert_eq!(partial_tip.parent_address, proxy_addr(1));

        // Next tick verifies game 1 in 1 RPC and resumes from game 2..=4 without re-walking
        // games 0..=1. Remove game 0 so a full re-walk from anchor would stop at block 0.
        harness.factory.reorg_replace(TEST_GAME_TYPE, &first_key, None, 5);
        harness.factory.set_fail_games_after(None);
        harness.factory.reset_games_calls();
        harness.rollup.output_at_block_calls.store(0, Ordering::SeqCst);

        let state = harness
            .recovery
            .recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 5)
            .await
            .unwrap();
        assert_eq!(state.l2_block_number, TEST_BLOCK_INTERVAL * 5);
        assert_eq!(state.parent_address, proxy_addr(4));
        assert_eq!(
            harness.factory.games_calls(),
            4,
            "resume should verify game 1 (1 call) and walk games 2..=4 (3 calls)"
        );
        assert_eq!(
            harness.rollup.output_at_block_calls.load(Ordering::SeqCst),
            3,
            "resume should fetch roots only for games 2..=4"
        );

        // Transient error on the first forward_walk step after a verified cached tip must
        // preserve the verified cache instead of dropping it.
        let saved_cache = cache.clone();
        harness.factory.reset_games_calls();
        harness.factory.set_fail_games_after(Some(1)); // Allow tip verification, fail next step.
        let err = harness.recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 6).await;
        assert!(matches!(err, Err(ProposerError::Contract(_))));
        assert_eq!(
            cache, saved_cache,
            "transient error on first forward_walk step must preserve verified cache"
        );
    }

    #[tokio::test]
    async fn test_recovery_anchor_advance_with_reorged_tip_invalidates_and_walks_from_new_anchor() {
        let harness = stateful_recovery();
        let tip_key = game_lookup_key(
            TEST_BLOCK_INTERVAL * 4,
            proxy_addr(3),
            TEST_BLOCK_INTERVAL,
            TEST_BLOCK_INTERVAL,
            &[harness.output_roots[&(TEST_BLOCK_INTERVAL * 5)]],
        )
        .unwrap();

        let mut cache: Option<ProofRecoveryCache> = None;
        let tip = harness
            .recovery
            .recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 5)
            .await
            .unwrap();
        assert_eq!(tip.parent_address, proxy_addr(4));

        // Anchor advances to intermediate game 2 while cached tip (game 4) is simultaneously
        // reorged out of DisputeGameFactory. Recovery must invalidate and walk from game 2.
        harness.anchor_registry.set_snapshot(AnchorSnapshot {
            anchor_root: AnchorRoot {
                root: harness.output_roots[&(TEST_BLOCK_INTERVAL * 3)],
                l2_block_number: TEST_BLOCK_INTERVAL * 3,
            },
            anchor_game: proxy_addr(2),
        });
        harness.factory.reorg_replace(TEST_GAME_TYPE, &tip_key, None, 4);

        let state = harness
            .recovery
            .recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 5)
            .await
            .unwrap();
        assert_eq!(
            state.l2_block_number,
            TEST_BLOCK_INTERVAL * 4,
            "should roll back to game 3 after walking from new anchor game 2"
        );
        assert_eq!(state.parent_address, proxy_addr(3));
        assert_eq!(cache.as_ref().unwrap().chain.first().unwrap().parent_address, proxy_addr(2));
    }

    #[tokio::test]
    async fn test_recovery_transient_rpc_error_during_anchor_advance_tip_verify_preserves_cache() {
        let harness = stateful_recovery();

        let mut cache: Option<ProofRecoveryCache> = None;
        let tip = harness
            .recovery
            .recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 5)
            .await
            .unwrap();
        let saved_cache = cache.clone();

        // Advance anchor to intermediate game 2 while L1 tip verification fails transiently.
        harness.anchor_registry.set_snapshot(AnchorSnapshot {
            anchor_root: AnchorRoot {
                root: harness.output_roots[&(TEST_BLOCK_INTERVAL * 3)],
                l2_block_number: TEST_BLOCK_INTERVAL * 3,
            },
            anchor_game: proxy_addr(2),
        });
        harness.factory.games_should_fail.store(true, Ordering::SeqCst);

        let err = harness.recovery.recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 5).await;
        assert!(matches!(err, Err(ProposerError::Contract(_))));
        assert_eq!(
            cache, saved_cache,
            "transient L1 error during anchor-advance tip verify must preserve cache unchanged"
        );

        // Once L1 recovers, tip verification succeeds in O(1) RPCs and trims the anchor prefix.
        harness.factory.games_should_fail.store(false, Ordering::SeqCst);
        harness.factory.reset_games_calls();
        harness.rollup.output_at_block_calls.store(0, Ordering::SeqCst);

        let state = harness
            .recovery
            .recover_latest_state(&mut cache, TEST_BLOCK_INTERVAL * 5)
            .await
            .unwrap();
        assert_eq!(state, tip);
        assert_eq!(harness.factory.games_calls(), 1);
        assert_eq!(harness.rollup.output_at_block_calls.load(Ordering::SeqCst), 0);
        assert_eq!(cache.as_ref().unwrap().chain.first().unwrap().parent_address, proxy_addr(2));
    }

    #[cfg(feature = "metrics")]
    struct FailingSyncStatusRollup;

    #[cfg(feature = "metrics")]
    #[async_trait]
    impl RollupProvider for FailingSyncStatusRollup {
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
                        scan_concurrency: crate::DriverConfig::DEFAULT_RECOVERY_SCAN_CONCURRENCY,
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

                // 2. interval resolution failure inside forward_walk -> "contract"
                let interval_fail = recovery_with_intervals(
                    MockDisputeGameFactory::default(),
                    HashMap::new(),
                    test_anchor_root(TEST_ANCHOR_BLOCK),
                    Address::ZERO,
                    test_fixed_interval_resolver(0, 50),
                    None,
                );
                let mut cache_none = None;
                assert!(interval_fail.try_recover_and_plan(&mut cache_none).await.is_none());

                // 3. recover_latest_state failure -> "contract"
                let (mut factory, output_roots) = game_chain(1);
                factory.games_should_fail = true;
                let recover_fail = ProofRecovery::new(
                    ProofRecoveryConfig {
                        game_type: TEST_GAME_TYPE,
                        anchor_state_registry_address: Address::ZERO,
                        scan_concurrency: crate::DriverConfig::DEFAULT_RECOVERY_SCAN_CONCURRENCY,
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

        let errors = recorded_error_counts(&recorder);
        assert_eq!(errors.get("rpc").copied().unwrap_or(0), 1);
        assert_eq!(errors.get("contract").copied().unwrap_or(0), 2);
    }
}
