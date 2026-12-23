use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use alloy_contract::Error as ContractError;
use alloy_network::Ethereum;
use alloy_primitives::Address;
use alloy_provider::{Provider, RootProvider};
use alloy_rpc_types_eth::{Block, Filter, Log};
use alloy_sol_types::SolEvent;
use anyhow::Context;
use async_trait::async_trait;
use base_proof_primitives::{PROOF_TYPE_TEE, PROOF_TYPE_ZK};
use futures::{StreamExt, stream};
use tokio::time::sleep;
use tracing::error;

use crate::{
    ErrorChain, IAggregateVerifier, IDisputeGameFactory, IFaultDisputeGame, MetricNames, Metrics,
    Recorder, Rpc,
};

/// Counts proofs and challenges of the dispute games registered in a factory.
#[derive(Debug, Clone)]
pub struct AggregateVerifierRecorder {
    provider: RootProvider<Ethereum>,
    factory: Address,
}

impl AggregateVerifierRecorder {
    /// Most emitters checked at the same time.
    pub const MAX_CONCURRENT_CHECKS: usize = 16;
    /// Longest the checks of one block take in total. Any contract can emit the watched events, so
    /// this stays below the 12 second L1 block time to keep floods of them from leaving the
    /// collector behind the chain.
    pub const CHECK_BUDGET: Duration = Duration::from_secs(10);

    /// Creates a recorder for the games of `factory`.
    pub const fn new(provider: RootProvider<Ethereum>, factory: Address) -> Self {
        Self { provider, factory }
    }

    /// Whether the factory lists `address` as a game as of L1 block `number`. Any contract can
    /// emit the watched events, so failing to describe itself as a game means it is not one.
    pub async fn is_registered(&self, number: u64, address: Address) -> anyhow::Result<bool> {
        let game = IFaultDisputeGame::new(address, &self.provider);
        let data = match game.gameData().block(number.into()).call().await {
            Ok(data) => data,
            Err(error) if Self::is_not_a_game(&error) => return Ok(false),
            Err(error) => return Err(error).context("failed to read game data"),
        };
        let registered = IDisputeGameFactory::new(self.factory, &self.provider)
            .games(data.gameType, data.rootClaim, data.extraData)
            .block(number.into())
            .call()
            .await
            .context("failed to look up game")?;
        Ok(registered.proxy == address)
    }

    /// Checks each distinct emitter of `logs` once. Emitters that could not be checked count as not
    /// registered, and those not checked within [`Self::CHECK_BUDGET`] are missing from the result.
    pub async fn registrations(&self, number: u64, logs: &[Log]) -> HashMap<Address, bool> {
        let mut seen = HashSet::new();
        let emitters: Vec<_> =
            logs.iter().map(Log::address).filter(|address| seen.insert(*address)).collect();
        let total = emitters.len();
        let registrations: HashMap<_, _> = stream::iter(emitters)
            .map(|address| async move {
                let registered =
                    self.is_registered(number, address).await.unwrap_or_else(|error| {
                        error!(
                            address = %address,
                            error = %ErrorChain(error.as_ref()),
                            "failed to validate game registration"
                        );
                        false
                    });
                (address, registered)
            })
            .buffer_unordered(Self::MAX_CONCURRENT_CHECKS)
            .take_until(sleep(Self::CHECK_BUDGET))
            .collect()
            .await;
        let unchecked = total - registrations.len();
        if unchecked > 0 {
            error!(block = number, unchecked, "ran out of time to validate game registrations");
        }
        registrations
    }

    /// Whether a call failed because of the contract itself: it reverted, has no code, or
    /// returned something else.
    pub fn is_not_a_game(error: &ContractError) -> bool {
        match error {
            ContractError::ZeroData(..) | ContractError::AbiError(_) => true,
            ContractError::TransportError(error) => error.as_error_resp().is_some_and(|response| {
                response.message.to_lowercase().contains("execution reverted")
            }),
            _ => false,
        }
    }

    /// Counts one event of a registered game.
    pub fn count(log: &Log, metrics: &Metrics) -> anyhow::Result<()> {
        if log.topic0() == Some(&IAggregateVerifier::Challenged::SIGNATURE_HASH) {
            metrics.count(MetricNames::AGGREGATE_VERIFIER_CHALLENGED_COUNT, 1, &[]);
            return Ok(());
        }
        let proof_type = match IAggregateVerifier::Proved::decode_log_data(log.data())?.proofType {
            PROOF_TYPE_TEE => "tee",
            PROOF_TYPE_ZK => "zk",
            other => anyhow::bail!("unknown proof type {other}"),
        };
        let tags = [("proof_type", proof_type)];
        metrics.count(MetricNames::AGGREGATE_VERIFIER_PROVED_COUNT, 1, &tags);
        Ok(())
    }
}

#[async_trait]
impl Recorder<Ethereum> for AggregateVerifierRecorder {
    fn name(&self) -> &'static str {
        "aggregate_verifier"
    }

    async fn record(&mut self, block: &Block, metrics: &Metrics) -> anyhow::Result<()> {
        let filter = Filter::new().at_block_hash(block.header.hash).event_signature(vec![
            IAggregateVerifier::Proved::SIGNATURE_HASH,
            IAggregateVerifier::Challenged::SIGNATURE_HASH,
        ]);
        let logs =
            Rpc::retry(self.name(), &block.header, async || self.provider.get_logs(&filter).await)
                .await
                .context("failed to fetch game logs")?;

        let registrations = self.registrations(block.header.number, &logs).await;
        for log in &logs {
            let address = log.address();
            let registered = registrations.get(&address).copied().unwrap_or_default();
            if registered && let Err(error) = Self::count(log, metrics) {
                error!(address = %address, error = %error, "failed to decode Proved event");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::task::{Context, Poll};

    use alloy_json_rpc::{RequestPacket, ResponsePacket};
    use alloy_primitives::{B256, Bytes, LogData, U256};
    use alloy_rpc_client::RpcClient;
    use alloy_sol_types::SolCall;
    use alloy_transport::{
        TransportError, TransportFut,
        mock::{Asserter, MockTransport},
    };
    use rstest::rstest;
    use serde_json::json;
    use tokio::time::Instant;
    use tower::Service;

    use super::*;
    use crate::{
        UnixTime,
        test_utils::{MetricsCapture, MockRpc, TestBlock, TestLog},
    };

    const FACTORY: Address = Address::repeat_byte(0x0f);
    const GAME: Address = Address::repeat_byte(0x22);
    const OTHER: Address = Address::repeat_byte(0x33);
    const PROPOSER: Address = Address::repeat_byte(0x11);

    fn proved(address: Address, proof_type: u8) -> Log {
        let event = IAggregateVerifier::Proved { proposer: PROPOSER, proofType: proof_type };
        TestLog::emitted_by(address, event.encode_log_data())
    }

    fn challenged(address: Address) -> Log {
        let event = IAggregateVerifier::Challenged {
            challenger: PROPOSER,
            intermediateRootIndex: U256::ZERO,
        };
        TestLog::emitted_by(address, event.encode_log_data())
    }

    /// Never answers calls to `hanging` and serves other requests from the queue. Hand-rolled
    /// because the mock transport answers every request immediately.
    #[derive(Debug, Clone)]
    struct HangingTransport {
        inner: MockTransport,
        hanging: Address,
    }

    impl Service<RequestPacket> for HangingTransport {
        type Response = ResponsePacket;
        type Error = TransportError;
        type Future = TransportFut<'static>;

        fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            self.inner.poll_ready(cx)
        }

        fn call(&mut self, request: RequestPacket) -> Self::Future {
            let target = format!("\"to\":\"{:?}\"", self.hanging);
            let hangs = request.requests().iter().any(|request| {
                request.params().is_some_and(|params| params.get().contains(&target))
            });
            if hangs { Box::pin(std::future::pending()) } else { self.inner.call(request) }
        }
    }

    /// Queues the calls resolving a game whose claim the factory maps to `registered`.
    fn push_registration(asserter: &Asserter, registered: Address) {
        let data = IFaultDisputeGame::gameDataCall::abi_encode_returns(
            &IFaultDisputeGame::gameDataReturn {
                gameType: 1,
                rootClaim: B256::repeat_byte(0xcc),
                extraData: Bytes::from_static(b"extra"),
            },
        );
        asserter.push_success(&Bytes::from(data));
        MockRpc::push_output(asserter, (registered, 0u64));
    }

    async fn record(asserter: &Asserter) -> anyhow::Result<Vec<String>> {
        let capture = MetricsCapture::new();
        let mut block = TestBlock::l1(10);
        block.header.hash = B256::repeat_byte(0xaa);
        AggregateVerifierRecorder::new(MockRpc::provider(asserter), FACTORY)
            .record(&block, &capture.metrics)
            .await?;
        Ok(capture.lines())
    }

    #[tokio::test]
    async fn counts_events_of_registered_games_only() {
        let asserter = Asserter::new();
        asserter.push_success(&vec![
            proved(GAME, 0),
            proved(OTHER, 1),
            proved(GAME, 1),
            challenged(GAME),
            challenged(OTHER),
        ]);
        push_registration(&asserter, GAME);
        push_registration(&asserter, Address::ZERO);
        assert_eq!(
            record(&asserter).await.unwrap(),
            [
                "base.aggregate_verifier.proved.count:1|c|#proof_type:tee",
                "base.aggregate_verifier.proved.count:1|c|#proof_type:zk",
                "base.aggregate_verifier.challenged.count:1|c",
            ]
        );

        let requests = MockRpc::requests(&asserter);
        assert_eq!(requests.len(), 5, "each game is resolved once");
        let (method, params) = &requests[0];
        assert_eq!(method, "eth_getLogs");
        assert_eq!(params[0]["blockHash"], json!(B256::repeat_byte(0xaa)));
        assert_eq!(params[0].get("address"), None);
        let games = IDisputeGameFactory::gamesCall {
            gameType: 1,
            rootClaim: B256::repeat_byte(0xcc),
            extraData: Bytes::from_static(b"extra"),
        };
        let (_, params) = &requests[2];
        assert_eq!(params[0]["to"], json!(FACTORY));
        assert_eq!(params[0]["input"], json!(Bytes::from(games.abi_encode())));
        assert_eq!(params[1], "0xa");
    }

    #[tokio::test]
    async fn a_failed_validation_skips_that_game_for_the_block() {
        let asserter = Asserter::new();
        asserter.push_success(&vec![proved(OTHER, 0), proved(OTHER, 0), proved(GAME, 0)]);
        asserter.push_failure_msg("out of gas");
        push_registration(&asserter, GAME);
        assert_eq!(
            record(&asserter).await.unwrap(),
            ["base.aggregate_verifier.proved.count:1|c|#proof_type:tee"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_hanging_emitter_does_not_affect_registered_games() {
        let asserter = Asserter::new();
        asserter.push_success(&vec![proved(OTHER, 0), proved(GAME, 1), challenged(GAME)]);
        push_registration(&asserter, GAME);
        let transport =
            HangingTransport { inner: MockTransport::new(asserter.clone()), hanging: OTHER };
        let provider = RootProvider::new(RpcClient::new(transport, true));
        let capture = MetricsCapture::new();
        let start = Instant::now();
        AggregateVerifierRecorder::new(provider, FACTORY)
            .record(&TestBlock::l1(10), &capture.metrics)
            .await
            .unwrap();
        assert_eq!(start.elapsed().as_secs(), AggregateVerifierRecorder::CHECK_BUDGET.as_secs());
        assert_eq!(
            capture.lines(),
            [
                "base.aggregate_verifier.proved.count:1|c|#proof_type:zk",
                "base.aggregate_verifier.challenged.count:1|c",
            ]
        );
    }

    #[tokio::test]
    async fn skips_malformed_proofs() {
        let topics = vec![IAggregateVerifier::Proved::SIGNATURE_HASH, PROPOSER.into_word()];
        let asserter = Asserter::new();
        asserter.push_success(&vec![
            TestLog::emitted_by(GAME, LogData::new_unchecked(topics, Bytes::new())),
            proved(GAME, 99),
        ]);
        push_registration(&asserter, GAME);
        assert!(record(&asserter).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_failed_log_query_is_an_error() {
        let asserter = Asserter::new();
        asserter.push_failure_msg("unavailable");
        record(&asserter).await.unwrap_err();
    }

    #[tokio::test(start_paused = true)]
    async fn counts_once_after_a_transient_log_query_error() {
        let asserter = Asserter::new();
        let capture = MetricsCapture::new();
        let mut block = TestBlock::l1(10);
        block.header.inner.timestamp = UnixTime::now().as_secs();
        asserter.push_failure_msg("unknown block");
        asserter.push_success(&vec![challenged(GAME)]);
        push_registration(&asserter, GAME);
        AggregateVerifierRecorder::new(MockRpc::provider(&asserter), FACTORY)
            .record(&block, &capture.metrics)
            .await
            .unwrap();
        assert_eq!(capture.lines(), ["base.aggregate_verifier.challenged.count:1|c"]);
    }

    #[rstest]
    #[case("execution reverted", Some(false))]
    #[case("Execution reverted: not a game", Some(false))]
    #[case("rpc down", None)]
    #[tokio::test]
    async fn only_reverts_prove_a_contract_is_not_a_game(
        #[case] message: &'static str,
        #[case] expected: Option<bool>,
    ) {
        let asserter = Asserter::new();
        asserter.push_failure_msg(message);
        let recorder = AggregateVerifierRecorder::new(MockRpc::provider(&asserter), FACTORY);
        assert_eq!(recorder.is_registered(10, GAME).await.ok(), expected);
    }

    #[rstest]
    #[case(Bytes::new())]
    #[case(Bytes::from_static(&[1]))]
    #[tokio::test]
    async fn undecodable_game_data_means_not_a_game(#[case] output: Bytes) {
        let asserter = Asserter::new();
        asserter.push_success(&output);
        let recorder = AggregateVerifierRecorder::new(MockRpc::provider(&asserter), FACTORY);
        assert!(!recorder.is_registered(10, GAME).await.unwrap());
    }
}
