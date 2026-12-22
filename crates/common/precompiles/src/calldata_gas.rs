//! Gas charged for the calldata a native precompile decodes.

use alloc::vec::Vec;

use base_precompile_storage::{Result, StorageCtx};

/// Per-word calldata ingestion cost charged by native precompile dispatchers.
///
/// Emulates the cost a Solidity predeploy would incur reading its calldata:
/// `G_copy` (3 gas/word) + `G_memory` (3 gas/word) = 6 gas/word.
/// Part of the receipts/gas-used commitment: must be identical across all Base execution clients.
pub const CALLDATA_WORD_GAS: u64 = 6;

/// Calldata gas rules shared by native precompile dispatchers.
///
/// Every call a precompile decodes pays [`CALLDATA_WORD_GAS`] per 32-byte word, whether it arrives
/// from the EVM or is routed internally by a batch entry point.
#[derive(Debug, Clone, Copy)]
pub struct CalldataGas;

impl CalldataGas {
    /// Returns the calldata gas cost of one call.
    pub const fn cost(calldata: &[u8]) -> u64 {
        (calldata.len() as u64).div_ceil(32).saturating_mul(CALLDATA_WORD_GAS)
    }

    /// Deducts the calldata gas of a top-level precompile call.
    pub fn deduct(ctx: StorageCtx<'_>, calldata: &[u8]) -> Result<()> {
        ctx.deduct_gas(Self::cost(calldata))
    }

    /// Deducts calldata gas for every internal call a batch entry point is about to route.
    ///
    /// A routed call is decoded like a top-level call, so from Everest it pays the same per-word
    /// cost. Charging the whole batch before any call runs bounds the routing work by gas even
    /// when ABI offsets alias one payload many times. Earlier upgrades charge nothing here.
    pub fn deduct_internal_calls(ctx: StorageCtx<'_>, calls: &[&[u8]]) -> Result<()> {
        if !ctx.storage_features().decoded_calldata_gas_enabled() {
            return Ok(());
        }
        ctx.deduct_gas(Self::total_cost(calls))
    }

    /// Deducts calldata gas for every dynamic field a precompile is about to copy out of a nested
    /// ABI payload.
    ///
    /// From Everest each copied field pays the same per-word cost as a routed call, before the copy,
    /// so ABI offsets that alias one field several times cannot multiply the copying work. Earlier
    /// upgrades charge nothing here and never call `fields`.
    pub fn deduct_decoded_fields<'a>(
        ctx: StorageCtx<'_>,
        fields: impl FnOnce() -> Vec<&'a [u8]>,
    ) -> Result<()> {
        if !ctx.storage_features().decoded_calldata_gas_enabled() {
            return Ok(());
        }
        ctx.deduct_gas(Self::total_cost(&fields()))
    }

    fn total_cost(payloads: &[&[u8]]) -> u64 {
        payloads.iter().fold(0u64, |gas, payload| gas.saturating_add(Self::cost(payload)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cost_rounds_up_to_whole_words() {
        assert_eq!(CalldataGas::cost(&[]), 0);
        assert_eq!(CalldataGas::cost(&[0u8; 32]), CALLDATA_WORD_GAS);
        // A 4-byte selector plus one 32-byte argument spans two words.
        assert_eq!(CalldataGas::cost(&[0u8; 36]), 2 * CALLDATA_WORD_GAS);
    }
}
