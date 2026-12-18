//! The pool's transaction events, for the transaction journal.

use alloy_primitives::TxHash;
use base_mempool::{Effects, Removal, Status};
use base_mempool_check::PooledTx;
use base_observability_events::{
    GlobalTransactionEventWriter, TransactionEventBuilder, TransactionEventProducer,
    TransactionEventType, TransactionEventWriter,
};
use chrono::Utc;

/// The pool's transaction events: one per transaction a pool input files, moves or removes.
///
/// They go to the process's transaction journal, if it has one. A sequencer's journal is open
/// only while it leads, so of the replicas only the leader's pool writes them. The journal's queue
/// is bounded: under pressure it drops events and counts them, and the pool never waits.
#[derive(Debug, Clone, Copy)]
pub struct PoolJournal;

impl PoolJournal {
    /// Journals what one pool input did. `arrived` says the transaction it added is new rather
    /// than back from a recheck. A new one is journaled pending or queued, as it was filed. One
    /// back from a recheck gets no new entry event, even when a reorg revives it after a block
    /// had dropped it.
    pub fn record(fx: &Effects<PooledTx>, arrived: bool) {
        let Some(writer) = GlobalTransactionEventWriter::get() else {
            return;
        };
        let added = fx.added.as_ref().map(|tx| tx.hash());
        if let Some(hash) = added.filter(|_| arrived) {
            let event = if fx.moved.contains(&(hash, Status::Ready)) {
                TransactionEventType::Pending
            } else {
                TransactionEventType::Queued
            };
            Self::emit(writer, hash, event, None);
        }
        for (hash, status) in &fx.moved {
            // A transaction back from a recheck is not journaled moving, even when it really
            // went from Queued to Pending, so the journal does not show that change.
            if Some(*hash) == added {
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
                // The builder journals what it includes, and a recheck or a resync files the
                // transaction again.
                Removal::Included | Removal::Recheck | Removal::Resync => continue,
                Removal::Replaced => {
                    Self::emit(writer, removed.hash, TransactionEventType::Replaced, None);
                    continue;
                }
                Removal::ReplaySlotConsumed => "slot_consumed",
                Removal::Expired => "expired",
                Removal::Evicted => "evicted",
                Removal::Rejected => "refused",
                Removal::Discarded => "discarded",
            };
            Self::emit(writer, removed.hash, TransactionEventType::Dropped, Some(reason));
        }
    }

    /// Journals a transaction that left the pool to be rechecked and does not come back,
    /// for `reason`: its check refused it, the state the check needed was unavailable, or the
    /// head kept moving while it was checked. The pool already removed it for a recheck or a
    /// resync, which is not journaled.
    pub fn dropped(hash: TxHash, reason: &'static str) {
        if let Some(writer) = GlobalTransactionEventWriter::get() {
            Self::emit(writer, hash, TransactionEventType::Dropped, Some(reason));
        }
    }

    /// Enqueues one event. The actor reads the clock; the writer thread builds the event (its
    /// ID hashes every part), so the actor pays only the enqueue.
    fn emit(
        writer: &TransactionEventWriter,
        hash: TxHash,
        event_type: TransactionEventType,
        reason: Option<&'static str>,
    ) {
        let now = Utc::now();
        // A transaction can take the same transition twice; the time keeps their IDs apart.
        let nanos = now.timestamp_nanos_opt().unwrap_or_default();
        let _ = writer.try_write_with(move |network| {
            let mut event =
                TransactionEventBuilder::new(TransactionEventProducer::BaseRethNode, event_type)
                    .tx_hash(hash)
                    .id_part("event_time", nanos)
                    .event_time(now);
            if let Some(reason) = reason {
                event = event.data_field("reason", reason.into());
            }
            event.build_with_network(network)
        });
    }
}
