//! The driver of the derivation pipeline.

use alloc::{sync::Arc, vec::Vec};
use core::fmt::Debug;

use alloy_primitives::B256;
use base_common_consensus::OpTxType;
use base_common_genesis::{BaseFeature, RollupConfig};
use base_consensus_derive::{Pipeline, PipelineError, PipelineErrorKind, Signal, SignalReceiver};
use base_protocol::L2BlockInfo;
use spin::RwLock;

use crate::{
    DriverError, DriverPhase, DriverPhaseGuard, DriverPhaseHook, DriverPipeline, DriverResult,
    Executor, PipelineCursor, TipCursor,
};

/// The Rollup Driver entrypoint.
#[derive(Debug)]
pub struct Driver<E, DP, P>
where
    E: Executor + Send + Sync + Debug,
    DP: DriverPipeline<P> + Send + Sync + Debug,
    P: Pipeline + SignalReceiver + Send + Sync + Debug,
{
    /// Marker for the pipeline type parameter.
    _marker: core::marker::PhantomData<P>,
    /// Cursor tracking the current L2 derivation state and safe head.
    pub cursor: Arc<RwLock<PipelineCursor>>,
    /// The block executor responsible for building and executing L2 blocks.
    pub executor: E,
    /// The derivation pipeline that produces block attributes from L1 data.
    pub pipeline: DP,
}

impl<E, DP, P> Driver<E, DP, P>
where
    E: Executor + Send + Sync + Debug,
    DP: DriverPipeline<P> + Send + Sync + Debug,
    P: Pipeline + SignalReceiver + Send + Sync + Debug,
{
    /// Creates a new [`Driver`] instance.
    pub const fn new(cursor: Arc<RwLock<PipelineCursor>>, executor: E, pipeline: DP) -> Self {
        Self { _marker: core::marker::PhantomData, cursor, executor, pipeline }
    }

    /// Advances the derivation pipeline to the target block number.
    ///
    /// Reports each [`DriverPhase`] to `hook`, and calls `on_block` for each derived block before
    /// advancing the cursor.
    pub async fn advance_to_target(
        &mut self,
        cfg: &RollupConfig,
        mut target: Option<u64>,
        mut hook: impl DriverPhaseHook,
        mut on_block: impl FnMut(L2BlockInfo, B256),
    ) -> DriverResult<(L2BlockInfo, B256), E::Error> {
        let mut result = None;

        loop {
            // Check if we have reached the target block number.
            let pipeline_cursor = self.cursor.read();
            let tip_cursor = pipeline_cursor.tip();
            if let Some(tb) = target
                && tip_cursor.l2_safe_head.block_info.number >= tb
            {
                info!(target: "client", "Derivation complete, reached L2 safe head.");
                return Ok(result
                    .unwrap_or((tip_cursor.l2_safe_head, tip_cursor.l2_safe_head_output_root)));
            }

            let produced = {
                let _phase = DriverPhaseGuard::start(&mut hook, DriverPhase::PayloadDerivation);
                self.pipeline.produce_payload(tip_cursor.l2_safe_head).await
            };
            let mut attributes = match produced {
                Ok(attrs) => attrs.take_inner(),
                Err(PipelineErrorKind::Critical(PipelineError::EndOfSource)) => {
                    warn!(target: "client", "Exhausted data source; Halting derivation and using current safe head.");

                    // Adjust the target block number to the current safe head, as no more blocks
                    // can be produced.
                    if target.is_some() {
                        target = Some(tip_cursor.l2_safe_head.block_info.number);
                    };

                    continue;
                }
                Err(e) => {
                    error!(target: "client", error = ?e, "Failed to produce payload");
                    return Err(e.into());
                }
            };

            self.executor.update_safe_head(tip_cursor.l2_safe_head_header.clone());
            let block_execution = DriverPhaseGuard::start(&mut hook, DriverPhase::BlockExecution);
            let outcome = match self.executor.execute_payload(attributes.clone()).await {
                Ok(outcome) => outcome,
                Err(e) => {
                    error!(target: "client", error = %e, "Failed to execute L2 block");

                    if !cfg.is_feature_active_cascading(
                        BaseFeature::DepositsOnlyOnInvalidPayload,
                        attributes.payload_attributes.timestamp,
                    ) {
                        // Pre-Holocene, discard the block if execution fails.
                        continue;
                    }

                    if !E::is_deposit_only_retryable(&e) {
                        return Err(DriverError::Executor(e));
                    }

                    // Retry with a deposit-only block.
                    warn!(target: "client", "Flushing current channel and retrying deposit only block");

                    // Flush the current batch and channel - if a block was replaced with a
                    // deposit-only block due to execution failure, the
                    // batch and channel it is contained in is forwards
                    // invalidated.
                    self.pipeline.signal(Signal::FlushChannel).await?;

                    // Strip out all transactions that are not deposits.
                    attributes.transactions = attributes.transactions.map(|txs| {
                        txs.into_iter()
                            .filter(|tx| !tx.is_empty() && tx[0] == OpTxType::Deposit as u8)
                            .collect::<Vec<_>>()
                    });

                    // Retry the execution.
                    self.executor.update_safe_head(tip_cursor.l2_safe_head_header.clone());
                    match self.executor.execute_payload(attributes.clone()).await {
                        Ok(header) => header,
                        Err(e) => {
                            error!(
                                target: "client",
                                error = %e,
                                "Critical - Failed to execute deposit-only block",
                            );
                            return Err(DriverError::Executor(e));
                        }
                    }
                }
            };
            drop(block_execution);

            // Get the pipeline origin and update the tip cursor.
            let origin = self.pipeline.origin().ok_or(PipelineError::MissingOrigin.crit())?;
            let l2_info = L2BlockInfo::from_header_and_first_tx(
                &outcome.header,
                attributes.transactions.as_ref().and_then(|txs| txs.first()),
                &self.pipeline.rollup_config().genesis,
            )?;
            let output_root = self.executor.compute_output_root().map_err(DriverError::Executor)?;
            on_block(l2_info, output_root);
            result = Some((l2_info, output_root));
            let tip_cursor = TipCursor::new(l2_info, outcome.header, output_root);
            // Advance the derivation pipeline cursor
            drop(pipeline_cursor);
            self.cursor.write().advance(origin, tip_cursor);
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::{boxed::Box, collections::VecDeque};
    use core::cell::RefCell;

    use alloy_consensus::{Header, Sealed};
    use async_trait::async_trait;
    use base_common_genesis::{BaseUpgrade, SystemConfig};
    use base_common_rpc_types_engine::BasePayloadAttributes;
    use base_consensus_derive::{OriginProvider, PipelineResult, StepResult};
    use base_proof_executor::BlockBuildingOutcome;
    use base_protocol::{AttributesWithParent, BlockInfo};

    use super::*;
    use crate::DriverPhase::{BlockExecution, PayloadDerivation};

    /// Hand-rolled because a `mockall` mock of `Pipeline` fails `clippy::result_large_err`:
    /// the generated code wraps `Result<_, PipelineErrorKind>` in closures.
    #[derive(Debug)]
    struct ScriptedPipeline {
        payloads: VecDeque<Result<AttributesWithParent, PipelineErrorKind>>,
        config: RollupConfig,
    }

    impl Iterator for ScriptedPipeline {
        type Item = AttributesWithParent;

        fn next(&mut self) -> Option<Self::Item> {
            None
        }
    }

    impl OriginProvider for ScriptedPipeline {
        fn origin(&self) -> Option<BlockInfo> {
            Some(BlockInfo::default())
        }
    }

    #[async_trait]
    impl Pipeline for ScriptedPipeline {
        fn peek(&self) -> Option<&AttributesWithParent> {
            None
        }

        async fn step(&mut self, _cursor: L2BlockInfo) -> StepResult {
            StepResult::StepFailed(PipelineError::EndOfSource.crit())
        }

        fn rollup_config(&self) -> &RollupConfig {
            &self.config
        }

        async fn system_config_by_l2_hash(
            &mut self,
            _hash: B256,
        ) -> Result<SystemConfig, PipelineErrorKind> {
            Ok(SystemConfig::default())
        }
    }

    #[async_trait]
    impl SignalReceiver for ScriptedPipeline {
        async fn signal(&mut self, _signal: Signal) -> PipelineResult<()> {
            Ok(())
        }
    }

    #[async_trait]
    impl DriverPipeline<Self> for ScriptedPipeline {
        fn flush(&mut self) {}

        async fn produce_payload(
            &mut self,
            _l2_safe_head: L2BlockInfo,
        ) -> Result<AttributesWithParent, PipelineErrorKind> {
            self.payloads.pop_front().expect("driver produced more payloads than scripted")
        }
    }

    #[derive(Debug, thiserror::Error)]
    enum ExecutionError {
        #[error("deposit-only retryable execution failure")]
        Retryable,
        #[error("fatal execution failure")]
        Fatal,
    }

    /// Hand-rolled because `Executor::is_deposit_only_retryable` is an associated function, which
    /// `mockall` mocks as process-global state that parallel tests would race on.
    #[derive(Debug)]
    struct ScriptedExecutor {
        results: VecDeque<Result<BlockBuildingOutcome, ExecutionError>>,
    }

    #[async_trait]
    impl Executor for ScriptedExecutor {
        type Error = ExecutionError;

        fn is_deposit_only_retryable(error: &Self::Error) -> bool {
            matches!(error, ExecutionError::Retryable)
        }

        async fn wait_until_ready(&mut self) {}

        fn update_safe_head(&mut self, _header: Sealed<Header>) {}

        async fn execute_payload(
            &mut self,
            _attributes: BasePayloadAttributes,
        ) -> Result<BlockBuildingOutcome, Self::Error> {
            self.results.pop_front().expect("driver executed more payloads than scripted")
        }

        fn compute_output_root(&mut self) -> Result<B256, Self::Error> {
            Ok(B256::ZERO)
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Event {
        Start(DriverPhase),
        End(DriverPhase),
        Block(u64),
    }

    /// Hand-rolled because the tests assert one call log ordered across `phase_start`,
    /// `phase_end`, and `on_block`.
    #[derive(Debug)]
    struct RecordingHook<'a>(&'a RefCell<Vec<Event>>);

    impl DriverPhaseHook for RecordingHook<'_> {
        fn phase_start(&mut self, phase: DriverPhase) {
            self.0.borrow_mut().push(Event::Start(phase));
        }

        fn phase_end(&mut self, phase: DriverPhase) {
            self.0.borrow_mut().push(Event::End(phase));
        }
    }

    /// The header of the only block the tests derive.
    fn derived_header() -> Sealed<Header> {
        Sealed::new(Header { number: 1, ..Default::default() })
    }

    /// A rollup config with Holocene active or not. The derived block is its L2 genesis, so
    /// building its `L2BlockInfo` needs no L1-info deposit.
    fn config(holocene: bool) -> RollupConfig {
        let mut config = RollupConfig::default();
        let header = derived_header();
        config.genesis.l2.number = header.number;
        config.genesis.l2.hash = header.hash();
        if holocene {
            config.upgrades.set_activation_timestamp(BaseUpgrade::Holocene, 0);
        }
        config
    }

    fn payload() -> AttributesWithParent {
        AttributesWithParent {
            attributes: BasePayloadAttributes::default(),
            parent: L2BlockInfo::default(),
            derived_from: None,
            is_last_in_span: false,
        }
    }

    fn executed() -> Result<BlockBuildingOutcome, ExecutionError> {
        Ok(BlockBuildingOutcome::from((derived_header(), Default::default())))
    }

    /// Advances from block 0 to block 1 with the scripted pipeline and executor, returning the
    /// driver result and the ordered phase and block events.
    async fn advance(
        config: RollupConfig,
        payloads: Vec<Result<AttributesWithParent, PipelineErrorKind>>,
        results: Vec<Result<BlockBuildingOutcome, ExecutionError>>,
    ) -> (DriverResult<(L2BlockInfo, B256), ExecutionError>, Vec<Event>) {
        let mut cursor = PipelineCursor::new(0, BlockInfo::default());
        cursor.advance(
            BlockInfo::default(),
            TipCursor::new(L2BlockInfo::default(), Sealed::new(Header::default()), B256::ZERO),
        );
        let executor = ScriptedExecutor { results: results.into() };
        let pipeline = ScriptedPipeline { payloads: payloads.into(), config: config.clone() };
        let mut driver = Driver::new(Arc::new(RwLock::new(cursor)), executor, pipeline);

        let events = RefCell::new(Vec::new());
        let mut hook = RecordingHook(&events);
        let result = driver
            .advance_to_target(&config, Some(1), &mut hook, |block, _| {
                events.borrow_mut().push(Event::Block(block.block_info.number));
            })
            .await;
        (result, events.into_inner())
    }

    #[tokio::test]
    async fn reports_phases_before_the_derived_block() {
        let (result, events) = advance(config(false), vec![Ok(payload())], vec![executed()]).await;

        assert_eq!(result.expect("block 1 is derived").0.block_info.number, 1);
        assert_eq!(
            events,
            [
                Event::Start(PayloadDerivation),
                Event::End(PayloadDerivation),
                Event::Start(BlockExecution),
                Event::End(BlockExecution),
                Event::Block(1),
            ]
        );
    }

    #[tokio::test]
    async fn reports_one_block_execution_phase_across_a_deposit_only_retry() {
        let (result, events) = advance(
            config(true),
            vec![Ok(payload())],
            vec![Err(ExecutionError::Retryable), executed()],
        )
        .await;

        assert_eq!(result.expect("the deposit-only retry derives block 1").0.block_info.number, 1);
        assert_eq!(
            events,
            [
                Event::Start(PayloadDerivation),
                Event::End(PayloadDerivation),
                Event::Start(BlockExecution),
                Event::End(BlockExecution),
                Event::Block(1),
            ]
        );
    }

    #[tokio::test]
    async fn ends_phases_whose_result_is_discarded() {
        let (result, events) = advance(
            config(false),
            vec![Ok(payload()), Err(PipelineError::EndOfSource.crit())],
            vec![Err(ExecutionError::Fatal)],
        )
        .await;

        assert_eq!(
            result
                .expect("source exhaustion lowers the target to the safe head")
                .0
                .block_info
                .number,
            0
        );
        assert_eq!(
            events,
            [
                Event::Start(PayloadDerivation),
                Event::End(PayloadDerivation),
                // Pre-Holocene, the failed block is discarded.
                Event::Start(BlockExecution),
                Event::End(BlockExecution),
                // Source exhaustion.
                Event::Start(PayloadDerivation),
                Event::End(PayloadDerivation),
            ]
        );
    }

    #[tokio::test]
    async fn ends_a_phase_that_fails() {
        let (result, events) =
            advance(config(true), vec![Ok(payload())], vec![Err(ExecutionError::Fatal)]).await;

        result.expect_err("post-Holocene, a non-retryable execution error is fatal");
        assert_eq!(
            events,
            [
                Event::Start(PayloadDerivation),
                Event::End(PayloadDerivation),
                Event::Start(BlockExecution),
                Event::End(BlockExecution),
            ]
        );
    }
}
