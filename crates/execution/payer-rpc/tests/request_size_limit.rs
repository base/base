//! Payer requests over the size limit are rejected before their JSON body is parsed.
//!
//! This lives in its own integration test binary so the `#[global_allocator]` below applies only
//! here. Allocation is counted per thread, and the current-thread runtime of `#[tokio::test]`
//! runs the whole request on the test thread.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    sync::Arc,
};

use alloy_primitives::{Address, U256};
use async_trait::async_trait;
use base_common_chains::ChainConfig;
use base_common_consensus::BasePrimitives;
use base_execution_chainspec::BaseChainSpec;
use base_execution_payer_rpc::{
    PayerApiImpl, PayerApiServer, PayerChainState, PayerRequestError, PayerRequestFilter,
};
use base_execution_rpc::SequencerClient;
use base_test_utils::build_test_genesis_everest;
use jsonrpsee_reth::types::ErrorObjectOwned;
use reth_provider::test_utils::MockEthProvider;
use serde_json::Value;

// Bytes allocated on the current thread. Const-initialized so reading it never allocates.
thread_local! {
    static ALLOCATED: Cell<usize> = const { Cell::new(0) };
}

/// Global allocator that tallies allocation volume per thread, delegating to the system allocator.
#[derive(Debug)]
pub struct CountingAllocator;

// SAFETY: every call is forwarded to the system allocator with an unchanged layout; the wrapper
// only records the requested size of a successful allocation.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: `layout` is forwarded unchanged from the caller.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let _ = ALLOCATED.try_with(|c| c.set(c.get().saturating_add(layout.size())));
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` and `layout` come from the caller and from `System.alloc`.
        unsafe { System.dealloc(ptr, layout) };
    }
}

#[global_allocator]
static COUNTING_ALLOCATOR: CountingAllocator = CountingAllocator;

/// Chain state for requests that are rejected before any state is read.
#[derive(Debug)]
pub struct UnreadState;

#[async_trait]
impl PayerChainState for UnreadState {
    async fn nonce(&self, _: Address, _: U256) -> Result<U256, ErrorObjectOwned> {
        unreachable!("oversized requests are rejected before reading state")
    }
}

#[tokio::test]
async fn oversized_request_rejected_before_parse() {
    let mut genesis = build_test_genesis_everest();
    genesis.config.chain_id = ChainConfig::mainnet().chain_id;
    let provider = MockEthProvider::<BasePrimitives>::new()
        .with_chain_spec(Arc::new(BaseChainSpec::from_genesis(genesis)))
        .with_genesis_block();
    let client = SequencerClient::new_http_with_headers("http://127.0.0.1:9", vec![]).unwrap();
    let module = PayerApiImpl::new(provider, client, UnreadState).into_rpc();

    let nested = format!("{}0{}", r#"{"a":"#.repeat(10), "}".repeat(10));
    let context = vec![nested.as_str(); 2 * PayerRequestFilter::MAX_REQUEST_BYTES / nested.len()];
    let context = context.join(",");

    for method in ["payer_getTerms", "payer_sendTransaction"] {
        let request = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"{method}","params":[{{"chainId":"0x2105","context":[{context}]}}]}}"#
        );

        let before = ALLOCATED.with(Cell::get);
        let (response, _) = module.raw_json_request(&request, 1).await.unwrap();
        let allocated = ALLOCATED.with(Cell::get) - before;

        let response: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["error"]["message"], PayerRequestError::TooLarge.to_string());
        assert!(allocated < 4 * request.len(), "{method} parsed the request before rejecting it");
    }
}
