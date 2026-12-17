//! Allocation regressions for span batches that declare more items than their input holds.
//!
//! This lives in its own integration test binary rather than a unit test so the
//! `#[global_allocator]` below is isolated to a single binary. Measurements are isolated per
//! calling thread.

#![cfg(feature = "std")]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

use base_common_genesis::RollupConfig;
use base_protocol::{
    Batch, BatchDecodingError, BatchType, SpanBatchElement, SpanBatchError, SpanDecodingError,
};

// Running total of bytes allocated on the current thread. Const-initialized so
// reading it never allocates (which would recurse through the allocator).
thread_local! {
    static ALLOCATED: Cell<usize> = const { Cell::new(0) };
}

/// Global allocator that tallies allocation volume per thread, delegating to the
/// system allocator. Only allocation (growth) is counted, which is what a
/// resource-exhaustion bound cares about.
#[derive(Debug)]
pub struct CountingAllocator;

// SAFETY: every call is forwarded to the system allocator with an unchanged
// layout, so all `GlobalAlloc` invariants are those of `System`; the wrapper
// only records the requested size on a successful allocation.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: `layout` is forwarded unchanged from the caller, upholding
        // `System::alloc`'s contract.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let _ = ALLOCATED.try_with(|c| c.set(c.get().saturating_add(layout.size())));
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` and `layout` come straight from the caller and originate
        // from `System.alloc`, satisfying `System::dealloc`.
        unsafe { System.dealloc(ptr, layout) };
    }
}

#[global_allocator]
static COUNTING_ALLOCATOR: CountingAllocator = CountingAllocator;

const MAX_ELEMENTS: usize = SpanBatchElement::MAX_SPAN_BATCH_ELEMENTS as usize;

/// Appends `value` as a uvarint.
fn put_uvarint(buf: &mut Vec<u8>, value: u64) {
    buf.extend_from_slice(unsigned_varint::encode::u64(value, &mut [0u8; 10]));
}

/// Returns a span batch, type byte included, with a zero prefix followed by `payload`.
fn span_batch(payload: &[u8]) -> Vec<u8> {
    let mut batch = vec![BatchType::Span as u8];
    put_uvarint(&mut batch, 0); // relative timestamp
    put_uvarint(&mut batch, 0); // L1 origin number
    batch.extend_from_slice(&[0u8; 40]); // parent check and L1 origin check
    batch.extend_from_slice(payload);
    batch
}

/// Decodes `batch`, asserting the decode allocates less than a small multiple of its input.
fn measured_decode(batch: &[u8]) -> Result<Batch, BatchDecodingError> {
    let cfg = RollupConfig::default();
    ALLOCATED.with(|c| c.set(0));
    let decoded = Batch::decode(&mut &batch[..], &cfg);
    let allocated = ALLOCATED.with(|c| c.get());
    // Decoding copies the bitlists out of the input; nothing may scale with declared counts.
    let budget = 2 * batch.len() + 64 * 1024;
    assert!(allocated < budget, "allocated {allocated} bytes (budget {budget})");
    decoded
}

/// A span declaring the maximum transaction count with truncated signatures must fail without
/// reserving a signature per declared transaction.
#[test]
fn truncated_signatures_do_not_reserve_declared_count() {
    let mut payload = Vec::new();
    put_uvarint(&mut payload, 1); // block count
    payload.push(0); // origin bits
    put_uvarint(&mut payload, MAX_ELEMENTS as u64); // block tx count
    payload.resize(payload.len() + MAX_ELEMENTS.div_ceil(8), 0); // contract creation bits
    payload.resize(payload.len() + MAX_ELEMENTS.div_ceil(8), 0); // y parity bits
    payload.resize(payload.len() + 63, 0); // less than one signature

    assert!(matches!(
        measured_decode(&span_batch(&payload)),
        Err(BatchDecodingError::SpanBatchError(SpanBatchError::Decoding(
            SpanDecodingError::InvalidTransactionData
        )))
    ));
}

/// A span declaring the maximum block count with truncated block transaction counts must fail
/// without reserving a count per declared block.
#[test]
fn truncated_block_tx_counts_do_not_reserve_declared_count() {
    let mut payload = Vec::new();
    put_uvarint(&mut payload, MAX_ELEMENTS as u64); // block count
    payload.resize(payload.len() + MAX_ELEMENTS.div_ceil(8), 0); // origin bits

    assert!(matches!(
        measured_decode(&span_batch(&payload)),
        Err(BatchDecodingError::SpanBatchError(SpanBatchError::Decoding(
            SpanDecodingError::BlockTxCounts
        )))
    ));
}
