//! Gossipsub Config

use std::{cell::RefCell, num::NonZeroUsize, time::Duration};

use libp2p::{
    connection_limits::ConnectionLimits,
    gossipsub::{Config, ConfigBuilder, Message, MessageId},
};
use sha2::{Digest, Sha256};
use snap::raw::Decoder;

////////////////////////////////////////////////////////////////////////////////////////////////
// GossipSub Constants
////////////////////////////////////////////////////////////////////////////////////////////////

/// The maximum gossip size.
/// Limits the total size of gossip RPC containers as well as decompressed individual messages.
pub const MAX_GOSSIP_SIZE: usize = 10 * (1 << 20);

/// The minimum gossip size.
/// Used to make sure that there is at least some data to validate the signature against.
pub const MIN_GOSSIP_SIZE: usize = 66;

/// The maximum non-priority outbound queue length per peer.
///
/// `libp2p-gossipsub` 0.50+ places control messages (`GRAFT`, `PRUNE`, `IDONTWANT`) in a separate
/// bounded queue and subscriptions in an unbounded priority queue, so this cap applies only to
/// non-priority entries (published/forwarded blocks, `IHAVE`, `IWANT`). Keeping it small bounds
/// per-peer memory held by stalled readers while still buffering >25 seconds of 200 ms blocks.
pub const MAX_OUTBOUND_QUEUE: usize = 128;

/// The maximum validate queue.
pub const MAX_VALIDATE_QUEUE: usize = 256;

/// The global validate throttle.
pub const GLOBAL_VALIDATE_THROTTLE: usize = 512;

/// The default mesh D.
pub const DEFAULT_MESH_D: usize = 8;

/// The default mesh D low.
pub const DEFAULT_MESH_DLO: usize = 6;

/// The default mesh D high.
pub const DEFAULT_MESH_DHI: usize = 12;

/// The default mesh D lazy.
pub const DEFAULT_MESH_DLAZY: usize = 6;

/// The default maximum number of pending inbound connections.
pub const DEFAULT_MAX_PENDING_INCOMING_CONNECTIONS: u32 = 5;

/// The default maximum number of pending outbound connections.
pub const DEFAULT_MAX_PENDING_OUTGOING_CONNECTIONS: u32 = 16;

/// The default maximum number of established libp2p connections.
pub const DEFAULT_MAX_ESTABLISHED_CONNECTIONS: u32 = 30;

/// The default maximum number of established libp2p connections per peer.
pub const DEFAULT_MAX_ESTABLISHED_CONNECTIONS_PER_PEER: u32 = 1;

/// Domain tag for malformed snappy messages in gossip message IDs.
const DOMAIN_INVALID_SNAPPY: [u8; 4] = [0x0, 0x0, 0x0, 0x0];

/// Domain tag for valid snappy messages in gossip message IDs.
const DOMAIN_VALID_SNAPPY: [u8; 4] = [0x1, 0x0, 0x0, 0x0];

// Larger messages use a temporary buffer so they cannot raise the retained memory per thread.
const MAX_RETAINED_SNAPPY_BYTES: usize = 1 << 20;

thread_local! {
    static MESSAGE_ID_SNAPPY_BUFFER: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// The default maximum number of peers to retain identify metadata for.
pub const DEFAULT_MAX_IDENTIFY_PEERSTORE_PEERS: NonZeroUsize =
    NonZeroUsize::new(1024).expect("default identify peerstore limit must be non-zero");

////////////////////////////////////////////////////////////////////////////////////////////////
// Duration Constants
////////////////////////////////////////////////////////////////////////////////////////////////

/// The gossip heartbeat.
pub const GOSSIP_HEARTBEAT: Duration = Duration::from_millis(500);

/// The seen messages TTL.
/// Limits the duration that message IDs are remembered for gossip deduplication purposes.
pub const SEEN_MESSAGES_TTL: Duration =
    Duration::from_millis(130 * GOSSIP_HEARTBEAT.as_millis() as u64);

/// The peer score inspect frequency.
/// The frequency at which peer scores are inspected.
pub const PEER_SCORE_INSPECT_FREQUENCY: Duration = Duration::from_secs(15);

/// How often the network actor calls [`ConnectionGate::prune`] to drop expired bookkeeping.
pub const GATER_PRUNE_INTERVAL: Duration = Duration::from_secs(60);

/// The default timeout for outbound dials to remain pending before they are aborted.
pub const DEFAULT_PENDING_DIAL_TIMEOUT: Duration = Duration::from_secs(30);

/// How often the network actor aborts outbound dials that exceeded their pending timeout.
pub const PENDING_DIAL_PRUNE_INTERVAL: Duration = Duration::from_secs(5);

/// How often the network actor redials disconnected trusted peers.
pub const TRUSTED_PEER_REDIAL_INTERVAL: Duration = Duration::from_secs(60);

////////////////////////////////////////////////////////////////////////////////////////////////
// Config Building
////////////////////////////////////////////////////////////////////////////////////////////////

/// Connection limits for the libp2p swarm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionLimitsConfig {
    /// Maximum number of pending inbound connections.
    pub max_pending_incoming: u32,
    /// Maximum number of pending outbound connections.
    pub max_pending_outgoing: u32,
    /// Maximum number of established inbound connections.
    pub max_established_incoming: u32,
    /// Maximum number of established outbound connections.
    pub max_established_outgoing: u32,
    /// Maximum number of established connections across all peers and directions.
    pub max_established: u32,
    /// Maximum number of established connections to a single peer.
    pub max_established_per_peer: u32,
}

impl ConnectionLimitsConfig {
    /// Creates a connection limit config using the same cap for inbound, outbound, and total
    /// established connections.
    pub const fn new(max_established: u32) -> Self {
        Self {
            max_pending_incoming: DEFAULT_MAX_PENDING_INCOMING_CONNECTIONS,
            max_pending_outgoing: DEFAULT_MAX_PENDING_OUTGOING_CONNECTIONS,
            max_established_incoming: max_established,
            max_established_outgoing: max_established,
            max_established,
            max_established_per_peer: DEFAULT_MAX_ESTABLISHED_CONNECTIONS_PER_PEER,
        }
    }
}

impl Default for ConnectionLimitsConfig {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_ESTABLISHED_CONNECTIONS)
    }
}

impl From<ConnectionLimitsConfig> for ConnectionLimits {
    fn from(config: ConnectionLimitsConfig) -> Self {
        Self::default()
            .with_max_pending_incoming(Some(config.max_pending_incoming))
            .with_max_pending_outgoing(Some(config.max_pending_outgoing))
            .with_max_established_incoming(Some(config.max_established_incoming))
            .with_max_established_outgoing(Some(config.max_established_outgoing))
            .with_max_established(Some(config.max_established))
            .with_max_established_per_peer(Some(config.max_established_per_peer))
    }
}

/// Builds the default gossipsub configuration.
///
/// Notable defaults:
/// - `flood_publish`: false (call `.flood_publish(true)` on the [`ConfigBuilder`] to enable)
/// - `backoff_slack`: 1 (inherited libp2p default)
/// - heartbeat interval: [`GOSSIP_HEARTBEAT`] (500 ms)
/// - peer exchange is disabled (inherited libp2p default)
/// - maximum gossip message size: [`MAX_GOSSIP_SIZE`] (10 `MiB`)
///
/// # Returns
///
/// A [`ConfigBuilder`] with the default gossipsub configuration already set.
/// Call `.build()` on the returned builder to get the final [`libp2p::gossipsub::Config`].
pub fn default_config_builder() -> ConfigBuilder {
    let mut builder = ConfigBuilder::default();
    builder
        .mesh_n(DEFAULT_MESH_D)
        .mesh_n_low(DEFAULT_MESH_DLO)
        .mesh_n_high(DEFAULT_MESH_DHI)
        .gossip_lazy(DEFAULT_MESH_DLAZY)
        .heartbeat_interval(GOSSIP_HEARTBEAT)
        .fanout_ttl(Duration::from_secs(60))
        .history_length(12)
        .history_gossip(3)
        .flood_publish(false)
        .max_transmit_size(MAX_GOSSIP_SIZE)
        .duplicate_cache_time(Duration::from_secs(120))
        .connection_handler_queue_len(MAX_OUTBOUND_QUEUE)
        .validation_mode(libp2p::gossipsub::ValidationMode::Anonymous)
        .validate_messages()
        .message_id_fn(compute_message_id);

    builder
}

/// Returns the default [Config] for gossipsub.
pub fn default_config() -> Config {
    default_config_builder().build().expect("default gossipsub config must be valid")
}

/// Computes the [`MessageId`] of a `gossipsub` message.
///
/// The message ID is bound to the gossip topic, matching the OP Stack
/// implementation. This prevents the global gossipsub duplicate cache from
/// treating byte-identical payloads on different block-version topics as the
/// same message.
///
/// Reject oversized snappy frames before allocating: `snap::raw::decompress_len`
/// parses only the varu32 preamble and never allocates. Frames whose declared
/// decoded size exceeds [`MAX_GOSSIP_SIZE`] are hashed under the invalid-snappy
/// domain, identical to malformed snappy input. This prevents an anonymous peer
/// from forcing the gossipsub task to allocate hundreds of `MiB` per packet.
fn compute_message_id(msg: &Message) -> MessageId {
    let id = match snap::raw::decompress_len(&msg.data) {
        Ok(declared) if declared > MAX_GOSSIP_SIZE => {
            warn!(target: "cfg", declared, max = MAX_GOSSIP_SIZE, "Rejecting oversized snappy message");
            invalid_snappy_id(msg)
        }
        Ok(declared) => {
            let decode_and_hash = |output: &mut [u8]| {
                Decoder::new()
                    .decompress(&msg.data, output)
                    .map(|written| message_id_hash(msg, &DOMAIN_VALID_SNAPPY, &output[..written]))
            };
            let result = if declared <= MAX_RETAINED_SNAPPY_BYTES {
                MESSAGE_ID_SNAPPY_BUFFER.with(|buffer| {
                    let mut buffer = buffer.borrow_mut();
                    if buffer.len() < declared {
                        // Grow geometrically without exceeding the power-of-two retention limit.
                        buffer.resize(declared.next_power_of_two(), 0);
                    }
                    decode_and_hash(&mut buffer)
                })
            } else {
                decode_and_hash(&mut vec![0; declared])
            };
            result.unwrap_or_else(|_| {
                warn!(target: "cfg", "Failed to decompress message, using invalid snappy");
                invalid_snappy_id(msg)
            })
        }
        Err(_) => {
            warn!(target: "cfg", "Failed to read snappy preamble, using invalid snappy");
            invalid_snappy_id(msg)
        }
    };

    MessageId(id)
}

/// Hash `data` under the invalid-snappy domain tag.
fn invalid_snappy_id(msg: &Message) -> Vec<u8> {
    message_id_hash(msg, &DOMAIN_INVALID_SNAPPY, &msg.data)
}

/// Hashes a gossip message ID preimage.
fn message_id_hash(msg: &Message, domain: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let topic = msg.topic.as_str().as_bytes();
    let topic_len = (topic.len() as u64).to_le_bytes();
    let mut hasher = Sha256::new();
    hasher.update(domain);
    hasher.update(topic_len);
    hasher.update(topic);
    hasher.update(data);

    hasher.finalize()[..20].to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_constructs_default_config() {
        let cfg = default_config();
        assert_eq!(cfg.mesh_n(), DEFAULT_MESH_D);
        assert_eq!(cfg.mesh_n_low(), DEFAULT_MESH_DLO);
        assert_eq!(cfg.mesh_n_high(), DEFAULT_MESH_DHI);
    }

    #[test]
    fn test_constructs_default_connection_limits_config() {
        let cfg = ConnectionLimitsConfig::default();
        assert_eq!(cfg.max_pending_incoming, DEFAULT_MAX_PENDING_INCOMING_CONNECTIONS);
        assert_eq!(cfg.max_pending_outgoing, DEFAULT_MAX_PENDING_OUTGOING_CONNECTIONS);
        assert_eq!(cfg.max_established_incoming, DEFAULT_MAX_ESTABLISHED_CONNECTIONS);
        assert_eq!(cfg.max_established_outgoing, DEFAULT_MAX_ESTABLISHED_CONNECTIONS);
        assert_eq!(cfg.max_established, DEFAULT_MAX_ESTABLISHED_CONNECTIONS);
        assert_eq!(cfg.max_established_per_peer, DEFAULT_MAX_ESTABLISHED_CONNECTIONS_PER_PEER);
    }

    #[test]
    fn test_compute_message_id_invalid_snappy() {
        let msg = Message {
            source: None,
            data: vec![1, 2, 3, 4, 5],
            sequence_number: None,
            topic: libp2p::gossipsub::TopicHash::from_raw("test"),
        };

        let id = compute_message_id(&msg);
        let hashed = message_id_hash(&msg, &DOMAIN_INVALID_SNAPPY, &[1, 2, 3, 4, 5]);
        assert_eq!(id.0, hashed);
    }

    #[test]
    fn test_compute_message_id_valid_snappy() {
        let compressed = snap::raw::Encoder::new().compress_vec(&[1, 2, 3, 4, 5]).unwrap();
        let msg = Message {
            source: None,
            data: compressed,
            sequence_number: None,
            topic: libp2p::gossipsub::TopicHash::from_raw("test"),
        };

        let id = compute_message_id(&msg);
        let hashed = message_id_hash(&msg, &DOMAIN_VALID_SNAPPY, &[1, 2, 3, 4, 5]);
        assert_eq!(id.0, hashed);
    }

    #[test]
    fn test_compute_message_id_matches_op_reference_golden() {
        let compressed = snap::raw::Encoder::new().compress_vec(&[1, 2, 3, 4, 5]).unwrap();
        let msg = Message {
            source: None,
            data: compressed,
            sequence_number: None,
            topic: libp2p::gossipsub::TopicHash::from_raw("test"),
        };

        // SHA256(valid-snappy-domain || topic-len-le || "test" || [1, 2, 3, 4, 5])[:20].
        let expected = [
            0xad, 0xbe, 0x54, 0x7b, 0x27, 0xf4, 0x12, 0x94, 0xa0, 0x8a, 0x09, 0x21, 0x0a, 0x5e,
            0x85, 0x31, 0xe8, 0x3c, 0xdc, 0x16,
        ];

        assert_eq!(compute_message_id(&msg).0, expected);
    }

    #[test]
    fn message_ids_match_decoded_bytes_across_buffer_sizes() {
        let cfg = default_config();
        let mut encoder = snap::raw::Encoder::new();
        for size in [1 << 20, 5, 0, (1 << 20) + 1, 17] {
            let payload = vec![42; size];
            let msg = Message {
                source: None,
                data: encoder.compress_vec(&payload).unwrap(),
                sequence_number: None,
                topic: libp2p::gossipsub::TopicHash::from_raw("test"),
            };
            assert_eq!(
                cfg.message_id(&msg).0,
                message_id_hash(&msg, &DOMAIN_VALID_SNAPPY, &payload)
            );
        }
    }

    #[test]
    fn test_compute_message_id_includes_topic() {
        let compressed = snap::raw::Encoder::new().compress_vec(&[1, 2, 3, 4, 5]).unwrap();
        let msg_v3 = Message {
            source: None,
            data: compressed.clone(),
            sequence_number: None,
            topic: libp2p::gossipsub::TopicHash::from_raw("/optimism/8453/2/blocks"),
        };
        let msg_v4 = Message {
            source: None,
            data: compressed,
            sequence_number: None,
            topic: libp2p::gossipsub::TopicHash::from_raw("/optimism/8453/3/blocks"),
        };

        assert_ne!(compute_message_id(&msg_v3), compute_message_id(&msg_v4));
    }

    #[test]
    fn test_compute_message_id_rejects_oversized_snappy_bomb() {
        let huge = vec![0u8; MAX_GOSSIP_SIZE + 1];
        let bomb = snap::raw::Encoder::new().compress_vec(&huge).unwrap();
        assert!(bomb.len() < MAX_GOSSIP_SIZE, "wire size must pass max_transmit_size");
        assert!(snap::raw::decompress_len(&bomb).unwrap() > MAX_GOSSIP_SIZE);

        let msg = Message {
            source: None,
            data: bomb.clone(),
            sequence_number: None,
            topic: libp2p::gossipsub::TopicHash::from_raw("test"),
        };

        let id = compute_message_id(&msg);
        let expected = message_id_hash(&msg, &DOMAIN_INVALID_SNAPPY, &bomb);
        assert_eq!(id.0, expected, "oversized bomb must hash under the invalid-snappy domain");
    }

    #[test]
    fn default_config_uses_anonymous_validation_mode() {
        let config = default_config();
        assert!(matches!(config.validation_mode(), libp2p::gossipsub::ValidationMode::Anonymous));
    }

    #[test]
    fn default_config_disables_floodsub_and_bounds_outbound_queue() {
        let config = default_config();
        assert!(!config.support_floodsub());
        assert_eq!(config.connection_handler_queue_len(), MAX_OUTBOUND_QUEUE);
        assert_eq!(MAX_OUTBOUND_QUEUE, 128);
    }
}
