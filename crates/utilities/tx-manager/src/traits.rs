//! Transaction manager trait definitions.

use std::{
    fmt::Debug,
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use alloy_primitives::Address;
use alloy_rpc_types_eth::TransactionReceipt;
use tokio::sync::oneshot;

use crate::{TxCandidate, TxManagerError, TxManagerResult};

/// Result type returned by async send operations.
pub type SendResponse = TxManagerResult<TransactionReceipt>;

/// Handle returned by [`TxManager::send_async`] that resolves to a [`SendResponse`].
///
/// Wraps a `oneshot::Receiver` and maps a closed channel (sender dropped
/// before delivering a result) into [`TxManagerError::ChannelClosed`],
/// eliminating the two-layer `Result<SendResponse, RecvError>` callers would
/// otherwise need to handle.
#[derive(Debug)]
pub struct SendHandle {
    rx: oneshot::Receiver<SendResponse>,
}

impl SendHandle {
    /// Creates a new `SendHandle` from a oneshot receiver.
    pub const fn new(rx: oneshot::Receiver<SendResponse>) -> Self {
        Self { rx }
    }
}

impl Future for SendHandle {
    type Output = SendResponse;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.get_mut().rx)
            .poll(cx)
            .map(|res| res.unwrap_or(Err(TxManagerError::ChannelClosed)))
    }
}

/// Lean public API for transaction management.
///
/// Callers only need [`send`](TxManager::send),
/// [`send_async`](TxManager::send_async), and
/// [`sender_address`](TxManager::sender_address).
/// Other accessors (chain ID, block number, etc.) are available
/// directly on [`SimpleTxManager`](crate::SimpleTxManager).
pub trait TxManager: Send + Sync + Debug {
    /// Sends a transaction and waits for its receipt.
    ///
    /// # Cancellation safety
    ///
    /// Dropping the returned future before `eth_sendRawTransaction` begins
    /// returns any allocated nonce synchronously without rewinding concurrent
    /// sends. Once `eth_sendRawTransaction` is in flight or has succeeded, the
    /// nonce stays committed so later sends cannot collide with a transaction
    /// that may have reached the node. If an in-flight broadcast was cancelled
    /// before reaching the node, [`NonceManager::reset`](crate::NonceManager::reset)
    /// re-syncs nonces at or above `reserved_high_water` from chain; a non-zero
    /// `tx_send_timeout` (`Duration::ZERO` by default) only triggers that reset
    /// after a subsequent `send()` publishes into the mempool, not when the RPC
    /// rejects future nonces with `NonceTooHigh`. Because `reset()` preserves
    /// `reserved_high_water`, recovering a gap at or below a `send_async()`
    /// reservation requires constructing a new manager.
    fn send(&self, candidate: TxCandidate) -> impl Future<Output = SendResponse> + Send;

    /// Sends a transaction asynchronously, returning a [`SendHandle`] for the result.
    ///
    /// # Cancellation safety
    ///
    /// Nonce reservation completes before spawning the background task, and the
    /// spawned task owns the [`NonceLease`](crate::NonceLease) directly so dropping
    /// it before `eth_sendRawTransaction` returns the nonce synchronously. Dropping
    /// the returned [`SendHandle`] only detaches from the result without cancelling
    /// the background send.
    fn send_async(&self, candidate: TxCandidate) -> impl Future<Output = SendHandle> + Send;

    /// Returns the address transactions are sent from.
    fn sender_address(&self) -> Address;
}

#[cfg(test)]
mod tests {
    use alloy_consensus::{Eip658Value, Receipt, ReceiptEnvelope, ReceiptWithBloom};
    use alloy_primitives::{B256, Bloom};
    use tokio::sync::oneshot;

    use super::*;
    use crate::TxManagerError;

    fn success_receipt() -> TransactionReceipt {
        let inner = ReceiptEnvelope::Legacy(ReceiptWithBloom {
            receipt: Receipt {
                status: Eip658Value::success(),
                cumulative_gas_used: 21_000,
                logs: vec![],
            },
            logs_bloom: Bloom::ZERO,
        });
        TransactionReceipt {
            inner,
            transaction_hash: B256::ZERO,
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

    #[tokio::test]
    async fn send_handle_yields_ok_on_success() {
        let (tx, rx) = oneshot::channel();
        let handle = SendHandle::new(rx);
        let receipt = success_receipt();
        tx.send(Ok(receipt.clone())).unwrap();
        let result = handle.await;
        assert_eq!(result.unwrap(), receipt);
    }

    #[tokio::test]
    async fn send_handle_yields_inner_error() {
        let (tx, rx) = oneshot::channel();
        let handle = SendHandle::new(rx);
        tx.send(Err(TxManagerError::NonceTooLow)).unwrap();
        let result = handle.await;
        assert_eq!(result.unwrap_err(), TxManagerError::NonceTooLow);
    }

    #[tokio::test]
    async fn send_handle_maps_channel_closed() {
        let (tx, rx) = oneshot::channel::<SendResponse>();
        let handle = SendHandle::new(rx);
        drop(tx);
        let result = handle.await;
        assert_eq!(result.unwrap_err(), TxManagerError::ChannelClosed);
    }

    #[test]
    fn send_handle_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<SendHandle>();
    }
}
