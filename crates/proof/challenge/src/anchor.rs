//! Anchor root update management.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use alloy_eips::BlockNumberOrTag;
use alloy_primitives::Address;
use base_proof_contracts::{
    AggregateVerifierClient, AnchorSnapshot, AnchorStateRegistryClient, ContractError,
    DisputeGameFactoryClient, GameLookupKey, GameStatus, encode_set_anchor_state_calldata,
    game_lookup_blocks, game_lookup_key,
};
use base_proof_rpc::L2Provider;
use base_tx_manager::TxManager;
use futures::stream::{self, StreamExt};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::{ChallengeSubmitter, ChallengerMetrics, OutputValidator};

/// Outcome of attempting `setAnchorState` for one resolved game candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnchorUpdateOutcome {
    /// Candidate was not eligible yet; continue checking remaining game types.
    Continue,
    /// Candidate can never update the current anchor; skip it until the anchor changes and continue.
    SkipGame,
    /// Stop checking further game types this tick (paused registry or tx attempt failed).
    Stop,
    /// Anchor advanced or is already ahead of our snapshot; clear anchor cache and stop the tick.
    ResetAnchor,
}

/// Best-effort updater for the `AnchorStateRegistry`.
pub struct AnchorUpdater {
    factory_client: Arc<dyn DisputeGameFactoryClient>,
    anchor_registry_client: Arc<dyn AnchorStateRegistryClient>,
    output_validator: OutputValidator<dyn L2Provider>,
    /// Anchor snapshot for which the per-anchor caches below are valid.
    cached_anchor: Option<AnchorSnapshot>,
    /// Finalized lookup keys indexed by `(block_interval, intermediate_block_interval)`.
    ///
    /// Populated only when every L2 checkpoint block was already finalized before its root
    /// was read and a factory lookup succeeded for this interval pair.
    finalized_keys: HashMap<(u64, u64), GameLookupKey>,
    /// Confirmed `(block_interval, intermediate_block_interval)` per game type whose
    /// finalized factory lookup already succeeded for `cached_anchor`.
    ///
    /// Allows subsequent polls to skip interval and L2 reads while still querying
    /// `DisputeGameFactory.games` fresh so L1 reorgs are observed immediately.
    confirmed_intervals: HashMap<u32, (u64, u64)>,
    /// Permanently ineligible or wrong-ASR game proxies already skipped for `cached_anchor`.
    skipped_games: HashSet<Address>,
    /// Cached `gameType()` of `cached_anchor.anchor_game`, when non-zero and already read.
    cached_anchor_game_type: Option<u32>,
    anchor_state_registry_address: Address,
    game_types: Vec<u32>,
}

impl std::fmt::Debug for AnchorUpdater {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnchorUpdater")
            .field("anchor_state_registry_address", &self.anchor_state_registry_address)
            .field("game_types", &self.game_types)
            .finish_non_exhaustive()
    }
}

impl AnchorUpdater {
    /// Creates an anchor updater.
    pub fn new(
        factory_client: Arc<dyn DisputeGameFactoryClient>,
        anchor_registry_client: Arc<dyn AnchorStateRegistryClient>,
        l2_provider: Arc<dyn L2Provider>,
        anchor_state_registry_address: Address,
        game_types: Vec<u32>,
    ) -> Self {
        let mut seen = HashSet::new();
        let game_types = game_types.into_iter().filter(|gt| seen.insert(*gt)).collect();
        Self {
            factory_client,
            anchor_registry_client,
            output_validator: OutputValidator::new(l2_provider),
            cached_anchor: None,
            finalized_keys: HashMap::new(),
            confirmed_intervals: HashMap::new(),
            skipped_games: HashSet::new(),
            cached_anchor_game_type: None,
            anchor_state_registry_address,
            game_types,
        }
    }

    fn reset_anchor_cache(&mut self, anchor: Option<AnchorSnapshot>) {
        self.cached_anchor = anchor;
        self.finalized_keys.clear();
        self.confirmed_intervals.clear();
        self.skipped_games.clear();
        self.cached_anchor_game_type = None;
    }

    fn confirmed_key(&self, game_type: u32) -> Option<&GameLookupKey> {
        let intervals = self.confirmed_intervals.get(&game_type)?;
        self.finalized_keys.get(intervals)
    }

    fn confirm_key(&mut self, game_type: u32, intervals: (u64, u64), key: GameLookupKey) {
        self.confirmed_intervals.insert(game_type, intervals);
        self.finalized_keys.insert(intervals, key);
    }

    fn invalidate_game_type(&mut self, game_type: u32) {
        if let Some(intervals) = self.confirmed_intervals.remove(&game_type)
            && !self.confirmed_intervals.values().any(|&other| other == intervals)
        {
            self.finalized_keys.remove(&intervals);
        }
    }

    /// Finds the next game after the anchor game and advances the anchor root if it is ready.
    pub async fn poll<T: TxManager>(
        &mut self,
        verifier_client: &dyn AggregateVerifierClient,
        submitter: &ChallengeSubmitter<T>,
        cancel: &CancellationToken,
    ) {
        let Some(anchor_res) =
            cancel.run_until_cancelled(self.anchor_registry_client.anchor_snapshot()).await
        else {
            return;
        };
        let anchor = match anchor_res {
            Ok(anchor) => anchor,
            Err(e) => {
                warn!(error = %e, "failed to read anchor snapshot for anchor update");
                return;
            }
        };

        if self.cached_anchor != Some(anchor) {
            self.reset_anchor_cache(Some(anchor));
        }

        let parent = if anchor.anchor_game == Address::ZERO {
            self.anchor_state_registry_address
        } else {
            anchor.anchor_game
        };
        let mut finalized_l2_block: Option<Option<u64>> = None;
        let mut tick_keys: HashMap<(u64, u64), Option<GameLookupKey>> = HashMap::new();
        let game_types = self.game_types.clone();

        for game_type in game_types {
            if cancel.is_cancelled() {
                return;
            }
            let Some(next_game) = cancel
                .run_until_cancelled(self.resolve_next_game(
                    verifier_client,
                    anchor,
                    parent,
                    game_type,
                    &mut finalized_l2_block,
                    &mut tick_keys,
                ))
                .await
            else {
                return;
            };
            let Some(game_address) = next_game else {
                continue;
            };

            if self.skipped_games.contains(&game_address) {
                continue;
            }

            let Some(status_res) =
                cancel.run_until_cancelled(verifier_client.status(game_address)).await
            else {
                return;
            };
            match status_res {
                Ok(GameStatus::DefenderWins) => {}
                Ok(GameStatus::InProgress) => {
                    debug!(game_type, game = %game_address, "anchor update waiting for next game");
                    continue;
                }
                Ok(status) => {
                    debug!(
                        game_type,
                        game = %game_address,
                        status = %status,
                        "next game cannot update anchor"
                    );
                    self.invalidate_game_type(game_type);
                    continue;
                }
                Err(e) => {
                    warn!(
                        game_type,
                        game = %game_address,
                        error = %e,
                        "failed to read next game status for anchor update"
                    );
                    continue;
                }
            }

            match self.try_update(game_address, verifier_client, submitter, cancel).await {
                AnchorUpdateOutcome::Continue => {}
                AnchorUpdateOutcome::SkipGame => {
                    self.skipped_games.insert(game_address);
                }
                AnchorUpdateOutcome::Stop => break,
                AnchorUpdateOutcome::ResetAnchor => {
                    self.reset_anchor_cache(None);
                    break;
                }
            }
        }
    }

    async fn resolve_next_game(
        &mut self,
        verifier_client: &dyn AggregateVerifierClient,
        anchor: AnchorSnapshot,
        parent: Address,
        game_type: u32,
        finalized_l2_block: &mut Option<Option<u64>>,
        tick_keys: &mut HashMap<(u64, u64), Option<GameLookupKey>>,
    ) -> Option<Address> {
        if let Some(key) = self.confirmed_key(game_type).cloned() {
            return match self.lookup_game(game_type, &key, parent).await {
                Ok(Some(address)) => Some(address),
                Ok(None) => {
                    self.invalidate_game_type(game_type);
                    None
                }
                Err(_) => None,
            };
        }

        let intervals = self.resolve_intervals(verifier_client, anchor, game_type).await?;
        let (key, finalized) = match self.finalized_keys.get(&intervals).cloned() {
            Some(key) => (key, true),
            None => {
                // Read before computing output roots so a cached entry only covers L2 blocks
                // that were already finalized when their roots were read, never blocks
                // finalized on a fork mid-poll.
                let finalized_head = match *finalized_l2_block {
                    Some(head) => head,
                    None => {
                        let head = self.finalized_l2_block().await;
                        *finalized_l2_block = Some(head);
                        head
                    }
                };
                let key = match tick_keys.get(&intervals) {
                    Some(cached) => cached.clone()?,
                    None => {
                        let computed = self.compute_lookup_key(anchor, parent, intervals).await;
                        tick_keys.insert(intervals, computed.clone());
                        computed?
                    }
                };
                let finalized = finalized_head.is_some_and(|head| key.target_block <= head);
                (key, finalized)
            }
        };

        match self.lookup_game(game_type, &key, parent).await {
            Ok(Some(address)) => {
                if finalized {
                    self.confirm_key(game_type, intervals, key);
                }
                Some(address)
            }
            Ok(None) | Err(_) => None,
        }
    }

    async fn resolve_intervals(
        &mut self,
        verifier_client: &dyn AggregateVerifierClient,
        anchor: AnchorSnapshot,
        game_type: u32,
    ) -> Option<(u64, u64)> {
        // Resolved from the anchor block, which is where the next game's range starts:
        // the verifier switches to a shorter cadence at the Denim activation block, so a
        // pair cached at startup silently stops matching any game past the boundary.
        //
        // Known limitation: this reads the factory's *current* implementation, but the
        // successor game may already exist and have been created with an older pair. Across a
        // `setImplementation` that changes the pair the keyed lookup never matches and the
        // anchor stalls at "next anchor game not found", which a restart no longer clears.
        // Denim itself does not trigger it (the pair is a function of the starting block,
        // not of which implementation is current). Fix by scanning the factory from the
        // anchor index when the keyed lookup misses, if it ever bites.
        let interval_source = match self.factory_client.game_impls(game_type).await {
            Ok(Address::ZERO) => {
                if !self.anchor_matches_game_type(verifier_client, anchor, game_type).await {
                    debug!(game_type, "skipping anchor lookup for unregistered game type");
                    return None;
                }
                anchor.anchor_game
            }
            Ok(address) => address,
            Err(e) => {
                warn!(game_type, error = %e, "failed to resolve anchor update implementation");
                return None;
            }
        };

        match verifier_client
            .read_intervals_for_starting_block(interval_source, anchor.anchor_root.l2_block_number)
            .await
        {
            Ok(intervals) => Some(intervals),
            Err(e) => {
                warn!(game_type, error = %e, "failed to resolve anchor update intervals");
                None
            }
        }
    }

    async fn anchor_matches_game_type(
        &mut self,
        verifier_client: &dyn AggregateVerifierClient,
        anchor: AnchorSnapshot,
        game_type: u32,
    ) -> bool {
        if anchor.anchor_game == Address::ZERO {
            return false;
        }
        if let Some(cached_gt) = self.cached_anchor_game_type {
            return cached_gt == game_type;
        }
        match verifier_client.game_type(anchor.anchor_game).await {
            Ok(gt) => {
                self.cached_anchor_game_type = Some(gt);
                gt == game_type
            }
            Err(e) => {
                warn!(
                    game_type,
                    anchor_game = %anchor.anchor_game,
                    error = %e,
                    "failed to read anchor game type for retired interval fallback"
                );
                false
            }
        }
    }

    async fn finalized_l2_block(&self) -> Option<u64> {
        match self.output_validator.l2_provider.header_by_number(BlockNumberOrTag::Finalized).await
        {
            Ok(header) => Some(header.number),
            Err(e) => {
                debug!(
                    error = %e,
                    "failed to fetch L2 finalized head; anchor lookup will not be cached"
                );
                None
            }
        }
    }

    async fn compute_lookup_key(
        &self,
        anchor: AnchorSnapshot,
        parent: Address,
        (block_interval, intermediate_block_interval): (u64, u64),
    ) -> Option<GameLookupKey> {
        let blocks = match game_lookup_blocks(
            anchor.anchor_root.l2_block_number,
            block_interval,
            intermediate_block_interval,
        ) {
            Ok(blocks) => blocks,
            Err(e) => {
                warn!(error = %e, "invalid anchor update lookup blocks");
                return None;
            }
        };

        let block_count = blocks.len();
        let mut roots =
            stream::iter(blocks)
                .map(|block| async move {
                    (block, self.output_validator.compute_output_root(block).await)
                })
                .buffered(OutputValidator::<dyn L2Provider>::VALIDATION_CONCURRENCY);

        let mut intermediate_roots = Vec::with_capacity(block_count);
        while let Some((block, result)) = roots.next().await {
            match result {
                Ok(root) => intermediate_roots.push(root),
                Err(e) => {
                    debug!(block, error = %e, "anchor update waiting for output root");
                    return None;
                }
            }
        }

        match game_lookup_key(
            anchor.anchor_root.l2_block_number,
            parent,
            block_interval,
            intermediate_block_interval,
            &intermediate_roots,
        ) {
            Ok(key) => Some(key),
            Err(e) => {
                warn!(error = %e, "failed to build anchor update game lookup key");
                None
            }
        }
    }

    async fn lookup_game(
        &self,
        game_type: u32,
        key: &GameLookupKey,
        parent: Address,
    ) -> Result<Option<Address>, ContractError> {
        match self.factory_client.games(game_type, key.root_claim, key.extra_data.clone()).await {
            Ok(Address::ZERO) => {
                debug!(
                    game_type,
                    target_block = key.target_block,
                    parent = %parent,
                    output_root = %key.root_claim,
                    "next anchor game not found"
                );
                Ok(None)
            }
            Ok(address) => Ok(Some(address)),
            Err(e) => {
                warn!(
                    game_type,
                    target_block = key.target_block,
                    parent = %parent,
                    output_root = %key.root_claim,
                    error = %e,
                    "failed to look up next anchor game"
                );
                Err(e)
            }
        }
    }

    async fn preflight_update(
        &self,
        game_address: Address,
        verifier_client: &dyn AggregateVerifierClient,
    ) -> Result<(Address, u64), AnchorUpdateOutcome> {
        let asr_address = match verifier_client.anchor_state_registry(game_address).await {
            Ok(address) => address,
            Err(e) => {
                warn!(game = %game_address, error = %e, "failed to read anchor registry for game");
                return Err(AnchorUpdateOutcome::Continue);
            }
        };

        if asr_address != self.anchor_state_registry_address {
            warn!(
                game = %game_address,
                game_asr = %asr_address,
                expected_asr = %self.anchor_state_registry_address,
                "skipping anchor update for game pointing to unexpected anchor registry"
            );
            ChallengerMetrics::anchor_update_tx_outcome_total(ChallengerMetrics::STATUS_SKIPPED)
                .increment(1);
            return Err(AnchorUpdateOutcome::SkipGame);
        }

        match verifier_client.is_game_finalized(asr_address, game_address).await {
            Ok(true) => {}
            Ok(false) => {
                debug!(game = %game_address, asr = %asr_address, "anchor update waiting for finality");
                return Err(AnchorUpdateOutcome::Continue);
            }
            Err(e) => {
                warn!(game = %game_address, asr = %asr_address, error = %e, "failed to read game finality for anchor update");
                return Err(AnchorUpdateOutcome::Continue);
            }
        }

        let preflight = match verifier_client.anchor_preflight(asr_address, game_address).await {
            Ok(preflight) => preflight,
            Err(e) => {
                warn!(game = %game_address, asr = %asr_address, error = %e, "failed to read anchor preflight");
                return Err(AnchorUpdateOutcome::Continue);
            }
        };

        if preflight.permanently_ineligible() {
            // Later games are keyed from their parent game, so re-running the same-anchor lookup
            // would rediscover this game. External anchor advancement is required to move past it.
            info!(
                game = %game_address,
                asr = %asr_address,
                blacklisted = preflight.blacklisted,
                retired = preflight.retired,
                "skipping permanently ineligible anchor update"
            );
            ChallengerMetrics::anchor_update_tx_outcome_total(ChallengerMetrics::STATUS_SKIPPED)
                .increment(1);
            return Err(AnchorUpdateOutcome::SkipGame);
        }

        if preflight.paused {
            debug!(game = %game_address, asr = %asr_address, "anchor registry is paused");
            return Err(AnchorUpdateOutcome::Stop);
        }
        if !preflight.respected {
            debug!(
                game = %game_address,
                asr = %asr_address,
                "anchor update waiting for respected game type"
            );
            return Err(AnchorUpdateOutcome::Continue);
        }

        let game_info = match verifier_client.game_info(game_address).await {
            Ok(info) => info,
            Err(e) => {
                warn!(game = %game_address, asr = %asr_address, error = %e, "failed to read game info for anchor update");
                return Err(AnchorUpdateOutcome::Continue);
            }
        };

        if game_info.l2_block_number <= preflight.anchor_root.l2_block_number {
            info!(
                game = %game_address,
                asr = %asr_address,
                game_l2_block = game_info.l2_block_number,
                anchor_l2_block = preflight.anchor_root.l2_block_number,
                "skipping stale anchor update"
            );
            ChallengerMetrics::anchor_update_tx_outcome_total(ChallengerMetrics::STATUS_SKIPPED)
                .increment(1);
            return Err(AnchorUpdateOutcome::ResetAnchor);
        }

        Ok((asr_address, game_info.l2_block_number))
    }

    async fn try_update<T: TxManager>(
        &self,
        game_address: Address,
        verifier_client: &dyn AggregateVerifierClient,
        submitter: &ChallengeSubmitter<T>,
        cancel: &CancellationToken,
    ) -> AnchorUpdateOutcome {
        let Some(preflight) =
            cancel.run_until_cancelled(self.preflight_update(game_address, verifier_client)).await
        else {
            return AnchorUpdateOutcome::Stop;
        };
        let (asr_address, l2_block_number) = match preflight {
            Ok(ready) => ready,
            Err(outcome) => return outcome,
        };

        if cancel.is_cancelled() {
            return AnchorUpdateOutcome::Stop;
        }

        let calldata = encode_set_anchor_state_calldata(game_address);
        match submitter.send_bond_tx(game_address, asr_address, calldata).await {
            Ok(tx_hash) => {
                info!(
                    game = %game_address,
                    asr = %asr_address,
                    tx_hash = %tx_hash,
                    "anchor state registry updated"
                );
                ChallengerMetrics::anchor_update_tx_outcome_total(
                    ChallengerMetrics::STATUS_SUCCESS,
                )
                .increment(1);
                ChallengerMetrics::anchor_l2_block_number().set(l2_block_number as f64);
                AnchorUpdateOutcome::ResetAnchor
            }
            Err(e) if e.is_shutdown_channel_closed(cancel) => AnchorUpdateOutcome::Stop,
            Err(e) => {
                warn!(
                    game = %game_address,
                    asr = %asr_address,
                    error = %e,
                    "anchor update transaction failed"
                );
                ChallengerMetrics::anchor_update_tx_outcome_total(ChallengerMetrics::STATUS_ERROR)
                    .increment(1);
                AnchorUpdateOutcome::Stop
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, sync::Arc, time::Duration};

    use alloy_eips::BlockNumberOrTag;
    use alloy_primitives::B256;
    use base_protocol::OutputRoot;
    #[cfg(feature = "metrics")]
    use base_tx_manager::TxManagerError;
    use base_tx_manager::test_utils::MockTxManager;
    #[cfg(feature = "metrics")]
    use metrics_util::{
        MetricKind,
        debugging::{DebugValue, DebuggingRecorder},
    };

    use super::*;
    #[cfg(feature = "metrics")]
    use crate::test_utils::CancellingTxManager;
    use crate::test_utils::{
        MockAggregateVerifier, MockAnchorStateRegistry, MockDisputeGameFactory, MockGameState,
        MockL2Provider, addr, build_test_header_and_account, mock_state,
    };

    const ASR_ADDRESS: Address = Address::new([0xAA; 20]);
    const GAME_TYPE: u32 = 1;
    const BLOCK_INTERVAL: u64 = 100;
    const INTERMEDIATE_BLOCK_INTERVAL: u64 = 100;
    const FAST_ACTIVATION_BLOCK: u64 = 200;
    const FAST_BLOCK_INTERVAL: u64 = 50;
    const FAST_INTERMEDIATE_BLOCK_INTERVAL: u64 = 25;

    fn insert_l2_block_with_salt(l2: &MockL2Provider, block: u64, salt: u8) -> B256 {
        let storage_hash = B256::repeat_byte(salt);
        let (header, account) = build_test_header_and_account(block, storage_hash);
        let output_root =
            OutputRoot::from_parts(header.state_root, storage_hash, header.hash_slow()).hash();
        l2.insert_block(block, header, account);
        output_root
    }

    fn insert_l2_block(l2: &MockL2Provider, block: u64) -> B256 {
        insert_l2_block_with_salt(l2, block, block as u8)
    }

    fn insert_next_game(
        factory: &MockDisputeGameFactory,
        parent: Address,
        output_root: B256,
        game: Address,
    ) {
        let extra_data =
            game_lookup_key(0, parent, BLOCK_INTERVAL, INTERMEDIATE_BLOCK_INTERVAL, &[output_root])
                .unwrap()
                .extra_data;
        factory.insert_uuid_game(GAME_TYPE, output_root, extra_data, game);
    }

    /// The mock verifier resolves the intervals the anchor tests build their games with.
    fn verifier(games: HashMap<Address, MockGameState>) -> MockAggregateVerifier {
        MockAggregateVerifier::new(games)
            .with_intervals(BLOCK_INTERVAL, INTERMEDIATE_BLOCK_INTERVAL)
    }

    fn tx_success(tx_hash: B256) -> base_tx_manager::SendResponse {
        Ok(MockTxManager::receipt_with_status(true, tx_hash))
    }

    fn submitter(
        responses: Vec<base_tx_manager::SendResponse>,
    ) -> (ChallengeSubmitter<MockTxManager>, MockTxManager) {
        let tx_manager = MockTxManager::with_responses(responses);
        (ChallengeSubmitter::new(tx_manager.clone()), tx_manager)
    }

    fn updater(
        factory: Arc<MockDisputeGameFactory>,
        anchor_registry: Arc<MockAnchorStateRegistry>,
        l2: Arc<MockL2Provider>,
    ) -> AnchorUpdater {
        AnchorUpdater::new(
            factory as Arc<dyn DisputeGameFactoryClient>,
            anchor_registry as Arc<dyn AnchorStateRegistryClient>,
            l2 as Arc<dyn L2Provider>,
            ASR_ADDRESS,
            vec![GAME_TYPE],
        )
    }

    #[tokio::test]
    async fn poll_updates_next_defender_win() {
        let game = addr(1);
        let tx_hash = B256::repeat_byte(0xDD);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
        let l2 = MockL2Provider::default();
        let output_root = insert_l2_block(&l2, BLOCK_INTERVAL);
        insert_next_game(&factory, ASR_ADDRESS, output_root, game);
        let mut state = mock_state(GameStatus::DefenderWins, Address::ZERO, 100);
        state.anchor_state_registry = ASR_ADDRESS;

        let verifier = verifier(HashMap::from([(game, state)]));
        let (submitter, tx_manager) = submitter(vec![tx_success(tx_hash)]);
        let mut updater = updater(factory, anchor_registry, Arc::new(l2));

        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;

        let calls = tx_manager.recorded_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tx_data, encode_set_anchor_state_calldata(game));
        assert_eq!(calls[0].to.unwrap(), ASR_ADDRESS);
    }

    #[tokio::test]
    async fn poll_waits_for_in_progress_next_game() {
        let game = addr(1);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
        let l2 = MockL2Provider::default();
        let output_root = insert_l2_block(&l2, BLOCK_INTERVAL);
        insert_next_game(&factory, ASR_ADDRESS, output_root, game);
        let state = mock_state(GameStatus::InProgress, Address::ZERO, 100);

        let verifier = verifier(HashMap::from([(game, state)]));
        let (submitter, tx_manager) = submitter(vec![]);
        let mut updater = updater(factory, anchor_registry, Arc::new(l2));

        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;

        assert!(tx_manager.recorded_calls().is_empty());
    }

    #[tokio::test]
    async fn poll_reuses_finalized_lookup_key_and_skips_l2_and_interval_reads() {
        let game = addr(1);
        let tx_hash = B256::repeat_byte(0xDD);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
        let l2 = Arc::new(MockL2Provider::default());
        let output_root = insert_l2_block(&l2, BLOCK_INTERVAL);
        l2.set_finalized_block(Some(BLOCK_INTERVAL));
        insert_next_game(&factory, ASR_ADDRESS, output_root, game);
        let state = mock_state(GameStatus::InProgress, Address::ZERO, BLOCK_INTERVAL);

        let verifier = verifier(HashMap::from([(game, state.clone())]));
        let (submitter, tx_manager) = submitter(vec![tx_success(tx_hash)]);
        let mut updater = updater(Arc::clone(&factory), anchor_registry, Arc::clone(&l2));

        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        let headers_after_poll1 = l2.header_request_count();
        let proofs_after_poll1 = l2.proof_request_count();
        let intervals_after_poll1 = verifier.interval_read_count();
        let games_after_poll1 = factory.games_read_count();
        assert!(tx_manager.recorded_calls().is_empty());

        let mut resolved_state = state;
        resolved_state.status = GameStatus::DefenderWins;
        resolved_state.anchor_state_registry = ASR_ADDRESS;
        verifier.update_game(game, resolved_state);

        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;

        assert_eq!(l2.header_request_count(), headers_after_poll1);
        assert_eq!(l2.proof_request_count(), proofs_after_poll1);
        assert_eq!(verifier.interval_read_count(), intervals_after_poll1);
        assert_eq!(factory.games_read_count(), games_after_poll1 + 1);
        let calls = tx_manager.recorded_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tx_data, encode_set_anchor_state_calldata(game));
    }

    #[tokio::test]
    async fn poll_clears_cached_lookup_key_after_successful_update() {
        let game = addr(1);
        let tx_hash = B256::repeat_byte(0xDD);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
        let l2 = Arc::new(MockL2Provider::default());
        let output_root = insert_l2_block(&l2, BLOCK_INTERVAL);
        l2.set_finalized_block(Some(BLOCK_INTERVAL));
        insert_next_game(&factory, ASR_ADDRESS, output_root, game);
        let mut state = mock_state(GameStatus::DefenderWins, Address::ZERO, BLOCK_INTERVAL);
        state.anchor_state_registry = ASR_ADDRESS;

        let verifier = verifier(HashMap::from([(game, state)]));
        let (submitter, tx_manager) = submitter(vec![tx_success(tx_hash), tx_success(tx_hash)]);
        let mut updater = updater(Arc::clone(&factory), anchor_registry, Arc::clone(&l2));

        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        let headers_after_poll1 = l2.header_request_count();
        let intervals_after_poll1 = verifier.interval_read_count();
        factory.uuid_games.lock().unwrap().clear();
        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;

        assert!(l2.header_request_count() > headers_after_poll1);
        assert!(verifier.interval_read_count() > intervals_after_poll1);
        let calls = tx_manager.recorded_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tx_data, encode_set_anchor_state_calldata(game));
    }

    #[tokio::test]
    async fn poll_stops_at_challenger_wins_next_game() {
        let challenger_win = addr(10);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
        let l2 = Arc::new(MockL2Provider::default());
        let output_root = insert_l2_block(&l2, BLOCK_INTERVAL);
        l2.set_finalized_block(Some(BLOCK_INTERVAL));
        insert_next_game(&factory, ASR_ADDRESS, output_root, challenger_win);

        let verifier = verifier(HashMap::from([(
            challenger_win,
            mock_state(GameStatus::ChallengerWins, Address::ZERO, BLOCK_INTERVAL),
        )]));
        let (submitter, tx_manager) = submitter(vec![]);
        let mut updater = updater(Arc::clone(&factory), anchor_registry, Arc::clone(&l2));

        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        let headers_after_poll1 = l2.header_request_count();
        let intervals_after_poll1 = verifier.interval_read_count();
        factory.uuid_games.lock().unwrap().clear();
        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;

        assert!(l2.header_request_count() > headers_after_poll1);
        assert!(verifier.interval_read_count() > intervals_after_poll1);
        assert!(tx_manager.recorded_calls().is_empty());
        assert_eq!(verifier.status_read_count(challenger_win), 1);
    }

    #[tokio::test]
    async fn poll_starts_after_current_anchor_game() {
        let anchor_game = addr(10);
        let next_game = addr(11);
        let tx_hash = B256::repeat_byte(0xDD);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(anchor_game));
        let l2 = MockL2Provider::default();
        let output_root = insert_l2_block(&l2, BLOCK_INTERVAL);
        insert_next_game(&factory, anchor_game, output_root, next_game);
        let mut next_state = mock_state(GameStatus::DefenderWins, Address::ZERO, 200);
        next_state.anchor_state_registry = ASR_ADDRESS;

        let verifier = verifier(HashMap::from([
            (anchor_game, mock_state(GameStatus::DefenderWins, Address::ZERO, 100)),
            (next_game, next_state),
        ]));
        let (submitter, tx_manager) = submitter(vec![tx_success(tx_hash)]);
        let mut updater = updater(factory, anchor_registry, Arc::new(l2));

        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;

        let calls = tx_manager.recorded_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tx_data, encode_set_anchor_state_calldata(next_game));
    }

    #[tokio::test]
    async fn poll_waits_for_finalized_defender_win() {
        let game = addr(1);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
        let l2 = MockL2Provider::default();
        let output_root = insert_l2_block(&l2, BLOCK_INTERVAL);
        insert_next_game(&factory, ASR_ADDRESS, output_root, game);
        let mut state = mock_state(GameStatus::DefenderWins, Address::ZERO, 100);
        state.anchor_state_registry = ASR_ADDRESS;
        state.is_finalized = false;

        let verifier = verifier(HashMap::from([(game, state)]));
        let (submitter, tx_manager) = submitter(vec![]);
        let mut updater = updater(factory, anchor_registry, Arc::new(l2));

        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;

        assert!(tx_manager.recorded_calls().is_empty());
    }

    #[tokio::test]
    async fn poll_finds_next_game_built_with_fast_intervals() {
        // The anchor sits exactly at the Denim activation block, so the next game
        // spans FAST_BLOCK_INTERVAL and carries two intermediate roots instead of
        // one. Its UUID is only reproducible with the post-activation pair.
        let game = addr(1);
        let tx_hash = B256::repeat_byte(0xDD);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
        anchor_registry.snapshot.lock().unwrap().anchor_root.l2_block_number =
            FAST_ACTIVATION_BLOCK;

        let l2 = MockL2Provider::default();
        let roots: Vec<B256> = (1..=FAST_BLOCK_INTERVAL / FAST_INTERMEDIATE_BLOCK_INTERVAL)
            .map(|i| {
                insert_l2_block(&l2, FAST_ACTIVATION_BLOCK + i * FAST_INTERMEDIATE_BLOCK_INTERVAL)
            })
            .collect();
        // Present so the slow-cadence run fails on a UUID mismatch rather than on a
        // missing output root.
        insert_l2_block(&l2, FAST_ACTIVATION_BLOCK + BLOCK_INTERVAL);
        let l2 = Arc::new(l2);

        let extra_data = game_lookup_key(
            FAST_ACTIVATION_BLOCK,
            ASR_ADDRESS,
            FAST_BLOCK_INTERVAL,
            FAST_INTERMEDIATE_BLOCK_INTERVAL,
            &roots,
        )
        .unwrap()
        .extra_data;
        factory.insert_uuid_game(GAME_TYPE, *roots.last().unwrap(), extra_data, game);

        let mut state = mock_state(
            GameStatus::DefenderWins,
            Address::ZERO,
            FAST_ACTIVATION_BLOCK + FAST_BLOCK_INTERVAL,
        );
        state.anchor_state_registry = ASR_ADDRESS;
        let games = HashMap::from([(game, state)]);

        let denim_verifier = verifier(games.clone()).with_fast_intervals(
            FAST_ACTIVATION_BLOCK,
            FAST_BLOCK_INTERVAL,
            FAST_INTERMEDIATE_BLOCK_INTERVAL,
        );
        let (denim_submitter, tx_manager) = submitter(vec![tx_success(tx_hash)]);
        let mut denim_updater =
            updater(Arc::clone(&factory), Arc::clone(&anchor_registry), Arc::clone(&l2));
        denim_updater.poll(&denim_verifier, &denim_submitter, &CancellationToken::new()).await;

        let calls = tx_manager.recorded_calls();
        assert_eq!(calls.len(), 1, "anchor should advance to the post-activation game");
        assert_eq!(calls[0].tx_data, encode_set_anchor_state_calldata(game));

        // Same fixture against a verifier that never switches cadence — the pair the
        // old startup-cached updater would have used. It must not find the game.
        let (stale_submitter, tx_manager) = submitter(vec![tx_success(tx_hash)]);
        let mut stale_updater = updater(factory, anchor_registry, l2);
        stale_updater.poll(&verifier(games), &stale_submitter, &CancellationToken::new()).await;

        assert!(
            tx_manager.recorded_calls().is_empty(),
            "slow-cadence intervals build a different UUID, so no game is found"
        );
    }

    #[tokio::test]
    async fn poll_discovers_replacement_immediately_when_reorged_game_loses_bytecode() {
        let stale_game = addr(1);
        let replacement_game = addr(2);
        let tx_hash = B256::repeat_byte(0xDD);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
        let l2 = Arc::new(MockL2Provider::default());
        let output_root = insert_l2_block(&l2, BLOCK_INTERVAL);
        l2.set_finalized_block(Some(BLOCK_INTERVAL));
        insert_next_game(&factory, ASR_ADDRESS, output_root, stale_game);

        let verifier = verifier(HashMap::from([(
            stale_game,
            mock_state(GameStatus::InProgress, Address::ZERO, BLOCK_INTERVAL),
        )]));
        let (submitter, tx_manager) = submitter(vec![tx_success(tx_hash)]);
        let mut updater = updater(Arc::clone(&factory), anchor_registry, Arc::clone(&l2));

        // Poll 1 caches the finalized lookup key while `stale_game` is InProgress.
        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        assert_eq!(verifier.status_read_count(stale_game), 1);
        let headers_after_poll1 = l2.header_request_count();
        let proofs_after_poll1 = l2.proof_request_count();
        let intervals_after_poll1 = verifier.interval_read_count();
        assert!(tx_manager.recorded_calls().is_empty());

        // Simulate an L1 reorg that removes `stale_game` (no bytecode) while the anchor snapshot
        // stays unchanged, and replaces it in the factory with a finalized `DefenderWins` game.
        verifier.games.lock().unwrap().remove(&stale_game);
        insert_next_game(&factory, ASR_ADDRESS, output_root, replacement_game);
        let mut replacement_state =
            mock_state(GameStatus::DefenderWins, Address::ZERO, BLOCK_INTERVAL);
        replacement_state.anchor_state_registry = ASR_ADDRESS;
        verifier.update_game(replacement_game, replacement_state);

        // Poll 2 resolves `replacement_game` immediately via `factory.games` without re-reading
        // L2 roots, resolving intervals, or touching `stale_game` again.
        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        assert_eq!(verifier.status_read_count(stale_game), 1);
        assert_eq!(verifier.status_read_count(replacement_game), 1);
        assert_eq!(l2.header_request_count(), headers_after_poll1);
        assert_eq!(l2.proof_request_count(), proofs_after_poll1);
        assert_eq!(verifier.interval_read_count(), intervals_after_poll1);
        let calls = tx_manager.recorded_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tx_data, encode_set_anchor_state_calldata(replacement_game));
        assert_eq!(calls[0].to.unwrap(), ASR_ADDRESS);
    }

    #[tokio::test]
    async fn poll_recovers_from_l2_reorg_when_stale_game_is_nullified_in_progress() {
        let stale_game = addr(1);
        let replacement_game = addr(2);
        let tx_hash = B256::repeat_byte(0xDD);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
        let l2 = Arc::new(MockL2Provider::default());
        // L2 finalized head is behind the target block so roots are still unfinalized.
        insert_l2_block(&l2, BLOCK_INTERVAL - 1);
        l2.set_finalized_block(Some(BLOCK_INTERVAL - 1));
        let reorged_root = insert_l2_block_with_salt(&l2, BLOCK_INTERVAL, 0x11);
        insert_next_game(&factory, ASR_ADDRESS, reorged_root, stale_game);

        // Stale game stays deployed on L1 and is nullified (zeroed provers, InProgress forever).
        let mut stale_state = mock_state(GameStatus::InProgress, Address::ZERO, BLOCK_INTERVAL);
        stale_state.tee_prover = Address::ZERO;
        let verifier = verifier(HashMap::from([(stale_game, stale_state)]));
        let (submitter, tx_manager) = submitter(vec![tx_success(tx_hash)]);
        let mut updater = updater(Arc::clone(&factory), anchor_registry, Arc::clone(&l2));

        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        assert!(tx_manager.recorded_calls().is_empty());
        let poll1_requests = l2.header_requests.lock().unwrap().clone();
        let finalized_pos = poll1_requests
            .iter()
            .position(|b| *b == BlockNumberOrTag::Finalized)
            .expect("poll must read L2 finalized head before computing output roots");
        let block_pos = poll1_requests
            .iter()
            .position(|b| *b == BlockNumberOrTag::Number(BLOCK_INTERVAL))
            .expect("poll must read target block header");
        assert!(
            finalized_pos < block_pos,
            "finalized head must be read before target block header: {poll1_requests:?}"
        );

        // L2 reorgs block 100 to canonical root R2; stale_game remains InProgress on L1 while
        // canonical replacement_game resolves DefenderWins.
        let canonical_root = insert_l2_block_with_salt(&l2, BLOCK_INTERVAL, 0x22);
        assert_ne!(canonical_root, reorged_root);
        insert_next_game(&factory, ASR_ADDRESS, canonical_root, replacement_game);
        let mut replacement_state =
            mock_state(GameStatus::DefenderWins, Address::ZERO, BLOCK_INTERVAL);
        replacement_state.anchor_state_registry = ASR_ADDRESS;
        verifier.update_game(replacement_game, replacement_state);

        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;

        let calls = tx_manager.recorded_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tx_data, encode_set_anchor_state_calldata(replacement_game));
        assert_eq!(calls[0].to.unwrap(), ASR_ADDRESS);
    }

    #[tokio::test]
    async fn poll_recovers_from_l1_reorg_with_create_address_reuse() {
        let stale_game = addr(1);
        let replacement_game = addr(2);
        let tx_hash = B256::repeat_byte(0xDD);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
        let l2 = Arc::new(MockL2Provider::default());
        let output_root = insert_l2_block(&l2, BLOCK_INTERVAL);
        l2.set_finalized_block(Some(BLOCK_INTERVAL));
        insert_next_game(&factory, ASR_ADDRESS, output_root, stale_game);

        let verifier = verifier(HashMap::from([(
            stale_game,
            mock_state(GameStatus::InProgress, Address::ZERO, BLOCK_INTERVAL),
        )]));
        let (submitter, tx_manager) = submitter(vec![tx_success(tx_hash)]);
        let mut updater = updater(Arc::clone(&factory), anchor_registry, Arc::clone(&l2));

        // Poll 1 caches the finalized lookup key while stale_game is InProgress.
        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        assert_eq!(verifier.status_read_count(stale_game), 1);
        let headers_after_poll1 = l2.header_request_count();
        let proofs_after_poll1 = l2.proof_request_count();
        let intervals_after_poll1 = verifier.interval_read_count();

        // L1 reorg: CREATE nonce reuse deploys a different valid InProgress game at stale_game
        // (status still returns Ok(InProgress), never Err), while the canonical game deploys at
        // replacement_game and resolves DefenderWins.
        insert_next_game(&factory, ASR_ADDRESS, output_root, replacement_game);
        let mut replacement_state =
            mock_state(GameStatus::DefenderWins, Address::ZERO, BLOCK_INTERVAL);
        replacement_state.anchor_state_registry = ASR_ADDRESS;
        verifier.update_game(replacement_game, replacement_state);

        // Poll 2 re-queries factory.games with the cached finalized key, immediately resolves
        // replacement_game without touching stale_game or re-reading L2/intervals, and updates.
        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        assert_eq!(verifier.status_read_count(stale_game), 1);
        assert_eq!(verifier.status_read_count(replacement_game), 1);
        assert_eq!(l2.header_request_count(), headers_after_poll1);
        assert_eq!(l2.proof_request_count(), proofs_after_poll1);
        assert_eq!(verifier.interval_read_count(), intervals_after_poll1);
        let calls = tx_manager.recorded_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tx_data, encode_set_anchor_state_calldata(replacement_game));
        assert_eq!(calls[0].to.unwrap(), ASR_ADDRESS);
    }

    #[tokio::test]
    async fn poll_clears_cached_lookup_key_when_factory_returns_zero_address() {
        let stale_game = addr(1);
        let replacement_game = addr(2);
        let tx_hash = B256::repeat_byte(0xDD);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
        let l2 = Arc::new(MockL2Provider::default());
        let output_root = insert_l2_block(&l2, BLOCK_INTERVAL);
        l2.set_finalized_block(Some(BLOCK_INTERVAL));
        insert_next_game(&factory, ASR_ADDRESS, output_root, stale_game);

        let mut stale_state = mock_state(GameStatus::InProgress, Address::ZERO, BLOCK_INTERVAL);
        stale_state.anchor_state_registry = ASR_ADDRESS;
        let verifier = verifier(HashMap::from([(stale_game, stale_state.clone())]));
        let (submitter, tx_manager) = submitter(vec![tx_success(tx_hash)]);
        let mut updater = updater(Arc::clone(&factory), anchor_registry, Arc::clone(&l2));

        // Poll 1 caches the finalized lookup key.
        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        let headers_after_poll1 = l2.header_request_count();
        let intervals_after_poll1 = verifier.interval_read_count();

        // L1 reorg removes the game from the factory (returns Address::ZERO). Even if stale_game
        // looks DefenderWins, poll 2 must not use it and must evict the cached lookup key.
        factory.uuid_games.lock().unwrap().clear();
        stale_state.status = GameStatus::DefenderWins;
        verifier.update_game(stale_game, stale_state);
        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        assert!(tx_manager.recorded_calls().is_empty());

        // Once a replacement game is created, poll 3 re-resolves intervals/L2 roots (picking up
        // any pre-creation setImplementation changes) and updates the anchor.
        insert_next_game(&factory, ASR_ADDRESS, output_root, replacement_game);
        let mut replacement_state =
            mock_state(GameStatus::DefenderWins, Address::ZERO, BLOCK_INTERVAL);
        replacement_state.anchor_state_registry = ASR_ADDRESS;
        verifier.update_game(replacement_game, replacement_state);
        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;

        assert!(l2.header_request_count() > headers_after_poll1);
        assert!(verifier.interval_read_count() > intervals_after_poll1);
        let calls = tx_manager.recorded_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tx_data, encode_set_anchor_state_calldata(replacement_game));
    }

    #[tokio::test]
    async fn poll_recovers_from_reorg_after_defender_wins() {
        let stale_game = addr(1);
        let replacement_game = addr(2);
        let tx_hash_fail = B256::repeat_byte(0xCC);
        let tx_hash_ok = B256::repeat_byte(0xDD);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
        let l2 = Arc::new(MockL2Provider::default());
        let output_root = insert_l2_block(&l2, BLOCK_INTERVAL);
        l2.set_finalized_block(Some(BLOCK_INTERVAL));
        insert_next_game(&factory, ASR_ADDRESS, output_root, stale_game);

        let mut stale_state = mock_state(GameStatus::DefenderWins, Address::ZERO, BLOCK_INTERVAL);
        stale_state.anchor_state_registry = ASR_ADDRESS;
        let verifier = verifier(HashMap::from([(stale_game, stale_state)]));
        let (submitter, tx_manager) = submitter(vec![
            Ok(MockTxManager::receipt_with_status(false, tx_hash_fail)),
            tx_success(tx_hash_ok),
        ]);
        let mut updater = updater(Arc::clone(&factory), anchor_registry, Arc::clone(&l2));

        // Poll 1 attempts to update with stale_game, which reverts (e.g. reorged out mid-poll).
        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        assert_eq!(tx_manager.recorded_calls().len(), 1);
        assert_eq!(
            tx_manager.recorded_calls()[0].tx_data,
            encode_set_anchor_state_calldata(stale_game)
        );

        // Factory now points to replacement_game while stale_game still appears DefenderWins.
        insert_next_game(&factory, ASR_ADDRESS, output_root, replacement_game);
        let mut replacement_state =
            mock_state(GameStatus::DefenderWins, Address::ZERO, BLOCK_INTERVAL);
        replacement_state.anchor_state_registry = ASR_ADDRESS;
        verifier.update_game(replacement_game, replacement_state);

        // Poll 2 resolves replacement_game from the factory and submits setAnchorState for it.
        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        let calls = tx_manager.recorded_calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1].tx_data, encode_set_anchor_state_calldata(replacement_game));
        assert_eq!(calls[1].to.unwrap(), ASR_ADDRESS);
    }

    #[tokio::test]
    async fn poll_preserves_finalized_lookup_key_across_transient_l1_errors() {
        let game = addr(1);
        let tx_hash = B256::repeat_byte(0xDD);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
        let l2 = Arc::new(MockL2Provider::default());
        let output_root = insert_l2_block(&l2, BLOCK_INTERVAL);
        l2.set_finalized_block(Some(BLOCK_INTERVAL));
        insert_next_game(&factory, ASR_ADDRESS, output_root, game);

        let mut state = mock_state(GameStatus::InProgress, Address::ZERO, BLOCK_INTERVAL);
        state.anchor_state_registry = ASR_ADDRESS;
        let verifier = verifier(HashMap::from([(game, state.clone())]));
        let (submitter, tx_manager) = submitter(vec![tx_success(tx_hash)]);
        let mut updater = updater(Arc::clone(&factory), anchor_registry, Arc::clone(&l2));

        // Poll 1 caches the finalized lookup key.
        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        let headers_after_poll1 = l2.header_request_count();
        let proofs_after_poll1 = l2.proof_request_count();
        let intervals_after_poll1 = verifier.interval_read_count();
        let games_reads_after_poll1 = factory.games_read_count();

        // Poll 2: transient L1 RPC error on factory.games().
        factory.set_fail_games_transient(true);
        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        factory.set_fail_games_transient(false);
        assert_eq!(factory.games_read_count(), games_reads_after_poll1 + 1);

        // Poll 3: transient L1 RPC error on verifier.status().
        let mut failing_state = state.clone();
        failing_state.status_transient_error = true;
        verifier.update_game(game, failing_state);
        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        assert!(tx_manager.recorded_calls().is_empty());

        // Poll 4: L1 RPC recovers and game is DefenderWins; must update without re-reading L2 or
        // resolving intervals again.
        state.status = GameStatus::DefenderWins;
        verifier.update_game(game, state);
        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;

        assert_eq!(l2.header_request_count(), headers_after_poll1);
        assert_eq!(l2.proof_request_count(), proofs_after_poll1);
        assert_eq!(verifier.interval_read_count(), intervals_after_poll1);
        let calls = tx_manager.recorded_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tx_data, encode_set_anchor_state_calldata(game));
    }

    #[tokio::test]
    async fn poll_does_not_cache_lookup_key_when_initial_factory_lookup_fails() {
        let game = addr(1);
        let tx_hash = B256::repeat_byte(0xDD);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
        let l2 = Arc::new(MockL2Provider::default());
        let output_root = insert_l2_block(&l2, BLOCK_INTERVAL);
        l2.set_finalized_block(Some(BLOCK_INTERVAL));
        insert_next_game(&factory, ASR_ADDRESS, output_root, game);

        let mut state = mock_state(GameStatus::DefenderWins, Address::ZERO, BLOCK_INTERVAL);
        state.anchor_state_registry = ASR_ADDRESS;
        let verifier = verifier(HashMap::from([(game, state)]));
        let (submitter, tx_manager) = submitter(vec![tx_success(tx_hash)]);
        let mut updater = updater(Arc::clone(&factory), anchor_registry, Arc::clone(&l2));

        // Poll 1 computes a finalized key, but the factory lookup fails with a transient L1 error
        // before any proxy address is observed. It must not cache the unconfirmed key.
        factory.set_fail_games_transient(true);
        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        factory.set_fail_games_transient(false);
        let headers_after_poll1 = l2.header_request_count();
        let intervals_after_poll1 = verifier.interval_read_count();
        assert!(tx_manager.recorded_calls().is_empty());

        // Poll 2 must re-read L2 headers and verifier intervals before updating the anchor.
        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        assert!(l2.header_request_count() > headers_after_poll1);
        assert!(verifier.interval_read_count() > intervals_after_poll1);
        let calls = tx_manager.recorded_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tx_data, encode_set_anchor_state_calldata(game));
    }

    #[tokio::test]
    async fn poll_skips_game_with_mismatched_anchor_state_registry() {
        let game = addr(1);
        let other_asr = Address::new([0xBB; 20]);
        let tx_hash = B256::repeat_byte(0xDD);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
        let l2 = Arc::new(MockL2Provider::default());
        let output_root = insert_l2_block(&l2, BLOCK_INTERVAL);
        insert_next_game(&factory, ASR_ADDRESS, output_root, game);
        let mut state = mock_state(GameStatus::DefenderWins, Address::ZERO, BLOCK_INTERVAL);
        state.anchor_state_registry = other_asr;

        let verifier = verifier(HashMap::from([(game, state)]));
        let (submitter, tx_manager) = submitter(vec![tx_success(tx_hash)]);
        let mut updater = updater(factory, anchor_registry, l2);

        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;

        assert!(tx_manager.recorded_calls().is_empty());
        assert_eq!(verifier.game_info_read_count(game), 0);
    }

    #[tokio::test]
    async fn poll_falls_through_unregistered_in_progress_and_unrespected_game_types() {
        let in_progress = addr(1);
        let unrespected = addr(2);
        let winner = addr(3);
        let tx_hash = B256::repeat_byte(0xDD);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        factory.set_game_impl(10, Address::ZERO);
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
        let l2 = Arc::new(MockL2Provider::default());
        let output_root = insert_l2_block(&l2, BLOCK_INTERVAL);
        l2.set_finalized_block(Some(BLOCK_INTERVAL));
        let extra_data = game_lookup_key(
            0,
            ASR_ADDRESS,
            BLOCK_INTERVAL,
            INTERMEDIATE_BLOCK_INTERVAL,
            &[output_root],
        )
        .unwrap()
        .extra_data;
        factory.insert_uuid_game(11, output_root, extra_data.clone(), in_progress);
        factory.insert_uuid_game(12, output_root, extra_data.clone(), unrespected);
        factory.insert_uuid_game(13, output_root, extra_data, winner);

        let mut unrespected_state =
            mock_state(GameStatus::DefenderWins, Address::ZERO, BLOCK_INTERVAL);
        unrespected_state.anchor_state_registry = ASR_ADDRESS;
        unrespected_state.respected = false;
        let mut winner_state = mock_state(GameStatus::DefenderWins, Address::ZERO, BLOCK_INTERVAL);
        winner_state.anchor_state_registry = ASR_ADDRESS;
        let verifier = verifier(HashMap::from([
            (in_progress, mock_state(GameStatus::InProgress, Address::ZERO, BLOCK_INTERVAL)),
            (unrespected, unrespected_state),
            (winner, winner_state),
        ]));
        let (submitter, tx_manager) = submitter(vec![tx_success(tx_hash)]);
        let mut updater = AnchorUpdater::new(
            factory as Arc<dyn DisputeGameFactoryClient>,
            anchor_registry as Arc<dyn AnchorStateRegistryClient>,
            Arc::clone(&l2) as Arc<dyn L2Provider>,
            ASR_ADDRESS,
            vec![10, 11, 12, 13, 13],
        );

        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        let calls = tx_manager.recorded_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tx_data, encode_set_anchor_state_calldata(winner));
        // All active game types share intervals, so L2 output roots are computed once per tick.
        assert_eq!(l2.proof_request_count(), 1);
    }

    #[tokio::test]
    async fn poll_advances_retired_game_type_via_anchor_game_intervals() {
        let anchor_game = addr(10);
        let next_game = addr(11);
        let tx_hash = B256::repeat_byte(0xDD);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        factory.set_game_impl(1, Address::ZERO);
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(anchor_game));
        anchor_registry.snapshot.lock().unwrap().anchor_root.l2_block_number = 100;
        let l2 = Arc::new(MockL2Provider::default());
        let output_root = insert_l2_block(&l2, 200);
        let extra_data = game_lookup_key(
            100,
            anchor_game,
            BLOCK_INTERVAL,
            INTERMEDIATE_BLOCK_INTERVAL,
            &[output_root],
        )
        .unwrap()
        .extra_data;
        factory.insert_uuid_game(1, output_root, extra_data, next_game);

        let mut anchor_state = mock_state(GameStatus::DefenderWins, Address::ZERO, 100);
        anchor_state.game_type = 1;
        let mut next_state = mock_state(GameStatus::DefenderWins, Address::ZERO, 200);
        next_state.game_type = 1;
        next_state.anchor_state_registry = ASR_ADDRESS;
        let verifier =
            verifier(HashMap::from([(anchor_game, anchor_state), (next_game, next_state)]));
        let (submitter, tx_manager) = submitter(vec![tx_success(tx_hash)]);
        let mut updater = AnchorUpdater::new(
            factory as Arc<dyn DisputeGameFactoryClient>,
            anchor_registry as Arc<dyn AnchorStateRegistryClient>,
            l2 as Arc<dyn L2Provider>,
            ASR_ADDRESS,
            vec![1, 2],
        );

        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        let calls = tx_manager.recorded_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tx_data, encode_set_anchor_state_calldata(next_game));
    }

    #[tokio::test]
    async fn poll_stops_tick_on_paused_registry() {
        let paused_game = addr(1);
        let second_game = addr(2);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
        let l2 = Arc::new(MockL2Provider::default());
        let output_root = insert_l2_block(&l2, BLOCK_INTERVAL);
        let extra_data = game_lookup_key(
            0,
            ASR_ADDRESS,
            BLOCK_INTERVAL,
            INTERMEDIATE_BLOCK_INTERVAL,
            &[output_root],
        )
        .unwrap()
        .extra_data;
        factory.insert_uuid_game(1, output_root, extra_data.clone(), paused_game);
        factory.insert_uuid_game(2, output_root, extra_data, second_game);

        let mut paused_state = mock_state(GameStatus::DefenderWins, Address::ZERO, BLOCK_INTERVAL);
        paused_state.anchor_state_registry = ASR_ADDRESS;
        paused_state.paused = true;
        let mut second_state = mock_state(GameStatus::DefenderWins, Address::ZERO, BLOCK_INTERVAL);
        second_state.anchor_state_registry = ASR_ADDRESS;
        let verifier =
            verifier(HashMap::from([(paused_game, paused_state), (second_game, second_state)]));
        let (submitter, tx_manager) = submitter(vec![]);
        let mut updater = AnchorUpdater::new(
            factory as Arc<dyn DisputeGameFactoryClient>,
            anchor_registry as Arc<dyn AnchorStateRegistryClient>,
            l2 as Arc<dyn L2Provider>,
            ASR_ADDRESS,
            vec![1, 2],
        );

        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        assert!(tx_manager.recorded_calls().is_empty());
        assert_eq!(verifier.status_read_count(second_game), 0);
    }

    #[tokio::test]
    async fn poll_reuses_finalized_lookup_key_for_idle_game_type_across_polls() {
        let active_game = addr(1);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
        let l2 = Arc::new(MockL2Provider::default());
        let output_root = insert_l2_block(&l2, BLOCK_INTERVAL);
        l2.set_finalized_block(Some(BLOCK_INTERVAL));
        let extra_data = game_lookup_key(
            0,
            ASR_ADDRESS,
            BLOCK_INTERVAL,
            INTERMEDIATE_BLOCK_INTERVAL,
            &[output_root],
        )
        .unwrap()
        .extra_data;
        // Type 2 (active) has an InProgress game; type 1 (idle) has no game at this anchor.
        factory.insert_uuid_game(2, output_root, extra_data, active_game);

        let verifier = verifier(HashMap::from([(
            active_game,
            mock_state(GameStatus::InProgress, Address::ZERO, BLOCK_INTERVAL),
        )]));
        let (submitter, tx_manager) = submitter(vec![]);
        // List the idle type first to verify reuse does not depend on config order.
        let mut updater = AnchorUpdater::new(
            factory as Arc<dyn DisputeGameFactoryClient>,
            anchor_registry as Arc<dyn AnchorStateRegistryClient>,
            Arc::clone(&l2) as Arc<dyn L2Provider>,
            ASR_ADDRESS,
            vec![1, 2],
        );

        // Poll 1 computes output roots once and caches the finalized key under active type 2.
        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        let headers_after_poll1 = l2.header_request_count();
        let proofs_after_poll1 = l2.proof_request_count();
        assert_eq!(proofs_after_poll1, 1);

        // Poll 2 must reuse type 2's confirmed finalized key for idle type 1 with zero L2 RPCs.
        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        assert_eq!(l2.header_request_count(), headers_after_poll1);
        assert_eq!(l2.proof_request_count(), proofs_after_poll1);
        assert!(tx_manager.recorded_calls().is_empty());
    }

    #[tokio::test]
    async fn poll_skips_permanently_ineligible_game_and_advances_later_game_type() {
        let blacklisted = addr(1);
        let winner = addr(2);
        let tx_hash = B256::repeat_byte(0xDD);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
        let l2 = Arc::new(MockL2Provider::default());
        let output_root = insert_l2_block(&l2, BLOCK_INTERVAL);
        l2.set_finalized_block(Some(BLOCK_INTERVAL));
        let extra_data = game_lookup_key(
            0,
            ASR_ADDRESS,
            BLOCK_INTERVAL,
            INTERMEDIATE_BLOCK_INTERVAL,
            &[output_root],
        )
        .unwrap()
        .extra_data;
        factory.insert_uuid_game(1, output_root, extra_data.clone(), blacklisted);
        factory.insert_uuid_game(2, output_root, extra_data, winner);

        let mut blacklisted_state =
            mock_state(GameStatus::DefenderWins, Address::ZERO, BLOCK_INTERVAL);
        blacklisted_state.anchor_state_registry = ASR_ADDRESS;
        blacklisted_state.blacklisted = true;
        let mut winner_state = mock_state(GameStatus::DefenderWins, Address::ZERO, BLOCK_INTERVAL);
        winner_state.anchor_state_registry = ASR_ADDRESS;
        let verifier =
            verifier(HashMap::from([(blacklisted, blacklisted_state), (winner, winner_state)]));
        let (submitter, tx_manager) = submitter(vec![tx_success(tx_hash)]);
        let mut updater = AnchorUpdater::new(
            factory as Arc<dyn DisputeGameFactoryClient>,
            anchor_registry as Arc<dyn AnchorStateRegistryClient>,
            l2 as Arc<dyn L2Provider>,
            ASR_ADDRESS,
            vec![1, 2],
        );

        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        let calls = tx_manager.recorded_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tx_data, encode_set_anchor_state_calldata(winner));
    }

    #[tokio::test]
    async fn poll_caches_skipped_proxy_and_observes_factory_replacement() {
        let blacklisted = addr(1);
        let replacement = addr(2);
        let tx_hash = B256::repeat_byte(0xDD);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
        let l2 = Arc::new(MockL2Provider::default());
        let output_root = insert_l2_block(&l2, BLOCK_INTERVAL);
        l2.set_finalized_block(Some(BLOCK_INTERVAL));
        let extra_data = game_lookup_key(
            0,
            ASR_ADDRESS,
            BLOCK_INTERVAL,
            INTERMEDIATE_BLOCK_INTERVAL,
            &[output_root],
        )
        .unwrap()
        .extra_data;
        factory.insert_uuid_game(1, output_root, extra_data.clone(), blacklisted);

        let mut blacklisted_state =
            mock_state(GameStatus::DefenderWins, Address::ZERO, BLOCK_INTERVAL);
        blacklisted_state.anchor_state_registry = ASR_ADDRESS;
        blacklisted_state.blacklisted = true;
        let mut replacement_state =
            mock_state(GameStatus::DefenderWins, Address::ZERO, BLOCK_INTERVAL);
        replacement_state.anchor_state_registry = ASR_ADDRESS;
        let verifier = verifier(HashMap::from([
            (blacklisted, blacklisted_state),
            (replacement, replacement_state),
        ]));
        let (submitter, tx_manager) = submitter(vec![tx_success(tx_hash)]);
        let mut updater = AnchorUpdater::new(
            Arc::clone(&factory) as Arc<dyn DisputeGameFactoryClient>,
            anchor_registry as Arc<dyn AnchorStateRegistryClient>,
            Arc::clone(&l2) as Arc<dyn L2Provider>,
            ASR_ADDRESS,
            vec![1],
        );

        // Poll 1 observes the finalized blacklisted proxy and skips it.
        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        let headers_after_poll1 = l2.header_request_count();
        assert_eq!(verifier.status_read_count(blacklisted), 1);

        // Poll 2 reuses the confirmed finalized key (0 L2 reads) and skips the blacklisted proxy
        // without re-reading its status.
        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        assert_eq!(l2.header_request_count(), headers_after_poll1);
        assert_eq!(verifier.status_read_count(blacklisted), 1);
        assert!(tx_manager.recorded_calls().is_empty());

        // Poll 3: if an L1 reorg replaces the proxy at the same UUID, the updater observes it.
        factory.insert_uuid_game(1, output_root, extra_data, replacement);
        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        let calls = tx_manager.recorded_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tx_data, encode_set_anchor_state_calldata(replacement));
    }

    #[tokio::test]
    async fn poll_keeps_shared_finalized_key_when_other_type_resolves_challenger_wins() {
        let challenger_win = addr(1);
        let active_game = addr(2);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
        let l2 = Arc::new(MockL2Provider::default());
        let output_root = insert_l2_block(&l2, BLOCK_INTERVAL);
        l2.set_finalized_block(Some(BLOCK_INTERVAL));
        let extra_data = game_lookup_key(
            0,
            ASR_ADDRESS,
            BLOCK_INTERVAL,
            INTERMEDIATE_BLOCK_INTERVAL,
            &[output_root],
        )
        .unwrap()
        .extra_data;
        factory.insert_uuid_game(1, output_root, extra_data.clone(), challenger_win);
        factory.insert_uuid_game(2, output_root, extra_data, active_game);

        let verifier = verifier(HashMap::from([
            (challenger_win, mock_state(GameStatus::InProgress, Address::ZERO, BLOCK_INTERVAL)),
            (active_game, mock_state(GameStatus::InProgress, Address::ZERO, BLOCK_INTERVAL)),
        ]));
        let (submitter, tx_manager) = submitter(vec![]);
        let mut updater = AnchorUpdater::new(
            Arc::clone(&factory) as Arc<dyn DisputeGameFactoryClient>,
            anchor_registry as Arc<dyn AnchorStateRegistryClient>,
            Arc::clone(&l2) as Arc<dyn L2Provider>,
            ASR_ADDRESS,
            vec![1, 2, 3],
        );

        // Poll 1: types 1 and 2 confirm the shared finalized key; idle type 3 reuses it.
        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        let headers_after_poll1 = l2.header_request_count();
        let proofs_after_poll1 = l2.proof_request_count();

        // Poll 2: type 1 resolves ChallengerWins, invalidating only type 1.
        verifier.update_game(
            challenger_win,
            mock_state(GameStatus::ChallengerWins, Address::ZERO, BLOCK_INTERVAL),
        );
        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;

        // Poll 3: type 2 still confirms the shared interval key, so no L2 reads recur.
        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        assert_eq!(l2.header_request_count(), headers_after_poll1);
        assert_eq!(l2.proof_request_count(), proofs_after_poll1);
        assert!(tx_manager.recorded_calls().is_empty());
    }

    #[tokio::test]
    async fn poll_skips_unregistered_game_type_without_scanning_factory() {
        let anchor_game = addr(10);
        let active_game = addr(11);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![
            base_proof_contracts::GameAtIndex { game_type: 1, timestamp: 100, proxy: anchor_game },
            base_proof_contracts::GameAtIndex { game_type: 1, timestamp: 200, proxy: active_game },
        ]));
        factory.set_game_impl(2, Address::ZERO);
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(anchor_game));
        let l2 = Arc::new(MockL2Provider::default());
        let output_root = insert_l2_block(&l2, BLOCK_INTERVAL);
        l2.set_finalized_block(Some(BLOCK_INTERVAL));
        insert_next_game(&factory, anchor_game, output_root, active_game);

        let mut anchor_state = mock_state(GameStatus::DefenderWins, Address::ZERO, 0);
        anchor_state.game_type = 1;
        let verifier = verifier(HashMap::from([
            (anchor_game, anchor_state),
            (active_game, mock_state(GameStatus::InProgress, Address::ZERO, BLOCK_INTERVAL)),
        ]));
        let (submitter, _tx_manager) = submitter(vec![]);
        let mut updater = AnchorUpdater::new(
            Arc::clone(&factory) as Arc<dyn DisputeGameFactoryClient>,
            anchor_registry as Arc<dyn AnchorStateRegistryClient>,
            Arc::clone(&l2) as Arc<dyn L2Provider>,
            ASR_ADDRESS,
            vec![1, 2],
        );

        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        factory.push(base_proof_contracts::GameAtIndex {
            game_type: 1,
            timestamp: 300,
            proxy: addr(12),
        });
        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;

        assert_eq!(factory.game_at_index_read_count(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn poll_cancels_in_flight_read_without_submitting() {
        let anchor_game = addr(10);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(anchor_game));
        let l2 = Arc::new(MockL2Provider {
            header_delay: Some(Duration::from_secs(60)),
            ..Default::default()
        });
        let _ = insert_l2_block(&l2, BLOCK_INTERVAL);
        l2.set_finalized_block(Some(BLOCK_INTERVAL));

        let mut anchor_state = mock_state(GameStatus::DefenderWins, Address::ZERO, 0);
        anchor_state.game_type = GAME_TYPE;
        let verifier = verifier(HashMap::from([(anchor_game, anchor_state)]));
        let (submitter, tx_manager) = submitter(vec![]);
        let mut updater = AnchorUpdater::new(
            factory as Arc<dyn DisputeGameFactoryClient>,
            anchor_registry as Arc<dyn AnchorStateRegistryClient>,
            Arc::clone(&l2) as Arc<dyn L2Provider>,
            ASR_ADDRESS,
            vec![GAME_TYPE],
        );

        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            cancel_trigger.cancel();
        });

        let start = tokio::time::Instant::now();
        updater.poll(&verifier, &submitter, &cancel).await;
        assert!(
            l2.header_request_count() >= 1,
            "poll should have entered the slow L2 header read before cancellation"
        );
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "cancelling during in-flight anchor read must abort before the 60s delay, elapsed: {:?}",
            start.elapsed()
        );
        assert!(tx_manager.recorded_calls().is_empty());
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn poll_channel_closed_skips_error_metric_and_stops_only_when_cancelled() {
        let run_case = |cancel_mid_send: bool| -> (usize, usize, u64) {
            let game_a = addr(1);
            let game_b = addr(2);
            let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
            let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
            let l2 = Arc::new(MockL2Provider::default());
            let output_root = insert_l2_block(&l2, BLOCK_INTERVAL);
            l2.set_finalized_block(Some(BLOCK_INTERVAL));
            let extra_data = game_lookup_key(
                0,
                ASR_ADDRESS,
                BLOCK_INTERVAL,
                INTERMEDIATE_BLOCK_INTERVAL,
                &[output_root],
            )
            .unwrap()
            .extra_data;
            factory.insert_uuid_game(1, output_root, extra_data.clone(), game_a);
            factory.insert_uuid_game(2, output_root, extra_data, game_b);

            let mut state_a = mock_state(GameStatus::DefenderWins, Address::ZERO, BLOCK_INTERVAL);
            state_a.anchor_state_registry = ASR_ADDRESS;
            let mut state_b = mock_state(GameStatus::DefenderWins, Address::ZERO, BLOCK_INTERVAL);
            state_b.anchor_state_registry = ASR_ADDRESS;
            let verifier = verifier(HashMap::from([(game_a, state_a), (game_b, state_b)]));
            let mut updater = AnchorUpdater::new(
                factory as Arc<dyn DisputeGameFactoryClient>,
                anchor_registry as Arc<dyn AnchorStateRegistryClient>,
                l2 as Arc<dyn L2Provider>,
                ASR_ADDRESS,
                vec![1, 2],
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
                        updater.poll(&verifier, &submitter, &cancel).await;
                        calls = tx.call_count();
                    } else {
                        let (submitter, tx) = submitter(vec![
                            Err(TxManagerError::ChannelClosed),
                            Err(TxManagerError::ChannelClosed),
                        ]);
                        updater.poll(&verifier, &submitter, &cancel).await;
                        calls = tx.recorded_calls().len();
                    }
                });
            });

            let error_outcomes = snapshotter
                .snapshot()
                .into_vec()
                .iter()
                .filter(|(key, _, _, _)| {
                    key.kind() == MetricKind::Counter
                        && key.key().name() == "base_challenger.anchor_update_tx_outcome_total"
                        && key
                            .key()
                            .labels()
                            .any(|label| label.key() == "status" && label.value() == "error")
                })
                .map(|(_, _, _, value)| match value {
                    DebugValue::Counter(count) => *count,
                    other => panic!("unexpected metric value {other:?}"),
                })
                .sum();
            (calls, verifier.status_read_count(game_b), error_outcomes)
        };

        let (cancelled_calls, cancelled_game_b_reads, cancelled_errors) = run_case(true);
        assert_eq!(cancelled_calls, 1, "shutdown ChannelClosed must stop polling remaining types");
        assert_eq!(cancelled_game_b_reads, 0, "shutdown ChannelClosed must skip next game type");
        assert_eq!(cancelled_errors, 0, "shutdown ChannelClosed must suppress anchor error metric");

        let (uncancelled_calls, uncancelled_game_b_reads, uncancelled_errors) = run_case(false);
        assert_eq!(uncancelled_calls, 2, "uncancelled ChannelClosed must continue polling types");
        assert_eq!(uncancelled_game_b_reads, 1);
        assert_eq!(uncancelled_errors, 2, "uncancelled ChannelClosed must record error metrics");
    }
}
