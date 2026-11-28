use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io,
    sync::{
        Arc,
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError},
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use alloy_primitives::{Address, B256};
use base_common_genesis::RollupConfig;
use base_common_rpc_types_engine::NetworkPayloadEnvelope;
use base_tiger_p2p::{Event, Handle, PeerId, Validation};

use crate::{
    BLOCK_TOPICS, BlockValidator, Libp2p, Libp2pArgs, Libp2pConfig, Libp2pMessage,
    MessageId, Tp2pArgs, Tp2pConfig, Verdict, gossipsub_message_id,
};

/// The gossip flags from the shared argv: `--p2p.*` (libp2p), `--p2p.tp2p*` (tp2p and the
/// transport mode) and `--p2p.disable`.
#[derive(Debug, Clone, Default)]
pub struct GossipArgs {
    /// `--p2p.disable` (op-node's name): no gossip transport at all.
    pub disabled: bool,
    /// tp2p and `--p2p.tp2p off|both|only`.
    pub tp2p: Tp2pArgs,
    /// libp2p.
    pub libp2p: Libp2pArgs,
}

impl GossipArgs {
    /// Parses `flag` if it is a gossip flag, taking its value from `args`; `Ok(false)` for any
    /// other flag.
    pub fn parse_flag(
        &mut self,
        flag: &str,
        args: &mut impl Iterator<Item = String>,
    ) -> Result<bool, String> {
        if flag == "--p2p.disable" {
            self.disabled = true;
            return Ok(true);
        }
        Ok(self.tp2p.parse_flag(flag, args)? || self.libp2p.parse_flag(flag, args)?)
    }

    /// The transports to start for `rollup`: (tp2p, libp2p), each none when off.
    pub fn configs(
        &self,
        rollup: &RollupConfig,
    ) -> Result<(Option<Tp2pConfig>, Option<Libp2pConfig>), String> {
        if self.disabled {
            return Ok((None, None));
        }
        let libp2p = if self.tp2p.mode.libp2p() || self.tp2p.priv_path.is_none() {
            Some(self.libp2p.config(rollup.l2_chain_id.id(), rollup.block_time)?)
        } else {
            None
        };
        let tp2p = self.tp2p.config(libp2p.as_ref().map(|config| config.secret_key))?;
        Ok((tp2p, libp2p.filter(|_| self.tp2p.mode.libp2p())))
    }
}

/// The transport a gossip message arrived on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Transport {
    /// Base mainnet's libp2p gossipsub.
    Libp2p,
    /// tp2p's consensus network.
    Tp2p,
}

impl Transport {
    /// The lowercase name the gossip node prints.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Libp2p => "libp2p",
            Self::Tp2p => "tp2p",
        }
    }
}

/// One validated gossip message, for observers such as `tiger cl-gossip`.
#[derive(Debug, Clone)]
pub struct Report {
    /// Where it arrived.
    pub transport: Transport,
    /// The sender: base58 libp2p peer id or hex tp2p key.
    pub from: String,
    /// The verdict.
    pub verdict: Verdict,
    /// Why (empty on accept).
    pub reason: String,
    /// The gossipsub message id base-consensus computes for its bytes.
    pub msg_id: [u8; 20],
    /// The tp2p message id of the same bytes, on topics tp2p carries.
    pub tp2p_id: Option<[u8; 20]>,
    /// The block hash, on accept.
    pub block_hash: Option<B256>,
    /// Whether it was relayed to the other transport.
    pub relayed: bool,
    /// Whether it was handed to the driver (false for a block already handed over).
    pub delivered: bool,
}

/// What the hub thread acts on.
#[derive(Debug)]
pub enum Input {
    /// A tp2p gossip message.
    Tp2p {
        /// Its tp2p id.
        id: [u8; 20],
        /// Its topic byte.
        topic: u8,
        /// Its bytes.
        data: Vec<u8>,
        /// The sender.
        from: PeerId,
    },
    /// A libp2p gossip message.
    Libp2p(Libp2pMessage),
    /// A new unsafe block signer.
    SetSigner(Address),
    /// A signed payload of our own to publish.
    Publish(Box<NetworkPayloadEnvelope>),
    /// Stop the hub.
    Shutdown,
}

/// The running unsafe block gossip: tp2p and libp2p, each optional, validated as base-consensus
/// does and bridged.
///
/// One hub thread owns a [`BlockValidator`] per transport (each with its own seen blocks, as
/// base-consensus's transports have), answers each transport's validation, and for each accepted
/// block hash, once:
/// - hands the payload to the driver on the bounded channel [`Gossip::start`] returns;
/// - relays the exact gossip bytes to the other transport, unless the sending peer is over its
///   relay rate ([`PeerLimits`]).
///
/// Dropping the [`Gossip`] does not stop it; call [`Gossip::shutdown`].
#[derive(Debug)]
pub struct Gossip {
    /// Inputs to the hub thread; none when no transport runs.
    inbox: Option<SyncSender<Input>>,
    /// The running tp2p node.
    pub tp2p: Option<Handle>,
    /// The running libp2p transport.
    pub libp2p: Option<Libp2p>,
    hub: Option<thread::JoinHandle<()>>,
}

impl Gossip {
    /// Accepted payloads buffered for the driver: about 13 s of 200 ms blocks.
    pub const PAYLOAD_BUFFER: usize = 64;

    /// Inputs buffered for the hub thread.
    pub const INBOX: usize = 1024;

    /// Starts the transports `args` enables for `rollup`, expecting payloads signed by `signer`.
    /// Accepted payloads arrive on the returned receiver. With every transport off, no thread
    /// starts and the receiver never yields.
    pub fn start(
        rollup: Arc<RollupConfig>,
        signer: Address,
        args: &GossipArgs,
    ) -> io::Result<(Self, Receiver<NetworkPayloadEnvelope>)> {
        let (tp2p, libp2p) = args.configs(&rollup).map_err(io::Error::other)?;
        Self::launch(&rollup, signer, tp2p, libp2p, None)
    }

    /// [`Self::start`] with resolved transport configs, and every validated message reported on
    /// `reports` (dropped when full).
    pub fn launch(
        rollup: &RollupConfig,
        signer: Address,
        tp2p: Option<Tp2pConfig>,
        libp2p: Option<Libp2pConfig>,
        reports: Option<SyncSender<Report>>,
    ) -> io::Result<(Self, Receiver<NetworkPayloadEnvelope>)> {
        let (payloads, payload_rx) = mpsc::sync_channel(Self::PAYLOAD_BUFFER);
        if tp2p.is_none() && libp2p.is_none() {
            return Ok((Self { inbox: None, tp2p: None, libp2p: None, hub: None }, payload_rx));
        }
        let (inbox, inbox_rx) = mpsc::sync_channel(Self::INBOX);
        let validator = BlockValidator::new(rollup.clone(), signer);
        let now = unix_ms() / 1_000;

        let tp2p_handle = match tp2p {
            Some(config) => {
                let (handle, events) =
                    base_tiger_p2p::start(config.node_config(rollup), Some(config.listen), false)?;
                let inbox = inbox.clone();
                spawn("tp2p-gossip", move || {
                    // Ends when tp2p stops or the hub does.
                    while let Ok(event) = events.recv() {
                        let Event::Gossip { id, topic, data, from } = event else { continue };
                        if inbox.send(Input::Tp2p { id, topic, data, from }).is_err() {
                            break;
                        }
                    }
                })?;
                Some(handle)
            }
            None => None,
        };
        let libp2p_handle = match libp2p {
            Some(config) => {
                let (handle, messages) = Libp2p::start(config, validator.subscribed_topics(now))?;
                let inbox = inbox.clone();
                spawn("libp2p-gossip", move || {
                    while let Ok(message) = messages.recv() {
                        if inbox.send(Input::Libp2p(message)).is_err() {
                            break;
                        }
                    }
                })?;
                Some(handle)
            }
            None => None,
        };

        let mut hub = Hub {
            tp2p: tp2p_handle.clone().map(|handle| (validator.clone(), handle)),
            libp2p: libp2p_handle.clone().map(|handle| (validator.clone(), handle)),
            topics: validator.subscribed_topics(now),
            block_topics: validator.topics.clone(),
            relayed: SeenBlocks::default(),
            limits: PeerLimits::default(),
            payloads,
            reports,
        };
        let hub = spawn("gossip-hub", move || hub.run(&inbox_rx))?;
        Ok((
            Self { inbox: Some(inbox), tp2p: tp2p_handle, libp2p: libp2p_handle, hub: Some(hub) },
            payload_rx,
        ))
    }

    /// Sets the unsafe block signer both transports' validators expect (the L1 watcher calls it
    /// on SystemConfig `UnsafeBlockSigner` updates).
    pub fn set_unsafe_signer(&self, signer: Address) {
        self.send(Input::SetSigner(signer));
    }

    /// Publishes a payload signed by the unsafe block signer on every running transport, with
    /// the topic and encoding libp2p uses for its timestamp.
    pub fn publish(&self, envelope: NetworkPayloadEnvelope) {
        self.send(Input::Publish(Box::new(envelope)));
    }

    fn send(&self, input: Input) {
        if let Some(inbox) = &self.inbox {
            // Fails only after shutdown.
            let _ = inbox.send(input);
        }
    }

    /// Stops the transports and the hub, and waits for the hub thread.
    pub fn shutdown(&mut self) {
        self.send(Input::Shutdown);
        if let Some(handle) = &self.tp2p {
            handle.shutdown();
        }
        if let Some(handle) = &self.libp2p {
            handle.shutdown();
        }
        if let Some(hub) = self.hub.take() {
            let _ = hub.join();
        }
    }
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> io::Result<thread::JoinHandle<()>> {
    thread::Builder::new().name(name.to_owned()).spawn(f)
}

fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_millis() as u64)
}

/// The hub thread's state.
#[derive(Debug)]
struct Hub {
    tp2p: Option<(BlockValidator, Handle)>,
    libp2p: Option<(BlockValidator, Libp2p)>,
    /// The libp2p topics subscribed to.
    topics: Vec<String>,
    /// Every block topic's libp2p name, by index.
    block_topics: [String; BLOCK_TOPICS],
    relayed: SeenBlocks,
    limits: PeerLimits,
    payloads: SyncSender<NetworkPayloadEnvelope>,
    reports: Option<SyncSender<Report>>,
}

impl Hub {
    fn run(&mut self, inbox: &Receiver<Input>) {
        loop {
            let input = match inbox.recv_timeout(Duration::from_secs(1)) {
                Ok(input) => input,
                Err(RecvTimeoutError::Timeout) => {
                    self.retire_topics(unix_ms() / 1_000);
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => return,
            };
            let now_ms = unix_ms();
            match input {
                Input::Tp2p { id, topic, data, from } => {
                    let sender = alloy_primitives::hex::encode(from);
                    self.received(Transport::Tp2p, MessageId(id), topic.into(), data, (&from, sender), now_ms);
                }
                Input::Libp2p(message) => {
                    let topic = self.libp2p.as_ref().and_then(|(validator, _)| {
                        validator.topic_index(&message.topic)
                    });
                    let topic = topic.unwrap_or(usize::MAX);
                    let from = (message.from.as_bytes(), message.from.to_string());
                    self.received(Transport::Libp2p, message.id, topic, message.data, from, now_ms);
                }
                Input::SetSigner(signer) => {
                    for validator in self.validators() {
                        validator.signer = signer;
                    }
                }
                Input::Publish(envelope) => self.publish(&envelope, now_ms / 1_000),
                Input::Shutdown => return,
            }
        }
    }

    fn validators(&mut self) -> impl Iterator<Item = &mut BlockValidator> {
        let tp2p = self.tp2p.as_mut().map(|(validator, _)| validator);
        tp2p.into_iter().chain(self.libp2p.as_mut().map(|(validator, _)| validator))
    }

    /// Validates a message from `transport` on topic index `topic` (out of range: unknown), sent
    /// by `from` (its bytes and text form),
    /// answers the transport, and on a new accepted block hands it over and relays it.
    fn received(
        &mut self,
        transport: Transport,
        id: MessageId,
        topic: usize,
        data: Vec<u8>,
        (from, sender): (&[u8], String),
        now_ms: u64,
    ) {
        let topic = (topic < BLOCK_TOPICS).then_some(topic);
        let validated = match transport {
            Transport::Tp2p => {
                let Some((validator, handle)) = &mut self.tp2p else { return };
                let validated = validator.validate(topic, &data, now_ms / 1_000);
                handle.validated(id.0, match validated.verdict {
                    Verdict::Accept => Validation::Accept,
                    Verdict::Ignore => Validation::Ignore,
                    Verdict::Reject => Validation::Reject,
                });
                validated
            }
            Transport::Libp2p => {
                let Some((validator, handle)) = &mut self.libp2p else { return };
                let validated = validator.validate(topic, &data, now_ms / 1_000);
                handle.validated(id, validated.verdict);
                validated
            }
        };
        // A tp2p topic byte above 3 has no libp2p topic; base-consensus names it as libp2p would.
        let msg_id = match transport {
            Transport::Libp2p => id.0,
            Transport::Tp2p => gossipsub_message_id(&self.topic_name(topic), &data),
        };
        let mut report = Report {
            transport,
            from: sender,
            verdict: validated.verdict,
            reason: validated.reason,
            msg_id,
            tp2p_id: topic.map(|index| base_tiger_p2p::message_id(index as u8, &data)),
            block_hash: None,
            relayed: false,
            delivered: false,
        };
        if let Some(envelope) = validated.envelope {
            let topic = topic.expect("an accepted message has a block topic");
            let hash = envelope.payload.block_hash();
            report.block_hash = Some(hash);
            if self.relayed.insert(envelope.payload.block_number(), hash) {
                if self.limits.allow(transport, from, now_ms) {
                    report.relayed = self.relay(transport.other(), topic, data);
                }
                report.delivered = self.deliver(envelope);
            }
        }
        if let Some(reports) = &self.reports {
            let _ = reports.try_send(report);
        }
    }

    /// The libp2p topic of a block topic index, `/optimism/{chain}/{index}/blocks`.
    fn topic_name(&self, topic: Option<usize>) -> String {
        topic.map_or_else(String::new, |index| self.block_topics[index].clone())
    }

    /// Sends exact gossip bytes on `to`, if it runs.
    fn relay(&self, to: Transport, topic: usize, data: Vec<u8>) -> bool {
        match to {
            Transport::Tp2p => match &self.tp2p {
                Some((_, handle)) => {
                    handle.publish(topic as u8, data);
                    true
                }
                None => false,
            },
            Transport::Libp2p => match &self.libp2p {
                Some((validator, handle)) => {
                    handle.publish(&validator.topics[topic], data);
                    true
                }
                None => false,
            },
        }
    }

    /// Hands a payload to the driver; a full channel drops it (the driver is behind, and catches
    /// up from L1 or EL sync).
    fn deliver(&self, envelope: NetworkPayloadEnvelope) -> bool {
        match self.payloads.try_send(envelope) {
            Ok(()) => true,
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => false,
        }
    }

    fn publish(&mut self, envelope: &NetworkPayloadEnvelope, now: u64) {
        let Some(validator) = self.validators().next() else { return };
        let (topic, data) = match validator.encode(envelope, now) {
            Ok(encoded) => encoded,
            Err(_) => return,
        };
        self.relayed.insert(envelope.payload.block_number(), envelope.payload.block_hash());
        self.relay(Transport::Tp2p, topic, data.clone());
        self.relay(Transport::Libp2p, topic, data);
    }

    /// Resubscribes libp2p when a topic retires.
    fn retire_topics(&mut self, now: u64) {
        let Some((validator, handle)) = &self.libp2p else { return };
        let topics = validator.subscribed_topics(now);
        if topics != self.topics {
            handle.set_topics(topics.clone());
            self.topics = topics;
        }
    }
}

impl Transport {
    /// The transport a payload from this one is relayed to.
    pub const fn other(self) -> Self {
        match self {
            Self::Libp2p => Self::Tp2p,
            Self::Tp2p => Self::Libp2p,
        }
    }
}

/// Block hashes already handed over and relayed, by height, at most
/// [`BlockValidator::SEEN_HASH_CACHE_SIZE`] heights.
#[derive(Debug, Default)]
pub struct SeenBlocks {
    /// Hashes by height.
    pub heights: BTreeMap<u64, HashSet<B256>>,
}

impl SeenBlocks {
    /// Records a block; false if it was recorded before.
    pub fn insert(&mut self, number: u64, hash: B256) -> bool {
        if !self.heights.entry(number).or_default().insert(hash) {
            return false;
        }
        if self.heights.len() > BlockValidator::SEEN_HASH_CACHE_SIZE {
            self.heights.pop_first();
        }
        true
    }
}

/// Per-peer token buckets bounding how many accepted payloads from one peer are relayed.
///
/// Validation already bounds a peer to sequencer-signed blocks, each hash once and at most
/// [`BlockValidator::MAX_BLOCKS_PER_HEIGHT`] per height; this caps relays per peer per second on
/// top, so no single peer can make this node flood the other network.
#[derive(Debug, Default)]
pub struct PeerLimits {
    /// Tokens (in thousandths) and the last refill time, by transport and peer.
    pub buckets: HashMap<(Transport, Vec<u8>), (u64, u64)>,
}

impl PeerLimits {
    /// Relays a peer may trigger per second on average: twice a 200 ms block time.
    pub const PER_SECOND: u64 = 10;

    /// Relays a peer may trigger in a burst.
    pub const BURST: u64 = 20;

    /// Peers tracked; the one idle longest makes room for a new one.
    pub const MAX_PEERS: usize = 1024;

    /// Takes a token from `peer`'s bucket at `now_ms`; false if it has none.
    pub fn allow(&mut self, transport: Transport, peer: &[u8], now_ms: u64) -> bool {
        let key = (transport, peer.to_vec());
        if !self.buckets.contains_key(&key) && self.buckets.len() >= Self::MAX_PEERS {
            let stalest = self.buckets.iter().min_by_key(|(_, (_, at))| *at).map(|(k, _)| k.clone());
            if let Some(stalest) = stalest {
                self.buckets.remove(&stalest);
            }
        }
        assert!(self.buckets.len() < Self::MAX_PEERS || self.buckets.contains_key(&key));
        let (tokens, at) = self.buckets.entry(key).or_insert((Self::BURST * 1_000, now_ms));
        let refill = now_ms.saturating_sub(*at).saturating_mul(Self::PER_SECOND);
        *tokens = (*tokens + refill).min(Self::BURST * 1_000);
        *at = now_ms;
        if *tokens < 1_000 {
            return false;
        }
        *tokens -= 1_000;
        true
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::{
        Libp2pPeerId,
        test_utils::{SEQUENCER_KEY, address, block, rollup_config, signed},
    };

    const WAIT: Duration = Duration::from_secs(10);

    fn tp2p(secret: u8, bootnodes: Vec<crate::Tp2pPeer>) -> Tp2pConfig {
        Tp2pConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            advertise: None,
            bootnodes,
            trusted: Vec::new(),
            secret: secp256k1::SecretKey::from_byte_array([secret; 32]).unwrap(),
            peers_file: None,
        }
    }

    fn payload(number: u64, secret: [u8; 32]) -> Vec<u8> {
        signed(4, &block(4, number, unix_ms() / 1_000, Vec::new(), 0), secret)
    }

    fn until(mut done: impl FnMut() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < WAIT, "timed out");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn validates_relays_and_hands_over_each_block_once() {
        let rollup = rollup_config(None, None);
        let signer = address(SEQUENCER_KEY);
        let (mut a, a_payloads) =
            Gossip::launch(&rollup, signer, Some(tp2p(1, Vec::new())), None, None).unwrap();
        let a_peer = crate::Tp2pPeer {
            key: secp256k1::PublicKey::from_secret_key_global(
                &secp256k1::SecretKey::from_byte_array([1; 32]).unwrap(),
            ),
            addr: a.tp2p.as_ref().unwrap().local_addr().unwrap(),
        };
        let mut libp2p_args = Libp2pArgs::default();
        let mut none = std::iter::empty();
        for flag in ["--p2p.no-discovery", "--p2p.listen.tcp=0"] {
            assert!(libp2p_args.parse_flag(flag, &mut none).unwrap());
        }
        let libp2p = libp2p_args.config(rollup.l2_chain_id.id(), rollup.block_time).unwrap();
        let (reports, report_rx) = mpsc::sync_channel(64);
        let (mut b, b_payloads) =
            Gossip::launch(&rollup, signer, Some(tp2p(2, vec![a_peer])), Some(libp2p), Some(reports))
                .unwrap();
        until(|| !b.tp2p.as_ref().unwrap().peers().is_empty());
        until(|| !a.tp2p.as_ref().unwrap().peers().is_empty());

        // From libp2p: accepted, handed to b's driver, and relayed as is to tp2p, where a
        // validates the same bytes and hands them to its driver.
        let data = payload(1, SEQUENCER_KEY);
        let topic = "/optimism/8453/3/blocks".to_owned();
        let from = Libp2pPeerId(vec![9; 39]);
        let message = |id: u8, data: &[u8]| {
            Input::Libp2p(Libp2pMessage {
                id: MessageId([id; 20]),
                topic: topic.clone(),
                data: data.to_vec(),
                from: from.clone(),
            })
        };
        b.send(message(1, &data));
        let report = report_rx.recv_timeout(WAIT).unwrap();
        assert_eq!((report.transport, report.verdict), (Transport::Libp2p, Verdict::Accept));
        assert!(report.relayed && report.delivered);
        assert_eq!(report.tp2p_id, Some(base_tiger_p2p::message_id(3, &data)));
        let hash = b_payloads.recv_timeout(WAIT).unwrap().payload.block_hash();
        assert_eq!(report.block_hash, Some(hash));
        assert_eq!(a_payloads.recv_timeout(WAIT).unwrap().payload.block_hash(), hash);

        // The same block again is ignored by validation and not handed over twice.
        b.send(message(2, &data));
        let report = report_rx.recv_timeout(WAIT).unwrap();
        assert_eq!(report.verdict, Verdict::Ignore);
        assert!(!report.delivered && !report.relayed);

        // From tp2p, signed by another key: rejected and not handed over. After a signer update
        // that key's blocks are accepted.
        let other = [8; 32];
        a.tp2p.as_ref().unwrap().publish(3, payload(2, other));
        let report = report_rx.recv_timeout(WAIT).unwrap();
        assert_eq!((report.transport, report.verdict), (Transport::Tp2p, Verdict::Reject));
        assert_eq!(
            report.msg_id,
            gossipsub_message_id("/optimism/8453/3/blocks", &payload(2, other))
        );
        b.set_unsafe_signer(address(other));
        a.tp2p.as_ref().unwrap().publish(3, payload(3, other));
        let report = report_rx.recv_timeout(WAIT).unwrap();
        assert_eq!((report.transport, report.verdict), (Transport::Tp2p, Verdict::Accept));
        assert_eq!(b_payloads.recv_timeout(WAIT).unwrap().payload.block_number(), 3);
        assert!(b_payloads.try_recv().is_err());

        a.shutdown();
        b.shutdown();
    }

    #[test]
    fn disabled_gossip_starts_nothing() {
        let mut args = GossipArgs::default();
        assert!(args.parse_flag("--p2p.disable", &mut std::iter::empty()).unwrap());
        let rollup = Arc::new(rollup_config(None, None));
        let (gossip, payloads) = Gossip::start(rollup, Address::ZERO, &args).unwrap();
        assert!(gossip.inbox.is_none() && gossip.tp2p.is_none() && gossip.libp2p.is_none());
        assert!(gossip.hub.is_none());
        assert!(payloads.try_recv().is_err());
    }

    #[test]
    fn peer_limits_allow_a_burst_then_the_rate() {
        let mut limits = PeerLimits::default();
        for _ in 0..PeerLimits::BURST {
            assert!(limits.allow(Transport::Tp2p, b"a", 1_000));
        }
        assert!(!limits.allow(Transport::Tp2p, b"a", 1_000));
        // Another peer, and the same key on the other transport, have their own buckets.
        assert!(limits.allow(Transport::Tp2p, b"b", 1_000));
        assert!(limits.allow(Transport::Libp2p, b"a", 1_000));
        // 10 per second: one token per 100 ms.
        assert!(!limits.allow(Transport::Tp2p, b"a", 1_099));
        assert!(limits.allow(Transport::Tp2p, b"a", 1_199));
        assert!(!limits.allow(Transport::Tp2p, b"a", 1_199));
    }
}
