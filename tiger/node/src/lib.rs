#![doc = include_str!("../README.md")]

#[cfg(feature = "diff-adapter")]
mod adapter;
#[cfg(feature = "diff-adapter")]
pub use adapter::Adapter;

mod witness;
pub use witness::{
    GenesisAccount, NodeSource, WitnessDb, WitnessError, WitnessNodes, WitnessState,
    build_state, storage_root,
};

mod exec;
pub use exec::{BlockExecution, Built, Executed, Validated};

mod genesis;
pub use genesis::{Genesis, genesis_changes};

mod bench;
pub use bench::run as bench;

#[cfg(feature = "kv")]
mod kv;
#[cfg(feature = "kv")]
pub use kv::{Kv, KvTxn, MemKv, MemTxn, run as kv};
#[cfg(feature = "kv")]
mod fdb;
#[cfg(feature = "kv")]
pub use fdb::{Fdb, FdbTxn};

mod exec_cache;
pub use exec_cache::ExecCache;

mod state;
pub use state::{Misses, NodeDb, NodeState, ParentState, SlotReads, StateReadError, TransactionChanges, block_befores, block_changes};

mod chain;
pub use chain::{
    BLOCK_HASH_WINDOW, Chain, Forkchoice, FoundBlock, MEMORY_BLOCK_BUFFER_TARGET, MemRebuild, PERSISTENCE_BACKPRESSURE_THRESHOLD, PERSISTENCE_THRESHOLD, PersistBatch, Retired, StateParts, StatelessStart,
    StoredBlock, Validation,
};

mod witness_build;
pub use witness_build::{Reads, WitnessCache, WitnessMode, WitnessProofs, build_witness, build_witness_with, witness_headers, decode_witness, encode_witness};

mod upstream;
pub use upstream::{BlockKeys, ExecutionWitness, Upstream, WITNESS_WORKERS, Witnesses};

mod engine;
pub use engine::{EngineState, Imported, Proofs, Version as EngineVersion};

mod prewarm;
pub use prewarm::Prewarm;

mod proofs;
pub use proofs::{PROOFS_HISTORY_WINDOW, no_state};
pub use base_tiger_proofs::PROOFS_BLOCK_CACHE;

mod persist;
pub use persist::Persistence;

mod sync;
pub use sync::{BACKFILL_THRESHOLD, MAX_STATELESS_COMMIT_BLOCKS, STATELESS_COMMIT_BLOCKS, Sync};

#[cfg(feature = "tp2p")]
mod tp2p;
#[cfg(feature = "tp2p")]
pub use tp2p::{ANNOUNCE, CAP_BLOCKS, CAP_WITNESS, Fetcher, GET_BODIES, GET_HEADERS, GET_WITNESS, Tp2p, Tp2pArgs, WitnessSource, parse_peer};

mod node;
pub use node::{Node, RpcError};

mod rpc;
pub use rpc::{RpcConfig, RpcFilters, TracePermits};

#[cfg(feature = "diff-adapter")]
mod trie_mode;
#[cfg(feature = "diff-adapter")]
pub use trie_mode::handle as handle_trie_request;

mod http;
pub use http::{JwtSecret, serve};

mod log;
pub use log::Log;

#[cfg(feature = "edge-coverage")]
mod edges;
#[cfg(feature = "edge-coverage")]
pub use edges::EdgeCounters;
