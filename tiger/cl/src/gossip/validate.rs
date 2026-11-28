use std::collections::{BTreeMap, HashSet};

use alloy_consensus::Block;
use alloy_eips::eip7685::EMPTY_REQUESTS_HASH;
use alloy_primitives::{Address, B256};
use base_common_consensus::BaseTxEnvelope;
use base_common_genesis::{BaseFeature, RollupConfig};
use base_common_rpc_types_engine::{BaseExecutionPayload, NetworkPayloadEnvelope};
use base_protocol::BaseTimeUpdateTx;
use ring::digest;

/// The largest gossip message, compressed or decompressed (base-consensus `MAX_GOSSIP_SIZE`).
pub const MAX_GOSSIP_SIZE: usize = 10 * (1 << 20);

/// The number of unsafe block topics: payload versions 1 to 4, at indices 0 to 3. A tp2p topic
/// byte is this index.
pub const BLOCK_TOPICS: usize = 4;

/// A gossip verdict, as gossipsub's `MessageAcceptance` and tp2p's `Validation`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Valid: deliver and forward.
    Accept,
    /// Not forwarded, sender not penalized (a block seen before, a retired topic).
    Ignore,
    /// Invalid: not forwarded, sender penalized.
    Reject,
}

impl Verdict {
    /// The lowercase name the diff adapter and the gossip node print.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Accept => "accept",
            Self::Ignore => "ignore",
            Self::Reject => "reject",
        }
    }
}

/// The outcome of validating one gossip message.
#[derive(Debug)]
pub struct Validated {
    /// The verdict.
    pub verdict: Verdict,
    /// Why, in base-consensus's wording; empty on accept.
    pub reason: String,
    /// The decoded payload, on accept only.
    pub envelope: Option<NetworkPayloadEnvelope>,
}

impl Validated {
    fn refuse(verdict: Verdict, reason: String) -> Self {
        Self { verdict, reason, envelope: None }
    }
}

/// Validates unsafe block gossip with base-consensus's `BlockHandler` rules (crate
/// `base-consensus-gossip`, `handler.rs` and `block_validity.rs`), verdict for verdict.
///
/// The one difference is the clock: base-consensus reads the wall clock, while every method here
/// takes `now` (Unix seconds), so the diff adapter can replay a case at its recorded time. Like
/// base-consensus, the timestamp window is in whole seconds even after Denim; Denim's
/// millisecond schedule is checked against the block's own `BaseTime` deposit.
#[derive(Debug, Clone)]
pub struct BlockValidator {
    /// The chain's rollup config: chain id and fork times.
    pub rollup_config: RollupConfig,
    /// The unsafe block signer every payload must be signed by.
    pub signer: Address,
    /// Accepted block hashes by height, at most [`Self::SEEN_HASH_CACHE_SIZE`] heights.
    pub seen_hashes: BTreeMap<u64, HashSet<B256>>,
    /// `/optimism/{chain_id}/{index}/blocks` for each topic index.
    pub topics: [String; BLOCK_TOPICS],
}

impl BlockValidator {
    /// The oldest a block may be, in seconds; also how long a topic stays subscribed after its
    /// successor's fork.
    pub const MAX_BLOCK_AGE: u64 = 60;

    /// How far in the future a block's timestamp may be, in seconds.
    pub const MAX_BLOCK_FUTURE: u64 = 5;

    /// The heights kept in [`Self::seen_hashes`] (op-node's validator LRU size).
    pub const SEEN_HASH_CACHE_SIZE: usize = 1_000;

    /// Distinct blocks accepted per height before further ones are rejected.
    pub const MAX_BLOCKS_PER_HEIGHT: usize = 5;

    /// A validator for `rollup_config`'s chain that expects payloads signed by `signer`.
    pub fn new(rollup_config: RollupConfig, signer: Address) -> Self {
        let chain_id = rollup_config.l2_chain_id.id();
        let topics = std::array::from_fn(|index| format!("/optimism/{chain_id}/{index}/blocks"));
        Self { rollup_config, signer, seen_hashes: BTreeMap::new(), topics }
    }

    /// The index of a libp2p block topic, or none for any other topic.
    pub fn topic_index(&self, topic: &str) -> Option<usize> {
        self.topics.iter().position(|known| known == topic)
    }

    /// The topic index a block with this timestamp is published on.
    pub fn topic_at(&self, timestamp: u64) -> usize {
        let active = |feature| self.rollup_config.is_feature_active_cascading(feature, timestamp);
        if active(BaseFeature::GossipPayloadV4) {
            3
        } else if active(BaseFeature::GossipPayloadV3) {
            2
        } else if active(BaseFeature::GossipPayloadV2) {
            1
        } else {
            0
        }
    }

    /// The first topic index not retired at `now`: older topics can no longer carry a block
    /// inside the timestamp window. Later topics stay subscribed ahead of their forks.
    pub fn first_live_topic(&self, now: u64) -> usize {
        self.topic_at(now.saturating_sub(Self::MAX_BLOCK_AGE))
    }

    /// The libp2p topics to be subscribed to at `now` (base-consensus `topics_at`).
    pub fn subscribed_topics(&self, now: u64) -> Vec<String> {
        self.topics[self.first_live_topic(now)..].to_vec()
    }

    /// Validates a gossip message on topic index `topic` (none: not a block topic) at `now`, and
    /// records an accepted block as seen (base-consensus `BlockHandler::handle`).
    pub fn validate(&mut self, topic: Option<usize>, data: &[u8], now: u64) -> Validated {
        let Some(topic) = topic.filter(|index| *index < BLOCK_TOPICS) else {
            return Validated::refuse(Verdict::Reject, "unknown topic".to_owned());
        };
        if topic < self.first_live_topic(now) {
            return Validated::refuse(Verdict::Ignore, "retired topic".to_owned());
        }
        let decoded = match topic {
            0 => NetworkPayloadEnvelope::decode_v1(data),
            1 => NetworkPayloadEnvelope::decode_v2(data),
            2 => NetworkPayloadEnvelope::decode_v3(data),
            _ => NetworkPayloadEnvelope::decode_v4(data),
        };
        let envelope = match decoded {
            Ok(envelope) => envelope,
            Err(error) => {
                return Validated::refuse(Verdict::Reject, format!("decode: {error}"));
            }
        };
        match self.block_valid(&envelope, now) {
            Ok(()) => Validated {
                verdict: Verdict::Accept,
                reason: String::new(),
                envelope: Some(envelope),
            },
            Err((verdict, reason)) => Validated::refuse(verdict, reason),
        }
    }

    /// base-consensus `validate_block_internal`: the checks in its order, with its error texts.
    fn block_valid(
        &mut self,
        envelope: &NetworkPayloadEnvelope,
        now: u64,
    ) -> Result<(), (Verdict, String)> {
        let reject = |reason: String| (Verdict::Reject, reason);
        let timestamp = envelope.payload.timestamp();
        let is_future = timestamp > now + Self::MAX_BLOCK_FUTURE;
        let is_past = timestamp < now.saturating_sub(Self::MAX_BLOCK_AGE);
        if is_future || is_past {
            return Err(reject(format!(
                "Invalid timestamp. Current: {now}, Received: {timestamp}"
            )));
        }

        // The signature before any block conversion and hashing.
        let message = envelope.payload_hash.signature_message(self.rollup_config.l2_chain_id.id());
        let Ok(signer) = envelope.signature.recover_address_from_prehash(&message) else {
            return Err(reject("Invalid signature.".to_owned()));
        };
        if signer != self.signer {
            return Err(reject(format!(
                "Invalid signer, expected: {}, received: {signer}",
                self.signer
            )));
        }

        let expected = envelope.payload.block_hash();
        let mut block: Block<BaseTxEnvelope> =
            envelope.payload.clone().try_into_block().map_err(|error| reject(error.to_string()))?;
        block.header.parent_beacon_block_root = envelope.parent_beacon_block_root;
        if self.rollup_config.is_feature_active_cascading(BaseFeature::EmptyRequestsHash, timestamp)
        {
            block.header.requests_hash = Some(EMPTY_REQUESTS_HASH);
        }
        let received = block.header.hash_slow();
        if received != expected {
            return Err(reject(format!(
                "Invalid block hash. Expected: {expected}, Received: {received}"
            )));
        }

        self.version_fields_valid(envelope).map_err(|reason| reject(reason.to_owned()))?;

        BaseTimeUpdateTx::validate_block_timestamp(
            &self.rollup_config,
            &block.body.transactions,
            block.header.number,
            block.header.timestamp,
        )
        .map_err(|error| reject(error.to_string()))?;

        let number = envelope.payload.block_number();
        if let Some(seen) = self.seen_hashes.get(&number) {
            if seen.len() >= Self::MAX_BLOCKS_PER_HEIGHT {
                return Err(reject(format!("Too many blocks seen for height {number}")));
            }
            if seen.contains(&expected) {
                return Err((Verdict::Ignore, "Block seen before".to_owned()));
            }
        }
        self.seen_hashes.entry(number).or_default().insert(expected);
        if self.seen_hashes.len() >= Self::SEEN_HASH_CACHE_SIZE {
            self.seen_hashes.pop_first();
        }
        assert!(self.seen_hashes.len() < Self::SEEN_HASH_CACHE_SIZE);
        Ok(())
    }

    /// The per-version field rules (base-consensus `validate_version_specific_payload`). V1 and
    /// V2 rules hold by their SSZ types and by `try_into_block`; V3 and V4 add these.
    fn version_fields_valid(&self, envelope: &NetworkPayloadEnvelope) -> Result<(), &'static str> {
        let payload = match &envelope.payload {
            BaseExecutionPayload::V1(_) | BaseExecutionPayload::V2(_) => return Ok(()),
            BaseExecutionPayload::V3(payload) => payload,
            BaseExecutionPayload::V4(payload) => &payload.payload_inner,
        };
        // Jovian's DA footprint uses blob gas used; before it, it must be zero.
        if !self
            .rollup_config
            .is_feature_active_cascading(BaseFeature::DaFootprint, payload.timestamp())
            && payload.blob_gas_used != 0
        {
            return Err("Payload is on v3+ topic, but has non-zero blob gas used");
        }
        if payload.excess_blob_gas != 0 {
            return Err("Payload is on v3+ topic, but has non-zero excess blob gas");
        }
        if envelope.parent_beacon_block_root.is_none() {
            return Err("Payload is on v3+ topic, but has empty parent beacon root");
        }
        Ok(())
    }

    /// Encodes a signed payload for its topic at `now` (base-consensus `BlockHandler::encode`):
    /// the topic index and the exact gossip bytes. A retired topic is refused.
    pub fn encode(
        &self,
        envelope: &NetworkPayloadEnvelope,
        now: u64,
    ) -> Result<(usize, Vec<u8>), String> {
        let topic = self.topic_at(envelope.payload.timestamp());
        if topic < self.first_live_topic(now) {
            return Err(format!("retired topic {}", self.topics[topic]));
        }
        let encoded = match topic {
            0 => envelope.encode_v1(),
            1 => envelope.encode_v2(),
            2 => envelope.encode_v3(),
            _ => envelope.encode_v4(),
        };
        encoded.map(|data| (topic, data)).map_err(|error| error.to_string())
    }
}

/// The gossipsub message id base-consensus computes for `data` on libp2p topic `topic`
/// (`base-consensus-gossip` `compute_message_id`): SHA-256 of a domain, the topic's length
/// (u64 little-endian), the topic and the decompressed data, truncated to 20 bytes. Data whose
/// snappy preamble is unreadable, declares more than [`MAX_GOSSIP_SIZE`] or fails to decompress
/// is hashed as is under the invalid-snappy domain.
pub fn gossipsub_message_id(topic: &str, data: &[u8]) -> [u8; 20] {
    const DOMAIN_INVALID_SNAPPY: [u8; 4] = [0, 0, 0, 0];
    const DOMAIN_VALID_SNAPPY: [u8; 4] = [1, 0, 0, 0];
    let decompressed = match snap::raw::decompress_len(data) {
        Ok(declared) if declared <= MAX_GOSSIP_SIZE => {
            snap::raw::Decoder::new().decompress_vec(data).ok()
        }
        _ => None,
    };
    let (domain, hashed) = match &decompressed {
        Some(decompressed) => (DOMAIN_VALID_SNAPPY, decompressed.as_slice()),
        None => (DOMAIN_INVALID_SNAPPY, data),
    };
    let mut context = digest::Context::new(&digest::SHA256);
    context.update(&domain);
    context.update(&(topic.len() as u64).to_le_bytes());
    context.update(topic.as_bytes());
    context.update(hashed);
    let mut id = [0u8; 20];
    id.copy_from_slice(&context.finish().as_ref()[..20]);
    id
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{
        SEQUENCER_KEY, address, block, denim_transactions, rollup_config, signed,
    };

    const NOW: u64 = 1_000;

    fn validator(jovian: Option<u64>, denim: Option<u64>) -> BlockValidator {
        BlockValidator::new(rollup_config(jovian, denim), address(SEQUENCER_KEY))
    }

    fn verdict(validator: &mut BlockValidator, topic: usize, data: &[u8], now: u64) -> Verdict {
        validator.validate(Some(topic), data, now).verdict
    }

    #[test]
    fn topics_retire_one_block_age_after_each_fork() {
        let validator = validator(None, None);
        // Canyon at 100, Ecotone at 200, Isthmus at 300: at fork + 59 a pre-fork block is still
        // young enough, at fork + 60 none is.
        for (now, first) in
            [(0, 0), (159, 0), (160, 1), (259, 1), (260, 2), (359, 2), (360, 3), (u64::MAX, 3)]
        {
            assert_eq!(validator.first_live_topic(now), first, "now {now}");
            assert_eq!(validator.subscribed_topics(now), validator.topics[first..], "now {now}");
        }
        assert_eq!(validator.topics[3], "/optimism/8453/3/blocks");
        assert_eq!(validator.topic_index("/optimism/8453/3/blocks"), Some(3));
        assert_eq!(validator.topic_index("/optimism/8453/4/blocks"), None);
        assert_eq!(validator.topic_index("/optimism/10/3/blocks"), None);
    }

    #[test]
    fn unknown_topics_reject_and_retired_topics_ignore_before_decoding() {
        let mut validator = validator(None, None);
        // Undecodable data would be rejected if it were decoded.
        assert_eq!(validator.validate(None, &[0xff], NOW).verdict, Verdict::Reject);
        assert_eq!(validator.validate(Some(4), &[0xff], NOW).verdict, Verdict::Reject);
        for topic in 0..3 {
            assert_eq!(verdict(&mut validator, topic, &[0xff], NOW), Verdict::Ignore);
        }
        assert_eq!(verdict(&mut validator, 3, &[0xff], NOW), Verdict::Reject);
    }

    #[test]
    fn accepts_once_then_ignores_and_caps_distinct_blocks_per_height() {
        let mut validator = validator(None, None);
        let first = signed(4, &block(4, 9, NOW, Vec::new(), 0), SEQUENCER_KEY);
        let accepted = validator.validate(Some(3), &first, NOW);
        assert_eq!(accepted.verdict, Verdict::Accept);
        assert_eq!(accepted.envelope.unwrap().payload.block_number(), 9);
        assert_eq!(verdict(&mut validator, 3, &first, NOW), Verdict::Ignore);
        for extra in 1..5 {
            let other = signed(4, &block(4, 9, NOW, Vec::new(), extra), SEQUENCER_KEY);
            assert_eq!(verdict(&mut validator, 3, &other, NOW), Verdict::Accept, "block {extra}");
        }
        // Five distinct blocks at height 9 were accepted: a sixth is rejected, and so is a
        // replay of the first, since the height limit is checked before the seen set.
        let sixth = signed(4, &block(4, 9, NOW, Vec::new(), 5), SEQUENCER_KEY);
        assert_eq!(verdict(&mut validator, 3, &sixth, NOW), Verdict::Reject);
        assert_eq!(verdict(&mut validator, 3, &first, NOW), Verdict::Reject);
        let next = signed(4, &block(4, 10, NOW, Vec::new(), 5), SEQUENCER_KEY);
        assert_eq!(verdict(&mut validator, 3, &next, NOW), Verdict::Accept);
    }

    #[test]
    fn timestamp_window_is_sixty_seconds_back_and_five_ahead() {
        for (timestamp, expected) in [
            (NOW - 61, Verdict::Reject),
            (NOW - 60, Verdict::Accept),
            (NOW + 5, Verdict::Accept),
            (NOW + 6, Verdict::Reject),
        ] {
            let mut validator = validator(None, None);
            let data = signed(4, &block(4, 1, timestamp, Vec::new(), 0), SEQUENCER_KEY);
            assert_eq!(verdict(&mut validator, 3, &data, NOW), expected, "timestamp {timestamp}");
        }
    }

    #[test]
    fn rejects_other_signers_bad_hashes_and_wrong_versions() {
        let mut validator = validator(None, None);
        let forged = signed(4, &block(4, 1, NOW, Vec::new(), 0), [8; 32]);
        let refused = validator.validate(Some(3), &forged, NOW);
        assert_eq!(refused.verdict, Verdict::Reject);
        assert!(refused.reason.starts_with("Invalid signer"), "{}", refused.reason);

        // A header field outside the payload changes the hash `from_block_slow` stamps in, so
        // the block the validator rebuilds no longer matches it.
        let mut bad = block(4, 1, NOW, Vec::new(), 0);
        bad.header.requests_hash = None;
        let refused = validator.validate(Some(3), &signed(4, &bad, SEQUENCER_KEY), NOW);
        assert!(refused.reason.starts_with("Invalid block hash"), "{}", refused.reason);

        // A V3 payload on the V4 topic does not decode.
        let v3 = signed(3, &block(3, 1, NOW, Vec::new(), 0), SEQUENCER_KEY);
        assert_eq!(verdict(&mut validator, 3, &v3, NOW), Verdict::Reject);
    }

    #[test]
    fn blob_gas_used_is_allowed_only_from_jovian() {
        let mut with_blob_gas = block(4, 1, NOW, Vec::new(), 0);
        with_blob_gas.header.blob_gas_used = Some(1);
        let data = signed(4, &with_blob_gas, SEQUENCER_KEY);
        let refused = validator(None, None).validate(Some(3), &data, NOW);
        assert_eq!(refused.reason, "Payload is on v3+ topic, but has non-zero blob gas used");
        assert_eq!(verdict(&mut validator(Some(NOW), None), 3, &data, NOW), Verdict::Accept);

        let mut with_excess = block(4, 1, NOW, Vec::new(), 0);
        with_excess.header.excess_blob_gas = Some(1);
        let data = signed(4, &with_excess, SEQUENCER_KEY);
        assert_eq!(verdict(&mut validator(Some(NOW), None), 3, &data, NOW), Verdict::Reject);
    }

    #[test]
    fn denim_blocks_must_follow_the_millisecond_schedule() {
        // Genesis 2 s before Denim with 2 s blocks: block 1 is the first Denim block, and from
        // there blocks come every 200 ms (base-consensus's `denim_schedules_are_checked...`).
        let activation = NOW;
        let mut config = rollup_config(Some(0), Some(activation));
        config.genesis.l2_time = activation - 2;
        for (number, timestamp, millis, expected) in [
            (1, activation, 0, Verdict::Accept),
            (2, activation, 200, Verdict::Accept),
            (5, activation, 800, Verdict::Accept),
            (6, activation + 1, 0, Verdict::Accept),
            (2, activation + 1, 200, Verdict::Reject),
            (2, activation, 400, Verdict::Reject),
        ] {
            let mut validator = BlockValidator::new(config.clone(), address(SEQUENCER_KEY));
            let block = block(4, number, timestamp, denim_transactions(number, millis), 0);
            let data = signed(4, &block, SEQUENCER_KEY);
            assert_eq!(
                verdict(&mut validator, 3, &data, NOW),
                expected,
                "block {number} at {timestamp}.{millis:03}"
            );
        }
    }

    #[test]
    fn message_id_matches_base_consensus() {
        let compressed = snap::raw::Encoder::new().compress_vec(&[1, 2, 3, 4, 5]).unwrap();
        // base-consensus-gossip's golden vector (`test_compute_message_id_matches_op_reference_golden`).
        assert_eq!(
            gossipsub_message_id("test", &compressed),
            [
                0xad, 0xbe, 0x54, 0x7b, 0x27, 0xf4, 0x12, 0x94, 0xa0, 0x8a, 0x09, 0x21, 0x0a, 0x5e,
                0x85, 0x31, 0xe8, 0x3c, 0xdc, 0x16,
            ]
        );
        // Invalid snappy hashes the raw bytes under domain zero.
        let mut context = digest::Context::new(&digest::SHA256);
        context.update(&[0, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0]);
        context.update(b"test");
        context.update(&[1, 2, 3, 4, 5]);
        assert_eq!(gossipsub_message_id("test", &[1, 2, 3, 4, 5]), context.finish().as_ref()[..20]);
        // A snappy bomb declaring more than the limit is hashed raw too.
        let bomb = snap::raw::Encoder::new().compress_vec(&vec![0; MAX_GOSSIP_SIZE + 1]).unwrap();
        let mut context = digest::Context::new(&digest::SHA256);
        context.update(&[0, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0]);
        context.update(b"test");
        context.update(&bomb);
        assert_eq!(gossipsub_message_id("test", &bomb), context.finish().as_ref()[..20]);
    }

    #[test]
    fn encodes_for_the_live_topic_and_round_trips() {
        let mut validator = validator(None, None);
        let data = signed(4, &block(4, 3, NOW, Vec::new(), 0), SEQUENCER_KEY);
        let envelope = validator.validate(Some(3), &data, NOW).envelope.unwrap();
        assert_eq!(validator.encode(&envelope, NOW), Ok((3, data)));
    }
}
