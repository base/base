//! The consensus layer's libp2p transport: the subset of libp2p Base's consensus network uses,
//! written in-tree on std threads, so a tiger CL node joins Base mainnet's unsafe-block gossip
//! next to base-consensus and op-node peers.
//!
//! The subset, as base-consensus configures rust-libp2p (`crates/consensus/gossip`,
//! `crates/consensus/peers`, `crates/consensus/disc`): discv5 with the `opstack` ENR entry,
//! TCP, multistream-select 1.0, noise XX with the libp2p handshake payload (secp256k1 identity
//! keys), yamux, identify, ping, and gossipsub v1.2 for the block topics with base-consensus's
//! mesh parameters, message ids and peer scoring.
//!
//! Validation is not done here: every new message goes to the caller as a [`Libp2pMessage`],
//! and stays unforwarded until the caller reports its [`Acceptance`] through
//! [`Libp2p::validated`].

use std::{fmt, net::IpAddr, sync::mpsc, time::Duration};

use secp256k1::SecretKey;

mod args;
pub use args::{Libp2pArgs, ScoreLevel};

mod bootnodes;

/// A resolved libp2p configuration (see [`Libp2pArgs::config`]).
#[derive(Debug, Clone)]
pub struct Libp2pConfig {
    /// The node's secp256k1 identity key (libp2p peer id and discv5 node id).
    pub secret_key: SecretKey,
    /// The L2 chain id: the `opstack` ENR entry and the block topics.
    pub chain_id: u64,
    /// The L2 block time in seconds: the peer score decay interval.
    pub block_time: u64,
    /// The IP libp2p and discv5 bind to.
    pub listen_ip: IpAddr,
    /// The libp2p TCP port (0: any free port).
    pub listen_tcp: u16,
    /// The discv5 UDP port.
    pub listen_udp: u16,
    /// The IP advertised in the ENR, if fixed.
    pub advertise_ip: Option<IpAddr>,
    /// The TCP port advertised in the ENR, if not the listen port.
    pub advertise_tcp: Option<u16>,
    /// The UDP port advertised in the ENR, if not the listen port.
    pub advertise_udp: Option<u16>,
    /// Whether discv5 runs.
    pub discovery: bool,
    /// Bootnodes as ENRs or enodes.
    pub bootnodes: Vec<String>,
    /// Trusted peers as multiaddrs with `/p2p/<id>`, or ENRs.
    pub trusted_peers: Vec<String>,
    /// The established connection cap (`--p2p.peers.hi`).
    pub peers_hi: u32,
    /// The pending outbound dial cap.
    pub max_pending_outgoing: u32,
    /// Gossipsub D.
    pub mesh_d: usize,
    /// Gossipsub D_lo.
    pub mesh_dlo: usize,
    /// Gossipsub D_hi.
    pub mesh_dhi: usize,
    /// Gossipsub D_lazy.
    pub mesh_dlazy: usize,
    /// Publish to every subscribed peer, not only the mesh.
    pub flood_publish: bool,
    /// Peer scoring level.
    pub scoring: ScoreLevel,
    /// Whether the block topics carry topic score parameters.
    pub topic_scoring: bool,
    /// Score threshold and duration of bans, when banning is enabled.
    pub ban: Option<(f64, Duration)>,
}

/// A gossipsub message id: base-consensus's message-id function (20 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MessageId(pub [u8; 20]);

/// A validation verdict, rust-libp2p's `MessageAcceptance`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Acceptance {
    /// Valid: forward it to the mesh.
    Accept,
    /// Drop it without penalty.
    Ignore,
    /// Invalid: drop it and penalize the sender (topic scoring).
    Reject,
}

/// A libp2p peer id: the multihash of the peer's protobuf-encoded public key.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Libp2pPeerId(pub(crate) Vec<u8>);

impl Libp2pPeerId {
    /// The peer id's bytes (its multihash).
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Display for Libp2pPeerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&base58_encode(&self.0))
    }
}

impl fmt::Debug for Libp2pPeerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

const BASE58: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

/// Bitcoin base58, the text form of peer ids.
pub(crate) fn base58_encode(data: &[u8]) -> String {
    let mut digits: Vec<u8> = Vec::with_capacity(data.len() * 138 / 100 + 1);
    for &byte in data {
        let mut carry = byte as u32;
        for digit in &mut digits {
            carry += (*digit as u32) << 8;
            *digit = (carry % 58) as u8;
            carry /= 58;
        }
        while carry > 0 {
            digits.push((carry % 58) as u8);
            carry /= 58;
        }
    }
    let zeros = data.iter().take_while(|b| **b == 0).count();
    let mut out = String::with_capacity(zeros + digits.len());
    out.extend(std::iter::repeat_n('1', zeros));
    out.extend(digits.iter().rev().map(|d| BASE58[*d as usize] as char));
    out
}

/// A new gossip message for the caller to validate.
#[derive(Debug, Clone)]
pub struct Libp2pMessage {
    /// Its gossipsub message id.
    pub id: MessageId,
    /// Its topic, such as `/optimism/8453/3/blocks`.
    pub topic: String,
    /// Its data, exactly as received (snappy-compressed).
    pub data: Vec<u8>,
    /// The peer it came from.
    pub from: Libp2pPeerId,
}

/// A request from a [`Libp2p`] handle to the core thread.
#[derive(Debug)]
enum Command {
    Validated(MessageId, Acceptance),
    Publish(String, Vec<u8>),
    SetTopics(Vec<String>),
    Shutdown,
}

/// A handle to the running libp2p transport.
#[derive(Debug, Clone)]
pub struct Libp2p {
    commands: mpsc::Sender<Command>,
}

impl Libp2p {
    /// Starts the transport subscribed to `topics`. Messages arrive on the returned receiver.
    pub fn start(
        config: Libp2pConfig,
        topics: Vec<String>,
    ) -> std::io::Result<(Self, mpsc::Receiver<Libp2pMessage>)> {
        let (commands, command_rx) = mpsc::channel();
        let (_messages, message_rx) = mpsc::sync_channel(1024);
        let _ = (config, topics);
        std::thread::Builder::new().name("tiger-libp2p".into()).spawn(move || {
            // Skeleton: the gossipsub core thread replaces this loop.
            while let Ok(command) = command_rx.recv() {
                match command {
                    Command::Shutdown => break,
                    Command::Validated(id, verdict) => {
                        let _ = (id, verdict);
                    }
                    Command::Publish(topic, data) => drop((topic, data)),
                    Command::SetTopics(topics) => drop(topics),
                }
            }
        })?;
        Ok((Self { commands }, message_rx))
    }

    /// Reports the verdict on a message received from this transport.
    pub fn validated(&self, id: MessageId, verdict: Acceptance) {
        let _ = self.commands.send(Command::Validated(id, verdict));
    }

    /// Publishes `data` exactly as given on `topic`.
    pub fn publish(&self, topic: &str, data: Vec<u8>) {
        let _ = self.commands.send(Command::Publish(topic.to_string(), data));
    }

    /// Replaces the subscribed topics.
    pub fn set_topics(&self, topics: Vec<String>) {
        let _ = self.commands.send(Command::SetTopics(topics));
    }

    /// Stops the transport's threads.
    pub fn shutdown(&self) {
        let _ = self.commands.send(Command::Shutdown);
    }
}
