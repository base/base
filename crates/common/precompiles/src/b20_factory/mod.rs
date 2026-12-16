//! `B20Factory` native precompile — creates B-20 tokens at deterministic prefix-encoded addresses.

mod abi;
pub use abi::{IB20Factory, IB20FactoryV1};

mod dispatch;

mod logic;
pub use logic::{CommonParams, Factory, FactoryV1, InitCalls, TokenCreateParams};

#[cfg(feature = "revm")]
mod precompile;
#[cfg(feature = "revm")]
pub use precompile::B20Factory;

mod storage;
pub use storage::B20FactoryStorage;

mod variant;
pub use variant::B20Variant;

mod versions;
pub use versions::{FactoryAbi, FactoryVersion, FactoryVersions};
