//! Encoding that prices `eth_simulateV1` calls like signed transactions.

use alloy_consensus::Signed;
use alloy_eips::Encodable2718;
use alloy_primitives::{Bytes, Signature, uint};
use base_common_consensus::BaseTxEnvelope;

/// Full-width placeholder signature for pricing simulated calls.
///
/// `r` and `s` are fixed, incompressible 32-byte values, so an encoding carrying them has the
/// length and `FastLZ` size of a really signed transaction. The zero signature simulated calls are
/// built with encodes `r` and `s` in one byte each, about 64 bytes shorter.
const SIMULATION_SIGNATURE: Signature = Signature::new(
    uint!(0x61b76954f202204169b91da65dc54f540c2a11b327ab49d044d8a5ea955aab09_U256),
    uint!(0x6f7112eabafd3d109fe0d44d4f86f01b6093264a18ab4e8ffb350136622c28e8_U256),
    false,
);

/// Transactions whose L1 data fee and DA footprint can be priced for `eth_simulateV1`.
///
/// Simulated calls are unsigned and reach the executor with an empty envelope. Fee-charged
/// simulation prices them from this encoding instead.
pub trait SimulationEncoding {
    /// Returns the EIP-2718 encoding with [`SIMULATION_SIGNATURE`] in place of the signature, or
    /// the plain encoding for unsigned variants (deposits and Base transactions).
    fn simulation_encoded_2718(&self) -> Bytes;
}

impl SimulationEncoding for BaseTxEnvelope {
    fn simulation_encoded_2718(&self) -> Bytes {
        let priced: Self = match self {
            Self::Legacy(tx) => Signed::new_unhashed(tx.tx().clone(), SIMULATION_SIGNATURE).into(),
            Self::Eip2930(tx) => Signed::new_unhashed(tx.tx().clone(), SIMULATION_SIGNATURE).into(),
            Self::Eip1559(tx) => Signed::new_unhashed(tx.tx().clone(), SIMULATION_SIGNATURE).into(),
            Self::Eip7702(tx) => Signed::new_unhashed(tx.tx().clone(), SIMULATION_SIGNATURE).into(),
            Self::Base(_) | Self::Deposit(_) => return self.encoded_2718().into(),
        };
        priced.encoded_2718().into()
    }
}
