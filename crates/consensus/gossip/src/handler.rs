//! Block Handler

use std::{
    collections::{BTreeMap, HashSet},
    time::SystemTime,
};

use alloy_primitives::{Address, B256};
use base_common_genesis::{BaseFeature, RollupConfig};
use base_common_rpc_types_engine::{NetworkPayloadEnvelope, PayloadEnvelopeError};
use libp2p::gossipsub::{IdentTopic, Message, MessageAcceptance, TopicHash};
use tokio::sync::watch::Receiver;
use tracing::instrument;

use crate::{HandlerEncodeError, Metrics};

/// Authentication is part of the same gossip message as the signed block.
#[derive(Debug, Clone, Copy)]
pub enum BlockAuth<'a> {
    /// No detached frames.
    None,
    /// One key and signature per detached frame.
    Sigs(&'a [u8]),
}

#[cfg(feature = "devnet-pq")]
impl<'a> BlockAuth<'a> {
    /// Compact gossip carries original signatures only. Ordinary messages retain
    /// their original Snappy encoding for the standard payload decoder.
    pub fn unpack(raw: &'a [u8], decoded: &'a [u8]) -> Option<(&'a [u8], Self)> {
        if decoded.starts_with(b"PQB2") {
            return None;
        }
        let Some(rest) = decoded.strip_prefix(b"PQB1") else {
            return Some((raw, Self::None));
        };
        let (size, rest) = rest.split_first_chunk::<4>()?;
        let (inner, records) = rest.split_at_checked(u32::from_be_bytes(*size) as usize)?;
        (!inner.is_empty() && base_protocol::PqSidecars::valid_length(records.len()))
            .then_some((inner, Self::Sigs(records)))
    }
}

/// This trait defines the functionality required to process incoming messages
/// and determine their acceptance within the network.
///
/// Implementors of this trait can specify how messages are handled and which
/// topics they are interested in.
pub trait Handler: Send {
    /// Manages validation and further processing of messages
    /// This is a stateful method, because the handler needs to keep track of seen hashes.
    fn handle(&mut self, msg: Message) -> (MessageAcceptance, Option<NetworkPayloadEnvelope>);

    /// Specifies which topics the handler is interested in
    fn topics(&self) -> Vec<TopicHash>;
}

/// Responsible for managing blocks received via p2p gossip
#[derive(Debug, Clone)]
pub struct BlockHandler {
    /// The rollup config used to validate the block.
    pub rollup_config: RollupConfig,
    /// A [`Receiver`] to monitor changes to the unsafe block signer.
    pub signer_recv: Receiver<Address>,
    /// The libp2p topic for pre Canyon/Shangai blocks.
    pub blocks_v1_topic: IdentTopic,
    /// The libp2p topic for Canyon/Delta blocks.
    pub blocks_v2_topic: IdentTopic,
    /// The libp2p topic for Ecotone V3 blocks.
    pub blocks_v3_topic: IdentTopic,
    /// The libp2p topic for V4 blocks.
    pub blocks_v4_topic: IdentTopic,
    /// A map of seen block height to block hash set.
    /// This map is pruned when it contains more than [`Self::SEEN_HASH_CACHE_SIZE`] entries.
    pub seen_hashes: BTreeMap<u64, HashSet<B256>>,
}

impl Handler for BlockHandler {
    /// Checks validity of a [`NetworkPayloadEnvelope`] received over P2P gossip.
    /// If valid, sends the [`NetworkPayloadEnvelope`] to the block update channel.
    #[instrument(
        skip_all,
        fields(
            topic = %msg.topic,
            block_hash = tracing::field::Empty,
            block_number = tracing::field::Empty
        )
    )]
    fn handle(&mut self, msg: Message) -> (MessageAcceptance, Option<NetworkPayloadEnvelope>) {
        let decode: fn(&[u8]) -> Result<NetworkPayloadEnvelope, PayloadEnvelopeError> =
            if msg.topic == self.blocks_v1_topic.hash() {
                NetworkPayloadEnvelope::decode_v1
            } else if msg.topic == self.blocks_v2_topic.hash() {
                NetworkPayloadEnvelope::decode_v2
            } else if msg.topic == self.blocks_v3_topic.hash() {
                NetworkPayloadEnvelope::decode_v3
            } else if msg.topic == self.blocks_v4_topic.hash() {
                NetworkPayloadEnvelope::decode_v4
            } else {
                warn!(target: "gossip", topic = ?msg.topic, "Received block with unknown topic");
                return (MessageAcceptance::Reject, None);
            };

        // Do not decompress or SSZ-decode queued messages from a retired topic.
        if !self.topics().contains(&msg.topic) {
            if let Some(version) = self.topic_version(&msg.topic) {
                Metrics::block_topic_blocked_total(version, "inbound").increment(1);
            }
            trace!(target: "gossip", topic = %msg.topic, "Ignoring retired block topic");
            return (MessageAcceptance::Ignore, None);
        }

        let (data, auth) = (msg.data.as_slice(), BlockAuth::None);
        #[cfg(feature = "devnet-pq")]
        let attachment;
        #[cfg(feature = "devnet-pq")]
        let (data, auth) = if self.pq_enabled() && msg.topic == self.blocks_v4_topic.hash() {
            let Ok(len) = snap::raw::decompress_len(data) else {
                return (MessageAcceptance::Reject, None);
            };
            if len > crate::MAX_GOSSIP_SIZE {
                return (MessageAcceptance::Reject, None);
            }
            let Ok(decoded) = snap::raw::Decoder::new().decompress_vec(data) else {
                return (MessageAcceptance::Reject, None);
            };
            attachment = decoded;
            let Some(message) = BlockAuth::unpack(data, &attachment) else {
                return (MessageAcceptance::Reject, None);
            };
            message
        } else {
            (data, auth)
        };
        match decode(data) {
            Ok(envelope) => {
                tracing::Span::current()
                    .record("block_hash", tracing::field::display(envelope.payload.block_hash()));
                tracing::Span::current().record("block_number", envelope.payload.block_number());
                match self.block_valid_with_auth(&envelope, auth) {
                    Ok(()) => (MessageAcceptance::Accept, Some(envelope)),
                    Err(err) => {
                        warn!(target: "gossip", ?err, hash = ?envelope.payload_hash, "Received invalid block");
                        (err.into(), None)
                    }
                }
            }
            Err(err) => {
                warn!(target: "gossip", ?err, "Failed to decode block");
                (MessageAcceptance::Reject, None)
            }
        }
    }

    /// Topics not yet retired according to the local clock and configured forks.
    fn topics(&self) -> Vec<TopicHash> {
        let timestamp =
            SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs();
        self.topics_at(timestamp)
    }
}

impl BlockHandler {
    /// Only the experimental local chain extends unsafe block transport.
    #[cfg(feature = "devnet-pq")]
    pub const fn pq_enabled(&self) -> bool {
        self.rollup_config.l2_chain_id.id() == base_protocol::PqBatch::CHAIN
    }

    /// Maximum age of a gossip block, in seconds.
    ///
    /// Also defines the topic retirement grace period: after a replacement fork
    /// has been active this long, every block from the old version is too old.
    pub const MAX_BLOCK_AGE: u64 = 60;

    /// Returns a bounded version label for a known block topic.
    /// Unknown peer-supplied topics must not become metric labels.
    pub fn topic_version(&self, topic: &TopicHash) -> Option<&'static str> {
        [
            ("v1", &self.blocks_v1_topic),
            ("v2", &self.blocks_v2_topic),
            ("v3", &self.blocks_v3_topic),
            ("v4", &self.blocks_v4_topic),
        ]
        .into_iter()
        .find_map(|(version, known)| (known.hash() == *topic).then_some(version))
    }

    /// Returns the non-retired gossip topics at a local Unix timestamp.
    ///
    /// Future topics remain subscribed ahead of activation so the mesh is ready
    /// for a fork. An old topic retires once it can no longer carry a block in
    /// the accepted timestamp window. This uses the local clock, never a peer's
    /// claimed block timestamp, and respects custom fork configurations.
    pub fn topics_at(&self, timestamp: u64) -> Vec<TopicHash> {
        let oldest_topic = self.topic(timestamp.saturating_sub(Self::MAX_BLOCK_AGE)).hash();
        [
            self.blocks_v1_topic.hash(),
            self.blocks_v2_topic.hash(),
            self.blocks_v3_topic.hash(),
            self.blocks_v4_topic.hash(),
        ]
        .into_iter()
        .skip_while(|topic| *topic != oldest_topic)
        .collect()
    }

    /// Creates a new [`BlockHandler`].
    ///
    /// Requires the chain ID and a receiver channel for the unsafe block signer.
    pub fn new(rollup_config: RollupConfig, signer_recv: Receiver<Address>) -> Self {
        let chain_id = rollup_config.l2_chain_id.id();
        Self {
            rollup_config,
            signer_recv,
            blocks_v1_topic: IdentTopic::new(format!("/optimism/{chain_id}/0/blocks")),
            blocks_v2_topic: IdentTopic::new(format!("/optimism/{chain_id}/1/blocks")),
            blocks_v3_topic: IdentTopic::new(format!("/optimism/{chain_id}/2/blocks")),
            blocks_v4_topic: IdentTopic::new(format!("/optimism/{chain_id}/3/blocks")),
            seen_hashes: BTreeMap::new(),
        }
    }

    /// Returns the topic using the specified timestamp and optional [`RollupConfig`].
    ///
    /// Reference: <https://github.com/ethereum-optimism/optimism/blob/0bc5fe8d16155dc68bcdf1fa5733abc58689a618/op-node/p2p/gossip.go#L604C1-L612C3>
    pub fn topic(&self, timestamp: u64) -> IdentTopic {
        if self.rollup_config.is_feature_active_cascading(BaseFeature::GossipPayloadV4, timestamp) {
            self.blocks_v4_topic.clone()
        } else if self
            .rollup_config
            .is_feature_active_cascading(BaseFeature::GossipPayloadV3, timestamp)
        {
            self.blocks_v3_topic.clone()
        } else if self
            .rollup_config
            .is_feature_active_cascading(BaseFeature::GossipPayloadV2, timestamp)
        {
            self.blocks_v2_topic.clone()
        } else {
            self.blocks_v1_topic.clone()
        }
    }

    /// Encodes a [`NetworkPayloadEnvelope`] into a byte array
    /// based on the specified topic.
    ///
    /// Retired and unknown topics are rejected. Historical payloads can still
    /// be encoded directly through the [`NetworkPayloadEnvelope`] codecs.
    /// The local-clock cutoff applies even before the driver's next subscription
    /// sweep. The driver separately checks subscription state so a clock rollback
    /// cannot re-enable publishing on an already-unsubscribed topic.
    pub fn encode(
        &self,
        topic: IdentTopic,
        envelope: NetworkPayloadEnvelope,
    ) -> Result<Vec<u8>, HandlerEncodeError> {
        if !self.topics().contains(&topic.hash()) {
            if let Some(version) = self.topic_version(&topic.hash()) {
                Metrics::block_topic_blocked_total(version, "outbound").increment(1);
            }
            return Err(HandlerEncodeError::UnknownTopic(topic.hash()));
        }
        let encoded = match topic.hash() {
            hash if hash == self.blocks_v1_topic.hash() => envelope.encode_v1()?,
            hash if hash == self.blocks_v2_topic.hash() => envelope.encode_v2()?,
            hash if hash == self.blocks_v3_topic.hash() => envelope.encode_v3()?,
            hash if hash == self.blocks_v4_topic.hash() => envelope.encode_v4()?,
            hash => return Err(HandlerEncodeError::UnknownTopic(hash)),
        };
        #[cfg(feature = "devnet-pq")]
        if self.pq_enabled()
            && topic.hash() == self.blocks_v4_topic.hash()
            && self.rollup_config.is_zenith_active(envelope.payload.timestamp())
        {
            let ids = envelope
                .payload
                .transactions()
                .iter()
                .filter_map(|raw| base_protocol::PqBatch::transaction(raw).map(|tx| tx.tx_hash()))
                .collect::<Vec<_>>();
            if !ids.is_empty() {
                let records =
                    base_protocol::PqSidecars::local(&ids).ok_or(HandlerEncodeError::Sidecars)?;
                let size = records.iter().map(|bundle| bundle.len()).sum::<usize>();
                let len = 8 + encoded.len() + size;
                if !base_protocol::PqSidecars::valid_length(size) || len > crate::MAX_GOSSIP_SIZE {
                    return Err(HandlerEncodeError::Sidecars);
                }
                let mut data = Vec::with_capacity(len);
                data.extend_from_slice(b"PQB1");
                data.extend_from_slice(&(encoded.len() as u32).to_be_bytes());
                data.extend_from_slice(&encoded);
                for record in records {
                    data.extend_from_slice(&record);
                }
                return snap::raw::Encoder::new()
                    .compress_vec(&data)
                    .map_err(|_| HandlerEncodeError::Sidecars);
            }
        }
        Ok(encoded)
    }
}

#[cfg(test)]
mod tests {
    use alloy_chains::Chain;
    use alloy_consensus::proofs::calculate_transaction_root;
    use alloy_eips::eip7685::EMPTY_REQUESTS_HASH;
    use alloy_primitives::{B256, Signature};
    use alloy_rpc_types_engine::{ExecutionPayloadV2, ExecutionPayloadV3};
    use base_common_consensus::{BaseTxEnvelope, TxDeposit};
    use base_common_genesis::{BaseUpgradeConfig, ChainGenesis, UpgradeConfig};
    use base_common_rpc_types_engine::{BaseExecutionPayload, BaseExecutionPayloadV4, PayloadHash};
    use base_protocol::BaseTimeUpdateTx;
    #[cfg(feature = "metrics")]
    use metrics_exporter_prometheus::PrometheusBuilder;
    use rstest::rstest;

    use super::*;
    use crate::{block_handler, envelope, v2_valid_block, v4_valid_block};

    #[cfg(feature = "devnet-pq")]
    #[test]
    fn gossip_auth_is_one_bounded_attachment() {
        let mut message = b"PQB1\0\0\0\x01x".to_vec();
        assert!(BlockAuth::unpack(&[], &message).is_none());
        message.resize(9 + base_protocol::PqSidecars::SIZE, 0);
        assert!(matches!(BlockAuth::unpack(&[], &message), Some((b"x", BlockAuth::Sigs(_)))));
        message.pop();
        assert!(BlockAuth::unpack(&[], &message).is_none());
        message.push(0);
        message[3] = b'2';
        assert!(BlockAuth::unpack(&[], &message).is_none());
        assert!(matches!(BlockAuth::unpack(b"raw", b"ordinary"), Some((b"raw", BlockAuth::None))));
    }

    #[test]
    fn topics_retire_after_each_forks_gossip_age_window() {
        let (_, signer) = tokio::sync::watch::channel(Address::ZERO);
        let handler = BlockHandler::new(
            RollupConfig {
                upgrades: UpgradeConfig {
                    canyon_time: Some(100),
                    ecotone_time: Some(200),
                    isthmus_time: Some(300),
                    ..Default::default()
                },
                ..Default::default()
            },
            signer,
        );
        let all = [
            handler.blocks_v1_topic.hash(),
            handler.blocks_v2_topic.hash(),
            handler.blocks_v3_topic.hash(),
            handler.blocks_v4_topic.hash(),
        ];

        // At fork + 59, a block from the preceding second is still within the
        // 60-second age window. At fork + 60, every pre-fork block is too old.
        for (timestamp, first_topic) in [
            (0, 0),
            (99, 0),
            (100, 0),
            (159, 0),
            (160, 1),
            (259, 1),
            (260, 2),
            (359, 2),
            (360, 3),
            (u64::MAX, 3),
        ] {
            assert_eq!(handler.topics_at(timestamp), all[first_topic..], "timestamp {timestamp}");
        }
    }

    #[test]
    fn topics_respect_unscheduled_simultaneous_and_genesis_forks() {
        let (_, signer) = tokio::sync::watch::channel(Address::ZERO);
        let mut handler = BlockHandler::new(RollupConfig::default(), signer);
        let all = handler.topics_at(0);
        assert_eq!(all.len(), 4);
        assert_eq!(handler.topics_at(u64::MAX), all);

        // Later forks imply their predecessors, even if the earlier timestamps
        // are omitted by a custom chain configuration.
        handler.rollup_config.upgrades.isthmus_time = Some(100);
        assert_eq!(handler.topics_at(159), all);
        assert_eq!(handler.topics_at(160), [handler.blocks_v4_topic.hash()]);

        handler.rollup_config.upgrades.isthmus_time = Some(0);
        assert_eq!(handler.topics_at(0), [handler.blocks_v4_topic.hash()]);
    }

    #[test]
    fn retired_topics_are_ignored_before_decode() {
        #[cfg(feature = "metrics")]
        let recorder = PrometheusBuilder::new().build_recorder();
        #[cfg(feature = "metrics")]
        let _metrics_guard = metrics::set_default_local_recorder(&recorder);

        let (_, signer) = tokio::sync::watch::channel(Address::ZERO);
        let mut handler = BlockHandler::new(
            RollupConfig {
                upgrades: UpgradeConfig { isthmus_time: Some(0), ..Default::default() },
                ..Default::default()
            },
            signer,
        );

        for topic in [
            handler.blocks_v1_topic.hash(),
            handler.blocks_v2_topic.hash(),
            handler.blocks_v3_topic.hash(),
        ] {
            let message = Message {
                source: None,
                sequence_number: None,
                topic,
                // Invalid Snappy would be rejected, not ignored, if decoded.
                data: vec![0xff],
            };
            assert!(matches!(handler.handle(message), (MessageAcceptance::Ignore, None)));
        }
        for topic in [handler.blocks_v4_topic.hash(), IdentTopic::new("unknown").hash()] {
            let message = Message { source: None, sequence_number: None, topic, data: vec![0xff] };
            assert!(matches!(handler.handle(message), (MessageAcceptance::Reject, None)));
        }
        #[cfg(feature = "metrics")]
        {
            let output = recorder.handle().render();
            for version in ["v1", "v2", "v3"] {
                assert!(output.contains(&format!(
                    "base_node_block_topic_blocked_total{{version=\"{version}\",direction=\"inbound\"}} 1"
                )), "{output}");
            }
            assert!(!output.contains("unknown"), "unknown topics must not create metric labels");
        }
    }

    #[test]
    fn retired_topics_cannot_be_encoded_for_gossip() {
        #[cfg(feature = "metrics")]
        let recorder = PrometheusBuilder::new().build_recorder();
        #[cfg(feature = "metrics")]
        let _metrics_guard = metrics::set_default_local_recorder(&recorder);

        let (_, signer) = tokio::sync::watch::channel(Address::ZERO);
        let handler = BlockHandler::new(
            RollupConfig {
                upgrades: UpgradeConfig { isthmus_time: Some(0), ..Default::default() },
                ..Default::default()
            },
            signer,
        );
        let v2 = ExecutionPayloadV2::from_block_slow(&v2_valid_block());
        let envelope = NetworkPayloadEnvelope {
            payload: BaseExecutionPayload::V2(v2),
            signature: Signature::test_signature(),
            payload_hash: PayloadHash(B256::ZERO),
            parent_beacon_block_root: None,
        };
        assert!(matches!(
            handler.encode(handler.blocks_v2_topic.clone(), envelope),
            Err(HandlerEncodeError::UnknownTopic(topic)) if topic == handler.blocks_v2_topic.hash()
        ));
        #[cfg(feature = "metrics")]
        assert!(recorder.handle().render().contains(
            "base_node_block_topic_blocked_total{version=\"v2\",direction=\"outbound\"} 1"
        ));
    }

    #[test]
    fn denim_schedules_are_checked_before_gossip_acceptance() {
        let template = v4_valid_block();
        let activation = template.header.timestamp;
        let config = RollupConfig {
            l2_chain_id: Chain::base_mainnet(),
            block_time: 2,
            genesis: ChainGenesis { l2_time: activation - 2, ..Default::default() },
            upgrades: UpgradeConfig {
                isthmus_time: Some(0),
                base: BaseUpgradeConfig { denim: Some(activation), ..Default::default() },
                ..Default::default()
            },
            ..Default::default()
        };

        for (number, timestamp, millis, valid) in [
            (0, activation - 2, None, true),
            (1, activation, Some(0), true),
            (2, activation, Some(200), true),
            (3, activation, Some(400), true),
            (4, activation, Some(600), true),
            (5, activation, Some(800), true),
            (6, activation + 1, Some(0), true),
            (2, activation + 1, Some(200), false),
            (2, activation - 1, Some(200), false),
            (2, activation, Some(400), false),
            (1, activation, None, false),
            (2, activation, None, false),
        ] {
            let mut block = template.clone();
            block.header.number = number;
            block.header.timestamp = timestamp;
            block.header.requests_hash = Some(EMPTY_REQUESTS_HASH);
            block.body.transactions = vec![BaseTxEnvelope::from(TxDeposit::default())];
            if let Some(millis) = millis {
                block
                    .body
                    .transactions
                    .push(BaseTimeUpdateTx::new(millis).unwrap().into_deposit_tx(number).into());
            }
            block.header.transactions_root = calculate_transaction_root(&block.body.transactions);

            let envelope = NetworkPayloadEnvelope {
                payload: BaseExecutionPayload::V4(
                    BaseExecutionPayloadV4::from_v3_with_withdrawals_root(
                        ExecutionPayloadV3::from_block_slow(&block),
                        block.header.withdrawals_root.unwrap(),
                    ),
                ),
                signature: Signature::test_signature(),
                payload_hash: PayloadHash(B256::ZERO),
                parent_beacon_block_root: block.header.parent_beacon_block_root,
            };
            let encoded = envelope.encode_v4().unwrap();
            let decoded = NetworkPayloadEnvelope::decode_v4(&encoded).unwrap();
            let msg = decoded.payload_hash.signature_message(config.l2_chain_id.id());
            let signer = decoded.signature.recover_address_from_prehash(&msg).unwrap();
            let (_, signer_recv) = tokio::sync::watch::channel(signer);
            let mut handler = BlockHandler::new(config.clone(), signer_recv);
            let message = Message {
                source: None,
                sequence_number: None,
                topic: handler.blocks_v4_topic.clone().into(),
                data: encoded,
            };

            let (acceptance, forwarded) = handler.handle(message.clone());
            assert!(
                matches!(
                    (valid, acceptance),
                    (true, MessageAcceptance::Accept) | (false, MessageAcceptance::Reject)
                ),
                "block {number}, timestamp {timestamp}, millis {millis:?}"
            );
            assert_eq!(forwarded.is_some(), valid);

            // Only accepted blocks become seen; invalid schedules must remain rejected on replay.
            let (acceptance, forwarded) = handler.handle(message);
            assert!(matches!(
                (valid, acceptance),
                (true, MessageAcceptance::Ignore) | (false, MessageAcceptance::Reject)
            ));
            assert!(forwarded.is_none());
        }
    }

    #[rstest]
    #[case::valid_v2(2, 2, true, MessageAcceptance::Accept)]
    #[case::valid_v3(3, 3, true, MessageAcceptance::Accept)]
    #[case::valid_v4(4, 4, true, MessageAcceptance::Accept)]
    #[case::v2_on_v1_topic(2, 1, true, MessageAcceptance::Reject)]
    #[case::v3_on_v2_topic(3, 2, true, MessageAcceptance::Reject)]
    #[case::v2_on_v3_topic(2, 3, true, MessageAcceptance::Reject)]
    #[case::v4_on_v3_topic(4, 3, true, MessageAcceptance::Reject)]
    #[case::invalid_payload_hash(2, 2, false, MessageAcceptance::Reject)]
    fn test_decode(
        #[case] version: u8,
        #[case] topic_version: usize,
        #[case] use_decoded_signer: bool,
        #[case] expected: MessageAcceptance,
        #[with(version, version == 4 && topic_version == 4)] envelope: NetworkPayloadEnvelope,
        #[from(block_handler)] mut handler: BlockHandler,
    ) {
        if version == 4 && topic_version == 4 {
            handler.rollup_config.upgrades.isthmus_time = Some(0);
        }
        let topics = [
            handler.blocks_v1_topic.hash(),
            handler.blocks_v2_topic.hash(),
            handler.blocks_v3_topic.hash(),
            handler.blocks_v4_topic.hash(),
        ];
        let encoded = handler
            .encode(IdentTopic::new(topics[usize::from(version) - 1].as_str()), envelope)
            .unwrap();
        if use_decoded_signer {
            let decoded = match version {
                2 => NetworkPayloadEnvelope::decode_v2(&encoded),
                3 => NetworkPayloadEnvelope::decode_v3(&encoded),
                4 => NetworkPayloadEnvelope::decode_v4(&encoded),
                _ => unreachable!(),
            }
            .unwrap();
            let msg = decoded.payload_hash.signature_message(8453);
            let signer = decoded.signature.recover_address_from_prehash(&msg).unwrap();
            let (_, unsafe_signer) = tokio::sync::watch::channel(signer);
            handler.signer_recv = unsafe_signer;
        }
        let message = Message {
            source: None,
            sequence_number: None,
            topic: topics[topic_version - 1].clone(),
            data: encoded,
        };
        let (acceptance, envelope) = handler.handle(message);
        assert_eq!(std::mem::discriminant(&acceptance), std::mem::discriminant(&expected));
        assert_eq!(envelope.is_some(), matches!(expected, MessageAcceptance::Accept));
    }
}
