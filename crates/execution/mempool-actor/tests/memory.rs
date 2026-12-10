//! The heap one validity condition takes in the mempool, against what the validity byte budget
//! counts for it ([`COND_BYTES`]). A counting allocator measures the live heap of the whole
//! mempool (pool, read table, the pooled transaction with its predicates) holding transactions
//! with 63 storage conditions, against the same transactions with none. It is the only test of
//! this binary, so no other test allocates meanwhile.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicIsize, Ordering},
    },
};

use alloy_primitives::{Address, U256};
use base_common_genesis::BaseUpgrade;
use base_mempool::{COND_BYTES, Op};
use base_mempool_actor::{
    ChainSource, Mempool, MempoolConfig, Verdict,
    test_utils::{CHAIN_ID, EXPIRY, GWEI, MemoryChain, signer, transfer, with_predicates},
};
use base_mempool_check::{Predicate, test_utils::MemoryState};

/// The system allocator, counting the bytes it holds for the program.
struct Counting;

static LIVE: AtomicIsize = AtomicIsize::new(0);

// SAFETY: every call goes to the system allocator unchanged; only the count is added.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size() as isize, Ordering::Relaxed);
        // SAFETY: the caller's contract, passed on.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as isize, Ordering::Relaxed);
        // SAFETY: the caller's contract, passed on.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        LIVE.fetch_add(new_size as isize - layout.size() as isize, Ordering::Relaxed);
        // SAFETY: the caller's contract, passed on.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Transactions per measurement.
const TXS: u64 = 2_000;
/// Storage conditions per transaction, besides the expiry, which is a window, not a condition:
/// the 64 predicates of the benchmark's largest validity transactions.
const CONDITIONS: u64 = 63;

/// The live heap a fresh mempool adds by holding [`TXS`] transfers from distinct senders, each
/// with `conditions` storage conditions that hold, on the same slots, and an expiry.
async fn held_heap(conditions: u64) -> isize {
    let mut state = MemoryState::default();
    for n in 0..TXS {
        state.fund(signer(n).address(), U256::from(u128::MAX));
    }
    let chain = Arc::new(MemoryChain::new(state, BaseUpgrade::Jovian, &[]));
    let config = MempoolConfig { workers: NonZeroUsize::MIN, ..MempoolConfig::new(CHAIN_ID) };
    let (mempool, threads) =
        Mempool::start(config, chain as Arc<dyn ChainSource>).expect("the mempool starts");
    let before = LIVE.load(Ordering::SeqCst);
    for first in (0..TXS).step_by(Mempool::ADMIT_BATCH) {
        let txs = (first..first + Mempool::ADMIT_BATCH as u64)
            .map(|n| {
                let mut preds: Vec<Predicate> = (1..=conditions)
                    .map(|slot| Predicate::Storage {
                        address: Address::repeat_byte(0xc0),
                        slot: U256::from(slot),
                        mask: U256::MAX,
                        op: Op::Eq,
                        value: U256::ZERO,
                    })
                    .collect();
                preds.push(EXPIRY);
                with_predicates(transfer(&signer(n), 0, 2 * GWEI, GWEI), preds)
            })
            .collect();
        let verdicts = mempool.submit(txs).await;
        assert_eq!(verdicts, vec![Verdict::Held; Mempool::ADMIT_BATCH]);
    }
    let held = LIVE.load(Ordering::SeqCst) - before;
    mempool.stop();
    threads.join().expect("no mempool thread panicked");
    held
}

/// The validity budget counts at least the heap a condition takes, so it bounds the memory the
/// pool's conditions take.
#[tokio::test]
async fn the_validity_budget_counts_the_heap_of_a_condition() {
    let (plain, guarded) = (held_heap(0).await, held_heap(CONDITIONS).await);
    let per_condition = (guarded - plain) / (TXS * CONDITIONS) as isize;
    println!("heap per condition: {per_condition} bytes; COND_BYTES: {COND_BYTES}");
    assert!(per_condition > 0);
    assert!(
        per_condition <= COND_BYTES as isize,
        "a condition takes {per_condition} bytes of heap, the budget counts {COND_BYTES}",
    );
}
