//! Block builder adapter that applies lookahead policies and notifies consumers on the scout.

use std::{sync::Arc, time::Instant};

use alloy_primitives::{Address, TxHash};
use evm2::{TxStateChanges, interpreter::InstrStop};
use reth_evm::{
    BlockExecutionError, BlockExecutor, CommitChanges, Evm, ExecutorTx, GasOutput,
    execute::BlockBuilder,
};

use crate::{
    AcceptedTx, DeadlineInspector, LookaheadAccessStats, LookaheadConfig, LookaheadConsumer,
    LookaheadDisposition, LookaheadDrop, LookaheadDropReason, LookaheadFeed, LookaheadMetrics,
    LookaheadMode, LookaheadPolicy, LookaheadProgress, LookaheadProgressGuard, LookaheadResult,
    LookaheadStopToken, LookaheadTxStatus, LookaheadVerdict, SharedDeadlineInspector,
};

/// Metadata supplied for each candidate executed through [`LookaheadBlockBuilder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LookaheadTxMeta {
    /// Transaction hash.
    pub tx_hash: TxHash,
    /// Transaction sender address.
    pub sender: Address,
    /// Transaction nonce.
    pub nonce: u64,
    /// Transaction gas limit.
    pub gas_limit: u64,
    /// Estimated DA byte size contributed by this transaction.
    pub da_bytes: u64,
}

/// Outcome of executing a single candidate through [`LookaheadBlockBuilder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookaheadExecOutcome {
    /// The candidate passed policy and the inner commit condition and was committed.
    Committed(GasOutput),
    /// The candidate was dropped by policy and was not committed.
    Dropped(LookaheadDropReason),
    /// The candidate passed policy but was rejected by the inner commit condition.
    RejectedByCommitCondition,
}

/// Wraps a [`BlockBuilder`] on the scout thread to enforce a [`LookaheadPolicy`], collect
/// [`LookaheadResult`] records, notify [`LookaheadConsumer`]s, and forward accepted candidates.
#[derive(Debug)]
pub struct LookaheadBlockBuilder<B, P, T> {
    inner: B,
    inspector: Option<SharedDeadlineInspector>,
    policy: P,
    consumers: Vec<Arc<dyn LookaheadConsumer>>,
    feed: Option<(LookaheadFeed<T>, LookaheadStopToken)>,
    progress: Arc<LookaheadProgress>,
    mode: LookaheadMode,
    max_drops_per_build: usize,
    wants_storage_slot_stats: bool,
    drops: Vec<LookaheadDrop>,
    would_drops: u64,
    accepted_count: u64,
    cumulative_gas_used: u64,
    cumulative_da_bytes: u64,
}

impl<B, P, T> LookaheadBlockBuilder<B, P, T>
where
    P: LookaheadPolicy,
{
    /// Creates a new adapter over `inner` using the given policy, consumers, optional feed, and
    /// configuration. Cumulative gas and DA totals start at `(0, 0)` (pool-only totals); call
    /// [`Self::with_initial_totals`] when full-block totals including pre-pool transactions are
    /// desired.
    pub fn new(
        inner: B,
        policy: P,
        consumers: Vec<Arc<dyn LookaheadConsumer>>,
        feed: Option<(LookaheadFeed<T>, LookaheadStopToken)>,
        progress: Arc<LookaheadProgress>,
        config: &LookaheadConfig,
    ) -> Self {
        let wants_storage_slot_stats = policy.wants_storage_slot_stats()
            || consumers.iter().any(|consumer| consumer.wants_storage_slot_stats());
        Self {
            inner,
            inspector: None,
            policy,
            consumers,
            feed,
            progress,
            mode: config.mode,
            max_drops_per_build: config.max_drops_per_build,
            wants_storage_slot_stats,
            drops: Vec::new(),
            would_drops: 0,
            accepted_count: 0,
            cumulative_gas_used: 0,
            cumulative_da_bytes: 0,
        }
    }

    /// Installs `inspector` on the inner builder's EVM. It is armed for each candidate with the
    /// policy's limits. Without it, candidates run uninterrupted.
    #[must_use]
    pub fn with_inspector(mut self, inspector: DeadlineInspector) -> Self
    where
        B: BlockBuilder,
    {
        let inspector = SharedDeadlineInspector::new(inspector);
        self.inner.evm_mut().set_inspector(inspector.clone());
        self.inspector = Some(inspector);
        self
    }

    /// Sets cumulative gas and DA byte baselines from pre-pool transactions executed before the
    /// first pool candidate (for example, sequencer transactions).
    #[must_use]
    pub const fn with_initial_totals(
        mut self,
        cumulative_gas_used: u64,
        cumulative_da_bytes: u64,
    ) -> Self {
        self.cumulative_gas_used = cumulative_gas_used;
        self.cumulative_da_bytes = cumulative_da_bytes;
        self
    }

    /// Executes a single candidate transaction through the inner builder, evaluating policy before
    /// commit so dropped candidates leave the scout's state unchanged.
    ///
    /// Returns any feed-delivery error via `Err` only after reverting nothing on the scout; callers
    /// can stop selecting when the follower disconnects. A candidate cut short by the stop signal
    /// before its deadline also returns `Err`. It is not a policy decision, so it is neither
    /// committed, counted as a drop or would-drop, nor shown to consumers.
    pub fn execute_candidate<X, F>(
        &mut self,
        tx: X,
        meta: LookaheadTxMeta,
        feed_tx: Option<T>,
        commit_condition: F,
    ) -> Result<LookaheadExecOutcome, BlockExecutionError>
    where
        B: BlockBuilder,
        X: ExecutorTx<B::Executor>,
        F: FnOnce(
            &evm2::TxResult<<<B::Executor as BlockExecutor>::Evm as Evm>::EvmTypes>,
            TxStateChanges<'_>,
        ) -> CommitChanges,
    {
        let mut limits = self.policy.before_execute(meta.tx_hash, meta.sender, meta.gas_limit);
        if !self.mode.is_enforce() {
            limits.interruptible = false;
        }

        // Progress tracks EVM execution only, never access-stat collection, policy evaluation,
        // commit condition (which may take pool locks), feed delivery, or consumer callbacks.
        let progress_guard =
            LookaheadProgressGuard::begin(&self.progress, meta.tx_hash, self.accepted_count);
        let progress = &self.progress;
        // Taken before the deadline is armed, so an execution interrupted at the deadline always
        // measures at least that long.
        let tx_start = Instant::now();
        if let Some(inspector) = &self.inspector {
            inspector.0.borrow_mut().arm(limits);
        }
        let inspector = &self.inspector;

        let policy = &self.policy;
        let mode = self.mode;
        let wants_storage_slot_stats = self.wants_storage_slot_stats;
        let base_gas = self.cumulative_gas_used;
        let base_da = self.cumulative_da_bytes;
        let next_position = self.accepted_count;

        let mut captured_result: Option<LookaheadResult> = None;
        let mut drop_reason: Option<LookaheadDropReason> = None;
        let mut would_drop = false;
        let mut stopped = false;

        let exec_result = self.inner.execute_transaction_with_commit_condition(tx, |res, state| {
            let evm_duration = tx_start.elapsed();
            // Clear immediately when EVM execution returns so post-execution work cannot trigger
            // false stuck-scout detection. `progress_guard` remains alive only to clear on panic
            // or early error before this closure runs.
            progress.clear();
            let interrupted =
                inspector.as_ref().is_some_and(|inspector| inspector.0.borrow().was_interrupted());
            if interrupted && limits.deadline.is_none_or(|deadline| evm_duration < deadline) {
                stopped = true;
                return CommitChanges::No;
            }

            let status = if res.status {
                LookaheadTxStatus::Success
            } else if res.stop == InstrStop::Revert {
                LookaheadTxStatus::Revert
            } else {
                LookaheadTxStatus::Halt
            };
            let gas_used = res.tx_gas_used();
            let log_count = res.logs.len() as u64;
            let access_stats = Self::collect_access_stats(state, wants_storage_slot_stats);

            let mut candidate = LookaheadResult {
                tx_hash: meta.tx_hash,
                sender: meta.sender,
                nonce: meta.nonce,
                position: None,
                evm_duration,
                total_duration: evm_duration,
                gas_limit: meta.gas_limit,
                gas_used,
                cumulative_gas_used: base_gas.saturating_add(gas_used),
                cumulative_da_bytes: base_da.saturating_add(meta.da_bytes),
                status,
                log_count,
                access_stats,
                interrupted,
                disposition: LookaheadDisposition::Accepted,
            };

            let verdict = policy.evaluate(&candidate);
            let pending_would_drop = match verdict {
                LookaheadVerdict::Drop(reason) if mode.is_enforce() => {
                    candidate.disposition = LookaheadDisposition::Dropped(reason);
                    drop_reason = Some(reason);
                    captured_result = Some(candidate);
                    return CommitChanges::No;
                }
                LookaheadVerdict::Drop(_) if mode.is_observe() => true,
                _ => false,
            };

            let commit = commit_condition(res, state);
            if commit.should_commit() {
                would_drop = pending_would_drop;
                candidate.position = Some(next_position);
            }
            captured_result = Some(candidate);
            commit
        });

        if let Some(inspector) = &self.inspector {
            inspector.0.borrow_mut().disarm();
        }
        drop(progress_guard);

        let outcome = exec_result?;
        let total_duration = tx_start.elapsed();
        if stopped {
            LookaheadMetrics.record_stopped_execution();
            return Err(BlockExecutionError::msg("lookahead scout stopped during execution"));
        }

        if would_drop {
            self.would_drops = self.would_drops.saturating_add(1);
        }

        let exec_outcome = match (drop_reason, outcome) {
            (Some(reason), _) => {
                let evm_duration =
                    captured_result.as_ref().map_or(total_duration, |r| r.evm_duration);
                self.drops.push(LookaheadDrop {
                    tx_hash: meta.tx_hash,
                    sender: meta.sender,
                    nonce: meta.nonce,
                    reason,
                    evm_duration,
                    accepted_before: self.accepted_count,
                });
                LookaheadExecOutcome::Dropped(reason)
            }
            (None, Some(gas_output)) => {
                let next_gas = self.cumulative_gas_used.saturating_add(gas_output.tx_gas_used());
                let next_da = self.cumulative_da_bytes.saturating_add(meta.da_bytes);

                if let (Some((feed, stop_token)), Some(tx_item)) = (&self.feed, feed_tx) {
                    let item = AcceptedTx {
                        tx: tx_item,
                        position: next_position,
                        cumulative_gas_used: next_gas,
                        cumulative_da_bytes: next_da,
                    };
                    if feed.send_accepted_with_stop(item, stop_token).is_err() {
                        return Err(BlockExecutionError::msg("lookahead feed closed or stopped"));
                    }
                }

                self.cumulative_gas_used = next_gas;
                self.cumulative_da_bytes = next_da;
                self.accepted_count = self.accepted_count.saturating_add(1);
                LookaheadExecOutcome::Committed(gas_output)
            }
            (None, None) => LookaheadExecOutcome::RejectedByCommitCondition,
        };

        // Only notify consumers for committed or policy-dropped candidates; LookaheadDisposition
        // has no separate variant for inner commit-condition rejections.
        if !matches!(exec_outcome, LookaheadExecOutcome::RejectedByCommitCondition)
            && let Some(mut result) = captured_result
        {
            result.total_duration = total_duration;
            if let LookaheadExecOutcome::Committed(gas_output) = exec_outcome {
                result.cumulative_gas_used = self.cumulative_gas_used;
                result.gas_used = gas_output.tx_gas_used();
            }
            for consumer in &self.consumers {
                consumer.on_result(&result);
            }
        }

        Ok(exec_outcome)
    }

    /// Returns `true` when dropped candidates have reached the configured per-build cap.
    pub const fn drop_cap_reached(&self) -> bool {
        self.max_drops_per_build > 0 && self.drops.len() >= self.max_drops_per_build
    }

    /// Returns the candidates dropped during this build.
    pub fn drops(&self) -> &[LookaheadDrop] {
        &self.drops
    }

    /// Drains and returns the candidates dropped during this build.
    pub fn take_drops(&mut self) -> Vec<LookaheadDrop> {
        std::mem::take(&mut self.drops)
    }

    /// Returns the count of observe-mode candidates that would have been dropped.
    pub const fn would_drops(&self) -> u64 {
        self.would_drops
    }

    /// Returns the number of accepted candidates committed during this build.
    pub const fn accepted_count(&self) -> u64 {
        self.accepted_count
    }

    /// Returns cumulative gas used across accepted candidates.
    pub const fn cumulative_gas_used(&self) -> u64 {
        self.cumulative_gas_used
    }

    /// Returns cumulative DA bytes across accepted candidates.
    pub const fn cumulative_da_bytes(&self) -> u64 {
        self.cumulative_da_bytes
    }

    /// Returns a reference to the inner builder.
    pub const fn inner(&self) -> &B {
        &self.inner
    }

    /// Returns a mutable reference to the inner builder.
    pub const fn inner_mut(&mut self) -> &mut B {
        &mut self.inner
    }

    /// Consumes the adapter and returns the inner builder.
    pub fn into_inner(self) -> B {
        self.inner
    }

    fn collect_access_stats(
        state: TxStateChanges<'_>,
        wants_storage_slot_stats: bool,
    ) -> LookaheadAccessStats {
        let mut accounts_touched = 0u64;
        let mut slots_read = 0u64;
        let mut slots_written = 0u64;
        for account in state.account_changes() {
            accounts_touched = accounts_touched.saturating_add(1);
            if wants_storage_slot_stats {
                slots_read = slots_read.saturating_add(account.storage.slots.len() as u64);
                slots_written =
                    slots_written.saturating_add(account.storage.changed_slots().count() as u64);
            }
        }

        LookaheadAccessStats {
            accounts_touched,
            storage_slots_read: wants_storage_slot_stats.then_some(slots_read),
            storage_slots_written: wants_storage_slot_stats.then_some(slots_written),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{LazyLock, Mutex},
        time::Duration,
    };

    use alloy_consensus::{Header, Signed, TxLegacy, transaction::Recovered};
    use alloy_primitives::{B256, Bytes, Signature, TxKind, U256, address};
    use base_common_consensus::{BasePrimitives, BaseTransactionSigned};
    use base_execution_chainspec::BaseChainSpecBuilder;
    use base_execution_evm::{BaseEvmConfig, BaseNextBlockEnvAttributes};
    use evm2::{
        bytecode::Bytecode,
        evm::{AccountInfo, InMemoryDB},
    };
    use metrics_exporter_prometheus::PrometheusBuilder;
    use reth_evm::{BlockExecutorFor, ConfigureEvm};
    use reth_primitives_traits::SealedHeader;

    use super::*;
    use crate::{AcceptAllPolicy, DeadlinePolicy, LookaheadChannel, LookaheadStopHandle};

    const SENDER: Address = address!("0000000000000000000000000000000000000010");
    const TARGET: Address = address!("0000000000000000000000000000000000000020");

    // PUSH1 0x01, PUSH1 0x00, SSTORE, JUMPDEST, PUSH1 0x05, JUMP
    const STORE_THEN_LOOP: [u8; 9] = [0x60, 0x01, 0x60, 0x00, 0x55, 0x5b, 0x60, 0x05, 0x56];
    // PUSH1 0x01, PUSH1 0x00, SSTORE, STOP
    const STORE_ONCE: [u8; 6] = [0x60, 0x01, 0x60, 0x00, 0x55, 0x00];

    static CONFIG: LazyLock<BaseEvmConfig> = LazyLock::new(|| {
        BaseEvmConfig::base(Arc::new(BaseChainSpecBuilder::base_mainnet().build()))
    });
    static PARENT: LazyLock<SealedHeader> = LazyLock::new(|| {
        SealedHeader::seal_slow(Header {
            number: 1,
            timestamp: 1,
            gas_limit: 30_000_000,
            base_fee_per_gas: Some(1),
            ..Default::default()
        })
    });

    #[derive(Debug, Default)]
    pub struct RecordingConsumer {
        seen: Mutex<Vec<LookaheadResult>>,
        progress_at_callback: Option<Arc<LookaheadProgress>>,
        saw_in_flight_at_callback: Mutex<bool>,
        want_slots: bool,
    }

    impl LookaheadConsumer for RecordingConsumer {
        fn on_result(&self, result: &LookaheadResult) {
            self.seen.lock().unwrap().push(result.clone());
            if let Some(progress) = &self.progress_at_callback {
                *self.saw_in_flight_at_callback.lock().unwrap() = progress.current().is_some();
            }
        }

        fn wants_storage_slot_stats(&self) -> bool {
            self.want_slots
        }
    }

    fn make_builder(
        code: &[u8],
    ) -> impl BlockBuilder<
        Primitives = BasePrimitives,
        Executor = BlockExecutorFor<'static, BaseEvmConfig>,
    > {
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            &SENDER,
            AccountInfo::default().with_balance(U256::from(10_000_000_000_000_000_000u128)),
        );
        db.insert_account_info(
            &TARGET,
            AccountInfo::default()
                .with_nonce(1)
                .with_code(Bytecode::new_raw(Bytes::copy_from_slice(code))),
        );
        let attributes = BaseNextBlockEnvAttributes {
            timestamp: 3,
            suggested_fee_recipient: Address::repeat_byte(0x33),
            prev_randao: B256::repeat_byte(0x77),
            gas_limit: 30_000_000,
            parent_beacon_block_root: Some(B256::ZERO),
            extra_data: Default::default(),
        };
        CONFIG.builder_for_next_block(db, &PARENT, attributes).expect("block builder")
    }

    fn make_tx(nonce: u64, gas_limit: u64) -> (Recovered<BaseTransactionSigned>, LookaheadTxMeta) {
        let legacy = TxLegacy {
            nonce,
            gas_price: 1_000_000_000,
            gas_limit,
            to: TxKind::Call(TARGET),
            value: U256::ZERO,
            input: Bytes::new(),
            chain_id: Some(8453),
        };
        let signed = BaseTransactionSigned::Legacy(Signed::new_unchecked(
            legacy,
            Signature::test_signature(),
            B256::repeat_byte(nonce as u8 + 1),
        ));
        let tx_hash = B256::repeat_byte(nonce as u8 + 1);
        let recovered = Recovered::new_unchecked(signed, SENDER);
        let meta = LookaheadTxMeta { tx_hash, sender: SENDER, nonce, gas_limit, da_bytes: 120 };
        (recovered, meta)
    }

    #[test]
    fn dropped_tx_leaves_scout_state_and_nonce_unchanged() {
        // SSTORE(0, 1) followed by infinite loop (pc=5 -> JUMP pc=5)
        let inner = make_builder(&STORE_THEN_LOOP);

        let config = LookaheadConfig {
            mode: LookaheadMode::Enforce,
            deadline: Duration::from_millis(5),
            ..LookaheadConfig::default()
        };
        let policy = DeadlinePolicy::from_config(&config);
        let consumer = Arc::new(RecordingConsumer { want_slots: true, ..Default::default() });
        let (feed, rx) = LookaheadChannel::bounded::<u64>(4);
        let progress = Arc::new(LookaheadProgress::new());
        let (_stop, stop_token) = LookaheadStopHandle::new();

        let mut adapter = LookaheadBlockBuilder::new(
            inner,
            policy,
            vec![Arc::clone(&consumer) as Arc<dyn LookaheadConsumer>],
            Some((feed, stop_token)),
            Arc::clone(&progress),
            &config,
        )
        .with_inspector(DeadlineInspector::new(16));

        let (tx, meta) = make_tx(0, 10_000_000);
        let outcome = adapter
            .execute_candidate(tx, meta, Some(42), |_, _| CommitChanges::Yes)
            .expect("execution completes");

        assert_eq!(outcome, LookaheadExecOutcome::Dropped(LookaheadDropReason::Interrupted));
        assert_eq!(adapter.accepted_count(), 0);
        assert_eq!(adapter.drops().len(), 1);
        assert!(adapter.drops()[0].evm_duration >= config.deadline);
        assert!(rx.is_empty());
        assert_eq!(progress.current(), None);

        let state = adapter.inner_mut().evm_mut().state_mut();
        let slot = state.storage(&TARGET).expect("storage").into_slot(U256::ZERO).expect("slot");
        assert_eq!(slot.current(), U256::ZERO);
        let sender =
            state.account_info_untracked(&SENDER).expect("sender lookup").expect("sender exists");
        assert_eq!(sender.nonce, 0);

        let seen = consumer.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].interrupted);
        assert_eq!(
            seen[0].disposition,
            LookaheadDisposition::Dropped(LookaheadDropReason::Interrupted)
        );
        assert_eq!(seen[0].position, None);
    }

    #[test]
    fn execution_cut_short_by_stop_is_not_a_deadline_drop() {
        for mode in [LookaheadMode::Observe, LookaheadMode::Enforce] {
            let (stop, stop_token) = LookaheadStopHandle::new();
            let inner = make_builder(&STORE_THEN_LOOP);
            let inspector = DeadlineInspector::new(16).with_stop_signal(stop_token.as_flag());
            let config = LookaheadConfig {
                mode,
                deadline: Duration::from_secs(60),
                ..LookaheadConfig::default()
            };
            let consumer = Arc::new(RecordingConsumer::default());
            let (feed, rx) = LookaheadChannel::bounded::<u64>(4);
            let mut adapter = LookaheadBlockBuilder::new(
                inner,
                DeadlinePolicy::from_config(&config),
                vec![Arc::clone(&consumer) as Arc<dyn LookaheadConsumer>],
                Some((feed, stop_token)),
                Arc::new(LookaheadProgress::new()),
                &config,
            )
            .with_inspector(inspector);
            stop.stop();

            let recorder = PrometheusBuilder::new().build_recorder();
            let handle = recorder.handle();
            let (tx, meta) = make_tx(0, 10_000_000);
            metrics::with_local_recorder(&recorder, || {
                adapter
                    .execute_candidate(tx, meta, Some(1), |_, _| CommitChanges::Yes)
                    .expect_err("the scout was stopped");
            });
            assert!(
                handle.render().contains("base_builder_lookahead_stopped_executions_total 1"),
                "{mode:?}"
            );
            assert_eq!(adapter.drops().len(), 0);
            assert_eq!(adapter.would_drops(), 0);
            assert_eq!(adapter.accepted_count(), 0);
            assert!(rx.is_empty());
            assert!(consumer.seen.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn accepted_tx_commits_collects_stats_and_sends_to_feed() {
        let inner = make_builder(&STORE_ONCE);
        let config = LookaheadConfig {
            mode: LookaheadMode::Enforce,
            deadline: Duration::from_secs(5),
            ..LookaheadConfig::default()
        };
        let consumer = Arc::new(RecordingConsumer { want_slots: true, ..Default::default() });
        let (feed, rx) = LookaheadChannel::bounded::<u64>(4);
        let progress = Arc::new(LookaheadProgress::new());
        let (_stop, stop_token) = LookaheadStopHandle::new();

        let mut adapter = LookaheadBlockBuilder::new(
            inner,
            AcceptAllPolicy,
            vec![Arc::clone(&consumer) as Arc<dyn LookaheadConsumer>],
            Some((feed, stop_token)),
            Arc::clone(&progress),
            &config,
        )
        .with_inspector(DeadlineInspector::new(16));

        let (tx, meta) = make_tx(0, 100_000);
        let outcome = adapter
            .execute_candidate(tx, meta, Some(7), |_, _| CommitChanges::Yes)
            .expect("execution completes");

        let LookaheadExecOutcome::Committed(gas_output) = outcome else {
            panic!("expected committed, got {outcome:?}");
        };
        assert_eq!(adapter.accepted_count(), 1);
        assert_eq!(adapter.cumulative_gas_used(), gas_output.tx_gas_used());
        assert_eq!(adapter.cumulative_da_bytes(), 120);

        let item = rx.try_recv().expect("accepted item forwarded");
        assert_eq!(item.tx, 7);
        assert_eq!(item.position, 0);
        assert_eq!(item.cumulative_gas_used, gas_output.tx_gas_used());

        let seen = consumer.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].position, Some(0));
        assert_eq!(seen[0].disposition, LookaheadDisposition::Accepted);
        assert_eq!(seen[0].status, LookaheadTxStatus::Success);
        assert_eq!(seen[0].access_stats.storage_slots_written, Some(1));
    }

    #[test]
    fn observe_mode_commits_would_drop_tx_and_counts_it() {
        let inner = make_builder(&STORE_THEN_LOOP);

        let config = LookaheadConfig {
            mode: LookaheadMode::Observe,
            deadline: Duration::from_nanos(1),
            ..LookaheadConfig::default()
        };
        let policy = DeadlinePolicy::from_config(&config);
        let consumer = Arc::new(RecordingConsumer::default());
        let (feed, rx) = LookaheadChannel::bounded::<u64>(4);
        let progress = Arc::new(LookaheadProgress::new());
        let (_stop, stop_token) = LookaheadStopHandle::new();

        let mut adapter = LookaheadBlockBuilder::new(
            inner,
            policy,
            vec![Arc::clone(&consumer) as Arc<dyn LookaheadConsumer>],
            Some((feed, stop_token)),
            progress,
            &config,
        )
        .with_inspector(DeadlineInspector::new(16));

        let (tx, meta) = make_tx(0, 10_000_000);
        let outcome = adapter
            .execute_candidate(tx, meta, Some(99), |_, _| CommitChanges::Yes)
            .expect("execution completes");

        assert!(matches!(outcome, LookaheadExecOutcome::Committed(_)));
        assert_eq!(adapter.accepted_count(), 1);
        assert_eq!(adapter.drops().len(), 0);
        assert_eq!(adapter.would_drops(), 1);
        assert_eq!(rx.try_recv().expect("forwarded in observe mode").tx, 99);

        let seen = consumer.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(!seen[0].interrupted);
        assert_eq!(seen[0].disposition, LookaheadDisposition::Accepted);
    }

    #[test]
    fn rejected_commit_condition_does_not_notify_consumer_as_accepted() {
        let inner = make_builder(&STORE_ONCE);
        let config = LookaheadConfig {
            mode: LookaheadMode::Enforce,
            deadline: Duration::from_secs(5),
            ..LookaheadConfig::default()
        };
        let consumer = Arc::new(RecordingConsumer::default());
        let (feed, rx) = LookaheadChannel::bounded::<u64>(4);
        let progress = Arc::new(LookaheadProgress::new());
        let (_stop, stop_token) = LookaheadStopHandle::new();

        let mut adapter = LookaheadBlockBuilder::new(
            inner,
            AcceptAllPolicy,
            vec![Arc::clone(&consumer) as Arc<dyn LookaheadConsumer>],
            Some((feed, stop_token)),
            progress,
            &config,
        )
        .with_inspector(DeadlineInspector::new(16));

        let (tx, meta) = make_tx(0, 100_000);
        let outcome = adapter
            .execute_candidate(tx, meta, Some(1), |_, _| CommitChanges::No)
            .expect("execution completes");

        assert_eq!(outcome, LookaheadExecOutcome::RejectedByCommitCondition);
        assert_eq!(adapter.accepted_count(), 0);
        assert!(rx.is_empty());
        assert!(consumer.seen.lock().unwrap().is_empty());
    }

    #[test]
    fn initial_totals_offset_reported_gas_and_da_and_clear_progress_before_callback() {
        let inner = make_builder(&STORE_ONCE);
        let config = LookaheadConfig {
            mode: LookaheadMode::Enforce,
            deadline: Duration::from_secs(5),
            ..LookaheadConfig::default()
        };
        let progress = Arc::new(LookaheadProgress::new());
        let consumer = Arc::new(RecordingConsumer {
            progress_at_callback: Some(Arc::clone(&progress)),
            ..Default::default()
        });
        let (feed, rx) = LookaheadChannel::bounded::<u64>(4);
        let (_stop, stop_token) = LookaheadStopHandle::new();

        let mut adapter = LookaheadBlockBuilder::new(
            inner,
            AcceptAllPolicy,
            vec![Arc::clone(&consumer) as Arc<dyn LookaheadConsumer>],
            Some((feed, stop_token)),
            progress,
            &config,
        )
        .with_inspector(DeadlineInspector::new(16))
        .with_initial_totals(50_000, 200);

        let (tx, meta) = make_tx(0, 100_000);
        let outcome = adapter
            .execute_candidate(tx, meta, Some(7), |_, _| CommitChanges::Yes)
            .expect("execution completes");

        let LookaheadExecOutcome::Committed(gas_output) = outcome else {
            panic!("expected committed, got {outcome:?}");
        };
        let expected_gas = 50_000 + gas_output.tx_gas_used();
        assert_eq!(adapter.cumulative_gas_used(), expected_gas);
        assert_eq!(adapter.cumulative_da_bytes(), 320);
        let item = rx.try_recv().expect("forwarded");
        assert_eq!(item.cumulative_gas_used, expected_gas);
        assert_eq!(item.cumulative_da_bytes, 320);
        assert!(!*consumer.saw_in_flight_at_callback.lock().unwrap());
        let seen = consumer.seen.lock().unwrap();
        assert_eq!(seen[0].cumulative_gas_used, expected_gas);
        assert_eq!(seen[0].cumulative_da_bytes, 320);
    }

    #[test]
    fn full_feed_aborts_when_stop_token_fires() {
        let inner = make_builder(&STORE_ONCE);
        let config = LookaheadConfig {
            mode: LookaheadMode::Enforce,
            deadline: Duration::from_secs(5),
            ..LookaheadConfig::default()
        };
        let (feed, _rx) = LookaheadChannel::bounded::<u64>(1);
        let (stop, stop_token) = LookaheadStopHandle::new();
        feed.send_accepted_with_stop(
            AcceptedTx {
                tx: 0,
                position: 0,
                cumulative_gas_used: 21_000,
                cumulative_da_bytes: 100,
            },
            &stop_token,
        )
        .expect("fill channel");
        stop.stop();

        let mut adapter = LookaheadBlockBuilder::new(
            inner,
            AcceptAllPolicy,
            Vec::new(),
            Some((feed, stop_token)),
            Arc::new(LookaheadProgress::new()),
            &config,
        )
        .with_inspector(DeadlineInspector::new(16));

        let (tx, meta) = make_tx(0, 100_000);
        let err = adapter
            .execute_candidate(tx, meta, Some(1), |_, _| CommitChanges::Yes)
            .expect_err("stop token aborts full-feed send");
        assert!(err.to_string().contains("closed or stopped"));
    }

    #[test]
    fn clears_in_flight_progress_before_commit_condition() {
        let config =
            LookaheadConfig { deadline: Duration::from_secs(5), ..LookaheadConfig::default() };
        let progress = Arc::new(LookaheadProgress::new());
        let mut adapter = LookaheadBlockBuilder::new(
            make_builder(&STORE_ONCE),
            AcceptAllPolicy,
            Vec::new(),
            None,
            Arc::clone(&progress),
            &config,
        )
        .with_inspector(DeadlineInspector::new(16));
        let (tx, meta) = make_tx(0, 100_000);
        let mut saw_in_flight = true;
        adapter
            .execute_candidate(tx, meta, Some(1), |_, _| {
                saw_in_flight = progress.current().is_some();
                CommitChanges::Yes
            })
            .expect("commit succeeds");
        assert!(!saw_in_flight, "progress must be cleared before commit condition runs");
    }

    #[test]
    fn zero_drop_cap_never_reports_cap_reached() {
        let config = LookaheadConfig {
            max_drops_per_build: 0,
            deadline: Duration::from_secs(5),
            ..LookaheadConfig::default()
        };
        let adapter: LookaheadBlockBuilder<_, _, u64> = LookaheadBlockBuilder::new(
            make_builder(&STORE_ONCE),
            AcceptAllPolicy,
            Vec::new(),
            None,
            Arc::new(LookaheadProgress::new()),
            &config,
        )
        .with_inspector(DeadlineInspector::new(16));
        assert!(!adapter.drop_cap_reached());
    }
}
