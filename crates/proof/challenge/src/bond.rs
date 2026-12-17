//! Stateless bond claiming for resolving, unlocking, and withdrawing dispute-game credits.

use std::{collections::HashSet, sync::Arc, time::Duration};

use alloy_eips::BlockNumberOrTag;
use alloy_primitives::Address;
use base_proof_contracts::{
    AggregateVerifierClient, DelayedWETHClient, DelayedWETHContractClient,
    DisputeGameFactoryClient, encode_claim_credit_calldata, encode_resolve_calldata,
};
use base_proof_rpc::L2Provider;
use base_runtime::Clock;
use base_tx_manager::{TxManager, TxManagerError};
use futures::stream::{self, StreamExt};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::{ChallengeSubmitError, ChallengeSubmitter, ChallengerMetrics, GameScanner};

#[derive(Debug, Clone, Copy)]
enum BondAction {
    Resolve(Address),
    Unlock(Address),
    WithdrawIfReady { game_address: Address, bond_recipient: Address },
}

const FINALITY_METRIC_TIMEOUT: Duration = Duration::from_secs(5);

/// Configuration for bond discovery and claiming.
#[derive(Debug)]
pub struct BondManagerConfig {
    /// Addresses whose bonds can be claimed.
    pub claim_addresses: Vec<Address>,
    /// L1 RPC endpoint used to read the delayed WETH contract.
    pub l1_rpc_url: url::Url,
    /// Number of recent factory games to scan.
    pub lookback: u64,
    /// Interval between full discovery scans.
    pub discovery_interval: Duration,
    /// Retry interval after a failed discovery scan (e.g. a transient `game_count()` RPC error).
    pub retry_interval: Duration,
    /// Whether finality metrics are recorded.
    pub metrics_enabled: bool,
}

/// Scans recent dispute games and claims any bonds that are ready onchain.
pub struct BondManager<C: Clock> {
    claim_addresses: HashSet<Address>,
    weth_delay: Option<Duration>,
    l1_rpc_url: url::Url,
    clock: C,
    factory_client: Arc<dyn DisputeGameFactoryClient>,
    l2_provider: Arc<dyn L2Provider>,
    lookback: u64,
    discovery_interval: Duration,
    retry_interval: Duration,
    metrics_enabled: bool,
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
        l2_provider: Arc<dyn L2Provider>,
        clock: C,
    ) -> Self {
        let set: HashSet<Address> = config.claim_addresses.into_iter().collect();
        info!(count = set.len(), "bond manager initialized with claim addresses");
        Self {
            claim_addresses: set,
            weth_delay: None,
            l1_rpc_url: config.l1_rpc_url,
            clock,
            factory_client,
            l2_provider,
            lookback: config.lookback,
            discovery_interval: config.discovery_interval,
            retry_interval: config.retry_interval,
            metrics_enabled: config.metrics_enabled,
        }
    }

    /// Runs the bond discovery and claiming loop until `cancel` is triggered.
    pub async fn run<T: TxManager>(
        mut self,
        verifier_client: Arc<dyn AggregateVerifierClient>,
        submitter: ChallengeSubmitter<T>,
        cancel: CancellationToken,
    ) {
        if self.claim_addresses.is_empty() {
            debug!("bond manager is disabled, exiting loop");
            return;
        }

        info!(
            interval = ?self.discovery_interval,
            retry_interval = ?self.retry_interval,
            "bond manager starting"
        );
        while !cancel.is_cancelled() {
            let sleep_duration =
                match self.discover_claimable_games(&*verifier_client, &submitter, &cancel).await {
                    Ok(()) => self.discovery_interval,
                    Err(e) => {
                        warn!(error = %e, "bond discovery scan failed");
                        self.retry_interval.min(self.discovery_interval)
                    }
                };

            if cancel.is_cancelled() {
                break;
            }

            tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                () = self.clock.sleep(sleep_duration) => {}
            }
        }
        info!("bond manager shutting down");
    }

    /// Scans the recent lookback window from scratch and advances ready bond claims.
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
        let game_count = tokio::select! {
            biased;
            () = cancel.cancelled() => return Ok(()),
            result = self.factory_client.game_count() => result?,
        };
        if game_count == 0 {
            debug!("no games found, skipping bond discovery scan");
            return Ok(());
        }

        let start_index = game_count.saturating_sub(self.lookback);
        info!(
            start = start_index,
            end = game_count,
            lookback = self.lookback,
            "scanning recent games for claimable bonds"
        );

        ChallengerMetrics::bond_discovery_scans_total("full").increment(1);
        let actions = tokio::select! {
            biased;
            () = cancel.cancelled() => return Ok(()),
            actions = self.bond_actions(start_index..game_count, verifier_client) => actions,
        };
        let action_count = actions.len();
        let mut finality_metric_records = Vec::new();

        for action in actions {
            if cancel.is_cancelled() {
                break;
            }
            if let Some(record) =
                self.process_action(action, verifier_client, submitter, cancel).await
            {
                finality_metric_records.push(record);
            }
        }

        if cancel.is_cancelled() {
            return Ok(());
        }

        tokio::select! {
            biased;
            () = cancel.cancelled() => return Ok(()),
            () = self.record_finality_metrics(finality_metric_records, verifier_client) => {}
        }

        if action_count > 0 {
            ChallengerMetrics::bond_discovery_games_found_total().increment(action_count as u64);
            info!(actions = action_count, "bond discovery complete");
        }

        Ok(())
    }

    async fn bond_actions(
        &self,
        range: std::ops::Range<u64>,
        verifier_client: &dyn AggregateVerifierClient,
    ) -> Vec<BondAction> {
        stream::iter(range)
            .map(|i| self.evaluate_game_for_bonds(i, verifier_client))
            .buffer_unordered(GameScanner::SCAN_CONCURRENCY)
            .filter_map(std::future::ready)
            .collect()
            .await
    }

    async fn evaluate_game_for_bonds(
        &self,
        index: u64,
        verifier_client: &dyn AggregateVerifierClient,
    ) -> Option<BondAction> {
        let game_at = match self.factory_client.game_at_index(index).await {
            Ok(game_at) => game_at,
            Err(e) => {
                warn!(index = index, error = %e, "failed to fetch game at index");
                ChallengerMetrics::bond_evaluation_errors_total(
                    ChallengerMetrics::EVAL_ERROR_GAME_FETCH,
                )
                .increment(1);
                return None;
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
                return None;
            }
        };

        if !self.claim_addresses.contains(&bond_recipient)
            && (zk_prover == Address::ZERO || !self.claim_addresses.contains(&zk_prover))
        {
            return None;
        }

        let resolved_at = match verifier_client.resolved_at(game_address).await {
            Ok(resolved_at) => resolved_at,
            Err(e) => {
                debug!(game = %game_address, error = %e, "failed to read bond state");
                ChallengerMetrics::bond_evaluation_errors_total(
                    ChallengerMetrics::EVAL_ERROR_BOND_READ,
                )
                .increment(1);
                return None;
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
                    return None;
                }
            };

            return game_over.then_some(BondAction::Resolve(game_address));
        }

        let bond_recipient = match verifier_client.bond_recipient(game_address).await {
            Ok(bond_recipient) => bond_recipient,
            Err(e) => {
                debug!(game = %game_address, error = %e, "failed to read bond state");
                ChallengerMetrics::bond_evaluation_errors_total(
                    ChallengerMetrics::EVAL_ERROR_BOND_READ,
                )
                .increment(1);
                return None;
            }
        };

        if !self.claim_addresses.contains(&bond_recipient) {
            return None;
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
                return None;
            }
        };

        if bond_claimed {
            return None;
        }

        if bond_unlocked {
            Some(BondAction::WithdrawIfReady { game_address, bond_recipient })
        } else {
            Some(BondAction::Unlock(game_address))
        }
    }

    fn is_shutdown_channel_closed(err: &ChallengeSubmitError, cancel: &CancellationToken) -> bool {
        cancel.is_cancelled()
            && matches!(err, ChallengeSubmitError::TxManager(TxManagerError::ChannelClosed))
    }

    fn log_submit_error(
        game_address: Address,
        err: &ChallengeSubmitError,
        cancel: &CancellationToken,
    ) {
        if Self::is_shutdown_channel_closed(err, cancel) {
            debug!(game = %game_address, "bond claim interrupted by shutdown");
        } else {
            warn!(game = %game_address, error = %err, "failed to advance bond claim");
        }
    }

    async fn process_action<T: TxManager>(
        &mut self,
        action: BondAction,
        verifier_client: &dyn AggregateVerifierClient,
        submitter: &ChallengeSubmitter<T>,
        cancel: &CancellationToken,
    ) -> Option<(Address, u64)> {
        match action {
            BondAction::Resolve(game_address) => {
                match self.try_resolve(game_address, submitter, cancel).await {
                    Ok(Some(confirmed_at)) if self.metrics_enabled => {
                        Some((game_address, confirmed_at))
                    }
                    Ok(_) => None,
                    Err(e) => {
                        Self::log_submit_error(game_address, &e, cancel);
                        None
                    }
                }
            }
            BondAction::Unlock(game_address) => {
                if let Err(e) =
                    Self::send_claim_credit(game_address, "unlock", submitter, cancel).await
                {
                    Self::log_submit_error(game_address, &e, cancel);
                }
                None
            }
            BondAction::WithdrawIfReady { game_address, bond_recipient } => {
                self.try_withdraw_if_ready(
                    game_address,
                    bond_recipient,
                    verifier_client,
                    submitter,
                    cancel,
                )
                .await;
                None
            }
        }
    }

    async fn try_resolve<T: TxManager>(
        &self,
        game_address: Address,
        submitter: &ChallengeSubmitter<T>,
        cancel: &CancellationToken,
    ) -> Result<Option<u64>, ChallengeSubmitError> {
        let calldata = encode_resolve_calldata();
        match submitter
            .send_bond_tx(game_address, game_address, calldata, cancel, || {
                info!(game = %game_address, "submitting resolve transaction");
            })
            .await
        {
            Ok(Some(tx_hash)) => {
                let confirmed_at = self.clock.wall_clock_unix_secs();
                info!(game = %game_address, tx_hash = %tx_hash, "resolve transaction confirmed");
                ChallengerMetrics::resolve_tx_outcome_total(ChallengerMetrics::STATUS_SUCCESS)
                    .increment(1);
                Ok(Some(confirmed_at))
            }
            Ok(None) => {
                debug!(game = %game_address, "resolve transaction cancelled before send");
                Ok(None)
            }
            Err(e) => {
                if !Self::is_shutdown_channel_closed(&e, cancel) {
                    ChallengerMetrics::resolve_tx_outcome_total(ChallengerMetrics::STATUS_ERROR)
                        .increment(1);
                }
                Err(e)
            }
        }
    }

    async fn record_finality_metrics(
        &self,
        records: Vec<(Address, u64)>,
        verifier_client: &dyn AggregateVerifierClient,
    ) {
        let collection = stream::iter(records).for_each_concurrent(
            GameScanner::SCAN_CONCURRENCY,
            |(game_address, confirmed_at)| async move {
                self.record_finality_time(game_address, verifier_client, confirmed_at).await;
            },
        );
        if tokio::time::timeout(FINALITY_METRIC_TIMEOUT, collection).await.is_err() {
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

    async fn try_withdraw_if_ready<T: TxManager>(
        &mut self,
        game_address: Address,
        bond_recipient: Address,
        verifier_client: &dyn AggregateVerifierClient,
        submitter: &ChallengeSubmitter<T>,
        cancel: &CancellationToken,
    ) {
        let (weth_client, delay) = tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            result = self.weth_client_and_delay(verifier_client, game_address) => match result {
                Ok(value) => value,
                Err(e) => {
                    warn!(game = %game_address, error = %e, "failed to advance bond claim");
                    return;
                }
            },
        };

        let delay_started_at = tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            result = weth_client.withdrawal_timestamp(game_address, bond_recipient) => match result {
                Ok(value) => value,
                Err(e) => {
                    warn!(game = %game_address, error = %e, "failed to advance bond claim");
                    return;
                }
            },
        };
        if delay_started_at == 0 {
            debug!(game = %game_address, recipient = %bond_recipient, "bond marked unlocked without DelayedWETH withdrawal state");
            return;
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
            return;
        }

        match Self::send_claim_credit(game_address, "withdraw", submitter, cancel).await {
            Ok(true) => ChallengerMetrics::bonds_completed_total().increment(1),
            Ok(false) => {}
            Err(e) => Self::log_submit_error(game_address, &e, cancel),
        }
    }

    async fn send_claim_credit<T: TxManager>(
        game_address: Address,
        step: &'static str,
        submitter: &ChallengeSubmitter<T>,
        cancel: &CancellationToken,
    ) -> Result<bool, ChallengeSubmitError> {
        let calldata = encode_claim_credit_calldata();
        let result = submitter
            .send_bond_tx(game_address, game_address, calldata, cancel, || {
                ChallengerMetrics::claim_credit_tx_submitted_total().increment(1);
                info!(game = %game_address, step, "submitting claimCredit transaction");
            })
            .await;
        match &result {
            Ok(Some(tx_hash)) => {
                info!(game = %game_address, tx_hash = %tx_hash, step, "claimCredit transaction confirmed");
                ChallengerMetrics::claim_credit_tx_outcome_total(ChallengerMetrics::STATUS_SUCCESS)
                    .increment(1);
            }
            Ok(None) => {
                debug!(game = %game_address, step, "claimCredit transaction cancelled before send");
            }
            Err(e) => {
                if !Self::is_shutdown_channel_closed(e, cancel) {
                    ChallengerMetrics::claim_credit_tx_outcome_total(
                        ChallengerMetrics::STATUS_ERROR,
                    )
                    .increment(1);
                }
            }
        }
        result.map(|tx_hash| tx_hash.is_some())
    }

    async fn weth_client_and_delay(
        &mut self,
        verifier_client: &dyn AggregateVerifierClient,
        game_address: Address,
    ) -> eyre::Result<(DelayedWETHContractClient, Duration)> {
        let weth_address = verifier_client.delayed_weth(game_address).await?;
        let weth_client = DelayedWETHContractClient::new(weth_address, self.l1_rpc_url.clone())?;

        let Some(delay) = self.weth_delay else {
            let delay = weth_client.delay().await?;
            info!(delay_secs = delay.as_secs(), "DelayedWETH delay configured");
            self.weth_delay = Some(delay);
            return Ok((weth_client, delay));
        };

        Ok((weth_client, delay))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        future::Future,
        io::{ErrorKind, Read, Write},
        net::TcpListener,
        pin::Pin,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        thread,
    };

    use alloy_primitives::{B256, Bytes, U256};
    use async_trait::async_trait;
    use base_proof_contracts::{ContractError, GameAtIndex};
    use base_tx_manager::test_utils::MockTxManager;
    use futures::stream::BoxStream;
    #[cfg(feature = "metrics")]
    use metrics_util::{
        MetricKind,
        debugging::{DebugValue, DebuggingRecorder},
    };

    use super::*;
    use crate::test_utils::{
        GatedTxManager, MockAggregateVerifier, MockDisputeGameFactory, MockL2Provider,
        TEST_DISCOVERY_INTERVAL, addr, build_test_header_and_account, factory_game, mock_state,
        poll_until_parked,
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

    #[derive(Clone)]
    struct NotifyingClock {
        wall_unix: u64,
        sleep_started: Arc<tokio::sync::Notify>,
        sleep_release: Arc<tokio::sync::Notify>,
        sleep_durations: Arc<std::sync::Mutex<Vec<Duration>>>,
    }

    impl Clock for NotifyingClock {
        fn now(&self) -> Duration {
            Duration::from_secs(self.wall_unix)
        }

        fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
            self.sleep_durations.lock().unwrap().push(duration);
            let started = Arc::clone(&self.sleep_started);
            let release = Arc::clone(&self.sleep_release);
            Box::pin(async move {
                started.notify_one();
                release.notified().await;
            })
        }

        fn interval(&self, _period: Duration) -> BoxStream<'static, ()> {
            Box::pin(futures::stream::pending())
        }

        fn wall_clock_unix_secs(&self) -> u64 {
            self.wall_unix
        }
    }

    fn claim_addr() -> Address {
        Address::repeat_byte(0xCC)
    }

    fn fixed_clock(wall_unix: u64) -> FixedClock {
        FixedClock { monotonic: Duration::from_secs(wall_unix), wall_unix }
    }

    fn test_bond_manager<C: Clock>(
        claim_addresses: Vec<Address>,
        factory: Arc<dyn DisputeGameFactoryClient>,
        clock: C,
        metrics_enabled: bool,
    ) -> BondManager<C> {
        BondManager::new(
            BondManagerConfig {
                claim_addresses,
                l1_rpc_url: "http://localhost:8545".parse().unwrap(),
                lookback: 1000,
                discovery_interval: TEST_DISCOVERY_INTERVAL,
                retry_interval: Duration::from_secs(12),
                metrics_enabled,
            },
            factory,
            Arc::new(MockL2Provider::default()),
            clock,
        )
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
        rpc_url: url::Url,
        clock: FixedClock,
        metrics_enabled: bool,
    ) -> BondManager<FixedClock> {
        let factory = Arc::new(MockDisputeGameFactory::new(vec![factory_game(0, 0)]));
        let mut l2_provider = MockL2Provider::default();
        let (header, account) = build_test_header_and_account(100, B256::ZERO);
        l2_provider.insert_block(100, header, account);
        BondManager::new(
            BondManagerConfig {
                claim_addresses: vec![claim_addr],
                l1_rpc_url: rpc_url,
                lookback: 1000,
                discovery_interval: TEST_DISCOVERY_INTERVAL,
                retry_interval: Duration::from_secs(12),
                metrics_enabled,
            },
            factory,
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

    fn rpc_id(request: &str) -> &str {
        let Some((_, tail)) = request.split_once("\"id\"") else {
            return "0";
        };
        let Some((_, value)) = tail.split_once(':') else {
            return "0";
        };
        value
            .trim_start()
            .split([',', '}'])
            .next()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .unwrap_or("0")
    }

    fn content_length(request: &str) -> Option<usize> {
        request.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length").then(|| value.trim().parse().ok())?
        })
    }

    fn u256(value: u64) -> String {
        format!("{value:064x}")
    }

    fn delayed_weth_rpc(results: Vec<String>) -> (url::Url, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap()).parse().unwrap();
        let handle = thread::spawn(move || {
            for result in results {
                let mut stream = (0..100)
                    .find_map(|_| match listener.accept() {
                        Ok((stream, _)) => Some(stream),
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10));
                            None
                        }
                        Err(e) => panic!("accept failed: {e}"),
                    })
                    .expect("timed out waiting for DelayedWETH request");
                let mut request = Vec::new();
                let mut buffer = [0; 1024];
                loop {
                    let read = stream.read(&mut buffer).unwrap();
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                    let text = String::from_utf8_lossy(&request);
                    let Some((headers, body)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    if body.len() >= content_length(headers).unwrap_or(0) {
                        break;
                    }
                }

                let request = String::from_utf8_lossy(&request);
                let body = format!(
                    r#"{{"jsonrpc":"2.0","id":{},"result":"0x{}"}}"#,
                    rpc_id(&request),
                    result
                );
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body,
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        (url, handle)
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
            "http://localhost:8545".parse().unwrap(),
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
        let (submitter, _) =
            bond_submitter(vec![Ok(MockTxManager::receipt_with_status(true, B256::ZERO))]);
        let mut mgr = manager(
            claim_addr,
            "http://localhost:8545".parse().unwrap(),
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
    async fn scan_advances_all_bonds_before_waiting_for_finality_metrics() {
        let claim_addr = claim_addr();
        let state = game_state(Address::repeat_byte(0xDD), claim_addr, 0, false);
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (addr(0), state.clone()),
            (addr(1), state),
        ])));
        let factory =
            Arc::new(MockDisputeGameFactory::new(vec![factory_game(0, 0), factory_game(1, 0)]));
        let mut l2_provider = MockL2Provider::default();
        let (header, account) = build_test_header_and_account(100, B256::ZERO);
        l2_provider.insert_block(100, header, account);
        l2_provider.header_delay = Some(FINALITY_METRIC_TIMEOUT + Duration::from_secs(1));
        let mut mgr = BondManager::new(
            BondManagerConfig {
                claim_addresses: vec![claim_addr],
                l1_rpc_url: "http://localhost:8545".parse().unwrap(),
                lookback: 1000,
                discovery_interval: TEST_DISCOVERY_INTERVAL,
                retry_interval: Duration::from_secs(12),
                metrics_enabled: true,
            },
            factory,
            Arc::new(l2_provider),
            fixed_clock(2_000_000_000),
        );
        let (submitter, tx_manager) = bond_submitter(vec![
            Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
            Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
        ]);

        let scan = tokio::spawn(async move {
            mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new()).await
        });
        tokio::task::yield_now().await;

        assert_eq!(tx_manager.recorded_calls().len(), 2);

        tokio::time::advance(FINALITY_METRIC_TIMEOUT).await;
        scan.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn scan_ignores_zero_zk_prover_match() {
        let state = game_state(Address::repeat_byte(0xDD), Address::ZERO, 0, false);
        let verifier = verifier(state);
        let (submitter, tx_manager) = bond_submitter(vec![]);
        let mut mgr = manager(
            Address::ZERO,
            "http://localhost:8545".parse().unwrap(),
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
            "http://localhost:8545".parse().unwrap(),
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
        let (rpc_url, handle) =
            delayed_weth_rpc(vec![u256(60), format!("{}{}", u256(1), u256(100))]);
        let (submitter, tx_manager) = bond_submitter(vec![]);
        let mut mgr = manager(claim_addr, rpc_url, fixed_clock(150), false);

        mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();
        handle.join().unwrap();

        assert_eq!(verifier.delayed_weth_reads.lock().unwrap().len(), 1);
        assert!(tx_manager.recorded_calls().is_empty());
    }

    #[tokio::test]
    async fn scan_withdraws_after_delayed_weth_timestamp() {
        let claim_addr = claim_addr();
        let state = game_state(claim_addr, Address::ZERO, 2_000_000_000, true);
        let verifier = verifier(state);
        let (rpc_url, handle) =
            delayed_weth_rpc(vec![u256(60), format!("{}{}", u256(1), u256(100))]);
        let (submitter, tx_manager) =
            bond_submitter(vec![Ok(MockTxManager::receipt_with_status(true, B256::ZERO))]);
        let mut mgr = manager(claim_addr, rpc_url, fixed_clock(160), false);

        mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
            .await
            .unwrap();
        handle.join().unwrap();

        assert_eq!(verifier.delayed_weth_reads.lock().unwrap().len(), 1);
        assert_eq!(tx_manager.recorded_calls().len(), 1);
    }

    #[tokio::test]
    async fn run_repeats_scans_at_discovery_interval_until_cancelled() {
        let claim_addr = claim_addr();
        let initial_state = game_state(Address::repeat_byte(0xDD), claim_addr, 0, false);
        let verifier = verifier(initial_state);
        let factory = Arc::new(MockDisputeGameFactory::new(vec![factory_game(0, 0)]));
        let interval = Duration::from_secs(5);
        let sleep_started = Arc::new(tokio::sync::Notify::new());
        let sleep_release = Arc::new(tokio::sync::Notify::new());
        let sleep_durations = Arc::new(std::sync::Mutex::new(Vec::new()));
        let clock = NotifyingClock {
            wall_unix: 2_000_000_000,
            sleep_started: Arc::clone(&sleep_started),
            sleep_release: Arc::clone(&sleep_release),
            sleep_durations: Arc::clone(&sleep_durations),
        };
        let mgr = BondManager::new(
            BondManagerConfig {
                claim_addresses: vec![claim_addr],
                l1_rpc_url: "http://localhost:8545".parse().unwrap(),
                lookback: 1000,
                discovery_interval: interval,
                retry_interval: Duration::from_secs(12),
                metrics_enabled: false,
            },
            factory,
            Arc::new(MockL2Provider::default()),
            clock,
        );
        let (submitter, tx_manager) = bond_submitter(vec![
            Ok(MockTxManager::receipt_with_status(true, B256::ZERO)),
            Ok(MockTxManager::receipt_with_status(true, B256::repeat_byte(0x01))),
        ]);
        let cancel = CancellationToken::new();

        let handle = tokio::spawn(mgr.run(
            Arc::clone(&verifier) as Arc<dyn AggregateVerifierClient>,
            submitter,
            cancel.clone(),
        ));

        sleep_started.notified().await;
        assert_eq!(tx_manager.recorded_calls().len(), 1);
        assert_eq!(*sleep_durations.lock().unwrap(), vec![interval]);

        verifier
            .games
            .lock()
            .unwrap()
            .insert(addr(0), game_state(claim_addr, Address::ZERO, 2_000_000_000, false));

        sleep_release.notify_one();
        sleep_started.notified().await;
        assert_eq!(tx_manager.recorded_calls().len(), 2);
        assert_eq!(*sleep_durations.lock().unwrap(), vec![interval, interval]);

        cancel.cancel();
        handle.await.unwrap();
        assert_eq!(tx_manager.recorded_calls().len(), 2);
    }

    #[tokio::test]
    async fn run_stops_processing_remaining_actions_when_cancelled() {
        let claim_addr = claim_addr();
        let state = game_state(Address::repeat_byte(0xDD), claim_addr, 0, false);
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::from([
            (addr(0), state.clone()),
            (addr(1), state.clone()),
            (addr(2), state),
        ])));
        let factory = Arc::new(MockDisputeGameFactory::new(vec![
            factory_game(0, 0),
            factory_game(1, 0),
            factory_game(2, 0),
        ]));
        let mgr = test_bond_manager(vec![claim_addr], factory, fixed_clock(2_000_000_000), false);

        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let tx_manager = GatedTxManager::new(None, Arc::clone(&started), Arc::clone(&release));
        let calls = Arc::clone(&tx_manager.calls);
        let submitter = ChallengeSubmitter::new(tx_manager);
        let cancel = CancellationToken::new();

        let handle = tokio::spawn(mgr.run(
            verifier as Arc<dyn AggregateVerifierClient>,
            submitter,
            cancel.clone(),
        ));

        started.notified().await;
        cancel.cancel();
        release.notify_one();

        handle.await.unwrap();
        assert_eq!(calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn run_exits_immediately_when_claim_addresses_empty() {
        let verifier = verifier(game_state(claim_addr(), Address::ZERO, 0, false));
        let factory = Arc::new(MockDisputeGameFactory::new(vec![factory_game(0, 0)]));
        let mgr = test_bond_manager(vec![], factory, fixed_clock(2_000_000_000), false);
        let (submitter, tx_manager) = bond_submitter(vec![]);
        let cancel = CancellationToken::new();

        mgr.run(verifier as Arc<dyn AggregateVerifierClient>, submitter, cancel).await;

        assert!(tx_manager.recorded_calls().is_empty());
    }

    #[cfg(feature = "metrics")]
    fn record_metrics<F: Future<Output = ()>>(fut: F) -> metrics_util::debugging::Snapshot {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("test runtime must build")
                .block_on(fut);
        });
        snapshotter.snapshot()
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn shutdown_channel_closed_does_not_record_resolve_error_metric() {
        let claim_addr = claim_addr();
        let verifier = verifier(game_state(Address::repeat_byte(0xDD), claim_addr, 0, false));
        let factory = Arc::new(MockDisputeGameFactory::new(vec![factory_game(0, 0)]));
        let mgr = test_bond_manager(vec![claim_addr], factory, fixed_clock(2_000_000_000), true);
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let mut tx_manager = GatedTxManager::new(None, Arc::clone(&started), Arc::clone(&release));
        tx_manager.response_is_closed = true;
        let submitter = ChallengeSubmitter::new(tx_manager);
        let cancel = CancellationToken::new();

        let snapshot = record_metrics(async {
            let handle = tokio::spawn(mgr.run(
                verifier as Arc<dyn AggregateVerifierClient>,
                submitter,
                cancel.clone(),
            ));
            started.notified().await;
            cancel.cancel();
            release.notify_one();
            handle.await.unwrap();
        })
        .into_vec();

        let has_resolve_error = snapshot.iter().any(|(key, _, _, _)| {
            key.kind() == MetricKind::Counter
                && key.key().name() == "base_challenger.resolve_tx_outcome_total"
                && key.key().labels().any(|l| l.key() == "status" && l.value() == "error")
        });
        assert!(!has_resolve_error);
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn unexpected_channel_closed_records_resolve_error_metric() {
        let claim_addr = claim_addr();
        let verifier = verifier(game_state(Address::repeat_byte(0xDD), claim_addr, 0, false));
        let (submitter, _) = bond_submitter(vec![Err(TxManagerError::ChannelClosed)]);
        let mut mgr = manager(
            claim_addr,
            "http://localhost:8545".parse().unwrap(),
            fixed_clock(2_000_000_000),
            true,
        );

        let snapshot = record_metrics(async {
            mgr.discover_claimable_games(&*verifier, &submitter, &CancellationToken::new())
                .await
                .unwrap();
        })
        .into_vec();

        let resolve_errors = snapshot.iter().find_map(|(key, _, _, value)| {
            (key.kind() == MetricKind::Counter
                && key.key().name() == "base_challenger.resolve_tx_outcome_total"
                && key.key().labels().any(|l| l.key() == "status" && l.value() == "error"))
            .then_some(value)
        });
        assert!(matches!(resolve_errors, Some(DebugValue::Counter(1))));
    }

    #[tokio::test]
    async fn try_withdraw_if_ready_cancels_hanging_weth_rpc() {
        let claim_addr = claim_addr();
        let verifier = verifier(game_state(claim_addr, Address::ZERO, 2_000_000_000, true));
        let (submitter, tx_manager) = bond_submitter(vec![]);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rpc_url: url::Url =
            format!("http://{}", listener.local_addr().unwrap()).parse().unwrap();
        let connected = Arc::new(tokio::sync::Notify::new());
        let connected_srv = Arc::clone(&connected);
        let server_handle = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            connected_srv.notify_one();
            std::future::pending::<()>().await;
        });

        let mut mgr = manager(claim_addr, rpc_url, fixed_clock(2_000_000_000), false);
        let cancel = CancellationToken::new();
        let cancel_scan = cancel.clone();
        let scan_handle = tokio::spawn(async move {
            mgr.discover_claimable_games(&*verifier, &submitter, &cancel_scan).await
        });

        connected.notified().await;
        cancel.cancel();

        scan_handle.await.unwrap().unwrap();
        server_handle.abort();
        assert!(tx_manager.recorded_calls().is_empty());
    }

    #[tokio::test]
    async fn cancel_aborts_bond_tx_waiting_on_submitter_lock() {
        let claim_addr = claim_addr();
        let bond_game = factory_game(0, 0).proxy;
        let dispute_game = Address::repeat_byte(0xAA);
        let dispute_tx_hash = B256::repeat_byte(0x42);

        let verifier = verifier(game_state(Address::repeat_byte(0xDD), claim_addr, 0, false));
        let factory = Arc::new(MockDisputeGameFactory::new(vec![factory_game(0, 0)]));
        let mgr = test_bond_manager(vec![claim_addr], factory, fixed_clock(2_000_000_000), false);

        let dispute_started = Arc::new(tokio::sync::Notify::new());
        let dispute_release = Arc::new(tokio::sync::Notify::new());
        let mut tx_manager = GatedTxManager::new(
            Some(dispute_game),
            Arc::clone(&dispute_started),
            Arc::clone(&dispute_release),
        );
        tx_manager.tx_hash = dispute_tx_hash;
        let calls = Arc::clone(&tx_manager.calls);
        let submitter = ChallengeSubmitter::new(tx_manager);
        let cancel = CancellationToken::new();

        // Driver acquires ChallengeSubmitter's send_lock first for an in-flight dispute.
        let dispute_submitter = submitter.clone();
        let dispute_handle = tokio::spawn(async move {
            dispute_submitter
                .submit_dispute(
                    dispute_game,
                    alloy_primitives::Bytes::from_static(&[0x01]),
                    0,
                    B256::ZERO,
                    crate::DisputeIntent::Challenge,
                )
                .await
        });
        dispute_started.notified().await;

        let mut bond_fut = std::pin::pin!(mgr.run(
            Arc::clone(&verifier) as Arc<dyn AggregateVerifierClient>,
            submitter.clone(),
            cancel.clone(),
        ));
        poll_until_parked(bond_fut.as_mut());
        assert_eq!(
            verifier.game_over_reads.lock().unwrap().as_slice(),
            &[bond_game],
            "bond discovery must finish game_over and park on send_lock before cancellation",
        );
        assert_eq!(calls.lock().unwrap().len(), 1);

        // Shutdown cancels the queued bond send immediately while the dispute keeps running.
        cancel.cancel();
        bond_fut.await;
        assert_eq!(calls.lock().unwrap().iter().filter(|c| c.to == Some(bond_game)).count(), 0);

        dispute_release.notify_one();
        let submitted_hash = dispute_handle.await.unwrap().unwrap();
        assert_eq!(submitted_hash, dispute_tx_hash);
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn cancelled_claim_credit_waiting_on_lock_does_not_record_submitted_metric() {
        let claim_addr = claim_addr();
        let dispute_game = Address::repeat_byte(0xAA);
        let verifier = verifier(game_state(claim_addr, Address::ZERO, 2_000_000_000, false));
        let mut mgr = manager(
            claim_addr,
            "http://localhost:8545".parse().unwrap(),
            fixed_clock(2_000_000_000),
            true,
        );
        let dispute_started = Arc::new(tokio::sync::Notify::new());
        let dispute_release = Arc::new(tokio::sync::Notify::new());
        let tx_manager = GatedTxManager::new(
            Some(dispute_game),
            Arc::clone(&dispute_started),
            Arc::clone(&dispute_release),
        );
        let submitter = ChallengeSubmitter::new(tx_manager.clone());
        let cancel = CancellationToken::new();

        let snapshot = record_metrics(async {
            let dispute_submitter = submitter.clone();
            let dispute_handle = tokio::spawn(async move {
                dispute_submitter
                    .submit_dispute(
                        dispute_game,
                        alloy_primitives::Bytes::from_static(&[0x01]),
                        0,
                        B256::ZERO,
                        crate::DisputeIntent::Challenge,
                    )
                    .await
            });
            dispute_started.notified().await;

            // Drive discover_claimable_games until it finishes bond_claimed and parks on
            // send_lock behind the in-flight dispute.
            let mut bond_fut =
                std::pin::pin!(mgr.discover_claimable_games(&*verifier, &submitter, &cancel));
            poll_until_parked(bond_fut.as_mut());
            assert_eq!(
                verifier.bond_claimed_reads.lock().unwrap().as_slice(),
                &[addr(0)],
                "bond discovery must finish bond_claimed and park on send_lock before cancellation",
            );

            cancel.cancel();
            bond_fut.await.unwrap();

            dispute_release.notify_one();
            dispute_handle.await.unwrap().unwrap();
        })
        .into_vec();

        assert_eq!(tx_manager.recorded_calls().len(), 1);
        assert_eq!(tx_manager.recorded_calls()[0].to, Some(dispute_game));
        let scan_count = snapshot.iter().find_map(|(key, _, _, value)| {
            (key.kind() == MetricKind::Counter
                && key.key().name() == "base_challenger.bond_discovery_scans_total")
                .then_some(value)
        });
        assert!(
            matches!(scan_count, Some(DebugValue::Counter(1))),
            "bond discovery must have progressed past initial cancellation check into send_claim_credit",
        );
        let has_claim_credit_metric = snapshot.iter().any(|(key, _, _, _)| {
            key.kind() == MetricKind::Counter
                && matches!(
                    key.key().name(),
                    "base_challenger.claim_credit_tx_submitted_total"
                        | "base_challenger.claim_credit_tx_outcome_total"
                )
        });
        assert!(!has_claim_credit_metric);
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn claim_credit_records_submitted_metric_before_send_completes() {
        let claim_addr = claim_addr();
        let bond_game = factory_game(0, 0).proxy;
        let verifier = verifier(game_state(claim_addr, Address::ZERO, 2_000_000_000, false));
        let mut mgr = manager(
            claim_addr,
            "http://localhost:8545".parse().unwrap(),
            fixed_clock(2_000_000_000),
            true,
        );
        let bond_started = Arc::new(tokio::sync::Notify::new());
        let bond_release = Arc::new(tokio::sync::Notify::new());
        let tx_manager = GatedTxManager::new(
            Some(bond_game),
            Arc::clone(&bond_started),
            Arc::clone(&bond_release),
        );
        let submitter = ChallengeSubmitter::new(tx_manager);
        let cancel = CancellationToken::new();

        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let counter_value = |snapshot: &[(
            metrics_util::CompositeKey,
            Option<metrics::Unit>,
            Option<metrics::SharedString>,
            DebugValue,
        )],
                             name: &str| {
            snapshot.iter().find_map(|(key, _, _, value)| {
                if key.kind() == MetricKind::Counter
                    && key.key().name() == name
                    && let DebugValue::Counter(count) = value
                {
                    return Some(*count);
                }
                None
            })
        };

        let mut mid_snapshot = None;
        metrics::with_local_recorder(&recorder, || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("test runtime must build")
                .block_on(async {
                    let mut bond_fut = std::pin::pin!(mgr.discover_claimable_games(
                        &*verifier, &submitter, &cancel
                    ));
                    tokio::select! {
                        res = &mut bond_fut => panic!("bond scan finished before send completed: {res:?}"),
                        () = bond_started.notified() => {}
                    }

                    mid_snapshot = Some(snapshotter.snapshot().into_vec());
                    bond_release.notify_one();
                    bond_fut.await.unwrap();
                });
        });

        let mid_snapshot = mid_snapshot.expect("in-flight snapshot must be captured");
        assert_eq!(
            counter_value(&mid_snapshot, "base_challenger.claim_credit_tx_submitted_total"),
            Some(1),
            "claim_credit_tx_submitted_total must increment while tx is in flight",
        );
        assert_eq!(
            counter_value(&mid_snapshot, "base_challenger.claim_credit_tx_outcome_total"),
            None,
            "claim_credit_tx_outcome_total must stay 0 while tx is in flight",
        );

        let final_snapshot = snapshotter.snapshot().into_vec();
        assert_eq!(
            counter_value(&final_snapshot, "base_challenger.claim_credit_tx_submitted_total"),
            Some(0),
            "claim_credit_tx_submitted_total must not increment a second time after send completes",
        );
        assert_eq!(
            counter_value(&final_snapshot, "base_challenger.claim_credit_tx_outcome_total"),
            Some(1),
        );
    }

    #[tokio::test]
    async fn cancel_does_not_drop_in_flight_bond_tx_mid_send() {
        let claim_addr = claim_addr();
        let bond_game = factory_game(0, 0).proxy;
        let dispute_game = Address::repeat_byte(0xAA);
        let dispute_tx_hash = B256::repeat_byte(0x42);

        let verifier = verifier(game_state(Address::repeat_byte(0xDD), claim_addr, 0, false));
        let factory = Arc::new(MockDisputeGameFactory::new(vec![factory_game(0, 0)]));
        let mgr = test_bond_manager(vec![claim_addr], factory, fixed_clock(2_000_000_000), false);

        let bond_started = Arc::new(tokio::sync::Notify::new());
        let bond_release = Arc::new(tokio::sync::Notify::new());
        let mut tx_manager = GatedTxManager::new(
            Some(bond_game),
            Arc::clone(&bond_started),
            Arc::clone(&bond_release),
        );
        tx_manager.tx_hash = dispute_tx_hash;
        let submitter = ChallengeSubmitter::new(tx_manager.clone());
        let cancel = CancellationToken::new();

        let mut bond_fut = std::pin::pin!(mgr.run(
            verifier as Arc<dyn AggregateVerifierClient>,
            submitter.clone(),
            cancel.clone(),
        ));
        tokio::select! {
            () = &mut bond_fut => panic!("bond loop exited before entering tx_manager.send()"),
            () = bond_started.notified() => {}
        }

        let mut dispute_fut = std::pin::pin!(submitter.submit_dispute(
            dispute_game,
            alloy_primitives::Bytes::from_static(&[0x01]),
            0,
            B256::ZERO,
            crate::DisputeIntent::Challenge,
        ));
        poll_until_parked(dispute_fut.as_mut());

        // Cancelling shutdown must not drop the already-started bond send mid-flight or
        // let the dispute overtake it on the shared tx manager.
        cancel.cancel();
        poll_until_parked(bond_fut.as_mut());
        poll_until_parked(dispute_fut.as_mut());
        assert!(!tx_manager.dropped_mid_send());

        // Once the in-flight bond tx finishes, BondManager exits and the dispute drains cleanly.
        bond_release.notify_one();
        let ((), dispute_res) = tokio::join!(bond_fut, dispute_fut);
        assert_eq!(dispute_res.unwrap(), dispute_tx_hash);
        assert!(!tx_manager.dropped_mid_send());
    }

    #[tokio::test]
    async fn run_retries_at_retry_interval_after_scan_error_then_resumes_discovery_interval() {
        #[derive(Debug)]
        struct FlakyFactory {
            attempts: AtomicUsize,
            inner: MockDisputeGameFactory,
        }

        #[async_trait]
        impl DisputeGameFactoryClient for FlakyFactory {
            async fn game_count(&self) -> Result<u64, ContractError> {
                if self.attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    return Err(ContractError::Validation("transient game_count error".into()));
                }
                self.inner.game_count().await
            }

            async fn game_at_index(&self, index: u64) -> Result<GameAtIndex, ContractError> {
                self.inner.game_at_index(index).await
            }

            async fn init_bonds(&self, game_type: u32) -> Result<U256, ContractError> {
                self.inner.init_bonds(game_type).await
            }

            async fn game_impls(&self, game_type: u32) -> Result<Address, ContractError> {
                self.inner.game_impls(game_type).await
            }

            async fn games(
                &self,
                game_type: u32,
                root_claim: B256,
                extra_data: Bytes,
            ) -> Result<Address, ContractError> {
                self.inner.games(game_type, root_claim, extra_data).await
            }
        }

        let claim_addr = claim_addr();
        let factory = Arc::new(FlakyFactory {
            attempts: AtomicUsize::new(0),
            inner: MockDisputeGameFactory::new(vec![]),
        });
        let verifier = Arc::new(MockAggregateVerifier::new(HashMap::new()));
        let (submitter, _) = bond_submitter(vec![]);

        let sleep_started = Arc::new(tokio::sync::Notify::new());
        let sleep_release = Arc::new(tokio::sync::Notify::new());
        let sleep_durations = Arc::new(std::sync::Mutex::new(Vec::new()));
        let clock = NotifyingClock {
            wall_unix: 2_000_000_000,
            sleep_started: Arc::clone(&sleep_started),
            sleep_release: Arc::clone(&sleep_release),
            sleep_durations: Arc::clone(&sleep_durations),
        };
        let discovery_interval = Duration::from_secs(300);
        let retry_interval = Duration::from_secs(12);
        let mgr = BondManager::new(
            BondManagerConfig {
                claim_addresses: vec![claim_addr],
                l1_rpc_url: "http://localhost:8545".parse().unwrap(),
                lookback: 1000,
                discovery_interval,
                retry_interval,
                metrics_enabled: false,
            },
            factory,
            Arc::new(MockL2Provider::default()),
            clock,
        );
        let cancel = CancellationToken::new();

        let handle = tokio::spawn(mgr.run(
            verifier as Arc<dyn AggregateVerifierClient>,
            submitter,
            cancel.clone(),
        ));

        sleep_started.notified().await;
        assert_eq!(*sleep_durations.lock().unwrap(), vec![retry_interval]);

        sleep_release.notify_one();
        sleep_started.notified().await;
        assert_eq!(*sleep_durations.lock().unwrap(), vec![retry_interval, discovery_interval]);

        cancel.cancel();
        handle.await.unwrap();
    }
}
