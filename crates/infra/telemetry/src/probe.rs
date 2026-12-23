//! Probe outcome and result types shared by the execution-layer `RLPx` and
//! consensus-layer libp2p reachability probers.

use std::{fmt, time::Duration};

use serde::{Deserialize, Serialize};

/// Stable outcome returned by a reachability probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeOutcome {
    /// The peer completed the transport handshake against the expected
    /// identity. For `RLPx` this means TCP and ECIES completed and the peer
    /// answered the devp2p Hello, either with its own Hello or an
    /// authenticated Disconnect. For libp2p this means TCP, Noise, and
    /// multiplexer negotiation completed. A peer that refuses the session
    /// right after the handshake (e.g. at peer capacity) is still reachable;
    /// its probe omits the client version.
    Reachable,
    /// The TCP connection could not be established.
    ConnectionFailed,
    /// The overall probe deadline elapsed.
    TimedOut,
    /// TCP connected, but the transport handshake or peer identity check
    /// failed.
    HandshakeFailed,
}

impl fmt::Display for ProbeOutcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Reachable => "reachable",
            Self::ConnectionFailed => "connection_failed",
            Self::TimedOut => "timed_out",
            Self::HandshakeFailed => "handshake_failed",
        })
    }
}

/// Result produced by a reachability probe whose protocol stages are `S`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeResult<S> {
    /// Stable probe outcome.
    pub outcome: ProbeOutcome,
    /// Protocol stage reached by the probe.
    pub stage: S,
    /// Total probe duration.
    pub elapsed: Duration,
    /// Client version reported by the peer: the devp2p Hello client ID for
    /// `RLPx`, or the identify agent version for libp2p.
    pub client_version: Option<String>,
}
