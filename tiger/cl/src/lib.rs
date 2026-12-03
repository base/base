#![doc = include_str!("../README.md")]

mod engine;
pub use engine::{Engine, EngineError};

mod http;
pub use http::{X25519MlKem768, tls_config};

mod l1;
pub use l1::{
    Beacon, BeaconError, BlockTag, L1_RPC_TIMEOUT, L1Block, L1Client, L1Error, Prefetched, Prefetcher,
    blob_versioned_hash,
};

mod derive;
pub use derive::{
    BeaconBlobProvider, Derivation, DerivationStats, EngineL2Provider, L1ChainProvider, L1Config,
    L2ProviderError, block_on,
};

mod l2;
pub use l2::{L2BlockId, L2Error, RpcBlock, block as l2_block, block_info as l2_block_info};

mod attributes_match;
pub use attributes_match::{Mismatch, check as check_attributes};

mod engine_driver;
pub use engine_driver::{
    EngineDriver, EngineState, INVALID_FORKCHOICE_STATE, InsertError, L1Blocks, L1Label, MAX_REORG_SEQ_WINDOWS, Safety, Severity,
    SyncState, SyncUpdate, TEMPORARY_RETRY_PAUSE, Task, TaskError,
};

mod libp2p;
pub use libp2p::{
    Identify, Libp2p, Libp2pArgs, Libp2pConfig, Libp2pControl, Libp2pLocal, Libp2pMessage, Libp2pPeer,
    Libp2pPeerId, Libp2pStatus, MessageId, ScoreLevel,
};

mod safedb;
pub use safedb::{FileFaults, RECORD_LEN, SafeDb, SafeHeadEntry};

mod derivation_actor;
pub use derivation_actor::{DerivationActor, DerivationOutput, DerivationState, DerivationUpdate, L2Finalizer, Pipeline};

mod gossip;
pub use gossip::{
    BLOCK_TOPICS, BlockValidator, Gossip, GossipArgs, GossipNode, Input as GossipInput, MAX_GOSSIP_SIZE,
    PeerLimits, Report as GossipReport, SeenBlocks, Tp2pArgs, Tp2pConfig, Tp2pMode, Tp2pPeer,
    Transport, Validated, Verdict, gossipsub_message_id,
};

#[cfg(test)]
pub mod test_utils;

#[cfg(feature = "diff-adapter")]
mod adapter;
#[cfg(feature = "diff-adapter")]
mod derive_adapter;
#[cfg(feature = "diff-adapter")]
pub use adapter::Adapter;
#[cfg(feature = "diff-adapter")]
pub use libp2p::Libp2pAdapter;

mod driver;
pub use driver::{Driver, Event, Heads};

mod upgrade_signal;
pub use upgrade_signal::{
    HALT_LEAD_POLL_INTERVALS, MAX_SCHEDULE_LENGTH, ReadError, STARTUP_RETRY_INTERVAL, UpgradeSchedule, UpgradeSignal,
    UpgradeSignalArgs, UpgradeSignalMode, UpgradeSignalTag, decode_schedule, node_protocol_version, version_cmp,
};

mod config;
pub use config::{Config, HEAD_POLL_INTERVAL, L1_1, L1_11155111, ROLLUP_8453, ROLLUP_84532, default_finalized_poll_interval};

mod l1_watcher;
pub use l1_watcher::{HEAD_POLL_OFFSET, HEAD_POLL_RETRY, WatcherConfig, next_head_poll, spawn as spawn_l1_watcher};

mod node;
pub use node::{
    BASE_MAINNET_SIGNER, BASE_SEPOLIA_SIGNER, Cl, DEVNET_SIGNER, EVENT_BUFFER, L1_SLOT_SECONDS, STATUS_INTERVAL, UNSAFE_BLOCK_SIGNER_SLOT, genesis_signer,
    resolve_unsafe_signer, run,
};

mod rpc;
pub use rpc::{RpcArgs, RpcHandle, dump, serve};
