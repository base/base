#![doc = include_str!("../README.md")]
#![doc(
    html_logo_url = "https://avatars.githubusercontent.com/u/16627100?s=200&v=4",
    html_favicon_url = "https://avatars.githubusercontent.com/u/16627100?s=200&v=4",
    issue_tracker_base_url = "https://github.com/base/base/issues/"
)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

#[macro_use]
extern crate tracing;

mod metrics;
pub use metrics::Metrics;

mod rpc;
pub use rpc::{
    Connectedness, Direction, GossipScores, P2pRpcRequest, PeerCount, PeerDump, PeerInfo,
    PeerScores, PeerStats, ReqRespScores, TopicScores,
};

mod admission;
pub use admission::GateBehaviour;

mod behaviour;
pub use behaviour::{AnonymousDataTransform, Behaviour, BehaviourError, BlockTopicTransform};

mod config;
pub use config::{
    ConnectionLimitsConfig, DEFAULT_MAX_ESTABLISHED_CONNECTIONS,
    DEFAULT_MAX_ESTABLISHED_CONNECTIONS_PER_PEER, DEFAULT_MAX_IDENTIFY_PEERSTORE_PEERS,
    DEFAULT_MAX_PENDING_INCOMING_CONNECTIONS, DEFAULT_MAX_PENDING_OUTGOING_CONNECTIONS,
    DEFAULT_MESH_D, DEFAULT_MESH_DHI, DEFAULT_MESH_DLAZY, DEFAULT_MESH_DLO,
    DEFAULT_PENDING_DIAL_TIMEOUT, GATER_PRUNE_INTERVAL, GLOBAL_VALIDATE_THROTTLE, GOSSIP_HEARTBEAT,
    MAX_GOSSIP_SIZE, MAX_OUTBOUND_QUEUE, MAX_VALIDATE_QUEUE, MIN_GOSSIP_SIZE,
    PEER_SCORE_INSPECT_FREQUENCY, PENDING_DIAL_PRUNE_INTERVAL, SEEN_MESSAGES_TTL,
    TRUSTED_PEER_REDIAL_INTERVAL, default_config, default_config_builder,
};

mod connection_limits;
pub use connection_limits::{
    ConnectionLimitExceeded, ConnectionLimitKind, ConnectionLimitsBehaviour,
};

mod gate;
pub use gate::ConnectionGate;

mod gater;
pub use gater::{ConnectionGater, DialInfo, GaterConfig};

mod socket;
pub use socket::{GatedSocket, SocketGate};

mod transport;
pub use transport::GatedTcp;

mod builder;
pub use builder::GossipDriverBuilder;

mod error;
pub use error::{ConnectionError, GossipDriverBuilderError, HandlerEncodeError, PublishError};

mod event;
pub use event::Event;

mod handler;
pub use handler::{BlockHandler, Handler};

mod driver;
#[cfg(test)]
pub use driver::GossipPair;
pub use driver::{GossipDriver, GossipDriverConfig};

mod block_validity;
pub use block_validity::BlockInvalidError;
#[cfg(test)]
pub use block_validity::tests::*;
