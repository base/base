//! Bond claiming for resolving, unlocking, and withdrawing dispute-game credits.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
    time::Duration,
};

use alloy_eips::BlockNumberOrTag;
use alloy_primitives::Address;
use base_proof_contracts::{
    AggregateVerifierClient, DelayedWETHClient, DisputeGameFactoryClient, GameStatus,
    claim_already_resolved_selector, encode_claim_credit_calldata, encode_resolve_calldata,
    parent_game_not_resolved_selector,
};
use base_proof_rpc::L2Provider;
use base_runtime::Clock;
use base_tx_manager::TxManager;
use futures::stream::{self, StreamExt};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::{
    AncestorResolver, ChallengeSubmitError, ChallengeSubmitter, ChallengerMetrics, GameScanner,
};

/// Outcome of simulating a speculative fallback resolve before sending it.
#[derive(Debug)]
enum FallbackSimulation {
    /// `resolve()` would succeed, so the fallback is sent.
    Accepted,
    /// `resolve()` reverts with `ParentGameNotResolved()`, the expected rejection, or returns
    /// `IN_PROGRESS` without resolving the game; nothing is sent.
    Rejected,
    /// `resolve()` reverts with `ClaimAlreadyResolved()`: another actor resolved the game first,
    /// so nothing is sent.
    AlreadyResolved,
    /// The simulation failed for another reason; nothing is sent.
    Failed(eyre::Report),
}

/// A bond transaction for one dispute game.
#[derive(Debug, Clone, Copy)]
pub enum BondAction {
    /// Resolve the game.
    ///
    /// A game the challenger does not claim is resolved only so an owned descendant can resolve;
    /// its bond is never unlocked or claimed. Only an owned game's resolution is a finality
    /// sample. A speculative resolve is sent for the game directly below a stalled ancestor:
    /// `resolve()` is simulated first and the transaction is sent only when the simulation
    /// returns a resolved status, which it does when that ancestor is blacklisted or retired. A
    /// simulation that reverts with `ParentGameNotResolved()` or `ClaimAlreadyResolved()`, or
    /// returns `IN_PROGRESS`, is expected and is not an error.
    Resolve {
        /// The game to resolve.
        game_address: Address,
        /// Whether the challenger claims the game's bond.
        owned: bool,
        /// Whether `resolve()` is simulated before the transaction is sent.
        speculative: bool,
    },
    /// Unlock the game's bond.
    Unlock(Address),
    /// Withdraw the game's bond once the delayed WETH timestamp has passed.
    WithdrawIfReady {
        /// The game whose bond is withdrawn.
        game_address: Address,
        /// The address that receives the bond.
        bond_recipient: Address,
    },
}

const FINALITY_METRIC_TIMEOUT: Duration = Duration::from_secs(5);

/// Configuration for bond discovery and claiming.
#[derive(Debug)]
pub struct BondManagerConfig {
    /// Addresses whose bonds can be claimed.
    pub claim_addresses: Vec<Address>,
    /// How far back, by factory creation time, discovery looks for games.
    ///
    /// Must cover the longest time a game can still need a bond action after
    /// it is created: its resolution delay, including any extensions from
    /// challenges or nullifications, plus the `DelayedWETH` withdrawal delay.
    pub lookback_duration: Duration,
    /// Minimum interval between full discovery scans.
    pub discovery_interval: Duration,
    /// Whether finality metrics are recorded.
    pub metrics_enabled: bool,
    /// `AnchorStateRegistry` address, used as the parent of the first game after the anchor.
    pub anchor_state_registry: Address,
}

impl BondAction {
    /// Returns the game the action applies to.
    pub const fn game_address(self) -> Address {
        match self {
            Self::Resolve { game_address, .. }
            | Self::Unlock(game_address)
            | Self::WithdrawIfReady { game_address, .. } => game_address,
        }
    }

    /// Returns a `(kind, game_address)` key for matching surviving actions across queue refreshes.
    const fn queue_key(self) -> (u8, Address) {
        match self {
            Self::Resolve { game_address, .. } => (0, game_address),
            Self::Unlock(game_address) => (1, game_address),
            Self::WithdrawIfReady { game_address, .. } => (2, game_address),
        }
    }
}

/// Scans recent dispute games and claims any bonds that are ready onchain.
pub struct BondManager<C: Clock> {
    claim_addresses: HashSet<Address>,
    weth_delays: HashMap<Address, Duration>,
    weth_client: Arc<dyn DelayedWETHClient>,
    clock: C,
    factory_client: Arc<dyn DisputeGameFactoryClient>,
    l2_provider: Arc<dyn L2Provider>,
    last_scan: Option<Duration>,
    pending_actions: VecDeque<BondAction>,
    /// Queued games mapped to their parent, when the last scan queued the parent's resolve first.
    dependencies: HashMap<Address, Address>,
    /// Games whose resolve another queued resolve depends on.
    awaited: HashSet<Address>,
    /// Games queued by the last scan whose resolution was not confirmed, so their descendants
    /// are not sent.
    unresolved: HashSet<Address>,
    lookback_duration: Duration,
    discovery_interval: Duration,
    metrics_enabled: bool,
    ancestors: AncestorResolver,
}

impl<C: Clock> std::fmt::Debug for BondManager<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BondManager").finish_non_exhaustive()
    }
}

impl<C: Clock> BondManager<C> {
    /// Creates a new bond manager from its configuration and contract clients.
    pub fn new(
        config: BondManagerConfig,
        factory_client: Arc<dyn DisputeGameFactoryClient>,
        weth_client: Arc<dyn DelayedWETHClient>,
        l2_provider: Arc<dyn L2Provider>,
        clock: C,
    ) -> Self {
        let set: HashSet<Address> = config.claim_addresses.into_iter().collect();
        info!(count = set.len(), "bond manager initialized with claim addresses");
        Self {
            claim_addresses: set,
            weth_delays: HashMap::new(),
            weth_client,
            clock,
            factory_client,
            l2_provider,
            last_scan: None,
            pending_actions: VecDeque::new(),
            dependencies: HashMap::new(),
            awaited: HashSet::new(),
            unresolved: HashSet::new(),
            lookback_duration: config.lookback_duration,
            discovery_interval: config.discovery_interval,
            metrics_enabled: config.metrics_enabled,
            ancestors: AncestorResolver::new(config.anchor_state_registry),
        }
    }

    /// Scans every game created within the lookback duration when due and advances at most one
    /// bond transaction.
    ///
    /// The scan floor is set by creation time rather than by a game count, so
    /// games appended to the shared factory list cannot push a recent game out
    /// of the scanned range.
    pub async fn discover_claimable_games<T: TxManager>(
        &mut self,
        verifier_client: &dyn AggregateVerifierClient,
        submitter: &ChallengeSubmitter<T>,
        cancel: &CancellationToken,
    ) -> eyre::Result<()> {
        if self.claim_addresses.is_empty() {
            debug!("bond manager is disabled, skipping discovery scan");
            return Ok(());
        }
        if cancel.is_cancelled() {
            return Ok(());
        }

        let now = self.clock.now();
        if self.scan_due(now) {
            let Some(scan_res) =
                cancel.run_until_cancelled(self.refresh_discovery_scan(now, verifier_client)).await
            else {
                return Ok(());
            };
            scan_res?;
        }

        while !cancel.is_cancelled()
            && let Some(action) = self.pending_actions.pop_front()
        {
            let game_address = action.game_address();
            if let Some(parent) = self
                .dependencies
                .get(&game_address)
                .copied()
                .filter(|parent| self.unresolved.contains(parent))
            {
                debug!(
                    game = %game_address,
                    parent = %parent,
                    "skipping resolve, queued ancestor did not resolve"
                );
                ChallengerMetrics::resolve_tx_outcome_total(ChallengerMetrics::STATUS_DEFERRED)
                    .increment(1);
                self.unresolved.insert(game_address);
                continue;
            }
            if self.process_action(action, verifier_client, submitter, cancel).await {
                break;
            }
        }

        Ok(())
    }

    async fn refresh_discovery_scan(
        &mut self,
        now: Duration,
        verifier_client: &dyn AggregateVerifierClient,
    ) -> eyre::Result<()> {
        let game_count = self.factory_client.game_count().await?;
        if game_count == 0 {
            self.pending_actions.clear();
            self.last_scan = Some(now);
            debug!("no games found, skipping bond discovery scan");
            return Ok(());
        }

        let cutoff =
            self.clock.wall_clock_unix_secs().saturating_sub(self.lookback_duration.as_secs());
        let start_index = self.first_index_created_at_or_after(cutoff, game_count).await?;
        info!(
            start = start_index,
            end = game_count,
            cutoff = cutoff,
            "scanning recent games for claimable bonds"
        );

        ChallengerMetrics::bond_discovery_scans_total("full").increment(1);
        let (actions, owned_unresolved) =
            self.bond_actions(start_index..game_count, verifier_client).await;
        let claimable_count = actions.len();
        let unattempted_fallbacks: Vec<Address> = self
            .pending_actions
            .iter()
            .filter_map(|action| match *action {
                BondAction::Resolve { game_address, speculative: true, .. } => Some(game_address),
                _ => None,
            })
            .collect();
        let (actions, dependencies) = self
            .ancestors
            .with_ancestor_resolves(
                actions,
                owned_unresolved,
                &unattempted_fallbacks,
                now,
                verifier_client,
            )
            .await;
        let action_count = actions.len();
        let actions =
            Self::prioritize_surviving_actions(&self.pending_actions, actions, &dependencies);
        self.awaited = dependencies.values().copied().collect();
        self.dependencies = dependencies;
        self.unresolved.clear();
        self.pending_actions = actions.into();
        self.last_scan = Some(now);

        if claimable_count > 0 {
            ChallengerMetrics::bond_discovery_games_found_total().increment(claimable_count as u64);
        }
        if action_count > 0 {
            info!(games = claimable_count, actions = action_count, "bond discovery complete");
        }
        Ok(())
    }

    fn scan_due(&self, now: Duration) -> bool {
        self.last_scan
            .is_none_or(|last_scan| now.saturating_sub(last_scan) >= self.discovery_interval)
    }

    /// Preserves unreached actions from the previous scan in their FIFO queue order ahead of newly
    /// queued or previously attempted actions while keeping only actions still valid in the fresh
    /// scan (with their fresh payloads) and maintaining parent-before-child resolve ordering.
    fn prioritize_surviving_actions(
        previous_pending: &VecDeque<BondAction>,
        fresh_actions: Vec<BondAction>,
        dependencies: &HashMap<Address, Address>,
    ) -> Vec<BondAction> {
        if previous_pending.is_empty() {
            return fresh_actions;
        }
        let mut fresh_index = HashMap::with_capacity(fresh_actions.len());
        let mut fresh_slots: Vec<Option<BondAction>> = Vec::with_capacity(fresh_actions.len());
        for (idx, action) in fresh_actions.into_iter().enumerate() {
            fresh_index.entry(action.queue_key()).or_insert(idx);
            fresh_slots.push(Some(action));
        }
        let mut surviving = Vec::with_capacity(fresh_slots.len());
        let mut surviving_resolves = HashSet::new();
        for previous in previous_pending {
            let Some(&idx) = fresh_index.get(&previous.queue_key()) else {
                continue;
            };
            let Some(action) = fresh_slots[idx] else {
                continue;
            };
            let parent_ready = match action {
                BondAction::Resolve { game_address, .. } => dependencies
                    .get(&game_address)
                    .is_none_or(|parent| surviving_resolves.contains(parent)),
                BondAction::Unlock(_) | BondAction::WithdrawIfReady { .. } => true,
            };
            if !parent_ready {
                continue;
            }
            if let BondAction::Resolve { game_address, .. } = action {
                surviving_resolves.insert(game_address);
            }
            surviving.push(fresh_slots[idx].take().expect("slot checked above"));
        }
        surviving.extend(fresh_slots.into_iter().flatten());
        surviving
    }

    /// Returns the first factory index whose game was created at or after
    /// `cutoff`, or `game_count` if every game is older.
    ///
    /// The factory appends games with the current block timestamp, so creation
    /// timestamps never decrease with index and a binary search needs only
    /// `O(log game_count)` reads.
    async fn first_index_created_at_or_after(
        &self,
        cutoff: u64,
        game_count: u64,
    ) -> eyre::Result<u64> {
        let (mut low, mut high) = (0, game_count);
        while low < high {
            let mid = low + (high - low) / 2;
            if self.factory_client.game_at_index(mid).await?.timestamp < cutoff {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        Ok(low)
    }

    /// Returns the bond actions for the games in `range`, in factory index order, and the owned
    /// games in `range` read as unresolved, whether or not they are game-over.
    ///
    /// Ancestor walks start in this order, so the oldest game of a chain is walked first and
    /// later walks stop at its already-visited descendants instead of each walking the chain.
    async fn bond_actions(
        &self,
        range: std::ops::Range<u64>,
        verifier_client: &dyn AggregateVerifierClient,
    ) -> (Vec<BondAction>, HashSet<Address>) {
        let evaluations: Vec<(Option<BondAction>, Option<Address>)> = stream::iter(range)
            .map(|i| self.evaluate_game_for_bonds(i, verifier_client))
            .buffered(GameScanner::SCAN_CONCURRENCY)
            .collect()
            .await;
        let owned_unresolved = evaluations.iter().filter_map(|(_, owned)| *owned).collect();
        let actions = evaluations.into_iter().filter_map(|(action, _)| action).collect();
        (actions, owned_unresolved)
    }

    /// Returns the bond action for the game at factory `index`, and the game's address when the
    /// challenger owns it and it is unresolved.
    async fn evaluate_game_for_bonds(
        &self,
        index: u64,
        verifier_client: &dyn AggregateVerifierClient,
    ) -> (Option<BondAction>, Option<Address>) {
        let game_at = match self.factory_client.game_at_index(index).await {
            Ok(game_at) => game_at,
            Err(e) => {
                warn!(index = index, error = %e, "failed to fetch game at index");
                ChallengerMetrics::bond_evaluation_errors_total(
                    ChallengerMetrics::EVAL_ERROR_GAME_FETCH,
                )
                .increment(1);
                return (None, None);
            }
        };
        let game_address = game_at.proxy;

        let (bond_recipient, zk_prover) = match futures::try_join!(
            verifier_client.bond_recipient(game_address),
            verifier_client.zk_prover(game_address),
        ) {
            Ok(values) => values,
            Err(e) => {
                debug!(game = %game_address, error = %e, "failed to read bond state");
                ChallengerMetrics::bond_evaluation_errors_total(
                    ChallengerMetrics::EVAL_ERROR_BOND_READ,
                )
                .increment(1);
                return (None, None);
            }
        };

        if !self.claim_addresses.contains(&bond_recipient)
            && (zk_prover == Address::ZERO || !self.claim_addresses.contains(&zk_prover))
        {
            return (None, None);
        }

        let resolved_at = match verifier_client.resolved_at(game_address).await {
            Ok(resolved_at) => resolved_at,
            Err(e) => {
                debug!(game = %game_address, error = %e, "failed to read bond state");
                ChallengerMetrics::bond_evaluation_errors_total(
                    ChallengerMetrics::EVAL_ERROR_BOND_READ,
                )
                .increment(1);
                return (None, None);
            }
        };

        if resolved_at == 0 {
            let game_over = match verifier_client.game_over(game_address).await {
                Ok(game_over) => game_over,
                Err(e) => {
                    warn!(game = %game_address, error = %e, "failed to read gameOver");
                    ChallengerMetrics::bond_evaluation_errors_total(
                        ChallengerMetrics::EVAL_ERROR_PHASE_READ,
                    )
                    .increment(1);
                    return (None, Some(game_address));
                }
            };

            return (
                game_over.then_some(BondAction::Resolve {
                    game_address,
                    owned: true,
                    speculative: false,
                }),
                Some(game_address),
            );
        }

        let bond_recipient = match verifier_client.bond_recipient(game_address).await {
            Ok(bond_recipient) => bond_recipient,
            Err(e) => {
                debug!(game = %game_address, error = %e, "failed to read bond state");
                ChallengerMetrics::bond_evaluation_errors_total(
                    ChallengerMetrics::EVAL_ERROR_BOND_READ,
                )
                .increment(1);
                return (None, None);
            }
        };

        if !self.claim_addresses.contains(&bond_recipient) {
            return (None, None);
        }

        let (bond_unlocked, bond_claimed) = match futures::try_join!(
            verifier_client.bond_unlocked(game_address),
            verifier_client.bond_claimed(game_address),
        ) {
            Ok(values) => values,
            Err(e) => {
                debug!(game = %game_address, error = %e, "failed to read bond state");
                ChallengerMetrics::bond_evaluation_errors_total(
                    ChallengerMetrics::EVAL_ERROR_BOND_READ,
                )
                .increment(1);
                return (None, None);
            }
        };

        if bond_claimed {
            return (None, None);
        }

        let action = if bond_unlocked {
            BondAction::WithdrawIfReady { game_address, bond_recipient }
        } else {
            BondAction::Unlock(game_address)
        };
        (Some(action), None)
    }

    /// Returns whether `game_address` is resolved onchain. A failed read counts as unresolved.
    ///
    /// A resolve transaction can succeed without resolving the game, for example when a nullified
    /// proof makes `resolve()` return before it sets `resolvedAt`.
    async fn confirm_resolved(
        game_address: Address,
        verifier_client: &dyn AggregateVerifierClient,
    ) -> bool {
        match verifier_client.resolved_at(game_address).await {
            Ok(resolved_at) => resolved_at != 0,
            Err(e) => {
                debug!(game = %game_address, error = %e, "failed to read resolution after resolve");
                ChallengerMetrics::bond_evaluation_errors_total(
                    ChallengerMetrics::EVAL_ERROR_BOND_READ,
                )
                .increment(1);
                false
            }
        }
    }

    /// Processes one queued bond action, returning `true` when this step's single-transaction
    /// budget has been consumed (a transaction was attempted or an RPC error occurred).
    ///
    /// A speculative resolve whose simulation shows it would not resolve the game sends nothing
    /// and leaves the budget unspent.
    async fn process_action<T: TxManager>(
        &mut self,
        action: BondAction,
        verifier_client: &dyn AggregateVerifierClient,
        submitter: &ChallengeSubmitter<T>,
        cancel: &CancellationToken,
    ) -> bool {
        match action {
            BondAction::Resolve { game_address, owned, speculative } => {
                let simulation = if speculative {
                    let Some(simulation) = cancel
                        .run_until_cancelled(Self::simulate_fallback(game_address, verifier_client))
                        .await
                    else {
                        return true;
                    };
                    simulation
                } else {
                    FallbackSimulation::Accepted
                };
                let result = match simulation {
                    FallbackSimulation::Rejected | FallbackSimulation::AlreadyResolved => {
                        self.unresolved.insert(game_address);
                        return false;
                    }
                    FallbackSimulation::Failed(e) => Err(e),
                    FallbackSimulation::Accepted => {
                        if cancel.is_cancelled() {
                            return true;
                        }
                        match self.try_resolve(game_address, submitter, cancel).await {
                            Err(e) if e.is_shutdown_channel_closed(cancel) => return true,
                            other => other.map_err(|e| eyre::eyre!(e)),
                        }
                    }
                };
                match result {
                    Ok(confirmed_at) => {
                        let records_finality = owned && self.metrics_enabled;
                        // A confirmed resolve can leave the game unresolved. A game that a later
                        // resolve depends on, or one that would record a finality sample, is
                        // checked, and one found unresolved neither unblocks its descendants nor
                        // records a sample.
                        let needs_check = records_finality || self.awaited.contains(&game_address);
                        if needs_check {
                            let Some(resolved) = cancel
                                .run_until_cancelled(Self::confirm_resolved(
                                    game_address,
                                    verifier_client,
                                ))
                                .await
                            else {
                                return true;
                            };
                            if !resolved {
                                self.unresolved.insert(game_address);
                            } else if records_finality {
                                let _ = cancel
                                    .run_until_cancelled(self.record_finality_metric(
                                        game_address,
                                        verifier_client,
                                        confirmed_at,
                                    ))
                                    .await;
                            }
                        }
                    }
                    Err(e) => {
                        warn!(game = %game_address, error = %e, "failed to advance bond claim");
                        if !speculative {
                            self.ancestors.forget_resolved_ancestors(game_address);
                        }
                        self.unresolved.insert(game_address);
                    }
                }
                true
            }
            BondAction::Unlock(game_address) => {
                if cancel.is_cancelled() {
                    return true;
                }
                match Self::send_claim_credit(game_address, "unlock", submitter, cancel).await {
                    Ok(()) => {}
                    Err(e) if e.is_shutdown_channel_closed(cancel) => {}
                    Err(e) => {
                        warn!(game = %game_address, error = %e, "failed to advance bond claim");
                    }
                }
                true
            }
            BondAction::WithdrawIfReady { game_address, bond_recipient } => match self
                .try_withdraw_if_ready(
                    game_address,
                    bond_recipient,
                    verifier_client,
                    submitter,
                    cancel,
                )
                .await
            {
                Ok(submitted) => submitted,
                Err(e) => {
                    warn!(game = %game_address, error = %e, "failed to advance bond claim");
                    true
                }
            },
        }
    }

    /// Simulates the `resolve()` of a speculative fallback before it is sent.
    ///
    /// A `ParentGameNotResolved()` revert is the expected rejection: it is logged at debug level
    /// and counted as `fallback_rejected`. A simulation that succeeds but returns `IN_PROGRESS`
    /// is rejected the same way: `resolve()` would return without resolving the game, as it does
    /// after clearing a nullified proof, so the transaction would not unblock anything. A
    /// `ClaimAlreadyResolved()` revert means another actor resolved the game first: it is logged
    /// at debug level and counted as `already_resolved`. Any other simulation failure is counted
    /// as `error`.
    async fn simulate_fallback(
        game_address: Address,
        verifier_client: &dyn AggregateVerifierClient,
    ) -> FallbackSimulation {
        match verifier_client.simulate_resolve(game_address).await {
            Ok(status) if status != GameStatus::InProgress => FallbackSimulation::Accepted,
            Ok(_) => {
                debug!(game = %game_address, "fallback resolve would not resolve the game");
                ChallengerMetrics::resolve_tx_outcome_total(
                    ChallengerMetrics::STATUS_FALLBACK_REJECTED,
                )
                .increment(1);
                FallbackSimulation::Rejected
            }
            Err(e) if e.is_revert_with(parent_game_not_resolved_selector()) => {
                debug!(game = %game_address, "fallback resolve not accepted");
                ChallengerMetrics::resolve_tx_outcome_total(
                    ChallengerMetrics::STATUS_FALLBACK_REJECTED,
                )
                .increment(1);
                FallbackSimulation::Rejected
            }
            Err(e) if e.is_revert_with(claim_already_resolved_selector()) => {
                debug!(game = %game_address, "fallback resolve target already resolved");
                ChallengerMetrics::resolve_tx_outcome_total(
                    ChallengerMetrics::STATUS_ALREADY_RESOLVED,
                )
                .increment(1);
                FallbackSimulation::AlreadyResolved
            }
            Err(e) => {
                ChallengerMetrics::resolve_tx_outcome_total(ChallengerMetrics::STATUS_ERROR)
                    .increment(1);
                FallbackSimulation::Failed(eyre::eyre!(e))
            }
        }
    }

    async fn try_resolve<T: TxManager>(
        &self,
        game_address: Address,
        submitter: &ChallengeSubmitter<T>,
        cancel: &CancellationToken,
    ) -> Result<u64, ChallengeSubmitError> {
        let calldata = encode_resolve_calldata();
        info!(game = %game_address, "submitting resolve transaction");
        match submitter.send_bond_tx(game_address, game_address, calldata).await {
            Ok(tx_hash) => {
                let confirmed_at = self.clock.wall_clock_unix_secs();
                info!(game = %game_address, tx_hash = %tx_hash, "resolve transaction confirmed");
                ChallengerMetrics::resolve_tx_outcome_total(ChallengerMetrics::STATUS_SUCCESS)
                    .increment(1);
                Ok(confirmed_at)
            }
            Err(e) if e.is_shutdown_channel_closed(cancel) => Err(e),
            Err(e) => {
                ChallengerMetrics::resolve_tx_outcome_total(ChallengerMetrics::STATUS_ERROR)
                    .increment(1);
                Err(e)
            }
        }
    }

    async fn record_finality_metric(
        &self,
        game_address: Address,
        verifier_client: &dyn AggregateVerifierClient,
        confirmed_at: u64,
    ) {
        if tokio::time::timeout(
            FINALITY_METRIC_TIMEOUT,
            self.record_finality_time(game_address, verifier_client, confirmed_at),
        )
        .await
        .is_err()
        {
            warn!(
                timeout_secs = FINALITY_METRIC_TIMEOUT.as_secs(),
                "timed out collecting finality metrics"
            );
        }
    }

    async fn record_finality_time(
        &self,
        game_address: Address,
        verifier_client: &dyn AggregateVerifierClient,
        confirmed_at: u64,
    ) {
        let l2_block_number = match verifier_client.game_info(game_address).await {
            Ok(game_info) => game_info.l2_block_number,
            Err(error) => {
                warn!(
                    game = %game_address,
                    error = %error,
                    "failed to read game info for finality metric"
                );
                return;
            }
        };
        let header = match self
            .l2_provider
            .header_by_number(BlockNumberOrTag::Number(l2_block_number))
            .await
        {
            Ok(header) => header,
            Err(error) => {
                warn!(
                    game = %game_address,
                    l2_block_number,
                    error = %error,
                    "failed to read L2 block timestamp for finality metric"
                );
                return;
            }
        };

        let finality_time_secs = confirmed_at.saturating_sub(header.timestamp);
        ChallengerMetrics::game_finality_time_seconds().record(finality_time_secs as f64);
    }

    async fn check_withdrawal_ready(
        &mut self,
        game_address: Address,
        bond_recipient: Address,
        verifier_client: &dyn AggregateVerifierClient,
    ) -> eyre::Result<bool> {
        let weth_address = verifier_client.delayed_weth(game_address).await?;
        let delay = self.weth_delay(weth_address).await?;
        let delay_started_at = self
            .weth_client
            .withdrawal_timestamp(weth_address, game_address, bond_recipient)
            .await?;
        if delay_started_at == 0 {
            debug!(game = %game_address, recipient = %bond_recipient, "bond marked unlocked without DelayedWETH withdrawal state");
            return Ok(false);
        }

        let ready_at = delay_started_at.saturating_add(delay.as_secs());
        let now = self.clock.wall_clock_unix_secs();
        if now < ready_at {
            debug!(
                game = %game_address,
                ready_at = ready_at,
                now = now,
                remaining_secs = ready_at.saturating_sub(now),
                "waiting for DelayedWETH delay"
            );
            return Ok(false);
        }

        Ok(true)
    }

    async fn try_withdraw_if_ready<T: TxManager>(
        &mut self,
        game_address: Address,
        bond_recipient: Address,
        verifier_client: &dyn AggregateVerifierClient,
        submitter: &ChallengeSubmitter<T>,
        cancel: &CancellationToken,
    ) -> eyre::Result<bool> {
        let Some(ready_res) = cancel
            .run_until_cancelled(self.check_withdrawal_ready(
                game_address,
                bond_recipient,
                verifier_client,
            ))
            .await
        else {
            return Ok(true);
        };
        if !ready_res? {
            return Ok(false);
        }

        if cancel.is_cancelled() {
            return Ok(true);
        }

        match Self::send_claim_credit(game_address, "withdraw", submitter, cancel).await {
            Ok(()) => {
                ChallengerMetrics::bonds_completed_total().increment(1);
                Ok(true)
            }
            Err(e) if e.is_shutdown_channel_closed(cancel) => Ok(true),
            Err(e) => Err(e.into()),
        }
    }

    async fn send_claim_credit<T: TxManager>(
        game_address: Address,
        step: &'static str,
        submitter: &ChallengeSubmitter<T>,
        cancel: &CancellationToken,
    ) -> Result<(), ChallengeSubmitError> {
        let calldata = encode_claim_credit_calldata();
        ChallengerMetrics::claim_credit_tx_submitted_total().increment(1);
        info!(game = %game_address, step, "submitting claimCredit transaction");

        let result = submitter.send_bond_tx(game_address, game_address, calldata).await;
        match &result {
            Ok(tx_hash) => {
                info!(game = %game_address, tx_hash = %tx_hash, step, "claimCredit transaction confirmed");
                ChallengerMetrics::claim_credit_tx_outcome_total(ChallengerMetrics::STATUS_SUCCESS)
                    .increment(1);
            }
            Err(e) if e.is_shutdown_channel_closed(cancel) => {}
            Err(_) => {
                ChallengerMetrics::claim_credit_tx_outcome_total(ChallengerMetrics::STATUS_ERROR)
                    .increment(1)
            }
        }
        result.map(|_| ())
    }

    async fn weth_delay(&mut self, weth_address: Address) -> eyre::Result<Duration> {
        if let Some(&delay) = self.weth_delays.get(&weth_address) {
            return Ok(delay);
        }

        let delay = self.weth_client.delay(weth_address).await?;
        info!(weth = %weth_address, delay_secs = delay.as_secs(), "DelayedWETH delay configured");
        self.weth_delays.insert(weth_address, delay);
        Ok(delay)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        future::Future,
        pin::Pin,
        sync::{
            Arc,
            atomic::{AtomicU64, Ordering},
        },
    };

    use alloy_primitives::B256;
    use base_proof_contracts::{GameAtIndex, MockDelayedWETHClient};
    use base_tx_manager::test_utils::MockTxManager;
    use futures::stream::BoxStream;
    #[cfg(feature = "metrics")]
    use metrics_util::{
        MetricKind,
        debugging::{DebugValue, DebuggingRecorder},
    };
    use tokio::sync::Notify;

    use super::*;
    use crate::test_utils::{
        MockAggregateVerifier, MockDisputeGameFactory, MockL2Provider, ResolvingTxManager,
        TEST_DISCOVERY_INTERVAL, addr, build_test_header_and_account, mock_state,
    };

    struct FixedClock {
        monotonic: Duration,
        wall_unix: u64,
    }

    impl Clock for FixedClock {
        fn now(&self) -> Duration {
            self.monotonic
        }

        fn sleep(&self, _duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
            Box::pin(std::future::pending())
        }

        fn interval(&self, _period: Duration) -> BoxStream<'static, ()> {
            Box::pin(futures::stream::pending())
        }

        fn wall_clock_unix_secs(&self) -> u64 {
            self.wall_unix
        }
    }

    struct StepClock(Arc<AtomicU64>);

    impl Clock for StepClock {
        fn now(&self) -> Duration {
            Duration::from_secs(self.0.load(Ordering::Relaxed))
        }

        fn sleep(&self, _duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
            Box::pin(std::future::pending())
        }

        fn interval(&self, _period: Duration) -> BoxStream<'static, ()> {
            Box::pin(futures::stream::pending())
        }

        fn wall_clock_unix_secs(&self) -> u64 {
            self.0.load(Ordering::Relaxed)
        }
    }

    const LOOKBACK_DURATION: Duration = Duration::from_secs(30 * 24 * 60 * 60);

    fn game_created_at(index: u64, timestamp: u64) -> GameAtIndex {
        GameAtIndex { game_type: 0, timestamp, proxy: addr(index) }
    }

    fn claim_addr() -> Address {
        Address::repeat_byte(0xCC)
    }

    fn registry_addr() -> Address {
        Address::repeat_byte(0xAA)
    }

    fn fixed_clock(wall_unix: u64) -> FixedClock {
        FixedClock { monotonic: Duration::from_secs(wall_unix), wall_unix }
    }

    fn game_state(
        bond_recipient: Address,
        zk_prover: Address,
        resolved_at: u64,
        bond_unlocked: bool,
    ) -> crate::test_utils::MockGameState {
        let mut state = mock_state(base_proof_contracts::GameStatus::InProgress, zk_prover, 100);
        state.bond_recipient = bond_recipient;
        state.resolved_at = resolved_at;
        state.bond_unlocked = bond_unlocked;
        state.game_over = true;
        state.delayed_weth = addr(9);
        state
    }

    fn verifier(state: crate::test_utils::MockGameState) -> Arc<MockAggregateVerifier> {
        Arc::new(MockAggregateVerifier::new(HashMap::from([(addr(0), state)])))
    }

    fn manager(
        claim_addr: Address,
        weth_client: Arc<dyn DelayedWETHClient>,
        clock: FixedClock,
        metrics_enabled: bool,
    ) -> BondManager<FixedClock> {
        let games = vec![game_created_at(0, clock.wall_unix)];
        manager_with_games(claim_addr, weth_client, clock, metrics_enabled, games)
    }

    fn manager_with_games(
        claim_addr: Address,
        weth_client: Arc<dyn DelayedWETHClient>,
        clock: FixedClock,
        metrics_enabled: bool,
        games: Vec<base_proof_contracts::GameAtIndex>,
    ) -> BondManager<FixedClock> {
        let factory = Arc::new(MockDisputeGameFactory::new(games));
        manager_with_factory(claim_addr, weth_client, clock, metrics_enabled, factory)
    }

    fn manager_with_factory(
        claim_addr: Address,
        weth_client: Arc<dyn DelayedWETHClient>,
        clock: FixedClock,
        metrics_enabled: bool,
        factory: Arc<MockDisputeGameFactory>,
    ) -> BondManager<FixedClock> {
        let l2_provider = MockL2Provider::default();
        let (header, account) = build_test_header_and_account(100, B256::ZERO);
        l2_provider.insert_block(100, header, account);
        BondManager::new(
            BondManagerConfig {
                claim_addresses: vec![claim_addr],
                lookback_duration: LOOKBACK_DURATION,
                discovery_interval: TEST_DISCOVERY_INTERVAL,
                metrics_enabled,
                anchor_state_registry: registry_addr(),
            },
            factory,
            weth_client,
            Arc::new(l2_provider),
            clock,
        )
    }

    fn bond_submitter(
        responses: Vec<base_tx_manager::SendResponse>,
    ) -> (ChallengeSubmitter<MockTxManager>, MockTxManager) {
        let tx_manager = MockTxManager::with_responses(responses);
        (ChallengeSubmitter::new(tx_manager.clone()), tx_manager)
    }

    /// Like [`bond_submitter`], but a successful transaction sent to a game of `verifier`
    /// resolves it, as `resolve()` does onchain.
    fn resolving_submitter(
        verifier: &Arc<MockAggregateVerifier>,
        responses: Vec<base_tx_manager::SendResponse>,
    ) -> (ChallengeSubmitter<ResolvingTxManager>, MockTxManager) {
        let tx_manager = MockTxManager::with_responses(responses);
        let resolving =
            ResolvingTxManager { inner: tx_manager.clone(), verifier: Arc::clone(verifier) };
        (ChallengeSubmitter::new(resolving), tx_manager)
    }

    /// Runs discovery steps until the actions queued by the scan are drained. Each step sends at
    /// most one bond transaction, so a scan's actions are sent over successive driver steps.
    async fn scan_until_drained<C: Clock, T: TxManager>(
        mgr: &mut BondManager<C>,
        verifier: &dyn AggregateVerifierClient,
        submitter: &ChallengeSubmitter<T>,
    ) {
        loop {
            mgr.discover_claimable_games(verifier, submitter, &CancellationToken::new())
                .await
                .unwrap();
            if mgr.pending_actions.is_empty() {
                break;
            }
        }
    }

    fn mock_weth_client(delay_secs: u64, unlocked_at: u64) -> Arc<dyn DelayedWETHClient> {
        let mut mock = MockDelayedWETHClient::new();
        mock.expect_delay()
            .withf(|&weth| weth == addr(9))
            .times(1)
            .returning(move |_| Ok(Duration::from_secs(delay_secs)));
        mock.expect_withdrawal_timestamp()
            .withf(|&weth, &owner, &guy| weth == addr(9) && owner == addr(0) && guy == claim_addr())
            .times(1)
            .returning(move |_, _, _| Ok(unlocked_at));
        Arc::new(mock)
    }

    #[tokio::test]
    async fn scan_resolves_unresolved_challenge_bond() {
        let claim_addr = claim_addr();
        let state = game_state(Address::repeat_byte(0xDD), claim_addr, 0, false);
        let verifier = verifier(state);
        let (submitter, tx_manager) =
            bond_submitter(vec![Ok(MockTxManager::receipt_with_status(true, B256::ZERO))]);
        let mut mgr = manager(
            claim_addr,
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );

        mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(tx_manager.recorded_calls().len(), 1);
        assert_eq!(verifier.game_info_read_count(addr(0)), 0);
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn scan_records_finality_time_when_resolving_game() {
        let claim_addr = claim_addr();
        let state = game_state(Address::repeat_byte(0xDD), claim_addr, 0, false);
        let verifier = verifier(state);
        // The resolve transaction resolves the game onchain, so its `resolvedAt` is set.
        let (submitter, _) = resolving_submitter(
            &verifier,
            vec![Ok(MockTxManager::receipt_with_status(true, B256::ZERO))],
        );
        let mut mgr = manager(
            claim_addr,
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            true,
        );
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        metrics::with_local_recorder(&recorder, || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("test runtime must build")
                .block_on(async {
                    mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
                        .await
                        .unwrap();
                });
        });

        let snapshot = snapshotter.snapshot().into_vec();
        let finality_time = snapshot.iter().find_map(|(key, _, _, value)| {
            (key.kind() == MetricKind::Histogram
                && key.key().name() == "base_challenger.game_finality_time_seconds")
                .then_some(value)
        });
        assert_eq!(finality_time, Some(&DebugValue::Histogram(vec![2_000_000_000.0.into()])),);
        assert_eq!(verifier.game_info_read_count(addr(0)), 1);
    }

    #[cfg(feature = "metrics")]
    #[tokio::test(start_paused = true)]
    async fn scan_submits_one_bond_before_waiting_for_finality_metric() {
        let claim_addr = claim_addr();
        let state = game_state(Address::repeat_byte(0xDD), claim_addr, 0, false);
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (addr(0), state.clone()),
            (addr(1), state),
        ])));
        let factory = Arc::new(MockDisputeGameFactory::new(vec![
            game_created_at(0, 2_000_000_000),
            game_created_at(1, 2_000_000_000),
        ]));
        let mut l2_provider = MockL2Provider::default();
        let (header, account) = build_test_header_and_account(100, B256::ZERO);
        l2_provider.insert_block(100, header, account);
        l2_provider.header_delay = Some(FINALITY_METRIC_TIMEOUT + Duration::from_secs(1));
        let mut mgr = BondManager::new(
            BondManagerConfig {
                claim_addresses: vec![claim_addr],
                lookback_duration: LOOKBACK_DURATION,
                discovery_interval: TEST_DISCOVERY_INTERVAL,
                metrics_enabled: true,
                anchor_state_registry: registry_addr(),
            },
            factory,
            Arc::new(MockDelayedWETHClient::new()),
            Arc::new(l2_provider),
            fixed_clock(2_000_000_000),
        );
        let (submitter, tx_manager) = resolving_submitter(
            &verifier,
            vec![
                Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
                Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
            ],
        );

        let scan = tokio::spawn(async move {
            mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
                .await
                .unwrap();
            (mgr, verifier, submitter)
        });
        tokio::task::yield_now().await;

        assert_eq!(tx_manager.recorded_calls().len(), 1);

        tokio::time::advance(FINALITY_METRIC_TIMEOUT).await;
        let (mut mgr, verifier, submitter) = scan.await.unwrap();

        let second_scan = tokio::spawn(async move {
            mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new()).await
        });
        tokio::task::yield_now().await;
        assert_eq!(tx_manager.recorded_calls().len(), 2);
        tokio::time::advance(FINALITY_METRIC_TIMEOUT).await;
        second_scan.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn scan_ignores_zero_zk_prover_match() {
        let state = game_state(Address::repeat_byte(0xDD), Address::ZERO, 0, false);
        let verifier = verifier(state);
        let (submitter, tx_manager) = bond_submitter(vec![]);
        let mut mgr = manager(
            Address::ZERO,
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );

        mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();

        assert!(tx_manager.recorded_calls().is_empty());
    }

    #[tokio::test]
    async fn scan_unlocks_resolved_claimable_bond() {
        let claim_addr = claim_addr();
        let state = game_state(claim_addr, Address::ZERO, 2_000_000_000, false);
        let verifier = verifier(state);
        let (submitter, tx_manager) =
            bond_submitter(vec![Ok(MockTxManager::receipt_with_status(true, B256::ZERO))]);
        let mut mgr = manager(
            claim_addr,
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );

        mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(tx_manager.recorded_calls().len(), 1);
    }

    #[tokio::test]
    async fn scan_waits_for_delayed_weth_timestamp() {
        let claim_addr = claim_addr();
        let state = game_state(claim_addr, Address::ZERO, 2_000_000_000, true);
        let verifier = verifier(state);
        let (submitter, tx_manager) = resolving_submitter(&verifier, vec![]);
        let mut mgr = manager(claim_addr, mock_weth_client(60, 100), fixed_clock(150), false);

        mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(verifier.delayed_weth_reads.lock().unwrap().len(), 1);
        assert!(tx_manager.recorded_calls().is_empty());
    }

    #[tokio::test]
    async fn scan_withdraws_after_delayed_weth_timestamp() {
        let claim_addr = claim_addr();
        let state = game_state(claim_addr, Address::ZERO, 2_000_000_000, true);
        let verifier = verifier(state);
        let (submitter, tx_manager) = resolving_submitter(
            &verifier,
            vec![Ok(MockTxManager::receipt_with_status(true, B256::ZERO))],
        );
        let mut mgr = manager(claim_addr, mock_weth_client(60, 100), fixed_clock(160), false);

        mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(verifier.delayed_weth_reads.lock().unwrap().len(), 1);
        assert_eq!(tx_manager.recorded_calls().len(), 1);
    }

    #[tokio::test]
    async fn scan_caches_delayed_weth_delay_per_contract_address() {
        let claim_addr = claim_addr();
        let weth_a = addr(9);
        let weth_b = addr(10);
        let mut state_a = game_state(claim_addr, Address::ZERO, 2_000_000_000, true);
        state_a.delayed_weth = weth_a;
        let mut state_b = game_state(claim_addr, Address::ZERO, 2_000_000_000, true);
        state_b.delayed_weth = weth_b;
        let mut state_c = game_state(claim_addr, Address::ZERO, 2_000_000_000, true);
        state_c.delayed_weth = weth_a;
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (addr(0), state_a),
            (addr(1), state_b),
            (addr(2), state_c),
        ])));
        let games = vec![game_created_at(0, 180), game_created_at(1, 180), game_created_at(2, 180)];
        let mut weth_mock = MockDelayedWETHClient::new();
        weth_mock
            .expect_delay()
            .withf(move |&weth| weth == weth_a)
            .times(1)
            .returning(|_| Ok(Duration::from_secs(60)));
        weth_mock
            .expect_delay()
            .withf(move |&weth| weth == weth_b)
            .times(1)
            .returning(|_| Ok(Duration::from_secs(120)));
        weth_mock
            .expect_withdrawal_timestamp()
            .withf(move |&weth, &owner, &guy| {
                weth == weth_a && owner == addr(0) && guy == claim_addr
            })
            .times(1)
            .returning(|_, _, _| Ok(100));
        weth_mock
            .expect_withdrawal_timestamp()
            .withf(move |&weth, &owner, &guy| {
                weth == weth_b && owner == addr(1) && guy == claim_addr
            })
            .times(1)
            .returning(|_, _, _| Ok(100));
        weth_mock
            .expect_withdrawal_timestamp()
            .withf(move |&weth, &owner, &guy| {
                weth == weth_a && owner == addr(2) && guy == claim_addr
            })
            .times(1)
            .returning(|_, _, _| Ok(100));
        let (submitter, tx_manager) = bond_submitter(vec![
            Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
            Ok(MockTxManager::receipt_with_status(true, B256::repeat_byte(0x01))),
        ]);
        let mut mgr =
            manager_with_games(claim_addr, Arc::new(weth_mock), fixed_clock(180), false, games);

        // Step 1: addr(0) uses weth_a (ready at 160 <= 180) and withdraws.
        mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(tx_manager.recorded_calls().len(), 1);
        assert_eq!(tx_manager.recorded_calls()[0].to, Some(addr(0)));

        // Step 2: addr(1) uses weth_b (ready at 220 > 180) and waits, so the step advances to
        // addr(2), which reuses the cached weth_a delay without a second delay() RPC.
        mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(tx_manager.recorded_calls().len(), 2);
        assert_eq!(tx_manager.recorded_calls()[1].to, Some(addr(2)));
    }

    #[tokio::test]
    async fn scan_caps_to_one_tx_per_call_and_drains_queue_across_calls() {
        let claim_addr = claim_addr();
        // Registry-parented games are independent: none waits on another's resolution.
        let state = child_game(
            registry_addr(),
            game_state(Address::repeat_byte(0xDD), claim_addr, 0, false),
        );
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (addr(0), state.clone()),
            (addr(1), state.clone()),
            (addr(2), state),
        ])));
        let factory = Arc::new(MockDisputeGameFactory::new(vec![
            game_created_at(0, 2_000_000_000),
            game_created_at(1, 2_000_000_000),
            game_created_at(2, 2_000_000_000),
        ]));
        let (submitter, tx_manager) = bond_submitter(vec![
            Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
            Ok(MockTxManager::receipt_with_status(true, B256::repeat_byte(0x01))),
            Ok(MockTxManager::receipt_with_status(true, B256::repeat_byte(0x02))),
        ]);
        let mut mgr = BondManager::new(
            BondManagerConfig {
                claim_addresses: vec![claim_addr],
                lookback_duration: LOOKBACK_DURATION,
                discovery_interval: TEST_DISCOVERY_INTERVAL,
                metrics_enabled: false,
                anchor_state_registry: registry_addr(),
            },
            Arc::clone(&factory) as Arc<dyn DisputeGameFactoryClient>,
            Arc::new(MockDelayedWETHClient::new()),
            Arc::new(MockL2Provider::default()),
            fixed_clock(2_000_000_000),
        );

        mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(tx_manager.recorded_calls().len(), 1);
        assert_eq!(tx_manager.recorded_calls()[0].to, Some(addr(0)));

        // Clearing the factory proves subsequent calls drain the queued actions without rescanning.
        factory.games.lock().unwrap().clear();
        mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(tx_manager.recorded_calls().len(), 2);
        assert_eq!(tx_manager.recorded_calls()[1].to, Some(addr(1)));

        mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(tx_manager.recorded_calls().len(), 3);
        assert_eq!(tx_manager.recorded_calls()[2].to, Some(addr(2)));

        // Queue is drained and scan interval has not elapsed.
        mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(tx_manager.recorded_calls().len(), 3);
    }

    #[tokio::test]
    async fn scan_skips_unready_withdrawal_and_advances_next_ready_bond() {
        let claim_addr = claim_addr();
        let unready = game_state(claim_addr, Address::ZERO, 2_000_000_000, true);
        // Unlocks stay queued in factory order behind the withdrawal; resolves are sent first.
        let unlockable = game_state(claim_addr, Address::ZERO, 2_000_000_000, false);
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (addr(0), unready),
            (addr(1), unlockable.clone()),
            (addr(2), unlockable),
        ])));
        let factory = Arc::new(MockDisputeGameFactory::new(vec![
            game_created_at(0, 150),
            game_created_at(1, 150),
            game_created_at(2, 150),
        ]));
        let (submitter, tx_manager) = bond_submitter(vec![
            Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
            Ok(MockTxManager::receipt_with_status(true, B256::repeat_byte(0x01))),
        ]);
        let mut mgr = BondManager::new(
            BondManagerConfig {
                claim_addresses: vec![claim_addr],
                lookback_duration: LOOKBACK_DURATION,
                discovery_interval: TEST_DISCOVERY_INTERVAL,
                metrics_enabled: false,
                anchor_state_registry: registry_addr(),
            },
            factory,
            mock_weth_client(60, 100),
            Arc::new(MockL2Provider::default()),
            fixed_clock(150),
        );

        mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(tx_manager.recorded_calls().len(), 1);
        assert_eq!(tx_manager.recorded_calls()[0].to, Some(addr(1)));

        mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(tx_manager.recorded_calls().len(), 2);
        assert_eq!(tx_manager.recorded_calls()[1].to, Some(addr(2)));
    }

    #[tokio::test]
    async fn scan_refreshes_stale_queue_when_discovery_interval_elapses() {
        let claim_addr = claim_addr();
        // Registry-parented games are independent: none waits on another's resolution.
        let state = child_game(
            registry_addr(),
            game_state(Address::repeat_byte(0xDD), claim_addr, 0, false),
        );
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (addr(0), state.clone()),
            (addr(1), state),
        ])));
        let factory = Arc::new(MockDisputeGameFactory::new(vec![
            game_created_at(0, 1_000),
            game_created_at(1, 1_000),
        ]));
        let clock_secs = Arc::new(AtomicU64::new(1_000));
        let (submitter, tx_manager) =
            bond_submitter(vec![Ok(MockTxManager::receipt_with_status(true, B256::ZERO))]);
        let mut mgr = BondManager::new(
            BondManagerConfig {
                claim_addresses: vec![claim_addr],
                lookback_duration: LOOKBACK_DURATION,
                discovery_interval: TEST_DISCOVERY_INTERVAL,
                metrics_enabled: false,
                anchor_state_registry: registry_addr(),
            },
            factory,
            Arc::new(MockDelayedWETHClient::new()),
            Arc::new(MockL2Provider::default()),
            StepClock(Arc::clone(&clock_secs)),
        );

        // First call queues both games and resolves addr(0), leaving addr(1) queued.
        mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(tx_manager.recorded_calls().len(), 1);
        assert_eq!(tx_manager.recorded_calls()[0].to, Some(addr(0)));
        assert_eq!(mgr.pending_actions.len(), 1);

        // Mark both games already claimed externally and advance past discovery_interval.
        {
            let mut games = verifier.games.lock().unwrap();
            for g in games.values_mut() {
                g.resolved_at = 1_001;
                g.bond_unlocked = true;
                g.bond_claimed = true;
            }
        }
        clock_secs.fetch_add(TEST_DISCOVERY_INTERVAL.as_secs(), Ordering::Relaxed);

        // Fresh scan replaces the stale queue instead of submitting a stale resolve for addr(1).
        mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(tx_manager.recorded_calls().len(), 1);
    }

    #[tokio::test]
    async fn failed_action_consumes_step_budget_and_advances_next_call() {
        let claim_addr = claim_addr();
        let resolve_state = game_state(Address::repeat_byte(0xDD), claim_addr, 0, false);
        let unlock_state = game_state(claim_addr, Address::repeat_byte(0xDD), 100, false);
        let withdraw_state = game_state(claim_addr, Address::repeat_byte(0xDD), 100, true);
        // Resolves are sent before unlocks and withdrawals, which keep factory order, so the
        // action that follows the failed withdrawal is an unlock.
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (addr(0), resolve_state),
            (addr(1), unlock_state.clone()),
            (addr(2), withdraw_state),
            (addr(3), unlock_state),
        ])));
        let factory = Arc::new(MockDisputeGameFactory::new(vec![
            game_created_at(0, 1_000),
            game_created_at(1, 1_000),
            game_created_at(2, 1_000),
            game_created_at(3, 1_000),
        ]));
        let (submitter, tx_manager) = bond_submitter(vec![
            Ok(MockTxManager::receipt_with_status(false, B256::ZERO)),
            Ok(MockTxManager::receipt_with_status(false, B256::ZERO)),
            Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
        ]);
        let mut mgr = BondManager::new(
            BondManagerConfig {
                claim_addresses: vec![claim_addr],
                lookback_duration: LOOKBACK_DURATION,
                discovery_interval: TEST_DISCOVERY_INTERVAL,
                metrics_enabled: false,
                anchor_state_registry: registry_addr(),
            },
            factory,
            Arc::new(MockDelayedWETHClient::new()),
            Arc::new(MockL2Provider::default()),
            fixed_clock(1_000),
        );

        // Call 1: failed Resolve for addr(0) consumes the step budget without trying addr(1).
        mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(tx_manager.recorded_calls().len(), 1);
        assert_eq!(tx_manager.recorded_calls()[0].to, Some(addr(0)));
        assert!(verifier.delayed_weth_reads.lock().unwrap().is_empty());

        // Remove addr(2) so try_withdraw_if_ready hits an RPC error on delayed_weth().
        verifier.games.lock().unwrap().remove(&addr(2));

        // Call 2: failed Unlock for addr(1) consumes the step budget without trying addr(2).
        mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(tx_manager.recorded_calls().len(), 2);
        assert_eq!(tx_manager.recorded_calls()[1].to, Some(addr(1)));
        assert!(verifier.delayed_weth_reads.lock().unwrap().is_empty());

        // Call 3: failed WithdrawIfReady for addr(2) consumes the step budget without trying addr(3).
        mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(*verifier.delayed_weth_reads.lock().unwrap(), vec![addr(2)]);
        assert_eq!(tx_manager.recorded_calls().len(), 2);

        // Call 4: next call advances addr(3).
        mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(tx_manager.recorded_calls().len(), 3);
        assert_eq!(tx_manager.recorded_calls()[2].to, Some(addr(3)));
    }

    fn child_game(
        parent: Address,
        state: crate::test_utils::MockGameState,
    ) -> crate::test_utils::MockGameState {
        let mut state = state;
        state.game_info.parent_address = parent;
        state
    }

    #[tokio::test]
    async fn scan_caps_resolves_and_continues_oldest_first_on_next_scan() {
        let claim_addr = claim_addr();
        let other = Address::repeat_byte(0xDD);
        let tip = addr(0);
        let ancestor = |depth: usize| Address::repeat_byte(0x20 + depth as u8);
        let depth = AncestorResolver::MAX_RESOLVES_PER_SCAN + 3;
        let mut games = HashMap::new();
        for d in 1..=depth {
            let parent = if d == depth { registry_addr() } else { ancestor(d + 1) };
            games.insert(
                ancestor(d),
                child_game(parent, game_state(other, Address::ZERO, 0, false)),
            );
        }
        games.insert(tip, child_game(ancestor(1), game_state(other, claim_addr, 0, false)));
        let verifier = Arc::new(MockAggregateVerifier::new(games));
        let (submitter, tx_manager) = resolving_submitter(
            &verifier,
            (0..=depth).map(|_| Ok(MockTxManager::receipt_with_status(true, B256::ZERO))).collect(),
        );
        let mut mgr = manager(
            claim_addr,
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        // Oldest ancestors first: `depth`, `depth - 1`, ...
        let oldest_first: Vec<Address> = (1..=depth).rev().map(ancestor).collect();
        let first_scan = recorded_targets(&tx_manager);
        assert_eq!(first_scan, oldest_first[..AncestorResolver::MAX_RESOLVES_PER_SCAN]);

        for target in &first_scan {
            verifier.games.lock().unwrap().get_mut(target).unwrap().resolved_at = 1;
        }
        mgr.clock.monotonic += TEST_DISCOVERY_INTERVAL;

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        let mut expected = oldest_first[AncestorResolver::MAX_RESOLVES_PER_SCAN..].to_vec();
        expected.push(tip);
        assert_eq!(
            recorded_targets(&tx_manager)[AncestorResolver::MAX_RESOLVES_PER_SCAN..],
            expected
        );
    }

    /// Runs one scan where owned games fill the resolve cap with themselves and one unowned
    /// game-over ancestor each, a further owned game is ready but left unqueued by the cap, and a
    /// last owned game's cached links reach that one through two unowned unresolved games. The
    /// unqueued game's parent is a resolved game when `parent_resolved`, or one of the queued
    /// ancestors. Returns the verifier, the sent targets, and the older of the two unowned games.
    async fn scan_past_game_left_unqueued_by_cap(
        parent_resolved: bool,
    ) -> (Arc<MockAggregateVerifier>, Vec<Address>, Address) {
        let other = Address::repeat_byte(0xDD);
        let fillers = AncestorResolver::MAX_RESOLVES_PER_SCAN as u64 / 2;
        let [unqueued, last] = [addr(fillers), addr(fillers + 1)];
        let [resolved_parent, older, newer] = [addr(300), addr(301), addr(302)];
        let mut games = HashMap::new();
        for index in 0..fillers {
            let ancestor = addr(100 + index);
            games.insert(
                ancestor,
                child_game(registry_addr(), game_state(other, Address::ZERO, 0, false)),
            );
            games.insert(
                addr(index),
                child_game(ancestor, game_state(other, claim_addr(), 0, false)),
            );
        }
        games.insert(
            resolved_parent,
            child_game(registry_addr(), game_state(other, Address::ZERO, 1, false)),
        );
        let unqueued_parent = if parent_resolved { resolved_parent } else { addr(100) };
        games.insert(
            unqueued,
            child_game(unqueued_parent, game_state(other, claim_addr(), 0, false)),
        );
        games.insert(older, child_game(unqueued, game_state(other, Address::ZERO, 0, false)));
        games.insert(newer, child_game(older, game_state(other, Address::ZERO, 0, false)));
        games.insert(last, child_game(newer, game_state(other, claim_addr(), 0, false)));
        let verifier = Arc::new(MockAggregateVerifier::new(games));
        let (submitter, tx_manager) = resolving_submitter(&verifier, many_receipts(20));
        let mut mgr = manager_with_games(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
            (0..fillers + 2).map(|index| game_created_at(index, 2_000_000_000)).collect(),
        );
        mgr.ancestors.record_parent_link(newer, older);
        mgr.ancestors.record_parent_link(older, unqueued);

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        (verifier, recorded_targets(&tx_manager), older)
    }

    #[tokio::test]
    async fn scan_reads_nothing_past_ready_game_left_unqueued_by_cap() {
        let (verifier, sent, older) = scan_past_game_left_unqueued_by_cap(false).await;

        assert_eq!(sent.len(), AncestorResolver::MAX_RESOLVES_PER_SCAN, "{sent:?}");
        // The game the cap left unqueued is deferred, so the walk reaching it reads nothing
        // more past it.
        assert!(!verifier.resolution_reads.lock().unwrap().contains(&older));
    }

    #[tokio::test]
    async fn scan_reads_nothing_past_game_with_resolved_parent_left_unqueued_by_cap() {
        let (verifier, sent, older) = scan_past_game_left_unqueued_by_cap(true).await;

        assert_eq!(sent.len(), AncestorResolver::MAX_RESOLVES_PER_SCAN, "{sent:?}");
        assert!(!verifier.resolution_reads.lock().unwrap().contains(&older));
    }

    fn recorded_targets(tx_manager: &MockTxManager) -> Vec<Address> {
        tx_manager.recorded_calls().iter().filter_map(|call| call.to).collect()
    }

    #[tokio::test]
    async fn scan_resolves_unowned_parent_before_owned_child() {
        let claim_addr = claim_addr();
        let other = Address::repeat_byte(0xDD);
        let parent = addr(7);
        let child = addr(0);
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (parent, game_state(other, Address::ZERO, 0, false)),
            (child, child_game(parent, game_state(other, claim_addr, 0, false))),
        ])));
        let (submitter, tx_manager) = resolving_submitter(
            &verifier,
            vec![
                Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
                Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
            ],
        );
        let mut mgr = manager(
            claim_addr,
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        assert_eq!(recorded_targets(&tx_manager), vec![parent, child]);
    }

    #[tokio::test]
    async fn scan_skips_descendant_when_queued_ancestor_send_fails() {
        let other = Address::repeat_byte(0xDD);
        let (parent, child) = (addr(7), addr(0));
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (parent, game_state(other, Address::ZERO, 0, false)),
            (child, child_game(parent, game_state(other, claim_addr(), 0, false))),
        ])));
        // The mock has no response for a second transaction, so one sent anyway panics.
        let (submitter, tx_manager) = resolving_submitter(
            &verifier,
            vec![Ok(MockTxManager::receipt_with_status(false, B256::ZERO))],
        );
        let mut mgr = manager(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        assert_eq!(recorded_targets(&tx_manager), vec![parent]);
    }

    #[tokio::test]
    async fn scan_skips_descendant_when_later_walk_clears_the_parent_link_cache() {
        let other = Address::repeat_byte(0xDD);
        let (parent, child) = (addr(100), addr(0));
        let (later_parent, later_child) = (addr(101), addr(1));
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (parent, child_game(registry_addr(), game_state(other, Address::ZERO, 0, false))),
            (child, child_game(parent, game_state(other, claim_addr(), 0, false))),
            (later_parent, child_game(registry_addr(), game_state(other, Address::ZERO, 0, false))),
            (later_child, child_game(later_parent, game_state(other, claim_addr(), 0, false))),
        ])));
        let (submitter, tx_manager) = resolving_submitter(
            &verifier,
            vec![
                Ok(MockTxManager::receipt_with_status(false, B256::ZERO)),
                Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
                Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
                Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
            ],
        );
        let mut mgr = manager_with_games(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
            vec![game_created_at(0, 2_000_000_000), game_created_at(1, 2_000_000_000)],
        );
        // The first walk learns two links and fills the cache; the second walk's first link
        // clears it, after `parent` and `child` are queued.
        for index in 0..AncestorResolver::MAX_CACHED_PARENT_LINKS as u64 - 2 {
            mgr.ancestors.record_parent_link(addr(1_000_000 + index), addr(2_000_000 + index));
        }

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        assert_eq!(recorded_targets(&tx_manager), vec![parent, later_parent, later_child]);
    }

    #[tokio::test]
    async fn scan_skips_descendant_when_queued_ancestor_send_succeeds_without_resolving() {
        // `resolve()` can succeed without setting `resolvedAt`, for example when a nullified
        // proof makes `_updateProofCount` return early. A submitter that does not apply the
        // transaction leaves `resolvedAt` at zero in the same way.
        let other = Address::repeat_byte(0xDD);
        let (parent, child) = (addr(7), addr(0));
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (parent, game_state(other, Address::ZERO, 0, false)),
            (child, child_game(parent, game_state(other, claim_addr(), 0, false))),
        ])));
        let (submitter, tx_manager) =
            bond_submitter(vec![Ok(MockTxManager::receipt_with_status(true, B256::ZERO))]);
        let mut mgr = manager(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        assert_eq!(recorded_targets(&tx_manager), vec![parent]);
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn scan_records_finality_time_only_for_owned_games_when_resolving_ancestors() {
        let claim_addr = claim_addr();
        let other = Address::repeat_byte(0xDD);
        let parent = addr(7);
        let child = addr(0);
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (parent, game_state(other, Address::ZERO, 0, false)),
            (child, child_game(parent, game_state(other, claim_addr, 0, false))),
        ])));
        let (submitter, tx_manager) = resolving_submitter(&verifier, many_receipts(2));
        let mut mgr = manager(
            claim_addr,
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            true,
        );
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        metrics::with_local_recorder(&recorder, || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("test runtime must build")
                .block_on(async {
                    scan_until_drained(&mut mgr, &*verifier, &submitter).await;
                });
        });

        assert_eq!(recorded_targets(&tx_manager), vec![parent, child]);
        let samples: Vec<usize> = snapshotter
            .snapshot()
            .into_vec()
            .iter()
            .filter(|(key, _, _, _)| {
                key.kind() == MetricKind::Histogram
                    && key.key().name() == "base_challenger.game_finality_time_seconds"
            })
            .map(|(_, _, _, value)| match value {
                DebugValue::Histogram(samples) => samples.len(),
                other => panic!("unexpected metric value {other:?}"),
            })
            .collect();
        assert_eq!(samples, vec![1]);
        assert_eq!(verifier.game_info_read_count(child), 1);
        assert_eq!(verifier.game_info_read_count(parent), 0);
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn scan_records_finality_time_for_owned_unfinished_ancestor_whose_parent_lost() {
        // `owned_ancestor` is not game-over, so discovery queues no resolve for it, but its
        // parent resolved as `CHALLENGER_WINS`, so the walk from `owned_tip` resolves it.
        let other = Address::repeat_byte(0xDD);
        // The zero address is the root marker, so the owned games use nonzero addresses.
        let [parent, owned_ancestor, owned_tip] = [addr(8), addr(1), addr(2)];
        let mut parent_state =
            child_game(registry_addr(), game_state(other, Address::ZERO, 1, false));
        parent_state.status = base_proof_contracts::GameStatus::ChallengerWins;
        let mut ancestor_state = child_game(parent, game_state(other, claim_addr(), 0, false));
        ancestor_state.game_over = false;
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (parent, parent_state),
            (owned_ancestor, ancestor_state),
            (owned_tip, child_game(owned_ancestor, game_state(other, claim_addr(), 0, false))),
        ])));
        let (submitter, tx_manager) = resolving_submitter(&verifier, many_receipts(2));
        let mut mgr = manager_with_games(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            true,
            vec![game_created_at(1, 2_000_000_000), game_created_at(2, 2_000_000_000)],
        );
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        metrics::with_local_recorder(&recorder, || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("test runtime must build")
                .block_on(async {
                    scan_until_drained(&mut mgr, &*verifier, &submitter).await;
                });
        });

        assert_eq!(recorded_targets(&tx_manager), vec![owned_ancestor, owned_tip]);
        assert_eq!(finality_sample_count(&snapshotter), 2);
        assert_eq!(verifier.game_info_read_count(owned_ancestor), 1);
        assert_eq!(verifier.game_info_read_count(owned_tip), 1);
    }

    /// Runs one discovery scan of `games` with finality metrics on, under a local recorder, and
    /// returns the targets of the sent transactions and the number of finality samples.
    #[cfg(feature = "metrics")]
    fn scan_counting_finality_samples<T: TxManager>(
        verifier: &Arc<MockAggregateVerifier>,
        submitter: &ChallengeSubmitter<T>,
        tx_manager: &MockTxManager,
        games: Vec<base_proof_contracts::GameAtIndex>,
    ) -> (Vec<Address>, usize) {
        let mut mgr = manager_with_games(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            true,
            games,
        );
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        metrics::with_local_recorder(&recorder, || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("test runtime must build")
                .block_on(async {
                    scan_until_drained(&mut mgr, &**verifier, submitter).await;
                });
        });
        (recorded_targets(tx_manager), finality_sample_count(&snapshotter))
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn scan_does_not_resolve_owned_unfinished_ancestor_whose_simulated_resolve_stays_in_progress() {
        // `owned_ancestor` is not game-over and its parent stores `DEFENDER_WINS`. Its simulated
        // `resolve()` succeeds but returns `IN_PROGRESS`, as it does after clearing a nullified
        // proof, so it would not resolve.
        let other = Address::repeat_byte(0xDD);
        let [parent, owned_ancestor, owned_tip] = [addr(8), addr(1), addr(2)];
        let mut parent_state =
            child_game(registry_addr(), game_state(other, Address::ZERO, 1, false));
        parent_state.status = base_proof_contracts::GameStatus::DefenderWins;
        let mut ancestor_state = child_game(parent, game_state(other, claim_addr(), 0, false));
        ancestor_state.game_over = false;
        ancestor_state.resolve_status = base_proof_contracts::GameStatus::InProgress;
        let mut tip_state = child_game(owned_ancestor, game_state(other, claim_addr(), 0, false));
        tip_state.resolve_revert = Some(base_proof_contracts::parent_game_not_resolved_selector());
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (parent, parent_state),
            (owned_ancestor, ancestor_state),
            (owned_tip, tip_state),
        ])));
        let (submitter, tx_manager) = bond_submitter(many_receipts(2));

        let (sent, samples) = scan_counting_finality_samples(
            &verifier,
            &submitter,
            &tx_manager,
            vec![game_created_at(1, 2_000_000_000), game_created_at(2, 2_000_000_000)],
        );

        assert!(!sent.contains(&owned_ancestor), "{sent:?}");
        assert_eq!(samples, 0);
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn scan_records_no_finality_sample_for_owned_ancestor_whose_resolve_left_it_unresolved() {
        // The owned ancestor's resolve transaction succeeds without setting `resolvedAt`, as
        // `resolve()` does when it returns `IN_PROGRESS`.
        let other = Address::repeat_byte(0xDD);
        let [owned_ancestor, owned_tip] = [addr(1), addr(2)];
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (
                owned_ancestor,
                child_game(registry_addr(), game_state(other, claim_addr(), 0, false)),
            ),
            (owned_tip, child_game(owned_ancestor, game_state(other, claim_addr(), 0, false))),
        ])));
        let (submitter, tx_manager) = bond_submitter(many_receipts(1));

        let (sent, samples) = scan_counting_finality_samples(
            &verifier,
            &submitter,
            &tx_manager,
            vec![game_created_at(1, 2_000_000_000), game_created_at(2, 2_000_000_000)],
        );

        assert_eq!(sent, vec![owned_ancestor]);
        assert_eq!(samples, 0);
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn scan_records_no_finality_sample_for_owned_tip_whose_resolve_left_it_unresolved() {
        // A lone owned game with no queued descendant: its resolve transaction succeeds without
        // setting `resolvedAt`, as `resolve()` does when it returns `IN_PROGRESS`.
        let other = Address::repeat_byte(0xDD);
        let owned_tip = addr(1);
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([(
            owned_tip,
            child_game(registry_addr(), game_state(other, claim_addr(), 0, false)),
        )])));
        let (submitter, tx_manager) = bond_submitter(many_receipts(1));

        let (sent, samples) = scan_counting_finality_samples(
            &verifier,
            &submitter,
            &tx_manager,
            vec![game_created_at(1, 2_000_000_000)],
        );

        assert_eq!(sent, vec![owned_tip]);
        assert_eq!(samples, 0);
    }

    /// Returns the number of `game_finality_time_seconds` samples recorded.
    #[cfg(feature = "metrics")]
    fn finality_sample_count(snapshotter: &metrics_util::debugging::Snapshotter) -> usize {
        snapshotter
            .snapshot()
            .into_vec()
            .iter()
            .filter(|(key, _, _, _)| {
                key.kind() == MetricKind::Histogram
                    && key.key().name() == "base_challenger.game_finality_time_seconds"
            })
            .map(|(_, _, _, value)| match value {
                DebugValue::Histogram(samples) => samples.len(),
                other => panic!("unexpected metric value {other:?}"),
            })
            .sum()
    }

    #[tokio::test]
    async fn scan_falls_back_to_owned_resolve_when_parent_is_not_over() {
        let claim_addr = claim_addr();
        let other = Address::repeat_byte(0xDD);
        let parent = addr(7);
        let child = addr(0);
        // Also models a blacklisted or retired parent that never finishes.
        let mut parent_state = game_state(other, Address::ZERO, 0, false);
        parent_state.game_over = false;
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (parent, parent_state),
            (child, child_game(parent, game_state(other, claim_addr, 0, false))),
        ])));
        let (submitter, tx_manager) =
            bond_submitter(vec![Ok(MockTxManager::receipt_with_status(true, B256::ZERO))]);
        let mut mgr = manager(
            claim_addr,
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        assert_eq!(recorded_targets(&tx_manager), vec![child]);
    }

    #[tokio::test]
    async fn scan_stops_ancestor_walk_at_resolved_unowned_parent() {
        let claim_addr = claim_addr();
        let other = Address::repeat_byte(0xDD);
        let grandparent = addr(8);
        let parent = addr(7);
        let child = addr(0);
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (grandparent, game_state(other, Address::ZERO, 0, false)),
            (parent, child_game(grandparent, game_state(other, Address::ZERO, 1_000, false))),
            (child, child_game(parent, game_state(other, claim_addr, 0, false))),
        ])));
        let (submitter, tx_manager) =
            bond_submitter(vec![Ok(MockTxManager::receipt_with_status(true, B256::ZERO))]);
        let mut mgr = manager(
            claim_addr,
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        assert_eq!(recorded_targets(&tx_manager), vec![child]);
        assert_eq!(*verifier.parent_address_reads.lock().unwrap(), vec![child]);
    }

    #[tokio::test]
    async fn scan_reads_and_resolves_shared_unowned_ancestors_once() {
        let claim_addr = claim_addr();
        let other = Address::repeat_byte(0xDD);
        let grandparent = addr(8);
        let parent = addr(7);
        let first_child = addr(0);
        let second_child = addr(1);
        let unrelated = addr(2);
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (grandparent, game_state(other, Address::ZERO, 0, false)),
            (parent, child_game(grandparent, game_state(other, Address::ZERO, 0, false))),
            (first_child, child_game(parent, game_state(other, claim_addr, 0, false))),
            (second_child, child_game(parent, game_state(other, claim_addr, 0, false))),
            (unrelated, game_state(other, Address::ZERO, 0, false)),
        ])));
        let (submitter, tx_manager) = resolving_submitter(
            &verifier,
            (0..4).map(|_| Ok(MockTxManager::receipt_with_status(true, B256::ZERO))).collect(),
        );
        let mut mgr = manager_with_games(
            claim_addr,
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
            vec![
                game_created_at(0, 2_000_000_000),
                game_created_at(1, 2_000_000_000),
                game_created_at(2, 2_000_000_000),
            ],
        );

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        let targets = recorded_targets(&tx_manager);
        assert_eq!(targets.len(), 4);
        assert_eq!(targets[..2], [grandparent, parent]);
        assert!(targets[2..].contains(&first_child));
        assert!(targets[2..].contains(&second_child));
        let mut parent_reads = verifier.parent_address_reads.lock().unwrap().clone();
        parent_reads.sort();
        assert_eq!(parent_reads, vec![first_child, second_child, parent, grandparent]);
        // One `resolved_at` and one `gameOver` read per shared ancestor, and one `resolved_at`
        // read confirming its resolve before the descendants are sent.
        let resolution_reads = verifier.resolution_reads.lock().unwrap();
        for ancestor in [parent, grandparent] {
            assert_eq!(resolution_reads.iter().filter(|read| **read == ancestor).count(), 3);
        }
    }

    #[tokio::test]
    async fn scan_resolves_unowned_first_game_whose_parent_is_the_anchor_registry() {
        let claim_addr = claim_addr();
        let other = Address::repeat_byte(0xDD);
        let parent = addr(7);
        let child = addr(0);
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (parent, child_game(registry_addr(), game_state(other, Address::ZERO, 0, false))),
            (child, child_game(parent, game_state(other, claim_addr, 0, false))),
        ])));
        let (submitter, tx_manager) = resolving_submitter(
            &verifier,
            vec![
                Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
                Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
            ],
        );
        let mut mgr = manager(
            claim_addr,
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        assert_eq!(recorded_targets(&tx_manager), vec![parent, child]);
        assert!(!verifier.resolution_reads.lock().unwrap().contains(&registry_addr()));
        assert!(!verifier.parent_address_reads.lock().unwrap().contains(&registry_addr()));
    }

    #[tokio::test]
    async fn scan_failed_ancestor_read_blocks_only_its_chain() {
        let claim_addr = claim_addr();
        let other = Address::repeat_byte(0xDD);
        let unreadable_parent = addr(8);
        let parent = addr(7);
        let blocked_child = addr(0);
        let child = addr(1);
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (parent, child_game(registry_addr(), game_state(other, Address::ZERO, 0, false))),
            (blocked_child, child_game(unreadable_parent, game_state(other, claim_addr, 0, false))),
            (child, child_game(parent, game_state(other, claim_addr, 0, false))),
        ])));
        let (submitter, tx_manager) = resolving_submitter(
            &verifier,
            (0..3).map(|_| Ok(MockTxManager::receipt_with_status(true, B256::ZERO))).collect(),
        );
        let mut mgr = manager_with_games(
            claim_addr,
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
            vec![game_created_at(0, 2_000_000_000), game_created_at(1, 2_000_000_000)],
        );

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        assert_eq!(recorded_targets(&tx_manager), vec![parent, child]);
    }

    /// Builds `blocked_count` owned games below one stalled game, so each is a fallback
    /// candidate, and one owned game below `ready_ancestors` unowned game-over ancestors, so its
    /// chain queues `ready_ancestors + 1` ready resolves. Returns the verifier, a manager scanning
    /// those owned games, and the ready chain's ancestors, oldest first.
    fn ready_and_fallback_resolves(
        blocked_count: u64,
        ready_ancestors: u64,
    ) -> (Arc<MockAggregateVerifier>, BondManager<FixedClock>, Vec<Address>) {
        let other = Address::repeat_byte(0xDD);
        let stuck = addr(500);
        let ancestors: Vec<Address> = (0..ready_ancestors).map(|i| addr(1_000 + i)).collect();
        // `addr(0)` is the zero address, the root marker, so the stalled game's parent is the
        // registry: a zero parent would link it back to `addr(0)`.
        let mut stuck_state =
            child_game(registry_addr(), game_state(other, Address::ZERO, 0, false));
        stuck_state.game_over = false;
        let mut games = HashMap::from([(stuck, stuck_state)]);
        for index in 0..blocked_count {
            games.insert(addr(index), child_game(stuck, game_state(other, claim_addr(), 0, false)));
        }
        for (i, ancestor) in ancestors.iter().enumerate() {
            let parent = if i == 0 { registry_addr() } else { ancestors[i - 1] };
            games.insert(*ancestor, child_game(parent, game_state(other, Address::ZERO, 0, false)));
        }
        let ready_parent = ancestors.last().copied().unwrap_or_else(registry_addr);
        games.insert(
            addr(blocked_count),
            child_game(ready_parent, game_state(other, claim_addr(), 0, false)),
        );
        let mgr = manager_with_games(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
            (0..=blocked_count).map(|index| game_created_at(index, 2_000_000_000)).collect(),
        );
        (Arc::new(MockAggregateVerifier::new(games)), mgr, ancestors)
    }

    #[tokio::test]
    async fn scan_counts_fallback_resolves_against_the_resolve_cap() {
        let cap = AncestorResolver::MAX_RESOLVES_PER_SCAN as u64;
        let ready_ancestors = cap / 2;
        let (verifier, mut mgr, ancestors) = ready_and_fallback_resolves(cap + 4, ready_ancestors);
        let (submitter, tx_manager) =
            resolving_submitter(&verifier, many_receipts(4 * cap as usize));

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        // Ready resolves come first; fallbacks, oldest first, only fill the rest of the cap.
        let targets = recorded_targets(&tx_manager);
        let mut expected = ancestors;
        expected.push(addr(cap + 4));
        let fallback_slots = cap - (ready_ancestors + 1);
        expected.extend((0..fallback_slots).map(addr));
        assert_eq!(targets, expected);
        assert_eq!(verifier.resolve_simulations.lock().unwrap().len(), fallback_slots as usize);
    }

    #[tokio::test]
    async fn scan_keeps_one_fallback_slot_when_ready_resolves_fill_the_cap() {
        let cap = AncestorResolver::MAX_RESOLVES_PER_SCAN;
        let (verifier, mut mgr, ancestors) = ready_and_fallback_resolves(4, cap as u64 + 4);
        let (submitter, tx_manager) = resolving_submitter(&verifier, many_receipts(4 * cap));

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        let mut expected = ancestors[..cap - 1].to_vec();
        expected.push(addr(0));
        assert_eq!(recorded_targets(&tx_manager), expected);
        assert_eq!(*verifier.resolve_simulations.lock().unwrap(), vec![addr(0)]);
    }

    #[tokio::test]
    async fn scan_admits_a_fallback_every_scan_while_ready_resolves_saturate_the_cap() {
        let cap = AncestorResolver::MAX_RESOLVES_PER_SCAN;
        let scans = 3;
        let blocked = 4;
        let (verifier, mut mgr, ancestors) =
            ready_and_fallback_resolves(blocked, (scans * cap) as u64);
        let (submitter, tx_manager) =
            resolving_submitter(&verifier, many_receipts(2 * scans * cap));
        let blocked_games: HashSet<Address> = (0..blocked).map(addr).collect();

        let mut sent_before = 0;
        let mut ready_sent = Vec::new();
        for scan in 0..scans {
            let simulated_before = verifier.resolve_simulations.lock().unwrap().len();
            scan_until_drained(&mut mgr, &*verifier, &submitter).await;
            mgr.clock.monotonic += TEST_DISCOVERY_INTERVAL;

            let targets = recorded_targets(&tx_manager);
            let sent = &targets[sent_before..];
            sent_before = targets.len();
            let simulated =
                verifier.resolve_simulations.lock().unwrap()[simulated_before..].to_vec();
            assert!(sent.len() <= cap, "scan {scan}: {sent:?}");
            // The ready chain still has more than a cap's worth of games left, so ready
            // resolves fill every slot but the one kept for the fallback.
            assert_eq!(simulated.len(), 1, "scan {scan}: {simulated:?}");
            assert!(blocked_games.contains(&simulated[0]), "scan {scan}: {simulated:?}");
            assert_eq!(sent.len(), cap, "scan {scan}: {sent:?}");
            assert_eq!(sent[cap - 1], simulated[0], "scan {scan}: {sent:?}");
            ready_sent.extend_from_slice(&sent[..cap - 1]);
        }

        // Ready resolves stay oldest first across scans.
        assert_eq!(ready_sent, ancestors[..scans * (cap - 1)]);
    }

    #[tokio::test]
    async fn scan_reads_cached_resolved_parent_again_after_owned_resolve_fails() {
        let claim_addr = claim_addr();
        let other = Address::repeat_byte(0xDD);
        let parent = addr(7);
        let child = addr(0);
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (parent, child_game(registry_addr(), game_state(other, Address::ZERO, 1, false))),
            (child, child_game(parent, game_state(other, claim_addr, 0, false))),
        ])));
        let (submitter, tx_manager) = resolving_submitter(
            &verifier,
            vec![
                Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
                Ok(MockTxManager::receipt_with_status(false, B256::ZERO)),
                Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
                Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
            ],
        );
        let mut mgr = manager(
            claim_addr,
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;
        assert_eq!(recorded_targets(&tx_manager), vec![child]);

        // An L1 reorg undoes both resolutions.
        for game in [parent, child] {
            verifier.games.lock().unwrap().get_mut(&game).unwrap().resolved_at = 0;
        }
        mgr.clock.monotonic += TEST_DISCOVERY_INTERVAL;
        scan_until_drained(&mut mgr, &*verifier, &submitter).await;
        assert_eq!(recorded_targets(&tx_manager), vec![child, child]);

        mgr.clock.monotonic += TEST_DISCOVERY_INTERVAL;
        scan_until_drained(&mut mgr, &*verifier, &submitter).await;
        assert_eq!(recorded_targets(&tx_manager)[2..], [parent, child]);
    }

    #[tokio::test]
    async fn scan_reads_cached_resolved_parent_again_after_ttl() {
        let claim_addr = claim_addr();
        let other = Address::repeat_byte(0xDD);
        let parent = addr(7);
        let child = addr(0);
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (parent, child_game(registry_addr(), game_state(other, Address::ZERO, 1, false))),
            (child, child_game(parent, game_state(other, claim_addr, 0, false))),
        ])));
        let (submitter, tx_manager) = resolving_submitter(&verifier, many_receipts(4));
        let mut mgr = manager(
            claim_addr,
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;
        // An L1 reorg undoes both resolutions.
        for game in [parent, child] {
            verifier.games.lock().unwrap().get_mut(&game).unwrap().resolved_at = 0;
        }
        mgr.clock.monotonic += TEST_DISCOVERY_INTERVAL;
        scan_until_drained(&mut mgr, &*verifier, &submitter).await;
        // Within the TTL the cached resolution is trusted.
        assert_eq!(recorded_targets(&tx_manager), vec![child, child]);

        verifier.games.lock().unwrap().get_mut(&child).unwrap().resolved_at = 0;
        mgr.clock.monotonic += AncestorResolver::RESOLVED_GAME_TTL;
        scan_until_drained(&mut mgr, &*verifier, &submitter).await;
        assert_eq!(recorded_targets(&tx_manager)[2..], [parent, child]);
    }

    #[tokio::test]
    async fn scan_rotates_fallbacks_when_earlier_targets_keep_failing() {
        let other = Address::repeat_byte(0xDD);
        let count = AncestorResolver::MAX_RESOLVES_PER_SCAN as u64 + 4;
        let mut games = HashMap::new();
        for index in 0..count {
            let stalled = addr(500 + index);
            let mut stalled_state =
                child_game(registry_addr(), game_state(other, Address::ZERO, 0, false));
            stalled_state.game_over = false;
            games.insert(stalled, stalled_state);
            let mut owned_state = child_game(stalled, game_state(other, claim_addr(), 0, false));
            owned_state.resolve_revert =
                Some(base_proof_contracts::parent_game_not_resolved_selector());
            games.insert(addr(index), owned_state);
        }
        let verifier = Arc::new(MockAggregateVerifier::new(games));
        let (submitter, tx_manager) = bond_submitter(vec![]);
        let mut mgr = manager_with_games(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
            (0..count).map(|index| game_created_at(index, 2_000_000_000)).collect(),
        );

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;
        mgr.clock.monotonic += TEST_DISCOVERY_INTERVAL;
        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        // Every fallback is rejected by its simulation, so none is sent.
        assert!(recorded_targets(&tx_manager).is_empty());
        let simulations = verifier.resolve_simulations.lock().unwrap();
        assert_eq!(simulations.len(), 2 * AncestorResolver::MAX_RESOLVES_PER_SCAN);
        let attempted: HashSet<Address> = simulations.iter().copied().collect();
        assert_eq!(attempted, (0..count).map(addr).collect::<HashSet<_>>());
    }

    /// Models an unowned `A0` that never finishes (blacklisted or retired) with unowned `A1` and
    /// `A2` above it and an owned `addr(0)` on top. Returns the games `[A0, A1, A2]`.
    fn stalled_root_chain() -> (Arc<MockAggregateVerifier>, [Address; 3]) {
        let other = Address::repeat_byte(0xDD);
        let [a0, a1, a2] = [addr(7), addr(8), addr(9)];
        let mut a0_state = child_game(registry_addr(), game_state(other, Address::ZERO, 0, false));
        a0_state.game_over = false;
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (a0, a0_state),
            (a1, child_game(a0, game_state(other, Address::ZERO, 0, false))),
            (a2, child_game(a1, game_state(other, Address::ZERO, 0, false))),
            (addr(0), child_game(a2, game_state(other, claim_addr(), 0, false))),
        ])));
        (verifier, [a0, a1, a2])
    }

    #[tokio::test]
    async fn scan_resolves_unowned_game_below_stalled_ancestor_first() {
        let (verifier, [_, a1, _]) = stalled_root_chain();
        let (submitter, tx_manager) = resolving_submitter(&verifier, many_receipts(8));
        let mut mgr = manager(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        // The game directly below the stalled ancestor can resolve; the owned game cannot yet.
        assert_eq!(recorded_targets(&tx_manager), vec![a1]);

        verifier.games.lock().unwrap().get_mut(&a1).unwrap().resolved_at = 1;
        mgr.clock.monotonic += TEST_DISCOVERY_INTERVAL;
        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        assert_eq!(recorded_targets(&tx_manager)[1..], [addr(9), addr(0)]);
    }

    #[tokio::test]
    async fn scan_continues_past_stalled_ancestor_when_newer_ancestor_resolves_between_scans() {
        let (verifier, [_, a1, a2]) = stalled_root_chain();
        // `a2` is not over in the first scan either, but below the stalled `a0` only resolution
        // is read, so the fallback targets the game directly below `a0`.
        verifier.games.lock().unwrap().get_mut(&a2).unwrap().game_over = false;
        let (submitter, tx_manager) = resolving_submitter(&verifier, many_receipts(8));
        let mut mgr = manager(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;
        assert_eq!(recorded_targets(&tx_manager), vec![a1]);

        {
            let mut games = verifier.games.lock().unwrap();
            games.get_mut(&a1).unwrap().resolved_at = 1;
            games.get_mut(&a2).unwrap().game_over = true;
        }
        mgr.clock.monotonic += TEST_DISCOVERY_INTERVAL;
        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        assert_eq!(recorded_targets(&tx_manager)[1..], [a2, addr(0)]);
    }

    #[tokio::test]
    async fn scan_sends_one_fallback_for_many_owned_games_behind_one_stalled_ancestor() {
        let other = Address::repeat_byte(0xDD);
        let stalled = addr(500);
        let count = 2 * AncestorResolver::MAX_RESOLVES_PER_SCAN as u64;
        // The zero address is the root marker, so owned games start at a nonzero address.
        let owned = |index: u64| addr(1_000 + index);
        let mut stalled_state =
            child_game(registry_addr(), game_state(other, Address::ZERO, 0, false));
        stalled_state.game_over = false;
        let mut games = HashMap::from([(stalled, stalled_state)]);
        for index in 0..count {
            let parent = if index == 0 { stalled } else { owned(index - 1) };
            games.insert(
                owned(index),
                child_game(parent, game_state(other, claim_addr(), 0, false)),
            );
        }
        let verifier = Arc::new(MockAggregateVerifier::new(games));
        let (submitter, tx_manager) = bond_submitter(many_receipts(2 * count as usize));
        let mut mgr = manager_with_games(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
            (0..count)
                .map(|index| base_proof_contracts::GameAtIndex {
                    proxy: owned(index),
                    ..game_created_at(index, 2_000_000_000)
                })
                .collect(),
        );

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        assert_eq!(recorded_targets(&tx_manager), vec![owned(0)]);
    }

    #[tokio::test]
    async fn scan_sends_no_fallback_when_ancestor_reads_run_out() {
        // The walk to the root takes `2 * depth + 1` reads, leaving too few to check every
        // ancestor, so the state of the owned game's chain stays unknown for this scan.
        let depth = AncestorResolver::MAX_ANCESTOR_READS_PER_SCAN / 2 - 2;
        let (verifier, ancestors) = backlog(depth);
        let (submitter, tx_manager) = bond_submitter(many_receipts(2 * depth));
        let mut mgr = manager(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        let targets = recorded_targets(&tx_manager);
        assert!(!targets.is_empty() && targets.len() < depth, "{}", targets.len());
        assert_eq!(targets, ancestors[..targets.len()]);
    }

    /// Runs one discovery scan under a local recorder and returns the number of resolves sent and
    /// the `bond_evaluation_errors_total{error_type}` count.
    #[cfg(feature = "metrics")]
    fn scan_counting_ancestor_errors(
        verifier: &MockAggregateVerifier,
        receipts: usize,
        error_type: &str,
    ) -> (usize, u64) {
        let (submitter, tx_manager) = bond_submitter(many_receipts(receipts));
        let mut mgr = manager(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        metrics::with_local_recorder(&recorder, || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("test runtime must build")
                .block_on(async {
                    scan_until_drained(&mut mgr, verifier, &submitter).await;
                });
        });

        let errors = snapshotter
            .snapshot()
            .into_vec()
            .iter()
            .filter(|(key, _, _, _)| {
                key.kind() == MetricKind::Counter
                    && key.key().name() == "base_challenger.bond_evaluation_errors_total"
                    && key
                        .key()
                        .labels()
                        .any(|label| label.key() == "error_type" && label.value() == error_type)
            })
            .map(|(_, _, _, value)| match value {
                DebugValue::Counter(count) => *count,
                other => panic!("unexpected metric value {other:?}"),
            })
            .sum();
        (tx_manager.recorded_calls().len(), errors)
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn scan_counts_ancestor_read_failure_and_sends_no_resolve() {
        // The parent is unknown to the mock, so reading its resolution fails.
        let state =
            child_game(addr(7), game_state(Address::repeat_byte(0xDD), claim_addr(), 0, false));
        let verifier = verifier(state);

        let (sent, errors) = scan_counting_ancestor_errors(&verifier, 1, "ancestor_read");

        assert_eq!(sent, 0);
        assert_eq!(errors, 1);
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn scan_does_not_count_exhausted_ancestor_read_budget() {
        let depth = AncestorResolver::MAX_ANCESTOR_READS_PER_SCAN / 2 - 2;
        let (verifier, _) = backlog(depth);

        let (sent, errors) = scan_counting_ancestor_errors(&verifier, 2 * depth, "ancestor_read");

        assert!(sent > 0 && sent < depth, "{sent}");
        assert_eq!(errors, 0);
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn scan_counts_exhausted_ancestor_read_budget_once() {
        let depth = AncestorResolver::MAX_ANCESTOR_READS_PER_SCAN / 2 - 2;
        let (verifier, _) = backlog(depth);

        let (sent, exhausted) =
            scan_counting_ancestor_errors(&verifier, 2 * depth, "ancestor_budget");

        assert!(sent > 0 && sent < depth, "{sent}");
        assert_eq!(exhausted, 1);
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn scan_does_not_count_ancestor_read_budget_that_lasts() {
        let (verifier, _) = backlog(2);

        let (sent, exhausted) = scan_counting_ancestor_errors(&verifier, 3, "ancestor_budget");

        assert!(sent > 0, "{sent}");
        assert_eq!(exhausted, 0);
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn scan_counts_claimable_games_not_queued_ancestor_resolves() {
        let (verifier, ancestors) = backlog(2);
        let (submitter, tx_manager) = resolving_submitter(&verifier, many_receipts(3));
        let mut mgr = manager(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        metrics::with_local_recorder(&recorder, || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("test runtime must build")
                .block_on(async {
                    scan_until_drained(&mut mgr, &*verifier, &submitter).await;
                });
        });

        let mut expected = ancestors;
        expected.push(addr(0));
        assert_eq!(recorded_targets(&tx_manager), expected);
        let found = snapshotter.snapshot().into_vec().into_iter().find_map(|(key, _, _, value)| {
            (key.kind() == MetricKind::Counter
                && key.key().name() == "base_challenger.bond_discovery_games_found_total")
                .then_some(value)
        });
        assert_eq!(found, Some(DebugValue::Counter(1)));
    }

    #[cfg(feature = "metrics")]
    fn resolve_outcomes(snapshotter: &metrics_util::debugging::Snapshotter, status: &str) -> u64 {
        snapshotter
            .snapshot()
            .into_vec()
            .iter()
            .filter(|(key, _, _, _)| {
                key.kind() == MetricKind::Counter
                    && key.key().name() == "base_challenger.resolve_tx_outcome_total"
                    && key
                        .key()
                        .labels()
                        .any(|label| label.key() == "status" && label.value() == status)
            })
            .map(|(_, _, _, value)| match value {
                DebugValue::Counter(count) => *count,
                other => panic!("unexpected metric value {other:?}"),
            })
            .sum()
    }

    /// Runs one discovery scan under a local recorder, with every sent transaction mined as
    /// reverted, and returns the recorder's snapshotter and the targets of the sent transactions.
    #[cfg(feature = "metrics")]
    fn scan_counting_resolve_outcomes(
        verifier: &MockAggregateVerifier,
    ) -> (metrics_util::debugging::Snapshotter, Vec<Address>) {
        let (submitter, tx_manager) =
            bond_submitter(vec![Ok(MockTxManager::receipt_with_status(false, B256::ZERO))]);
        let mut mgr = manager(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        metrics::with_local_recorder(&recorder, || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("test runtime must build")
                .block_on(async {
                    scan_until_drained(&mut mgr, verifier, &submitter).await;
                });
        });
        (snapshotter, recorded_targets(&tx_manager))
    }

    /// An owned game directly below an unowned stalled ancestor, whose simulated `resolve()`
    /// reverts with `resolve_revert`.
    #[cfg(feature = "metrics")]
    fn owned_game_below_stalled_ancestor(resolve_revert: Option<[u8; 4]>) -> MockAggregateVerifier {
        let other = Address::repeat_byte(0xDD);
        let stalled = addr(500);
        let mut stalled_state = game_state(other, Address::ZERO, 0, false);
        stalled_state.game_over = false;
        let mut owned_state = child_game(stalled, game_state(other, claim_addr(), 0, false));
        owned_state.resolve_revert = resolve_revert;
        MockAggregateVerifier::new(HashMap::from([
            (stalled, stalled_state),
            (addr(0), owned_state),
        ]))
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn scan_counts_rejected_fallback_resolve_apart_from_resolve_errors() {
        let verifier = owned_game_below_stalled_ancestor(Some(
            base_proof_contracts::parent_game_not_resolved_selector(),
        ));

        let (snapshotter, sent) = scan_counting_resolve_outcomes(&verifier);

        assert_eq!(*verifier.resolve_simulations.lock().unwrap(), vec![addr(0)]);
        assert!(sent.is_empty(), "a rejected fallback is not sent: {sent:?}");
        assert_eq!(resolve_outcomes(&snapshotter, "fallback_rejected"), 1);
        assert_eq!(resolve_outcomes(&snapshotter, "error"), 0);
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn scan_rejects_fallback_whose_simulated_resolve_stays_in_progress() {
        let mut verifier = owned_game_below_stalled_ancestor(None);
        verifier.games.get_mut().unwrap().get_mut(&addr(0)).unwrap().resolve_status =
            base_proof_contracts::GameStatus::InProgress;

        let (snapshotter, sent) = scan_counting_resolve_outcomes(&verifier);

        assert!(sent.is_empty(), "a fallback that would not resolve is not sent: {sent:?}");
        assert_eq!(resolve_outcomes(&snapshotter, "fallback_rejected"), 1);
        assert_eq!(resolve_outcomes(&snapshotter, "error"), 0);
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn scan_counts_failed_send_of_accepted_fallback_as_error() {
        let verifier = owned_game_below_stalled_ancestor(None);

        let (snapshotter, sent) = scan_counting_resolve_outcomes(&verifier);

        assert_eq!(sent, vec![addr(0)]);
        assert_eq!(resolve_outcomes(&snapshotter, "error"), 1);
        assert_eq!(resolve_outcomes(&snapshotter, "fallback_rejected"), 0);
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn scan_counts_fallback_simulation_failing_for_another_reason_as_error() {
        let verifier =
            owned_game_below_stalled_ancestor(Some(base_proof_contracts::invalid_proof_selector()));

        let (snapshotter, sent) = scan_counting_resolve_outcomes(&verifier);

        assert!(sent.is_empty(), "a fallback whose simulation fails is not sent: {sent:?}");
        assert_eq!(resolve_outcomes(&snapshotter, "error"), 1);
        assert_eq!(resolve_outcomes(&snapshotter, "fallback_rejected"), 0);
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn scan_counts_fallback_whose_target_already_resolved_as_already_resolved() {
        // Another actor resolved the fallback target first, so `resolve()` reverts with
        // `ClaimAlreadyResolved()`, whose selector is `0xf1a94581`.
        let verifier = owned_game_below_stalled_ancestor(Some([0xf1, 0xa9, 0x45, 0x81]));

        let (snapshotter, sent) = scan_counting_resolve_outcomes(&verifier);

        assert!(sent.is_empty(), "a fallback whose target already resolved is not sent: {sent:?}");
        assert_eq!(resolve_outcomes(&snapshotter, "already_resolved"), 1);
        assert_eq!(resolve_outcomes(&snapshotter, "error"), 0);
        assert_eq!(resolve_outcomes(&snapshotter, "fallback_rejected"), 0);
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn scan_counts_descendant_of_failed_ancestor_resolve_as_deferred() {
        let other = Address::repeat_byte(0xDD);
        let parent = addr(7);
        let verifier = MockAggregateVerifier::new(HashMap::from([
            (parent, game_state(other, Address::ZERO, 0, false)),
            (addr(0), child_game(parent, game_state(other, claim_addr(), 0, false))),
        ]));

        let (snapshotter, sent) = scan_counting_resolve_outcomes(&verifier);

        assert_eq!(sent, vec![parent]);
        assert_eq!(resolve_outcomes(&snapshotter, "deferred"), 1);
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn scan_counts_failed_resolve_of_ready_game_as_error() {
        let other = Address::repeat_byte(0xDD);
        let parent = addr(7);
        let verifier = MockAggregateVerifier::new(HashMap::from([
            (parent, child_game(registry_addr(), game_state(other, Address::ZERO, 1, false))),
            (addr(0), child_game(parent, game_state(other, claim_addr(), 0, false))),
        ]));

        let (snapshotter, _) = scan_counting_resolve_outcomes(&verifier);

        assert_eq!(resolve_outcomes(&snapshotter, "error"), 1);
        assert_eq!(resolve_outcomes(&snapshotter, "fallback_rejected"), 0);
    }

    #[tokio::test]
    async fn scan_sends_fallback_for_long_chain_with_cached_links_and_stalled_oldest_ancestor() {
        let depth = 100;
        let (verifier, ancestors) = backlog(depth);
        verifier.games.lock().unwrap().get_mut(&ancestors[0]).unwrap().game_over = false;
        let (submitter, tx_manager) = resolving_submitter(
            &verifier,
            many_receipts(4 * AncestorResolver::MAX_RESOLVES_PER_SCAN),
        );
        let mut mgr = manager(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );
        mgr.ancestors.record_parent_link(addr(0), ancestors[depth - 1]);
        mgr.ancestors.record_parent_link(ancestors[0], registry_addr());
        for pair in ancestors.windows(2) {
            mgr.ancestors.record_parent_link(pair[1], pair[0]);
        }

        let before = ancestor_read_count(&verifier);
        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        assert!(
            ancestor_read_count(&verifier) - before
                <= AncestorResolver::MAX_ANCESTOR_READS_PER_SCAN
        );
        // The game directly below the stalled ancestor is the only one that can resolve.
        assert_eq!(recorded_targets(&tx_manager), vec![ancestors[1]]);

        verifier.games.lock().unwrap().get_mut(&ancestors[1]).unwrap().resolved_at = 1;
        mgr.clock.monotonic += TEST_DISCOVERY_INTERVAL;
        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        assert_eq!(
            recorded_targets(&tx_manager)[1..],
            ancestors[2..2 + AncestorResolver::MAX_RESOLVES_PER_SCAN]
        );
    }

    #[tokio::test]
    async fn scan_resolves_owned_game_when_direct_parent_resolves_beyond_the_walk_read_cap() {
        // `addr(0)` sits on a cached chain longer than one capped walk can read, whose oldest
        // game is not over. `addr(1)` follows, so the first walk is capped.
        let depth = 100;
        let (verifier, ancestors) = backlog(depth);
        let other = Address::repeat_byte(0xDD);
        {
            let mut games = verifier.games.lock().unwrap();
            games.get_mut(&ancestors[0]).unwrap().game_over = false;
            games.insert(
                addr(1),
                child_game(registry_addr(), game_state(other, claim_addr(), 0, false)),
            );
        }
        let (submitter, tx_manager) = bond_submitter(many_receipts(100));
        let mut mgr = manager_with_games(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
            vec![game_created_at(0, 2_000_000_000), game_created_at(1, 2_000_000_000)],
        );
        mgr.ancestors.record_parent_link(addr(0), ancestors[depth - 1]);
        mgr.ancestors.record_parent_link(ancestors[0], registry_addr());
        for pair in ancestors.windows(2) {
            mgr.ancestors.record_parent_link(pair[1], pair[0]);
        }

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;
        assert_eq!(recorded_targets(&tx_manager), vec![addr(1), ancestors[1]]);

        // The direct parent resolves on its own, beyond the reads one walk may spend.
        verifier.games.lock().unwrap().get_mut(&ancestors[depth - 1]).unwrap().resolved_at = 1;
        mgr.clock.monotonic += TEST_DISCOVERY_INTERVAL;
        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        assert!(recorded_targets(&tx_manager)[2..].contains(&addr(0)));
    }

    #[tokio::test]
    async fn scan_resolves_owned_game_whose_resolved_direct_parent_has_an_unreadable_ancestor() {
        // The owned game's link to its resolved parent is cached. The parent's own link is not,
        // and it leads to a game whose resolution cannot be read.
        let other = Address::repeat_byte(0xDD);
        let parent = addr(7);
        let unreadable = addr(8);
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (parent, child_game(unreadable, game_state(other, Address::ZERO, 1, false))),
            (addr(0), child_game(parent, game_state(other, claim_addr(), 0, false))),
        ])));
        let (submitter, tx_manager) = bond_submitter(many_receipts(1));
        let mut mgr = manager(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );
        mgr.ancestors.record_parent_link(addr(0), parent);

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        assert_eq!(recorded_targets(&tx_manager), vec![addr(0)]);
    }

    #[tokio::test]
    async fn scan_reads_direct_parent_recorded_but_not_read_by_an_earlier_capped_walk() {
        // `addr(0)` sits on a cached chain longer than one capped walk can read, whose oldest
        // game is not over. `addr(1)`'s direct parent is a resolved ancestor in the middle of that
        // chain, which the first walk records as stalled without reading it.
        let depth = 100;
        let (verifier, ancestors) = backlog(depth);
        let parent = ancestors[depth / 2];
        let other = Address::repeat_byte(0xDD);
        {
            let mut games = verifier.games.lock().unwrap();
            games.get_mut(&ancestors[0]).unwrap().game_over = false;
            games.get_mut(&parent).unwrap().resolved_at = 1;
            games.insert(addr(1), child_game(parent, game_state(other, claim_addr(), 0, false)));
        }
        let (submitter, tx_manager) = bond_submitter(many_receipts(100));
        let mut mgr = manager_with_games(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
            vec![game_created_at(0, 2_000_000_000), game_created_at(1, 2_000_000_000)],
        );
        mgr.ancestors.record_parent_link(addr(0), ancestors[depth - 1]);
        mgr.ancestors.record_parent_link(addr(1), parent);
        mgr.ancestors.record_parent_link(ancestors[0], registry_addr());
        for pair in ancestors.windows(2) {
            mgr.ancestors.record_parent_link(pair[1], pair[0]);
        }

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        let targets = recorded_targets(&tx_manager);
        assert!(targets.contains(&addr(1)), "{targets:?}");
        // Only the second walk reads the parent's resolution.
        let parent_reads = verifier
            .resolution_reads
            .lock()
            .unwrap()
            .iter()
            .filter(|read| **read == parent)
            .count();
        assert_eq!(parent_reads, 1);
    }

    #[tokio::test]
    async fn scan_spends_few_reads_on_later_owned_games_of_one_stalled_chain() {
        // Five owned games sit on one long cached chain whose oldest game is not over: `addr(0)`
        // on its newest ancestor and `addr(1)..=addr(4)` on the ancestors below it, which the
        // first capped walk records without reading. A ready chain needing uncached reads follows.
        let depth = 100;
        let owned_count = 5;
        let (verifier, ancestors) = backlog(depth);
        let ready_parent = addr(7);
        let ready_tip = addr(owned_count);
        let other = Address::repeat_byte(0xDD);
        {
            let mut games = verifier.games.lock().unwrap();
            games.get_mut(&ancestors[0]).unwrap().game_over = false;
            for index in 1..owned_count {
                games.insert(
                    addr(index),
                    child_game(
                        ancestors[depth - 1 - index as usize],
                        game_state(other, claim_addr(), 0, false),
                    ),
                );
            }
            games.insert(
                ready_parent,
                child_game(registry_addr(), game_state(other, Address::ZERO, 0, false)),
            );
            games.insert(
                ready_tip,
                child_game(ready_parent, game_state(other, claim_addr(), 0, false)),
            );
        }
        let (submitter, tx_manager) = resolving_submitter(&verifier, many_receipts(100));
        let mut mgr = manager_with_games(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
            (0..=owned_count).map(|index| game_created_at(index, 2_000_000_000)).collect(),
        );
        mgr.ancestors.record_parent_link(addr(0), ancestors[depth - 1]);
        for index in 1..owned_count {
            mgr.ancestors.record_parent_link(addr(index), ancestors[depth - 1 - index as usize]);
        }
        mgr.ancestors.record_parent_link(ancestors[0], registry_addr());
        for pair in ancestors.windows(2) {
            mgr.ancestors.record_parent_link(pair[1], pair[0]);
        }

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        let targets = recorded_targets(&tx_manager);
        assert!(targets.contains(&ready_tip), "{targets:?}");
        let chain: HashSet<Address> = ancestors.iter().copied().collect();
        let chain_reads = verifier
            .parent_address_reads
            .lock()
            .unwrap()
            .iter()
            .chain(verifier.resolution_reads.lock().unwrap().iter())
            .filter(|read| chain.contains(*read))
            .count();
        // The first walk spends at most its cap; each later owned game stops at an ancestor the
        // first walk visited after reading that ancestor's resolution once.
        assert!(
            chain_reads <= AncestorResolver::MAX_READS_PER_WALK + (owned_count as usize - 1),
            "chain read {chain_reads} times"
        );
    }

    #[tokio::test]
    async fn scan_delays_later_chain_behind_spaced_owned_games_only_while_links_are_learned() {
        // `addr(0)` tops one long uncached chain whose oldest game is not over, and is walked
        // first. Owned games `addr(1)..=addr(3)` hang off that chain as side branches, each more
        // than a walk's cap of ancestors below the previous one, so every walk learns a fresh
        // segment of links. A ready chain needing uncached reads follows them in factory order.
        // This covers only the cost of learning links; owned games on the chain itself are
        // covered by `scan_resolves_later_chain_behind_owned_games_on_one_cached_stalled_chain`.
        let spacing = AncestorResolver::MAX_READS_PER_WALK + 8;
        let owned_count = 4u64;
        let depth = spacing * owned_count as usize + 1;
        let (verifier, ancestors) = backlog(depth);
        let ready_parent = addr(7);
        let ready_tip = addr(owned_count);
        let other = Address::repeat_byte(0xDD);
        {
            let mut games = verifier.games.lock().unwrap();
            games.get_mut(&ancestors[0]).unwrap().game_over = false;
            for index in 1..owned_count {
                games.insert(
                    addr(index),
                    child_game(
                        ancestors[depth - 1 - spacing * index as usize],
                        game_state(other, claim_addr(), 0, false),
                    ),
                );
            }
            games.insert(
                ready_parent,
                child_game(registry_addr(), game_state(other, Address::ZERO, 0, false)),
            );
            games.insert(
                ready_tip,
                child_game(ready_parent, game_state(other, claim_addr(), 0, false)),
            );
        }
        let (submitter, tx_manager) = resolving_submitter(&verifier, many_receipts(100));
        let mut mgr = manager_with_games(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
            (0..=owned_count).map(|index| game_created_at(index, 2_000_000_000)).collect(),
        );

        let unowned: HashSet<Address> =
            ancestors.iter().copied().chain(std::iter::once(ready_parent)).collect();
        let chain_reads = |verifier: &MockAggregateVerifier| {
            verifier
                .parent_address_reads
                .lock()
                .unwrap()
                .iter()
                .chain(verifier.resolution_reads.lock().unwrap().iter())
                .filter(|read| unowned.contains(*read))
                .count()
        };

        // While the long chain's parent links are uncached, its walks can spend the whole budget
        // before the ready chain's walk. Links stay cached, so once they are learned the long
        // chain costs few reads and the ready chain resolves: within one scan per half budget
        // of uncached links.
        let bound = depth.div_ceil(AncestorResolver::MAX_ANCESTOR_READS_PER_SCAN / 2);
        let mut scans = 0;
        while !recorded_targets(&tx_manager).contains(&ready_tip) {
            assert!(scans < bound, "ready chain waited {scans} scans");
            let before = chain_reads(&verifier);
            scan_until_drained(&mut mgr, &*verifier, &submitter).await;
            let reads = chain_reads(&verifier) - before;
            assert!(
                reads <= AncestorResolver::MAX_ANCESTOR_READS_PER_SCAN,
                "scan {scans} made {reads} ancestor reads"
            );
            mgr.clock.monotonic += TEST_DISCOVERY_INTERVAL;
            scans += 1;
        }
    }

    #[tokio::test]
    async fn scan_resolves_later_chain_behind_owned_games_on_one_cached_stalled_chain() {
        // One linear chain whose oldest game is not over carries four owned games, each
        // `spacing` unowned ancestors newer than the previous one, oldest owned game first in
        // factory order. Every link is cached. A ready chain needing uncached reads follows.
        let spacing = AncestorResolver::MAX_READS_PER_WALK + 8;
        let owned_count = 4u64;
        let other = Address::repeat_byte(0xDD);
        let owned = |index: u64| addr(2_000 + index);
        let stalled = addr(1_000);
        let mut stalled_state =
            child_game(registry_addr(), game_state(other, Address::ZERO, 0, false));
        stalled_state.game_over = false;
        let mut games = HashMap::from([(stalled, stalled_state)]);
        let mut links = vec![(stalled, registry_addr())];
        let mut unowned = HashSet::from([stalled]);
        let mut previous = stalled;
        for index in 0..owned_count {
            for offset in 0..spacing {
                let game = addr(1_001 + index * spacing as u64 + offset as u64);
                games
                    .insert(game, child_game(previous, game_state(other, Address::ZERO, 0, false)));
                links.push((game, previous));
                unowned.insert(game);
                previous = game;
            }
            games.insert(
                owned(index),
                child_game(previous, game_state(other, claim_addr(), 0, false)),
            );
            links.push((owned(index), previous));
            previous = owned(index);
        }
        let ready_parent = addr(3_000);
        let ready_tip = addr(3_001);
        games.insert(
            ready_parent,
            child_game(registry_addr(), game_state(other, Address::ZERO, 0, false)),
        );
        games
            .insert(ready_tip, child_game(ready_parent, game_state(other, claim_addr(), 0, false)));
        let verifier = Arc::new(MockAggregateVerifier::new(games));
        let (submitter, tx_manager) = resolving_submitter(&verifier, many_receipts(100));
        let mut mgr = manager_with_games(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
            (0..owned_count)
                .map(|index| base_proof_contracts::GameAtIndex {
                    proxy: owned(index),
                    ..game_created_at(index, 2_000_000_000)
                })
                .chain(std::iter::once(base_proof_contracts::GameAtIndex {
                    proxy: ready_tip,
                    ..game_created_at(owned_count, 2_000_000_000)
                }))
                .collect(),
        );
        for (game, parent) in links {
            mgr.ancestors.record_parent_link(game, parent);
        }

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        let targets = recorded_targets(&tx_manager);
        assert!(targets.contains(&ready_tip), "{targets:?}");
        let chain_reads = verifier
            .parent_address_reads
            .lock()
            .unwrap()
            .iter()
            .chain(verifier.resolution_reads.lock().unwrap().iter())
            .filter(|read| unowned.contains(*read))
            .count();
        // Past the stalled game the walks share one allowance of `MAX_READS_PER_WALK` reads.
        // On top of it: the stalled game's `resolvedAt` and that of the game directly below
        // it, which find the stall, and each owned game's direct parent.
        assert!(
            chain_reads <= AncestorResolver::MAX_READS_PER_WALK + 2 + owned_count as usize,
            "chain read {chain_reads} times"
        );
    }

    #[tokio::test]
    async fn scan_bounds_direct_parent_reads_of_owned_games_on_one_cached_stalled_chain() {
        // One linear chain whose oldest game is not over carries 200 owned games, each with its
        // own unowned direct parent, oldest owned game first in factory order. Every link is
        // cached. A ready chain follows whose tip's link is uncached.
        let owned_count = 200u64;
        let other = Address::repeat_byte(0xDD);
        let stalled = addr(1_000);
        let parent_of = |index: u64| addr(1_001 + 2 * index);
        let owned = |index: u64| addr(1_002 + 2 * index);
        let mut stalled_state =
            child_game(registry_addr(), game_state(other, Address::ZERO, 0, false));
        stalled_state.game_over = false;
        let mut games = HashMap::from([(stalled, stalled_state)]);
        let mut links = vec![(stalled, registry_addr())];
        let mut unowned = HashSet::from([stalled]);
        let mut previous = stalled;
        for index in 0..owned_count {
            games.insert(
                parent_of(index),
                child_game(previous, game_state(other, Address::ZERO, 0, false)),
            );
            games.insert(
                owned(index),
                child_game(parent_of(index), game_state(other, claim_addr(), 0, false)),
            );
            links.push((parent_of(index), previous));
            links.push((owned(index), parent_of(index)));
            unowned.insert(parent_of(index));
            previous = owned(index);
        }
        let ready_parent = addr(5_000);
        let ready_tip = addr(5_001);
        games.insert(
            ready_parent,
            child_game(registry_addr(), game_state(other, Address::ZERO, 1, false)),
        );
        games
            .insert(ready_tip, child_game(ready_parent, game_state(other, claim_addr(), 0, false)));
        unowned.insert(ready_parent);
        let verifier = Arc::new(MockAggregateVerifier::new(games));
        let (submitter, tx_manager) = bond_submitter(many_receipts(100));
        let mut mgr = manager_with_games(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
            (0..owned_count)
                .map(|index| base_proof_contracts::GameAtIndex {
                    proxy: owned(index),
                    ..game_created_at(index, 2_000_000_000)
                })
                .chain(std::iter::once(base_proof_contracts::GameAtIndex {
                    proxy: ready_tip,
                    ..game_created_at(owned_count, 2_000_000_000)
                }))
                .collect(),
        );
        for (game, parent) in links {
            mgr.ancestors.record_parent_link(game, parent);
        }
        // Every parent-link read and every resolution read of an unowned game; the owned games'
        // own reads come from bond evaluation.
        let ancestor_reads = |verifier: &MockAggregateVerifier| {
            verifier.parent_address_reads.lock().unwrap().len()
                + verifier
                    .resolution_reads
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|read| unowned.contains(*read))
                    .count()
        };

        let scans = owned_count.div_ceil(AncestorResolver::MAX_READS_PER_WALK as u64) + 1;
        let mut reads_per_scan = Vec::new();
        for scan in 0..scans {
            let before = ancestor_reads(&verifier);
            scan_until_drained(&mut mgr, &*verifier, &submitter).await;
            reads_per_scan.push(ancestor_reads(&verifier) - before);
            if scan == 0 {
                let targets = recorded_targets(&tx_manager);
                assert!(targets.contains(&ready_tip), "{targets:?}");
            }
            mgr.clock.monotonic += TEST_DISCOVERY_INTERVAL;
        }

        assert!(
            reads_per_scan
                .iter()
                .all(|reads| *reads <= AncestorResolver::MAX_ANCESTOR_READS_PER_SCAN),
            "ancestor reads per scan: {reads_per_scan:?}"
        );
        let reads = verifier.resolution_reads.lock().unwrap().clone();
        let unread: Vec<u64> =
            (0..owned_count).filter(|index| !reads.contains(&parent_of(*index))).collect();
        assert!(unread.is_empty(), "direct parents never read: {unread:?}");
    }

    #[tokio::test]
    async fn scan_charges_direct_parent_reads_to_a_stall_window_left_by_a_capped_walk() {
        // One linear chain whose oldest game is not over carries `stretch` unowned ancestors
        // newer than the stall, more than one walk can read, and then 200 owned games, each with
        // its own unowned direct parent, oldest owned game first in factory order. Every link is
        // cached. A ready chain follows whose tip's link is uncached.
        let stretch = AncestorResolver::MAX_READS_PER_WALK as u64 + 8;
        let owned_count = 200u64;
        let other = Address::repeat_byte(0xDD);
        let stalled = addr(1_000);
        let stretch_game = |offset: u64| addr(1_001 + offset);
        let parent_of = |index: u64| addr(2_000 + 2 * index);
        let owned = |index: u64| addr(2_001 + 2 * index);
        let mut stalled_state =
            child_game(registry_addr(), game_state(other, Address::ZERO, 0, false));
        stalled_state.game_over = false;
        let mut games = HashMap::from([(stalled, stalled_state)]);
        let mut links = vec![(stalled, registry_addr())];
        let mut unowned = HashSet::from([stalled]);
        let mut previous = stalled;
        for offset in 0..stretch {
            let game = stretch_game(offset);
            games.insert(game, child_game(previous, game_state(other, Address::ZERO, 0, false)));
            links.push((game, previous));
            unowned.insert(game);
            previous = game;
        }
        for index in 0..owned_count {
            games.insert(
                parent_of(index),
                child_game(previous, game_state(other, Address::ZERO, 0, false)),
            );
            games.insert(
                owned(index),
                child_game(parent_of(index), game_state(other, claim_addr(), 0, false)),
            );
            links.push((parent_of(index), previous));
            links.push((owned(index), parent_of(index)));
            unowned.insert(parent_of(index));
            previous = owned(index);
        }
        let ready_parent = addr(5_000);
        let ready_tip = addr(5_001);
        games.insert(
            ready_parent,
            child_game(registry_addr(), game_state(other, Address::ZERO, 1, false)),
        );
        games
            .insert(ready_tip, child_game(ready_parent, game_state(other, claim_addr(), 0, false)));
        unowned.insert(ready_parent);
        let verifier = Arc::new(MockAggregateVerifier::new(games));
        let (submitter, tx_manager) = bond_submitter(many_receipts(100));
        let mut mgr = manager_with_games(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
            (0..owned_count)
                .map(|index| base_proof_contracts::GameAtIndex {
                    proxy: owned(index),
                    ..game_created_at(index, 2_000_000_000)
                })
                .chain(std::iter::once(base_proof_contracts::GameAtIndex {
                    proxy: ready_tip,
                    ..game_created_at(owned_count, 2_000_000_000)
                }))
                .collect(),
        );
        for (game, parent) in links {
            mgr.ancestors.record_parent_link(game, parent);
        }
        // Every parent-link read and every resolution read of an unowned game; the owned games'
        // own reads come from bond evaluation.
        let ancestor_reads = |verifier: &MockAggregateVerifier| {
            verifier.parent_address_reads.lock().unwrap().len()
                + verifier
                    .resolution_reads
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|read| unowned.contains(*read))
                    .count()
        };

        // The stall's window numbers the stretch past the game directly below the stall, then
        // the direct parents of every owned game but the first, which is read outside it. Each
        // scan the window reads at least `MAX_READS_PER_WALK - 4` of them, because the walk that
        // reaches it first spends at most four reads finding the stall: the first owned game's
        // direct parent, the stalled game's `resolvedAt` and `gameOver`, and the `resolvedAt` of
        // the game directly below it.
        let positions = stretch - 1 + owned_count - 1;
        let scans = positions.div_ceil(AncestorResolver::MAX_READS_PER_WALK as u64 - 4);
        let mut reads_per_scan = Vec::new();
        for scan in 0..scans {
            let before = ancestor_reads(&verifier);
            scan_until_drained(&mut mgr, &*verifier, &submitter).await;
            reads_per_scan.push(ancestor_reads(&verifier) - before);
            if scan == 0 {
                let targets = recorded_targets(&tx_manager);
                assert!(targets.contains(&ready_tip), "{targets:?}");
            }
            mgr.clock.monotonic += TEST_DISCOVERY_INTERVAL;
        }

        assert!(
            reads_per_scan
                .iter()
                .all(|reads| *reads <= AncestorResolver::MAX_ANCESTOR_READS_PER_SCAN),
            "ancestor reads per scan: {reads_per_scan:?}"
        );
        let reads = verifier.resolution_reads.lock().unwrap().clone();
        let unread: Vec<u64> =
            (0..owned_count).filter(|index| !reads.contains(&parent_of(*index))).collect();
        assert!(
            unread.is_empty(),
            "direct parents never read: {unread:?}; reads per scan: {reads_per_scan:?}"
        );
    }

    #[tokio::test]
    async fn scan_reads_every_ancestor_past_a_stall_across_scans() {
        // A long cached chain whose oldest game is not over and whose owned tip's direct parent
        // is unresolved and game-over. An ancestor beyond the first `MAX_READS_PER_WALK`
        // ancestors past the stall resolves on its own.
        let depth = 200;
        let (verifier, ancestors) = backlog(depth);
        let resolved = depth * 3 / 4;
        {
            let mut games = verifier.games.lock().unwrap();
            games.get_mut(&ancestors[0]).unwrap().game_over = false;
            games.get_mut(&ancestors[resolved]).unwrap().resolved_at = 1;
        }
        let (submitter, tx_manager) = bond_submitter(many_receipts(100));
        let mut mgr = manager(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );
        mgr.ancestors.record_parent_link(addr(0), ancestors[depth - 1]);
        mgr.ancestors.record_parent_link(ancestors[0], registry_addr());
        for pair in ancestors.windows(2) {
            mgr.ancestors.record_parent_link(pair[1], pair[0]);
        }

        let segment_len = depth - 1;
        let bound = segment_len.div_ceil(AncestorResolver::MAX_READS_PER_WALK) + 1;
        let mut scans = 0;
        while !recorded_targets(&tx_manager).contains(&ancestors[resolved + 1]) {
            assert!(scans < bound, "game below the resolved ancestor waited {scans} scans");
            let before = ancestor_read_count(&verifier);
            scan_until_drained(&mut mgr, &*verifier, &submitter).await;
            let reads = ancestor_read_count(&verifier) - before;
            assert!(
                reads <= AncestorResolver::MAX_ANCESTOR_READS_PER_SCAN,
                "scan {scans} made {reads} ancestor reads"
            );
            mgr.clock.monotonic += TEST_DISCOVERY_INTERVAL;
            scans += 1;
        }
    }

    #[tokio::test]
    async fn scan_reserves_ancestor_reads_for_later_chains() {
        // `addr(0)` tops a long unowned chain whose oldest game is not over; `addr(1)` tops a
        // short ready chain that needs uncached reads.
        let depth = 100;
        let (verifier, ancestors) = backlog(depth);
        let ready_parent = addr(7);
        let ready_tip = addr(1);
        {
            let other = Address::repeat_byte(0xDD);
            let mut games = verifier.games.lock().unwrap();
            games.get_mut(&ancestors[0]).unwrap().game_over = false;
            games.insert(
                ready_parent,
                child_game(registry_addr(), game_state(other, Address::ZERO, 0, false)),
            );
            games.insert(
                ready_tip,
                child_game(ready_parent, game_state(other, claim_addr(), 0, false)),
            );
        }
        let (submitter, tx_manager) = resolving_submitter(&verifier, many_receipts(100));
        let mut mgr = manager_with_games(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
            vec![game_created_at(0, 2_000_000_000), game_created_at(1, 2_000_000_000)],
        );

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;
        assert_eq!(recorded_targets(&tx_manager), vec![ready_parent, ready_tip]);

        // The long chain keeps advancing across scans until its fallback is sent.
        let mut scans = 1;
        while !recorded_targets(&tx_manager).contains(&ancestors[1]) {
            assert!(scans < 20, "long chain made no progress");
            let before = ancestor_read_count(&verifier);
            mgr.clock.monotonic += TEST_DISCOVERY_INTERVAL;
            scan_until_drained(&mut mgr, &*verifier, &submitter).await;
            assert!(
                ancestor_read_count(&verifier) - before
                    <= AncestorResolver::MAX_ANCESTOR_READS_PER_SCAN + 2
            );
            scans += 1;
        }
    }

    /// Builds an unowned ancestor chain of `depth` games below an owned tip at `addr(0)`.
    ///
    /// `ancestors[0]` is the oldest game (its parent is the `AnchorStateRegistry`) and the last
    /// entry is the tip's parent.
    fn backlog(depth: usize) -> (Arc<MockAggregateVerifier>, Vec<Address>) {
        let claim_addr = claim_addr();
        let other = Address::repeat_byte(0xDD);
        let ancestors: Vec<Address> = (0..depth).map(|i| addr(1_000 + i as u64)).collect();
        let mut games = HashMap::new();
        for (i, ancestor) in ancestors.iter().enumerate() {
            let parent = if i == 0 { registry_addr() } else { ancestors[i - 1] };
            games.insert(*ancestor, child_game(parent, game_state(other, Address::ZERO, 0, false)));
        }
        games.insert(
            addr(0),
            child_game(ancestors[depth - 1], game_state(other, claim_addr, 0, false)),
        );
        (Arc::new(MockAggregateVerifier::new(games)), ancestors)
    }

    fn read_count(verifier: &MockAggregateVerifier) -> usize {
        verifier.parent_address_reads.lock().unwrap().len()
            + verifier.resolution_reads.lock().unwrap().len()
    }

    fn many_receipts(count: usize) -> Vec<base_tx_manager::SendResponse> {
        (0..count).map(|_| Ok(MockTxManager::receipt_with_status(true, B256::ZERO))).collect()
    }

    #[tokio::test]
    async fn scan_clears_long_backlog_oldest_first_over_successive_scans() {
        let depth = 2 * AncestorResolver::MAX_RESOLVES_PER_SCAN + 3;
        let (verifier, ancestors) = backlog(depth);
        let (submitter, tx_manager) = resolving_submitter(&verifier, many_receipts(depth + 1));
        let mut mgr = manager(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );

        let (targets, reads_per_scan) =
            drain_like_contract(&mut mgr, &verifier, &tx_manager, &submitter).await;

        let mut expected = ancestors;
        expected.push(addr(0));
        assert_eq!(targets, expected);
        assert_eq!(reads_per_scan.len(), 3);
        // Each parent link is read once; later scans reuse what the first scan learned.
        assert_eq!(verifier.parent_address_reads.lock().unwrap().len(), depth + 1);
    }

    #[tokio::test]
    async fn scan_bounds_ancestor_reads_and_resumes_next_scan() {
        // Walking the links of every ancestor and then reading its state does not fit in one
        // scan's read budget.
        let depth = AncestorResolver::MAX_ANCESTOR_READS_PER_SCAN / 2 - 4;
        let (verifier, ancestors) = backlog(depth);
        let (submitter, tx_manager) = resolving_submitter(&verifier, many_receipts(4 * depth));
        let mut mgr = manager(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );

        let (targets, reads_per_scan) =
            drain_like_contract(&mut mgr, &verifier, &tx_manager, &submitter).await;

        for reads in &reads_per_scan {
            assert!(
                *reads <= AncestorResolver::MAX_ANCESTOR_READS_PER_SCAN,
                "scan read {reads} times"
            );
        }
        // The first scan reaches the root but runs out of reads before the owned game's chain is
        // fully queued, so it sends only a prefix of the ancestors, oldest first, and no
        // fallback; the owned game resolves in a later scan, after all of its ancestors.
        let mut expected = ancestors;
        expected.push(addr(0));
        assert_eq!(targets, expected);
        assert!(reads_per_scan.len() > 1);
        // Each parent link is read once; later scans reuse what earlier scans learned.
        assert_eq!(verifier.parent_address_reads.lock().unwrap().len(), depth + 1);
    }

    #[tokio::test]
    async fn scan_clears_unowned_chain_longer_than_read_budget_oldest_first() {
        let depth = 200;
        assert!(depth > AncestorResolver::MAX_ANCESTOR_READS_PER_SCAN);
        let (verifier, ancestors) = backlog(depth);
        let (submitter, tx_manager) = resolving_submitter(&verifier, many_receipts(40 * depth));
        let mut mgr = manager(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );
        let mut oldest_first = ancestors;
        oldest_first.push(addr(0));

        let mut resolved_count = 0;
        let mut seen = 0;
        let mut idle_scans = 0;
        for _ in 0..40 {
            if resolved_count == oldest_first.len() {
                break;
            }
            let before = ancestor_read_count(&verifier);
            scan_until_drained(&mut mgr, &*verifier, &submitter).await;
            let reads = ancestor_read_count(&verifier) - before;
            assert!(
                reads <= AncestorResolver::MAX_ANCESTOR_READS_PER_SCAN,
                "scan read {reads} times"
            );

            let targets = recorded_targets(&tx_manager);
            let newly_resolved = resolve_like_contract(&verifier, &targets[seen..]);
            seen = targets.len();
            let expected_end =
                (resolved_count + AncestorResolver::MAX_RESOLVES_PER_SCAN).min(oldest_first.len());
            if newly_resolved.is_empty() && resolved_count == 0 {
                // Parent links are still being learned toward the root.
                idle_scans += 1;
            } else {
                assert_eq!(newly_resolved, oldest_first[resolved_count..expected_end]);
                resolved_count = expected_end;
            }
            mgr.clock.monotonic += TEST_DISCOVERY_INTERVAL;
        }

        assert_eq!(resolved_count, oldest_first.len());
        assert!(
            idle_scans <= depth.div_ceil(AncestorResolver::MAX_ANCESTOR_READS_PER_SCAN / 2),
            "{idle_scans}"
        );
        // Each parent link is read once; later scans reuse what earlier scans learned.
        assert_eq!(verifier.parent_address_reads.lock().unwrap().len(), depth + 1);
    }

    #[tokio::test]
    async fn scan_resolves_prefix_older_than_not_over_ancestor_and_falls_back() {
        let (verifier, ancestors) = backlog(10);
        verifier.games.lock().unwrap().get_mut(&ancestors[5]).unwrap().game_over = false;
        let (submitter, tx_manager) = resolving_submitter(&verifier, many_receipts(20));
        let mut mgr = manager(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        // The fallback goes to the game directly below the not-over ancestor, not the owned game.
        let mut expected = ancestors[..5].to_vec();
        expected.push(ancestors[6]);
        assert_eq!(recorded_targets(&tx_manager), expected);
    }

    /// Selector of the revert a simulated `resolve()` of a game that is not over returns.
    const GAME_NOT_OVER: [u8; 4] = [0xDE, 0xAD, 0xBE, 0xEF];

    /// A resolved unowned parent `P`, an unowned unresolved child `A` that is never game-over,
    /// and an owned game whose parent is `A`. Returns the verifier and `[P, A, owned]`.
    fn resolved_parent_unfinished_child(
        parent_status: base_proof_contracts::GameStatus,
    ) -> (Arc<MockAggregateVerifier>, [Address; 3]) {
        let other = Address::repeat_byte(0xDD);
        let [parent, child, owned] = [addr(8), addr(7), addr(0)];
        let mut parent_state =
            child_game(registry_addr(), game_state(other, Address::ZERO, 1, false));
        parent_state.status = parent_status;
        let mut child_state = child_game(parent, game_state(other, Address::ZERO, 0, false));
        child_state.game_over = false;
        let owned_state = child_game(child, game_state(other, claim_addr(), 0, false));
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (parent, parent_state),
            (child, child_state),
            (owned, owned_state),
        ])));
        (verifier, [parent, child, owned])
    }

    #[tokio::test]
    async fn scan_resolves_unfinished_ancestor_whose_parent_lost() {
        let (verifier, [parent, child, owned]) =
            resolved_parent_unfinished_child(base_proof_contracts::GameStatus::ChallengerWins);
        let (submitter, tx_manager) = resolving_submitter(&verifier, many_receipts(3));
        let mut mgr = manager(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        // The unfinished ancestor resolves before the owned game, and no fallback goes to the
        // owned game.
        assert_eq!(recorded_targets(&tx_manager), vec![child, owned]);
        assert_eq!(*verifier.status_reads.lock().unwrap(), vec![parent]);
    }

    #[tokio::test]
    async fn scan_resolves_unfinished_ancestor_whose_parent_won_but_was_retired() {
        // The parent stores `DEFENDER_WINS`, but its retired state makes the child's `resolve()`
        // succeed as `CHALLENGER_WINS`, so the simulation accepts it.
        let (verifier, [parent, child, owned]) =
            resolved_parent_unfinished_child(base_proof_contracts::GameStatus::DefenderWins);
        let (submitter, tx_manager) = resolving_submitter(&verifier, many_receipts(3));
        let mut mgr = manager(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        // The unfinished ancestor resolves before the owned game, and no fallback goes to the
        // owned game.
        assert_eq!(recorded_targets(&tx_manager), vec![child, owned]);
        assert_eq!(*verifier.status_reads.lock().unwrap(), vec![parent]);
        assert_eq!(*verifier.resolve_simulations.lock().unwrap(), vec![child]);
    }

    #[tokio::test]
    async fn scan_sends_nothing_when_parent_status_of_unfinished_ancestor_is_unreadable() {
        let (verifier, [parent, _, _]) =
            resolved_parent_unfinished_child(base_proof_contracts::GameStatus::ChallengerWins);
        verifier.games.lock().unwrap().get_mut(&parent).unwrap().status_read_fails = true;
        let (submitter, tx_manager) = resolving_submitter(&verifier, many_receipts(3));
        let mut mgr = manager(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        // Whether the unfinished ancestor can resolve is unknown, so it is not taken as a stall:
        // no fallback goes to the owned game, and nothing is resolved this scan.
        assert_eq!(*verifier.status_reads.lock().unwrap(), vec![parent]);
        assert!(verifier.resolve_simulations.lock().unwrap().is_empty());
        assert!(recorded_targets(&tx_manager).is_empty());
    }

    #[tokio::test]
    async fn scan_resumes_past_unreadable_parent_status_once_a_newer_ancestor_resolves() {
        // `P` (resolved, `status` unreadable) <- `A` (not over) <- `B` <- `C` <- owned.
        let other = Address::repeat_byte(0xDD);
        let [parent, stuck, middle, newest, owned] = [addr(8), addr(7), addr(6), addr(5), addr(0)];
        let mut parent_state =
            child_game(registry_addr(), game_state(other, Address::ZERO, 1, false));
        parent_state.status_read_fails = true;
        let mut stuck_state = child_game(parent, game_state(other, Address::ZERO, 0, false));
        stuck_state.game_over = false;
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (parent, parent_state),
            (stuck, stuck_state),
            (middle, child_game(stuck, game_state(other, Address::ZERO, 0, false))),
            (newest, child_game(middle, game_state(other, Address::ZERO, 0, false))),
            (owned, child_game(newest, game_state(other, claim_addr(), 0, false))),
        ])));
        let (submitter, tx_manager) = resolving_submitter(&verifier, many_receipts(4));
        let mut mgr = manager(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;
        assert!(recorded_targets(&tx_manager).is_empty());

        // `B` resolves on its own; the links are cached now and `P`'s status stays unreadable.
        verifier.games.lock().unwrap().get_mut(&middle).unwrap().resolved_at = 1;
        mgr.clock.monotonic += TEST_DISCOVERY_INTERVAL;
        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        // No stall was confirmed, so no fallback is simulated; the chain is ready from `B`.
        assert_eq!(recorded_targets(&tx_manager), vec![newest, owned]);
        assert!(verifier.resolve_simulations.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn scan_stalls_unfinished_ancestor_whose_parent_won() {
        let (verifier, [parent, child, owned]) =
            resolved_parent_unfinished_child(base_proof_contracts::GameStatus::DefenderWins);
        // The simulation reverts as `resolve()` does while the game is not over and its parent
        // is neither blacklisted nor retired.
        verifier.games.lock().unwrap().get_mut(&child).unwrap().resolve_revert =
            Some(GAME_NOT_OVER);
        let (submitter, tx_manager) = bond_submitter(many_receipts(3));
        let mut mgr = manager(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        // The ancestor stays stalled, so the only resolve is the fallback to the game below it.
        assert_eq!(recorded_targets(&tx_manager), vec![owned]);
        assert_eq!(*verifier.status_reads.lock().unwrap(), vec![parent]);
    }

    /// Applies the resolves `targets` as `AggregateVerifier.resolve()` does: a game resolves
    /// only when its parent is the `AnchorStateRegistry` or already resolved. Returns the games
    /// that resolved, in submission order.
    fn resolve_like_contract(
        verifier: &MockAggregateVerifier,
        targets: &[Address],
    ) -> Vec<Address> {
        let mut resolved = Vec::new();
        let mut games = verifier.games.lock().unwrap();
        for target in targets {
            let parent = games[target].game_info.parent_address;
            if parent == registry_addr() || games[&parent].resolved_at != 0 {
                games.get_mut(target).unwrap().resolved_at = 1;
                resolved.push(*target);
            }
        }
        resolved
    }

    /// Ancestor reads counted by [`AncestorResolver::MAX_ANCESTOR_READS_PER_SCAN`], excluding the owned tip's own
    /// `resolved_at` and `game_over` reads made by bond evaluation.
    fn ancestor_read_count(verifier: &MockAggregateVerifier) -> usize {
        let tip_reads =
            verifier.resolution_reads.lock().unwrap().iter().filter(|a| **a == addr(0)).count();
        read_count(verifier) - tip_reads
    }

    /// Runs scans until the owned tip at `addr(0)` resolves. Each submitted resolve succeeds
    /// only when the game's parent is the `AnchorStateRegistry` or already resolved, as
    /// `AggregateVerifier.resolve()` requires. Returns every resolve target in submission order
    /// and the ancestor reads of each scan.
    async fn drain_like_contract<T: TxManager>(
        mgr: &mut BondManager<FixedClock>,
        verifier: &MockAggregateVerifier,
        tx_manager: &MockTxManager,
        submitter: &ChallengeSubmitter<T>,
    ) -> (Vec<Address>, Vec<usize>) {
        let mut reads_per_scan = Vec::new();
        let mut seen = 0;
        for _ in 0..20 {
            let before = ancestor_read_count(verifier);
            scan_until_drained(mgr, verifier, submitter).await;
            let targets = recorded_targets(tx_manager);
            // Each send but the last of a chain is followed by a `resolved_at` read confirming
            // it, which the ancestor read budget does not count.
            let confirmations = (targets.len() - seen).saturating_sub(1);
            reads_per_scan.push(ancestor_read_count(verifier) - before - confirmations);
            let mut games = verifier.games.lock().unwrap();
            for target in &targets[seen..] {
                let parent = games[target].game_info.parent_address;
                if parent == registry_addr() || games[&parent].resolved_at != 0 {
                    games.get_mut(target).unwrap().resolved_at = 1;
                }
            }
            seen = targets.len();
            mgr.clock.monotonic += TEST_DISCOVERY_INTERVAL;
            if games[&addr(0)].resolved_at != 0 {
                break;
            }
        }
        (recorded_targets(tx_manager), reads_per_scan)
    }

    #[tokio::test]
    async fn scan_with_fresh_manager_continues_partially_cleared_backlog() {
        let depth = AncestorResolver::MAX_RESOLVES_PER_SCAN + 4;
        let (verifier, ancestors) = backlog(depth);
        let (submitter, tx_manager) = resolving_submitter(&verifier, many_receipts(depth + 1));
        let mut first = manager(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );
        scan_until_drained(&mut first, &*verifier, &submitter).await;
        let first_scan = recorded_targets(&tx_manager);
        assert_eq!(first_scan, ancestors[..AncestorResolver::MAX_RESOLVES_PER_SCAN]);
        for target in &first_scan {
            verifier.games.lock().unwrap().get_mut(target).unwrap().resolved_at = 1;
        }

        let mut restarted = manager(
            claim_addr(),
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
        );
        scan_until_drained(&mut restarted, &*verifier, &submitter).await;

        let mut expected = ancestors[AncestorResolver::MAX_RESOLVES_PER_SCAN..].to_vec();
        expected.push(addr(0));
        assert_eq!(
            recorded_targets(&tx_manager)[AncestorResolver::MAX_RESOLVES_PER_SCAN..],
            expected
        );
    }

    #[tokio::test]
    async fn scan_clears_long_owned_chain_on_unowned_game_oldest_first() {
        // An unowned game at factory index 0 with a chain of owned games on top of it, each the
        // parent of the next, all unresolved and game-over.
        let chain_len = 300;
        let game = |index: u64| addr(1_000 + index);
        let claim_addr = claim_addr();
        let other = Address::repeat_byte(0xDD);
        let unowned = game(0);
        let mut games = HashMap::from([(
            unowned,
            child_game(registry_addr(), game_state(other, Address::ZERO, 0, false)),
        )]);
        for index in 1..=chain_len {
            games.insert(
                game(index),
                child_game(game(index - 1), game_state(other, claim_addr, 0, false)),
            );
        }
        let verifier = Arc::new(MockAggregateVerifier::new(games));
        let (submitter, tx_manager) =
            resolving_submitter(&verifier, many_receipts(40 * chain_len as usize));
        let factory = Arc::new(MockDisputeGameFactory::new(
            (0..=chain_len)
                .map(|index| base_proof_contracts::GameAtIndex {
                    proxy: game(index),
                    ..game_created_at(index, 2_000_000_000)
                })
                .collect(),
        ));
        // Lookups complete out of index order: `game(13)` first, then its ancestors, which frees
        // enough of the 32 concurrent slots for `game(44)` to start and complete next; the rest
        // stay slow. Walking from `game(13)` and then from `game(44)` needs more than the read
        // budget, so walking in completion order marks `game(14)..=game(44)` blocked although
        // their chain is ready.
        factory.index_yields.lock().unwrap().extend((1..=chain_len).map(|index| {
            let yields = match index {
                13 | 44 => 0,
                1..=12 => 50,
                _ => 1_000,
            };
            (index, yields)
        }));
        let mut mgr = manager_with_factory(
            claim_addr,
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(2_000_000_000),
            false,
            factory,
        );
        let oldest_first: Vec<Address> = (0..=chain_len).map(game).collect();

        let mut resolved_count = 0;
        let mut seen = 0;
        while resolved_count < oldest_first.len() {
            let unresolved_owned = oldest_first[resolved_count.max(1)..].len();
            let reads_before = read_count(&verifier);
            scan_until_drained(&mut mgr, &*verifier, &submitter).await;
            // Bond evaluation reads `resolved_at` of every owned game and `gameOver` of the
            // unresolved ones; everything else is the ancestor walk.
            let evaluation_reads = oldest_first.len() - 1 + unresolved_owned;
            // Each resolve but the last is followed by a `resolved_at` read confirming it, which
            // the ancestor read budget does not count.
            let confirmations = (recorded_targets(&tx_manager).len() - seen)
                .min(AncestorResolver::MAX_RESOLVES_PER_SCAN)
                .saturating_sub(1);
            let ancestor_reads =
                read_count(&verifier) - reads_before - evaluation_reads - confirmations;
            assert!(
                ancestor_reads <= AncestorResolver::MAX_ANCESTOR_READS_PER_SCAN,
                "scan read {ancestor_reads} times"
            );

            // `resolve()` succeeds only when the parent is the registry or already resolved.
            let targets = recorded_targets(&tx_manager);
            let mut newly_resolved = Vec::new();
            let mut games = verifier.games.lock().unwrap();
            for target in &targets[seen..] {
                let parent = games[target].game_info.parent_address;
                if parent == registry_addr() || games[&parent].resolved_at != 0 {
                    games.get_mut(target).unwrap().resolved_at = 1;
                    newly_resolved.push(*target);
                }
            }
            let expected_end =
                (resolved_count + AncestorResolver::MAX_RESOLVES_PER_SCAN).min(oldest_first.len());
            let expected = &oldest_first[resolved_count..expected_end];
            assert_eq!(newly_resolved, expected, "scan after {resolved_count} resolved");
            // The capped resolves come first; every later target is a fallback that fails.
            assert_eq!(targets[seen..seen + expected.len()], *expected);
            resolved_count = expected_end;
            seen = targets.len();
            mgr.clock.monotonic += TEST_DISCOVERY_INTERVAL;
        }
    }

    #[tokio::test]
    async fn scan_resolves_unowned_root_created_before_lookback_before_its_descendants() {
        // The unowned root was created just before the lookback cutoff, so discovery does not
        // cover it; its owned descendants were created inside the window.
        const NOW: u64 = 2_000_000_000;
        let cutoff = NOW - LOOKBACK_DURATION.as_secs();
        let claim_addr = claim_addr();
        let other = Address::repeat_byte(0xDD);
        let game = |index: u64| addr(1_000 + index);
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (game(0), child_game(registry_addr(), game_state(other, Address::ZERO, 0, false))),
            (game(1), child_game(game(0), game_state(other, claim_addr, 0, false))),
            (game(2), child_game(game(1), game_state(other, claim_addr, 0, false))),
        ])));
        let (submitter, tx_manager) = resolving_submitter(&verifier, many_receipts(3));
        let factory = Arc::new(MockDisputeGameFactory::new(
            [cutoff - 1, cutoff, cutoff + 1]
                .into_iter()
                .zip(0..)
                .map(|(timestamp, index)| base_proof_contracts::GameAtIndex {
                    proxy: game(index),
                    ..game_created_at(index, timestamp)
                })
                .collect(),
        ));
        let mut mgr = manager_with_factory(
            claim_addr,
            Arc::new(MockDelayedWETHClient::new()),
            fixed_clock(NOW),
            false,
            factory,
        );

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        assert_eq!(recorded_targets(&tx_manager), vec![game(0), game(1), game(2)]);
    }

    #[tokio::test]
    async fn scan_keeps_owned_game_after_many_later_games_are_created() {
        const NOW: u64 = 2_000_000_000;
        let claim_addr = claim_addr();
        let game = |index: u64| game_created_at(index, NOW + index);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![game(0)]));
        let mut state = game_state(claim_addr, Address::ZERO, 0, false);
        state.game_over = false;
        let verifier = verifier(state.clone());
        let (submitter, tx_manager) = bond_submitter(vec![
            Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
            Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
            Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
            Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
        ]);
        let new_manager = |weth_client: Arc<dyn DelayedWETHClient>| {
            BondManager::new(
                BondManagerConfig {
                    claim_addresses: vec![claim_addr],
                    lookback_duration: LOOKBACK_DURATION,
                    discovery_interval: Duration::ZERO,
                    metrics_enabled: false,
                    anchor_state_registry: registry_addr(),
                },
                Arc::clone(&factory) as Arc<dyn DisputeGameFactoryClient>,
                weth_client,
                Arc::new(MockL2Provider::default()),
                fixed_clock(NOW + 3_600),
            )
        };
        let mut mgr = new_manager(Arc::new(MockDelayedWETHClient::new()));

        mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();
        assert!(tx_manager.recorded_calls().is_empty());

        for index in 1..=1001 {
            factory.push(game(index));
        }
        state.game_over = true;
        verifier.update_game(addr(0), state.clone());

        mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(tx_manager.recorded_calls().len(), 1, "resolve after later games");

        new_manager(Arc::new(MockDelayedWETHClient::new()))
            .discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(tx_manager.recorded_calls().len(), 2, "resolve after restart");

        state.resolved_at = NOW;
        verifier.update_game(addr(0), state.clone());
        mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(tx_manager.recorded_calls().len(), 3, "unlock after later games");

        state.bond_unlocked = true;
        verifier.update_game(addr(0), state);
        new_manager(mock_weth_client(60, NOW))
            .discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(tx_manager.recorded_calls().len(), 4, "withdraw after restart");
    }

    #[rstest::rstest]
    #[case::no_games(0, 0)]
    #[case::all_older_than_lookback(1024, 0)]
    #[case::all_within_lookback(8, 8)]
    #[case::only_newest_within_lookback(1024, 4)]
    #[tokio::test]
    async fn scan_covers_only_games_within_lookback_duration(
        #[case] game_count: u64,
        #[case] recent_games: u64,
    ) {
        const NOW: u64 = 2_000_000_000;
        let cutoff = NOW - LOOKBACK_DURATION.as_secs();
        let claim_addr = claim_addr();
        let old_games = game_count - recent_games;
        let games: Vec<_> = (0..game_count)
            .map(|index| {
                let timestamp = if index < old_games { cutoff - 1 } else { cutoff + index };
                game_created_at(index, timestamp)
            })
            .collect();
        let verifier = Arc::new(MockAggregateVerifier::new(
            (0..game_count)
                .map(|index| {
                    (
                        addr(index),
                        child_game(
                            registry_addr(),
                            game_state(claim_addr, Address::ZERO, 0, false),
                        ),
                    )
                })
                .collect(),
        ));
        let factory = Arc::new(MockDisputeGameFactory::new(games));
        let (submitter, tx_manager) = bond_submitter(
            (0..recent_games)
                .map(|_| Ok(MockTxManager::receipt_with_status(true, B256::ZERO)))
                .collect(),
        );
        let mut mgr = BondManager::new(
            BondManagerConfig {
                claim_addresses: vec![claim_addr],
                lookback_duration: LOOKBACK_DURATION,
                discovery_interval: TEST_DISCOVERY_INTERVAL,
                metrics_enabled: false,
                anchor_state_registry: registry_addr(),
            },
            Arc::clone(&factory) as Arc<dyn DisputeGameFactoryClient>,
            Arc::new(MockDelayedWETHClient::new()),
            Arc::new(MockL2Provider::default()),
            fixed_clock(NOW),
        );

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;

        let mut resolved: Vec<_> =
            tx_manager.recorded_calls().iter().filter_map(|call| call.to).collect();
        resolved.sort();
        assert_eq!(resolved, (old_games..game_count).map(addr).collect::<Vec<_>>());
        let search_reads = (u64::BITS - game_count.leading_zeros()) as usize;
        assert!(
            factory.game_at_index_read_count() <= search_reads + recent_games as usize,
            "read {} factory entries",
            factory.game_at_index_read_count()
        );
    }

    #[tokio::test]
    async fn refresh_prioritizes_surviving_tail_and_preserves_resolve_dependencies() {
        let claim_addr = claim_addr();
        // Chain: addr(0) -> addr(1). Independent: addr(2) resolve (becomes stale before refresh),
        // addr(3) unlock at the tail of the queue.
        let parent_state = child_game(
            registry_addr(),
            game_state(Address::repeat_byte(0xDD), claim_addr, 0, false),
        );
        let child_state =
            child_game(addr(0), game_state(Address::repeat_byte(0xDD), claim_addr, 0, false));
        let stale_state = child_game(
            registry_addr(),
            game_state(Address::repeat_byte(0xDD), claim_addr, 0, false),
        );
        let unlock_state = game_state(claim_addr, Address::repeat_byte(0xDD), 100, false);
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (addr(0), parent_state),
            (addr(1), child_state),
            (addr(2), stale_state),
            (addr(3), unlock_state),
        ])));
        let factory = Arc::new(MockDisputeGameFactory::new(vec![
            game_created_at(0, 1_000),
            game_created_at(1, 1_000),
            game_created_at(2, 1_000),
            game_created_at(3, 1_000),
        ]));
        let clock_secs = Arc::new(AtomicU64::new(1_000));
        let (submitter, tx_manager) = bond_submitter(vec![
            // Tick 1: addr(0) resolve fails, leaving [addr(1), addr(2), addr(3)] unreached.
            Err(base_tx_manager::TxManagerError::SendTimeout),
            // Tick 2 (after refresh): surviving Unlock(addr(3)) must run before re-queued addr(0).
            Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
            // Tick 3: parent addr(0) must still run before dependent child addr(1).
            Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
            // Tick 4: child addr(1).
            Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
        ]);
        let mut mgr = BondManager::new(
            BondManagerConfig {
                claim_addresses: vec![claim_addr],
                lookback_duration: LOOKBACK_DURATION,
                discovery_interval: TEST_DISCOVERY_INTERVAL,
                metrics_enabled: false,
                anchor_state_registry: registry_addr(),
            },
            factory,
            Arc::new(MockDelayedWETHClient::new()),
            Arc::new(MockL2Provider::default()),
            StepClock(Arc::clone(&clock_secs)),
        );

        // Tick 1: scans and attempts addr(0), which fails.
        mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(tx_manager.recorded_calls().len(), 1);
        assert_eq!(tx_manager.recorded_calls()[0].to, Some(addr(0)));

        // Externally finish addr(2) so the refresh must drop it, then advance past discovery_interval.
        {
            let mut games = verifier.games.lock().unwrap();
            let stale = games.get_mut(&addr(2)).unwrap();
            stale.resolved_at = 1_001;
            stale.bond_unlocked = true;
            stale.bond_claimed = true;
        }
        clock_secs.fetch_add(TEST_DISCOVERY_INTERVAL.as_secs(), Ordering::Relaxed);

        // Tick 2: refresh drops stale addr(2), keeps surviving Unlock(addr(3)) first, and keeps
        // dependent child addr(1) behind parent addr(0).
        mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(tx_manager.recorded_calls().len(), 2);
        assert_eq!(tx_manager.recorded_calls()[1].to, Some(addr(3)));

        // Mark addr(0) resolved after its tick-3 tx confirms so addr(1) is not deferred.
        {
            let mut games = verifier.games.lock().unwrap();
            games.get_mut(&addr(0)).unwrap().resolved_at = 1_002;
        }
        mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(tx_manager.recorded_calls().len(), 3);
        assert_eq!(tx_manager.recorded_calls()[2].to, Some(addr(0)));

        mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(tx_manager.recorded_calls().len(), 4);
        assert_eq!(tx_manager.recorded_calls()[3].to, Some(addr(1)));
    }

    #[tokio::test]
    async fn refresh_retains_unattempted_fallbacks_and_drains_without_livelock() {
        let claim_addr = claim_addr();
        let mut games = HashMap::new();
        let mut factory_games = Vec::new();
        // Two stalled parents (100, 101) with two game-over children (102, 103) as fallbacks.
        for stall_idx in [100u64, 101] {
            let mut stalled = child_game(
                registry_addr(),
                game_state(Address::repeat_byte(0xAA), Address::repeat_byte(0xBB), 0, false),
            );
            stalled.game_over = false;
            games.insert(addr(stall_idx), stalled);
        }
        for (idx, parent_idx) in [(102u64, 100u64), (103, 101)] {
            let child = child_game(
                addr(parent_idx),
                game_state(Address::repeat_byte(0xDD), claim_addr, 0, false),
            );
            games.insert(addr(idx), child);
            factory_games.push(game_created_at(idx, 1_000));
        }
        // Sixteen ready resolves fill MAX_RESOLVES_PER_SCAN (16), leaving one fallback slot.
        for idx in 0..16u64 {
            games.insert(
                addr(idx),
                child_game(
                    registry_addr(),
                    game_state(Address::repeat_byte(0xDD), claim_addr, 0, false),
                ),
            );
            factory_games.push(game_created_at(idx, 1_000));
        }

        let verifier = Arc::new(MockAggregateVerifier::new(games));
        let factory = Arc::new(MockDisputeGameFactory::new(factory_games));
        let clock_secs = Arc::new(AtomicU64::new(1_000));
        let (submitter, tx_manager) = bond_submitter(vec![
            Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
            Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
            Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
            Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
        ]);
        let mut mgr = BondManager::new(
            BondManagerConfig {
                claim_addresses: vec![claim_addr],
                lookback_duration: LOOKBACK_DURATION,
                discovery_interval: TEST_DISCOVERY_INTERVAL,
                metrics_enabled: false,
                anchor_state_registry: registry_addr(),
            },
            factory,
            Arc::new(MockDelayedWETHClient::new()),
            Arc::new(MockL2Provider::default()),
            StepClock(Arc::clone(&clock_secs)),
        );

        // Step across four consecutive refreshes without resolving earlier games: FIFO preservation
        // must advance through addr(0), addr(1), addr(2), addr(3) without livelocking on addr(0)/addr(1),
        // and keep unattempted fallback addr(102) queued across every refresh.
        for expected in 0..4u64 {
            if expected > 0 {
                clock_secs.fetch_add(TEST_DISCOVERY_INTERVAL.as_secs(), Ordering::Relaxed);
            }
            mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
                .await
                .unwrap();
            let calls = tx_manager.recorded_calls();
            assert_eq!(calls.len(), expected as usize + 1);
            assert_eq!(calls[expected as usize].to, Some(addr(expected)));
            let queued_fallback = mgr
                .pending_actions
                .iter()
                .find_map(|action| match *action {
                    BondAction::Resolve { game_address, speculative: true, .. } => {
                        Some(game_address)
                    }
                    _ => None,
                })
                .expect("unattempted fallback must remain queued after refresh");
            assert_eq!(queued_fallback, addr(102));
        }
    }

    #[tokio::test]
    async fn refresh_avoids_two_cycle_livelock_when_two_front_actions_fail() {
        let claim_addr = claim_addr();
        let resolve_state = child_game(
            registry_addr(),
            game_state(Address::repeat_byte(0xDD), claim_addr, 0, false),
        );
        let unlock_state = game_state(claim_addr, Address::repeat_byte(0xDD), 100, false);
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (addr(0), resolve_state.clone()),
            (addr(1), resolve_state.clone()),
            (addr(2), resolve_state),
            (addr(3), unlock_state),
        ])));
        let factory = Arc::new(MockDisputeGameFactory::new(vec![
            game_created_at(0, 1_000),
            game_created_at(1, 1_000),
            game_created_at(2, 1_000),
            game_created_at(3, 1_000),
        ]));
        let clock_secs = Arc::new(AtomicU64::new(1_000));
        let (submitter, tx_manager) = bond_submitter(vec![
            Err(base_tx_manager::TxManagerError::SendTimeout),
            Err(base_tx_manager::TxManagerError::SendTimeout),
            Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
            Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
        ]);
        let mut mgr = BondManager::new(
            BondManagerConfig {
                claim_addresses: vec![claim_addr],
                lookback_duration: LOOKBACK_DURATION,
                discovery_interval: TEST_DISCOVERY_INTERVAL,
                metrics_enabled: false,
                anchor_state_registry: registry_addr(),
            },
            factory,
            Arc::new(MockDelayedWETHClient::new()),
            Arc::new(MockL2Provider::default()),
            StepClock(Arc::clone(&clock_secs)),
        );

        for expected in 0..4u64 {
            if expected > 0 {
                clock_secs.fetch_add(TEST_DISCOVERY_INTERVAL.as_secs(), Ordering::Relaxed);
            }
            mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
                .await
                .unwrap();
        }

        let targets: Vec<_> = tx_manager.recorded_calls().into_iter().map(|c| c.to).collect();
        assert_eq!(targets, vec![Some(addr(0)), Some(addr(1)), Some(addr(2)), Some(addr(3))]);
    }

    #[tokio::test]
    async fn refresh_drains_fallback_and_unlock_under_steady_resolve_backlog() {
        let claim_addr = claim_addr();
        let mut games = HashMap::new();
        let mut factory_games = Vec::new();
        // One stalled parent (100) with fallback child (101).
        let mut stalled = child_game(
            registry_addr(),
            game_state(Address::repeat_byte(0xAA), Address::repeat_byte(0xBB), 0, false),
        );
        stalled.game_over = false;
        games.insert(addr(100), stalled);
        let fallback =
            child_game(addr(100), game_state(Address::repeat_byte(0xDD), claim_addr, 0, false));
        games.insert(addr(101), fallback);
        factory_games.push(game_created_at(101, 1_000));
        // Thirty independent ready resolves keep a >= 15 resolve backlog across refreshes.
        for idx in 0..30u64 {
            games.insert(
                addr(idx),
                child_game(
                    registry_addr(),
                    game_state(Address::repeat_byte(0xDD), claim_addr, 0, false),
                ),
            );
            factory_games.push(game_created_at(idx, 1_000));
        }
        // Tail unlock action.
        games.insert(addr(200), game_state(claim_addr, Address::repeat_byte(0xDD), 100, false));
        factory_games.push(game_created_at(200, 1_000));

        let verifier = Arc::new(MockAggregateVerifier::new(games));
        let factory = Arc::new(MockDisputeGameFactory::new(factory_games));
        let clock_secs = Arc::new(AtomicU64::new(1_000));
        let (submitter, tx_manager) = bond_submitter(
            (0..18).map(|_| Ok(MockTxManager::receipt_with_status(true, B256::ZERO))).collect(),
        );
        let mut mgr = BondManager::new(
            BondManagerConfig {
                claim_addresses: vec![claim_addr],
                lookback_duration: LOOKBACK_DURATION,
                discovery_interval: TEST_DISCOVERY_INTERVAL,
                metrics_enabled: false,
                anchor_state_registry: registry_addr(),
            },
            factory,
            Arc::new(MockDelayedWETHClient::new()),
            Arc::new(MockL2Provider::default()),
            StepClock(Arc::clone(&clock_secs)),
        );

        // Complete 5 actions per discovery interval: after 15 resolves drain, fallback addr(101) and
        // unlock addr(200) must execute next instead of being leapfrogged by resolves 15..29.
        for tick in 0..17u64 {
            if tick > 0 && tick % 5 == 0 {
                clock_secs.fetch_add(TEST_DISCOVERY_INTERVAL.as_secs(), Ordering::Relaxed);
            }
            mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
                .await
                .unwrap();
            let target = tx_manager.recorded_calls().last().unwrap().to.unwrap();
            let mut map = verifier.games.lock().unwrap();
            if let Some(state) = map.get_mut(&target) {
                if target != addr(200) {
                    state.resolved_at = 1_001;
                }
                state.bond_unlocked = true;
                state.bond_claimed = true;
            }
        }

        let targets: Vec<_> = tx_manager.recorded_calls().into_iter().map(|c| c.to).collect();
        let mut expected: Vec<_> = (0..15u64).map(|i| Some(addr(i))).collect();
        expected.push(Some(addr(101)));
        expected.push(Some(addr(200)));
        assert_eq!(targets, expected);
    }

    #[tokio::test]
    async fn scan_claims_owned_bonds_across_multiple_game_types() {
        let claim_addr = claim_addr();
        let ready = game_state(claim_addr, Address::ZERO, 2_000_000_000, false);
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (addr(0), ready.clone()),
            (addr(1), ready.clone()),
            (addr(2), ready),
        ])));
        let factory = Arc::new(MockDisputeGameFactory::new(vec![
            GameAtIndex { game_type: 1, timestamp: 1_000, proxy: addr(0) },
            GameAtIndex { game_type: 99, timestamp: 1_001, proxy: addr(1) },
            GameAtIndex { game_type: 2, timestamp: 1_002, proxy: addr(2) },
        ]));
        let (submitter, tx_manager) = bond_submitter(vec![
            Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
            Ok(MockTxManager::receipt_with_status(true, B256::repeat_byte(0x01))),
            Ok(MockTxManager::receipt_with_status(true, B256::repeat_byte(0x02))),
        ]);
        let mut mgr = BondManager::new(
            BondManagerConfig {
                claim_addresses: vec![claim_addr],
                lookback_duration: LOOKBACK_DURATION,
                discovery_interval: TEST_DISCOVERY_INTERVAL,
                metrics_enabled: false,
                anchor_state_registry: registry_addr(),
            },
            factory,
            Arc::new(MockDelayedWETHClient::new()),
            Arc::new(MockL2Provider::default()),
            fixed_clock(1_010),
        );

        scan_until_drained(&mut mgr, &*verifier, &submitter).await;
        let targets: Vec<_> = tx_manager.recorded_calls().iter().filter_map(|c| c.to).collect();
        assert_eq!(targets, vec![addr(0), addr(1), addr(2)]);
    }

    #[tokio::test]
    async fn discover_claimable_games_cancels_in_flight_scan_immediately() {
        let entered = Arc::new(Notify::new());
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        *factory.block_game_count.lock().unwrap() = Some(Arc::clone(&entered));
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::new()));
        let (submitter, tx_manager) = bond_submitter(vec![]);
        let mut mgr = BondManager::new(
            BondManagerConfig {
                claim_addresses: vec![claim_addr()],
                lookback_duration: LOOKBACK_DURATION,
                discovery_interval: TEST_DISCOVERY_INTERVAL,
                metrics_enabled: false,
                anchor_state_registry: registry_addr(),
            },
            factory,
            Arc::new(MockDelayedWETHClient::new()),
            Arc::new(MockL2Provider::default()),
            fixed_clock(1_010),
        );

        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();
        tokio::spawn(async move {
            entered.notified().await;
            cancel_trigger.cancel();
        });

        tokio::time::timeout(
            Duration::from_secs(2),
            mgr.discover_claimable_games(&*verifier, &submitter, &cancel),
        )
        .await
        .expect("cancelling during in-flight bond discovery scan must return immediately")
        .unwrap();
        assert!(tx_manager.recorded_calls().is_empty());
    }

    #[cfg(feature = "metrics")]
    fn claim_credit_outcomes(
        snapshotter: &metrics_util::debugging::Snapshotter,
        status: &str,
    ) -> u64 {
        snapshotter
            .snapshot()
            .into_vec()
            .iter()
            .filter(|(key, _, _, _)| {
                key.kind() == MetricKind::Counter
                    && key.key().name() == "base_challenger.claim_credit_tx_outcome_total"
                    && key
                        .key()
                        .labels()
                        .any(|label| label.key() == "status" && label.value() == status)
            })
            .map(|(_, _, _, value)| match value {
                DebugValue::Counter(count) => *count,
                other => panic!("unexpected metric value {other:?}"),
            })
            .sum()
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn resolve_channel_closed_skips_error_metric_and_stops_only_when_cancelled() {
        use base_tx_manager::TxManagerError;

        use crate::test_utils::CancellingTxManager;

        let run_case = |cancel_mid_send: bool| -> (usize, u64, usize) {
            let claim_addr = claim_addr();
            let other = Address::repeat_byte(0xDD);
            let parent = addr(7);
            let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
                (parent, child_game(registry_addr(), game_state(other, Address::ZERO, 1, false))),
                (addr(0), child_game(parent, game_state(other, claim_addr, 0, false))),
                (addr(1), child_game(parent, game_state(other, claim_addr, 0, false))),
            ])));
            let mut mgr = manager_with_games(
                claim_addr,
                Arc::new(MockDelayedWETHClient::new()),
                fixed_clock(2_000_000_000),
                false,
                vec![game_created_at(0, 2_000_000_000), game_created_at(1, 2_000_000_000)],
            );
            let recorder = DebuggingRecorder::new();
            let snapshotter = recorder.snapshotter();
            let cancel = CancellationToken::new();
            let mut calls = 0usize;

            metrics::with_local_recorder(&recorder, || {
                let runtime =
                    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                runtime.block_on(async {
                    if cancel_mid_send {
                        let tx = CancellingTxManager::new(cancel.clone());
                        let submitter = ChallengeSubmitter::new(tx.clone());
                        for _ in 0..2 {
                            mgr.discover_claimable_games(&*verifier, &submitter, &cancel)
                                .await
                                .unwrap();
                        }
                        calls = tx.call_count();
                    } else {
                        let (submitter, tx) = bond_submitter(vec![
                            Err(TxManagerError::ChannelClosed),
                            Err(TxManagerError::ChannelClosed),
                        ]);
                        for _ in 0..2 {
                            mgr.discover_claimable_games(&*verifier, &submitter, &cancel)
                                .await
                                .unwrap();
                        }
                        calls = tx.recorded_calls().len();
                    }
                });
            });
            (calls, resolve_outcomes(&snapshotter, "error"), mgr.unresolved.len())
        };

        let (cancelled_calls, cancelled_errors, cancelled_unresolved) = run_case(true);
        assert_eq!(cancelled_calls, 1, "shutdown ChannelClosed must stop remaining bond actions");
        assert_eq!(cancelled_errors, 0, "shutdown ChannelClosed must skip resolve error metric");
        assert_eq!(
            cancelled_unresolved,
            0,
            "shutdown ChannelClosed must not mark games unresolved or forget ancestor cache"
        );

        let (uncancelled_calls, uncancelled_errors, uncancelled_unresolved) = run_case(false);
        assert_eq!(uncancelled_calls, 2, "uncancelled ChannelClosed must continue processing");
        assert_eq!(uncancelled_errors, 2, "uncancelled ChannelClosed must record error metrics");
        assert_eq!(uncancelled_unresolved, 2, "uncancelled ChannelClosed must mark unresolved");
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn claim_credit_channel_closed_skips_error_metric_and_stops_only_when_cancelled() {
        use base_tx_manager::TxManagerError;

        use crate::test_utils::CancellingTxManager;

        let run_case = |withdraw: bool, cancel_mid_send: bool| -> (usize, u64) {
            let claim_addr = claim_addr();
            let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
                (addr(0), game_state(claim_addr, Address::ZERO, 1_000, withdraw)),
                (addr(1), game_state(claim_addr, Address::ZERO, 1_000, withdraw)),
            ])));
            let weth: Arc<dyn DelayedWETHClient> = if withdraw {
                let mut mock = MockDelayedWETHClient::new();
                mock.expect_delay()
                    .withf(|&weth| weth == addr(9))
                    .times(1)
                    .returning(|_| Ok(Duration::from_secs(600)));
                mock.expect_withdrawal_timestamp().returning(|_, _, _| Ok(1_999_000_000));
                Arc::new(mock)
            } else {
                Arc::new(MockDelayedWETHClient::new())
            };
            let mut mgr = manager_with_games(
                claim_addr,
                weth,
                fixed_clock(2_000_000_000),
                false,
                vec![game_created_at(0, 2_000_000_000), game_created_at(1, 2_000_000_000)],
            );
            let recorder = DebuggingRecorder::new();
            let snapshotter = recorder.snapshotter();
            let cancel = CancellationToken::new();
            let mut calls = 0usize;

            metrics::with_local_recorder(&recorder, || {
                let runtime =
                    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                runtime.block_on(async {
                    if cancel_mid_send {
                        let tx = CancellingTxManager::new(cancel.clone());
                        let submitter = ChallengeSubmitter::new(tx.clone());
                        for _ in 0..2 {
                            mgr.discover_claimable_games(&*verifier, &submitter, &cancel)
                                .await
                                .unwrap();
                        }
                        calls = tx.call_count();
                    } else {
                        let (submitter, tx) = bond_submitter(vec![
                            Err(TxManagerError::ChannelClosed),
                            Err(TxManagerError::ChannelClosed),
                        ]);
                        for _ in 0..2 {
                            mgr.discover_claimable_games(&*verifier, &submitter, &cancel)
                                .await
                                .unwrap();
                        }
                        calls = tx.recorded_calls().len();
                    }
                });
            });
            (calls, claim_credit_outcomes(&snapshotter, "error"))
        };

        for withdraw in [false, true] {
            let (cancelled_calls, cancelled_errors) = run_case(withdraw, true);
            assert_eq!(cancelled_calls, 1, "withdraw={withdraw}: shutdown must stop actions");
            assert_eq!(cancelled_errors, 0, "withdraw={withdraw}: shutdown must skip error metric");

            let (uncancelled_calls, uncancelled_errors) = run_case(withdraw, false);
            assert_eq!(uncancelled_calls, 2, "withdraw={withdraw}: uncancelled must continue");
            assert_eq!(uncancelled_errors, 2, "withdraw={withdraw}: uncancelled must record error");
        }
    }
}
