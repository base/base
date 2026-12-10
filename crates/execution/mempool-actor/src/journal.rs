//! The pool's transaction events, for the transaction journal.

use std::time::{SystemTime, UNIX_EPOCH};

use alloy_primitives::TxHash;
use base_mempool::{Effects, Removal, Status};
use base_mempool_check::PooledTx;
use base_observability_events::{
    GlobalTransactionEventWriter, TransactionEventBuilder, TransactionEventProducer,
    TransactionEventType, TransactionEventWriter,
};

/// The pool's transaction events: one per transaction a pool input files, moves or removes.
///
/// They go to the process's transaction journal, if it has one. A sequencer's journal is open
/// only while it leads, so of the copies only the leader's pool writes them. The journal's queue
/// is bounded: under pressure it drops events and counts them, and the pool never waits.
#[derive(Debug, Clone, Copy)]
pub struct PoolEvents;

impl PoolEvents {
    /// Journals what one pool input did. `arrived` says the transaction it added is new rather
    /// than back from a check again; a new one is journaled pending or queued, as it was filed.
    pub fn record(fx: &Effects<PooledTx>, arrived: bool) {
        let Some(writer) = GlobalTransactionEventWriter::get() else {
            return;
        };
        let new = fx.added.as_ref().filter(|_| arrived).map(|tx| tx.hash());
        if let Some(hash) = new {
            let event = if fx.moved.contains(&(hash, Status::Ready)) {
                TransactionEventType::Pending
            } else {
                TransactionEventType::Queued
            };
            Self::emit(writer, hash, event, None);
        }
        for (hash, status) in &fx.moved {
            if Some(*hash) == new {
                continue;
            }
            let event = match status {
                Status::Ready => TransactionEventType::QueuedToPending,
                Status::Parked => TransactionEventType::PendingToQueued,
            };
            Self::emit(writer, *hash, event, None);
        }
        for removed in &fx.removed {
            let reason = match removed.reason {
                // The builder journals what it includes, and a resync files the transaction again.
                Removal::Included | Removal::Resync => continue,
                Removal::Replaced => {
                    Self::emit(writer, removed.hash, TransactionEventType::Replaced, None);
                    continue;
                }
                Removal::SlotConsumed => "slot_consumed",
                Removal::Expired => "expired",
                Removal::Evicted => "evicted",
                Removal::Refused => "refused",
            };
            Self::emit(writer, removed.hash, TransactionEventType::Dropped, Some(reason));
        }
    }

    /// Journals a transaction that left the pool to be checked again and does not come back,
    /// for `reason`: its check refused it, the state the check needed was unavailable, or the
    /// head kept moving while it was checked. The pool already removed it, as a resync, which
    /// is not journaled.
    pub fn dropped(hash: TxHash, reason: &'static str) {
        if let Some(writer) = GlobalTransactionEventWriter::get() {
            Self::emit(writer, hash, TransactionEventType::Dropped, Some(reason));
        }
    }

    fn emit(
        writer: &TransactionEventWriter,
        hash: TxHash,
        event_type: TransactionEventType,
        reason: Option<&'static str>,
    ) {
        // A transaction can take the same transition twice; the time keeps their IDs apart.
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| u64::try_from(since.as_nanos()).unwrap_or(u64::MAX));
        let mut event =
            TransactionEventBuilder::new(TransactionEventProducer::BaseRethNode, event_type)
                .tx_hash(hash)
                .id_part("event_time", nanos);
        if let Some(reason) = reason {
            event = event.data_field("reason", reason.into());
        }
        let _ = event.emit_to(writer);
    }
}
