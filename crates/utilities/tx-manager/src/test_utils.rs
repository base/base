//! Tests script multiple send results while retaining the ordered candidate log across clones.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use alloy_consensus::{Eip658Value, Receipt, ReceiptEnvelope, ReceiptWithBloom};
use alloy_primitives::{Address, B256, Bloom};
use alloy_rpc_types_eth::TransactionReceipt;

use crate::{SendHandle, SendResponse, TxCandidate, TxManager};

/// Transaction manager that returns scripted [`send`](TxManager::send) results in order.
///
/// The default instance has no scripted results, so it suits tests that only need to satisfy a
/// [`TxManager`] bound and panics if a transaction is sent.
#[derive(Debug, Clone, Default)]
pub struct MockTxManager {
    /// Queue of responses returned by [`send`](TxManager::send).
    pub responses: Arc<Mutex<VecDeque<SendResponse>>>,
    /// Transaction candidates submitted through [`send`](TxManager::send).
    pub calls: Arc<Mutex<Vec<TxCandidate>>>,
    /// Address reported by [`sender_address`](TxManager::sender_address).
    pub sender_address: Address,
}

impl MockTxManager {
    /// Creates a new mock with a single pre-configured response.
    pub fn new(response: SendResponse) -> Self {
        Self::with_responses(vec![response])
    }

    /// Creates a new mock with multiple responses returned in order.
    pub fn with_responses(responses: Vec<SendResponse>) -> Self {
        Self { responses: Arc::new(Mutex::new(VecDeque::from(responses))), ..Self::default() }
    }

    /// Returns the recorded transaction candidates.
    pub fn recorded_calls(&self) -> Vec<TxCandidate> {
        self.calls.lock().unwrap().clone()
    }

    /// Builds a minimal legacy [`TransactionReceipt`] with the given status and hash.
    pub const fn receipt_with_status(success: bool, tx_hash: B256) -> TransactionReceipt {
        let inner = ReceiptEnvelope::Legacy(ReceiptWithBloom {
            receipt: Receipt {
                status: Eip658Value::Eip658(success),
                cumulative_gas_used: 21_000,
                logs: vec![],
            },
            logs_bloom: Bloom::ZERO,
        });
        TransactionReceipt {
            inner,
            transaction_hash: tx_hash,
            transaction_index: Some(0),
            block_hash: Some(B256::ZERO),
            block_number: Some(1),
            gas_used: 21_000,
            effective_gas_price: 1_000_000_000,
            blob_gas_used: None,
            blob_gas_price: None,
            from: Address::ZERO,
            to: Some(Address::ZERO),
            contract_address: None,
        }
    }
}

impl TxManager for MockTxManager {
    async fn send(&self, candidate: TxCandidate) -> SendResponse {
        self.calls.lock().unwrap().push(candidate);
        let response = self.responses.lock().unwrap().pop_front();
        response.expect("MockTxManager has no more responses")
    }

    async fn send_async(&self, _candidate: TxCandidate) -> SendHandle {
        unimplemented!("MockTxManager only scripts synchronous sends")
    }

    fn sender_address(&self) -> Address {
        self.sender_address
    }
}
