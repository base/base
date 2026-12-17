//! Proof-specific selection of native or guest-instrumented Base precompiles.

use base_common_evm::BaseEvmFactory;
use base_common_evm2::{BaseEvmTypes, BaseSpecId};
use evm2::precompile::PrecompileProvider;

/// Installs the proof environment's precompiles for a block.
pub trait EvmFactory {
    /// Returns the provider for this fork and activation registry administrator.
    fn precompiles(&self, spec: BaseSpecId) -> impl PrecompileProvider<BaseEvmTypes>;
}

impl EvmFactory for BaseEvmFactory {
    fn precompiles(&self, spec: BaseSpecId) -> impl PrecompileProvider<BaseEvmTypes> {
        BaseEvmTypes::precompiles_with_admin(spec, self.activation_admin_address())
    }
}
