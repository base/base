use std::{
    fmt::Debug,
    sync::Arc,
    time::{Duration, Instant},
};

use alloy_eips::{BlockNumHash, BlockNumberOrTag};
use base_consensus_engine::EngineTaskErrorSeverity;
use base_protocol::{BlockInfo, L2BlockInfo};
use tokio::{
    sync::mpsc,
    time::{self, MissedTickBehavior},
};
use tokio_util::sync::CancellationToken;

use crate::{
    Metrics,
    follow::{
        engine::FollowEngine,
        error::FollowError,
        local::FollowLocalClient,
        prefetcher::{PREFETCH_WINDOW, PayloadPrefetcher, PrefetchedPayload},
        proof_gate::{ProofGate, ProofReconciliation},
        source::RemoteClient,
    },
};

const RECONCILE_POLL_INTERVAL: Duration = Duration::from_secs(1);
const RECONCILE_WAIT_LOG_INTERVAL: Duration = Duration::from_secs(30);
/// Maximum number of blocks `reconcile_once` walks back from the local tip looking for a common
/// ancestor with the source. The effective floor is
/// `max(local_tip - MAX_RECONCILE_DEPTH, local safe, local finalized)`, so reconciliation never
/// reorgs below safe or finalized. The fixed cap is still needed because those labels can lag far
/// behind or be unset (e.g. `0` after a source reorg); without it the search would walk toward
/// genesis. Each probed height costs two RPCs (source and local) and attempts repeat every
/// [`RECONCILE_POLL_INTERVAL`], so the cap bounds per-attempt work to roughly 512 RPCs.
///
/// 256 blocks is far deeper than a realistic L1-reorg-induced L2 replacement (a few blocks): it is
/// a sanity bound, not a protocol constant. Exceeding it returns
/// [`FollowError::ReconciliationFloor`], which stops follow mode rather than risk an unbounded or
/// unsafe reorg; recovering from a fork that deep requires operator intervention.
const MAX_RECONCILE_DEPTH: u64 = 256;
const SAFETY_POLL_INTERVAL: Duration = Duration::from_secs(30);

/// Outcome of the engine mutation during one reconciliation epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReplacementStatus {
    NotSubmitted,
    Unconfirmed,
    Confirmed { local_head_before: BlockNumHash },
}

#[derive(Debug)]
pub(super) enum ReconcileOutcome {
    Complete(BlockInfo),
    Pending { local_head: BlockNumHash, reason: ReconcileWait },
    Cancelled,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ReconcileWait {
    ProofTipNotConfirmed { proof_tip: Option<BlockNumHash> },
    SourceHeadChanged,
    LocalHeadChanged,
    AwaitingCanonicalReplacement,
    SourceBelowFloor { source_height: u64, floor: u64 },
    NoReplacement { ancestor_height: u64 },
    InconsistentReplacement { expected_height: u64 },
}

#[derive(Debug, Default)]
pub(super) struct ReconcileWaitLog {
    next: Option<time::Instant>,
}

impl ReconcileWaitLog {
    fn should_log(&mut self, now: time::Instant) -> bool {
        if self.next.is_some_and(|next| now < next) {
            return false;
        }
        self.next = Some(now + RECONCILE_WAIT_LOG_INTERVAL);
        true
    }
}

#[derive(Debug)]
pub(super) struct FollowRuntime<Local, Remote, Gate> {
    local: Arc<Local>,
    source: Arc<Remote>,
    engine: Arc<dyn FollowEngine>,
    cancellation: CancellationToken,
    follow_from_block: L2BlockInfo,
    proof_gate: Gate,
    insert_delay: Duration,
}

impl<Local, Remote, Gate> FollowRuntime<Local, Remote, Gate>
where
    Local: FollowLocalClient + 'static,
    Remote: RemoteClient + 'static,
    Gate: ProofGate + 'static,
{
    pub(super) fn new(
        local: Arc<Local>,
        source: Arc<Remote>,
        engine: Arc<dyn FollowEngine>,
        cancellation: CancellationToken,
        follow_from_block: L2BlockInfo,
        proof_gate: Gate,
        insert_delay: Duration,
    ) -> Self {
        Self { local, source, engine, cancellation, follow_from_block, proof_gate, insert_delay }
    }

    // Returning a head abandons this prefetch epoch and requests reconciliation.
    async fn run_ordered_insert_loop(
        &mut self,
        mut blocks_to_insert_rx: mpsc::Receiver<PrefetchedPayload>,
        mut head: BlockNumHash,
        cancellation: &CancellationToken,
    ) -> Result<Option<BlockNumHash>, FollowError> {
        let mut ticker = time::interval(RECONCILE_POLL_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            let current_block = head.number.saturating_add(1);
            let next_payload = async {
                self.proof_gate.wait_til_ready(current_block).await?;
                blocks_to_insert_rx.recv().await.ok_or(FollowError::BlocksToInsertChannelClosed)
            };
            tokio::pin!(next_payload);
            let payload = loop {
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => return Ok(None),
                    _ = ticker.tick() => {
                        match Self::source_contains(self.source.as_ref(), head).await {
                            Ok(false) => return Ok(Some(head)),
                            Ok(true) => {},
                            Err(error) => debug!(target: "follow", %error, "Could not check source head"),
                        }
                    }
                    result = &mut next_payload => break result?,
                }
            };
            if cancellation.is_cancelled() {
                return Ok(None);
            }
            let actual = payload.execution_payload.block_number();
            if actual != current_block {
                return Err(FollowError::OutOfOrderPayload { actual, expected: current_block });
            }
            if payload.execution_payload.parent_hash() != head.hash {
                return Ok(Some(head));
            }

            let hash = payload.execution_payload.block_hash();
            let validation_started_at = Instant::now();
            // Only the waits between payloads are cancellable. Once submitted, let the engine
            // finish so shutdown cannot drop a pending forkchoice call.
            match self.engine.insert_payload(payload).await {
                Ok(()) => head = BlockNumHash { number: current_block, hash },
                Err(FollowError::InsertNotConfirmed(_)) => return Ok(Some(head)),
                Err(error) => return Err(error),
            }
            info!(target: "follow", block = current_block, elapsed = ?validation_started_at.elapsed(), "Source payload validated");
            if !self.insert_delay.is_zero() {
                tokio::select! {
                    _ = cancellation.cancelled() => return Ok(None),
                    _ = time::sleep(self.insert_delay) => {}
                }
            }
        }
    }

    async fn source_contains(source: &Remote, head: BlockNumHash) -> Result<bool, FollowError> {
        let latest = source.get_block_info(BlockNumberOrTag::Latest).await?;
        if latest.number <= head.number {
            return Ok(latest.number == head.number && latest.hash == head.hash);
        }
        let at_height = source.get_block_info(head.number.into()).await?;
        Ok(at_height.number == head.number && at_height.hash == head.hash)
    }

    async fn run_update_safe_finalized_heads_loop(
        local: Arc<Local>,
        source: Arc<Remote>,
        engine: Arc<dyn FollowEngine>,
        cancellation: &CancellationToken,
    ) {
        let mut ticker = time::interval(SAFETY_POLL_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => return,
                _ = ticker.tick() => {}
            }
            if let Err(e) = Self::update_safe_and_finalized(
                Arc::clone(&local),
                Arc::clone(&source),
                Arc::clone(&engine),
                cancellation,
            )
            .await
            {
                warn!(target: "follow", error = %e, "Failed to update safe/finalized labels");
            }
        }
    }

    async fn update_safe_and_finalized(
        local: Arc<Local>,
        source: Arc<Remote>,
        engine: Arc<dyn FollowEngine>,
        cancellation: &CancellationToken,
    ) -> Result<(), FollowError> {
        let latest = local
            .block_info(BlockNumberOrTag::Latest)
            .await?
            .ok_or(FollowError::LocalBlockUnavailable(BlockNumberOrTag::Latest))?;
        let local_safe = local.block_info(BlockNumberOrTag::Safe).await?;
        let local_safe_number = local_safe.map(|block| block.block_info.number).unwrap_or_default();
        let local_finalized = local.block_info(BlockNumberOrTag::Finalized).await?;

        // Read number and hash from the same response, matching op-node's `L2BlockRefByLabel`.
        let source_safe = source.get_block_info(BlockNumberOrTag::Safe).await?;
        let safe = Self::verified_local_block(
            &local,
            &source_safe,
            local_safe_number,
            latest.block_info.number,
        )
        .await?;
        if let Some(safe_block) = safe.as_ref() {
            Self::log_l2_origin_validation(local.as_ref(), safe_block).await;
        }

        let Some(safe_limit) =
            safe.as_ref().or(local_safe.as_ref()).map(|block| block.block_info.number)
        else {
            debug!(
                target: "follow",
                "Skipping finalized update because no local or verified safe label is available"
            );
            return Ok(());
        };

        // Finalized floor at the local finalized head (never unwind), ceiling at the safe head.
        let source_finalized = source.get_block_info(BlockNumberOrTag::Finalized).await?;
        let local_finalized_number =
            local_finalized.map(|block| block.block_info.number).unwrap_or_default();
        let finalized = Self::verified_local_block(
            &local,
            &source_finalized,
            local_finalized_number,
            latest.block_info.number.min(safe_limit),
        )
        .await?;
        if let Some(finalized_block) = finalized.as_ref() {
            Self::log_l2_origin_validation(local.as_ref(), finalized_block).await;
        }

        if cancellation.is_cancelled() {
            return Ok(());
        }
        engine.update_safe_finalized_blocks(safe, finalized).await
    }

    /// Returns the local block at a coherent source label's height (`{number, hash}` from a single
    /// read) when the number is within `[floor, ceiling]` and the local hash matches the source
    /// hash. Labels outside the local range, or missing locally, are skipped. In-range hash
    /// divergence returns `SourceBlockHashMismatch`.
    async fn verified_local_block(
        local: &Local,
        source_block: &BlockInfo,
        floor: u64,
        ceiling: u64,
    ) -> Result<Option<L2BlockInfo>, FollowError> {
        let number = source_block.number;
        if number < floor || number > ceiling {
            debug!(
                target: "follow",
                number,
                floor,
                ceiling,
                hash = %source_block.hash,
                "Skipping source label outside local range"
            );
            return Ok(None);
        }
        let Some(local_block) = local.block_info(number.into()).await? else {
            return Ok(None);
        };
        if local_block.block_info.hash != source_block.hash {
            return Err(FollowError::SourceBlockHashMismatch {
                number,
                local: local_block.block_info.hash,
                remote: source_block.hash,
            });
        }
        Ok(Some(local_block))
    }

    /// Checks whether a hash-verified local block's L1 origin is canonical in the local L1 view.
    async fn validate_l2_origin_against_local_l1(
        local: &Local,
        block: &L2BlockInfo,
    ) -> Result<(), FollowError> {
        let origin = block.l1_origin;
        let local_hash = local
            .l1_block_hash(origin.number)
            .await?
            .ok_or(FollowError::LocalL1BlockUnavailable(origin.number))?;
        if local_hash != origin.hash {
            return Err(FollowError::L2OriginNotCanonical {
                l2_number: block.block_info.number,
                l1_number: origin.number,
                local_l1: local_hash,
                l2_origin: origin.hash,
            });
        }
        Ok(())
    }

    async fn log_l2_origin_validation(local: &Local, block: &L2BlockInfo) {
        match Self::validate_l2_origin_against_local_l1(local, block).await {
            Ok(()) => {}
            Err(FollowError::LocalL1BlockUnavailable(l1_number)) => {
                Metrics::follow_l1_origin_check_failures_total("unavailable").increment(1);
                info!(
                    target: "follow",
                    l2_block = block.block_info.number,
                    l1_block = l1_number,
                    "Local L1 origin block unavailable; promoting label without local L1 confirmation"
                );
            }
            Err(FollowError::LocalL1BlockFetch { number, source }) => {
                Metrics::follow_l1_origin_check_failures_total("fetch_failed").increment(1);
                info!(
                    target: "follow",
                    error = %source,
                    l2_block = block.block_info.number,
                    l1_block = number,
                    "L1 origin fetch failed; promoting label without local L1 confirmation"
                );
            }
            Err(error) => {
                Metrics::follow_l1_origin_check_failures_total("not_canonical").increment(1);
                warn!(
                    target: "follow",
                    error = %error,
                    l2_block = block.block_info.number,
                    "L2 origin not canonical on local L1; promoting label anyway"
                );
            }
        }
    }
}

impl<Local, Remote, Gate> FollowRuntime<Local, Remote, Gate>
where
    Local: FollowLocalClient + 'static,
    Remote: RemoteClient + 'static,
    Gate: ProofGate + 'static,
{
    pub(super) async fn start(mut self) -> Result<(), FollowError> {
        let mut head = self.follow_from_block.block_info;
        let cancellation = self.cancellation.clone();
        loop {
            let epoch = cancellation.child_token();
            let expected = head.id();
            let (blocks_to_insert_tx, blocks_to_insert_rx) = mpsc::channel(PREFETCH_WINDOW);
            let fetch_loop = PayloadPrefetcher::new(
                Arc::clone(&self.source),
                epoch.clone(),
                blocks_to_insert_tx,
            )
            .run(head.number);
            let safety_loop = Self::run_update_safe_finalized_heads_loop(
                Arc::clone(&self.local),
                Arc::clone(&self.source),
                Arc::clone(&self.engine),
                &epoch,
            );
            // Finish any started write before leaving the epoch. Prefetch only reads, so its
            // pending RPC, backoff, or channel send can be dropped as soon as the epoch ends.
            let (inserted, fetched, ()) = tokio::join!(
                async {
                    let result =
                        self.run_ordered_insert_loop(blocks_to_insert_rx, expected, &epoch).await;
                    epoch.cancel();
                    result
                },
                async {
                    let result = tokio::select! {
                        biased;
                        _ = epoch.cancelled() => Ok(()),
                        result = fetch_loop => result,
                    };
                    epoch.cancel();
                    result
                },
                safety_loop,
            );
            fetched?;
            let Some(previous) = inserted? else {
                return Ok(());
            };

            warn!(target: "follow", ?previous, "Pausing insertion for reconciliation");
            // Recovery owns the engine until it can verify both canonical execution and proofs.
            let Some(reconciled) = self.reconcile(previous).await? else {
                return Ok(());
            };
            if reconciled.id() == previous {
                // An unconfirmed insert can reconcile to the same head. Pace the replay even
                // when the first reconciliation poll completed without waiting.
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => return Ok(()),
                    _ = time::sleep(RECONCILE_POLL_INTERVAL) => {}
                }
            }
            head = reconciled;
        }
    }

    async fn reconcile(
        &mut self,
        previous: BlockNumHash,
    ) -> Result<Option<BlockInfo>, FollowError> {
        let mut replacement = ReplacementStatus::NotSubmitted;
        let mut wait_log = ReconcileWaitLog::default();
        while !self.cancellation.is_cancelled() {
            match self.reconcile_once(previous, &mut replacement).await {
                Ok(ReconcileOutcome::Complete(head)) => {
                    info!(target: "follow", head = %head, "Follow reconciliation complete");
                    return Ok(Some(head));
                }
                Ok(ReconcileOutcome::Pending { local_head, reason }) => {
                    if wait_log.should_log(time::Instant::now()) {
                        warn!(target: "follow", ?reason, ?local_head, ?previous, "Follow reconciliation is still waiting");
                    }
                }
                Ok(ReconcileOutcome::Cancelled) => break,
                Err(
                    error @ (FollowError::Remote(_)
                    | FollowError::LocalBlockFetch { .. }
                    | FollowError::LocalBlockUnavailable(_)
                    | FollowError::ProofsStatus(_)
                    | FollowError::EngineTask {
                        severity:
                            EngineTaskErrorSeverity::Temporary | EngineTaskErrorSeverity::Deferred,
                        ..
                    }),
                ) => warn!(target: "follow", %error, "Waiting to reconcile follow head"),
                Err(error) => return Err(error),
            }
            tokio::select! {
                _ = self.cancellation.cancelled() => break,
                _ = time::sleep(RECONCILE_POLL_INTERVAL) => {}
            }
        }
        Ok(None)
    }

    async fn reconcile_once(
        &mut self,
        previous: BlockNumHash,
        replacement_status: &mut ReplacementStatus,
    ) -> Result<ReconcileOutcome, FollowError> {
        let local_head = self
            .local
            .block_info(BlockNumberOrTag::Latest)
            .await?
            .ok_or(FollowError::LocalBlockUnavailable(BlockNumberOrTag::Latest))?;
        let head = local_head.block_info;
        let id = head.id();
        let pending = |reason| Ok(ReconcileOutcome::Pending { local_head: id, reason });
        if *replacement_status == (ReplacementStatus::Confirmed { local_head_before: id }) {
            // While the local head is unchanged, the acknowledged write may still be taking
            // effect. Once it moves off the old head, a newer source reorg can require another
            // ancestor search. Keep the submission marker for the proof check when we resume.
            return pending(ReconcileWait::AwaitingCanonicalReplacement);
        }
        if Self::source_contains(self.source.as_ref(), id).await? {
            // No mutation may have occurred, for example when a stale prefetched payload was
            // discarded. Otherwise require the proof store to confirm the exact new head.
            if *replacement_status != ReplacementStatus::NotSubmitted || id != previous {
                if let ProofReconciliation::Pending(proof_tip) =
                    self.proof_gate.reconciled(self.local.as_ref(), id).await?
                {
                    return pending(ReconcileWait::ProofTipNotConfirmed { proof_tip });
                }
                if !Self::source_contains(self.source.as_ref(), id).await? {
                    return pending(ReconcileWait::SourceHeadChanged);
                }
                if self.local.block_info(BlockNumberOrTag::Latest).await? != Some(local_head) {
                    return pending(ReconcileWait::LocalHeadChanged);
                }
            }
            self.engine.adopt_reconciled_head(local_head).await;
            return Ok(ReconcileOutcome::Complete(head));
        }

        let source_head = self.source.get_block_info(BlockNumberOrTag::Latest).await?;
        let floor = head.number.saturating_sub(MAX_RECONCILE_DEPTH);
        let safe = self.local.block_info(BlockNumberOrTag::Safe).await?;
        let finalized = self.local.block_info(BlockNumberOrTag::Finalized).await?;
        let floor = safe
            .into_iter()
            .chain(finalized)
            .fold(floor, |floor, block| floor.max(block.block_info.number));
        if source_head.number < floor {
            return pending(ReconcileWait::SourceBelowFloor {
                source_height: source_head.number,
                floor,
            });
        }
        for number in (floor..=source_head.number.min(head.number)).rev() {
            if self.cancellation.is_cancelled() {
                return Ok(ReconcileOutcome::Cancelled);
            }
            let remote = self.source.get_block_info(number.into()).await?;
            let local = self
                .local
                .block_info(number.into())
                .await?
                .ok_or(FollowError::LocalBlockUnavailable(number.into()))?;
            if remote.number != number
                || local.block_info.number != number
                || remote.hash != local.block_info.hash
            {
                continue;
            }
            // An ancestor-only forkchoice can return VALID without changing Reth's canonical tip.
            // Leave ingestion paused if there is no replacement to submit yet.
            if number == source_head.number {
                return pending(ReconcileWait::NoReplacement { ancestor_height: number });
            }
            let next = number + 1;
            let replacement = self.source.get_payload_by_number(next).await?;
            let block = &replacement.execution_payload;
            let expected = self.source.get_block_info(next.into()).await?;
            if expected.number != next
                || block.block_number() != next
                || block.block_hash() != expected.hash
                || block.parent_hash() != remote.hash
                || expected.parent_hash != remote.hash
            {
                return pending(ReconcileWait::InconsistentReplacement { expected_height: next });
            }
            if self.cancellation.is_cancelled() {
                return Ok(ReconcileOutcome::Cancelled);
            }
            // Submit only the first block of the replacement branch, bypassing the proof lead cap so
            // ExEx can unwind. If an RPC fails, recheck canonical execution before any retry.
            *replacement_status = ReplacementStatus::Unconfirmed;
            self.engine.replace_unsafe_payload(replacement).await?;
            *replacement_status = ReplacementStatus::Confirmed { local_head_before: id };
            return pending(ReconcileWait::AwaitingCanonicalReplacement);
        }
        Err(FollowError::ReconciliationFloor(floor))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicU64, Ordering},
        },
        time::{Duration, Instant},
    };

    use alloy_primitives::B256;
    use alloy_rpc_types_engine::ExecutionPayloadV1;
    use async_trait::async_trait;
    use base_common_rpc_types_engine::{BaseExecutionPayload, BaseExecutionPayloadEnvelope};
    use base_protocol::{BlockInfo, L2BlockInfo};
    use mockall::predicate::eq;
    use rstest::rstest;
    use tokio::{
        sync::{Mutex, Notify},
        time,
    };
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{
        MockRemoteClient,
        follow::{
            engine::{FollowEngine, MockFollowEngine},
            local::MockFollowLocalClient,
            proof_gate::{ActiveProofGate, NoopProofGate},
        },
    };

    const DEFAULT_PROOFS_MAX_BLOCKS_AHEAD: u64 = 16;

    #[derive(Debug)]
    struct RecordingEngine {
        inserted: Mutex<Vec<u64>>,
        labels: Mutex<Vec<(Option<u64>, Option<u64>)>>,
        delay: Duration,
    }

    #[derive(Debug)]
    struct DelayedSource {
        latest: u64,
        fetch_delay: Duration,
    }

    #[async_trait]
    impl RemoteClient for DelayedSource {
        async fn get_block_number(
            &self,
            tag: BlockNumberOrTag,
        ) -> Result<u64, crate::RemoteL2ClientError> {
            match tag {
                BlockNumberOrTag::Latest => Ok(self.latest),
                BlockNumberOrTag::Number(number) => Ok(number),
                _ => Ok(0),
            }
        }

        async fn get_block_info(
            &self,
            tag: BlockNumberOrTag,
        ) -> Result<BlockInfo, crate::RemoteL2ClientError> {
            Ok(match tag {
                BlockNumberOrTag::Latest => source_block_info(self.latest),
                BlockNumberOrTag::Number(number) => source_block_info(number),
                _ => source_block_info(0),
            })
        }

        async fn get_payload_by_number(
            &self,
            number: u64,
        ) -> Result<BaseExecutionPayloadEnvelope, crate::RemoteL2ClientError> {
            time::sleep(self.fetch_delay).await;
            Ok(payload(number))
        }
    }

    #[async_trait]
    impl FollowEngine for RecordingEngine {
        async fn insert_payload(
            &self,
            envelope: BaseExecutionPayloadEnvelope,
        ) -> Result<(), FollowError> {
            time::sleep(self.delay).await;
            self.inserted.lock().await.push(envelope.execution_payload.block_number());
            Ok(())
        }

        async fn replace_unsafe_payload(
            &self,
            envelope: BaseExecutionPayloadEnvelope,
        ) -> Result<(), FollowError> {
            self.insert_payload(envelope).await
        }

        async fn adopt_reconciled_head(&self, _head: L2BlockInfo) {}

        async fn update_safe_finalized_blocks(
            &self,
            safe: Option<L2BlockInfo>,
            finalized: Option<L2BlockInfo>,
        ) -> Result<(), FollowError> {
            // Mirror the real engine: a no-op when there is nothing to update.
            if safe.is_none() && finalized.is_none() {
                return Ok(());
            }
            self.labels
                .lock()
                .await
                .push((safe.map(|v| v.block_info.number), finalized.map(|v| v.block_info.number)));
            Ok(())
        }
    }

    /// Holds a label write across an epoch exit; the generated mock cannot await a release signal.
    #[derive(Debug, Default)]
    struct BlockingSafetyEngine {
        started: Notify,
        release: Notify,
        finished: AtomicBool,
        adopted: Notify,
    }

    #[async_trait]
    impl FollowEngine for BlockingSafetyEngine {
        async fn insert_payload(&self, _: BaseExecutionPayloadEnvelope) -> Result<(), FollowError> {
            panic!("epoch should stop before inserting")
        }

        async fn replace_unsafe_payload(
            &self,
            _: BaseExecutionPayloadEnvelope,
        ) -> Result<(), FollowError> {
            panic!("unchanged canonical head should not need a replacement")
        }

        async fn adopt_reconciled_head(&self, _: L2BlockInfo) {
            assert!(
                self.finished.load(Ordering::SeqCst),
                "reconciled before the label write finished"
            );
            self.adopted.notify_one();
        }

        async fn update_safe_finalized_blocks(
            &self,
            safe: Option<L2BlockInfo>,
            _: Option<L2BlockInfo>,
        ) -> Result<(), FollowError> {
            assert_eq!(safe.map(|b| b.block_info.number), Some(1));
            self.started.notify_one();
            self.release.notified().await;
            self.finished.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    fn block_info(number: u64) -> L2BlockInfo {
        L2BlockInfo {
            block_info: base_protocol::BlockInfo {
                number,
                hash: B256::from([number as u8; 32]),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn source_block_info(number: u64) -> BlockInfo {
        BlockInfo { number, hash: B256::from([number as u8; 32]), ..Default::default() }
    }

    fn payload(number: u64) -> BaseExecutionPayloadEnvelope {
        BaseExecutionPayloadEnvelope {
            parent_beacon_block_root: None,
            execution_payload: BaseExecutionPayload::V1(ExecutionPayloadV1 {
                parent_hash: source_block_info(number.saturating_sub(1)).hash,
                fee_recipient: alloy_primitives::Address::ZERO,
                state_root: B256::ZERO,
                receipts_root: B256::ZERO,
                logs_bloom: alloy_primitives::Bloom::ZERO,
                prev_randao: B256::ZERO,
                block_number: number,
                gas_limit: 0,
                gas_used: 0,
                timestamp: 0,
                extra_data: Default::default(),
                base_fee_per_gas: Default::default(),
                block_hash: B256::from([number as u8; 32]),
                transactions: vec![],
            }),
        }
    }

    fn local_client(
        latest: u64,
        safe: u64,
        finalized: u64,
        proofs_latest: u64,
    ) -> MockFollowLocalClient {
        let mut local = MockFollowLocalClient::new();
        local.expect_block_info().returning(move |tag| {
            Ok(Some(match tag {
                BlockNumberOrTag::Latest => block_info(latest),
                BlockNumberOrTag::Safe => block_info(safe),
                BlockNumberOrTag::Finalized => block_info(finalized),
                BlockNumberOrTag::Number(number) => block_info(number),
                _ => block_info(0),
            }))
        });
        local.expect_l1_block_hash().returning(|_| Ok(Some(B256::ZERO)));
        local.expect_proofs_latest().returning(move || Ok(Some(proofs_latest)));
        local
    }

    fn ordered_runtime(
        engine: Arc<dyn FollowEngine>,
        insert_delay: Duration,
    ) -> FollowRuntime<MockFollowLocalClient, DelayedSource, NoopProofGate> {
        FollowRuntime::new(
            Arc::new(MockFollowLocalClient::new()),
            Arc::new(DelayedSource { latest: 20, fetch_delay: Duration::ZERO }),
            engine,
            CancellationToken::new(),
            block_info(0),
            NoopProofGate,
            insert_delay,
        )
    }

    #[tokio::test(start_paused = true)]
    async fn reconciliation_wait_reports_immediately_then_at_most_every_thirty_seconds() {
        let mut log = ReconcileWaitLog::default();
        assert!(log.should_log(time::Instant::now()));
        time::advance(Duration::from_secs(29)).await;
        assert!(!log.should_log(time::Instant::now()));
        time::advance(Duration::from_secs(1)).await;
        assert!(log.should_log(time::Instant::now()));
        assert!(!log.should_log(time::Instant::now()));
    }

    #[tokio::test(start_paused = true)]
    async fn reconciliation_waits_for_execution_and_proofs_across_source_changes() {
        let previous = BlockNumHash { number: 11, hash: block_info(11).block_info.hash };
        let first_hash = B256::repeat_byte(42);
        let second_hash = B256::repeat_byte(43);
        let source_hash = move |branch| match branch {
            0 => previous.hash,
            1 => first_hash,
            _ => second_hash,
        };
        let source_branch = Arc::new(AtomicU64::new(1));
        let source_height = Arc::new(AtomicU64::new(10));
        let execution_switched = Arc::new(AtomicU64::new(0));
        let safe_height = Arc::new(AtomicU64::new(11));
        let proof_state = Arc::new(AtomicU64::new(0));

        let mut source = MockRemoteClient::new();
        let height = Arc::clone(&source_height);
        let branch = Arc::clone(&source_branch);
        source.expect_get_block_info().returning(move |tag| {
            let number = match tag {
                BlockNumberOrTag::Latest => height.load(Ordering::SeqCst),
                BlockNumberOrTag::Number(number) => number,
                _ => unreachable!(),
            };
            let mut block = source_block_info(number);
            block.parent_hash = source_block_info(number - 1).hash;
            if number == 11 {
                block.hash = source_hash(branch.load(Ordering::SeqCst));
            }
            Ok(block)
        });
        let branch = Arc::clone(&source_branch);
        source.expect_get_payload_by_number().with(eq(11)).returning(move |_| {
            let mut replacement = payload(11);
            if let BaseExecutionPayload::V1(block) = &mut replacement.execution_payload {
                block.block_hash = source_hash(branch.load(Ordering::SeqCst));
            }
            Ok(replacement)
        });
        let mut local = MockFollowLocalClient::new();
        let switched = Arc::clone(&execution_switched);
        let safe = Arc::clone(&safe_height);
        local.expect_block_info().returning(move |tag| {
            Ok(Some(match tag {
                BlockNumberOrTag::Latest | BlockNumberOrTag::Number(11) => {
                    let mut tip = block_info(11);
                    match switched.load(Ordering::SeqCst) {
                        1 => tip.block_info.hash = first_hash,
                        2 => tip.block_info.hash = second_hash,
                        _ => {}
                    }
                    tip
                }
                BlockNumberOrTag::Number(number) => block_info(number),
                BlockNumberOrTag::Safe => block_info(safe.load(Ordering::SeqCst)),
                BlockNumberOrTag::Finalized => block_info(10),
                _ => unreachable!(),
            }))
        });
        local.expect_proofs_latest().returning(|| Ok(Some(11)));
        let proofs = Arc::clone(&proof_state);
        local.expect_proofs_tip().returning(move || {
            Ok(match proofs.load(Ordering::SeqCst) {
                0 => None,
                1 => Some(BlockNumHash { number: 11, hash: first_hash }),
                _ => Some(BlockNumHash { number: 11, hash: second_hash }),
            })
        });
        let engine = Arc::new(RecordingEngine {
            inserted: Mutex::new(Vec::new()),
            labels: Mutex::new(Vec::new()),
            delay: Duration::from_secs(6),
        });
        let local = Arc::new(local);
        let proof_gate = ActiveProofGate::new(Arc::clone(&local), 1).await.expect("proof gate");
        let mut runtime = FollowRuntime::new(
            local,
            Arc::new(source),
            Arc::<RecordingEngine>::clone(&engine),
            CancellationToken::new(),
            block_info(11),
            proof_gate,
            Duration::ZERO,
        );
        let mut attempted = ReplacementStatus::NotSubmitted;
        assert!(matches!(
            runtime.reconcile_once(previous, &mut attempted).await.unwrap(),
            ReconcileOutcome::Pending {
                reason: ReconcileWait::SourceBelowFloor { source_height: 10, floor: 11 },
                ..
            }
        ));
        safe_height.store(10, Ordering::SeqCst);
        assert!(matches!(
            runtime.reconcile_once(previous, &mut attempted).await.unwrap(),
            ReconcileOutcome::Pending {
                reason: ReconcileWait::NoReplacement { ancestor_height: 10 },
                ..
            }
        ));
        safe_height.store(11, Ordering::SeqCst);
        assert!(engine.inserted.lock().await.is_empty());

        source_height.store(11, Ordering::SeqCst);
        assert!(matches!(
            runtime.reconcile_once(previous, &mut attempted).await,
            Err(FollowError::ReconciliationFloor(11))
        ));
        assert!(engine.inserted.lock().await.is_empty());

        safe_height.store(10, Ordering::SeqCst);
        assert!(matches!(
            runtime.reconcile_once(previous, &mut attempted).await.unwrap(),
            ReconcileOutcome::Pending { reason: ReconcileWait::AwaitingCanonicalReplacement, .. }
        ));
        assert_eq!(*engine.inserted.lock().await, [11]);

        // Neither a return to the old source head nor a new source branch makes a pending
        // canonical write safe to replay while local execution still reports the old head.
        for branch in [0, 2] {
            source_branch.store(branch, Ordering::SeqCst);
            assert!(matches!(
                runtime.reconcile_once(previous, &mut attempted).await.unwrap(),
                ReconcileOutcome::Pending {
                    reason: ReconcileWait::AwaitingCanonicalReplacement,
                    ..
                }
            ));
            assert_eq!(*engine.inserted.lock().await, [11], "local head has not moved yet");
        }

        execution_switched.store(1, Ordering::SeqCst);
        for _ in 0..2 {
            assert!(matches!(
                runtime.reconcile_once(previous, &mut attempted).await.unwrap(),
                ReconcileOutcome::Pending {
                    reason: ReconcileWait::AwaitingCanonicalReplacement,
                    ..
                }
            ));
            assert_eq!(*engine.inserted.lock().await, [11, 11]);
        }

        execution_switched.store(2, Ordering::SeqCst);
        let first_tip = BlockNumHash { number: 11, hash: first_hash };
        for (state, expected_tip) in [(0, None), (1, Some(first_tip))] {
            proof_state.store(state, Ordering::SeqCst);
            assert!(matches!(
                runtime.reconcile_once(previous, &mut attempted).await.unwrap(),
                ReconcileOutcome::Pending {
                    local_head,
                    reason: ReconcileWait::ProofTipNotConfirmed { proof_tip },
                } if local_head.hash == second_hash && proof_tip == expected_tip
            ));
        }
        proof_state.store(2, Ordering::SeqCst);
        assert!(matches!(
            runtime.reconcile_once(previous, &mut attempted).await.unwrap(),
            ReconcileOutcome::Complete(head) if head.hash == second_hash
        ));
        assert_eq!(*engine.inserted.lock().await, [11, 11]);
        assert!(engine.labels.lock().await.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn unconfirmed_insert_reconciles_from_last_confirmed_cursor() {
        let mut engine = MockFollowEngine::new();
        engine.expect_insert_payload().once().returning(|payload| {
            Err(FollowError::InsertNotConfirmed(payload.execution_payload.block_hash()))
        });
        let (tx, rx) = mpsc::channel(PREFETCH_WINDOW);
        tx.send(payload(1)).await.unwrap();
        tx.send(payload(2)).await.unwrap();

        let original = BlockNumHash::default();
        assert_eq!(
            ordered_runtime(Arc::new(engine), Duration::ZERO)
                .run_ordered_insert_loop(rx, original, &CancellationToken::new())
                .await
                .unwrap(),
            Some(original)
        );
    }

    #[rstest]
    #[case(EngineTaskErrorSeverity::Critical, false)]
    #[case(EngineTaskErrorSeverity::Reset, false)]
    #[case(EngineTaskErrorSeverity::Temporary, true)]
    #[tokio::test(start_paused = true)]
    async fn reconciliation_retries_only_transient_engine_errors(
        #[case] severity: EngineTaskErrorSeverity,
        #[case] recover: bool,
    ) {
        let previous = source_block_info(11).id();
        let replacement = BlockInfo {
            parent_hash: source_block_info(10).hash,
            hash: B256::repeat_byte(42),
            ..source_block_info(11)
        };
        let mut source = MockRemoteClient::new();
        source.expect_get_block_info().returning(move |tag| match tag {
            BlockNumberOrTag::Latest | BlockNumberOrTag::Number(11) => Ok(replacement),
            BlockNumberOrTag::Number(10) => Ok(source_block_info(10)),
            _ => unreachable!(),
        });
        // A missing payload before the first submission must not latch recovery in a wait state.
        let mut payload_sequence = mockall::Sequence::new();
        source
            .expect_get_payload_by_number()
            .with(eq(11))
            .once()
            .in_sequence(&mut payload_sequence)
            .returning(|_| Err(crate::RemoteL2ClientError::BlockNotFound("11".into())));
        source
            .expect_get_payload_by_number()
            .with(eq(11))
            .times(if recover { 2 } else { 1 })
            .in_sequence(&mut payload_sequence)
            .returning(move |_| {
                let mut envelope = payload(11);
                if let BaseExecutionPayload::V1(payload) = &mut envelope.execution_payload {
                    payload.block_hash = replacement.hash;
                }
                Ok(envelope)
            });

        let mut engine = MockFollowEngine::new();
        let mut engine_sequence = mockall::Sequence::new();
        engine
            .expect_replace_unsafe_payload()
            .once()
            .in_sequence(&mut engine_sequence)
            .returning(move |_| Err(FollowError::EngineTask { severity, error: "fixture".into() }));
        let switched = Arc::new(AtomicU64::new(0));
        if recover {
            let switched = Arc::clone(&switched);
            engine
                .expect_replace_unsafe_payload()
                .once()
                .in_sequence(&mut engine_sequence)
                .returning(move |_| {
                    switched.store(1, Ordering::SeqCst);
                    Ok(())
                });
            engine.expect_adopt_reconciled_head().once().return_const(());
        }
        let mut local = MockFollowLocalClient::new();
        local.expect_block_info().returning(move |tag| {
            Ok(Some(match tag {
                BlockNumberOrTag::Latest if switched.load(Ordering::SeqCst) != 0 => {
                    L2BlockInfo { block_info: replacement, ..Default::default() }
                }
                BlockNumberOrTag::Latest | BlockNumberOrTag::Number(11) => block_info(11),
                _ => block_info(10),
            }))
        });
        local.expect_proofs_tip().returning(move || Ok(Some(replacement.id())));
        let mut runtime = FollowRuntime::new(
            Arc::new(local),
            Arc::new(source),
            Arc::new(engine),
            CancellationToken::new(),
            block_info(11),
            NoopProofGate,
            Duration::ZERO,
        );
        let result = time::timeout(Duration::from_secs(10), runtime.reconcile(previous))
            .await
            .expect("reconciliation must finish");
        if recover {
            assert_eq!(result.unwrap(), Some(replacement));
        } else {
            assert!(
                matches!(result, Err(FollowError::EngineTask { severity: actual, .. }) if actual == severity)
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn unchanged_head_replays_are_paced_and_cancellable() {
        let (attempt, mut attempts) = mpsc::unbounded_channel();
        let (adopt, mut adopted) = mpsc::unbounded_channel();
        let mut engine = MockFollowEngine::new();
        engine.expect_insert_payload().times(3).returning(move |payload| {
            attempt.send(time::Instant::now()).unwrap();
            Err(FollowError::InsertNotConfirmed(payload.execution_payload.block_hash()))
        });
        engine.expect_adopt_reconciled_head().times(3).returning(move |head| {
            assert_eq!(head, block_info(0));
            adopt.send(()).unwrap();
        });
        engine.expect_update_safe_finalized_blocks().returning(|_, _| Ok(()));
        let cancellation = CancellationToken::new();
        let runtime = FollowRuntime::new(
            Arc::new(local_client(0, 0, 0, 100)),
            Arc::new(DelayedSource { latest: 1, fetch_delay: Duration::ZERO }),
            Arc::new(engine),
            cancellation.clone(),
            block_info(0),
            NoopProofGate,
            Duration::ZERO,
        );
        let task = tokio::spawn(runtime.start());
        let mut previous = None;
        for _ in 0..3 {
            let now =
                time::timeout(Duration::from_secs(3), attempts.recv()).await.unwrap().unwrap();
            if let Some(then) = previous {
                assert!(now - then >= Duration::from_secs(1));
            }
            previous = Some(now);
            time::timeout(Duration::from_secs(3), adopted.recv()).await.unwrap().unwrap();
        }
        cancellation.cancel();
        time::timeout(Duration::from_millis(10), task).await.unwrap().unwrap().unwrap();
    }

    #[rstest]
    #[case("reconcile")]
    #[case("invalid")]
    #[case("cancel")]
    #[tokio::test(start_paused = true)]
    async fn epoch_drains_label_update_before_reconcile_or_exit(#[case] exit: &str) {
        let engine = Arc::new(BlockingSafetyEngine::default());
        let deliver = Arc::new(AtomicBool::new(false));
        let payload_ready = Arc::clone(&deliver);
        let invalid = exit == "invalid";
        let mut source = MockRemoteClient::new();
        source.expect_get_block_number().returning(|_| Ok(2));
        source.expect_get_block_info().returning(|tag| {
            Ok(source_block_info(match tag {
                BlockNumberOrTag::Latest => 2,
                BlockNumberOrTag::Number(number) => number,
                BlockNumberOrTag::Safe => 1,
                BlockNumberOrTag::Finalized => 0,
                _ => unreachable!(),
            }))
        });
        source.expect_get_payload_by_number().with(eq(2)).returning(move |_| {
            if !payload_ready.load(Ordering::SeqCst) {
                return Err(crate::RemoteL2ClientError::BlockNotFound("2".into()));
            }
            let mut envelope = payload(if invalid { 3 } else { 2 });
            if let BaseExecutionPayload::V1(block) = &mut envelope.execution_payload {
                block.parent_hash = B256::ZERO;
            }
            Ok(envelope)
        });
        let cancellation = CancellationToken::new();
        let runtime = FollowRuntime::new(
            Arc::new(local_client(1, 0, 0, 100)),
            Arc::new(source),
            Arc::<BlockingSafetyEngine>::clone(&engine),
            cancellation.clone(),
            block_info(1),
            NoopProofGate,
            Duration::ZERO,
        );
        let task = tokio::spawn(runtime.start());
        time::timeout(Duration::from_secs(3), engine.started.notified()).await.unwrap();
        if exit == "cancel" {
            cancellation.cancel();
        } else {
            deliver.store(true, Ordering::SeqCst);
        }
        time::sleep(Duration::from_secs(2)).await;
        assert!(!task.is_finished(), "runtime exited while a safety write was pending");
        engine.release.notify_one();
        if exit == "reconcile" {
            time::timeout(Duration::from_secs(3), engine.adopted.notified()).await.unwrap();
            cancellation.cancel();
        }
        let result = time::timeout(Duration::from_millis(10), task).await.unwrap().unwrap();
        assert!(engine.finished.load(Ordering::SeqCst));
        if invalid {
            assert!(matches!(
                result,
                Err(FollowError::OutOfOrderPayload { actual: 3, expected: 2 })
            ));
        } else {
            result.unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_drains_a_pending_insert() {
        let engine = Arc::new(RecordingEngine {
            inserted: Mutex::new(Vec::new()),
            labels: Mutex::new(Vec::new()),
            delay: Duration::from_secs(6),
        });
        let cancellation = CancellationToken::new();
        let runtime = FollowRuntime::new(
            Arc::new(local_client(0, 0, 0, 100)),
            Arc::new(DelayedSource { latest: 2, fetch_delay: Duration::ZERO }),
            Arc::<RecordingEngine>::clone(&engine),
            cancellation.clone(),
            block_info(0),
            NoopProofGate,
            Duration::ZERO,
        );

        let (result, ()) = tokio::join!(runtime.start(), async {
            time::sleep(Duration::from_secs(1)).await;
            cancellation.cancel();
        });
        result.unwrap();
        assert_eq!(*engine.inserted.lock().await, [1]);
    }

    #[tokio::test(start_paused = true)]
    async fn ordered_insertion_consumes_channel_order() {
        let engine = Arc::new(RecordingEngine {
            inserted: Mutex::new(Vec::new()),
            labels: Mutex::new(Vec::new()),
            delay: Duration::from_secs(6),
        });
        let (blocks_to_insert_tx, blocks_to_insert_rx) = mpsc::channel(PREFETCH_WINDOW);
        blocks_to_insert_tx.send(payload(1)).await.expect("send 1");
        blocks_to_insert_tx.send(payload(2)).await.expect("send 2");
        blocks_to_insert_tx.send(payload(3)).await.expect("send 3");
        drop(blocks_to_insert_tx);

        let engine_for_loop: Arc<dyn FollowEngine> = Arc::<RecordingEngine>::clone(&engine);
        let error = ordered_runtime(engine_for_loop, Duration::ZERO)
            .run_ordered_insert_loop(
                blocks_to_insert_rx,
                BlockNumHash::default(),
                &CancellationToken::new(),
            )
            .await
            .expect_err("closed channel");

        assert_eq!(*engine.inserted.lock().await, vec![1, 2, 3]);
        assert!(matches!(error, FollowError::BlocksToInsertChannelClosed));
    }

    #[tokio::test]
    async fn ordered_insertion_rejects_out_of_order_channel_input() {
        let engine = Arc::new(RecordingEngine {
            inserted: Mutex::new(Vec::new()),
            labels: Mutex::new(Vec::new()),
            delay: Duration::ZERO,
        });
        let (blocks_to_insert_tx, blocks_to_insert_rx) = mpsc::channel(PREFETCH_WINDOW);
        blocks_to_insert_tx.send(payload(2)).await.expect("send 2");
        drop(blocks_to_insert_tx);

        let error = ordered_runtime(engine, Duration::ZERO)
            .run_ordered_insert_loop(
                blocks_to_insert_rx,
                BlockNumHash::default(),
                &CancellationToken::new(),
            )
            .await
            .expect_err("error");

        assert!(matches!(error, FollowError::OutOfOrderPayload { actual: 2, expected: 1 }));
    }

    #[tokio::test]
    async fn ordered_insertion_applies_configured_insert_delay() {
        let engine = Arc::new(RecordingEngine {
            inserted: Mutex::new(Vec::new()),
            labels: Mutex::new(Vec::new()),
            delay: Duration::ZERO,
        });
        let (blocks_to_insert_tx, blocks_to_insert_rx) = mpsc::channel(PREFETCH_WINDOW);
        blocks_to_insert_tx.send(payload(1)).await.expect("send 1");
        blocks_to_insert_tx.send(payload(2)).await.expect("send 2");
        drop(blocks_to_insert_tx);

        let engine_for_loop: Arc<dyn FollowEngine> = Arc::<RecordingEngine>::clone(&engine);
        let started = Instant::now();
        let error = ordered_runtime(engine_for_loop, Duration::from_millis(20))
            .run_ordered_insert_loop(
                blocks_to_insert_rx,
                BlockNumHash::default(),
                &CancellationToken::new(),
            )
            .await
            .expect_err("closed channel");

        assert!(matches!(error, FollowError::BlocksToInsertChannelClosed));
        assert_eq!(*engine.inserted.lock().await, vec![1, 2]);
        assert!(started.elapsed() >= Duration::from_millis(40));
    }

    #[tokio::test]
    async fn prefetch_backpressures_on_bounded_channel() {
        let requests = Arc::new(AtomicU64::new(0));
        let mut source = MockRemoteClient::new();
        source.expect_get_block_number().with(eq(BlockNumberOrTag::Latest)).returning(|_| Ok(100));
        let requests_for_mock = Arc::clone(&requests);
        source.expect_get_payload_by_number().returning(move |number| {
            requests_for_mock.fetch_max(number, Ordering::SeqCst);
            Ok(payload(number))
        });
        let cancellation = CancellationToken::new();
        let (blocks_to_insert_tx, blocks_to_insert_rx) = mpsc::channel(PREFETCH_WINDOW);
        let prefetcher =
            PayloadPrefetcher::new(Arc::new(source), cancellation.clone(), blocks_to_insert_tx);
        let handle = tokio::spawn(async move { prefetcher.run(0).await });

        let deadline = Instant::now() + Duration::from_secs(1);
        while blocks_to_insert_rx.len() < PREFETCH_WINDOW && Instant::now() < deadline {
            time::sleep(Duration::from_millis(10)).await;
        }
        let fetched = blocks_to_insert_rx.len();
        cancellation.cancel();
        drop(blocks_to_insert_rx);
        handle.await.expect("join").expect("prefetcher");

        assert_eq!(fetched, PREFETCH_WINDOW);
        assert!(requests.load(Ordering::SeqCst) <= PREFETCH_WINDOW as u64 + 1);
    }

    #[tokio::test]
    async fn proof_cap_pauses_until_proofs_advance() {
        let proofs_latest = Arc::new(AtomicU64::new(0));
        let mut local = MockFollowLocalClient::new();
        local.expect_block_info().returning(|tag| {
            Ok(Some(match tag {
                BlockNumberOrTag::Number(number) => block_info(number),
                _ => block_info(0),
            }))
        });
        local.expect_l1_block_hash().returning(|_| Ok(Some(B256::ZERO)));
        let proofs_for_mock = Arc::clone(&proofs_latest);
        local
            .expect_proofs_latest()
            .returning(move || Ok(Some(proofs_for_mock.load(Ordering::SeqCst))));
        let local = Arc::new(local);

        let mut source = MockRemoteClient::new();
        source.expect_get_block_number().with(eq(BlockNumberOrTag::Latest)).returning(|_| Ok(20));
        source.expect_get_block_info().returning(|tag| {
            Ok(match tag {
                BlockNumberOrTag::Latest => source_block_info(20),
                BlockNumberOrTag::Number(number) => source_block_info(number),
                _ => source_block_info(0),
            })
        });
        source.expect_get_payload_by_number().returning(|number| Ok(payload(number)));
        let engine = Arc::new(RecordingEngine {
            inserted: Mutex::new(Vec::new()),
            labels: Mutex::new(Vec::new()),
            delay: Duration::ZERO,
        });
        let cancellation = CancellationToken::new();
        let proof_gate = ActiveProofGate::new(Arc::clone(&local), DEFAULT_PROOFS_MAX_BLOCKS_AHEAD)
            .await
            .expect("proof gate");
        let engine_for_runtime: Arc<dyn FollowEngine> = Arc::<RecordingEngine>::clone(&engine);
        let runtime = FollowRuntime::new(
            Arc::clone(&local),
            Arc::new(source),
            engine_for_runtime,
            cancellation.clone(),
            block_info(0),
            proof_gate,
            Duration::ZERO,
        );
        let handle = tokio::spawn(async move { runtime.start().await });

        time::sleep(Duration::from_millis(500)).await;
        assert_eq!(engine.inserted.lock().await.len(), DEFAULT_PROOFS_MAX_BLOCKS_AHEAD as usize);

        proofs_latest.store(10, Ordering::SeqCst);
        time::sleep(Duration::from_millis(500)).await;
        cancellation.cancel();
        handle.await.expect("join").expect("insert loop");

        assert!(engine.inserted.lock().await.len() > DEFAULT_PROOFS_MAX_BLOCKS_AHEAD as usize);
    }

    #[tokio::test]
    async fn safe_promotes_in_range_and_finalized_does_not_unwind() {
        // local: latest=10, safe=8, finalized=7. Source safe=9 (in range, coherent with local);
        // source finalized=6 (below local finalized, must not unwind).
        let local = Arc::new(local_client(10, 8, 7, 100));
        let mut source = MockRemoteClient::new();
        source
            .expect_get_block_info()
            .with(eq(BlockNumberOrTag::Safe))
            .returning(|_| Ok(source_block_info(9)));
        source
            .expect_get_block_info()
            .with(eq(BlockNumberOrTag::Finalized))
            .returning(|_| Ok(source_block_info(6)));
        let engine = Arc::new(RecordingEngine {
            inserted: Mutex::new(Vec::new()),
            labels: Mutex::new(Vec::new()),
            delay: Duration::ZERO,
        });
        let engine_for_update: Arc<dyn FollowEngine> = Arc::<RecordingEngine>::clone(&engine);
        FollowRuntime::<MockFollowLocalClient, MockRemoteClient, NoopProofGate>::update_safe_and_finalized(
            local,
            Arc::new(source),
            engine_for_update,
            &CancellationToken::new(),
        )
        .await
        .expect("labels");

        assert_eq!(*engine.labels.lock().await, vec![(Some(9), None)]);
    }

    #[tokio::test]
    async fn safe_skips_when_source_ahead_of_local_latest() {
        // Source safe (20) is ahead of local latest (10), so block 20 is not locally verifiable.
        // Finalized (6) is below local finalized (7) and is skipped.
        let local = Arc::new(local_client(10, 8, 7, 100));
        let mut source = MockRemoteClient::new();
        source
            .expect_get_block_info()
            .with(eq(BlockNumberOrTag::Safe))
            .returning(|_| Ok(source_block_info(20)));
        source
            .expect_get_block_info()
            .with(eq(BlockNumberOrTag::Finalized))
            .returning(|_| Ok(source_block_info(6)));
        let engine = Arc::new(RecordingEngine {
            inserted: Mutex::new(Vec::new()),
            labels: Mutex::new(Vec::new()),
            delay: Duration::ZERO,
        });
        let engine_for_update: Arc<dyn FollowEngine> = Arc::<RecordingEngine>::clone(&engine);
        FollowRuntime::<MockFollowLocalClient, MockRemoteClient, NoopProofGate>::update_safe_and_finalized(
            local,
            Arc::new(source),
            engine_for_update,
            &CancellationToken::new(),
        )
        .await
        .expect("labels");

        assert!(engine.labels.lock().await.is_empty());
    }

    #[tokio::test]
    async fn out_of_range_source_labels_skip_l1_origin_validation() {
        let mut local = MockFollowLocalClient::new();
        local.expect_block_info().returning(|tag| {
            Ok(Some(match tag {
                BlockNumberOrTag::Latest => block_info(10),
                BlockNumberOrTag::Safe => block_info(8),
                BlockNumberOrTag::Finalized => block_info(7),
                _ => panic!("unexpected local block lookup: {tag:?}"),
            }))
        });
        local.expect_l1_block_hash().times(0);

        let mut source = MockRemoteClient::new();
        source
            .expect_get_block_info()
            .with(eq(BlockNumberOrTag::Safe))
            .returning(|_| Ok(source_block_info(20)));
        source
            .expect_get_block_info()
            .with(eq(BlockNumberOrTag::Finalized))
            .returning(|_| Ok(source_block_info(6)));
        let engine = Arc::new(RecordingEngine {
            inserted: Mutex::new(Vec::new()),
            labels: Mutex::new(Vec::new()),
            delay: Duration::ZERO,
        });
        let engine_for_update: Arc<dyn FollowEngine> = Arc::<RecordingEngine>::clone(&engine);

        FollowRuntime::<MockFollowLocalClient, MockRemoteClient, NoopProofGate>::update_safe_and_finalized(
            Arc::new(local),
            Arc::new(source),
            engine_for_update,
            &CancellationToken::new(),
        )
        .await
        .expect("labels");

        assert!(engine.labels.lock().await.is_empty());
    }

    #[tokio::test]
    async fn safe_and_finalized_update_bootstraps_without_local_safe_label() {
        let mut local = MockFollowLocalClient::new();
        local.expect_block_info().returning(|tag| {
            Ok(match tag {
                BlockNumberOrTag::Latest => Some(block_info(10)),
                BlockNumberOrTag::Safe | BlockNumberOrTag::Finalized => None,
                BlockNumberOrTag::Number(number) => Some(block_info(number)),
                _ => panic!("unexpected local block lookup: {tag:?}"),
            })
        });
        local.expect_l1_block_hash().returning(|_| Ok(Some(B256::ZERO)));
        let mut source = MockRemoteClient::new();
        source
            .expect_get_block_info()
            .with(eq(BlockNumberOrTag::Safe))
            .returning(|_| Ok(source_block_info(8)));
        source
            .expect_get_block_info()
            .with(eq(BlockNumberOrTag::Finalized))
            .returning(|_| Ok(source_block_info(5)));
        let engine = Arc::new(RecordingEngine {
            inserted: Mutex::new(Vec::new()),
            labels: Mutex::new(Vec::new()),
            delay: Duration::ZERO,
        });
        let engine_for_update: Arc<dyn FollowEngine> = Arc::<RecordingEngine>::clone(&engine);
        FollowRuntime::<MockFollowLocalClient, MockRemoteClient, NoopProofGate>::update_safe_and_finalized(
            Arc::new(local),
            Arc::new(source),
            engine_for_update,
            &CancellationToken::new(),
        )
        .await
        .expect("bootstrap labels");

        assert_eq!(*engine.labels.lock().await, vec![(Some(8), Some(5))]);
    }

    #[tokio::test]
    async fn safe_and_finalized_update_skips_finalized_when_safe_unverified() {
        let mut local = MockFollowLocalClient::new();
        local.expect_block_info().returning(|tag| {
            Ok(match tag {
                BlockNumberOrTag::Latest => Some(block_info(10)),
                BlockNumberOrTag::Safe | BlockNumberOrTag::Finalized => None,
                _ => panic!("unexpected local block lookup: {tag:?}"),
            })
        });
        let mut source = MockRemoteClient::new();
        source
            .expect_get_block_info()
            .with(eq(BlockNumberOrTag::Safe))
            .returning(|_| Ok(source_block_info(12)));
        let engine = Arc::new(RecordingEngine {
            inserted: Mutex::new(Vec::new()),
            labels: Mutex::new(Vec::new()),
            delay: Duration::ZERO,
        });
        let engine_for_update: Arc<dyn FollowEngine> = Arc::<RecordingEngine>::clone(&engine);
        FollowRuntime::<MockFollowLocalClient, MockRemoteClient, NoopProofGate>::update_safe_and_finalized(
            Arc::new(local),
            Arc::new(source),
            engine_for_update,
            &CancellationToken::new(),
        )
        .await
        .expect("skip update");

        assert!(engine.labels.lock().await.is_empty());
    }

    #[tokio::test]
    async fn safe_label_rejects_source_hash_mismatch() {
        // Safe label hash disagrees with the local block at that height; returns
        // SourceBlockHashMismatch and does not promote labels.
        let local = Arc::new(local_client(10, 8, 7, 100));
        let mut source = MockRemoteClient::new();
        source.expect_get_block_info().with(eq(BlockNumberOrTag::Safe)).times(1).returning(|_| {
            Ok(BlockInfo { number: 10, hash: B256::from([99; 32]), ..Default::default() })
        });
        let engine = Arc::new(RecordingEngine {
            inserted: Mutex::new(Vec::new()),
            labels: Mutex::new(Vec::new()),
            delay: Duration::ZERO,
        });
        let engine_for_update: Arc<dyn FollowEngine> = Arc::<RecordingEngine>::clone(&engine);

        let error =
            FollowRuntime::<MockFollowLocalClient, MockRemoteClient, NoopProofGate>::update_safe_and_finalized(
                local,
                Arc::new(source),
                engine_for_update,
                &CancellationToken::new(),
            )
            .await
            .expect_err("mismatched source hash");

        assert!(matches!(error, FollowError::SourceBlockHashMismatch { number: 10, .. }));
        assert!(engine.labels.lock().await.is_empty());
    }

    #[tokio::test]
    async fn l2_origin_mismatch_does_not_block_label_promotion() {
        let mut local = MockFollowLocalClient::new();
        local.expect_block_info().returning(|tag| {
            Ok(Some(match tag {
                BlockNumberOrTag::Latest => block_info(10),
                BlockNumberOrTag::Safe => block_info(8),
                BlockNumberOrTag::Finalized => block_info(7),
                BlockNumberOrTag::Number(9) => L2BlockInfo {
                    l1_origin: alloy_eips::BlockNumHash {
                        number: 0,
                        hash: B256::with_last_byte(1),
                    },
                    ..block_info(9)
                },
                _ => panic!("unexpected local block lookup: {tag:?}"),
            }))
        });
        local.expect_l1_block_hash().returning(|_| Ok(Some(B256::ZERO)));
        let mut source = MockRemoteClient::new();
        source
            .expect_get_block_info()
            .with(eq(BlockNumberOrTag::Safe))
            .returning(|_| Ok(source_block_info(9)));
        source
            .expect_get_block_info()
            .with(eq(BlockNumberOrTag::Finalized))
            .returning(|_| Ok(source_block_info(6)));
        let engine = Arc::new(RecordingEngine {
            inserted: Mutex::new(Vec::new()),
            labels: Mutex::new(Vec::new()),
            delay: Duration::ZERO,
        });
        let engine_for_update: Arc<dyn FollowEngine> = Arc::<RecordingEngine>::clone(&engine);

        FollowRuntime::<MockFollowLocalClient, MockRemoteClient, NoopProofGate>::update_safe_and_finalized(
            Arc::new(local),
            Arc::new(source),
            engine_for_update,
            &CancellationToken::new(),
        )
        .await
        .expect("label update");

        assert_eq!(*engine.labels.lock().await, vec![(Some(9), None)]);
    }

    #[tokio::test]
    async fn unavailable_l2_origin_does_not_block_label_promotion() {
        let mut local = MockFollowLocalClient::new();
        local.expect_block_info().returning(|tag| {
            Ok(Some(match tag {
                BlockNumberOrTag::Latest => block_info(10),
                BlockNumberOrTag::Safe => block_info(8),
                BlockNumberOrTag::Finalized => block_info(7),
                BlockNumberOrTag::Number(9) => block_info(9),
                _ => panic!("unexpected local block lookup: {tag:?}"),
            }))
        });
        local.expect_l1_block_hash().returning(|_| Ok(None));
        let mut source = MockRemoteClient::new();
        source
            .expect_get_block_info()
            .with(eq(BlockNumberOrTag::Safe))
            .returning(|_| Ok(source_block_info(9)));
        source
            .expect_get_block_info()
            .with(eq(BlockNumberOrTag::Finalized))
            .returning(|_| Ok(source_block_info(6)));
        let engine = Arc::new(RecordingEngine {
            inserted: Mutex::new(Vec::new()),
            labels: Mutex::new(Vec::new()),
            delay: Duration::ZERO,
        });
        let engine_for_update: Arc<dyn FollowEngine> = Arc::<RecordingEngine>::clone(&engine);

        FollowRuntime::<MockFollowLocalClient, MockRemoteClient, NoopProofGate>::update_safe_and_finalized(
            Arc::new(local),
            Arc::new(source),
            engine_for_update,
            &CancellationToken::new(),
        )
        .await
        .expect("label update");

        assert_eq!(*engine.labels.lock().await, vec![(Some(9), None)]);
    }

    #[tokio::test]
    async fn finalized_label_rejects_source_hash_mismatch() {
        // Safe label is consistent so evaluation reaches finalized; the in-range finalized hash
        // disagrees with local, which returns SourceBlockHashMismatch.
        let local = Arc::new(local_client(10, 9, 7, 100));
        let mut source = MockRemoteClient::new();
        source
            .expect_get_block_info()
            .with(eq(BlockNumberOrTag::Safe))
            .returning(|_| Ok(source_block_info(9)));
        source.expect_get_block_info().with(eq(BlockNumberOrTag::Finalized)).times(1).returning(
            |_| Ok(BlockInfo { number: 8, hash: B256::from([99; 32]), ..Default::default() }),
        );
        let engine = Arc::new(RecordingEngine {
            inserted: Mutex::new(Vec::new()),
            labels: Mutex::new(Vec::new()),
            delay: Duration::ZERO,
        });
        let engine_for_update: Arc<dyn FollowEngine> = Arc::<RecordingEngine>::clone(&engine);

        let error =
            FollowRuntime::<MockFollowLocalClient, MockRemoteClient, NoopProofGate>::update_safe_and_finalized(
                local,
                Arc::new(source),
                engine_for_update,
                &CancellationToken::new(),
            )
            .await
            .expect_err("mismatched finalized hash");

        assert!(matches!(error, FollowError::SourceBlockHashMismatch { number: 8, .. }));
        assert!(engine.labels.lock().await.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn insert_loop_benchmark_prefetches_source_fetch_latency() {
        let local = Arc::new(local_client(0, 0, 0, 100));
        let source = DelayedSource { latest: 25, fetch_delay: Duration::from_millis(30) };
        let engine = Arc::new(RecordingEngine {
            inserted: Mutex::new(Vec::new()),
            labels: Mutex::new(Vec::new()),
            delay: Duration::from_millis(50),
        });
        let cancellation = CancellationToken::new();
        let engine_for_runtime: Arc<dyn FollowEngine> = Arc::<RecordingEngine>::clone(&engine);
        let runtime = FollowRuntime::new(
            local,
            Arc::new(source),
            engine_for_runtime,
            cancellation.clone(),
            block_info(0),
            NoopProofGate,
            Duration::ZERO,
        );
        let started = Instant::now();
        let handle = tokio::spawn(async move { runtime.start().await });

        loop {
            if engine.inserted.lock().await.len() >= 20 {
                cancellation.cancel();
                break;
            }
            time::sleep(Duration::from_millis(10)).await;
        }
        handle.await.expect("join").expect("insert loop");

        let elapsed_per_block = started.elapsed() / 20;
        assert!(
            elapsed_per_block < Duration::from_millis(75),
            "fetch latency appears serialized into insertion: {elapsed_per_block:?}"
        );
    }
}
