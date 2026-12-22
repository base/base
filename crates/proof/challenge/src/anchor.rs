//! Anchor root update management.

use std::sync::Arc;

use alloy_eips::BlockNumberOrTag;
use alloy_primitives::Address;
use base_proof_contracts::{
    AggregateVerifierClient, AnchorSnapshot, AnchorStateRegistryClient, ContractError,
    DisputeGameFactoryClient, GameLookupKey, GameStatus, encode_set_anchor_state_calldata,
    game_lookup_blocks, game_lookup_key, resolve_intervals,
};
use base_proof_rpc::L2Provider;
use base_tx_manager::TxManager;
use futures::stream::{self, StreamExt};
use tracing::{debug, info, warn};

use crate::{ChallengeSubmitter, ChallengerMetrics, OutputValidator};

/// Best-effort updater for the `AnchorStateRegistry`.
pub struct AnchorUpdater {
    factory_client: Arc<dyn DisputeGameFactoryClient>,
    anchor_registry_client: Arc<dyn AnchorStateRegistryClient>,
    output_validator: OutputValidator<dyn L2Provider>,
    /// Finalized UUID lookup key for the current anchor snapshot.
    ///
    /// Populated only when every L2 checkpoint block was already finalized before its root was
    /// read and the factory returned a non-zero proxy address. The proxy address itself is never
    /// cached; every poll resolves it fresh from `DisputeGameFactory.games`.
    cached_lookup_key: Option<(AnchorSnapshot, GameLookupKey)>,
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
            cached_lookup_key: None,
            anchor_state_registry_address,
            game_type,
        }
    }

    /// Finds the next game after the anchor game and advances the anchor root if it is ready.
    pub async fn poll<T: TxManager>(
        &mut self,
        verifier_client: &dyn AggregateVerifierClient,
        submitter: &ChallengeSubmitter<T>,
    ) {
        let anchor = match self.anchor_registry_client.anchor_snapshot().await {
            Ok(anchor) => anchor,
            Err(e) => {
                warn!(error = %e, "failed to read anchor snapshot for anchor update");
                return;
            }
        };

        let Some(game_address) = self.resolve_next_game(verifier_client, anchor).await else {
            return;
        };

        match verifier_client.status(game_address).await {
            Ok(GameStatus::DefenderWins) => {}
            Ok(GameStatus::InProgress) => {
                debug!(game = %game_address, "anchor update waiting for next game");
                return;
            }
            Ok(status) => {
                debug!(
                    game = %game_address,
                    status = %status,
                    "next game cannot update anchor"
                );
                self.cached_lookup_key = None;
                return;
            }
            Err(e) => {
                warn!(game = %game_address, error = %e, "failed to read next game status for anchor update");
                return;
            }
        }

        if self.try_update(game_address, verifier_client, submitter).await {
            self.cached_lookup_key = None;
        }
    }

    async fn resolve_next_game(
        &mut self,
        verifier_client: &dyn AggregateVerifierClient,
        anchor: AnchorSnapshot,
    ) -> Option<Address> {
        let parent = if anchor.anchor_game == Address::ZERO {
            self.anchor_state_registry_address
        } else {
            anchor.anchor_game
        };

        let cached_key = self
            .cached_lookup_key
            .take()
            .filter(|(cached_anchor, _)| *cached_anchor == anchor)
            .map(|(_, key)| key);

        let was_cached = cached_key.is_some();
        let (key, cache_on_hit) = match cached_key {
            Some(key) => (key, true),
            None => {
                // Read before computing output roots so a cached entry only covers L2 blocks that
                // were already finalized when their roots were read, never blocks finalized on a
                // fork mid-poll.
                let finalized_l2_block = self.finalized_l2_block().await;
                let key = self.compute_lookup_key(verifier_client, anchor, parent).await?;
                let finalized = finalized_l2_block.is_some_and(|head| key.target_block <= head);
                (key, finalized)
            }
        };

        match self.lookup_game(&key, parent).await {
            Ok(Some(address)) => {
                if cache_on_hit {
                    self.cached_lookup_key = Some((anchor, key));
                }
                Some(address)
            }
            Ok(None) => None,
            Err(_) => {
                if was_cached {
                    self.cached_lookup_key = Some((anchor, key));
                }
                None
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
        verifier_client: &dyn AggregateVerifierClient,
        anchor: AnchorSnapshot,
        parent: Address,
    ) -> Option<GameLookupKey> {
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
            anchor.anchor_root.l2_block_number,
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
        key: &GameLookupKey,
        parent: Address,
    ) -> Result<Option<Address>, ContractError> {
        match self
            .factory_client
            .games(self.game_type, key.root_claim, key.extra_data.clone())
            .await
        {
            Ok(Address::ZERO) => {
                debug!(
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

    async fn try_update<T: TxManager>(
        &self,
        game_address: Address,
        verifier_client: &dyn AggregateVerifierClient,
        submitter: &ChallengeSubmitter<T>,
    ) -> bool {
        let asr_address = match verifier_client.anchor_state_registry(game_address).await {
            Ok(address) => address,
            Err(e) => {
                warn!(game = %game_address, error = %e, "failed to read anchor registry for game");
                return false;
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
            return false;
        }

        match verifier_client.is_game_finalized(asr_address, game_address).await {
            Ok(true) => {}
            Ok(false) => {
                debug!(game = %game_address, asr = %asr_address, "anchor update waiting for finality");
                return false;
            }
            Err(e) => {
                warn!(game = %game_address, asr = %asr_address, error = %e, "failed to read game finality for anchor update");
                return false;
            }
        }

        let preflight = match verifier_client.anchor_preflight(asr_address, game_address).await {
            Ok(preflight) => preflight,
            Err(e) => {
                warn!(game = %game_address, asr = %asr_address, error = %e, "failed to read anchor preflight");
                return false;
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
            return false;
        }

        if preflight.paused || !preflight.respected {
            debug!(
                game = %game_address,
                asr = %asr_address,
                paused = preflight.paused,
                respected = preflight.respected,
                "anchor update waiting for registry eligibility"
            );
            return false;
        }

        let game_info = match verifier_client.game_info(game_address).await {
            Ok(info) => info,
            Err(e) => {
                warn!(game = %game_address, asr = %asr_address, error = %e, "failed to read game info for anchor update");
                return false;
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
            return false;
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
                ChallengerMetrics::anchor_l2_block_number().set(game_info.l2_block_number as f64);
                true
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

    use alloy_eips::BlockNumberOrTag;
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
            GAME_TYPE,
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

        updater.poll(&verifier, &submitter).await;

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

        updater.poll(&verifier, &submitter).await;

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

        updater.poll(&verifier, &submitter).await;
        let headers_after_poll1 = l2.header_request_count();
        let proofs_after_poll1 = l2.proof_request_count();
        let intervals_after_poll1 = verifier.interval_read_count();
        let games_after_poll1 = factory.games_read_count();
        assert!(tx_manager.recorded_calls().is_empty());

        let mut resolved_state = state;
        resolved_state.status = GameStatus::DefenderWins;
        resolved_state.anchor_state_registry = ASR_ADDRESS;
        verifier.update_game(game, resolved_state);

        updater.poll(&verifier, &submitter).await;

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

        updater.poll(&verifier, &submitter).await;
        let headers_after_poll1 = l2.header_request_count();
        let intervals_after_poll1 = verifier.interval_read_count();
        factory.uuid_games.lock().unwrap().clear();
        updater.poll(&verifier, &submitter).await;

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

        updater.poll(&verifier, &submitter).await;
        let headers_after_poll1 = l2.header_request_count();
        let intervals_after_poll1 = verifier.interval_read_count();
        factory.uuid_games.lock().unwrap().clear();
        updater.poll(&verifier, &submitter).await;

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

        updater.poll(&verifier, &submitter).await;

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

        updater.poll(&verifier, &submitter).await;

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
        denim_updater.poll(&denim_verifier, &denim_submitter).await;

        let calls = tx_manager.recorded_calls();
        assert_eq!(calls.len(), 1, "anchor should advance to the post-activation game");
        assert_eq!(calls[0].tx_data, encode_set_anchor_state_calldata(game));

        // Same fixture against a verifier that never switches cadence — the pair the
        // old startup-cached updater would have used. It must not find the game.
        let (stale_submitter, tx_manager) = submitter(vec![tx_success(tx_hash)]);
        let mut stale_updater = updater(factory, anchor_registry, l2);
        stale_updater.poll(&verifier(games), &stale_submitter).await;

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
        updater.poll(&verifier, &submitter).await;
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
        updater.poll(&verifier, &submitter).await;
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

        updater.poll(&verifier, &submitter).await;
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

        updater.poll(&verifier, &submitter).await;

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
        updater.poll(&verifier, &submitter).await;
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
        updater.poll(&verifier, &submitter).await;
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
        updater.poll(&verifier, &submitter).await;
        let headers_after_poll1 = l2.header_request_count();
        let intervals_after_poll1 = verifier.interval_read_count();

        // L1 reorg removes the game from the factory (returns Address::ZERO). Even if stale_game
        // looks DefenderWins, poll 2 must not use it and must evict the cached lookup key.
        factory.uuid_games.lock().unwrap().clear();
        stale_state.status = GameStatus::DefenderWins;
        verifier.update_game(stale_game, stale_state);
        updater.poll(&verifier, &submitter).await;
        assert!(tx_manager.recorded_calls().is_empty());

        // Once a replacement game is created, poll 3 re-resolves intervals/L2 roots (picking up
        // any pre-creation setImplementation changes) and updates the anchor.
        insert_next_game(&factory, ASR_ADDRESS, output_root, replacement_game);
        let mut replacement_state =
            mock_state(GameStatus::DefenderWins, Address::ZERO, BLOCK_INTERVAL);
        replacement_state.anchor_state_registry = ASR_ADDRESS;
        verifier.update_game(replacement_game, replacement_state);
        updater.poll(&verifier, &submitter).await;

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
        updater.poll(&verifier, &submitter).await;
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
        updater.poll(&verifier, &submitter).await;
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
        updater.poll(&verifier, &submitter).await;
        let headers_after_poll1 = l2.header_request_count();
        let proofs_after_poll1 = l2.proof_request_count();
        let intervals_after_poll1 = verifier.interval_read_count();
        let games_reads_after_poll1 = factory.games_read_count();

        // Poll 2: transient L1 RPC error on factory.games().
        factory.set_fail_games_transient(true);
        updater.poll(&verifier, &submitter).await;
        factory.set_fail_games_transient(false);
        assert_eq!(factory.games_read_count(), games_reads_after_poll1 + 1);

        // Poll 3: transient L1 RPC error on verifier.status().
        let mut failing_state = state.clone();
        failing_state.status_transient_error = true;
        verifier.update_game(game, failing_state);
        updater.poll(&verifier, &submitter).await;
        assert!(tx_manager.recorded_calls().is_empty());

        // Poll 4: L1 RPC recovers and game is DefenderWins; must update without re-reading L2 or
        // resolving intervals again.
        state.status = GameStatus::DefenderWins;
        verifier.update_game(game, state);
        updater.poll(&verifier, &submitter).await;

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
        updater.poll(&verifier, &submitter).await;
        factory.set_fail_games_transient(false);
        let headers_after_poll1 = l2.header_request_count();
        let intervals_after_poll1 = verifier.interval_read_count();
        assert!(tx_manager.recorded_calls().is_empty());

        // Poll 2 must re-read L2 headers and verifier intervals before updating the anchor.
        updater.poll(&verifier, &submitter).await;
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

        updater.poll(&verifier, &submitter).await;

        assert!(tx_manager.recorded_calls().is_empty());
        assert_eq!(verifier.game_info_read_count(game), 0);
    }
}
