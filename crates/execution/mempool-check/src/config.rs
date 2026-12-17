//! Node policy for the check, as plain values.

use crate::ValiditySignatureMode;

/// What a node accepts beyond the protocol rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckConfig {
    /// The chain transactions must be signed for.
    pub chain_id: u64,
    /// Largest encoded transaction, in bytes, checked before decoding.
    pub max_tx_bytes: usize,
    /// Most gas one transaction may reserve, below the protocol's caps.
    pub max_tx_gas: Option<u64>,
    /// Smallest max priority fee per gas; the gas price for legacy and EIP-2930 transactions.
    pub min_max_priority_fee_per_gas: u128,
    /// How the signature over validity predicates is enforced.
    pub signature_mode: ValiditySignatureMode,
}

impl CheckConfig {
    /// Default largest encoded transaction: 128 kibibytes.
    pub const DEFAULT_MAX_TX_BYTES: usize = 128 * 1024;

    /// The default policy for chain `chain_id`.
    pub const fn new(chain_id: u64) -> Self {
        Self {
            chain_id,
            max_tx_bytes: Self::DEFAULT_MAX_TX_BYTES,
            max_tx_gas: None,
            min_max_priority_fee_per_gas: 0,
            signature_mode: ValiditySignatureMode::Off,
        }
    }
}
