//! Errors when building or configuring the discovery service.

use derive_more::From;
use libp2p::Multiaddr;
use thiserror::Error;

/// An error advertising the TCP port bound by gossip.
#[derive(Debug, Error)]
pub enum AdvertiseTcpPortError {
    /// Gossip did not report a TCP port for the pending ENR field.
    #[error("missing TCP port in gossip listen address: {0}")]
    MissingTcpPort(Multiaddr),
    /// Signing or encoding the updated ENR failed.
    #[error("failed to update the local ENR: {0}")]
    UpdateEnr(#[from] discv5::enr::Error),
}

/// An error that can occur when building the discovery service.
#[derive(Debug, Clone, PartialEq, From, Eq, Error)]
pub enum Discv5BuilderError {
    /// Could not create the discovery service.
    #[error("could not create discovery service: {0}")]
    Discv5CreationFailed(String),
    /// Failed to build the ENR.
    #[error("failed to build ENR")]
    EnrBuildFailed,
}
