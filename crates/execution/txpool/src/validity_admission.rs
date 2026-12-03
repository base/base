//! Diagnostics for validity-pool capacity and slot rejections (`-32003`).

use alloy_primitives::{Address, TxHash, U256};
use reth_transaction_pool::error::{PoolError, PoolErrorKind};

/// Cause of a `-32003` (`txpool is full`) rejection when admitting a validity transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ValidityPoolFullReason {
    /// Raising `maxPriorityFeePerGas` to at least `min_priority_fee_per_gas` (with a covering
    /// `maxFeePerGas`) would have admitted the transaction.
    #[error(
        "txpool is full: minimum priority fee per gas to admit is {min_priority_fee_per_gas} wei"
    )]
    PriorityFeeTooLow {
        /// Minimum effective priority fee per gas, in wei, required to outrank the displaced pool
        /// entry.
        min_priority_fee_per_gas: u128,
    },
    /// The transaction's priority fee already met the admission floor, or no priority fee was
    /// needed, but `maxFeePerGas` was too low to pay it above `base_fee_per_gas`.
    #[error(
        "txpool is full: max fee per gas must be at least {min_max_fee_per_gas} wei to pay {required_priority_fee_per_gas} wei priority fee at base fee {base_fee_per_gas} wei"
    )]
    FeeCapTooLow {
        /// Minimum `maxFeePerGas`, in wei, required at the current pending base fee.
        min_max_fee_per_gas: u128,
        /// Pending block base fee per gas, in wei.
        base_fee_per_gas: u64,
        /// Effective priority fee per gas, in wei, needed above `base_fee_per_gas`.
        required_priority_fee_per_gas: u128,
    },
    /// The transaction carries a backed coinbase payment whose per-gas value falls below the
    /// pool's admission floor (`maxPriorityFeePerGas` is ignored while a backed coinbase tip is
    /// present).
    #[error(
        "txpool is full: coinbase tip must be at least {min_coinbase_tip} wei for gas limit {gas_limit} (or remove coinbase tip and set priority fee per gas to at least {required_priority_fee_per_gas} wei)"
    )]
    CoinbaseTipTooLow {
        /// Minimum coinbase payment, in wei, required at `gas_limit`.
        min_coinbase_tip: U256,
        /// Transaction gas limit over which `min_coinbase_tip` is amortized.
        gas_limit: u64,
        /// Equivalent priority fee per gas, in wei, if submitted without a coinbase payment.
        required_priority_fee_per_gas: u128,
    },
    /// The sender already occupies `max_account_slots` slots in the validity pool.
    #[error(
        "txpool is full: sender {sender} reached the per-account slot limit of {max_account_slots}"
    )]
    SenderSlotLimitReached {
        /// Sender address whose per-account slot quota is full.
        sender: Address,
        /// Configured per-sender transaction slot cap.
        max_account_slots: usize,
    },
    /// The transaction sits behind a missing nonce in its lane and unexecutable transactions are
    /// evicted first.
    #[error(
        "txpool is full: transaction has a nonce gap (expected nonce {expected_nonce}, got {tx_nonce})"
    )]
    NonceGap {
        /// Next missing nonce expected by the sender's lane.
        expected_nonce: u64,
        /// Nonce carried by the rejected transaction.
        tx_nonce: u64,
    },
    /// An earlier transaction in the sender's lane has `maxFeePerGas` below the pending base fee,
    /// keeping the lane unexecutable.
    #[error(
        "txpool is full: earlier transaction in sender lane has max fee per gas ({ancestor_max_fee_per_gas} wei) below pending base fee ({base_fee_per_gas} wei)"
    )]
    AncestorFeeCapBelowBaseFee {
        /// Lowest `maxFeePerGas`, in wei, among earlier transactions in the lane.
        ancestor_max_fee_per_gas: u128,
        /// Pending block base fee per gas, in wei.
        base_fee_per_gas: u64,
    },
    /// An earlier transaction in the sender's lane caps the lane's effective priority fee below
    /// the pool's admission floor.
    #[error(
        "txpool is full: earlier transaction in sender lane caps effective priority fee at {ancestor_priority_fee_per_gas} wei (minimum to admit is {required_priority_fee_per_gas} wei)"
    )]
    AncestorUnderpriced {
        /// Effective priority fee per gas, in wei, of the bottleneck ancestor run.
        ancestor_priority_fee_per_gas: u128,
        /// Minimum effective priority fee per gas, in wei, required by the pool.
        required_priority_fee_per_gas: u128,
    },
    /// Evicting every lower-ranked candidate in the pool still would not free enough capacity for
    /// this transaction.
    #[error("txpool is full: transaction exceeds available evictable pool capacity")]
    InsufficientCapacity,
}

/// Error returned when admitting a transaction into the validity pool.
#[derive(Debug, thiserror::Error)]
pub enum ValidityAdmissionError {
    /// The validity pool rejected the transaction due to capacity or per-sender slot limits.
    #[error("{reason}")]
    PoolFull {
        /// Hash of the rejected transaction.
        hash: TxHash,
        /// Diagnosed capacity or lane blocker.
        reason: ValidityPoolFullReason,
    },
    /// Any other transaction pool rejection.
    #[error(transparent)]
    Pool(#[from] PoolError),
}

impl ValidityAdmissionError {
    /// Returns the hash of the rejected transaction.
    pub const fn hash(&self) -> TxHash {
        match self {
            Self::PoolFull { hash, .. } => *hash,
            Self::Pool(error) => error.hash,
        }
    }

    /// Collapses the error back into reth's [`PoolError`] representation.
    pub fn into_pool_error(self) -> PoolError {
        match self {
            Self::Pool(error) => error,
            Self::PoolFull {
                hash,
                reason: ValidityPoolFullReason::SenderSlotLimitReached { sender, .. },
            } => PoolError::new(hash, PoolErrorKind::SpammerExceededCapacity(sender)),
            Self::PoolFull { hash, .. } => PoolError::new(hash, PoolErrorKind::DiscardedOnInsert),
        }
    }
}
