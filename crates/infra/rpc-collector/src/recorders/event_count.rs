use alloy_network::{BlockResponse, Network, primitives::HeaderResponse};
use alloy_primitives::{Address, B256, LogData};
use alloy_provider::{Provider, RootProvider};
use alloy_rpc_types_eth::Filter;
use alloy_sol_types::SolEvent;
use anyhow::Context;
use async_trait::async_trait;
use base_common_consensus::Predeploys;
use tracing::error;

use crate::{
    IBalanceTracker, IFeeDisburser, IL1StandardBridge, IL2StandardBridge, IL2ToL1MessagePasser,
    IOptimismPortal, MetricNames, Metrics, Recorder, Rpc, RpcCollectorArgs,
};

/// Derives metric tags from an event log.
pub type EventTags = fn(&LogData) -> alloy_sol_types::Result<Vec<(&'static str, String)>>;

/// One contract event to count.
#[derive(Debug, Clone, Copy)]
pub struct EventRule {
    /// Emitting contract.
    pub address: Address,
    /// First topic of the event.
    pub topic: B256,
    /// Counter to increment.
    pub metric: &'static str,
    /// Tags of the counter.
    pub tags: EventTags,
}

impl EventRule {
    /// Counts event `E` of `address` as `metric`, without tags.
    pub const fn new<E: SolEvent>(address: Address, metric: &'static str) -> Self {
        Self { address, topic: E::SIGNATURE_HASH, metric, tags: |_| Ok(Vec::new()) }
    }

    /// Events counted on L1.
    pub fn l1(args: &RpcCollectorArgs) -> Vec<Self> {
        let bridge = args.l1_standard_bridge_address;
        let portal = args.optimism_portal_address;
        let initiated = MetricNames::DEPOSIT_INITIATED_COUNT;
        let finalized = MetricNames::WITHDRAWAL_FINALIZED_COUNT;
        let mut rules = vec![
            Self::new::<IL1StandardBridge::ETHBridgeInitiated>(bridge, initiated),
            Self::new::<IL1StandardBridge::ERC20BridgeInitiated>(bridge, initiated),
            Self::new::<IL1StandardBridge::ETHWithdrawalFinalized>(bridge, finalized),
            Self::new::<IL1StandardBridge::ERC20WithdrawalFinalized>(bridge, finalized),
            Self::new::<IOptimismPortal::TransactionDeposited>(portal, initiated),
            Self::new::<IOptimismPortal::WithdrawalFinalized>(portal, finalized),
        ];
        if let Some(tracker) = args.balance_tracker_address.0 {
            rules.push(Self {
                tags: |log| {
                    let event = IBalanceTracker::ReceivedFunds::decode_log_data(log)?;
                    Ok(vec![
                        ("sender", event.sender.to_string()),
                        ("amount", event.amount.to_string()),
                    ])
                },
                ..Self::new::<IBalanceTracker::ReceivedFunds>(
                    tracker,
                    MetricNames::RECEIVED_FUNDS_COUNT,
                )
            });
            rules.push(Self {
                tags: |log| {
                    let event = IBalanceTracker::SentProfit::decode_log_data(log)?;
                    Ok(vec![
                        ("profitWallet", event.profitWallet.to_string()),
                        ("success", event.success.to_string()),
                        ("balanceSent", event.balanceSent.to_string()),
                    ])
                },
                ..Self::new::<IBalanceTracker::SentProfit>(tracker, MetricNames::SENT_PROFIT_COUNT)
            });
        }
        rules
    }

    /// Events counted on L2.
    pub fn l2(args: &RpcCollectorArgs) -> Vec<Self> {
        let mut rules = vec![
            Self::new::<IL2ToL1MessagePasser::MessagePassed>(
                Predeploys::L2_TO_L1_MESSAGE_PASSER,
                MetricNames::WITHDRAWAL_INITIATED_COUNT,
            ),
            Self::new::<IL2StandardBridge::WithdrawalInitiated>(
                Predeploys::L2_STANDARD_BRIDGE,
                MetricNames::WITHDRAWAL_INITIATED_COUNT,
            ),
            Self::new::<IL2StandardBridge::DepositFinalized>(
                Predeploys::L2_STANDARD_BRIDGE,
                MetricNames::DEPOSIT_FINALIZED_COUNT,
            ),
        ];
        if let Some(disburser) = args.fee_disburser_address.0 {
            rules.push(Self::new::<IFeeDisburser::FeesDisbursed>(
                disburser,
                MetricNames::FEES_DISBURSED_COUNT,
            ));
        }
        rules
    }
}

/// Counts contract events in each block, using one log query for all rules.
#[derive(Debug, Clone)]
pub struct EventCountRecorder<N: Network> {
    provider: RootProvider<N>,
    rules: Vec<EventRule>,
}

impl<N: Network> EventCountRecorder<N> {
    /// Creates a recorder counting the events that match `rules`.
    pub const fn new(provider: RootProvider<N>, rules: Vec<EventRule>) -> Self {
        Self { provider, rules }
    }
}

#[async_trait]
impl<N: Network> Recorder<N> for EventCountRecorder<N> {
    fn name(&self) -> &'static str {
        "event_count"
    }

    async fn record(&mut self, block: &N::BlockResponse, metrics: &Metrics) -> anyhow::Result<()> {
        let filter = Filter::new()
            .at_block_hash(block.header().hash())
            .address(self.rules.iter().map(|rule| rule.address).collect::<Vec<_>>())
            .event_signature(self.rules.iter().map(|rule| rule.topic).collect::<Vec<_>>());
        let logs =
            Rpc::retry(self.name(), block.header(), async || self.provider.get_logs(&filter).await)
                .await
                .context("failed to fetch event logs")?;

        for log in &logs {
            // The query also returns a watched topic emitted by a contract watched for another one.
            let matching = self
                .rules
                .iter()
                .filter(|rule| rule.address == log.address() && Some(&rule.topic) == log.topic0());
            for rule in matching {
                match (rule.tags)(log.data()) {
                    Ok(tags) => {
                        let tags: Vec<_> =
                            tags.iter().map(|(key, value)| (*key, value.as_str())).collect();
                        metrics.count(rule.metric, 1, &tags);
                    }
                    Err(error) => {
                        error!(
                            metric = rule.metric,
                            address = %rule.address,
                            error = %error,
                            "failed to decode event"
                        );
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use alloy_json_rpc::ErrorPayload;
    use alloy_network::Ethereum;
    use alloy_primitives::{Bytes, U256, address};
    use alloy_rpc_types_eth::Log;
    use alloy_transport::mock::Asserter;
    use rstest::rstest;
    use serde_json::json;
    use tokio::time::Instant;

    use super::*;
    use crate::{
        UnixTime,
        test_utils::{MetricsCapture, MockRpc, TestArgs, TestBlock, TestLog},
    };

    const TRACKER: Address = Address::repeat_byte(0xb1);
    const WALLET: Address = address!("5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAed");

    fn bare(address: Address, topic: B256) -> Log {
        TestLog::emitted_by(address, LogData::new_unchecked(vec![topic], Bytes::new()))
    }

    async fn count(rules: Vec<EventRule>, logs: Vec<Log>) -> Vec<String> {
        let asserter = Asserter::new();
        let capture = MetricsCapture::new();
        asserter.push_success(&logs);
        EventCountRecorder::<Ethereum>::new(MockRpc::provider(&asserter), rules)
            .record(&TestBlock::l1(10), &capture.metrics)
            .await
            .unwrap();
        capture.lines()
    }

    /// Records one withdrawal rule for a block of the given age.
    async fn record_aged(asserter: &Asserter, age_seconds: u64) -> anyhow::Result<Vec<String>> {
        let capture = MetricsCapture::new();
        let mut block = TestBlock::l1(10);
        block.header.inner.timestamp = UnixTime::now().as_secs() - age_seconds;
        let rule = EventRule::new::<IOptimismPortal::WithdrawalFinalized>(TRACKER, "test.count");
        EventCountRecorder::<Ethereum>::new(MockRpc::provider(asserter), vec![rule])
            .record(&block, &capture.metrics)
            .await?;
        Ok(capture.lines())
    }

    fn withdrawal() -> Vec<Log> {
        vec![bare(TRACKER, IOptimismPortal::WithdrawalFinalized::SIGNATURE_HASH)]
    }

    #[tokio::test]
    async fn counts_l1_bridge_and_portal_events() {
        let args = TestArgs::parse(&[]);
        let bridge = args.l1_standard_bridge_address;
        let portal = args.optimism_portal_address;
        let logs = vec![
            bare(bridge, IL1StandardBridge::ETHBridgeInitiated::SIGNATURE_HASH),
            bare(bridge, IL1StandardBridge::ERC20BridgeInitiated::SIGNATURE_HASH),
            bare(portal, IOptimismPortal::TransactionDeposited::SIGNATURE_HASH),
            bare(bridge, IL1StandardBridge::ETHWithdrawalFinalized::SIGNATURE_HASH),
            bare(bridge, IL1StandardBridge::ERC20WithdrawalFinalized::SIGNATURE_HASH),
            bare(portal, IOptimismPortal::WithdrawalFinalized::SIGNATURE_HASH),
        ];
        assert_eq!(
            count(EventRule::l1(&args), logs).await,
            [
                "base.deposit.initiated.count:1|c",
                "base.deposit.initiated.count:1|c",
                "base.deposit.initiated.count:1|c",
                "base.withdrawal.finalized.count:1|c",
                "base.withdrawal.finalized.count:1|c",
                "base.withdrawal.finalized.count:1|c",
            ]
        );
    }

    #[tokio::test]
    async fn counts_l2_events() {
        let disburser = Address::repeat_byte(0xfd);
        let args = TestArgs::parse(&[&format!("--fee-disburser-address={disburser}")]);
        let passer = Predeploys::L2_TO_L1_MESSAGE_PASSER;
        let bridge = Predeploys::L2_STANDARD_BRIDGE;
        let logs = vec![
            bare(passer, IL2ToL1MessagePasser::MessagePassed::SIGNATURE_HASH),
            bare(bridge, IL2StandardBridge::WithdrawalInitiated::SIGNATURE_HASH),
            bare(bridge, IL2StandardBridge::DepositFinalized::SIGNATURE_HASH),
            bare(disburser, IFeeDisburser::FeesDisbursed::SIGNATURE_HASH),
        ];
        assert_eq!(
            count(EventRule::l2(&args), logs).await,
            [
                "base.withdrawal.initiated.count:1|c",
                "base.withdrawal.initiated.count:1|c",
                "base.deposit.finalized.count:1|c",
                "base.fees.disbursed.count:1|c",
            ]
        );
    }

    #[tokio::test]
    async fn ignores_a_watched_topic_from_another_watched_contract() {
        let args = TestArgs::parse(&[]);
        let logs = vec![bare(
            args.optimism_portal_address,
            IL1StandardBridge::ETHBridgeInitiated::SIGNATURE_HASH,
        )];
        assert!(count(EventRule::l1(&args), logs).await.is_empty());
    }

    #[tokio::test]
    async fn tags_balance_tracker_events_and_skips_undecodable_ones() {
        let args = TestArgs::parse(&[&format!("--balance-tracker-address={TRACKER}")]);
        let received = IBalanceTracker::ReceivedFunds {
            sender: WALLET,
            amount: U256::from(10).pow(U256::from(20)),
        };
        let sent = IBalanceTracker::SentProfit {
            profitWallet: WALLET,
            success: true,
            balanceSent: U256::from(7),
        };
        let logs = vec![
            bare(TRACKER, IBalanceTracker::ReceivedFunds::SIGNATURE_HASH),
            TestLog::emitted_by(TRACKER, received.encode_log_data()),
            TestLog::emitted_by(TRACKER, sent.encode_log_data()),
        ];
        assert_eq!(
            count(EventRule::l1(&args), logs).await,
            [
                "base.received.funds.count:1|c|#sender:0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAed,amount:100000000000000000000",
                "base.sent.profit.count:1|c|#profitWallet:0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAed,success:true,balanceSent:7",
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn counts_once_after_a_transient_error() {
        let asserter = Asserter::new();
        asserter.push_failure_msg("unknown block");
        asserter.push_success(&withdrawal());
        assert_eq!(record_aged(&asserter, 0).await.unwrap(), ["test.count:1|c"]);
    }

    #[tokio::test(start_paused = true)]
    async fn gives_up_after_three_retries() {
        let asserter = Asserter::new();
        for _ in 0..4 {
            asserter.push_failure_msg("unknown block");
        }
        asserter.push_success(&withdrawal());
        let start = Instant::now();
        record_aged(&asserter, 0).await.unwrap_err();
        assert_eq!(MockRpc::requests(&asserter).len(), 4);
        let delays = Duration::from_millis(200 + 400 + 800);
        // The timer rounds each delay up to the next millisecond.
        assert!((delays..delays + Duration::from_millis(10)).contains(&start.elapsed()));
    }

    #[rstest]
    #[case::invalid_request(-32600)]
    #[case::method_not_found(-32601)]
    #[case::invalid_params(-32602)]
    #[tokio::test(start_paused = true)]
    async fn does_not_retry_permanent_errors(#[case] code: i64) {
        let asserter = Asserter::new();
        asserter.push_failure(ErrorPayload { code, message: "rejected".into(), data: None });
        asserter.push_success(&withdrawal());
        record_aged(&asserter, 0).await.unwrap_err();
    }

    #[tokio::test(start_paused = true)]
    async fn does_not_retry_undecodable_responses() {
        let asserter = Asserter::new();
        asserter.push_success(&"not logs");
        asserter.push_success(&withdrawal());
        record_aged(&asserter, 0).await.unwrap_err();
    }

    #[tokio::test(start_paused = true)]
    async fn does_not_retry_for_an_old_block() {
        let asserter = Asserter::new();
        asserter.push_failure_msg("unknown block");
        asserter.push_success(&withdrawal());
        record_aged(&asserter, 31).await.unwrap_err();
    }

    #[tokio::test]
    async fn queries_the_block_once_and_reports_errors() {
        let asserter = Asserter::new();
        let capture = MetricsCapture::new();
        asserter.push_failure_msg("unavailable");
        let mut block = TestBlock::l1(10);
        block.header.hash = B256::repeat_byte(0xaa);
        let topic = IOptimismPortal::WithdrawalFinalized::SIGNATURE_HASH;
        let rule = EventRule::new::<IOptimismPortal::WithdrawalFinalized>(TRACKER, "test.count");
        EventCountRecorder::<Ethereum>::new(MockRpc::provider(&asserter), vec![rule])
            .record(&block, &capture.metrics)
            .await
            .unwrap_err();

        assert!(capture.lines().is_empty());
        let filter = json!({
            "blockHash": block.header.hash,
            "address": TRACKER,
            "topics": [topic],
        });
        let expected = ("eth_getLogs".to_string(), json!([filter]));
        assert_eq!(MockRpc::requests(&asserter), [expected]);
    }
}
