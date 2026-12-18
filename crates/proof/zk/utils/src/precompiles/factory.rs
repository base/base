//! Guest execution precompile selection.

use alloy_primitives::Address;
use base_common_evm2::{BaseEvmTypes, BaseSpecId};
use base_proof_executor::EvmFactory;
use evm2::precompile::PrecompileProvider;

use super::BaseZkvmPrecompiles;

/// Factory producing Base EVMs with ZKVM-accelerated precompile overrides enabled.
#[derive(Debug, Clone, Copy)]
pub struct ZkvmBaseEvmFactory {
    /// Activation registry admin address.
    activation_admin_address: Option<Address>,
}

impl ZkvmBaseEvmFactory {
    /// Creates a new [`ZkvmBaseEvmFactory`].
    pub const fn new() -> Self {
        Self::new_with_activation_admin_address(None)
    }

    /// Creates a new [`ZkvmBaseEvmFactory`] with the given activation registry admin address.
    pub const fn new_with_activation_admin_address(
        activation_admin_address: Option<Address>,
    ) -> Self {
        Self { activation_admin_address }
    }
}

impl Default for ZkvmBaseEvmFactory {
    fn default() -> Self {
        Self::new()
    }
}

impl EvmFactory for ZkvmBaseEvmFactory {
    fn precompiles(&self, spec: BaseSpecId) -> impl PrecompileProvider<BaseEvmTypes> {
        BaseZkvmPrecompiles::new_with_spec_and_activation_admin_address(
            spec,
            self.activation_admin_address,
        )
    }
}
