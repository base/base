//! Transaction candidate representation.

use std::sync::Arc;

use alloy_eips::eip4844::Blob;
use alloy_primitives::{Address, Bytes, U256};

/// Represents a candidate transaction to be submitted through the send pipeline.
///
/// When `blobs` is empty, the candidate produces a regular EIP-1559 (type-2)
/// transaction. When `blobs` is non-empty, it produces an EIP-4844 (type-3)
/// blob-carrying transaction.
#[derive(Debug, Clone, Default)]
pub struct TxCandidate {
    /// Transaction calldata.
    pub tx_data: Bytes,
    /// EIP-4844 blobs; triggers blob tx when non-empty.
    ///
    /// Wrapped in [`Arc`] for cheap cloning; individually boxed to keep
    /// 131 072-byte blobs off the stack.
    pub blobs: Arc<[Box<Blob>]>,
    /// Recipient address. `None` means contract creation.
    pub to: Option<Address>,
    /// Gas limit. `0` means auto-estimate.
    pub gas_limit: u64,
    /// Extra gas added to the `eth_estimateGas` result, as a percentage of the estimate.
    /// `0` adds none. Set it when execution can cost more at inclusion than at estimation.
    pub gas_estimate_margin_percent: u64,
    /// ETH value to send.
    pub value: U256,
}

impl TxCandidate {
    /// Returns `true` when this candidate carries blobs (EIP-4844 type-3 tx).
    pub fn is_blob(&self) -> bool {
        !self.blobs.is_empty()
    }
}
