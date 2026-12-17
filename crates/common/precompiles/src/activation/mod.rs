//! Runtime activation registry native precompile.

pub use base_precompile_abi::{ActivationFeature, IActivationRegistry};

mod storage;
pub use storage::{ActivationAdminConfig, ActivationRegistryStorage};

mod dispatch;

#[cfg(feature = "evm2")]
mod precompile;
#[cfg(feature = "evm2")]
pub use precompile::ActivationRegistry;
