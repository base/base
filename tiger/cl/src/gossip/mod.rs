//! Unsafe block gossip: base-consensus's block validation, the tp2p transport, and the bridge
//! that relays accepted payloads between libp2p and tp2p.

mod validate;
pub use validate::{
    BLOCK_TOPICS, BlockValidator, MAX_GOSSIP_SIZE, Validated, Verdict, gossipsub_message_id,
};
