//! Anchor root update management.

use std::{sync::Arc, time::Duration};

use alloy_primitives::Address;
use base_proof_contracts::{
    AggregateVerifierClient, AnchorRoot, AnchorSnapshot, AnchorStateRegistryClient,
    DisputeGameFactoryClient, GameStatus, encode_set_anchor_state_calldata, game_lookup_blocks,
    game_lookup_key, resolve_intervals,
};
use base_proof_rpc::L2Provider;
use base_tx_manager::{TxManager, TxManagerError};
use futures::stream::{self, StreamExt};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::{ChallengeSubmitError, ChallengeSubmitter, ChallengerMetrics, OutputValidator};

/// Best-effort updater for the `AnchorStateRegistry`.
pub struct AnchorUpdater {
    factory_client: Arc<dyn DisputeGameFactoryClient>,
    anchor_registry_client: Arc<dyn AnchorStateRegistryClient>,
    output_validator: OutputValidator<dyn L2Provider>,
    cached_next_game: Option<(AnchorSnapshot, Address)>,
    anchor_state_registry_address: Address,
    game_type: u32,
}

impl std::fmt::Debug for AnchorUpdater {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnchorUpdater")
            .field("anchor_state_registry_address", &self.anchor_state_registry_address)
            .field("game_type", &self.game_type)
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
        game_type: u32,
    ) -> Self {
        Self {
            factory_client,
            anchor_registry_client,
            output_validator: OutputValidator::new(l2_provider),
            cached_next_game: None,
            anchor_state_registry_address,
            game_type,
        }
    }

    /// Runs the anchor update polling loop until `cancel` is triggered.
    pub async fn run<T: TxManager>(
        mut self,
        verifier_client: Arc<dyn AggregateVerifierClient>,
        submitter: ChallengeSubmitter<T>,
        poll_interval: Duration,
        cancel: CancellationToken,
    ) {
        info!(interval = ?poll_interval, "anchor updater starting");
        while !cancel.is_cancelled() {
            self.poll(&*verifier_client, &submitter, &cancel).await;

            if cancel.is_cancelled() {
                break;
            }

            tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                () = tokio::time::sleep(poll_interval) => {}
            }
        }
        info!("anchor updater shutting down");
    }

    /// Finds the next game after the anchor game and advances the anchor root if it is ready.
    pub async fn poll<T: TxManager>(
        &mut self,
        verifier_client: &dyn AggregateVerifierClient,
        submitter: &ChallengeSubmitter<T>,
        cancel: &CancellationToken,
    ) {
        if cancel.is_cancelled() {
            return;
        }

        let candidate = tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            candidate = self.find_ready_update(verifier_client) => candidate,
        };
        let Some((game_address, asr_address, game_l2_block)) = candidate else {
            return;
        };

        if Self::submit_update(game_address, asr_address, game_l2_block, submitter, cancel).await {
            self.cached_next_game = None;
        }
    }

    async fn find_ready_update(
        &mut self,
        verifier_client: &dyn AggregateVerifierClient,
    ) -> Option<(Address, Address, u64)> {
        let anchor = match self.anchor_registry_client.anchor_snapshot().await {
            Ok(anchor) => anchor,
            Err(e) => {
                warn!(error = %e, "failed to read anchor snapshot for anchor update");
                return None;
            }
        };

        let game_address = match self.cached_next_game {
            Some((cached_anchor, address)) if cached_anchor == anchor => address,
            _ => {
                self.cached_next_game = None;
                let address =
                    self.next_game(verifier_client, anchor.anchor_root, anchor.anchor_game).await?;
                self.cached_next_game = Some((anchor, address));
                address
            }
        };

        match verifier_client.status(game_address).await {
            Ok(GameStatus::DefenderWins) => {}
            Ok(GameStatus::InProgress) => {
                debug!(game = %game_address, "anchor update waiting for next game");
                return None;
            }
            Ok(status) => {
                debug!(
                    game = %game_address,
                    status = %status,
                    "next game cannot update anchor"
                );
                self.cached_next_game = None;
                return None;
            }
            Err(e) => {
                warn!(game = %game_address, error = %e, "failed to read next game status for anchor update");
                return None;
            }
        }

        Self::preflight_update(game_address, verifier_client).await
    }

    async fn next_game(
        &self,
        verifier_client: &dyn AggregateVerifierClient,
        anchor_root: AnchorRoot,
        anchor_game: Address,
    ) -> Option<Address> {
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
        let (block_interval, intermediate_block_interval) = match resolve_intervals(
            self.factory_client.as_ref(),
            verifier_client,
            self.game_type,
            anchor_root.l2_block_number,
        )
        .await
        {
            Ok(intervals) => intervals,
            Err(e) => {
                warn!(error = %e, "failed to resolve anchor update intervals");
                return None;
            }
        };

        let blocks = match game_lookup_blocks(
            anchor_root.l2_block_number,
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

        let parent = if anchor_game == Address::ZERO {
            self.anchor_state_registry_address
        } else {
            anchor_game
        };
        let key = match game_lookup_key(
            anchor_root.l2_block_number,
            parent,
            block_interval,
            intermediate_block_interval,
            &intermediate_roots,
        ) {
            Ok(key) => key,
            Err(e) => {
                warn!(error = %e, "failed to build anchor update game lookup key");
                return None;
            }
        };

        match self.factory_client.games(self.game_type, key.root_claim, key.extra_data).await {
            Ok(Address::ZERO) => {
                debug!(
                    target_block = key.target_block,
                    parent = %parent,
                    output_root = %key.root_claim,
                    "next anchor game not found"
                );
                None
            }
            Ok(address) => Some(address),
            Err(e) => {
                warn!(
                    target_block = key.target_block,
                    parent = %parent,
                    output_root = %key.root_claim,
                    error = %e,
                    "failed to look up next anchor game"
                );
                None
            }
        }
    }

    async fn preflight_update(
        game_address: Address,
        verifier_client: &dyn AggregateVerifierClient,
    ) -> Option<(Address, Address, u64)> {
        let asr_address = match verifier_client.anchor_state_registry(game_address).await {
            Ok(address) => address,
            Err(e) => {
                warn!(game = %game_address, error = %e, "failed to read anchor registry for game");
                return None;
            }
        };

        match verifier_client.is_game_finalized(asr_address, game_address).await {
            Ok(true) => {}
            Ok(false) => {
                debug!(game = %game_address, asr = %asr_address, "anchor update waiting for finality");
                return None;
            }
            Err(e) => {
                warn!(game = %game_address, asr = %asr_address, error = %e, "failed to read game finality for anchor update");
                return None;
            }
        }

        let preflight = match verifier_client.anchor_preflight(asr_address, game_address).await {
            Ok(preflight) => preflight,
            Err(e) => {
                warn!(game = %game_address, asr = %asr_address, error = %e, "failed to read anchor preflight");
                return None;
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
            return None;
        }

        if preflight.paused || !preflight.respected {
            debug!(
                game = %game_address,
                asr = %asr_address,
                paused = preflight.paused,
                respected = preflight.respected,
                "anchor update waiting for registry eligibility"
            );
            return None;
        }

        let game_info = match verifier_client.game_info(game_address).await {
            Ok(info) => info,
            Err(e) => {
                warn!(game = %game_address, asr = %asr_address, error = %e, "failed to read game info for anchor update");
                return None;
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
            return None;
        }

        Some((game_address, asr_address, game_info.l2_block_number))
    }

    async fn submit_update<T: TxManager>(
        game_address: Address,
        asr_address: Address,
        game_l2_block: u64,
        submitter: &ChallengeSubmitter<T>,
        cancel: &CancellationToken,
    ) -> bool {
        let calldata = encode_set_anchor_state_calldata(game_address);
        match submitter
            .send_bond_tx(game_address, asr_address, calldata, cancel, || {
                info!(
                    game = %game_address,
                    asr = %asr_address,
                    "submitting anchor update transaction"
                );
            })
            .await
        {
            Ok(Some(tx_hash)) => {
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
                ChallengerMetrics::anchor_l2_block_number().set(game_l2_block as f64);
                true
            }
            Ok(None) => {
                debug!(
                    game = %game_address,
                    asr = %asr_address,
                    "anchor update cancelled before send"
                );
                false
            }
            Err(e)
                if cancel.is_cancelled()
                    && matches!(
                        e,
                        ChallengeSubmitError::TxManager(TxManagerError::ChannelClosed)
                    ) =>
            {
                debug!(
                    game = %game_address,
                    asr = %asr_address,
                    "anchor update interrupted by shutdown"
                );
                false
            }
            Err(e) => {
                warn!(
                    game = %game_address,
                    asr = %asr_address,
                    error = %e,
                    "anchor update transaction failed"
                );
                ChallengerMetrics::anchor_update_tx_outcome_total(ChallengerMetrics::STATUS_ERROR)
                    .increment(1);
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, sync::Arc};

    use alloy_primitives::B256;
    use base_protocol::OutputRoot;
    use base_tx_manager::test_utils::MockTxManager;

    use super::*;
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

    fn insert_l2_block(l2: &mut MockL2Provider, block: u64) -> B256 {
        let storage_hash = B256::repeat_byte(block as u8);
        let (header, account) = build_test_header_and_account(block, storage_hash);
        let output_root =
            OutputRoot::from_parts(header.state_root, storage_hash, header.hash_slow()).hash();
        l2.insert_block(block, header, account);
        output_root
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
            GAME_TYPE,
        )
    }

    #[tokio::test]
    async fn poll_updates_next_defender_win() {
        let game = addr(1);
        let tx_hash = B256::repeat_byte(0xDD);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
        let mut l2 = MockL2Provider::default();
        let output_root = insert_l2_block(&mut l2, BLOCK_INTERVAL);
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
        let mut l2 = MockL2Provider::default();
        let output_root = insert_l2_block(&mut l2, BLOCK_INTERVAL);
        insert_next_game(&factory, ASR_ADDRESS, output_root, game);
        let state = mock_state(GameStatus::InProgress, Address::ZERO, 100);

        let verifier = verifier(HashMap::from([(game, state)]));
        let (submitter, tx_manager) = submitter(vec![]);
        let mut updater = updater(factory, anchor_registry, Arc::new(l2));

        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;

        assert!(tx_manager.recorded_calls().is_empty());
    }

    #[tokio::test]
    async fn poll_reuses_cached_next_game_while_anchor_is_unchanged() {
        let game = addr(1);
        let tx_hash = B256::repeat_byte(0xDD);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
        let mut l2 = MockL2Provider::default();
        let output_root = insert_l2_block(&mut l2, BLOCK_INTERVAL);
        insert_next_game(&factory, ASR_ADDRESS, output_root, game);
        let state = mock_state(GameStatus::InProgress, Address::ZERO, 100);

        let verifier = verifier(HashMap::from([(game, state.clone())]));
        let (submitter, tx_manager) = submitter(vec![tx_success(tx_hash)]);
        let mut updater = updater(Arc::clone(&factory), anchor_registry, Arc::new(l2));

        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        factory.uuid_games.lock().unwrap().clear();

        let mut resolved_state = state;
        resolved_state.status = GameStatus::DefenderWins;
        resolved_state.anchor_state_registry = ASR_ADDRESS;
        verifier.update_game(game, resolved_state);

        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;

        let calls = tx_manager.recorded_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tx_data, encode_set_anchor_state_calldata(game));
    }

    #[tokio::test]
    async fn poll_clears_cached_next_game_after_successful_update() {
        let game = addr(1);
        let tx_hash = B256::repeat_byte(0xDD);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
        let mut l2 = MockL2Provider::default();
        let output_root = insert_l2_block(&mut l2, BLOCK_INTERVAL);
        insert_next_game(&factory, ASR_ADDRESS, output_root, game);
        let mut state = mock_state(GameStatus::DefenderWins, Address::ZERO, 100);
        state.anchor_state_registry = ASR_ADDRESS;

        let verifier = verifier(HashMap::from([(game, state)]));
        let (submitter, tx_manager) = submitter(vec![tx_success(tx_hash), tx_success(tx_hash)]);
        let mut updater = updater(Arc::clone(&factory), anchor_registry, Arc::new(l2));

        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        factory.uuid_games.lock().unwrap().clear();
        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;

        let calls = tx_manager.recorded_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tx_data, encode_set_anchor_state_calldata(game));
    }

    #[tokio::test]
    async fn poll_stops_at_challenger_wins_next_game() {
        let challenger_win = addr(10);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
        let mut l2 = MockL2Provider::default();
        let output_root = insert_l2_block(&mut l2, BLOCK_INTERVAL);
        insert_next_game(&factory, ASR_ADDRESS, output_root, challenger_win);

        let verifier = verifier(HashMap::from([(
            challenger_win,
            mock_state(GameStatus::ChallengerWins, Address::ZERO, 100),
        )]));
        let (submitter, tx_manager) = submitter(vec![]);
        let mut updater = updater(Arc::clone(&factory), anchor_registry, Arc::new(l2));

        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;
        factory.uuid_games.lock().unwrap().clear();
        updater.poll(&verifier, &submitter, &CancellationToken::new()).await;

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
        let mut l2 = MockL2Provider::default();
        let output_root = insert_l2_block(&mut l2, BLOCK_INTERVAL);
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
        let mut l2 = MockL2Provider::default();
        let output_root = insert_l2_block(&mut l2, BLOCK_INTERVAL);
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

        let mut l2 = MockL2Provider::default();
        let roots: Vec<B256> = (1..=FAST_BLOCK_INTERVAL / FAST_INTERMEDIATE_BLOCK_INTERVAL)
            .map(|i| {
                insert_l2_block(
                    &mut l2,
                    FAST_ACTIVATION_BLOCK + i * FAST_INTERMEDIATE_BLOCK_INTERVAL,
                )
            })
            .collect();
        // Present so the slow-cadence run fails on a UUID mismatch rather than on a
        // missing output root.
        insert_l2_block(&mut l2, FAST_ACTIVATION_BLOCK + BLOCK_INTERVAL);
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

    #[tokio::test(start_paused = true)]
    async fn run_submits_update_and_exits_cleanly_on_cancel() {
        let game = addr(1);
        let tx_hash = B256::repeat_byte(0xDD);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
        let mut l2 = MockL2Provider::default();
        let output_root = insert_l2_block(&mut l2, BLOCK_INTERVAL);
        insert_next_game(&factory, ASR_ADDRESS, output_root, game);
        let mut state = mock_state(GameStatus::DefenderWins, Address::ZERO, 100);
        state.anchor_state_registry = ASR_ADDRESS;

        let verifier = Arc::new(verifier(HashMap::from([(game, state)])));
        let tx_started = Arc::new(tokio::sync::Notify::new());
        let tx_release = Arc::new(tokio::sync::Notify::new());
        let mut tx_manager = crate::test_utils::GatedTxManager::new(
            Some(ASR_ADDRESS),
            Arc::clone(&tx_started),
            Arc::clone(&tx_release),
        );
        tx_manager.tx_hash = tx_hash;
        let submitter = ChallengeSubmitter::new(tx_manager.clone());
        let cancel = CancellationToken::new();

        let updater = updater(factory, anchor_registry, Arc::new(l2));
        let handle = tokio::spawn(updater.run(
            verifier as Arc<dyn AggregateVerifierClient>,
            submitter,
            Duration::from_secs(12),
            cancel.clone(),
        ));

        tx_started.notified().await;
        cancel.cancel();
        tx_release.notify_one();
        handle.await.unwrap();

        let calls = tx_manager.recorded_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tx_data, encode_set_anchor_state_calldata(game));
        assert_eq!(calls[0].to, Some(ASR_ADDRESS));
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn shutdown_channel_closed_does_not_record_anchor_error_metric() {
        use metrics_util::{MetricKind, debugging::DebuggingRecorder};

        let game = addr(1);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![]));
        let anchor_registry = Arc::new(MockAnchorStateRegistry::new(Address::ZERO));
        let mut l2 = MockL2Provider::default();
        let output_root = insert_l2_block(&mut l2, BLOCK_INTERVAL);
        insert_next_game(&factory, ASR_ADDRESS, output_root, game);
        let mut state = mock_state(GameStatus::DefenderWins, Address::ZERO, 100);
        state.anchor_state_registry = ASR_ADDRESS;

        let verifier = verifier(HashMap::from([(game, state)]));
        let tx_started = Arc::new(tokio::sync::Notify::new());
        let tx_release = Arc::new(tokio::sync::Notify::new());
        let mut tx_manager = crate::test_utils::GatedTxManager::new(
            Some(ASR_ADDRESS),
            Arc::clone(&tx_started),
            Arc::clone(&tx_release),
        );
        tx_manager.response_is_closed = true;
        let submitter = ChallengeSubmitter::new(tx_manager);
        let mut updater = updater(factory, anchor_registry, Arc::new(l2));
        let cancel = CancellationToken::new();

        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("test runtime must build")
                .block_on(async {
                    let mut poll_fut = std::pin::pin!(updater.poll(&verifier, &submitter, &cancel));
                    tokio::select! {
                        () = &mut poll_fut => panic!("poll finished before tx started"),
                        () = tx_started.notified() => {}
                    }
                    cancel.cancel();
                    tx_release.notify_one();
                    poll_fut.await;
                });
        });

        let snapshot = snapshotter.snapshot().into_vec();
        let has_error = snapshot.iter().any(|(key, _, _, _)| {
            key.kind() == MetricKind::Counter
                && key.key().name() == "base_challenger.anchor_update_tx_outcome_total"
                && key.key().labels().any(|l| l.key() == "status" && l.value() == "error")
        });
        assert!(!has_error);
    }
}
