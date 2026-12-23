//! Recorders that turn blocks into metrics.

mod latest_block;
pub use latest_block::LatestBlockRecorder;

mod balance;
pub use balance::BalanceRecorder;
