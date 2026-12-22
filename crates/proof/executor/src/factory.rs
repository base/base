//! Proof-specific selection of native or guest-instrumented Base precompiles.

use alloy_primitives::Address;
use base_common_evm2::{BaseEvmTypes, BaseSpecId};
use evm2::precompile::PrecompileProvider;

/// Installs the proof environment's precompiles for a block.
pub trait EvmFactory {
    /// Returns the provider for this fork and activation registry administrator.
    fn precompiles(&self, spec: BaseSpecId) -> impl PrecompileProvider<BaseEvmTypes>;
}

/// Default [`EvmFactory`] for proof execution, installing Base's native precompiles.
#[derive(Debug, Default, Clone, Copy)]
#[non_exhaustive]
pub struct BaseEvmFactory {
    /// Activation registry admin address.
    activation_admin_address: Option<Address>,
}

impl BaseEvmFactory {
    /// Creates a new [`BaseEvmFactory`] with the given activation registry admin address.
    pub const fn new(activation_admin_address: Option<Address>) -> Self {
        Self { activation_admin_address }
    }

    /// Returns the activation registry admin address.
    pub const fn activation_admin_address(&self) -> Option<Address> {
        self.activation_admin_address
    }

    /// Returns this factory with the activation registry admin address set.
    #[must_use]
    pub const fn with_activation_admin_address(
        mut self,
        activation_admin_address: Option<Address>,
    ) -> Self {
        self.set_activation_admin_address(activation_admin_address);
        self
    }

    /// Sets the activation registry admin address.
    pub const fn set_activation_admin_address(
        &mut self,
        activation_admin_address: Option<Address>,
    ) {
        self.activation_admin_address = activation_admin_address;
    }
}

impl EvmFactory for BaseEvmFactory {
    fn precompiles(&self, spec: BaseSpecId) -> impl PrecompileProvider<BaseEvmTypes> {
        BaseEvmTypes::native_precompiles(spec, self.activation_admin_address)
    }
}
