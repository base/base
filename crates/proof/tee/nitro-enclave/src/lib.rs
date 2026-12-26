#![doc = include_str!("../README.md")]

mod error;
pub use error::{CryptoError, NitroError, NsmError, ProposalError, Result};

mod oracle;
pub use oracle::{Oracle, ProofOracle};

mod transport;
pub use transport::{Frame, TransportError, TransportResult};

mod crypto;
pub use crypto::{Ecdsa, Signing};

mod nsm;
pub use nsm::NsmSession;

mod stats;
pub use stats::{ConnectionGuard, EnclaveStats, ProveJobGuard, StatsCollector};

mod protocol;
pub use protocol::{EnclaveFailure, EnclaveRequest, EnclaveResponse};

mod handler;
pub use handler::EnclaveHandler;

mod client;
pub use client::{EnclaveClient, EnclaveConnector, EnclaveLinkError};

mod server;
pub use server::Server;

mod runtime;
#[cfg(target_os = "linux")]
pub use runtime::NitroEnclave;
pub use runtime::{
    ACCEPT_ERROR_BACKOFF, ConnectionAcceptor, MAX_CONCURRENT_CONNECTIONS,
    MAX_CONSECUTIVE_ACCEPT_ERRORS, PeerAddr, VSOCK_PORT,
};
