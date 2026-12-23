use std::time::Duration;

use alloy_consensus::{BlockHeader, Transaction};
use alloy_network::Network;
use alloy_provider::{Provider, RootProvider};
use anyhow::Context;
use base_common_network::Base;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, warn};

use crate::{MetricNames, Metrics, Rpc, UnixTime};

/// Measures the blocks that a shadow builder composed, read from its own RPC.
///
/// The builder serves a block it built until the canonical block of that height arrives and it
/// reorgs. A height is therefore read only after the head has moved past it, so the block is
/// sealed, and is discarded when older than [`Self::MAX_AGE`], because it may be canonical by then.
#[derive(Debug)]
pub struct ShadowBlockComposer {
    canary: String,
    provider: RootProvider<Base>,
    poll_interval: Duration,
    metrics: Metrics,
    last_block: Option<u64>,
}

impl ShadowBlockComposer {
    /// Oldest block still attributed to the builder. Reorgs to the canonical chain happen after 15
    /// to 20 seconds.
    pub const MAX_AGE: Duration = Duration::from_secs(10);
    /// Most blocks read in one poll. After a stall, older ones are past [`Self::MAX_AGE`] anyway.
    pub const MAX_CATCH_UP: u64 = 16;

    /// Creates a composer for the builder that `provider` connects to, tagged `canary`.
    pub const fn new(
        canary: String,
        provider: RootProvider<Base>,
        poll_interval: Duration,
        metrics: Metrics,
    ) -> Self {
        Self { canary, provider, poll_interval, metrics, last_block: None }
    }

    /// Polls until cancelled.
    pub async fn run(mut self, cancel: CancellationToken) -> anyhow::Result<()> {
        let mut ticker = tokio::time::interval(self.poll_interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let polls = async {
            loop {
                ticker.tick().await;
                self.poll().await;
            }
        };
        cancel.run_until_cancelled(polls).await;
        Ok(())
    }

    /// Inspects the blocks sealed since the last poll. The first poll only finds the head.
    pub async fn poll(&mut self) {
        let head = match self.provider.get_block_number().await {
            Ok(head) => head,
            Err(error) => {
                self.metrics.count(MetricNames::SHADOW_BLOCK_ERROR, 1, &[("canary", &self.canary)]);
                error!(canary = %self.canary, error = %error, "failed to fetch shadow builder head");
                return;
            }
        };
        let Some(sealed) = head.checked_sub(1) else { return };
        let last = *self.last_block.get_or_insert(sealed);
        for number in (last + 1).max(head.saturating_sub(Self::MAX_CATCH_UP))..=sealed {
            if let Err(error) = self.inspect(number).await {
                self.metrics.count(MetricNames::SHADOW_BLOCK_ERROR, 1, &[("canary", &self.canary)]);
                error!(
                    canary = %self.canary,
                    block = number,
                    error = %format!("{error:#}"),
                    "failed to read shadow block"
                );
            }
        }
        self.last_block = Some(last.max(sealed));
    }

    /// Reads and measures one block. A block that cannot be read is not retried.
    pub async fn inspect(&self, number: u64) -> anyhow::Result<()> {
        let block =
            Rpc::block_by_number(&self.provider, number).await?.context("block not found")?;
        let tags = [("canary", self.canary.as_str())];

        let age = UnixTime::age_seconds(block.header.timestamp());
        if age > Self::MAX_AGE.as_secs_f64() {
            self.metrics.count(MetricNames::SHADOW_BLOCK_STALE, 1, &tags);
            warn!(canary = %self.canary, block = number, age_seconds = age, "skipped stale shadow block");
            return Ok(());
        }

        let transactions = block.transactions.len() as f64;
        let gas_used = block.header.gas_used() as f64;
        let descents = Self::priority_fee_descents(&block);
        self.metrics.gauge(MetricNames::SHADOW_BLOCK_TX_COUNT, transactions, &tags);
        self.metrics.gauge(MetricNames::SHADOW_BLOCK_GAS_USED, gas_used, &tags);
        self.metrics.histogram(MetricNames::SHADOW_BLOCK_TX_COUNT_PER_BLOCK, transactions, &tags);
        self.metrics.histogram(MetricNames::SHADOW_BLOCK_GAS_USED_PER_BLOCK, gas_used, &tags);
        self.metrics.gauge(MetricNames::SHADOW_BLOCK_PRIORITY_FEE_DESCENTS, descents as f64, &tags);
        debug!(canary = %self.canary, block = number, "inspected shadow block");
        Ok(())
    }

    /// Counts runs of non-increasing effective priority fees. Deposits and transactions with a fee
    /// cap below the base fee are ignored.
    pub fn priority_fee_descents(block: &<Base as Network>::BlockResponse) -> usize {
        let base_fee = block.header.base_fee_per_gas().unwrap_or_default();
        let mut runs = 0;
        let mut previous = None;
        for tip in block
            .transactions
            .txns()
            .filter(|transaction| !transaction.inner.inner.is_deposit())
            .filter_map(|transaction| transaction.effective_tip_per_gas(base_fee))
        {
            if previous.is_none_or(|previous| tip > previous) {
                runs += 1;
            }
            previous = Some(tip);
        }
        runs
    }
}

#[cfg(test)]
mod tests {
    use alloy_transport::mock::Asserter;
    use rstest::rstest;

    use super::*;
    use crate::test_utils::{MetricsCapture, MockRpc, TestBlock};

    /// A composer that has inspected blocks up to `last_block`.
    fn composer(
        asserter: &Asserter,
        capture: &MetricsCapture,
        last_block: Option<u64>,
    ) -> ShadowBlockComposer {
        let mut composer = ShadowBlockComposer::new(
            "rc".to_string(),
            MockRpc::provider(asserter),
            Duration::from_secs(1),
            capture.metrics.clone(),
        );
        composer.last_block = last_block;
        composer
    }

    /// Drains the numbers of the requested blocks.
    fn reads(asserter: &Asserter) -> Vec<String> {
        asserter
            .take_requests()
            .iter()
            .filter(|request| request.method() == "eth_getBlockByNumber")
            .map(|request| request.params().unwrap().get().to_string())
            .collect()
    }

    #[tokio::test]
    async fn reports_sealed_blocks_after_the_first_poll() {
        let (asserter, capture) = (Asserter::new(), MetricsCapture::new());
        let mut composer = composer(&asserter, &capture, None);
        asserter.push_success(&"0x63");
        composer.poll().await;
        assert!(reads(&asserter).is_empty());

        asserter.push_success(&"0x64");
        let mut block =
            TestBlock::with_tips(99, UnixTime::now().as_secs(), &[None, Some(500), Some(400)]);
        block.header.inner.inner.gas_used = 17_785_090;
        asserter.push_success(&block);
        composer.poll().await;
        assert_eq!(reads(&asserter), [r#"["0x63",true]"#]);
        assert_eq!(
            capture.lines(),
            [
                "base.shadow.block.tx.count:3|g|#canary:rc",
                "base.shadow.block.gas.used:17785090|g|#canary:rc",
                "base.shadow.block.tx.per_block:3|h|#canary:rc",
                "base.shadow.block.gas.per_block:17785090|h|#canary:rc",
                "base.shadow.block.priorityfee.descents:1|g|#canary:rc",
            ]
        );

        asserter.push_success(&"0x64");
        composer.poll().await;
        assert!(reads(&asserter).is_empty());
    }

    #[tokio::test]
    async fn bounds_catch_up_and_counts_stale_blocks() {
        let (asserter, capture) = (Asserter::new(), MetricsCapture::new());
        asserter.push_success(&"0xc8");
        let timestamp = UnixTime::now().as_secs() - 15;
        for number in 184..200 {
            asserter.push_success(&TestBlock::empty(number, timestamp));
        }
        composer(&asserter, &capture, Some(1)).poll().await;

        let expected: Vec<_> =
            (184..200).map(|number| format!(r#"["{number:#x}",true]"#)).collect();
        assert_eq!(reads(&asserter), expected);
        assert_eq!(capture.lines(), ["base.shadow.block.stale:1|c|#canary:rc"; 16]);
    }

    #[tokio::test]
    async fn counts_failures_and_continues_with_the_next_block() {
        let (asserter, capture) = (Asserter::new(), MetricsCapture::new());
        let mut composer = composer(&asserter, &capture, Some(97));
        asserter.push_failure_msg("unavailable");
        composer.poll().await;
        assert_eq!(capture.lines(), ["base.shadow.block.error:1|c|#canary:rc"]);

        asserter.push_success(&"0x64");
        asserter.push_success(&None::<()>);
        asserter.push_success(&TestBlock::empty(99, UnixTime::now().as_secs()));
        composer.poll().await;
        let lines = capture.lines();
        assert_eq!(lines[0], "base.shadow.block.error:1|c|#canary:rc");
        assert_eq!(lines[1], "base.shadow.block.tx.count:0|g|#canary:rc");
    }

    #[tokio::test]
    async fn a_regressing_head_does_not_repeat_blocks() {
        let (asserter, capture) = (Asserter::new(), MetricsCapture::new());
        let mut composer = composer(&asserter, &capture, Some(99));
        for head in ["0x0", "0x32", "0x64"] {
            asserter.push_success(&head);
            composer.poll().await;
        }
        assert!(reads(&asserter).is_empty());
    }

    #[rstest]
    #[case::sorted(&[Some(500), Some(400), Some(300)], 1)]
    #[case::ties(&[Some(500), Some(500), Some(500)], 1)]
    #[case::ascent(&[Some(500), Some(600), Some(400)], 2)]
    #[case::deposits_are_skipped(&[None, Some(500), None, Some(400), None], 1)]
    #[case::single(&[Some(500)], 1)]
    #[case::three_runs(&[Some(100), Some(80), Some(90), Some(70), Some(85), Some(65)], 3)]
    #[case::every_increase(&[Some(100), Some(200), Some(300)], 3)]
    #[case::ties_around_an_increase(&[Some(100), Some(100), Some(200), Some(200)], 2)]
    #[case::zero_tips(&[Some(0), Some(0)], 1)]
    #[case::empty(&[], 0)]
    #[case::only_deposits(&[None, None], 0)]
    fn counts_priority_fee_descents(#[case] tips: &[Option<u128>], #[case] expected: usize) {
        let block = TestBlock::with_tips(1, 0, tips);
        assert_eq!(ShadowBlockComposer::priority_fee_descents(&block), expected);
    }

    #[test]
    fn descents_ignore_fee_caps_below_the_base_fee() {
        let mut block = TestBlock::with_tips(1, 0, &[Some(500), Some(1), Some(400)]);
        block.header.inner.inner.base_fee_per_gas = Some(TestBlock::BASE_FEE + 2);
        assert_eq!(ShadowBlockComposer::priority_fee_descents(&block), 1);
    }
}
