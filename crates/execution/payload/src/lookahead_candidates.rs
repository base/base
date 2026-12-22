//! Scout-side adapter over a [`ParkablePayloadTransactions`] candidate source.

use std::sync::Arc;

use alloy_primitives::{Address, TxHash};
use base_execution_txpool::ValidityClock;
use reth_payload_util::PayloadTransactions;
use reth_transaction_pool::ValidPoolTransaction;
use revm::state::EvmState;

use crate::ParkablePayloadTransactions;

/// Wraps a [`ParkablePayloadTransactions`] source on the scout thread and retains a shared handle
/// to the current candidate so accepted transactions can be forwarded to the follower.
///
/// The only per-candidate overhead added on `next` is one `Arc::clone` reference-count increment.
#[derive(Debug)]
pub struct LookaheadCandidates<I>
where
    I: ParkablePayloadTransactions,
{
    inner: I,
    current: Option<Arc<ValidPoolTransaction<I::Pooled>>>,
}

impl<I> LookaheadCandidates<I>
where
    I: ParkablePayloadTransactions,
{
    /// Creates a new adapter wrapping `inner`.
    pub const fn new(inner: I) -> Self {
        Self { inner, current: None }
    }

    /// Returns a reference to the current candidate yielded by [`PayloadTransactions::next`].
    pub const fn current(&self) -> Option<&Arc<ValidPoolTransaction<I::Pooled>>> {
        self.current.as_ref()
    }

    /// Clones the handle to the current candidate, if one is active.
    pub fn clone_current(&self) -> Option<Arc<ValidPoolTransaction<I::Pooled>>> {
        self.current.as_ref().map(Arc::clone)
    }

    /// Unwraps and returns the inner candidate source so the caller can reclaim ownership of the
    /// underlying iterator and any attached dormancy handle.
    pub fn into_inner(self) -> I {
        self.inner
    }
}

impl<I> PayloadTransactions for LookaheadCandidates<I>
where
    I: ParkablePayloadTransactions,
{
    type Transaction = Arc<ValidPoolTransaction<I::Pooled>>;

    fn next(&mut self, ctx: ()) -> Option<Self::Transaction> {
        let tx = self.inner.next(ctx)?;
        self.current = Some(Arc::clone(&tx));
        Some(tx)
    }

    fn mark_invalid(&mut self, sender: Address, nonce: u64) {
        self.current = None;
        self.inner.mark_invalid(sender, nonce);
    }
}

impl<I> ParkablePayloadTransactions for LookaheadCandidates<I>
where
    I: ParkablePayloadTransactions,
{
    type Pooled = I::Pooled;

    fn park_current(&mut self) {
        self.current = None;
        self.inner.park_current();
    }

    fn mark_current_committed(&mut self) {
        self.current = None;
        self.inner.mark_current_committed();
    }

    fn mark_current_skipped(&mut self) {
        self.current = None;
        self.inner.mark_current_skipped();
    }

    fn promote(&mut self, transaction_hash: TxHash) -> bool {
        self.inner.promote(transaction_hash)
    }

    fn discard_parked(&mut self, transaction_hash: TxHash) -> bool {
        self.inner.discard_parked(transaction_hash)
    }

    fn wake_by_state(&mut self, state: &EvmState) -> bool {
        self.inner.wake_by_state(state)
    }

    fn set_validity_clock(&mut self, clock: ValidityClock) {
        self.inner.set_validity_clock(clock);
    }

    fn set_consideration_index(&mut self, index: u64) {
        self.inner.set_consideration_index(index);
    }

    fn consideration_index(&self) -> Option<u64> {
        self.inner.consideration_index()
    }

    fn check_committed_gas(&mut self, cumulative_gas: u64) {
        self.inner.check_committed_gas(cumulative_gas);
    }
}

#[cfg(test)]
mod tests {
    //! Unit tests for [`LookaheadCandidates`].
    //!
    //! Uses the hand-rolled [`TestSource`] fake because `PayloadTransactions` and
    //! `ParkablePayloadTransactions` are external traits sharing a live `VecDeque` mutated by
    //! `next` and inspected across calls, which `mockall::automock` cannot express directly.
    use std::{collections::VecDeque, time::Instant};

    use alloy_consensus::{SignableTransaction, TxEip1559, transaction::SignerRecoverable};
    use alloy_eips::Encodable2718;
    use alloy_primitives::{Signature, TxKind, U256};
    use base_common_consensus::BaseTxEnvelope;
    use base_execution_txpool::BasePooledTransaction;
    use reth_transaction_pool::{TransactionOrigin, identifier::TransactionId};

    use super::*;

    /// Hand-rolled fake because `PayloadTransactions` and `ParkablePayloadTransactions` are
    /// external traits that share a live `VecDeque` mutated by `next` and inspected across calls,
    /// which `mockall::automock` cannot express directly.
    pub struct TestSource {
        queued: VecDeque<Arc<ValidPoolTransaction<BasePooledTransaction>>>,
        parked: usize,
        committed: usize,
        skipped: usize,
        invalid: Vec<(Address, u64)>,
        promoted: Vec<TxHash>,
        discarded: Vec<TxHash>,
        woken: bool,
        validity_clock_set: bool,
    }

    impl TestSource {
        fn new(txs: Vec<Arc<ValidPoolTransaction<BasePooledTransaction>>>) -> Self {
            Self {
                queued: txs.into(),
                parked: 0,
                committed: 0,
                skipped: 0,
                invalid: Vec::new(),
                promoted: Vec::new(),
                discarded: Vec::new(),
                woken: false,
                validity_clock_set: false,
            }
        }
    }

    impl PayloadTransactions for TestSource {
        type Transaction = Arc<ValidPoolTransaction<BasePooledTransaction>>;

        fn next(&mut self, _ctx: ()) -> Option<Self::Transaction> {
            self.queued.pop_front()
        }

        fn mark_invalid(&mut self, sender: Address, nonce: u64) {
            self.invalid.push((sender, nonce));
        }
    }

    impl ParkablePayloadTransactions for TestSource {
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

        fn wake_by_state(&mut self, _state: &EvmState) -> bool {
            self.woken = true;
            true
        }

        fn set_validity_clock(&mut self, _clock: ValidityClock) {
            self.validity_clock_set = true;
        }
    }

    fn candidate(nonce: u64) -> Arc<ValidPoolTransaction<BasePooledTransaction>> {
        let envelope = BaseTxEnvelope::Eip1559(
            TxEip1559 {
                chain_id: 8_453,
                nonce,
                gas_limit: 21_000,
                max_fee_per_gas: 2_000_000_000,
                max_priority_fee_per_gas: 1,
                to: TxKind::Call(Address::repeat_byte(0x21)),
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

    #[test]
    fn tracks_current_candidate_across_lifecycle_callbacks() {
        let first = candidate(0);
        let second = candidate(1);
        let third = candidate(2);
        let first_hash = *first.hash();
        let second_sender = second.sender();
        let second_nonce = second.nonce();
        let third_hash = *third.hash();

        let mut adapter = LookaheadCandidates::new(TestSource::new(vec![first, second, third]));
        assert!(adapter.current().is_none());

        let tx0 = adapter.next(()).expect("first candidate");
        assert_eq!(*adapter.current().expect("current").hash(), first_hash);
        assert_eq!(*adapter.clone_current().expect("cloned").hash(), first_hash);
        assert_eq!(*tx0.hash(), first_hash);
        adapter.mark_current_committed();
        assert!(adapter.current().is_none());

        let _tx1 = adapter.next(()).expect("second candidate");
        adapter.mark_invalid(second_sender, second_nonce);
        assert!(adapter.current().is_none());

        let _tx2 = adapter.next(()).expect("third candidate");
        adapter.park_current();
        assert!(adapter.current().is_none());
        assert!(adapter.next(()).is_none());

        assert!(adapter.promote(first_hash));
        assert!(adapter.discard_parked(third_hash));
        assert!(adapter.wake_by_state(&EvmState::default()));

        let inner = adapter.into_inner();
        assert_eq!(inner.committed, 1);
        assert_eq!(inner.parked, 1);
        assert_eq!(inner.invalid, vec![(second_sender, second_nonce)]);
        assert_eq!(inner.promoted, vec![first_hash]);
        assert_eq!(inner.discarded, vec![third_hash]);
        assert!(inner.woken);
        assert_eq!(inner.skipped, 0);
        assert!(!inner.validity_clock_set);
    }

    #[test]
    fn forwards_mark_current_skipped_and_set_validity_clock() {
        let tx = candidate(0);
        let mut adapter = LookaheadCandidates::new(TestSource::new(vec![tx]));
        adapter.set_validity_clock(ValidityClock::new(std::time::Duration::from_millis(5)));
        let _next = adapter.next(()).expect("candidate");
        adapter.mark_current_skipped();
        assert!(adapter.current().is_none());
        let inner = adapter.into_inner();
        assert_eq!(inner.skipped, 1);
        assert_eq!(inner.committed, 0);
        assert!(inner.validity_clock_set);
    }
}
