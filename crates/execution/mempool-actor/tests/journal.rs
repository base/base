//! The pool journals each transaction's transitions while the process's journal is open, as a
//! leading sequencer's is, and nothing while it is closed, as a follower's is. Its own test
//! binary: the journal is process-global.

use std::{
    num::NonZeroUsize,
    sync::Arc,
    time::{Duration, Instant},
};

use alloy_primitives::{TxHash, U256};
use base_common_genesis::BaseUpgrade;
use base_mempool_actor::{
    ChainSource, Mempool, MempoolConfig, Verdict,
    test_utils::{CHAIN_ID, GWEI, MemoryChain, hash_of, signer, transfer},
};
use base_mempool_check::test_utils::MemoryState;
use base_observability_events::{TransactionEventCapture, TransactionEventType};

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
    let chain = Arc::new(MemoryChain::new(state, BaseUpgrade::Jovian, &[]));
    let config =
        MempoolConfig { workers: NonZeroUsize::new(2).unwrap(), ..MempoolConfig::new(CHAIN_ID) };
    let (mempool, threads) = Mempool::start(config, Arc::clone(&chain) as Arc<dyn ChainSource>)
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

    // A shadow pool writes nothing, even while the journal is open: its node's pool does.
    let config = MempoolConfig {
        workers: NonZeroUsize::new(1).unwrap(),
        journal: false,
        ..MempoolConfig::new(CHAIN_ID)
    };
    let (shadow, shadow_threads) =
        Mempool::start(config, Arc::clone(&chain) as Arc<dyn ChainSource>)
            .expect("the shadow mempool starts");
    assert_eq!(shadow.submit(vec![first.clone()]).await, vec![Verdict::Held]);
    shadow.build(tip, chain.attributes_after(tip)).expect("the shadow mempool runs");
    let after = transfer(&alice, 4, 2 * GWEI, GWEI);
    assert_eq!(mempool.submit(vec![after.clone()]).await, vec![Verdict::Held]);
    wait_for_len(&capture, 7);
    assert_eq!(journal(&capture)[6..], [(hash_of(&after), TransactionEventType::Pending)]);
    shadow.stop();
    shadow_threads.join().expect("no shadow mempool thread panicked");

    mempool.stop();
    threads.join().expect("no mempool thread panicked");
}
