//! Diagnosed causes of validity-pool capacity and slot rejections (`-32003`, `txpool is full`).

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
    /// present). A sufficient coinbase payment admits only with a `maxFeePerGas` of at least
    /// `min_max_fee_per_gas`.
    #[error(
        "txpool is full: coinbase tip must be at least {min_coinbase_tip} wei for gas limit {gas_limit}, with max fee per gas of at least {min_max_fee_per_gas} wei (or remove coinbase tip and set priority fee per gas to at least {required_priority_fee_per_gas} wei)"
    )]
    CoinbaseTipTooLow {
        /// Minimum coinbase payment, in wei, required at `gas_limit`.
        min_coinbase_tip: U256,
        /// Transaction gas limit over which `min_coinbase_tip` is amortized.
        gas_limit: u64,
        /// Minimum `maxFeePerGas`, in wei, alongside that coinbase payment: the pending base fee.
        min_max_fee_per_gas: u128,
        /// Equivalent priority fee per gas, in wei, if submitted without a coinbase payment.
        required_priority_fee_per_gas: u128,
    },
    /// The transaction declares a coinbase tip its sender's balance cannot pay once the earlier
    /// transactions in its lane pay theirs, so no fee admits it until the tip is lowered or the
    /// balance covers it.
    #[error("txpool is full: coinbase tip exceeds what the sender's balance can pay")]
    CoinbaseTipUnpayable,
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
    /// An earlier transaction in the sender's lane declares a coinbase tip its sender's balance
    /// cannot pay, so the lane cannot execute until that transaction is replaced or the balance
    /// covers the tip; no fee on this transaction admits it.
    #[error(
        "txpool is full: earlier transaction in sender lane declares a coinbase tip its sender's balance cannot pay"
    )]
    AncestorCoinbaseTipUnpayable,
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

impl ValidityPoolFullReason {
    /// Wraps the reason in the [`PoolError`] the pool returns for `hash`.
    ///
    /// The reason travels as [`PoolErrorKind::Other`] so it survives reth's shared insertion
    /// sender, whose result type is a plain [`PoolError`]. Recover it with
    /// [`Self::from_pool_error`].
    pub fn into_pool_error(self, hash: TxHash) -> PoolError {
        PoolError::other(hash, self)
    }

    /// Returns the diagnosed reason carried by `error`, if the pool attached one.
    pub fn from_pool_error(error: &PoolError) -> Option<Self> {
        match &error.kind {
            PoolErrorKind::Other(source) => source.downcast_ref::<Self>().copied(),
            _ => None,
        }
    }
}
