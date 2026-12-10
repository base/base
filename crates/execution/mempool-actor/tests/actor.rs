//! The mempool on an in-memory chain: admission, chain following, checks again and builds.

use std::{
    num::NonZeroUsize,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use alloy_primitives::{Address, B256, Bytes, U256};
use alloy_signer_local::PrivateKeySigner;
use base_common_genesis::BaseUpgrade;
use base_mempool::{Key, Op, Status, StorageSlot};
use base_mempool_actor::{
    Actor, BuildView, ChainBlock, ChainSource, Later, Mempool, MempoolConfig, Refused, Report,
    Threads, Verdict, Worker,
    test_utils::{
        CHAIN_ID, EXPIRY, GWEI, MemoryChain, hash_of, signer, transfer, transfer_with_gas,
        with_predicates,
    },
};
use base_mempool_check::{
    Invalid, Predicate, State, StateError, Submission, Validity, test_utils::MemoryState,
};

const RICH: u128 = 1_000_000_000_000_000_000_000;
const CONTRACT: Address = Address::repeat_byte(0xc0);

fn funded(signers: u64) -> MemoryState {
    let mut state = MemoryState::default();
    for n in 0..signers {
        state.fund(signer(n).address(), U256::from(RICH));
    }
    state
}

fn config() -> MempoolConfig {
    MempoolConfig { workers: NonZeroUsize::new(2).unwrap(), ..MempoolConfig::new(CHAIN_ID) }
}

fn start(chain: &Arc<MemoryChain>) -> (Mempool, Threads) {
    start_on(Arc::clone(chain) as Arc<dyn ChainSource>, config())
}

fn start_on(chain: Arc<dyn ChainSource>, config: MempoolConfig) -> (Mempool, Threads) {
    Mempool::start(config, chain).expect("the mempool starts")
}

fn chain(upgrade: BaseUpgrade) -> Arc<MemoryChain> {
    Arc::new(MemoryChain::new(funded(8), upgrade, &[]))
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Notifies the pool of `hash` as the new tip and waits until it is the pool's head.
fn advance(mempool: &Mempool, chain: &MemoryChain, hash: B256) {
    chain.set_tip(hash);
    mempool.chain_changed();
    wait_for("the pool to reach the tip", || mempool.head().id().hash == hash);
}

fn status(mempool: &Mempool, submission: &Submission) -> Option<Status> {
    mempool.get(&hash_of(submission)).map(|record| record.status)
}

fn view(mempool: &Mempool, chain: &MemoryChain, parent: B256) -> BuildView {
    mempool.build(parent, chain.attributes_after(parent)).expect("the mempool runs")
}

fn stop(mempool: Mempool, threads: Threads) {
    mempool.stop();
    threads.join().expect("no mempool thread panicked");
}

async fn submit_one(mempool: &Mempool, submission: &Submission) -> Verdict {
    mempool.submit(vec![submission.clone()]).await.remove(0)
}

fn spend(signer: &PrivateKeySigner, nonce: u64) -> impl FnOnce(&mut MemoryState) {
    let address = signer.address();
    move |state| state.set_nonce(address, nonce)
}

#[tokio::test]
async fn admission_answers_each_transaction_and_reads_see_it_at_once() {
    let chain = chain(BaseUpgrade::Jovian);
    let (mempool, threads) = start(&chain);
    let alice = signer(0);
    let first = transfer(&alice, 0, 2 * GWEI, GWEI);
    let gapped = transfer(&alice, 2, 2 * GWEI, GWEI);
    let garbage = Submission {
        raw: Bytes::from_static(&[0x02, 0x01]),
        sender: None,
        validity: Validity::default(),
    };

    let verdicts = mempool.submit(vec![first.clone(), gapped.clone(), garbage]).await;
    assert_eq!(
        verdicts,
        vec![Verdict::Held, Verdict::Held, Verdict::Final(Refused::Invalid(Invalid::Undecodable))]
    );
    assert_eq!(status(&mempool, &first), Some(Status::Ready));
    assert_eq!(status(&mempool, &gapped), Some(Status::Parked));
    let by_sender: Vec<_> =
        mempool.by_sender(alice.address()).iter().map(|record| record.tx.hash()).collect();
    assert_eq!(by_sender, vec![hash_of(&first), hash_of(&gapped)]);
    assert_eq!(submit_one(&mempool, &first).await, Verdict::Held, "a resend is held");
    stop(mempool, threads);
}

#[tokio::test]
async fn batches_beyond_one_admission_are_split_and_answered_in_order() {
    let chain = Arc::new(MemoryChain::new(funded(250), BaseUpgrade::Jovian, &[]));
    let (mempool, threads) = start(&chain);
    let garbage = || Submission {
        raw: Bytes::from_static(&[0x02, 0x01]),
        sender: None,
        validity: Validity::default(),
    };
    let txs: Vec<Submission> = (0..250)
        .map(|n| if n % 7 == 0 { garbage() } else { transfer(&signer(n), 0, 2 * GWEI, GWEI) })
        .collect();
    let verdicts = mempool.submit(txs).await;
    assert_eq!(verdicts.len(), 250);
    for (n, verdict) in verdicts.iter().enumerate() {
        let expected = if n % 7 == 0 {
            Verdict::Final(Refused::Invalid(Invalid::Undecodable))
        } else {
            Verdict::Held
        };
        assert_eq!(*verdict, expected, "verdict {n}");
    }
    assert_eq!(mempool.len(), 250 - 36);
    stop(mempool, threads);
}

/// Pages cover the pool by hash, each up to its byte budget. A transaction held from the first
/// page to the last is in exactly one, whatever is admitted between pages.
#[tokio::test]
async fn pages_cover_the_pool_by_hash() {
    let chain = chain(BaseUpgrade::Jovian);
    let (mempool, threads) = start(&chain);
    let mut txs: Vec<Submission> =
        [2, 0, 1].into_iter().map(|nonce| transfer(&signer(0), nonce, 2 * GWEI, GWEI)).collect();
    txs.extend((1..6).map(|n| transfer(&signer(n), 0, 2 * GWEI, GWEI)));
    assert!(mempool.submit(txs.clone()).await.iter().all(|verdict| *verdict == Verdict::Held));
    let (all, next) = mempool.page(None, usize::MAX);
    assert_eq!((all.len(), next), (txs.len(), None), "one page holds the pool");

    // A budget of one byte holds one transaction per page.
    let (mut seen, mut after, mut late) = (Vec::new(), None, 6..8);
    loop {
        let (page, next) = mempool.page(after, 1);
        assert_eq!(page.len(), 1);
        seen.extend(page.iter().map(|record| record.tx.hash()));
        if let Some(n) = late.next() {
            mempool.submit(vec![transfer(&signer(n), 0, 2 * GWEI, GWEI)]).await;
        }
        let Some(next) = next else { break };
        after = Some(next);
    }
    assert!(seen.windows(2).all(|pair| pair[0] < pair[1]), "by hash, each once");
    for tx in &txs {
        assert!(seen.contains(&hash_of(tx)), "held throughout, so in a page");
    }
    stop(mempool, threads);
}

#[tokio::test]
async fn a_new_block_removes_what_it_included() {
    let chain = chain(BaseUpgrade::Jovian);
    let (mempool, threads) = start(&chain);
    let alice = signer(0);
    let (first, second) =
        (transfer(&alice, 0, 2 * GWEI, GWEI), transfer(&alice, 1, 2 * GWEI, GWEI));
    mempool.submit(vec![first.clone(), second.clone()]).await;

    let block = chain.child(chain.tip_hash(), vec![hash_of(&first)], spend(&alice, 1));
    advance(&mempool, &chain, block);
    assert_eq!(status(&mempool, &first), None);
    assert_eq!(status(&mempool, &second), Some(Status::Ready));
    stop(mempool, threads);
}

#[tokio::test]
async fn missed_notifications_lose_nothing() {
    let chain = chain(BaseUpgrade::Jovian);
    let (mempool, threads) = start(&chain);
    let alice = signer(0);
    let txs: Vec<Submission> =
        (0..3).map(|nonce| transfer(&alice, nonce, 2 * GWEI, GWEI)).collect();
    mempool.submit(txs.clone()).await;

    let mut tip = chain.tip_hash();
    for (nonce, tx) in txs.iter().enumerate().take(2) {
        tip = chain.child(tip, vec![hash_of(tx)], spend(&alice, nonce as u64 + 1));
        tip = chain.extend_empty(tip, 3);
    }
    // One wake-up for eight blocks.
    advance(&mempool, &chain, tip);
    assert_eq!(status(&mempool, &txs[0]), None);
    assert_eq!(status(&mempool, &txs[1]), None);
    assert_eq!(status(&mempool, &txs[2]), Some(Status::Ready));
    stop(mempool, threads);
}

#[tokio::test]
async fn a_reorg_rewinds_abandoned_blocks_the_node_dropped_and_readmits_their_txs() {
    let chain = chain(BaseUpgrade::Jovian);
    let (mempool, threads) = start(&chain);
    let alice = signer(0);
    let (first, second) =
        (transfer(&alice, 0, 2 * GWEI, GWEI), transfer(&alice, 1, 2 * GWEI, GWEI));
    mempool.submit(vec![first.clone(), second.clone()]).await;
    let genesis = chain.tip_hash();

    let abandoned = chain.child(genesis, vec![hash_of(&first)], spend(&alice, 1));
    advance(&mempool, &chain, abandoned);
    assert_eq!(status(&mempool, &first), None);

    let other = chain.extend_empty(genesis, 2);
    chain.forget(abandoned);
    advance(&mempool, &chain, other);
    wait_for("the abandoned transaction to come back", || {
        status(&mempool, &first) == Some(Status::Ready)
    });
    assert_eq!(status(&mempool, &second), Some(Status::Ready));
    let view = view(&mempool, &chain, other);
    let hashes: Vec<_> = view.txs.iter().map(|candidate| candidate.tx.hash()).collect();
    assert_eq!(hashes, vec![hash_of(&first), hash_of(&second)]);
    stop(mempool, threads);
}

#[tokio::test]
async fn a_gap_beyond_the_reorg_depth_resyncs_from_state() {
    let chain = chain(BaseUpgrade::Jovian);
    let (mempool, threads) = start(&chain);
    let (alice, bob) = (signer(0), signer(1));
    let (paid, unpaid) = (transfer(&alice, 0, 2 * GWEI, GWEI), transfer(&bob, 0, 2 * GWEI, GWEI));
    mempool.submit(vec![paid.clone(), unpaid.clone()]).await;

    let bob_address = bob.address();
    let drained = chain.child(chain.tip_hash(), Vec::new(), move |state| {
        state.fund(bob_address, U256::ZERO);
    });
    let tip = chain.extend_empty(drained, 70);
    advance(&mempool, &chain, tip);
    // Both are checked again in one batch: Bob can no longer pay for his.
    wait_for("every transaction to be checked again", || {
        status(&mempool, &paid) == Some(Status::Ready)
    });
    assert_eq!(status(&mempool, &unpaid), None);

    // The pool follows the chain again from the new head.
    let next = chain.child(tip, vec![hash_of(&paid)], spend(&alice, 1));
    advance(&mempool, &chain, next);
    assert_eq!(status(&mempool, &paid), None);
    stop(mempool, threads);
}

/// A reorg deeper than the pool's blocks resyncs, and the transactions the abandoned blocks
/// included come back.
#[tokio::test]
async fn a_resync_brings_back_what_abandoned_blocks_included() {
    let chain = chain(BaseUpgrade::Jovian);
    let (mempool, threads) = start(&chain);
    let alice = signer(0);
    let tx = transfer(&alice, 0, 2 * GWEI, GWEI);
    mempool.submit(vec![tx.clone()]).await;
    let genesis = chain.tip_hash();

    let included = chain.child(genesis, vec![hash_of(&tx)], spend(&alice, 1));
    advance(&mempool, &chain, included);
    assert_eq!(status(&mempool, &tx), None);

    let other = chain.extend_empty(genesis, Actor::REORG_DEPTH + 6);
    advance(&mempool, &chain, other);
    wait_for("the included transaction to come back", || {
        status(&mempool, &tx) == Some(Status::Ready)
    });
    stop(mempool, threads);
}

/// A resync of an empty pool leaves it ready to build at the new head at once.
#[tokio::test]
async fn a_build_right_after_resyncing_an_empty_pool_is_at_the_new_head() {
    let chain = chain(BaseUpgrade::Jovian);
    let (mempool, threads) = start(&chain);
    let tip = chain.extend_empty(chain.tip_hash(), Actor::REORG_DEPTH + 6);
    advance(&mempool, &chain, tip);
    let view = view(&mempool, &chain, tip);
    assert_eq!(view.parent, chain.id(tip));
    assert!(view.txs.is_empty());
    stop(mempool, threads);
}

/// A reorg onto a branch that activates a fork checks every pooled transaction under the new
/// rules, and the transaction an abandoned block included comes back as a new arrival.
#[tokio::test]
async fn a_fork_activation_during_a_reorg_checks_everything_under_the_new_rules() {
    // Azul caps the gas of one transaction at 2^24; the head at block 2 checks for block 3.
    let chain =
        Arc::new(MemoryChain::new(funded(8), BaseUpgrade::Jovian, &[(3, BaseUpgrade::Azul)]));
    let (mempool, threads) = start(&chain);
    let big = transfer_with_gas(&signer(0), 0, 2 * GWEI, GWEI, 20_000_000);
    let small = transfer(&signer(1), 0, 2 * GWEI, GWEI);
    let included = transfer(&signer(2), 0, 2 * GWEI, GWEI);
    let txs = vec![big.clone(), small.clone(), included.clone()];
    assert_eq!(mempool.submit(txs).await, vec![Verdict::Held; 3]);
    let genesis = chain.tip_hash();

    let abandoned = chain.child(genesis, vec![hash_of(&included)], spend(&signer(2), 1));
    advance(&mempool, &chain, abandoned);
    assert_eq!(status(&mempool, &included), None);

    let activation = chain.extend_empty(genesis, 2);
    advance(&mempool, &chain, activation);
    wait_for("the capped transaction to leave", || status(&mempool, &big).is_none());
    wait_for("the others to be back", || {
        status(&mempool, &small) == Some(Status::Ready)
            && status(&mempool, &included) == Some(Status::Ready)
    });
    stop(mempool, threads);
}

#[tokio::test]
async fn a_block_the_node_dropped_on_the_way_resyncs() {
    let chain = chain(BaseUpgrade::Jovian);
    let (mempool, threads) = start(&chain);
    let alice = signer(0);
    let (first, second) =
        (transfer(&alice, 0, 2 * GWEI, GWEI), transfer(&alice, 1, 2 * GWEI, GWEI));
    mempool.submit(vec![first.clone(), second.clone()]).await;

    let included = chain.child(chain.tip_hash(), vec![hash_of(&first)], spend(&alice, 1));
    let tip = chain.extend_empty(included, 2);
    chain.forget(included);
    advance(&mempool, &chain, tip);
    wait_for("the consumed transaction to leave", || status(&mempool, &first).is_none());
    wait_for("the next transaction to be checked again", || {
        status(&mempool, &second) == Some(Status::Ready)
    });
    stop(mempool, threads);
}

/// A canonical head the node dropped before the pool read it, as a reorg does, is skipped: the
/// pool follows the head that replaced it on the next change.
#[tokio::test]
async fn a_head_the_node_dropped_before_the_pool_read_it_is_skipped() {
    let chain = chain(BaseUpgrade::Jovian);
    let (mempool, threads) = start(&chain);
    let genesis = chain.tip_hash();
    let replaced = chain.extend_empty(genesis, 1);
    chain.forget(replaced);
    chain.set_tip(replaced);
    mempool.chain_changed();
    // The audit comes out of the mailbox after the change, so the pool has read the head.
    let audit = mempool.audit().expect("the pool skipped the head it could not read");
    audit.expect("the table matches the pool");
    assert_eq!(mempool.head().id().hash, genesis);

    let replacing = chain.child(genesis, Vec::new(), |_| {});
    advance(&mempool, &chain, replacing);
    stop(mempool, threads);
}

#[tokio::test]
async fn a_fork_activation_checks_every_transaction_under_the_new_rules() {
    // Azul caps the gas of one transaction at 2^24.
    let chain =
        Arc::new(MemoryChain::new(funded(8), BaseUpgrade::Jovian, &[(3, BaseUpgrade::Azul)]));
    let (mempool, threads) = start(&chain);
    let big = transfer_with_gas(&signer(0), 0, 2 * GWEI, GWEI, 20_000_000);
    let small = transfer(&signer(1), 0, 2 * GWEI, GWEI);
    assert_eq!(mempool.submit(vec![big.clone(), small.clone()]).await, vec![Verdict::Held; 2]);

    let before = chain.child(chain.tip_hash(), Vec::new(), |_| {});
    advance(&mempool, &chain, before);
    assert_eq!(status(&mempool, &big), Some(Status::Ready));

    // The head at block 2 checks for block 3, the first under Azul.
    let activation = chain.child(before, Vec::new(), |_| {});
    advance(&mempool, &chain, activation);
    wait_for("the capped transaction to leave", || status(&mempool, &big).is_none());
    wait_for("the other transaction to be back", || {
        status(&mempool, &small) == Some(Status::Ready)
    });
    let verdict =
        submit_one(&mempool, &transfer_with_gas(&signer(2), 0, 2 * GWEI, GWEI, 20_000_000)).await;
    assert!(matches!(verdict, Verdict::Final(Refused::Invalid(Invalid::GasAboveTxCap { .. }))));
    stop(mempool, threads);
}

#[tokio::test]
async fn a_build_pulls_its_parent_and_lists_ready_txs_best_first() {
    let chain = chain(BaseUpgrade::Jovian);
    let (mempool, threads) = start(&chain);
    let txs: Vec<Submission> =
        (0..4).map(|n| transfer(&signer(n), 0, 10 * GWEI, (n as u128 + 1) * GWEI)).collect();
    mempool.submit(txs.clone()).await;
    let included = hash_of(&txs[3]);
    let parent = chain.child(chain.tip_hash(), vec![included], spend(&signer(3), 1));

    // No notification: the build itself pulls the parent.
    let view = view(&mempool, &chain, parent);
    assert_eq!(view.parent, chain.id(parent));
    let hashes: Vec<_> = view.txs.iter().map(|candidate| candidate.tx.hash()).collect();
    assert_eq!(hashes, vec![hash_of(&txs[2]), hash_of(&txs[1]), hash_of(&txs[0])]);
    assert!(view.txs.windows(2).all(|pair| pair[0].standing > pair[1].standing));
    stop(mempool, threads);
}

/// A Ready validity transaction carries its conditions on state to the build, which checks them
/// against the block's own writes; a plain transfer carries none.
#[tokio::test]
async fn a_candidate_carries_its_conditions_on_state() {
    let chain = chain(BaseUpgrade::Jovian);
    let (mempool, threads) = start(&chain);
    let slot = StorageSlot { address: CONTRACT, slot: U256::from(3) };
    let guarded = with_predicates(
        transfer(&signer(0), 0, 2 * GWEI, 2 * GWEI),
        vec![
            Predicate::Storage {
                address: CONTRACT,
                slot: slot.slot,
                mask: U256::MAX,
                op: Op::Eq,
                value: U256::ZERO,
            },
            EXPIRY,
        ],
    );
    let plain = transfer(&signer(1), 0, 2 * GWEI, GWEI);
    assert_eq!(mempool.submit(vec![guarded.clone(), plain]).await, vec![Verdict::Held; 2]);

    let view = view(&mempool, &chain, chain.tip_hash());
    assert_eq!(view.txs.len(), 2);
    assert_eq!(view.txs[0].tx.hash(), hash_of(&guarded));
    let [(storage, holds)] = &view.txs[0]
        .preds
        .iter()
        .filter(|(pred, _)| pred.key != Key::Number)
        .collect::<Vec<_>>()[..]
    else {
        panic!("one condition on state: {:?}", view.txs[0].preds);
    };
    assert!(*holds, "it holds at the parent");
    assert_eq!(storage.key, Key::Storage(slot));
    assert!(storage.holds(U256::ZERO));
    assert!(!storage.holds(U256::from(1)));
    assert!(view.txs[1].preds.is_empty());
    stop(mempool, threads);
}

/// reth can start a build on a canonical ancestor it no longer holds in memory: that build gets
/// no pool transactions, the pool stays at its head, and the next build there works.
#[tokio::test]
async fn a_build_on_a_parent_the_node_dropped_gets_nothing_and_leaves_the_pool() {
    let chain = chain(BaseUpgrade::Jovian);
    let (mempool, threads) = start(&chain);
    let tx = transfer(&signer(0), 0, 2 * GWEI, GWEI);
    mempool.submit(vec![tx.clone()]).await;
    let ancestor = chain.tip_hash();
    let head = chain.extend_empty(ancestor, 2);
    advance(&mempool, &chain, head);
    chain.forget(ancestor);

    assert!(mempool.build(ancestor, chain.attributes_after(ancestor)).is_none());
    assert_eq!(mempool.head().id().hash, head);
    assert_eq!(view(&mempool, &chain, head).txs.len(), 1);
    stop(mempool, threads);
}

/// A write to a key wakes the waiting transactions filed under it whose condition it makes
/// true, each once per copy however often the key moves. A transaction with two unmet
/// conditions is filed under its first.
#[tokio::test]
async fn the_wake_index_files_each_tx_under_its_first_unmet_state_condition() {
    let chain = chain(BaseUpgrade::Jovian);
    let (mempool, threads) = start(&chain);
    let slot = StorageSlot { address: CONTRACT, slot: U256::from(7) };
    let storage = |slot: U256, value: u64| Predicate::Storage {
        address: CONTRACT,
        slot,
        mask: U256::MAX,
        op: Op::Eq,
        value: U256::from(value),
    };
    let waits_for = |n: u64, mut preds: Vec<Predicate>| {
        preds.push(EXPIRY);
        with_predicates(transfer(&signer(n), 0, 2 * GWEI, GWEI), preds)
    };
    let backrun = waits_for(0, vec![storage(slot.slot, 1)]);
    let other = waits_for(1, vec![storage(slot.slot, 2)]);
    let both = waits_for(2, vec![storage(slot.slot, 1), storage(U256::from(8), 1)]);
    let txs = vec![backrun.clone(), other.clone(), both.clone()];
    assert_eq!(mempool.submit(txs).await, vec![Verdict::Held; 3]);
    assert_eq!(status(&mempool, &both), Some(Status::Parked));

    let head = chain.tip_hash();
    let view = view(&mempool, &chain, head);
    assert!(view.txs.is_empty());
    let key = Key::Storage(slot);
    let mut waiters = mempool.waiters(key, head);
    assert_eq!(waiters.len(), 3);
    assert!(
        mempool.waiters(Key::Storage(StorageSlot { slot: U256::from(8), ..slot }), head).is_empty()
    );
    assert!(waiters.wake(U256::ZERO, U256::from(5)).is_empty());
    let woken = waiters.wake(U256::ZERO, U256::from(1));
    let mut hashes: Vec<_> = woken.iter().map(|wakeable| wakeable.tx.hash()).collect();
    hashes.sort();
    let mut expected = vec![hash_of(&backrun), hash_of(&both)];
    expected.sort();
    assert_eq!(hashes, expected);
    assert!(woken.iter().all(|wakeable| wakeable.standing(view.env.base_fee).ready));
    let woken = waiters.wake(U256::from(1), U256::from(2));
    assert_eq!(woken.len(), 1, "the one that stops holding is not woken");
    assert_eq!(woken[0].tx.hash(), hash_of(&other));
    for value in [0, 1, 2, 1, 0, 2] {
        assert!(waiters.wake(U256::from(value), U256::from((value + 1) % 3)).is_empty());
    }
    assert!(waiters.is_empty());
    assert_eq!(mempool.waiters(key, head).len(), 3, "each build takes its own copy");
    assert!(mempool.waiters(Key::Balance(CONTRACT), head).is_empty());

    // A block that writes the slot makes one Ready, which leaves the index, and moves the
    // transaction with two conditions under its other one.
    let written = chain.child(chain.tip_hash(), Vec::new(), |state| {
        state.set_storage(CONTRACT, slot.slot, U256::from(1));
    });
    advance(&mempool, &chain, written);
    assert_eq!(status(&mempool, &backrun), Some(Status::Ready));
    assert!(mempool.waiters(key, head).is_empty(), "the records hold the truth at the new head");
    assert_eq!(mempool.waiters(key, written).len(), 1);
    let second =
        mempool.waiters(Key::Storage(StorageSlot { slot: U256::from(8), ..slot }), written);
    assert_eq!(second.len(), 1);
    stop(mempool, threads);
}

/// A chain that moves to a new block whenever a check reads state, `moves` times. Hand-rolled:
/// it builds the next block on the chain the test made, from inside a check in flight, which
/// `automock` expectations set before the run cannot follow.
#[derive(Debug)]
struct MovingChain {
    inner: Arc<MemoryChain>,
    mempool: OnceLock<Mempool>,
    moves: AtomicUsize,
    reads: AtomicUsize,
}

impl ChainSource for MovingChain {
    fn tip(&self) -> B256 {
        self.inner.tip()
    }

    fn block(&self, hash: B256) -> Option<Arc<ChainBlock>> {
        self.inner.block(hash)
    }

    fn state(&self, hash: B256) -> Result<Box<dyn State>, StateError> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        if self
            .moves
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
            .is_ok()
            && let Some(mempool) = self.mempool.get()
        {
            let next = self.inner.child(self.inner.tip_hash(), Vec::new(), |_| {});
            advance(mempool, &self.inner, next);
        }
        self.inner.state(hash)
    }
}

fn moving(moves: usize) -> (Arc<MovingChain>, Mempool, Threads) {
    let chain = Arc::new(MovingChain {
        inner: chain(BaseUpgrade::Jovian),
        mempool: OnceLock::new(),
        moves: AtomicUsize::new(moves),
        reads: AtomicUsize::new(0),
    });
    let (mempool, threads) = start_on(Arc::clone(&chain) as Arc<dyn ChainSource>, config());
    chain.mempool.set(mempool.clone()).unwrap();
    (chain, mempool, threads)
}

#[tokio::test]
async fn a_check_at_a_head_that_moved_is_checked_again() {
    let (chain, mempool, threads) = moving(1);
    let tx = transfer(&signer(0), 0, 2 * GWEI, GWEI);
    assert_eq!(submit_one(&mempool, &tx).await, Verdict::Held);
    assert_eq!(chain.reads.load(Ordering::Relaxed), 2, "checked once more at the new head");
    stop(mempool, threads);
}

#[tokio::test]
async fn a_head_that_keeps_moving_answers_not_now() {
    let (chain, mempool, threads) = moving(usize::MAX);
    let tx = transfer(&signer(0), 0, 2 * GWEI, GWEI);
    assert_eq!(submit_one(&mempool, &tx).await, Verdict::NotNow(Later::HeadMoving));
    assert_eq!(chain.reads.load(Ordering::Relaxed), 3, "a first check and two more");
    stop(mempool, threads);
}

/// A transaction the pool checks again while the head keeps moving is checked again at most
/// [`Worker::MAX_RECHECKS`] times after the first, then lost, so no reservation outlives its
/// checks: a resend of the same transaction, with other conditions, is then checked afresh and
/// admitted.
#[tokio::test]
async fn a_check_again_while_the_head_keeps_moving_is_bounded() {
    let (chain, mempool, threads) = moving(0);
    let alice = signer(0);
    let plain = transfer(&alice, 0, 2 * GWEI, GWEI);
    let guarded = with_predicates(plain.clone(), vec![EXPIRY]);
    assert_eq!(submit_one(&mempool, &guarded).await, Verdict::Held);

    // A delegation lands on Alice's account; each state read of the check again moves the
    // head, as many times as the pool checks a stale transaction.
    chain.moves.store(Worker::MAX_RECHECKS + 1, Ordering::Relaxed);
    let (address, delegation) =
        (alice.address(), [&[0xef, 0x01, 0x00][..], CONTRACT.as_slice()].concat());
    let block = chain.inner.child(chain.inner.tip_hash(), Vec::new(), move |state| {
        state.set_code(address, delegation.into());
    });
    chain.inner.set_tip(block);
    mempool.chain_changed();
    wait_for("the head to stop moving", || chain.moves.load(Ordering::Relaxed) == 0);

    // The resend is held unadmitted until the last stale check comes back, then admitted.
    let deadline = Instant::now() + Duration::from_secs(10);
    while status(&mempool, &plain).is_none() {
        assert!(Instant::now() < deadline, "timed out waiting for the resend to be admitted");
        assert_eq!(submit_one(&mempool, &plain).await, Verdict::Held);
    }
    let predicates =
        mempool.get(&hash_of(&plain)).map(|record| record.tx.validity().predicates.clone());
    assert_eq!(predicates, Some(Vec::new()), "the resend, not the transaction checked again");
    stop(mempool, threads);
}

/// A block that lands while the checks of a resync are in flight leaves their results stale;
/// the pool follows it and checks those transactions again at the new head.
#[tokio::test]
async fn a_block_during_the_checks_of_a_resync_is_followed_and_they_are_checked_again() {
    let (chain, mempool, threads) = moving(0);
    let txs: Vec<Submission> = (0..3).map(|n| transfer(&signer(n), 0, 2 * GWEI, GWEI)).collect();
    assert_eq!(mempool.submit(txs.clone()).await, vec![Verdict::Held; 3]);

    chain.moves.store(1, Ordering::Relaxed);
    let resync = chain.inner.extend_empty(chain.inner.tip_hash(), Actor::REORG_DEPTH + 6);
    chain.inner.set_tip(resync);
    mempool.chain_changed();
    wait_for("a block to land during the checks", || chain.inner.tip_hash() != resync);
    let landed = chain.inner.tip_hash();
    wait_for("the pool to follow it", || mempool.head().id().hash == landed);
    wait_for("every transaction to be back", || {
        txs.iter().all(|tx| status(&mempool, tx) == Some(Status::Ready))
    });
    stop(mempool, threads);
}

#[tokio::test]
async fn a_code_change_checks_the_transactions_of_the_account_again() {
    let chain = chain(BaseUpgrade::Jovian);
    let (mempool, threads) = start(&chain);
    let (alice, bob) = (signer(0), signer(1));
    let (delegated, deployed) =
        (transfer(&alice, 0, 2 * GWEI, GWEI), transfer(&bob, 0, 2 * GWEI, GWEI));
    mempool.submit(vec![delegated.clone(), deployed.clone()]).await;

    let (alice_address, bob_address) = (alice.address(), bob.address());
    let delegation = [&[0xef, 0x01, 0x00][..], CONTRACT.as_slice()].concat();
    let block = chain.child(chain.tip_hash(), Vec::new(), move |state| {
        state.set_code(alice_address, delegation.into());
        state.set_code(bob_address, Bytes::from_static(&[0x60, 0x00]));
    });
    advance(&mempool, &chain, block);
    wait_for("the contract's transaction to leave", || status(&mempool, &deployed).is_none());
    wait_for("the delegated account's transaction to be back", || {
        status(&mempool, &delegated) == Some(Status::Ready)
    });
    stop(mempool, threads);
}

/// A build's report is filed at the build's parent: a refusal removes the transaction there,
/// and a report from a parent the pool has left is ignored, since what that build saw says
/// nothing of the pool's head.
#[tokio::test]
async fn a_report_is_filed_only_at_the_build_parent() {
    let chain = chain(BaseUpgrade::Jovian);
    let (mempool, threads) = start(&chain);
    let (kept, refused) =
        (transfer(&signer(0), 0, 2 * GWEI, GWEI), transfer(&signer(1), 0, 2 * GWEI, GWEI));
    assert_eq!(mempool.submit(vec![kept.clone(), refused.clone()]).await, vec![Verdict::Held; 2]);
    let parent = chain.tip_hash();
    let head = chain.child(parent, Vec::new(), |_| {});
    advance(&mempool, &chain, head);

    mempool.report(Report { parent, refused: vec![hash_of(&kept)], ..Report::default() });
    mempool.report(Report { parent: head, refused: vec![hash_of(&refused)], ..Report::default() });
    wait_for("the refusal at the head", || status(&mempool, &refused).is_none());
    assert_eq!(status(&mempool, &kept), Some(Status::Ready), "the stale report is ignored");
    stop(mempool, threads);
}

/// A chain that holds the first state read after the test arms it, until the test releases
/// it. Hand-rolled: it parks a check in flight while the test submits, which `automock`
/// expectations cannot express.
#[derive(Debug)]
struct HoldingChain {
    inner: Arc<MemoryChain>,
    armed: AtomicBool,
    holding: AtomicBool,
    released: AtomicBool,
}

impl ChainSource for HoldingChain {
    fn tip(&self) -> B256 {
        self.inner.tip()
    }

    fn block(&self, hash: B256) -> Option<Arc<ChainBlock>> {
        self.inner.block(hash)
    }

    fn state(&self, hash: B256) -> Result<Box<dyn State>, StateError> {
        if self.armed.swap(false, Ordering::SeqCst) {
            self.holding.store(true, Ordering::SeqCst);
            wait_for("the release", || self.released.load(Ordering::SeqCst));
        }
        self.inner.state(hash)
    }
}

/// A transaction checked again keeps the conditions it was accepted with. The same
/// transaction submitted without them is answered held and changes nothing, whether its check
/// ends before the check again (it is not admitted meanwhile) or after (the pool holds it).
#[tokio::test]
async fn a_transaction_checked_again_keeps_its_conditions() {
    let chain = Arc::new(HoldingChain {
        inner: chain(BaseUpgrade::Jovian),
        armed: AtomicBool::new(false),
        holding: AtomicBool::new(false),
        released: AtomicBool::new(false),
    });
    let (mempool, threads) = start_on(Arc::clone(&chain) as Arc<dyn ChainSource>, config());
    let delegate = |address: Address| {
        let delegation = [&[0xef, 0x01, 0x00][..], CONTRACT.as_slice()].concat();
        move |state: &mut MemoryState| state.set_code(address, delegation.into())
    };
    let predicates = |mempool: &Mempool, tx: &Submission| {
        mempool.get(&hash_of(tx)).map(|record| record.tx.validity().predicates.clone())
    };

    // The submission's check ends while the check again is held.
    let (alice, bob) = (signer(0), signer(1));
    let plain = transfer(&alice, 0, 2 * GWEI, GWEI);
    let guarded = with_predicates(plain.clone(), vec![EXPIRY]);
    assert_eq!(submit_one(&mempool, &guarded).await, Verdict::Held);
    chain.armed.store(true, Ordering::SeqCst);
    let block = chain.inner.child(chain.inner.tip_hash(), Vec::new(), delegate(alice.address()));
    advance(&mempool, &chain.inner, block);
    wait_for("the check again to be held", || chain.holding.load(Ordering::SeqCst));
    assert_eq!(submit_one(&mempool, &plain).await, Verdict::Held);
    assert_eq!(status(&mempool, &plain), None, "not admitted while checked again");
    chain.released.store(true, Ordering::SeqCst);
    wait_for("the transaction to be back", || status(&mempool, &guarded).is_some());
    assert_eq!(predicates(&mempool, &plain), Some(vec![EXPIRY]));

    // The submission's check ends after the check again.
    let plain = transfer(&bob, 0, 2 * GWEI, GWEI);
    let guarded = with_predicates(plain.clone(), vec![EXPIRY]);
    assert_eq!(submit_one(&mempool, &guarded).await, Verdict::Held);
    let block = chain.inner.child(block, Vec::new(), delegate(bob.address()));
    advance(&mempool, &chain.inner, block);
    wait_for("the transaction to be back", || status(&mempool, &guarded).is_some());
    assert_eq!(submit_one(&mempool, &plain).await, Verdict::Held);
    assert_eq!(predicates(&mempool, &plain), Some(vec![EXPIRY]));
    stop(mempool, threads);
}

/// A chain whose state reads fail while `failing` is set. Hand-rolled: the test flips the
/// answer while checks are in flight, which `automock` expectations cannot express.
#[derive(Debug)]
struct FailingChain {
    inner: Arc<MemoryChain>,
    failing: AtomicBool,
    failures: AtomicUsize,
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
            self.failures.fetch_add(1, Ordering::Relaxed);
            return Err(StateError("state unavailable".into()));
        }
        self.inner.state(hash)
    }
}

fn failing() -> (Arc<FailingChain>, Mempool, Threads) {
    let chain = Arc::new(FailingChain {
        inner: chain(BaseUpgrade::Jovian),
        failing: AtomicBool::new(false),
        failures: AtomicUsize::new(0),
    });
    let (mempool, threads) = start_on(Arc::clone(&chain) as Arc<dyn ChainSource>, config());
    (chain, mempool, threads)
}

/// A transaction the pool holds is answered held at once, without a check: with state reads
/// failing, its resubmission reads nothing, while a new transaction cannot be checked.
#[tokio::test]
async fn a_held_transaction_resubmitted_is_held_without_a_check() {
    let (chain, mempool, threads) = failing();
    let held = transfer(&signer(0), 0, 2 * GWEI, GWEI);
    assert_eq!(submit_one(&mempool, &held).await, Verdict::Held);

    chain.failing.store(true, Ordering::Relaxed);
    let new = transfer(&signer(1), 0, 2 * GWEI, GWEI);
    let verdicts = mempool.submit(vec![held.clone(), new, held]).await;
    assert_eq!(
        verdicts,
        vec![Verdict::Held, Verdict::NotNow(Later::State), Verdict::Held],
        "answers keep their order"
    );
    assert_eq!(chain.failures.load(Ordering::Relaxed), 1, "only the new transaction read state");
    stop(mempool, threads);
}

/// A check again refused by the rules removes the transaction.
#[tokio::test]
async fn a_check_again_refused_by_the_rules_removes_the_transaction() {
    let chain = chain(BaseUpgrade::Jovian);
    let (mempool, threads) = start(&chain);
    let carol = signer(2);
    let deployed = transfer(&carol, 0, 2 * GWEI, GWEI);
    assert_eq!(submit_one(&mempool, &deployed).await, Verdict::Held);

    // Code lands on Carol's account: her transaction is refused when checked again, and a
    // resend is refused too.
    let carol_address = carol.address();
    let deployment = chain.child(chain.tip_hash(), Vec::new(), move |state| {
        state.set_code(carol_address, Bytes::from_static(&[0x60, 0x00]));
    });
    advance(&mempool, &chain, deployment);
    wait_for("the contract's transaction to leave", || status(&mempool, &deployed).is_none());
    assert!(matches!(submit_one(&mempool, &deployed).await, Verdict::Final(_)));
    stop(mempool, threads);
}

/// A check again whose state read failed at the pool's head removes the transaction: the node
/// serves state at its head, so the failure is a node fault, not a reason to keep a transaction
/// nobody can check. Its reservation ends with it, so once reads work again a resend is
/// admitted.
#[tokio::test]
async fn a_failed_state_read_at_the_head_refuses_the_transaction_checked_again() {
    let (chain, mempool, threads) = failing();
    let alice = signer(0);
    let delegated = transfer(&alice, 0, 2 * GWEI, GWEI);
    assert_eq!(submit_one(&mempool, &delegated).await, Verdict::Held);

    // A delegation lands on Alice's account while state reads fail: hers is the only check.
    chain.failing.store(true, Ordering::Relaxed);
    let alice_address = alice.address();
    let delegation = [&[0xef, 0x01, 0x00][..], CONTRACT.as_slice()].concat();
    let block = chain.inner.child(chain.inner.tip_hash(), Vec::new(), move |state| {
        state.set_code(alice_address, delegation.into());
    });
    advance(&mempool, &chain.inner, block);
    wait_for("the failed check again", || chain.failures.load(Ordering::Relaxed) == 1);
    assert_eq!(status(&mempool, &delegated), None);
    chain.failing.store(false, Ordering::Relaxed);

    // The resend is held unadmitted until the failed check comes back, then admitted.
    let deadline = Instant::now() + Duration::from_secs(10);
    while status(&mempool, &delegated).is_none() {
        assert!(Instant::now() < deadline, "timed out waiting for the resend to be admitted");
        assert_eq!(submit_one(&mempool, &delegated).await, Verdict::Held);
    }
    assert_eq!(chain.failures.load(Ordering::Relaxed), 1, "only the check again failed");
    stop(mempool, threads);
}

/// A chain that reorgs to `to` while a check reads state at `at`, then serves the read at `at`.
/// Hand-rolled: it moves the chain from inside a check in flight, which `automock` expectations
/// set before the run cannot follow.
#[derive(Debug)]
struct ReorgOnRead {
    inner: Arc<MemoryChain>,
    mempool: OnceLock<Mempool>,
    trigger: Mutex<Option<(B256, B256)>>,
}

impl ChainSource for ReorgOnRead {
    fn tip(&self) -> B256 {
        self.inner.tip()
    }

    fn block(&self, hash: B256) -> Option<Arc<ChainBlock>> {
        self.inner.block(hash)
    }

    fn state(&self, hash: B256) -> Result<Box<dyn State>, StateError> {
        let fire = {
            let mut trigger = self.trigger.lock().unwrap();
            if trigger.is_some_and(|(at, _)| at == hash) { trigger.take() } else { None }
        };
        if let Some((_, to)) = fire {
            advance(self.mempool.get().unwrap(), &self.inner, to);
        }
        self.inner.state(hash)
    }
}

/// A refusal computed at a block a reorg abandoned during the check says nothing of the pool's
/// head: the transaction is checked again there, and kept.
#[tokio::test]
async fn a_refusal_from_a_head_the_pool_left_is_checked_again() {
    let inner = chain(BaseUpgrade::Jovian);
    let chain = Arc::new(ReorgOnRead {
        inner: Arc::clone(&inner),
        mempool: OnceLock::new(),
        trigger: Mutex::new(None),
    });
    let (mempool, threads) = start_on(Arc::clone(&chain) as Arc<dyn ChainSource>, config());
    chain.mempool.set(mempool.clone()).unwrap();
    let carol = signer(2);
    let tx = transfer(&carol, 0, 2 * GWEI, GWEI);
    assert_eq!(submit_one(&mempool, &tx).await, Verdict::Held);

    // B1 puts code on Carol's account, its sibling does not. While Carol's transaction is
    // checked again at B1, the chain reorgs to the sibling.
    let genesis = inner.tip_hash();
    let carol_address = carol.address();
    let with_code = inner.child(genesis, Vec::new(), move |state| {
        state.set_code(carol_address, Bytes::from_static(&[0x60, 0x00]));
    });
    let sibling = inner.child(genesis, Vec::new(), |_| {});
    *chain.trigger.lock().unwrap() = Some((with_code, sibling));
    inner.set_tip(with_code);
    mempool.chain_changed();
    wait_for("the reorg", || mempool.head().id().hash == sibling);
    wait_for("the transaction to be Ready at the sibling", || {
        status(&mempool, &tx) == Some(Status::Ready)
    });
    assert!(chain.trigger.lock().unwrap().is_none(), "the check at B1 ran");
    stop(mempool, threads);
}

/// A chain whose blocks panic to read once armed. Hand-rolled: it serves a real chain until the
/// test arms it while the mempool runs, which `automock` expectations cannot express.
#[derive(Debug)]
struct PanickyChain {
    inner: Arc<MemoryChain>,
    armed: std::sync::atomic::AtomicBool,
}

impl ChainSource for PanickyChain {
    fn tip(&self) -> B256 {
        self.inner.tip()
    }

    fn block(&self, hash: B256) -> Option<Arc<ChainBlock>> {
        assert!(!self.armed.load(Ordering::Relaxed), "the chain source failed");
        self.inner.block(hash)
    }

    fn state(&self, hash: B256) -> Result<Box<dyn State>, StateError> {
        self.inner.state(hash)
    }
}

#[tokio::test]
async fn a_panic_in_the_actor_stops_every_mempool_thread() {
    let chain = Arc::new(PanickyChain {
        inner: chain(BaseUpgrade::Jovian),
        armed: std::sync::atomic::AtomicBool::new(false),
    });
    let (mempool, threads) = start_on(Arc::clone(&chain) as Arc<dyn ChainSource>, config());
    chain.armed.store(true, Ordering::Relaxed);
    let tip = chain.inner.extend_empty(chain.inner.tip_hash(), 1);
    chain.inner.set_tip(tip);
    mempool.chain_changed();
    assert!(threads.join().is_err(), "the panic reaches the node");
    let verdict = submit_one(&mempool, &transfer(&signer(0), 0, 2 * GWEI, GWEI)).await;
    assert_eq!(verdict, Verdict::NotNow(Later::Stopping));
}

/// The pool follows a walk of up to [`Actor::REORG_DEPTH`] blocks block by block, checking
/// nothing again, and resyncs beyond it. State reads fail throughout, so any check again would
/// show as a failed read.
#[tokio::test]
async fn a_walk_of_the_reorg_depth_is_followed_and_one_more_block_resyncs() {
    let (chain, mempool, threads) = failing();
    let tx = transfer(&signer(0), 0, 2 * GWEI, GWEI);
    mempool.submit(vec![tx.clone()]).await;
    chain.failing.store(true, Ordering::Relaxed);

    let followed = chain.inner.extend_empty(chain.inner.tip_hash(), Actor::REORG_DEPTH);
    advance(&mempool, &chain.inner, followed);
    assert_eq!(status(&mempool, &tx), Some(Status::Ready));
    assert_eq!(chain.failures.load(Ordering::Relaxed), 0, "nothing was checked again");

    let resynced = chain.inner.extend_empty(followed, Actor::REORG_DEPTH + 1);
    advance(&mempool, &chain.inner, resynced);
    assert_eq!(status(&mempool, &tx), None, "the resync dropped it");
    wait_for("the failed read", || chain.failures.load(Ordering::Relaxed) >= 1);
    stop(mempool, threads);
}

/// A reorg forking at the oldest block the pool keeps rewinds every later block instead of
/// resyncing: an untouched transaction never leaves, though state reads fail.
#[tokio::test]
async fn a_reorg_forking_at_the_oldest_kept_block_rewinds() {
    let (chain, mempool, threads) = failing();
    let (alice, bob) = (signer(0), signer(1));
    let kept = transfer(&alice, 0, 2 * GWEI, GWEI);
    let included = transfer(&bob, 0, 2 * GWEI, GWEI);
    mempool.submit(vec![kept.clone(), included.clone()]).await;
    let genesis = chain.inner.tip_hash();

    let first = chain.inner.child(genesis, vec![hash_of(&included)], spend(&bob, 1));
    let newest = chain.inner.extend_empty(first, Actor::REORG_DEPTH - 1);
    advance(&mempool, &chain.inner, newest);
    assert_eq!(status(&mempool, &included), None);

    chain.failing.store(true, Ordering::Relaxed);
    let other = chain.inner.extend_empty(genesis, 1);
    advance(&mempool, &chain.inner, other);
    wait_for("the included transaction's failed read", || {
        chain.failures.load(Ordering::Relaxed) >= 1
    });
    assert_eq!(status(&mempool, &kept), Some(Status::Ready), "no resync");
    stop(mempool, threads);
}

/// Reorgs of every shape bring back what the abandoned blocks included: to a sibling at the
/// same height, back and forth between two branches, and back to a block the pool applied.
#[tokio::test]
async fn reorgs_of_every_shape_bring_back_what_abandoned_blocks_included() {
    let chain = chain(BaseUpgrade::Jovian);
    let (mempool, threads) = start(&chain);
    let alice = signer(0);
    let tx = transfer(&alice, 0, 2 * GWEI, GWEI);
    mempool.submit(vec![tx.clone()]).await;
    let genesis = chain.tip_hash();
    let including = chain.child(genesis, vec![hash_of(&tx)], spend(&alice, 1));
    let sibling = chain.child(genesis, Vec::new(), |_| {});
    let back = || {
        wait_for("the transaction to come back", || status(&mempool, &tx) == Some(Status::Ready));
    };

    for _ in 0..2 {
        advance(&mempool, &chain, including);
        assert_eq!(status(&mempool, &tx), None);
        advance(&mempool, &chain, sibling);
        back();
    }

    let newer = chain.child(sibling, vec![hash_of(&tx)], spend(&alice, 1));
    advance(&mempool, &chain, newer);
    assert_eq!(status(&mempool, &tx), None);
    advance(&mempool, &chain, sibling);
    back();
    stop(mempool, threads);
}

/// Submissions race new blocks, reorgs, resyncs and builds; the read table matches the pool,
/// and the pool passes its audit, after every chain move. The chain keeps moving for `MOVES`
/// blocks once every submission is answered. Half the senders open their lane with a
/// transaction waiting on a storage slot that blocks write, so the wake index changes all
/// along.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_read_table_matches_the_pool_under_racing_inputs() {
    const SENDERS: u64 = 64;
    const NONCES: u64 = 4;
    const MOVES: u64 = 30;
    let chain = Arc::new(MemoryChain::new(funded(SENDERS), BaseUpgrade::Jovian, &[]));
    let (mempool, threads) = start(&chain);
    let submitters: Vec<_> = (0..NONCES)
        .map(|nonce| {
            let mempool = mempool.clone();
            tokio::spawn(async move {
                for part in 0..SENDERS / 16 {
                    let txs = (part * 16..(part + 1) * 16)
                        .map(|n| {
                            let tx = transfer(&signer(n), nonce, 2 * GWEI, GWEI);
                            if nonce > 0 || n < SENDERS / 2 {
                                return tx;
                            }
                            let waits = Predicate::Storage {
                                address: CONTRACT,
                                slot: U256::from(n % 8),
                                mask: U256::MAX,
                                op: Op::Eq,
                                value: U256::from(1),
                            };
                            with_predicates(tx, vec![waits, EXPIRY])
                        })
                        .collect();
                    mempool.submit(txs).await;
                }
            })
        })
        .collect();
    let submitted = Arc::new(AtomicBool::new(false));
    let mover = {
        let (chain, mempool, submitted) =
            (Arc::clone(&chain), mempool.clone(), Arc::clone(&submitted));
        std::thread::spawn(move || {
            let (mut step, mut left) = (0, MOVES);
            while left > 0 {
                let tip = chain.tip_hash();
                let spender = signer(step % SENDERS).address();
                let edit = move |state: &mut MemoryState| {
                    state.set_nonce(spender, 1);
                    state.set_storage(CONTRACT, U256::from(step % 8), U256::from(step % 3));
                };
                let next = match step % 10 {
                    9 => chain.extend_empty(tip, Actor::REORG_DEPTH + 1),
                    3 | 6 => {
                        let parent = chain.block(tip).expect("the tip is held").block().parent;
                        chain.child(parent, Vec::new(), edit)
                    }
                    _ => chain.child(tip, Vec::new(), edit),
                };
                advance(&mempool, &chain, next);
                mempool.audit().expect("the mempool runs").expect("the table matches the pool");
                mempool.build(next, chain.attributes_after(next)).expect("the mempool runs");
                step += 1;
                if submitted.load(Ordering::Relaxed) {
                    left -= 1;
                }
            }
        })
    };
    for submitter in submitters {
        submitter.await.expect("the submitter finishes");
    }
    submitted.store(true, Ordering::Relaxed);
    mover.join().expect("the mover finishes");
    wait_for("the checks of the last resync", || !mempool.is_empty());
    stop(mempool, threads);
}
