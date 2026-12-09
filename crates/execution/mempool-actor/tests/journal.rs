//! The pool journals each transaction's transitions while the process's journal is open, as a
//! leading sequencer's is, and nothing while it is closed, as a follower's is. Its own test
//! binary: the journal is process-global.

use std::{
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use alloy_primitives::{Address, B256, TxHash, U256};
use base_common_genesis::BaseUpgrade;
use base_mempool_actor::{
    ChainBlock, ChainSource, Mempool, MempoolConfig, Verdict,
    test_utils::{CHAIN_ID, GWEI, MemoryChain, hash_of, signer, transfer},
};
use base_mempool_check::{State, StateError, test_utils::MemoryState};
use base_observability_events::{TransactionEventCapture, TransactionEventType};

/// A chain whose state reads fail while `failing` is set. Hand-rolled: the test flips the
/// answer while the mempool runs, which `automock` expectations cannot express.
#[derive(Debug)]
struct FailingChain {
    inner: Arc<MemoryChain>,
    failing: AtomicBool,
}

impl ChainSource for FailingChain {
    fn tip(&self) -> B256 {
        self.inner.tip()
    }

    fn block(&self, hash: B256) -> Option<Arc<ChainBlock>> {
        self.inner.block(hash)
    }

    fn state(&self, hash: B256) -> Result<Box<dyn State>, StateError> {
        if self.failing.load(Ordering::Relaxed) {
            return Err(StateError("state unavailable".into()));
        }
        self.inner.state(hash)
    }
}

/// The events journaled so far, as `(transaction, event)`.
fn journal(capture: &TransactionEventCapture) -> Vec<(TxHash, TransactionEventType)> {
    capture
        .events()
        .into_iter()
        .map(|event| (event.tx_hash.expect("a pool event names its transaction"), event.event_type))
        .collect()
}

/// Waits up to 10 seconds for the journal to hold `len` events.
fn wait_for_len(capture: &TransactionEventCapture, len: usize) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while capture.events().len() < len {
        assert!(Instant::now() < deadline, "timed out waiting for {len} events");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[tokio::test]
async fn the_pool_journals_transitions_only_while_the_journal_is_open() {
    let capture = TransactionEventCapture::install();
    let alice = signer(0);
    let mut state = MemoryState::default();
    state.fund(alice.address(), U256::from(u128::MAX));
    let failing = Arc::new(FailingChain {
        inner: Arc::new(MemoryChain::new(state, BaseUpgrade::Jovian, &[])),
        failing: AtomicBool::new(false),
    });
    let chain = Arc::clone(&failing.inner);
    let config =
        MempoolConfig { workers: NonZeroUsize::new(2).unwrap(), ..MempoolConfig::new(CHAIN_ID) };
    let (mempool, threads) = Mempool::start(config, Arc::clone(&failing) as Arc<dyn ChainSource>)
        .expect("the mempool starts");
    let gapped = transfer(&alice, 1, 2 * GWEI, GWEI);
    let first = transfer(&alice, 0, 2 * GWEI, GWEI);
    let replacement = transfer(&alice, 0, 4 * GWEI, 2 * GWEI);

    for submission in [&gapped, &first, &replacement] {
        assert_eq!(mempool.submit(vec![submission.clone()]).await, vec![Verdict::Held]);
    }
    wait_for_len(&capture, 5);
    assert_eq!(
        journal(&capture),
        vec![
            (hash_of(&gapped), TransactionEventType::Queued),
            (hash_of(&first), TransactionEventType::Pending),
            (hash_of(&gapped), TransactionEventType::QueuedToPending),
            (hash_of(&replacement), TransactionEventType::Pending),
            (hash_of(&first), TransactionEventType::Replaced),
        ]
    );

    // A follower's journal is closed: its pool writes nothing.
    capture.gate().set_open(false);
    let next = transfer(&alice, 2, 2 * GWEI, GWEI);
    assert_eq!(mempool.submit(vec![next.clone()]).await, vec![Verdict::Held]);
    // The pool journals after it answers; a build is answered after that, in turn.
    let tip = chain.tip_hash();
    mempool.build(tip, chain.attributes_after(tip)).expect("the mempool runs");
    capture.gate().set_open(true);
    let last = transfer(&alice, 3, 2 * GWEI, GWEI);
    assert_eq!(mempool.submit(vec![last.clone()]).await, vec![Verdict::Held]);
    wait_for_len(&capture, 6);
    assert_eq!(journal(&capture)[5..], [(hash_of(&last), TransactionEventType::Pending)]);

    // Code lands on Alice's account while state reads fail: her transactions, checked again,
    // are lost, and each is journaled dropped once.
    failing.failing.store(true, Ordering::Relaxed);
    let alice_address = alice.address();
    let delegation = [&[0xef, 0x01, 0x00][..], Address::repeat_byte(0xc0).as_slice()].concat();
    let block = chain.child(tip, Vec::new(), move |state| {
        state.set_code(alice_address, delegation.into());
    });
    chain.set_tip(block);
    mempool.chain_changed();
    wait_for_len(&capture, 10);
    let mut lost: Vec<TxHash> = capture.events()[6..]
        .iter()
        .map(|event| {
            assert_eq!(event.event_type, TransactionEventType::Dropped);
            assert_eq!(event.data["reason"].as_str(), Some("state_unavailable"));
            event.tx_hash.expect("a pool event names its transaction")
        })
        .collect();
    lost.sort();
    let mut held: Vec<TxHash> =
        [&replacement, &gapped, &next, &last].into_iter().map(hash_of).collect();
    held.sort();
    assert_eq!(lost, held);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(capture.events().len(), 10, "once each");

    mempool.stop();
    threads.join().expect("no mempool thread panicked");
}
