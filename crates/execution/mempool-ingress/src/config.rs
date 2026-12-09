//! What an ingress is started with.

use core::time::Duration;
use std::net::SocketAddr;

use base_mempool_check::ValiditySignatureMode;
use base_mempool_rpc::REQUEST_TIMEOUT;
use url::Url;

/// What an ingress is started with.
#[derive(Debug, Clone)]
pub struct IngressConfig {
    /// The chain transactions must be signed for.
    pub chain_id: u64,
    /// Where the JSON-RPC server listens.
    pub listen: SocketAddr,
    /// The builder RPCs of the copies that may lead: the sequencers. The first one to answer a
    /// batch as the leader gives the user its verdict.
    pub sequencers: Vec<Url>,
    /// The builder RPCs of the copies that only follow (builders that never lead): they get every
    /// transaction, and their verdicts and leader bit are ignored.
    pub observers: Vec<Url>,
    /// How the signature over validity predicates is checked. The copies trust what the ingress
    /// sends, so this is the only place it is verified.
    pub signature_mode: ValiditySignatureMode,
    /// Timeouts and the outbox bound.
    pub limits: Limits,
}

/// Timeouts and the outbox bound. Constants in production; tests shorten them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Longest one call to a copy may take.
    pub request: Duration,
    /// How long a copy may go without a call: an idle copy gets an empty batch, which keeps the
    /// leader known, and a batch whose connection failed is tried again after it. In production,
    /// the pace at which a copy learns whether its sequencer leads, the builder's leadership poll
    /// interval (`SequencerLeadershipConfig::DEFAULT_POLL_INTERVAL`).
    pub ping: Duration,
    /// Bytes of transactions waiting for one copy. A transaction that would go over is dropped
    /// for that copy, which then reloads its peers' pools.
    pub outbox_bytes: usize,
}

impl Limits {
    /// The production limits.
    pub const DEFAULT: Self = Self {
        request: REQUEST_TIMEOUT,
        ping: Duration::from_millis(500),
        outbox_bytes: 64 * 1024 * 1024,
    };
}

impl Default for Limits {
    fn default() -> Self {
        Self::DEFAULT
    }
}
