//! Base transaction context native precompile.

mod abi;
pub use abi::ITransactionContext;

mod storage;
pub use storage::TxContextStorage;

mod dispatch;

#[cfg(feature = "revm")]
mod precompile;
#[cfg(feature = "revm")]
pub use precompile::TxContext;
