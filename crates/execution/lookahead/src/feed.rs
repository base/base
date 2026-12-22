//! Bounded channel connecting the lookahead scout and follower.

use std::time::Duration;

use crossbeam_channel::{Receiver, RecvTimeoutError, SendTimeoutError, Sender, TryRecvError};

use crate::LookaheadStopToken;

/// Interval between cooperative stop checks while waiting for bounded queue capacity.
const SEND_POLL_INTERVAL: Duration = Duration::from_millis(1);

/// Accepted candidate transaction sent from the scout to the follower.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedTx<T> {
    /// Transaction payload to execute on the build thread.
    pub tx: T,
    /// Zero-based position among accepted pool transactions.
    pub position: u64,
    /// Cumulative block gas used after this transaction on the scout.
    pub cumulative_gas_used: u64,
    /// Cumulative block DA bytes after this transaction on the scout.
    pub cumulative_da_bytes: u64,
}

/// Error returned when the scout cannot deliver an accepted transaction to the follower.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FeedSendError {
    /// The follower dropped its receiver before the transaction could be delivered.
    #[error("lookahead feed receiver disconnected")]
    Disconnected,
    /// The follower signaled stop while waiting for queue capacity.
    #[error("lookahead stop signaled while sending")]
    Stopped,
}

/// Sender half of the bounded lookahead feed held by the scout.
#[derive(Debug, Clone)]
pub struct LookaheadFeed<T> {
    tx: Sender<AcceptedTx<T>>,
}

impl<T> LookaheadFeed<T> {
    /// Sends an accepted transaction to the follower, failing if the receiver was dropped.
    ///
    /// Blocks indefinitely if the bounded queue is full; worker threads should use
    /// [`Self::send_accepted_with_stop`] instead.
    pub fn send_accepted(&self, item: AcceptedTx<T>) -> Result<(), AcceptedTx<T>> {
        self.tx.send(item).map_err(|err| err.0)
    }

    /// Sends an accepted transaction while checking `stop` if the bounded queue is full.
    pub fn send_accepted_with_stop(
        &self,
        mut item: AcceptedTx<T>,
        stop: &LookaheadStopToken,
    ) -> Result<(), FeedSendError> {
        loop {
            if stop.is_stopped() {
                return Err(FeedSendError::Stopped);
            }
            match self.tx.send_timeout(item, SEND_POLL_INTERVAL) {
                Ok(()) => return Ok(()),
                Err(SendTimeoutError::Timeout(returned)) => {
                    item = returned;
                }
                Err(SendTimeoutError::Disconnected(_)) => return Err(FeedSendError::Disconnected),
            }
        }
    }
}

/// Receiver half of the bounded lookahead feed held by the follower.
#[derive(Debug)]
pub struct LookaheadReceiver<T> {
    rx: Receiver<AcceptedTx<T>>,
}

impl<T> LookaheadReceiver<T> {
    /// Receives the next accepted transaction, waiting at most `timeout`.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<AcceptedTx<T>, RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }

    /// Attempts to receive the next accepted transaction without blocking.
    pub fn try_recv(&self) -> Result<AcceptedTx<T>, TryRecvError> {
        self.rx.try_recv()
    }

    /// Returns `true` if the channel currently holds no items.
    pub fn is_empty(&self) -> bool {
        self.rx.is_empty()
    }

    /// Returns the number of queued accepted transactions.
    pub fn len(&self) -> usize {
        self.rx.len()
    }
}

/// Constructor namespace for bounded lookahead channels.
#[derive(Debug, Default, Clone, Copy)]
pub struct LookaheadChannel;

impl LookaheadChannel {
    /// Creates a bounded `(feed, receiver)` pair with at least capacity `1`.
    pub fn bounded<T>(capacity: usize) -> (LookaheadFeed<T>, LookaheadReceiver<T>) {
        let (tx, rx) = crossbeam_channel::bounded(capacity.max(1));
        (LookaheadFeed { tx }, LookaheadReceiver { rx })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LookaheadStopHandle;

    fn sample(position: u64) -> AcceptedTx<u64> {
        AcceptedTx {
            tx: position,
            position,
            cumulative_gas_used: (position + 1) * 21_000,
            cumulative_da_bytes: (position + 1) * 100,
        }
    }

    #[test]
    fn preserves_fifo_order_and_clamps_zero_capacity() {
        let (feed, rx) = LookaheadChannel::bounded(0);
        feed.send_accepted(sample(0)).expect("send 0");
        assert_eq!(rx.len(), 1);
        assert!(!rx.is_empty());

        let received = rx.recv_timeout(Duration::from_millis(50)).expect("recv 0");
        assert_eq!(received, sample(0));
        assert!(rx.is_empty());
    }

    #[test]
    fn send_with_stop_aborts_when_queue_full() {
        let (feed, _rx) = LookaheadChannel::bounded(1);
        let (stop_handle, stop_token) = LookaheadStopHandle::new();

        feed.send_accepted(sample(0)).expect("fill queue");
        stop_handle.stop();

        assert_eq!(
            feed.send_accepted_with_stop(sample(1), &stop_token),
            Err(FeedSendError::Stopped)
        );
    }

    #[test]
    fn returns_disconnected_when_receiver_dropped() {
        let (feed, rx) = LookaheadChannel::bounded::<u64>(2);
        let (_stop_handle, stop_token) = LookaheadStopHandle::new();
        drop(rx);

        assert_eq!(
            feed.send_accepted_with_stop(sample(0), &stop_token),
            Err(FeedSendError::Disconnected)
        );
    }
}
