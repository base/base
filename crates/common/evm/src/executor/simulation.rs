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

#[cfg(test)]
mod tests {
    use alloy_consensus::{SignableTransaction, TxEip1559};
    use alloy_primitives::{Address, TxKind};
    use base_common_flz::flz_compress_len;
    use k256::ecdsa::SigningKey;

    use super::*;

    fn eip1559() -> TxEip1559 {
        TxEip1559 {
            chain_id: 8453,
            nonce: 7,
            gas_limit: 200_000,
            max_fee_per_gas: 1_000_000_000,
            max_priority_fee_per_gas: 1,
            to: TxKind::Call(Address::with_last_byte(0xa1)),
            input: (0..300u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect(),
            ..Default::default()
        }
    }

    /// A call built with the zero simulation signature is priced from an encoding as long and as
    /// compressible as the same transaction signed with a real key.
    #[test]
    fn simulated_call_is_priced_like_a_signed_tx() {
        let tx = eip1559();
        let key = SigningKey::from_slice(&[0x11; 32]).unwrap();
        let (sig, recovery_id) =
            key.sign_prehash_recoverable(tx.signature_hash().as_slice()).unwrap();
        let signed: BaseTxEnvelope = tx
            .clone()
            .into_signed(Signature::from_signature_and_parity(sig, recovery_id.is_y_odd()))
            .into();
        let simulated: BaseTxEnvelope =
            tx.into_signed(Signature::new(Default::default(), Default::default(), false)).into();

        let real = signed.encoded_2718();
        let priced = simulated.simulation_encoded_2718();
        assert!(
            simulated.encoded_2718().len() + 60 < real.len(),
            "fixture must use the zero signature"
        );
        assert_eq!(priced.len(), real.len());
        assert!(flz_compress_len(&priced).abs_diff(flz_compress_len(&real)) <= 1);
    }
}
