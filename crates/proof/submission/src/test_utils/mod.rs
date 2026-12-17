//! Shared proof receipt fixtures.

#[cfg(feature = "snark-receipt")]
mod snark;
#[cfg(feature = "snark-receipt")]
pub use snark::SnarkReceiptFixture;
