//! Build-thread candidate source that consumes accepted transactions from a lookahead scout.

use std::{
    fmt,
    sync::Arc,
    time::{Duration, Instant},
};

use alloy_primitives::{Address, TxHash};
use base_execution_lookahead::{
    AcceptedTx, LookaheadDivergenceCause, LookaheadProgress, LookaheadReceiver,
};
use base_execution_txpool::ValidityClock;
use crossbeam_channel::{RecvTimeoutError, TryRecvError};
use evm2::evm::TxStateChanges;
use reth_payload_util::PayloadTransactions;
use reth_tasks::CancelOnDrop;
use reth_transaction_pool::{PoolTransaction, ValidPoolTransaction};
use tracing::{trace, warn};

use crate::{LookaheadConsiderations, ParkablePayloadTransactions};

/// Default slice duration while waiting on the scout channel before rechecking stop signals.
pub const DEFAULT_FOLLOWER_POLL_INTERVAL: Duration = Duration::from_micros(500);

/// Divergence detected when the follower disagrees with the scout's accepted stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LookaheadFollowerDivergence {
    /// The build loop parked a transaction the scout had accepted.
    Parked,
    /// The build loop marked a transaction invalid after the scout accepted it.
    Invalid,
    /// The build loop discarded a transaction the scout had accepted.
    Skipped,
    /// Cumulative gas used on the follower differed from the scout at the same position.
    GasMismatch,
}

impl LookaheadFollowerDivergence {
    /// Returns the canonical metric label for this divergence cause.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Parked => "parked",
            Self::Invalid => "invalid",
            Self::Skipped => "excluded",
            Self::GasMismatch => "gas_mismatch",
        }
    }

    /// Returns the metric cause for this divergence.
    pub const fn metric_cause(self) -> LookaheadDivergenceCause {
        match self {
            Self::Parked => LookaheadDivergenceCause::Parked,
            Self::Invalid => LookaheadDivergenceCause::Invalid,
            Self::Skipped => LookaheadDivergenceCause::Excluded,
            Self::GasMismatch => LookaheadDivergenceCause::GasMismatch,
        }
    }
}

impl fmt::Display for LookaheadFollowerDivergence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Reason [`LookaheadFollower`] stopped yielding candidate transactions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LookaheadFollowerStop {
    /// The scout closed the channel after finishing candidate selection.
    ScoutFinished,
    /// The scout closed the channel before signaling clean completion.
    ScoutDisconnected,
    /// Sealing / finalization was requested on the build job.
    SealRequested,
    /// The build job was cancelled.
    Cancelled,
    /// The scout exceeded its stuck timeout while executing a candidate.
    ScoutStuck,
    /// The follower observed a divergence from the scout's accepted stream.
    Diverged(LookaheadFollowerDivergence),
}

impl LookaheadFollowerStop {
    /// Returns a stable lowercase label for logs and metrics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ScoutFinished => "scout_finished",
            Self::ScoutDisconnected => "scout_disconnected",
            Self::SealRequested => "seal",
            Self::Cancelled => "cancelled",
            Self::ScoutStuck => "stuck",
            Self::Diverged(cause) => cause.as_str(),
        }
    }
}

/// Summary statistics recorded by [`LookaheadFollower`] over one payload build.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LookaheadFollowerStats {
    /// Number of accepted transactions yielded to the build loop.
    pub yielded: u64,
    /// Number of yielded transactions committed by the build loop.
    pub committed: u64,
    /// Total time spent blocked waiting on an empty scout channel.
    pub wait_duration: Duration,
    /// Whether the follower was waiting on an empty channel when sealing was requested.
    pub stalled_at_seal: bool,
    /// Reason iteration terminated, if it has terminated.
    pub stop_reason: Option<LookaheadFollowerStop>,
    /// Cumulative block gas reported by the scout for the last yielded transaction.
    pub last_scout_cumulative_gas: u64,
    /// Cumulative block DA bytes reported by the scout for the last yielded transaction.
    pub last_scout_cumulative_da_bytes: u64,
    /// Cumulative block gas reported by the scout for the last committed transaction.
    pub last_committed_scout_gas: u64,
    /// Cumulative block DA bytes reported by the scout for the last committed transaction.
    pub last_committed_scout_da_bytes: u64,
}

/// Candidate source used by the build thread when consuming accepted transactions from the scout.
///
/// Borrows the job's [`CancelOnDrop`] handle rather than cloning it, because dropping any clone
/// cancels the job.
#[derive(Debug)]
pub struct LookaheadFollower<'a, T>
where
    T: PoolTransaction,
{
    rx: LookaheadReceiver<Arc<ValidPoolTransaction<T>>>,
    progress: Arc<LookaheadProgress>,
    cancel: &'a CancelOnDrop,
    poll_interval: Duration,
    stuck_timeout: Option<Duration>,
    current: Option<AcceptedTx<Arc<ValidPoolTransaction<T>>>>,
    stats: LookaheadFollowerStats,
    considerations: LookaheadConsiderations,
    stopped: bool,
}

impl<'a, T> LookaheadFollower<'a, T>
where
    T: PoolTransaction,
{
    /// Creates a follower reading from `rx` while borrowing the job's `cancel` handle.
    pub fn new(
        rx: LookaheadReceiver<Arc<ValidPoolTransaction<T>>>,
        progress: Arc<LookaheadProgress>,
        cancel: &'a CancelOnDrop,
        stuck_timeout: Option<Duration>,
    ) -> Self {
        Self {
            rx,
            progress,
            cancel,
            poll_interval: DEFAULT_FOLLOWER_POLL_INTERVAL,
            stuck_timeout,
            current: None,
            stats: LookaheadFollowerStats::default(),
            considerations: LookaheadConsiderations::default(),
            stopped: false,
        }
    }

    /// Overrides the slice duration between stop and stuck checks while waiting on an empty queue.
    pub const fn with_poll_interval(mut self, poll_interval: Duration) -> Self {
        self.poll_interval = poll_interval;
        self
    }

    /// Reads the validity consideration indexes assigned by the scout from `considerations`.
    pub fn with_considerations(mut self, considerations: LookaheadConsiderations) -> Self {
        self.considerations = considerations;
        self
    }

    /// Returns the statistics collected so far for this build.
    pub const fn stats(&self) -> &LookaheadFollowerStats {
        &self.stats
    }

    /// Returns `true` once the follower has stopped yielding candidates.
    pub const fn is_stopped(&self) -> bool {
        self.stopped
    }

    /// Compares the follower's cumulative gas from pool candidates only (excluding pre-execution
    /// and sequencer transactions) against the scout's gas for the last committed transaction.
    /// Records [`LookaheadFollowerDivergence::GasMismatch`] when they differ.
    pub fn check_gas_parity(
        &mut self,
        follower_pool_gas: u64,
    ) -> Option<LookaheadFollowerDivergence> {
        if follower_pool_gas != self.stats.last_committed_scout_gas {
            warn!(
                target: "payload_builder",
                follower_gas = follower_pool_gas,
                scout_gas = self.stats.last_committed_scout_gas,
                committed = self.stats.committed,
                "lookahead follower cumulative gas diverged from scout"
            );
            // Always overwrite an earlier non-divergence stop reason (such as `ScoutFinished`
            // or `SealRequested`) so gas mismatch is never masked.
            self.stopped = true;
            self.stats.stop_reason =
                Some(LookaheadFollowerStop::Diverged(LookaheadFollowerDivergence::GasMismatch));
            return Some(LookaheadFollowerDivergence::GasMismatch);
        }
        None
    }

    /// Returns `true` when fewer transactions were committed than the scout accepted.
    pub const fn is_strict_prefix(&self, scout_accepted_count: u64) -> bool {
        self.stats.committed < scout_accepted_count
    }

    /// Marks the follower stopped with the first observed reason.
    const fn stop_with(&mut self, reason: LookaheadFollowerStop) {
        self.stopped = true;
        if self.stats.stop_reason.is_none() {
            self.stats.stop_reason = Some(reason);
        }
    }

    fn record_received(
        &mut self,
        item: AcceptedTx<Arc<ValidPoolTransaction<T>>>,
    ) -> Arc<ValidPoolTransaction<T>> {
        let tx = Arc::clone(&item.tx);
        self.stats.yielded += 1;
        self.stats.last_scout_cumulative_gas = item.cumulative_gas_used;
        self.stats.last_scout_cumulative_da_bytes = item.cumulative_da_bytes;
        self.current = Some(item);
        tx
    }

    fn check_cancel_or_stuck(&mut self, waiting: bool) -> bool {
        if self.cancel.is_cancelled() {
            self.stop_with(LookaheadFollowerStop::Cancelled);
            return true;
        }
        if self.cancel.is_finalization_requested() {
            if waiting {
                self.stats.stalled_at_seal = true;
            }
            self.stop_with(LookaheadFollowerStop::SealRequested);
            return true;
        }
        if let Some(timeout) = self.stuck_timeout
            && let Some(stuck) = self.progress.stuck_tx(timeout)
        {
            warn!(
                target: "payload_builder",
                tx_hash = %stuck.tx_hash,
                timeout_ms = timeout.as_millis() as u64,
                "lookahead scout exceeded stuck timeout"
            );
            self.stop_with(LookaheadFollowerStop::ScoutStuck);
            return true;
        }
        false
    }
}

impl<T> PayloadTransactions for LookaheadFollower<'_, T>
where
    T: PoolTransaction,
{
    type Transaction = Arc<ValidPoolTransaction<T>>;

    fn next(&mut self, _ctx: ()) -> Option<Self::Transaction> {
        if self.stopped {
            return None;
        }
        if self.cancel.is_cancelled() {
            self.stop_with(LookaheadFollowerStop::Cancelled);
            return None;
        }
        if self.cancel.is_finalization_requested() {
            self.stop_with(LookaheadFollowerStop::SealRequested);
            return None;
        }

        // Drain already-accepted items before checking whether the scout is stuck on a later tx.
        match self.rx.try_recv() {
            Ok(item) => return Some(self.record_received(item)),
            Err(TryRecvError::Disconnected) => {
                let reason = if self.progress.is_finished() {
                    LookaheadFollowerStop::ScoutFinished
                } else {
                    LookaheadFollowerStop::ScoutDisconnected
                };
                self.stop_with(reason);
                return None;
            }
            Err(TryRecvError::Empty) => {}
        }

        if self.check_cancel_or_stuck(false) {
            return None;
        }

        let wait_start = Instant::now();
        loop {
            match self.rx.recv_timeout(self.poll_interval) {
                Ok(item) => {
                    self.stats.wait_duration += wait_start.elapsed();
                    return Some(self.record_received(item));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.stats.wait_duration += wait_start.elapsed();
                    let reason = if self.progress.is_finished() {
                        LookaheadFollowerStop::ScoutFinished
                    } else {
                        LookaheadFollowerStop::ScoutDisconnected
                    };
                    self.stop_with(reason);
                    return None;
                }
                Err(RecvTimeoutError::Timeout) => {
                    if self.check_cancel_or_stuck(true) {
                        self.stats.wait_duration += wait_start.elapsed();
                        return None;
                    }
                }
            }
        }
    }

    fn mark_invalid(&mut self, sender: Address, nonce: u64) {
        self.current = None;
        warn!(
            target: "payload_builder",
            sender = %sender,
            nonce,
            "lookahead follower marked accepted transaction invalid"
        );
        self.stop_with(LookaheadFollowerStop::Diverged(LookaheadFollowerDivergence::Invalid));
    }
}

impl<T> ParkablePayloadTransactions for LookaheadFollower<'_, T>
where
    T: PoolTransaction,
{
    type Pooled = T;

    fn park_current(&mut self) {
        let tx_hash = self.current.take().map(|item| *item.tx.hash());
        warn!(
            target: "payload_builder",
            ?tx_hash,
            "lookahead follower parked accepted transaction"
        );
        self.stop_with(LookaheadFollowerStop::Diverged(LookaheadFollowerDivergence::Parked));
    }

    fn mark_current_committed(&mut self) {
        if let Some(item) = self.current.take() {
            self.stats.committed += 1;
            self.stats.last_committed_scout_gas = item.cumulative_gas_used;
            self.stats.last_committed_scout_da_bytes = item.cumulative_da_bytes;
        }
    }

    fn mark_current_skipped(&mut self) {
        if let Some(item) = self.current.take() {
            trace!(
                target: "payload_builder",
                tx_hash = %item.tx.hash(),
                "lookahead follower skipped accepted transaction without committing"
            );
            self.stop_with(LookaheadFollowerStop::Diverged(LookaheadFollowerDivergence::Skipped));
        }
    }

    fn promote(&mut self, _transaction_hash: TxHash) -> bool {
        false
    }

    fn discard_parked(&mut self, transaction_hash: TxHash) -> bool {
        trace!(
            target: "payload_builder",
            tx_hash = %transaction_hash,
            "lookahead follower skipped accepted transaction"
        );
        self.stop_with(LookaheadFollowerStop::Diverged(LookaheadFollowerDivergence::Skipped));
        false
    }

    fn consideration_index(&self) -> Option<u64> {
        self.current.as_ref().and_then(|item| self.considerations.get(item.tx.hash()))
    }

    fn check_committed_gas(&mut self, cumulative_gas: u64) {
        self.check_gas_parity(cumulative_gas);
    }
}

impl<T> PayloadTransactions for &mut LookaheadFollower<'_, T>
where
    T: PoolTransaction,
{
    type Transaction = Arc<ValidPoolTransaction<T>>;

    fn next(&mut self, ctx: ()) -> Option<Self::Transaction> {
        (**self).next(ctx)
    }

    fn mark_invalid(&mut self, sender: Address, nonce: u64) {
        (**self).mark_invalid(sender, nonce);
    }
}

impl<T> ParkablePayloadTransactions for &mut LookaheadFollower<'_, T>
where
    T: PoolTransaction,
{
    type Pooled = T;

    fn park_current(&mut self) {
        (**self).park_current();
    }

    fn mark_current_committed(&mut self) {
        (**self).mark_current_committed();
    }

    fn mark_current_skipped(&mut self) {
        (**self).mark_current_skipped();
    }

    fn promote(&mut self, transaction_hash: TxHash) -> bool {
        (**self).promote(transaction_hash)
    }

    fn discard_parked(&mut self, transaction_hash: TxHash) -> bool {
        (**self).discard_parked(transaction_hash)
    }

    fn wake_by_state(&mut self, state: TxStateChanges<'_>) -> bool {
        (**self).wake_by_state(state)
    }

    fn set_validity_clock(&mut self, clock: ValidityClock) {
        (**self).set_validity_clock(clock);
    }

    fn set_consideration_index(&mut self, index: u64) {
        (**self).set_consideration_index(index);
    }

    fn consideration_index(&self) -> Option<u64> {
        (**self).consideration_index()
    }

    fn check_committed_gas(&mut self, cumulative_gas: u64) {
        (**self).check_committed_gas(cumulative_gas);
    }
}

#[cfg(test)]
mod tests {
    use alloy_consensus::{SignableTransaction, TxEip1559, transaction::SignerRecoverable};
    use alloy_eips::Encodable2718;
    use alloy_primitives::{Signature, TxKind, U256};
    use base_common_consensus::BaseTxEnvelope;
    use base_execution_lookahead::{LookaheadChannel, LookaheadStopHandle};
    use base_execution_txpool::BasePooledTransaction;
    use reth_transaction_pool::{TransactionOrigin, identifier::TransactionId};

    use super::*;

    fn candidate(nonce: u64) -> Arc<ValidPoolTransaction<BasePooledTransaction>> {
        let envelope = BaseTxEnvelope::Eip1559(
            TxEip1559 {
                chain_id: 8_453,
                nonce,
                gas_limit: 21_000,
                max_fee_per_gas: 2_000_000_000,
                max_priority_fee_per_gas: 1,
                to: TxKind::Call(Address::repeat_byte(0x31)),
                value: U256::ZERO,
                ..Default::default()
            }
            .into_signed(Signature::test_signature()),
        );
        let encoded_len = envelope.encode_2718_len();
        let transaction = BasePooledTransaction::new(
            envelope.try_into_recovered().expect("test signature must recover"),
            encoded_len,
        );
        Arc::new(ValidPoolTransaction {
            transaction_id: TransactionId::new(0.into(), nonce),
            transaction,
            propagate: true,
            timestamp: Instant::now(),
            origin: TransactionOrigin::External,
            authority_ids: None,
        })
    }

    fn accepted(
        position: u64,
        gas_used: u64,
    ) -> AcceptedTx<Arc<ValidPoolTransaction<BasePooledTransaction>>> {
        AcceptedTx {
            tx: candidate(position),
            position,
            cumulative_gas_used: gas_used,
            cumulative_da_bytes: (position + 1) * 100,
        }
    }

    #[test]
    fn yields_accepted_transactions_in_order_and_checks_gas_parity() {
        let (feed, rx) = LookaheadChannel::bounded(4);
        let progress = Arc::new(LookaheadProgress::new());
        let cancel = CancelOnDrop::default();

        let (_stop, stop_token) = LookaheadStopHandle::new();
        feed.send_accepted_with_stop(accepted(0, 21_000), &stop_token).expect("send 0");
        feed.send_accepted_with_stop(accepted(1, 42_000), &stop_token).expect("send 1");
        progress.mark_finished();
        drop(feed);

        let mut follower = LookaheadFollower::new(rx, progress, &cancel, None);
        let first = follower.next(()).expect("first tx");
        assert_eq!(first.nonce(), 0);
        follower.mark_current_committed();

        let second = follower.next(()).expect("second tx");
        assert_eq!(second.nonce(), 1);
        follower.mark_current_committed();

        assert!(follower.next(()).is_none());
        assert_eq!(follower.stats().yielded, 2);
        assert_eq!(follower.stats().committed, 2);
        assert_eq!(follower.stats().stop_reason, Some(LookaheadFollowerStop::ScoutFinished));
        assert!(!follower.is_strict_prefix(2));
        assert!(follower.is_strict_prefix(3));
        assert_eq!(follower.check_gas_parity(42_000), None);
        assert_eq!(
            follower.check_gas_parity(41_999),
            Some(LookaheadFollowerDivergence::GasMismatch)
        );
        assert!(!cancel.is_cancelled());
    }

    #[test]
    fn stops_on_seal_request_and_marks_stall_while_waiting() {
        let (_feed, rx) =
            LookaheadChannel::bounded::<Arc<ValidPoolTransaction<BasePooledTransaction>>>(2);
        let progress = Arc::new(LookaheadProgress::new());
        let cancel = CancelOnDrop::default();
        let seal_handle = cancel.clone();

        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            seal_handle.request_finalization();
            seal_handle
        });

        let mut follower = LookaheadFollower::new(rx, progress, &cancel, None)
            .with_poll_interval(Duration::from_millis(1));
        assert!(follower.next(()).is_none());
        let _seal_handle = thread.join().expect("seal thread");

        assert!(follower.is_stopped());
        assert!(follower.stats().stalled_at_seal);
        assert_eq!(follower.stats().stop_reason, Some(LookaheadFollowerStop::SealRequested));
    }

    #[test]
    fn stops_on_cancellation_and_stuck_scout() {
        let (_feed, rx_cancel) =
            LookaheadChannel::bounded::<Arc<ValidPoolTransaction<BasePooledTransaction>>>(2);
        let progress = Arc::new(LookaheadProgress::new());
        let cancel = CancelOnDrop::default();
        let cancel_clone = cancel.clone();
        drop(cancel_clone);

        let mut cancelled_follower =
            LookaheadFollower::new(rx_cancel, Arc::clone(&progress), &cancel, None);
        assert!(cancelled_follower.next(()).is_none());
        assert_eq!(cancelled_follower.stats().stop_reason, Some(LookaheadFollowerStop::Cancelled));

        let (_feed_stuck, rx_stuck) =
            LookaheadChannel::bounded::<Arc<ValidPoolTransaction<BasePooledTransaction>>>(2);
        let live_cancel = CancelOnDrop::default();
        progress.begin(TxHash::repeat_byte(0xaa), 0);
        std::thread::sleep(Duration::from_millis(5));

        let mut stuck_follower = LookaheadFollower::new(
            rx_stuck,
            progress,
            &live_cancel,
            Some(Duration::from_millis(2)),
        )
        .with_poll_interval(Duration::from_millis(1));
        assert!(stuck_follower.next(()).is_none());
        assert_eq!(stuck_follower.stats().stop_reason, Some(LookaheadFollowerStop::ScoutStuck));
        assert!(!live_cancel.is_cancelled());
    }

    #[test]
    fn flags_divergence_on_park_invalid_and_skip() {
        let cases = [
            LookaheadFollowerDivergence::Parked,
            LookaheadFollowerDivergence::Invalid,
            LookaheadFollowerDivergence::Skipped,
        ];
        for expected in cases {
            let (feed, rx) = LookaheadChannel::bounded(2);
            let progress = Arc::new(LookaheadProgress::new());
            let cancel = CancelOnDrop::default();
            let (_stop, stop_token) = LookaheadStopHandle::new();
            feed.send_accepted_with_stop(accepted(0, 21_000), &stop_token).expect("send 0");
            feed.send_accepted_with_stop(accepted(1, 42_000), &stop_token).expect("send 1");

            let mut follower = LookaheadFollower::new(rx, progress, &cancel, None);
            let tx = follower.next(()).expect("first tx");
            match expected {
                LookaheadFollowerDivergence::Parked => follower.park_current(),
                LookaheadFollowerDivergence::Invalid => {
                    follower.mark_invalid(tx.sender(), tx.nonce());
                }
                LookaheadFollowerDivergence::Skipped => {
                    assert!(!follower.discard_parked(*tx.hash()));
                }
                LookaheadFollowerDivergence::GasMismatch => unreachable!(),
            }
            assert!(follower.is_stopped());
            assert_eq!(
                follower.stats().stop_reason,
                Some(LookaheadFollowerStop::Diverged(expected))
            );
            assert!(follower.next(()).is_none());
        }
    }

    #[test]
    fn reports_scout_disconnected_when_feed_drops_without_finishing() {
        let (feed, rx) =
            LookaheadChannel::bounded::<Arc<ValidPoolTransaction<BasePooledTransaction>>>(2);
        let progress = Arc::new(LookaheadProgress::new());
        let cancel = CancelOnDrop::default();
        drop(feed);

        let mut immediate = LookaheadFollower::new(rx, progress, &cancel, None);
        assert!(immediate.next(()).is_none());
        assert_eq!(immediate.stats().stop_reason, Some(LookaheadFollowerStop::ScoutDisconnected));

        let (wait_feed, wait_rx) =
            LookaheadChannel::bounded::<Arc<ValidPoolTransaction<BasePooledTransaction>>>(2);
        let wait_progress = Arc::new(LookaheadProgress::new());
        let wait_cancel = CancelOnDrop::default();
        let dropper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            drop(wait_feed);
        });
        let mut waiting = LookaheadFollower::new(wait_rx, wait_progress, &wait_cancel, None)
            .with_poll_interval(Duration::from_millis(1));
        assert!(waiting.next(()).is_none());
        dropper.join().expect("dropper thread");
        assert_eq!(waiting.stats().stop_reason, Some(LookaheadFollowerStop::ScoutDisconnected));
    }

    #[test]
    fn mark_current_skipped_does_not_count_as_committed_and_diverges() {
        let (feed, rx) = LookaheadChannel::bounded(2);
        let progress = Arc::new(LookaheadProgress::new());
        let cancel = CancelOnDrop::default();
        let (_stop, stop_token) = LookaheadStopHandle::new();
        feed.send_accepted_with_stop(accepted(0, 21_000), &stop_token).expect("send 0");
        progress.mark_finished();
        drop(feed);

        let mut follower = LookaheadFollower::new(rx, progress, &cancel, None);
        let _tx = follower.next(()).expect("first tx");
        follower.mark_current_skipped();

        assert!(follower.is_stopped());
        assert_eq!(follower.stats().committed, 0);
        assert_eq!(follower.stats().last_committed_scout_gas, 0);
        assert_eq!(
            follower.stats().stop_reason,
            Some(LookaheadFollowerStop::Diverged(LookaheadFollowerDivergence::Skipped))
        );
    }

    #[test]
    fn borrowed_follower_mark_current_skipped_diverges_without_committing() {
        let (feed, rx) = LookaheadChannel::bounded(2);
        let progress = Arc::new(LookaheadProgress::new());
        let cancel = CancelOnDrop::default();
        let (_stop, stop_token) = LookaheadStopHandle::new();
        feed.send_accepted_with_stop(accepted(0, 21_000), &stop_token).expect("send 0");
        feed.send_accepted_with_stop(accepted(1, 42_000), &stop_token).expect("send 1");
        progress.mark_finished();
        drop(feed);

        let mut follower = LookaheadFollower::new(rx, progress, &cancel, None);
        let mut borrowed = &mut follower;
        let _tx = PayloadTransactions::next(&mut borrowed, ()).expect("first tx");
        ParkablePayloadTransactions::mark_current_skipped(&mut borrowed);
        assert!(PayloadTransactions::next(&mut borrowed, ()).is_none(), "must not take the suffix");

        assert!(follower.is_stopped());
        assert_eq!(follower.stats().committed, 0);
        assert_eq!(follower.stats().last_committed_scout_gas, 0);
        assert_eq!(
            follower.stats().stop_reason,
            Some(LookaheadFollowerStop::Diverged(LookaheadFollowerDivergence::Skipped))
        );
    }

    #[test]
    fn gas_mismatch_overrides_earlier_stop_reason() {
        let (feed, rx) = LookaheadChannel::bounded(2);
        let progress = Arc::new(LookaheadProgress::new());
        let cancel = CancelOnDrop::default();
        let (_stop, stop_token) = LookaheadStopHandle::new();
        feed.send_accepted_with_stop(accepted(0, 21_000), &stop_token).expect("send 0");
        progress.mark_finished();
        drop(feed);

        let mut follower = LookaheadFollower::new(rx, progress, &cancel, None);
        let _tx = follower.next(()).expect("first tx");
        follower.mark_current_committed();
        assert!(follower.next(()).is_none());
        assert_eq!(follower.stats().stop_reason, Some(LookaheadFollowerStop::ScoutFinished));

        assert_eq!(
            follower.check_gas_parity(20_000),
            Some(LookaheadFollowerDivergence::GasMismatch)
        );
        assert_eq!(
            follower.stats().stop_reason,
            Some(LookaheadFollowerStop::Diverged(LookaheadFollowerDivergence::GasMismatch))
        );
    }
}
