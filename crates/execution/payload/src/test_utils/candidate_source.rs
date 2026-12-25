//! Candidate source that records every callback it receives.
//!
//! Hand-rolled because `PayloadTransactions` is defined in another crate, so `mockall::automock`
//! cannot generate one double that implements it together with `ParkablePayloadTransactions`.

use std::{collections::VecDeque, sync::Arc};

use alloy_primitives::{Address, TxHash};
use base_execution_txpool::{BasePooledTransaction, ValidityClock};
use evm2::evm::TxStateChanges;
use reth_payload_util::PayloadTransactions;
use reth_transaction_pool::ValidPoolTransaction;

use crate::ParkablePayloadTransactions;

/// Yields queued transactions in order and records the callbacks made on it.
#[derive(Debug, Default)]
pub struct RecordingCandidateSource {
    /// Transactions not yet yielded.
    pub queued: VecDeque<Arc<ValidPoolTransaction<BasePooledTransaction>>>,
    /// Number of `park_current` calls.
    pub parked: usize,
    /// Number of `mark_current_committed` calls.
    pub committed: usize,
    /// Number of `mark_current_skipped` calls.
    pub skipped: usize,
    /// Sender and nonce of each `mark_invalid` call.
    pub invalid: Vec<(Address, u64)>,
    /// Hashes passed to `promote`.
    pub promoted: Vec<TxHash>,
    /// Hashes passed to `discard_parked`.
    pub discarded: Vec<TxHash>,
    /// Whether `wake_by_state` was called.
    pub woken: bool,
    /// Whether `set_validity_clock` was called.
    pub validity_clock_set: bool,
}

impl RecordingCandidateSource {
    /// Creates a source that yields `txs` in order.
    pub fn new(txs: Vec<Arc<ValidPoolTransaction<BasePooledTransaction>>>) -> Self {
        Self { queued: txs.into(), ..Default::default() }
    }
}

impl PayloadTransactions for RecordingCandidateSource {
    type Transaction = Arc<ValidPoolTransaction<BasePooledTransaction>>;

    fn next(&mut self, _ctx: ()) -> Option<Self::Transaction> {
        self.queued.pop_front()
    }

    fn mark_invalid(&mut self, sender: Address, nonce: u64) {
        self.invalid.push((sender, nonce));
    }
}

impl ParkablePayloadTransactions for RecordingCandidateSource {
    type Pooled = BasePooledTransaction;

    fn park_current(&mut self) {
        self.parked += 1;
    }

    fn mark_current_committed(&mut self) {
        self.committed += 1;
    }

    fn mark_current_skipped(&mut self) {
        self.skipped += 1;
    }

    fn promote(&mut self, transaction_hash: TxHash) -> bool {
        self.promoted.push(transaction_hash);
        true
    }

    fn discard_parked(&mut self, transaction_hash: TxHash) -> bool {
        self.discarded.push(transaction_hash);
        true
    }

    fn wake_by_state(&mut self, _state: TxStateChanges<'_>) -> bool {
        self.woken = true;
        true
    }

    fn set_validity_clock(&mut self, _clock: ValidityClock) {
        self.validity_clock_set = true;
    }
}
