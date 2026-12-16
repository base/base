//! Runtime activation registry native precompile.

pub use base_precompile_abi::{ActivationFeature, IActivationRegistry};

mod storage;
pub use storage::{ActivationAdminConfig, ActivationRegistryStorage};

mod dispatch;

#[cfg(feature = "revm")]
mod precompile;
#[cfg(feature = "revm")]
pub use precompile::ActivationRegistry;
