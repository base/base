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
    DriverError, DriverPhase, DriverPhaseHook, DriverPipeline, DriverResult, Executor,
    PipelineCursor, TipCursor,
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

            hook.phase_start(DriverPhase::PayloadDerivation);
            let mut attributes = match self.pipeline.produce_payload(tip_cursor.l2_safe_head).await
            {
                Ok(attrs) => attrs.take_inner(),
                Err(PipelineErrorKind::Critical(PipelineError::EndOfSource)) => {
                    hook.phase_end(DriverPhase::PayloadDerivation);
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
            hook.phase_end(DriverPhase::PayloadDerivation);

            self.executor.update_safe_head(tip_cursor.l2_safe_head_header.clone());
            hook.phase_start(DriverPhase::BlockExecution);
            let outcome = match self.executor.execute_payload(attributes.clone()).await {
                Ok(outcome) => outcome,
                Err(e) => {
                    error!(target: "client", error = %e, "Failed to execute L2 block");

                    if !cfg.is_feature_active_cascading(
                        BaseFeature::DepositsOnlyOnInvalidPayload,
                        attributes.payload_attributes.timestamp,
                    ) {
                        // Pre-Holocene, discard the block if execution fails.
                        hook.phase_end(DriverPhase::BlockExecution);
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
            hook.phase_end(DriverPhase::BlockExecution);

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
    #[derive(Debug, Default)]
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
    #[error("execution failed")]
    struct ExecutionFailed;

    mockall::mock! {
        #[derive(Debug)]
        BlockExecutor {}

        #[async_trait]
        impl Executor for BlockExecutor {
            type Error = ExecutionFailed;
            async fn wait_until_ready(&mut self);
            fn update_safe_head(&mut self, header: Sealed<Header>);
            async fn execute_payload(
                &mut self,
                attributes: BasePayloadAttributes,
            ) -> Result<BlockBuildingOutcome, ExecutionFailed>;
            fn compute_output_root(&mut self) -> Result<B256, ExecutionFailed>;
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Event {
        Start(DriverPhase),
        End(DriverPhase),
    }

    /// Hand-rolled because the tests assert one call log ordered across `phase_start` and
    /// `phase_end`.
    #[derive(Debug, Default)]
    struct RecordingHook(Vec<Event>);

    impl DriverPhaseHook for &mut RecordingHook {
        fn phase_start(&mut self, phase: DriverPhase) {
            self.0.push(Event::Start(phase));
        }

        fn phase_end(&mut self, phase: DriverPhase) {
            self.0.push(Event::End(phase));
        }
    }

    /// A driver whose pipeline yields `payloads` and whose executor fails the first block.
    fn driver(
        payloads: Vec<Result<AttributesWithParent, PipelineErrorKind>>,
    ) -> Driver<MockBlockExecutor, ScriptedPipeline, ScriptedPipeline> {
        let mut cursor = PipelineCursor::new(0, BlockInfo::default());
        cursor.advance(
            BlockInfo::default(),
            TipCursor::new(L2BlockInfo::default(), Sealed::new(Header::default()), B256::ZERO),
        );
        let mut executor = MockBlockExecutor::new();
        executor.expect_update_safe_head().return_const(());
        executor.expect_execute_payload().times(1).returning(|_| Err(ExecutionFailed));
        let pipeline = ScriptedPipeline { payloads: payloads.into(), ..Default::default() };
        Driver::new(Arc::new(RwLock::new(cursor)), executor, pipeline)
    }

    fn block_attributes() -> AttributesWithParent {
        AttributesWithParent {
            attributes: BasePayloadAttributes::default(),
            parent: L2BlockInfo::default(),
            derived_from: None,
            is_last_in_span: false,
        }
    }

    #[tokio::test]
    async fn ends_each_phase_when_the_driver_moves_on() {
        let config = RollupConfig::default();
        let mut hook = RecordingHook::default();

        driver(vec![Ok(block_attributes()), Err(PipelineError::EndOfSource.crit())])
            .advance_to_target(&config, Some(1), &mut hook, |_, _| {})
            .await
            .expect("source exhaustion lowers the target to the safe head");

        assert_eq!(
            hook.0,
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
    async fn does_not_end_a_phase_that_returns_an_error() {
        let mut config = RollupConfig::default();
        config.upgrades.set_activation_timestamp(BaseUpgrade::Holocene, 0);
        let mut hook = RecordingHook::default();

        driver(vec![Ok(block_attributes())])
            .advance_to_target(&config, Some(1), &mut hook, |_, _| {})
            .await
            .expect_err("post-Holocene, a non-retryable execution error is fatal");

        assert_eq!(
            hook.0,
            [
                Event::Start(PayloadDerivation),
                Event::End(PayloadDerivation),
                Event::Start(BlockExecution),
            ]
        );
    }
}
