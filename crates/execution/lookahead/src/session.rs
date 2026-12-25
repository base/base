//! Per-build progress tracking, cooperative stop signaling, and summary types.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use alloy_primitives::{Address, TxHash};

use crate::LookaheadDropReason;

/// Candidate transaction currently executing on the lookahead scout thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InFlightTx {
    /// Hash of the candidate transaction.
    pub tx_hash: TxHash,
    /// Monotonic instant when execution started.
    pub started_at: Instant,
    /// Number of candidates the scout had accepted when execution started.
    pub accepted_before: u64,
}

/// Shared progress slot written by the scout and read by the follower to detect stuck execution.
#[derive(Debug, Default)]
pub struct LookaheadProgress {
    in_flight: Mutex<Option<InFlightTx>>,
    finished: AtomicBool,
}

impl LookaheadProgress {
    /// Creates an empty progress slot.
    pub const fn new() -> Self {
        Self { in_flight: Mutex::new(None), finished: AtomicBool::new(false) }
    }

    /// Records the start of candidate execution on top of `accepted_before` accepted candidates.
    pub fn begin(&self, tx_hash: TxHash, accepted_before: u64) {
        let mut guard = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(InFlightTx { tx_hash, started_at: Instant::now(), accepted_before });
    }

    /// Clears the in-flight candidate marker.
    pub fn clear(&self) {
        let mut guard = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }

    /// Returns the currently executing candidate, if any.
    pub fn current(&self) -> Option<InFlightTx> {
        *self.in_flight.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Returns the in-flight candidate if it has been running for at least `timeout`.
    pub fn stuck_tx(&self, timeout: Duration) -> Option<InFlightTx> {
        self.current().filter(|current| current.started_at.elapsed() >= timeout)
    }

    /// Marks that the scout finished candidate selection cleanly before closing the feed.
    pub fn mark_finished(&self) {
        self.finished.store(true, Ordering::Release);
    }

    /// Returns `true` if the scout signaled clean completion before closing the feed.
    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }
}

/// RAII guard that clears [`LookaheadProgress`] when dropped.
#[derive(Debug)]
pub struct LookaheadProgressGuard<'a> {
    progress: &'a LookaheadProgress,
}

impl<'a> LookaheadProgressGuard<'a> {
    /// Marks `tx_hash` as in flight and returns a guard that clears it on drop.
    pub fn begin(progress: &'a LookaheadProgress, tx_hash: TxHash, accepted_before: u64) -> Self {
        progress.begin(tx_hash, accepted_before);
        Self { progress }
    }
}

impl Drop for LookaheadProgressGuard<'_> {
    fn drop(&mut self) {
        self.progress.clear();
    }
}

/// Cooperative stop handle owned by the follower.
///
/// Dropping this handle automatically signals the scout to stop so unwinds cannot strand a worker.
#[derive(Debug)]
pub struct LookaheadStopHandle {
    flag: Arc<AtomicBool>,
}

impl LookaheadStopHandle {
    /// Creates a linked `(handle, token)` pair.
    pub fn new() -> (Self, LookaheadStopToken) {
        let flag = Arc::new(AtomicBool::new(false));
        (Self { flag: Arc::clone(&flag) }, LookaheadStopToken { flag })
    }

    /// Signals the scout to stop after its current step or candidate.
    pub fn stop(&self) {
        self.flag.store(true, Ordering::Release);
    }

    /// Returns `true` if stop has been signaled.
    pub fn is_stopped(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }
}

impl Drop for LookaheadStopHandle {
    fn drop(&mut self) {
        self.flag.store(true, Ordering::Release);
    }
}

/// Read-only stop token cloned to the scout thread and worker inspector.
#[derive(Debug, Clone)]
pub struct LookaheadStopToken {
    flag: Arc<AtomicBool>,
}

impl LookaheadStopToken {
    /// Returns `true` if the follower has signaled stop.
    pub fn is_stopped(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }

    /// Returns the underlying atomic flag for wiring into [`crate::DeadlineInspector`].
    pub fn as_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.flag)
    }
}

/// Metadata recorded when a candidate transaction is dropped by the scout or follower.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LookaheadDrop {
    /// Transaction hash.
    pub tx_hash: TxHash,
    /// Transaction sender address.
    pub sender: Address,
    /// Transaction nonce.
    pub nonce: u64,
    /// Reason the candidate was dropped.
    pub reason: LookaheadDropReason,
    /// Wall-clock duration spent inside EVM execution before dropping.
    pub evm_duration: Duration,
    /// Number of candidates the scout had accepted when this one executed.
    pub accepted_before: u64,
}

/// Per-build summary returned by the scout after it finishes executing candidates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LookaheadBuildSummary {
    /// Total number of accepted candidate transactions forwarded to the follower.
    pub accepted_count: u64,
    /// Candidate transactions dropped by policy during this build.
    pub drops: Vec<LookaheadDrop>,
    /// Candidate transactions that exceeded policy limits in observe mode.
    pub would_drops: u64,
    /// Total wall-clock time spent running the scout loop.
    pub scout_duration: Duration,
    /// Whether the scout stopped early because it reached the per-build drop cap.
    pub stopped_by_drop_cap: bool,
    /// Whether the scout stopped early because the stop token was signaled.
    pub stopped_by_signal: bool,
    /// Cumulative gas used across accepted candidate transactions.
    pub cumulative_gas_used: u64,
    /// Cumulative DA bytes across accepted candidate transactions.
    pub cumulative_da_bytes: u64,
}

/// Shared state connecting one scout run with its follower.
#[derive(Debug)]
pub struct LookaheadSession {
    /// In-flight progress tracker updated by the scout and polled by the follower.
    pub progress: Arc<LookaheadProgress>,
    /// Stop handle owned by the follower.
    pub stop_handle: LookaheadStopHandle,
    /// Stop token passed to the scout and its inspector.
    pub stop_token: LookaheadStopToken,
}

impl LookaheadSession {
    /// Creates a fresh session with empty progress and an active stop pair.
    pub fn new() -> Self {
        let (stop_handle, stop_token) = LookaheadStopHandle::new();
        Self { progress: Arc::new(LookaheadProgress::new()), stop_handle, stop_token }
    }
}

impl Default for LookaheadSession {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_guard_clears_on_drop_and_detects_stuck() {
        let progress = LookaheadProgress::new();
        assert_eq!(progress.current(), None);
        assert_eq!(progress.stuck_tx(Duration::ZERO), None);

        let tx_hash = TxHash::repeat_byte(0xab);
        {
            let _guard = LookaheadProgressGuard::begin(&progress, tx_hash, 3);
            let current = progress.current().expect("in-flight tx recorded");
            assert_eq!(current.tx_hash, tx_hash);
            assert_eq!(current.accepted_before, 3);
            assert_eq!(progress.stuck_tx(Duration::ZERO), Some(current));
            assert_eq!(progress.stuck_tx(Duration::from_secs(60)), None);
        }

        assert_eq!(progress.current(), None);
        assert_eq!(progress.stuck_tx(Duration::ZERO), None);
    }

    #[test]
    fn dropping_stop_handle_signals_stop_token() {
        let (handle, token) = LookaheadStopHandle::new();
        assert!(!handle.is_stopped());
        assert!(!token.is_stopped());

        drop(handle);
        assert!(token.is_stopped());
        assert!(token.as_flag().load(Ordering::Relaxed));
    }

    #[test]
    fn explicit_stop_signals_token() {
        let session = LookaheadSession::new();
        assert!(!session.stop_token.is_stopped());
        session.stop_handle.stop();
        assert!(session.stop_handle.is_stopped());
        assert!(session.stop_token.is_stopped());
    }

    #[test]
    fn progress_tracks_clean_completion_flag() {
        let progress = LookaheadProgress::new();
        assert!(!progress.is_finished());
        progress.mark_finished();
        assert!(progress.is_finished());
    }
}
