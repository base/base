//! What an ingress is started with.

use core::time::Duration;
use std::net::SocketAddr;

use base_mempool_check::ValiditySignatureMode;
use base_mempool_rpc::{LEADER_POLL_INTERVAL, REQUEST_TIMEOUT};
use url::Url;

/// What an ingress is started with.
#[derive(Debug, Clone)]
pub struct IngressConfig {
    /// The chain transactions must be signed for.
    pub chain_id: u64,
    /// Where the JSON-RPC server listens.
    pub listen: SocketAddr,
    /// The replica RPCs of the replicas that may lead: the sequencers. The first one to answer a
    /// batch as the leader gives the user its verdict.
    pub sequencers: Vec<Url>,
    /// The replica RPCs of the shadow builders, the replicas that never lead: they get
    /// every transaction but cannot answer users even if they report themselves as leaders.
    pub shadow_builders: Vec<Url>,
    /// How the signature over validity predicates is checked. The replicas trust what the ingress
    /// sends, so this is the only place it is verified.
    pub signature_mode: ValiditySignatureMode,
    /// Timeouts and the outbox bound.
    pub limits: Limits,
}

/// Timeouts and the outbox bound. Constants in production; tests shorten them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Longest one call to a replica may take.
    pub request: Duration,
    /// How long a replica may go without a call: an idle replica gets an empty batch, which keeps
    /// the leader known and carries a pending gap flag to it. In production,
    /// [`LEADER_POLL_INTERVAL`], the pace at which a replica learns whether its sequencer leads.
    pub ping: Duration,
    /// Bytes of transactions waiting for one replica. A transaction that would go over is dropped
    /// for that replica, which then reloads the other replicas' pools.
    pub outbox_bytes: usize,
}

impl Limits {
    /// The production limits.
    pub const DEFAULT: Self = Self {
        request: REQUEST_TIMEOUT,
        ping: LEADER_POLL_INTERVAL,
        outbox_bytes: 64 * 1024 * 1024,
    };
}

impl Default for Limits {
    fn default() -> Self {
        Self::DEFAULT
    }
}
