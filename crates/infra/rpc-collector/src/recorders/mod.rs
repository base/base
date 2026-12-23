//! Recorders that turn blocks into metrics.

mod latest_block;
pub use latest_block::LatestBlockRecorder;

mod balance;
pub use balance::BalanceRecorder;

mod l2_block;
pub use l2_block::L2BlockRecorder;

mod l2_receipts;
pub use l2_receipts::L2ReceiptsRecorder;

mod gas_target;
pub use gas_target::GasTargetRecorder;

mod da_footprint_scalar;
pub use da_footprint_scalar::DaFootprintScalarRecorder;

mod gas_price_oracle;
pub use gas_price_oracle::GasPriceOracleRecorder;

mod event_count;
pub use event_count::{EventCountRecorder, EventRule, EventTags};

mod batches;
pub use batches::BatchRecorder;

mod reorg;
pub use reorg::ReorgRecorder;

mod output;
pub use output::OutputRecorder;

mod aggregate_verifier;
pub use aggregate_verifier::AggregateVerifierRecorder;
