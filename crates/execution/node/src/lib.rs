#![doc = include_str!("../README.md")]
#![doc(
    html_logo_url = "https://avatars.githubusercontent.com/u/16627100?s=200&v=4",
    html_favicon_url = "https://avatars.githubusercontent.com/u/16627100?s=200&v=4",
    issue_tracker_base_url = "https://github.com/base/base/issues/"
)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

#[cfg(feature = "test-utils")]
use reth_db_api as _;

/// CLI argument parsing for the Base node.
pub mod args;
pub use args::{
    DEFAULT_PROOFS_HISTORY_WINDOW_BLOCKS, HasRollupArgs, ProofsHistoryDbBackend,
    ProofsHistoryRocksdbArgs, RollupArgs, TxpoolOrdering,
};

/// Exports Base-specific implementations of the [`EngineTypes`](reth_node_api::EngineTypes)
/// trait.
pub mod engine;
pub use engine::BaseEngineTypes;
mod deferred_state_root;
pub use deferred_state_root::{
    BaseDeferredEngineValidatorBuilder, DeferredEngineValidator, DeferredStateRootJob,
    DeferredStateRootPending, DeferredStateRootStaged, DeferredStateRootState,
    DeferredStateRootStrategy,
};

pub mod node;
pub use node::*;

pub mod rpc;
pub use rpc::BaseEngineApiBuilder;

mod storage;
pub use storage::BaseStorage;

pub mod version;
pub use version::CLIENT_NAME;

pub mod proof_history;

/// Helpers for running test node instances.
#[cfg(feature = "test-utils")]
pub mod utils;

#[cfg(feature = "test-utils")]
use reth_tasks as _;
