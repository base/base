//! Network Behaviour Module.

#![expect(
    unreachable_code,
    reason = "libp2p NetworkBehaviour derive emits unreachable calls for Infallible connection_limits events"
)]

use std::{collections::HashSet, convert::Infallible};

use derive_more::Debug;
use libp2p::{
    gossipsub::{
        Config, DataTransform, IdentTopic, MaxCountSubscriptionFilter, Message,
        MessageAuthenticity, RawMessage, TopicHash, WhitelistSubscriptionFilter,
    },
    swarm::NetworkBehaviour,
};
use tracing::info;

use crate::{ConnectionLimitsBehaviour, ConnectionLimitsConfig, Event, GateBehaviour, Handler};

/// Rejects inbound gossipsub messages carrying unexpected protobuf `key` or identity fields.
///
/// `libp2p-gossipsub`'s [`libp2p::gossipsub::ValidationMode::Anonymous`] rejects `signature`,
/// `seqno`, and `from`, but does not inspect `key`. Validating `RawMessage` in
/// [`DataTransform::inbound_transform`] drops messages with an attached `key` before message-ID
/// computation, duplicate-cache insertion, `mcache` storage, or mesh forwarding.
#[derive(Debug, Default, Clone, Copy)]
pub struct AnonymousDataTransform;

impl DataTransform for AnonymousDataTransform {
    fn inbound_transform(&self, raw_message: RawMessage) -> Result<Message, std::io::Error> {
        if raw_message.key.is_some() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "unexpected key field in anonymous gossipsub message",
            ));
        }
        if raw_message.signature.is_some()
            || raw_message.source.is_some()
            || raw_message.sequence_number.is_some()
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "unexpected identity field in anonymous gossipsub message",
            ));
        }
        Ok(Message {
            source: None,
            data: raw_message.data,
            sequence_number: None,
            topic: raw_message.topic,
        })
    }

    fn outbound_transform(
        &self,
        _topic: &TopicHash,
        data: Vec<u8>,
    ) -> Result<Vec<u8>, std::io::Error> {
        Ok(data)
    }
}

/// Filters foreign publishes before gossipsub computes the message ID.
///
/// Use the chain's full topic set, not live subscriptions. A transform error can
/// penalize a peer on a scored topic, so an in-flight block crossing a local
/// topic retirement must still go through ordinary subscription handling.
#[derive(Debug, Clone)]
pub struct BlockTopicTransform {
    /// All topics recognized by the configured handlers, including retired versions.
    pub allowed_topics: HashSet<TopicHash>,
}

impl DataTransform for BlockTopicTransform {
    fn inbound_transform(&self, raw_message: RawMessage) -> Result<Message, std::io::Error> {
        if !self.allowed_topics.contains(&raw_message.topic) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "unknown gossip topic",
            ));
        }
        AnonymousDataTransform.inbound_transform(raw_message)
    }

    fn outbound_transform(
        &self,
        topic: &TopicHash,
        data: Vec<u8>,
    ) -> Result<Vec<u8>, std::io::Error> {
        AnonymousDataTransform.outbound_transform(topic, data)
    }
}

/// An error that can occur when creating a [`Behaviour`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BehaviourError {
    /// The gossipsub behaviour creation failed.
    #[error("gossipsub behaviour creation failed")]
    GossipsubCreationFailed,
    /// Subscription failed.
    #[error("subscription failed")]
    SubscriptionFailed,
    /// Failed to set the peer score on the gossipsub.
    #[error("{0}")]
    PeerScoreFailed(String),
}

/// Specifies the [`NetworkBehaviour`] of the node
#[derive(NetworkBehaviour, Debug)]
#[behaviour(out_event = "Event")]
pub struct Behaviour {
    /// Hooks run in field order. Reject blocked sources and identities before limits.
    #[debug(skip)]
    pub gate: GateBehaviour,
    /// Enforces hard caps for pending and established libp2p connections.
    #[debug(skip)]
    pub connection_limits: ConnectionLimitsBehaviour,
    /// Responds to inbound pings and send outbound pings.
    #[debug(skip)]
    pub ping: libp2p::ping::Behaviour,
    /// Enables gossipsub as the routing layer.
    pub gossipsub: libp2p::gossipsub::Behaviour<
        BlockTopicTransform,
        MaxCountSubscriptionFilter<WhitelistSubscriptionFilter>,
    >,
    /// Enables the identify protocol.
    #[debug(skip)]
    pub identify: libp2p::identify::Behaviour,
}

impl Behaviour {
    /// Configures the swarm behaviors, subscribes to the gossip topics, and returns a new
    /// [`Behaviour`] with the given connection limits and transport admission gate.
    pub fn new(
        public_key: libp2p::identity::PublicKey,
        cfg: Config,
        handlers: &[Box<dyn Handler>],
        connection_limits: ConnectionLimitsConfig,
        gate: GateBehaviour,
    ) -> Result<Self, BehaviourError> {
        let connection_limits = ConnectionLimitsBehaviour::new(connection_limits);
        let ping = libp2p::ping::Behaviour::default();

        // Peers may only advertise our block topics, so they cannot make the node store
        // arbitrary topic names. The count limits keep libp2p's defaults.
        let allowed_topics: HashSet<_> =
            handlers.iter().flat_map(|handler| handler.allowed_topics()).collect();
        let subscription_filter = MaxCountSubscriptionFilter {
            filter: WhitelistSubscriptionFilter(allowed_topics.clone()),
            ..Default::default()
        };
        let mut gossipsub =
            libp2p::gossipsub::Behaviour::new_with_subscription_filter_and_transform(
                MessageAuthenticity::Anonymous,
                cfg,
                subscription_filter,
                BlockTopicTransform { allowed_topics },
            )
            .map_err(|_| BehaviourError::GossipsubCreationFailed)?;

        let identify = libp2p::identify::Behaviour::new(
            libp2p::identify::Config::new(String::new(), public_key)
                .with_agent_version("base".to_string()),
        );

        let subscriptions = handlers
            .iter()
            .flat_map(|handler| {
                handler
                    .topics()
                    .iter()
                    .map(|topic| {
                        let topic = IdentTopic::new(topic.to_string());
                        gossipsub
                            .subscribe(&topic)
                            .map_err(|_| BehaviourError::SubscriptionFailed)?;
                        Ok(topic.to_string())
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Result<Vec<String>, BehaviourError>>()?;

        if !subscriptions.is_empty() {
            info!(target: "gossip", "Subscribed to topics:");
        }
        for topic in subscriptions {
            info!(target: "gossip", topic = %topic, "Subscribed");
        }

        Ok(Self { gate, connection_limits, identify, ping, gossipsub })
    }
}

impl From<Infallible> for Event {
    /// Neither `gate` nor `connection_limits` can emit an [`Event`].
    fn from(value: Infallible) -> Self {
        match value {}
    }
}

#[cfg(test)]
mod tests {
    use alloy_chains::Chain;
    use alloy_primitives::Address;
    use base_common_genesis::{RollupConfig, UpgradeConfig};
    use libp2p::gossipsub::{IdentTopic, TopicHash};

    use super::*;
    use crate::{config, handler::BlockHandler};

    fn test_behaviour(handlers: &[Box<dyn Handler>]) -> Behaviour {
        Behaviour::new(
            libp2p::identity::Keypair::generate_secp256k1().public(),
            config::default_config(),
            handlers,
            ConnectionLimitsConfig::default(),
            GateBehaviour::new(Default::default()),
        )
        .unwrap()
    }

    fn base_mainnet_topics() -> Vec<TopicHash> {
        vec![
            IdentTopic::new("/optimism/8453/0/blocks").hash(),
            IdentTopic::new("/optimism/8453/1/blocks").hash(),
            IdentTopic::new("/optimism/8453/2/blocks").hash(),
            IdentTopic::new("/optimism/8453/3/blocks").hash(),
        ]
    }

    #[test]
    fn test_behaviour_no_handlers() {
        assert_eq!(test_behaviour(&[]).gossipsub.topics().count(), 0);
    }

    #[test]
    fn startup_after_isthmus_only_subscribes_to_v4() {
        let (_, recv) = tokio::sync::watch::channel(Address::ZERO);
        let handler = BlockHandler::new(
            RollupConfig {
                l2_chain_id: Chain::base_mainnet(),
                upgrades: UpgradeConfig { isthmus_time: Some(0), ..Default::default() },
                ..Default::default()
            },
            recv,
        );
        let expected = handler.blocks_v4_topic.hash();
        let behaviour = test_behaviour(&[Box::new(handler)]);
        assert_eq!(behaviour.gossipsub.topics().cloned().collect::<Vec<_>>(), [expected]);
    }

    #[test]
    fn test_behaviour_with_handlers() {
        let (_, recv) = tokio::sync::watch::channel(Address::default());
        let block_handler = BlockHandler::new(
            RollupConfig { l2_chain_id: Chain::base_mainnet(), ..Default::default() },
            recv,
        );
        let behaviour = test_behaviour(&[Box::new(block_handler)]);
        let mut topics = behaviour.gossipsub.topics().cloned().collect::<Vec<TopicHash>>();
        topics.sort();
        assert_eq!(topics, base_mainnet_topics());
    }

    #[test]
    fn inbound_topics_reject_foreign_publishes_but_preserve_retired_versions() {
        let (_, recv) = tokio::sync::watch::channel(Address::ZERO);
        let handler = BlockHandler::new(
            RollupConfig {
                l2_chain_id: Chain::base_mainnet(),
                upgrades: UpgradeConfig { isthmus_time: Some(0), ..Default::default() },
                ..Default::default()
            },
            recv,
        );
        let transform =
            BlockTopicTransform { allowed_topics: handler.allowed_topics().into_iter().collect() };
        let mut raw = RawMessage {
            source: None,
            data: vec![1, 2, 3],
            sequence_number: None,
            topic: TopicHash::from_raw("/optimism/10/3/blocks"),
            signature: None,
            key: None,
            validated: false,
        };
        assert!(transform.inbound_transform(raw.clone()).is_err());
        assert!(!handler.topics().contains(&handler.blocks_v3_topic.hash()));
        for topic in [handler.blocks_v3_topic.hash(), handler.blocks_v4_topic.hash()] {
            raw.topic = topic;
            let msg = transform.inbound_transform(raw.clone()).unwrap();
            assert_eq!(msg.topic, raw.topic);
            assert_eq!(msg.data, raw.data);
        }
        raw.key = Some(vec![1]);
        assert!(transform.inbound_transform(raw).is_err());
    }

    #[test]
    fn anonymous_data_transform_accepts_clean_message_and_rejects_extra_fields() {
        let transform = AnonymousDataTransform;
        let base = RawMessage {
            source: None,
            data: vec![1, 2, 3],
            sequence_number: None,
            topic: TopicHash::from_raw("/optimism/8453/3/blocks"),
            signature: None,
            key: None,
            validated: false,
        };

        let msg = transform.inbound_transform(base.clone()).expect("clean message must pass");
        assert_eq!(msg.data, vec![1, 2, 3]);
        assert!(msg.source.is_none());
        assert!(msg.sequence_number.is_none());

        let with_key = RawMessage { key: Some(vec![0u8; 1024]), ..base.clone() };
        assert!(transform.inbound_transform(with_key).is_err());

        let with_empty_key = RawMessage { key: Some(Vec::new()), ..base.clone() };
        assert!(transform.inbound_transform(with_empty_key).is_err());

        let with_sig = RawMessage { signature: Some(vec![0u8; 64]), ..base.clone() };
        assert!(transform.inbound_transform(with_sig).is_err());

        let with_source = RawMessage { source: Some(libp2p::PeerId::random()), ..base.clone() };
        assert!(transform.inbound_transform(with_source).is_err());

        let with_seq = RawMessage { sequence_number: Some(1), ..base };
        assert!(transform.inbound_transform(with_seq).is_err());
    }
}
