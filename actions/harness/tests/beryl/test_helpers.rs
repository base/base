//! Shared helpers for Beryl precompile action tests.

use alloy_primitives::{Address, U256};

/// ABI-encodes an address as a returned word.
pub(crate) fn word_from_address(address: Address) -> U256 {
    let mut word = [0u8; 32];
    word[12..].copy_from_slice(address.as_slice());
    U256::from_be_slice(&word)
}
