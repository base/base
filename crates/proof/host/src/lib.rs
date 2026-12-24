#![doc = include_str!("../README.md")]

mod error;
pub use error::{HostError, Result};

mod config;
pub use config::{HostConfig, HostProviders, ProverConfig};

mod host;
pub use host::Host;

mod server;
pub use server::PreimageServer;

mod handler;
pub use handler::{PAYLOAD_WITNESS_RPC_TIMEOUT, handle_hint, parse_blob_hint};

mod kv;
pub use kv::{
    BootKeyValueStore, KeyValueStore, MemoryKeyValueStore, SharedKeyValueStore, store_ordered_trie,
};

mod recording;
pub use recording::RecordingOracle;

mod backend;
pub use backend::OnlineHostBackend;

mod metrics;
#[cfg(feature = "metrics")]
pub use metrics::ProofGuard;
pub use metrics::{Metrics, NoopProofGuard};

mod service;
pub use service::{BackendError, ProofRunner, ProverError};
