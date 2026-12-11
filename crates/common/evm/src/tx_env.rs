use alloy_primitives::Bytes;
use base_common_consensus::TxBaseSigned;
use base_common_flz::flz_compress_len;

use crate::BaseTransaction;

/// Trait for Base transaction environments. Allows to recover the transaction encoded bytes if
/// they're available.
pub trait BaseTxEnv {
    /// Returns the encoded bytes of the transaction.
    fn encoded_bytes(&self) -> Option<&Bytes>;

    /// Returns the `FastLZ` compressed size of the encoded bytes, computing and caching it on
    /// first use so later L1 cost calculation for this transaction reuses it. `None` when the
    /// encoded bytes are unavailable or empty, as on the `eth_simulateV1` path with fee charging
    /// disabled, whose empty envelope leaves the L1 cost at zero.
    fn cache_encoded_bytes_fastlz_size(&mut self) -> Option<u32> {
        self.encoded_bytes()
            .filter(|encoded| !encoded.is_empty())
            .map(|encoded| flz_compress_len(encoded))
    }

    /// Returns the signed Base transaction envelope for a Base transaction, or
    /// [`None`] for every other transaction type.
    ///
    /// This lives on [`BaseTxEnv`] (rather than the richer [`BaseTxTr`], which
    /// requires a revm `Transaction` supertrait) so block-gas accounting can
    /// reach the payer authentication blob through the transaction-env bound the
    /// executor and builders already carry, without spreading a `BaseTxTr` bound
    /// through every downstream generic.
    ///
    /// [`BaseTxTr`]: crate::BaseTxTr
    fn base_tx_signed(&self) -> Option<&TxBaseSigned>;
}

impl<T: revm::context::Transaction> BaseTxEnv for BaseTransaction<T> {
    fn encoded_bytes(&self) -> Option<&Bytes> {
        self.enveloped_tx.as_ref()
    }

    fn cache_encoded_bytes_fastlz_size(&mut self) -> Option<u32> {
        let encoded = self.enveloped_tx.as_ref().filter(|encoded| !encoded.is_empty())?;
        Some(*self.enveloped_tx_fastlz_size.get_or_insert_with(|| flz_compress_len(encoded)))
    }

    fn base_tx_signed(&self) -> Option<&TxBaseSigned> {
        self.base_tx.as_ref().map(|parts| &parts.signed)
    }
}
