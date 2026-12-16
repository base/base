//! Shared transaction and proof receipt fixtures.

mod mock_tx;
pub use mock_tx::MockTxManager;

#[cfg(feature = "snark-receipt")]
mod snark;
#[cfg(feature = "snark-receipt")]
pub use snark::SnarkReceiptFixture;
