#![doc = include_str!("../README.md")]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![cfg_attr(not(test), no_std)]

extern crate alloc;

#[macro_use]
extern crate tracing;

mod factory;
pub use factory::{BaseEvmFactory, EvmFactory};

mod db;
pub use db::{NoopTrieDBProvider, TrieDB, TrieDBProvider};

mod builder;
pub use builder::{
    BlockBuildingOutcome, ProofBlockState, StatelessL2Builder, compute_receipts_root,
};

mod errors;
pub use errors::{
    Eip1559ValidationError, ExecutorError, ExecutorResult, TrieDBError, TrieDBResult,
};

mod util;

#[cfg(test)]
mod test_fixtures;
#[cfg(test)]
pub use test_fixtures::PreimageProvider;
