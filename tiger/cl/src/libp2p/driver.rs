//! Runs the libp2p transport on std threads: a core thread that owns the gossipsub router,
//! the connection table and discovery; a listener; and per connection a reader (upgrade,
//! decryption, yamux demultiplexing, the stream protocols) and a writer (yamux credit,
//! encryption). Crypto runs on the connection threads.
//!
//! Limits follow base-consensus's connection limits: at most 5 inbound connections upgrading
//! at once, 16 pending dials, `--p2p.peers.hi` established connections, one per peer; plus
//! an upgrade deadline, an idle deadline, 64 inbound streams per connection, and a cap on each
//! peer's queued messages (rust-libp2p's 2,560, counted as slow-peer penalties when full).

use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use alloy_primitives::B256;
use base_tiger_net::{
    DISCV5_PROTOCOL_ID, Discv5, Discv5Config, Enr, NodeRecord, SessionDirection, TableEntry,
};

use super::{
    Command, Libp2pConfig, Libp2pControl, Libp2pLocal, Libp2pMessage, Libp2pPeer, Libp2pPeerId,
    Libp2pStatus, MessageId, ScoreLevel,
    enr::{
        OPSTACK_KEY, check_admissible, dial_target, node_peer_id, opstack_chain_id, opstack_value,
        parse_enr, validate,
    },
    identity::{Keypair, RemoteKey},
    multistream::{self, HEADER, MAX_PROPOSALS, NA, put_message, take_message},
    noise::{self, CipherState, MAX_NOISE_MESSAGE, MAX_PLAINTEXT},
    protobuf::{put_bytes, put_varint, split_frame},
    router::{Class, Output, PeerKind, Router, RouterConfig},
    rpc::Rpc,
    score::{PeerScore, ScoreParams},
    status::{Identify, PEERSTORE_SIZE, in_subnet, node_id},
    yamux::{self, ACK, FIN, HEADER_LEN, Header, INITIAL_WINDOW, RST, SYN, SendStreams},
};

/// The whole upgrade (multistream, noise, multistream) must finish within this.
const UPGRADE_TIMEOUT: Duration = Duration::from_secs(10);
/// A dial must connect within this (base-consensus's pending dial timeout is 30 s).
const DIAL_TIMEOUT: Duration = Duration::from_secs(10);
/// A connection that sends nothing for this long is closed (peers ping every 15 s).
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// How often the writer pings over yamux, keeping idle connections measurable and alive.
const PING_INTERVAL: Duration = Duration::from_secs(15);
/// The first ping, early so the RPC has a latency soon after connecting.
const FIRST_PING: Duration = Duration::from_secs(1);
/// Identify messages longer than this are refused (rust-libp2p's 4096-byte limit).
const MAX_IDENTIFY: usize = 4096 + 10;
/// Inbound connections upgrading at once (base-consensus's `max_pending_incoming`).
const MAX_PENDING_INBOUND: usize = 5;
/// Inbound streams open at once on one connection.
const MAX_INBOUND_STREAMS: usize = 64;
/// rust-libp2p's per-peer queue as base-consensus sizes it (`MAX_OUTBOUND_QUEUE`).
const MAX_QUEUED_MESSAGES: usize = 2560;
/// A connection whose queued outgoing bytes exceed this is closed.
const MAX_QUEUED_BYTES: usize = 128 * 1024 * 1024;
/// Queued publishes and forwards older than these are dropped (rust-libp2p's defaults).
const PUBLISH_QUEUE_DURATION: Duration = Duration::from_secs(5);
const FORWARD_QUEUE_DURATION: Duration = Duration::from_secs(1);
/// The first heartbeat waits this long (rust-libp2p's `heartbeat_initial_delay`).
const HEARTBEAT_INITIAL_DELAY: Duration = Duration::from_secs(5);
/// base-consensus's peer score inspection interval (bans).
const PEER_SCORE_INSPECT_INTERVAL: Duration = Duration::from_secs(15);
/// Redial a disconnected trusted peer this often.
const TRUSTED_REDIAL_INTERVAL: Duration = Duration::from_secs(60);
/// Dials per address within `REDIAL_PERIOD` (`--p2p.redial` 500, `--p2p.redial.period` 60 min).
const MAX_REDIALS: u64 = 500;
const REDIAL_PERIOD: Duration = Duration::from_secs(3600);
/// A peer whose dial or connection failed waits `RETRY_BASE * 2^(failures - 1)` before the
/// next dial, up to `RETRY_MAX`: discovered peers that refuse us (most mainnet peers are full and
/// close at once) are not redialed every second.
const RETRY_BASE: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(640);
/// A connection that lasted this long resets its peer's failures.
const STABLE_CONNECTION: Duration = Duration::from_secs(60);
/// Messages waiting for the application.
const MESSAGE_QUEUE: usize = 1024;
/// Core events waiting (connections block when the core falls behind).
const EVENT_QUEUE: usize = 4096;
const CORE_TICK: Duration = Duration::from_millis(20);

/// The gossipsub protocols, preferred first; floodsub because base-consensus supports it.
const GOSSIP_PROTOCOLS: [(&str, PeerKind); 4] = [
    ("/meshsub/1.2.0", PeerKind::Gossipsubv1_2),
    ("/meshsub/1.1.0", PeerKind::Gossipsubv1_1),
    ("/meshsub/1.0.0", PeerKind::Gossipsub),
    ("/floodsub/1.0.0", PeerKind::Floodsub),
];
const PING_PROTOCOL: &str = "/ipfs/ping/1.0.0";
const IDENTIFY_PROTOCOL: &str = "/ipfs/id/1.0.0";
const PING_SIZE: usize = 32;

type ConnId = u64;

/// What reaches the core thread.
#[derive(Debug)]
pub(super) enum Event {
    Command(Command),
    /// An inbound or outbound connection finished its upgrade.
    Established {
        conn: ConnId,
        peer: Libp2pPeerId,
        addr: SocketAddr,
        outbound: bool,
        writer: WriterHandle,
    },
    /// A connection failed or closed.
    Closed {
        conn: ConnId,
        outbound_dial: Option<Libp2pPeerId>,
        /// Our dial reached another identity: the record we dialed is stale.
        wrong_peer: bool,
        /// Why, for the debug log.
        reason: String,
    },
    /// The gossipsub protocol the peer negotiated.
    Kind {
        conn: ConnId,
        kind: PeerKind,
    },
    /// An RPC from the peer.
    Rpc {
        conn: ConnId,
        rpc: Rpc,
    },
    /// The peer's identify message.
    Identify {
        conn: ConnId,
        identify: Identify,
    },
}

/// What the core sends a connection's writer.
#[derive(Debug)]
enum WriterCmd {
    Open {
        stream: u32,
        flags: u16,
    },
    Data {
        stream: u32,
        data: Vec<u8>,
        fin: bool,
    },
    Credit {
        stream: u32,
        delta: u32,
    },
    Reset {
        stream: u32,
    },
    /// The peer reset the stream: drop what is queued on it.
    Forget {
        stream: u32,
    },
    Frame(Vec<u8>),
    GossipReady {
        stream: u32,
    },
    Gossip {
        data: Vec<u8>,
        class: Class,
        at: Instant,
    },
    Close,
}

/// A handle to one connection's writer.
#[derive(Debug, Clone)]
pub(super) struct WriterHandle {
    tx: mpsc::Sender<WriterCmd>,
    queued: Arc<AtomicUsize>,
    dropped: Arc<AtomicU64>,
    socket: Arc<TcpStream>,
    ping: Arc<PingClock>,
}

/// The connection's yamux ping: when the writer sent the last one, and the last round trip
/// the reader measured from its ACK (nanoseconds since `epoch`; 0 for none).
#[derive(Debug)]
struct PingClock {
    epoch: Instant,
    sent: AtomicU64,
    rtt: AtomicU64,
}

impl PingClock {
    fn latency(&self) -> Option<Duration> {
        let rtt = self.rtt.load(Ordering::Relaxed);
        (rtt != 0).then(|| Duration::from_nanos(rtt))
    }
}

impl WriterHandle {
    fn send(&self, cmd: WriterCmd) {
        let _ = self.tx.send(cmd);
    }

    fn close(&self) {
        self.send(WriterCmd::Close);
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}

/// State shared by the connection threads.
#[derive(Debug)]
struct Shared {
    keypair: Keypair,
    shutdown: AtomicBool,
    pending_inbound: AtomicUsize,
    next_conn: AtomicU64,
    /// The advertised listen address, for identify.
    listen: Option<SocketAddr>,
}

// ---------------------------------------------------------------------------------------------
// The secure channel: noise transport messages over TCP.
// ---------------------------------------------------------------------------------------------

/// The read half of a noise session.
#[derive(Debug)]
struct SecureReader {
    tcp: TcpStream,
    recv: CipherState,
    buf: Vec<u8>,
    pos: usize,
}

impl Read for SecureReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.pos == self.buf.len() {
            let mut frame = noise::read_message(&mut self.tcp)?;
            self.recv.decrypt(&[], &mut frame).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "noise decryption failed")
            })?;
            self.buf = frame;
            self.pos = 0;
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// The write half of a noise session.
#[derive(Debug)]
struct SecureWriter {
    tcp: TcpStream,
    send: CipherState,
}

impl Write for SecureWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let mut framed = Vec::with_capacity(data.len() + data.len() / MAX_PLAINTEXT * 18 + 18);
        for chunk in data.chunks(MAX_PLAINTEXT) {
            let mut frame = chunk.to_vec();
            self.send.encrypt(&[], &mut frame);
            debug_assert!(frame.len() <= MAX_NOISE_MESSAGE);
            framed.extend_from_slice(&(frame.len() as u16).to_be_bytes());
            framed.extend_from_slice(&frame);
        }
        self.tcp.write_all(&framed)?;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.tcp.flush()
    }
}

/// Both halves, for multistream over noise.
struct Secure<'a>(&'a mut SecureReader, &'a mut SecureWriter);

impl Read for Secure<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        self.0.read(out)
    }
}

impl Write for Secure<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.1.write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.1.flush()
    }
}

fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

/// Upgrades a TCP connection: multistream `/noise`, the noise handshake, multistream
/// `/yamux/1.0.0`.
fn upgrade(
    tcp: TcpStream,
    keypair: &Keypair,
    outbound: bool,
) -> io::Result<(SecureReader, SecureWriter, RemoteKey)> {
    tcp.set_read_timeout(Some(UPGRADE_TIMEOUT))?;
    tcp.set_write_timeout(Some(UPGRADE_TIMEOUT))?;
    let mut raw = tcp.try_clone()?;
    if outbound {
        multistream::dialer_select(&mut raw, &["/noise"])?
            .ok_or_else(|| invalid("peer refused noise"))?;
    } else {
        multistream::listener_select(&mut raw, &["/noise"])?;
    }
    let session = noise::handshake(&mut raw, keypair, outbound)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let mut reader =
        SecureReader { tcp: tcp.try_clone()?, recv: session.recv, buf: Vec::new(), pos: 0 };
    let mut writer = SecureWriter { tcp, send: session.send };
    {
        let mut secure = Secure(&mut reader, &mut writer);
        if outbound {
            multistream::dialer_select(&mut secure, &["/yamux/1.0.0"])?
                .ok_or_else(|| invalid("peer refused yamux"))?;
        } else {
            multistream::listener_select(&mut secure, &["/yamux/1.0.0"])?;
        }
    }
    reader.tcp.set_read_timeout(Some(IDLE_TIMEOUT))?;
    writer.tcp.set_write_timeout(Some(IDLE_TIMEOUT))?;
    Ok((reader, writer, session.remote))
}

// ---------------------------------------------------------------------------------------------
// The writer thread.
// ---------------------------------------------------------------------------------------------

fn run_writer(
    mut writer: SecureWriter,
    rx: mpsc::Receiver<WriterCmd>,
    queued: Arc<AtomicUsize>,
    dropped: Arc<AtomicU64>,
    ping: Arc<PingClock>,
) {
    let mut streams = SendStreams::default();
    let mut gossip_stream: Option<u32> = None;
    let mut pending_gossip: VecDeque<(Vec<u8>, Class, Instant)> = VecDeque::new();
    let mut out = Vec::new();
    let mut next_ping = Instant::now() + FIRST_PING;
    let mut ping_id = 0u32;
    'outer: loop {
        let first = match rx.recv_timeout(next_ping.saturating_duration_since(Instant::now())) {
            Ok(cmd) => Some(cmd),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if Instant::now() >= next_ping {
            ping_id = ping_id.wrapping_add(1);
            yamux::put_control(&mut out, yamux::TYPE_PING, SYN, 0, ping_id);
            ping.sent.store(ping.epoch.elapsed().as_nanos() as u64, Ordering::Relaxed);
            next_ping = Instant::now() + PING_INTERVAL;
        }
        let mut cmd = first;
        while let Some(c) = cmd.take() {
            match c {
                WriterCmd::Open { stream, flags } => streams.open(stream, flags),
                WriterCmd::Data { stream, data, fin } => streams.push(stream, &data, fin),
                WriterCmd::Credit { stream, delta } => streams.credit(stream, delta),
                WriterCmd::Reset { stream } => {
                    streams.close(stream);
                    yamux::put_control(&mut out, yamux::TYPE_WINDOW_UPDATE, RST, stream, 0);
                }
                WriterCmd::Forget { stream } => {
                    streams.close(stream);
                    if gossip_stream == Some(stream) {
                        gossip_stream = None;
                    }
                }
                WriterCmd::Frame(frame) => out.extend_from_slice(&frame),
                WriterCmd::GossipReady { stream } => {
                    gossip_stream = Some(stream);
                    for (data, class, at) in pending_gossip.drain(..) {
                        push_gossip(&mut streams, stream, data, class, at, &queued, &dropped);
                    }
                }
                WriterCmd::Gossip { data, class, at } => match gossip_stream {
                    Some(stream) => {
                        push_gossip(&mut streams, stream, data, class, at, &queued, &dropped)
                    }
                    None => pending_gossip.push_back((data, class, at)),
                },
                WriterCmd::Close => {
                    yamux::put_control(&mut out, yamux::TYPE_GO_AWAY, 0, 0, 0);
                    let _ = writer.write_all(&out);
                    break 'outer;
                }
            }
            cmd = rx.try_recv().ok();
        }
        streams.drain(&mut out);
        if streams.queued() > MAX_QUEUED_BYTES {
            break;
        }
        if !out.is_empty() {
            if writer.write_all(&out).is_err() {
                break;
            }
            out.clear();
        }
    }
    let _ = writer.tcp.shutdown(Shutdown::Both);
}

fn push_gossip(
    streams: &mut SendStreams,
    stream: u32,
    data: Vec<u8>,
    class: Class,
    at: Instant,
    queued: &AtomicUsize,
    dropped: &AtomicU64,
) {
    if class != Class::Control {
        queued.fetch_sub(1, Ordering::Relaxed);
        let limit = match class {
            Class::Publish => Some(PUBLISH_QUEUE_DURATION),
            Class::Forward => Some(FORWARD_QUEUE_DURATION),
            _ => None,
        };
        if limit.is_some_and(|limit| at.elapsed() > limit) {
            dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
    }
    streams.push(stream, &data, false);
}

// ---------------------------------------------------------------------------------------------
// The reader thread: yamux demultiplexing and the stream protocols.
// ---------------------------------------------------------------------------------------------

#[derive(Debug)]
enum Proto {
    /// We listen: waiting for the header and a supported proposal.
    Listening {
        header: bool,
        proposals: usize,
    },
    /// Our outbound gossipsub stream, proposing `GOSSIP_PROTOCOLS[index]`.
    Dialing {
        header: bool,
        index: usize,
    },
    /// Our negotiated outbound gossipsub stream (we only write to it).
    GossipOut,
    GossipIn,
    PingIn,
    Discard,
    /// Our identify stream: waiting for the header and the answer, then reading the message
    /// to the remote's FIN.
    IdentifyOut {
        header: bool,
        negotiated: bool,
    },
}

impl Proto {
    /// Whether we opened the stream (it does not count against the inbound stream cap).
    const fn ours(&self) -> bool {
        matches!(self, Self::Dialing { .. } | Self::GossipOut | Self::IdentifyOut { .. })
    }
}

#[derive(Debug)]
struct RecvStream {
    proto: Proto,
    buf: Vec<u8>,
    window: u32,
    unacked: u32,
}

struct Reader {
    conn: ConnId,
    events: mpsc::SyncSender<Event>,
    writer: WriterHandle,
    streams: HashMap<u32, RecvStream>,
    inbound_streams: usize,
    remote_odd: bool,
    identify: Vec<u8>,
}

impl Reader {
    fn reset(&mut self, id: u32) {
        if self.streams.remove(&id).is_some_and(|s| !s.proto.ours()) {
            self.inbound_streams -= 1;
        }
        self.writer.send(WriterCmd::Reset { stream: id });
    }

    fn data(&mut self, id: u32, data: Vec<u8>, fin: bool) {
        self.writer.send(WriterCmd::Data { stream: id, data, fin });
    }

    /// Runs the protocol of stream `id` over its buffered bytes.
    fn process(&mut self, id: u32) -> io::Result<()> {
        loop {
            let Some(stream) = self.streams.get_mut(&id) else { return Ok(()) };
            match stream.proto {
                Proto::Listening { header, proposals } => {
                    let Ok(message) = take_message(&mut stream.buf) else {
                        self.reset(id);
                        return Ok(());
                    };
                    let Some(message) = message else { return Ok(()) };
                    if !header {
                        if message != HEADER {
                            self.reset(id);
                            return Ok(());
                        }
                        stream.proto = Proto::Listening { header: true, proposals };
                        let mut out = Vec::new();
                        put_message(&mut out, HEADER);
                        self.data(id, out, false);
                        continue;
                    }
                    let mut out = Vec::new();
                    let next = if let Some(&(_, kind)) =
                        GOSSIP_PROTOCOLS.iter().find(|(p, _)| *p == message)
                    {
                        let _ = self.events.send(Event::Kind { conn: self.conn, kind });
                        Some(Proto::GossipIn)
                    } else if message == PING_PROTOCOL {
                        Some(Proto::PingIn)
                    } else if message == IDENTIFY_PROTOCOL {
                        Some(Proto::Discard)
                    } else {
                        None
                    };
                    match next {
                        Some(proto) => {
                            put_message(&mut out, &message);
                            stream.proto = proto;
                            let identify = matches!(stream.proto, Proto::Discard);
                            self.data(id, out, false);
                            if identify {
                                let message = self.identify.clone();
                                self.data(id, message, true);
                            }
                        }
                        None => {
                            if proposals + 1 >= MAX_PROPOSALS {
                                self.reset(id);
                                return Ok(());
                            }
                            stream.proto = Proto::Listening { header, proposals: proposals + 1 };
                            put_message(&mut out, NA);
                            self.data(id, out, false);
                        }
                    }
                }
                Proto::Dialing { header, index } => {
                    let Ok(message) = take_message(&mut stream.buf) else {
                        self.reset(id);
                        return Ok(());
                    };
                    let Some(message) = message else { return Ok(()) };
                    if !header {
                        if message != HEADER {
                            self.reset(id);
                            return Ok(());
                        }
                        stream.proto = Proto::Dialing { header: true, index };
                        continue;
                    }
                    if message == GOSSIP_PROTOCOLS[index].0 {
                        stream.proto = Proto::GossipOut;
                        self.writer.send(WriterCmd::GossipReady { stream: id });
                        let _ = self
                            .events
                            .send(Event::Kind { conn: self.conn, kind: GOSSIP_PROTOCOLS[index].1 });
                    } else if message == NA && index + 1 < GOSSIP_PROTOCOLS.len() {
                        stream.proto = Proto::Dialing { header, index: index + 1 };
                        let mut out = Vec::new();
                        put_message(&mut out, GOSSIP_PROTOCOLS[index + 1].0);
                        self.data(id, out, false);
                    } else {
                        let _ = self
                            .events
                            .send(Event::Kind { conn: self.conn, kind: PeerKind::NotSupported });
                        self.reset(id);
                        return Ok(());
                    }
                }
                Proto::GossipIn => {
                    match split_frame(&stream.buf, crate::MAX_GOSSIP_SIZE) {
                        Ok(Some((used, len))) => {
                            let decoded = Rpc::decode(&stream.buf[used..used + len]);
                            stream.buf.drain(..used + len);
                            match decoded {
                                Ok(rpc) => {
                                    if self
                                        .events
                                        .send(Event::Rpc { conn: self.conn, rpc })
                                        .is_err()
                                    {
                                        return Err(invalid("core gone"));
                                    }
                                }
                                // rust-libp2p closes an inbound stream that fails to decode.
                                Err(_) => {
                                    self.reset(id);
                                    return Ok(());
                                }
                            }
                        }
                        Ok(None) => return Ok(()),
                        Err(()) => {
                            self.reset(id);
                            return Ok(());
                        }
                    }
                }
                Proto::PingIn => {
                    if stream.buf.len() < PING_SIZE {
                        return Ok(());
                    }
                    let echo: Vec<u8> = stream.buf.drain(..PING_SIZE).collect();
                    self.data(id, echo, false);
                }
                Proto::GossipOut | Proto::Discard => {
                    stream.buf.clear();
                    return Ok(());
                }
                Proto::IdentifyOut { header, negotiated: false } => {
                    let Ok(message) = take_message(&mut stream.buf) else {
                        self.reset(id);
                        return Ok(());
                    };
                    let Some(message) = message else { return Ok(()) };
                    if !header {
                        if message != HEADER {
                            self.reset(id);
                            return Ok(());
                        }
                        stream.proto = Proto::IdentifyOut { header: true, negotiated: false };
                    } else if message == IDENTIFY_PROTOCOL {
                        stream.proto = Proto::IdentifyOut { header: true, negotiated: true };
                        // We send nothing on it: half-close our side.
                        self.data(id, Vec::new(), true);
                    } else {
                        self.reset(id);
                        return Ok(());
                    }
                }
                Proto::IdentifyOut { negotiated: true, .. } => {
                    if stream.buf.len() > MAX_IDENTIFY {
                        self.reset(id);
                    }
                    return Ok(());
                }
            }
        }
    }

    fn on_frame(&mut self, header: Header, body: Vec<u8>) -> io::Result<()> {
        match header.kind {
            yamux::TYPE_PING => {
                if header.flags & ACK != 0 {
                    let clock = &self.writer.ping;
                    let sent = clock.sent.load(Ordering::Relaxed);
                    let now = clock.epoch.elapsed().as_nanos() as u64;
                    if sent != 0 && now > sent {
                        clock.rtt.store(now - sent, Ordering::Relaxed);
                    }
                }
                if header.flags & SYN != 0 {
                    let mut frame = Vec::new();
                    yamux::put_control(&mut frame, yamux::TYPE_PING, ACK, 0, header.length);
                    self.writer.send(WriterCmd::Frame(frame));
                }
                return Ok(());
            }
            yamux::TYPE_GO_AWAY => {
                return Err(io::Error::other(format!("go away (code {})", header.length)));
            }
            _ => {}
        }
        let id = header.stream;
        if header.flags & SYN != 0 && !self.streams.contains_key(&id) {
            if id == 0
                || (id % 2 == 1) != self.remote_odd
                || self.inbound_streams >= MAX_INBOUND_STREAMS
            {
                self.writer.send(WriterCmd::Reset { stream: id });
                return Ok(());
            }
            self.inbound_streams += 1;
            self.streams.insert(
                id,
                RecvStream {
                    proto: Proto::Listening { header: false, proposals: 0 },
                    buf: Vec::new(),
                    window: INITIAL_WINDOW,
                    unacked: 0,
                },
            );
            self.writer.send(WriterCmd::Open { stream: id, flags: ACK });
        }
        if header.flags & RST != 0 {
            if let Some(stream) = self.streams.remove(&id) {
                if matches!(stream.proto, Proto::IdentifyOut { .. }) {
                    self.writer.send(WriterCmd::Forget { stream: id });
                    return Ok(());
                }
                if stream.proto.ours() {
                    // Our gossipsub stream is gone: rust-libp2p closes the connection's
                    // gossipsub handler the same way.
                    return Err(invalid("gossipsub stream reset"));
                }
                self.inbound_streams -= 1;
            }
            self.writer.send(WriterCmd::Forget { stream: id });
            return Ok(());
        }
        if header.kind == yamux::TYPE_WINDOW_UPDATE {
            self.writer.send(WriterCmd::Credit { stream: id, delta: header.length });
        } else if let Some(stream) = self.streams.get_mut(&id) {
            if body.len() as u32 > stream.window {
                return Err(invalid("yamux window exceeded"));
            }
            stream.window -= body.len() as u32;
            stream.unacked += body.len() as u32;
            stream.buf.extend_from_slice(&body);
            if stream.unacked >= INITIAL_WINDOW / 2 {
                stream.window += stream.unacked;
                let mut frame = Vec::new();
                yamux::put_control(&mut frame, yamux::TYPE_WINDOW_UPDATE, 0, id, stream.unacked);
                self.writer.send(WriterCmd::Frame(frame));
                stream.unacked = 0;
            }
            self.process(id)?;
        }
        if header.flags & FIN != 0
            && let Some(stream) = self.streams.get(&id)
            && matches!(stream.proto, Proto::IdentifyOut { negotiated: true, .. })
        {
            if let Ok(identify) = Identify::decode(&stream.buf) {
                let _ = self.events.send(Event::Identify { conn: self.conn, identify });
            }
            self.streams.remove(&id);
            self.writer.send(WriterCmd::Forget { stream: id });
        } else if header.flags & FIN != 0
            && let Some(stream) = self.streams.get(&id)
            && matches!(
                stream.proto,
                Proto::GossipIn | Proto::Discard | Proto::PingIn | Proto::Listening { .. }
            )
        {
            self.streams.remove(&id);
            self.inbound_streams -= 1;
            self.data(id, Vec::new(), true);
        }
        Ok(())
    }
}

fn run_reader(mut reader: Reader, mut secure: SecureReader, outbound: bool) -> io::Error {
    // Our gossipsub stream: odd ids as the dialer, even as the listener.
    let gossip_id = if outbound { 1 } else { 2 };
    reader.streams.insert(
        gossip_id,
        RecvStream {
            proto: Proto::Dialing { header: false, index: 0 },
            buf: Vec::new(),
            window: INITIAL_WINDOW,
            unacked: 0,
        },
    );
    reader.writer.send(WriterCmd::Open { stream: gossip_id, flags: SYN });
    let mut hello = Vec::new();
    put_message(&mut hello, HEADER);
    put_message(&mut hello, GOSSIP_PROTOCOLS[0].0);
    reader.data(gossip_id, hello, false);
    // Ask for the peer's identify message, as rust-libp2p's identify does on every connection.
    let identify_id = gossip_id + 2;
    reader.streams.insert(
        identify_id,
        RecvStream {
            proto: Proto::IdentifyOut { header: false, negotiated: false },
            buf: Vec::new(),
            window: INITIAL_WINDOW,
            unacked: 0,
        },
    );
    reader.writer.send(WriterCmd::Open { stream: identify_id, flags: SYN });
    let mut hello = Vec::new();
    put_message(&mut hello, HEADER);
    put_message(&mut hello, IDENTIFY_PROTOCOL);
    reader.data(identify_id, hello, false);
    let mut header = [0u8; HEADER_LEN];
    loop {
        if let Err(error) = secure.read_exact(&mut header) {
            return error;
        }
        let Some(header) = Header::decode(&header) else { return invalid("bad yamux header") };
        let body_len = if header.kind == yamux::TYPE_DATA { header.length as usize } else { 0 };
        if body_len > INITIAL_WINDOW as usize * 4 {
            return invalid("yamux frame too large");
        }
        let mut body = vec![0u8; body_len];
        if let Err(error) =
            secure.read_exact(&mut body).and_then(|()| reader.on_frame(header, body))
        {
            return error;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Identify.
// ---------------------------------------------------------------------------------------------

fn multiaddr(addr: &SocketAddr, peer: Option<&Libp2pPeerId>) -> Vec<u8> {
    let mut out = Vec::new();
    match addr.ip() {
        IpAddr::V4(ip) => {
            out.push(4);
            out.extend_from_slice(&ip.octets());
        }
        IpAddr::V6(ip) => {
            out.push(41);
            out.extend_from_slice(&ip.octets());
        }
    }
    out.push(6);
    out.extend_from_slice(&addr.port().to_be_bytes());
    if let Some(peer) = peer {
        put_varint(&mut out, 421);
        put_varint(&mut out, peer.as_bytes().len() as u64);
        out.extend_from_slice(peer.as_bytes());
    }
    out
}

/// The identify message (`/ipfs/id/1.0.0`), length-prefixed, as base-consensus fills it:
/// empty protocol version, our listen address, the remote's observed address.
fn identify_message(shared: &Shared, observed: &SocketAddr) -> Vec<u8> {
    let mut body = Vec::new();
    put_bytes(&mut body, 1, &shared.keypair.public.encode_protobuf());
    if let Some(listen) = &shared.listen {
        put_bytes(&mut body, 2, &multiaddr(listen, None));
    }
    for protocol in
        GOSSIP_PROTOCOLS.iter().map(|(p, _)| *p).chain([PING_PROTOCOL, IDENTIFY_PROTOCOL])
    {
        put_bytes(&mut body, 3, protocol.as_bytes());
    }
    put_bytes(&mut body, 4, &multiaddr(observed, None));
    put_bytes(&mut body, 5, b"");
    put_bytes(&mut body, 6, b"tiger");
    let mut out = Vec::new();
    put_varint(&mut out, body.len() as u64);
    out.extend_from_slice(&body);
    out
}

/// Upgrades `tcp` and runs the connection until it closes.
fn run_connection(
    shared: Arc<Shared>,
    events: mpsc::SyncSender<Event>,
    tcp: TcpStream,
    conn: ConnId,
    outbound: Option<Libp2pPeerId>,
) {
    let addr = tcp.peer_addr();
    let _ = tcp.set_nodelay(true);
    let upgraded =
        addr.and_then(|addr| upgrade(tcp, &shared.keypair, outbound.is_some()).map(|u| (addr, u)));
    if outbound.is_none() {
        shared.pending_inbound.fetch_sub(1, Ordering::Relaxed);
    }
    let (addr, (secure, writer, remote)) = match upgraded {
        Ok(upgraded) => upgraded,
        Err(error) => {
            let reason = format!("upgrade: {error}");
            let _ = events.send(Event::Closed {
                conn,
                outbound_dial: outbound,
                wrong_peer: false,
                reason,
            });
            return;
        }
    };
    let peer = remote.peer_id();
    if outbound.as_ref().is_some_and(|expected| *expected != peer) {
        let _ = writer.tcp.shutdown(Shutdown::Both);
        let reason = format!(
            "dialed {} but reached {peer}",
            outbound.as_ref().map(ToString::to_string).unwrap_or_default()
        );
        let _ =
            events.send(Event::Closed { conn, outbound_dial: outbound, wrong_peer: true, reason });
        return;
    }
    let (tx, rx) = mpsc::channel();
    let handle = WriterHandle {
        tx,
        queued: Arc::new(AtomicUsize::new(0)),
        dropped: Arc::new(AtomicU64::new(0)),
        socket: Arc::new(match writer.tcp.try_clone() {
            Ok(socket) => socket,
            Err(_) => return,
        }),
        ping: Arc::new(PingClock {
            epoch: Instant::now(),
            sent: AtomicU64::new(0),
            rtt: AtomicU64::new(0),
        }),
    };
    let (queued, dropped, ping) =
        (handle.queued.clone(), handle.dropped.clone(), handle.ping.clone());
    if thread::Builder::new()
        .name("tiger-libp2p-w".into())
        .spawn(move || run_writer(writer, rx, queued, dropped, ping))
        .is_err()
    {
        return;
    }
    let reader = Reader {
        conn,
        events: events.clone(),
        writer: handle.clone(),
        streams: HashMap::new(),
        inbound_streams: 0,
        remote_odd: outbound.is_none(),
        identify: identify_message(&shared, &addr),
    };
    if events
        .send(Event::Established {
            conn,
            peer,
            addr,
            outbound: outbound.is_some(),
            writer: handle.clone(),
        })
        .is_err()
    {
        handle.close();
        return;
    }
    let reason = run_reader(reader, secure, outbound.is_some()).to_string();
    handle.close();
    let _ = events.send(Event::Closed { conn, outbound_dial: None, wrong_peer: false, reason });
}

// ---------------------------------------------------------------------------------------------
// The core thread.
// ---------------------------------------------------------------------------------------------

#[derive(Debug)]
struct Conn {
    peer: Libp2pPeerId,
    addr: SocketAddr,
    writer: WriterHandle,
    dropped_seen: u64,
    since: Instant,
    /// Whether we dialed it.
    outbound: bool,
}

/// A peer to dial.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    addr: SocketAddr,
    peer: Libp2pPeerId,
}

struct Core {
    config: Libp2pConfig,
    shared: Arc<Shared>,
    events_tx: mpsc::SyncSender<Event>,
    messages: Option<mpsc::SyncSender<Libp2pMessage>>,
    router: Router,
    topics: Vec<String>,
    conns: HashMap<ConnId, Conn>,
    peers: HashMap<Libp2pPeerId, ConnId>,
    pending_dials: HashMap<Libp2pPeerId, Instant>,
    dialed: HashMap<SocketAddr, (u64, Instant)>,
    banned: HashMap<Libp2pPeerId, Instant>,
    trusted: Vec<Target>,
    candidates: VecDeque<Target>,
    /// Per peer: when it may be dialed again, and its consecutive failures.
    retry: HashMap<Libp2pPeerId, (Instant, u32)>,
    /// Discovered records, and those admitted by the `opstack` check (for the status line).
    discovered: u64,
    admitted: u64,
    discovery: Option<Discv5>,
    score_log: bool,
    /// `TIGER_LIBP2P_DEBUG`: connection events on stderr.
    debug: bool,
    last_reports: HashMap<Libp2pPeerId, (f64, f64, f64, f64, f64)>,
    /// The connection gate the RPC edits (base-consensus's `ConnectionGater`).
    gate: Gate,
    /// Identify messages by peer, with when each was last used (an LRU of `PEERSTORE_SIZE`).
    peerstore: HashMap<Libp2pPeerId, (Identify, Instant)>,
    /// The bound listen address.
    local_addr: SocketAddr,
}

/// Peers, addresses and subnets blocked, and peers protected, through the RPC.
#[derive(Debug, Default)]
struct Gate {
    blocked_peers: BTreeSet<Libp2pPeerId>,
    blocked_addrs: BTreeSet<IpAddr>,
    blocked_subnets: BTreeSet<(IpAddr, u8)>,
    protected: BTreeSet<Libp2pPeerId>,
}

impl Core {
    fn established(&self) -> usize {
        self.peers.len()
    }

    /// Trusted peers and peers the RPC protected: exempt from the cap, retries and bans.
    fn protected(&self, peer: &Libp2pPeerId) -> bool {
        self.gate.protected.contains(peer) || self.trusted.iter().any(|t| t.peer == *peer)
    }

    /// Whether the gate refuses a connection with `peer` at `ip`.
    fn gate_refuses(&self, peer: &Libp2pPeerId, ip: IpAddr) -> bool {
        self.gate.blocked_peers.contains(peer)
            || self.gate.blocked_addrs.contains(&ip)
            || self.gate.blocked_subnets.iter().any(|(net, prefix)| in_subnet(ip, *net, *prefix))
    }

    /// Records `peer`'s identify message, evicting the least recently used disconnected peer
    /// (else the least recently used one) when the peerstore is full.
    fn on_identify(&mut self, peer: Libp2pPeerId, identify: Identify, now: Instant) {
        if !self.peerstore.contains_key(&peer) && self.peerstore.len() >= PEERSTORE_SIZE {
            let victim = self
                .peerstore
                .iter()
                .filter(|(p, _)| !self.peers.contains_key(*p))
                .min_by_key(|(_, (_, used))| *used)
                .or_else(|| self.peerstore.iter().min_by_key(|(_, (_, used))| *used))
                .map(|(p, _)| p.clone());
            if let Some(victim) = victim {
                self.peerstore.remove(&victim);
            }
        }
        self.peerstore.insert(peer, (identify, now));
    }

    fn on_control(&mut self, control: Libp2pControl, now: Instant) {
        let close = |core: &Self, peer: &Libp2pPeerId| {
            if let Some(conn) = core.peers.get(peer).and_then(|id| core.conns.get(id)) {
                conn.writer.close();
            }
        };
        match control {
            Libp2pControl::Connect(addr) => {
                if let Some((target, _)) = parse_peer(&addr) {
                    self.dial(target, now);
                }
            }
            Libp2pControl::Disconnect(peer) => close(self, &peer),
            Libp2pControl::BlockPeer(peer) => {
                self.router.set_blacklisted(&peer, true);
                self.gate.blocked_peers.insert(peer);
            }
            Libp2pControl::UnblockPeer(peer) => {
                self.router.set_blacklisted(&peer, false);
                self.gate.blocked_peers.remove(&peer);
            }
            Libp2pControl::BlockAddr(ip) => {
                self.gate.blocked_addrs.insert(ip);
            }
            Libp2pControl::UnblockAddr(ip) => {
                self.gate.blocked_addrs.remove(&ip);
            }
            Libp2pControl::BlockSubnet(ip, prefix) => {
                self.gate.blocked_subnets.insert((ip, prefix));
            }
            Libp2pControl::UnblockSubnet(ip, prefix) => {
                self.gate.blocked_subnets.remove(&(ip, prefix));
            }
            Libp2pControl::Protect(peer) => {
                self.gate.protected.insert(peer);
            }
            Libp2pControl::Unprotect(peer) => {
                self.gate.protected.remove(&peer);
            }
        }
    }

    fn status(&self) -> Libp2pStatus {
        let local_peer = self.shared.keypair.public.peer_id();
        let block_topics: Vec<String> =
            (0..4).map(|n| format!("/optimism/{}/{n}/blocks", self.config.chain_id)).collect();
        let table = self.discovery.as_ref().map(Discv5::table).unwrap_or_default();
        let by_node: HashMap<B256, &TableEntry> = table.iter().map(|e| (e.node_id, e)).collect();
        let mut ids: Vec<Libp2pPeerId> = self.peers.keys().cloned().collect();
        ids.extend(self.peerstore.keys().filter(|p| !self.peers.contains_key(*p)).cloned());
        let score = self.router.score.as_ref();
        let peers = ids
            .into_iter()
            .filter_map(|peer_id| {
                let node_id = node_id(&peer_id.public_key()?)?;
                let entry = by_node.get(&node_id);
                let enr = entry.and_then(|e| e.enr.as_ref());
                let conn = self.peers.get(&peer_id).and_then(|id| self.conns.get(id));
                let report = score.map(|s| s.report(&peer_id)).unwrap_or_default();
                let topics = self.router.peer_topics(&peer_id);
                Some(Libp2pPeer {
                    node_id,
                    enr: enr.map(Enr::to_text),
                    chain_id: enr.and_then(|e| opstack_chain_id(e).ok()),
                    disc_incoming: entry
                        .and_then(|e| e.session)
                        .map(|d| d == SessionDirection::Incoming),
                    connected: conn.is_some(),
                    protected: self.protected(&peer_id),
                    identify: self.peerstore.get(&peer_id).map(|(i, _)| i.clone()),
                    latency: conn.and_then(|c| c.writer.ping.latency()),
                    gossip_blocks: topics
                        .is_some_and(|t| block_topics.iter().any(|b| t.contains(b))),
                    score: self.router.peer_score(&peer_id),
                    ip_colocation: report.ip_colocation,
                    behaviour: report.behaviour,
                    topic: report.topic,
                    peer_id,
                })
            })
            .collect();
        let subscribed = |topic: &String| {
            self.peers
                .keys()
                .filter(|p| self.router.peer_topics(p).is_some_and(|t| t.contains(topic)))
                .count()
        };
        let mut protected: BTreeSet<Libp2pPeerId> = self.gate.protected.clone();
        protected.extend(self.trusted.iter().map(|t| t.peer.clone()));
        Libp2pStatus {
            local: Libp2pLocal {
                node_id: node_id(&self.shared.keypair.public).expect("secp256k1 identity"),
                enr: self.discovery.as_ref().map(Discv5::local_enr_text),
                addresses: vec![format!(
                    "{}/p2p/{local_peer}",
                    super::status::multiaddr_text(&multiaddr(&self.local_addr, None))
                        .unwrap_or_default()
                )],
                chain_id: self.config.chain_id,
                peer_id: local_peer,
            },
            peers,
            known: self.peerstore.len(),
            blocked_peers: self.gate.blocked_peers.iter().cloned().collect(),
            blocked_addrs: self.gate.blocked_addrs.iter().copied().collect(),
            blocked_subnets: self.gate.blocked_subnets.iter().copied().collect(),
            protected: protected.into_iter().collect(),
            discovery_table: table
                .iter()
                .filter_map(|e| e.enr.as_ref().map(Enr::to_text))
                .collect(),
            discovery_connected: table.iter().filter(|e| e.session.is_some()).count(),
            block_topic_peers: [
                subscribed(&block_topics[0]),
                subscribed(&block_topics[1]),
                subscribed(&block_topics[2]),
                subscribed(&block_topics[3]),
            ],
            max_peers: self.config.peers_hi,
        }
    }

    fn dial(&mut self, target: Target, now: Instant) {
        let protected = self.protected(&target.peer);
        if self.peers.contains_key(&target.peer)
            || self.pending_dials.contains_key(&target.peer)
            || self.banned.get(&target.peer).is_some_and(|until| *until > now)
            || (!protected && self.retry.get(&target.peer).is_some_and(|(at, _)| *at > now))
            || self.gate_refuses(&target.peer, target.addr.ip())
            || Some(target.addr) == self.shared.listen
            || target.peer == self.shared.keypair.public.peer_id()
            || self.pending_dials.len() >= self.config.max_pending_outgoing as usize
            || (!protected && self.established() >= self.config.peers_hi as usize)
        {
            return;
        }
        let entry = self.dialed.entry(target.addr).or_insert((0, now));
        if now.duration_since(entry.1) > REDIAL_PERIOD {
            entry.0 = 0;
        }
        if !protected && entry.0 >= MAX_REDIALS {
            return;
        }
        entry.0 += 1;
        entry.1 = now;
        self.pending_dials.insert(target.peer.clone(), now);
        if self.debug {
            eprintln!("tiger-cl: libp2p: dialing {} {}", target.peer, target.addr);
        }
        let shared = self.shared.clone();
        let events = self.events_tx.clone();
        let conn = shared.next_conn.fetch_add(1, Ordering::Relaxed);
        let spawned = thread::Builder::new().name("tiger-libp2p-c".into()).spawn(move || {
            match TcpStream::connect_timeout(&target.addr, DIAL_TIMEOUT) {
                Ok(tcp) => run_connection(shared, events, tcp, conn, Some(target.peer)),
                Err(error) => {
                    let reason = format!("dial: {error}");
                    let _ = events.send(Event::Closed {
                        conn,
                        outbound_dial: Some(target.peer),
                        wrong_peer: false,
                        reason,
                    });
                }
            }
        });
        if spawned.is_err() {
            self.pending_dials.clear();
        }
    }

    fn on_established(
        &mut self,
        conn: ConnId,
        peer: Libp2pPeerId,
        addr: SocketAddr,
        outbound: bool,
        writer: WriterHandle,
        now: Instant,
    ) {
        if outbound {
            self.pending_dials.remove(&peer);
        }
        let protected = self.protected(&peer);
        // A connection that reached ourselves (a dial to a stale record of ours at our own
        // address, or our own inbound side of it): rust-libp2p's `LocalPeerId` refusal.
        let refuse = peer == self.shared.keypair.public.peer_id()
            || self.peers.contains_key(&peer)
            || (!outbound && self.gate_refuses(&peer, addr.ip()))
            || self.banned.get(&peer).is_some_and(|until| *until > now)
            || (!protected && self.established() >= self.config.peers_hi as usize)
            || self.shared.shutdown.load(Ordering::Relaxed);
        if self.debug {
            eprintln!(
                "tiger-cl: libp2p: connected {peer} {addr} outbound={outbound} refused={refuse}"
            );
        }
        if refuse {
            writer.close();
            return;
        }
        self.router.connected(&peer, Some(addr.ip()), outbound);
        self.peers.insert(peer.clone(), conn);
        self.conns.insert(conn, Conn { peer, addr, writer, dropped_seen: 0, since: now, outbound });
        self.flush(now);
    }

    fn on_closed(
        &mut self,
        conn: ConnId,
        outbound_dial: Option<Libp2pPeerId>,
        wrong_peer: bool,
        now: Instant,
    ) {
        // Only our own dials back off. An inbound connection that closes says nothing about
        // dialing that peer: peers dialing a stale record of ours reach us and close at once
        // (rust-libp2p's WrongPeerId), and counting those once kept live peers backed off for
        // minutes.
        let failed = match (&outbound_dial, self.conns.get(&conn)) {
            (_, Some(c)) if c.outbound => {
                Some((c.peer.clone(), now.duration_since(c.since) >= STABLE_CONNECTION))
            }
            (Some(peer), None) => Some((peer.clone(), false)),
            _ => None,
        };
        if let Some((peer, stable)) = failed {
            let entry = self.retry.entry(peer).or_insert((now, 0));
            entry.1 = if stable { 1 } else { entry.1 + 1 };
            // A record whose address answers with another identity waits the longest.
            let wait =
                if wrong_peer { RETRY_MAX } else { RETRY_BASE * 2u32.pow(entry.1.min(8) - 1) };
            entry.0 = now + wait.min(RETRY_MAX);
        }
        if let Some(peer) = outbound_dial {
            self.pending_dials.remove(&peer);
        }
        if let Some(c) = self.conns.remove(&conn) {
            self.peers.remove(&c.peer);
            self.router.disconnected(&c.peer, Some(c.addr.ip()), now);
            self.flush(now);
        }
    }

    /// Sends the router's outputs.
    fn flush(&mut self, now: Instant) {
        for output in self.router.take_outputs() {
            match output {
                Output::Send(peer, rpc, class) => {
                    if self.debug && !(rpc.subscriptions.is_empty() && rpc.control.is_empty()) {
                        eprintln!(
                            "tiger-cl: libp2p: to {peer}: subscriptions {:?} control {:?}",
                            rpc.subscriptions, rpc.control
                        );
                    }
                    let Some(conn) = self.peers.get(&peer).and_then(|id| self.conns.get(id)) else {
                        continue;
                    };
                    if class != Class::Control {
                        if conn.writer.queued.load(Ordering::Relaxed) >= MAX_QUEUED_MESSAGES {
                            self.router.slow_peer(&peer);
                            continue;
                        }
                        conn.writer.queued.fetch_add(1, Ordering::Relaxed);
                    }
                    conn.writer.send(WriterCmd::Gossip { data: rpc.encode(), class, at: now });
                }
                Output::Deliver { id, topic, data, from } => {
                    let Some(messages) = &self.messages else { continue };
                    let Ok(id) = <[u8; 20]>::try_from(id.as_slice()) else { continue };
                    if let Err(mpsc::TrySendError::Full(_)) =
                        messages.try_send(Libp2pMessage { id: MessageId(id), topic, data, from })
                    {
                        eprintln!("tiger-cl: libp2p: validation queue full, dropping a message");
                    }
                }
            }
        }
    }

    fn on_command(&mut self, command: Command, now: Instant) -> bool {
        match command {
            Command::Validated(id, verdict) => {
                self.router.validated(&id.0.to_vec(), verdict, now);
            }
            Command::Publish(topic, data) => {
                if let Err(error) = self.router.publish(&topic, data, now) {
                    eprintln!("tiger-cl: libp2p: publish on {topic} failed: {error:?}");
                }
            }
            Command::SetTopics(topics) => {
                for topic in &self.topics {
                    if !topics.contains(topic) {
                        self.router.unsubscribe(topic, now);
                    }
                }
                for topic in &topics {
                    self.router.subscribe(topic, now);
                }
                self.topics = topics;
            }
            Command::Status(reply) => {
                let _ = reply.send(self.status());
            }
            Command::Control(control) => self.on_control(control, now),
            Command::Shutdown => return false,
        }
        self.flush(now);
        true
    }

    fn heartbeat(&mut self, now: Instant) {
        // Writer drops since the last heartbeat count as slow-peer failures.
        let mut slow = Vec::new();
        for c in self.conns.values_mut() {
            let dropped = c.writer.dropped.load(Ordering::Relaxed);
            for _ in c.dropped_seen..dropped {
                slow.push(c.peer.clone());
            }
            c.dropped_seen = dropped;
        }
        for peer in slow {
            self.router.slow_peer(&peer);
        }
        self.router.heartbeat(now);
        self.flush(now);
        if self.score_log
            && let Some(score) = &self.router.score
        {
            for peer in self.peers.keys() {
                let r = score.report(peer);
                let key = (r.score, r.topic, r.ip_colocation, r.behaviour, r.slow);
                if self.last_reports.get(peer) != Some(&key) {
                    eprintln!(
                        "{{\"event\":\"libp2p_score\",\"peer\":\"{peer}\",\"score\":{},\"topic\":{},\"ip_colocation\":{},\"behaviour\":{},\"slow\":{}}}",
                        r.score, r.topic, r.ip_colocation, r.behaviour, r.slow
                    );
                    self.last_reports.insert(peer.clone(), key);
                }
            }
            self.last_reports.retain(|peer, _| self.peers.contains_key(peer));
        }
    }

    /// base-consensus's peer monitoring: disconnects and bans peers below the threshold.
    fn inspect_scores(&mut self, now: Instant) {
        let Some((threshold, duration)) = self.config.ban else { return };
        let to_ban: Vec<Libp2pPeerId> = self
            .peers
            .keys()
            .filter(|p| self.router.peer_score(p) < threshold && !self.protected(p))
            .cloned()
            .collect();
        for peer in to_ban {
            // base-consensus also drops a banned peer from the identify peerstore.
            self.peerstore.remove(&peer);
            self.banned.insert(peer.clone(), now + duration);
            if let Some(conn) = self.peers.get(&peer).and_then(|id| self.conns.get(id)) {
                conn.writer.close();
            }
        }
        self.banned.retain(|_, until| *until > now);
    }

    fn take_discovered(&mut self) {
        let Some(discovery) = &self.discovery else { return };
        for node in discovery.take_found() {
            self.discovered += 1;
            if check_admissible(&node.enr).is_err()
                || validate(&node.enr, self.config.chain_id).is_err()
            {
                continue;
            }
            self.admitted += 1;
            if let Some((addr, peer)) = dial_target(&node.enr) {
                let target = Target { addr, peer };
                if !self.candidates.contains(&target) {
                    self.candidates.push_back(target);
                }
            }
        }
        while self.candidates.len() > 1024 {
            self.candidates.pop_front();
        }
    }
}

/// Parses a bootnode or trusted peer: an ENR, an enode, or a multiaddr
/// `/ip4|ip6|dns4|dns/<host>/tcp/<port>/p2p/<id>`.
fn parse_peer(text: &str) -> Option<(Target, Option<NodeRecord>)> {
    if text.starts_with("enr:") {
        let enr = parse_enr(text).ok()?;
        let record = enr_record(&enr);
        return Some((dial_target(&enr).map(|(addr, peer)| Target { addr, peer })?, record));
    }
    if text.starts_with("enode://") {
        let record: NodeRecord = text.parse().ok()?;
        return Some((Target { addr: record.addr, peer: node_peer_id(&record.id)? }, Some(record)));
    }
    let parts: Vec<&str> = text.trim_start_matches('/').split('/').collect();
    let [kind, host, "tcp", port, "p2p", id] = parts.as_slice() else { return None };
    let port: u16 = port.parse().ok()?;
    let ip: IpAddr = match *kind {
        "ip4" | "ip6" => host.parse().ok()?,
        "dns4" | "dns" | "dns6" => {
            use std::net::ToSocketAddrs;
            (*host, port).to_socket_addrs().ok()?.next()?.ip()
        }
        _ => return None,
    };
    Some((Target { addr: SocketAddr::new(ip, port), peer: Libp2pPeerId::from_base58(id)? }, None))
}

/// A discv5 bootstrap record from an ENR.
fn enr_record(enr: &Enr) -> Option<NodeRecord> {
    let udp = enr.udp_socket()?;
    Some(NodeRecord {
        id: enr.peer_id(),
        addr: enr.tcp_socket().unwrap_or(udp),
        udp_port: udp.port(),
    })
}

fn run_listener(listener: TcpListener, shared: Arc<Shared>, events: mpsc::SyncSender<Event>) {
    let _ = listener.set_nonblocking(true);
    while !shared.shutdown.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((tcp, _)) => {
                let _ = tcp.set_nonblocking(false);
                if shared.pending_inbound.load(Ordering::Relaxed) >= MAX_PENDING_INBOUND {
                    continue;
                }
                shared.pending_inbound.fetch_add(1, Ordering::Relaxed);
                let conn = shared.next_conn.fetch_add(1, Ordering::Relaxed);
                let (shared, events) = (shared.clone(), events.clone());
                let spawned = thread::Builder::new().name("tiger-libp2p-c".into()).spawn({
                    let shared = shared.clone();
                    move || run_connection(shared, events, tcp, conn, None)
                });
                if spawned.is_err() {
                    shared.pending_inbound.fetch_sub(1, Ordering::Relaxed);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50))
            }
            Err(_) => thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// Starts the transport; returns the core's event sender and the message receiver.
pub(super) fn start(
    config: Libp2pConfig,
    topics: Vec<String>,
) -> io::Result<(mpsc::SyncSender<Event>, mpsc::Receiver<Libp2pMessage>, SocketAddr, Libp2pPeerId)>
{
    let keypair = Keypair::new(config.secret_key);
    let local_peer = keypair.public.peer_id();
    let listener = TcpListener::bind(SocketAddr::new(config.listen_ip, config.listen_tcp))?;
    let local_addr = listener.local_addr()?;
    let advertise_ip = config.advertise_ip.unwrap_or(if config.listen_ip.is_unspecified() {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    } else {
        config.listen_ip
    });
    let advertise_tcp = config.advertise_tcp.unwrap_or(local_addr.port());
    let shared = Arc::new(Shared {
        keypair,
        shutdown: AtomicBool::new(false),
        pending_inbound: AtomicUsize::new(0),
        next_conn: AtomicU64::new(0),
        listen: Some(SocketAddr::new(advertise_ip, advertise_tcp)),
    });
    let mut bootnodes = Vec::new();
    let mut candidates = VecDeque::new();
    for text in &config.bootnodes {
        match parse_peer(text) {
            Some((target, record)) => {
                // Bootnodes seed discovery; with it off they are not dialed, as in base-consensus.
                if config.discovery {
                    bootnodes.extend(record);
                    candidates.push_back(target);
                }
            }
            None => eprintln!("tiger-cl: libp2p: ignoring unparsable bootnode {text}"),
        }
    }
    let trusted: Vec<Target> = config
        .trusted_peers
        .iter()
        .filter_map(|t| parse_peer(t).map(|(target, _)| target))
        .collect();
    let discovery = if config.discovery {
        Some(Discv5::start(Discv5Config {
            secret_key: config.secret_key,
            listen_addr: SocketAddr::new(config.listen_ip, config.listen_udp),
            tcp_port: advertise_tcp,
            external_ip: config.advertise_ip,
            protocol_id: DISCV5_PROTOCOL_ID,
            fork_id: None,
            enr_entries: vec![(OPSTACK_KEY.to_vec(), opstack_value(config.chain_id))],
            bootnodes,
        })?)
    } else {
        None
    };
    let score = (config.scoring == ScoreLevel::Light).then(|| {
        PeerScore::new(ScoreParams::light(config.block_time, &topics, config.topic_scoring))
    });
    let mut router = Router::new(
        RouterConfig::base(
            config.mesh_d,
            config.mesh_dlo,
            config.mesh_dhi,
            config.mesh_dlazy,
            config.flood_publish,
        ),
        score,
        u64::from_le_bytes(config.secret_key.secret_bytes()[..8].try_into().unwrap())
            ^ Instant::now().elapsed().as_nanos() as u64,
    );
    for target in &trusted {
        router.add_explicit(target.peer.clone());
    }
    let (events_tx, events_rx) = mpsc::sync_channel(EVENT_QUEUE);
    let (messages_tx, messages_rx) = mpsc::sync_channel(MESSAGE_QUEUE);
    eprintln!(
        "tiger-cl: libp2p: listening on {local_addr} as {local_peer}{}",
        discovery
            .as_ref()
            .map(|d| format!(", discv5 {} {}", d.local_addr(), d.local_enr_text()))
            .unwrap_or_default()
    );
    let mut core = Core {
        config,
        shared: shared.clone(),
        events_tx: events_tx.clone(),
        messages: Some(messages_tx),
        router,
        topics: Vec::new(),
        conns: HashMap::new(),
        peers: HashMap::new(),
        pending_dials: HashMap::new(),
        dialed: HashMap::new(),
        banned: HashMap::new(),
        trusted,
        candidates,
        retry: HashMap::new(),
        discovered: 0,
        admitted: 0,
        discovery,
        score_log: std::env::var_os("TIGER_LIBP2P_SCORE_LOG").is_some_and(|v| !v.is_empty()),
        debug: std::env::var_os("TIGER_LIBP2P_DEBUG").is_some_and(|v| !v.is_empty()),
        last_reports: HashMap::new(),
        gate: Gate::default(),
        peerstore: HashMap::new(),
        local_addr,
    };
    core.on_command(Command::SetTopics(topics), Instant::now());
    {
        let (shared, events) = (shared.clone(), events_tx.clone());
        thread::Builder::new()
            .name("tiger-libp2p-l".into())
            .spawn(move || run_listener(listener, shared, events))?;
    }
    thread::Builder::new().name("tiger-libp2p".into()).spawn(move || run_core(core, events_rx))?;
    Ok((events_tx, messages_rx, local_addr, local_peer))
}

fn run_core(mut core: Core, events: mpsc::Receiver<Event>) {
    let start = Instant::now();
    let mut next_heartbeat = start + HEARTBEAT_INITIAL_DELAY;
    let mut next_decay = start + Duration::from_secs(core.config.block_time);
    let mut next_inspect = start + PEER_SCORE_INSPECT_INTERVAL;
    let mut next_dial = start;
    let mut next_trusted = start;
    let mut next_status = start + Duration::from_secs(60);
    loop {
        match events.recv_timeout(CORE_TICK) {
            Ok(event) => {
                let now = Instant::now();
                match event {
                    Event::Command(command) => {
                        if !core.on_command(command, now) {
                            break;
                        }
                    }
                    Event::Established { conn, peer, addr, outbound, writer } => {
                        core.on_established(conn, peer, addr, outbound, writer, now)
                    }
                    Event::Closed { conn, outbound_dial, wrong_peer, reason } => {
                        if core.debug {
                            let peer = core.conns.get(&conn).map(|c| c.peer.to_string());
                            eprintln!(
                                "tiger-cl: libp2p: closed {} {reason}",
                                peer.or(outbound_dial.as_ref().map(ToString::to_string))
                                    .unwrap_or_default()
                            );
                        }
                        core.on_closed(conn, outbound_dial, wrong_peer, now)
                    }
                    Event::Kind { conn, kind } => {
                        if let Some(c) = core.conns.get(&conn) {
                            if core.debug {
                                eprintln!("tiger-cl: libp2p: {} speaks {kind:?}", c.peer);
                            }
                            let peer = c.peer.clone();
                            core.router.peer_kind(&peer, kind);
                        }
                    }
                    Event::Identify { conn, identify } => {
                        if let Some(c) = core.conns.get(&conn) {
                            let peer = c.peer.clone();
                            core.on_identify(peer, identify, now);
                        }
                    }
                    Event::Rpc { conn, rpc } => {
                        if let Some(c) = core.conns.get(&conn) {
                            if core.debug
                                && !(rpc.subscriptions.is_empty() && rpc.control.is_empty())
                            {
                                eprintln!(
                                    "tiger-cl: libp2p: from {}: subscriptions {:?} control {:?}",
                                    c.peer,
                                    rpc.subscriptions,
                                    rpc.control
                                        .iter()
                                        .map(|c| format!("{c:.60?}"))
                                        .collect::<Vec<_>>()
                                );
                            }
                            let peer = c.peer.clone();
                            core.router.handle_rpc(&peer, rpc, now);
                            core.flush(now);
                        }
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        let now = Instant::now();
        if now >= next_heartbeat {
            core.heartbeat(now);
            next_heartbeat = now + core.router_heartbeat_interval();
        }
        if now >= next_decay {
            core.router.refresh_scores(now);
            next_decay = now + Duration::from_secs(core.config.block_time);
        }
        if now >= next_inspect {
            core.inspect_scores(now);
            next_inspect = now + PEER_SCORE_INSPECT_INTERVAL;
        }
        if now >= next_trusted {
            for target in core.trusted.clone() {
                core.dial(target, now);
            }
            next_trusted = now + TRUSTED_REDIAL_INTERVAL;
        }
        if now >= next_dial {
            core.take_discovered();
            let n = core.candidates.len();
            for _ in 0..n {
                let Some(target) = core.candidates.pop_front() else { break };
                core.dial(target.clone(), now);
                core.candidates.push_back(target);
            }
            core.pending_dials
                .retain(|_, at| now.duration_since(*at) < DIAL_TIMEOUT + UPGRADE_TIMEOUT);
            core.retry.retain(|_, (at, _)| now < *at + RETRY_MAX);
            next_dial = now + Duration::from_secs(1);
        }
        if now >= next_status {
            let mesh: Vec<String> =
                core.router.mesh_sizes().iter().map(|(t, n)| format!("{t}={n}")).collect();
            eprintln!(
                "tiger-cl: libp2p: {} peers, mesh {}, discovered {} admitted {} candidates {}",
                core.established(),
                mesh.join(" "),
                core.discovered,
                core.admitted,
                core.candidates.len()
            );
            next_status = now + Duration::from_secs(if core.debug { 10 } else { 60 });
        }
    }
    core.shared.shutdown.store(true, Ordering::Relaxed);
    if let Some(discovery) = &core.discovery {
        discovery.shutdown();
    }
    for conn in core.conns.values() {
        conn.writer.close();
    }
    core.messages = None;
}

impl Core {
    fn router_heartbeat_interval(&self) -> Duration {
        Duration::from_millis(500)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Verdict,
        libp2p::{Libp2p, Libp2pArgs},
    };

    const TOPIC: &str = "/optimism/8453/3/blocks";

    fn node(key: u8, trusted: Option<String>) -> (Libp2p, mpsc::Receiver<Libp2pMessage>) {
        let mut args = Libp2pArgs::default();
        let mut argv = vec![
            "--p2p.listen.ip=127.0.0.1".to_string(),
            "--p2p.listen.tcp=0".into(),
            "--p2p.no-discovery".into(),
        ];
        argv.push(format!("--p2p.priv.raw={}", hex(&[key; 32])));
        if let Some(t) = trusted {
            argv.push(format!("--p2p.trusted-peers={t}"));
        }
        let mut iter = argv.into_iter();
        while let Some(flag) = iter.next() {
            assert!(args.parse_flag(&flag, &mut iter).unwrap(), "{flag}");
        }
        Libp2p::start(args.config(8453, 2).unwrap(), vec![TOPIC.into()]).unwrap()
    }

    fn wait_status(
        node: &Libp2p,
        what: &str,
        until: impl Fn(&crate::Libp2pStatus) -> bool,
    ) -> crate::Libp2pStatus {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let status = node.status(Duration::from_secs(1)).expect("core answers");
            if until(&status) {
                return status;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}: {status:#?}");
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// The RPC snapshot reports a connected peer with its identify message, latency and block
    /// topic; blocking it and disconnecting keeps it in the peerstore, disconnected, and its
    /// redials refused.
    #[test]
    fn status_reports_peers_and_the_gate_refuses_blocked_ones() {
        let (a, _a_rx) = node(3, None);
        let (b, _b_rx) = node(
            4,
            Some(format!("/ip4/127.0.0.1/tcp/{}/p2p/{}", a.local_addr().port(), a.local_peer())),
        );
        let b_id = b.local_peer().clone();
        let status = wait_status(&a, "b identified with a latency", |s| {
            s.peers.iter().any(|p| p.peer_id == b_id && p.identify.is_some() && p.latency.is_some())
        });
        let peer = status.peers.iter().find(|p| p.peer_id == b_id).unwrap();
        let identify = peer.identify.as_ref().unwrap();
        assert_eq!(identify.user_agent, "tiger");
        assert!(identify.protocols.iter().any(|p| p == "/meshsub/1.2.0"));
        assert_eq!(
            identify.listen_addrs,
            [format!("/ip4/127.0.0.1/tcp/{}", b.local_addr().port())]
        );
        assert!(
            peer.connected && !peer.protected && peer.enr.is_none() && peer.disc_incoming.is_none()
        );
        assert_eq!(status.known, 1);
        assert_eq!(
            status.local.addresses,
            [format!("/ip4/127.0.0.1/tcp/{}/p2p/{}", a.local_addr().port(), a.local_peer())]
        );
        let status = wait_status(&a, "b's subscription", |s| s.block_topic_peers == [0, 0, 0, 1]);
        assert!(status.peers[0].gossip_blocks);
        // b trusts a, so b is protected on b's side, not on a's.
        let b_status = b.status(Duration::from_secs(1)).unwrap();
        assert_eq!(b_status.protected, std::slice::from_ref(a.local_peer()));

        a.control(crate::Libp2pControl::BlockPeer(b_id.clone()));
        a.control(crate::Libp2pControl::Disconnect(b_id.clone()));
        let status = wait_status(&a, "b disconnected", |s| {
            s.peers.iter().any(|p| p.peer_id == b_id && !p.connected)
        });
        assert_eq!(status.blocked_peers, std::slice::from_ref(&b_id));
        assert_eq!(status.known, 1);
        // b keeps redialing a (its trusted peer, retried after 5 s): still refused.
        thread::sleep(Duration::from_secs(7));
        let status = a.status(Duration::from_secs(1)).unwrap();
        assert!(status.peers.iter().all(|p| !p.connected), "{status:#?}");
        a.control(crate::Libp2pControl::BlockSubnet("127.0.0.0".parse().unwrap(), 8));
        a.control(crate::Libp2pControl::UnblockPeer(b_id.clone()));
        let status = a.status(Duration::from_secs(1)).unwrap();
        assert!(status.blocked_peers.is_empty());
        assert_eq!(status.blocked_subnets, [("127.0.0.0".parse().unwrap(), 8)]);
        a.shutdown();
        b.shutdown();
    }

    /// Peers dialing stale records of ours (old identities at our address) reach us and close
    /// at once. Those inbound closes must not back off our own dials to them: a reopened node
    /// on a network full of its past identities otherwise stays without peers for minutes.
    #[test]
    fn inbound_closes_from_stale_dials_do_not_back_off_our_dials() {
        let (a, _a_rx) = node(5, None);
        let (b, _b_rx) = node(6, None);
        // b dials five stale identities at a's address: each reaches a, which sees b connect
        // and close.
        for n in 1..=5u8 {
            let stale = Keypair::new(secp256k1::SecretKey::from_byte_array([0x40 + n; 32]).unwrap());
            b.control(crate::Libp2pControl::Connect(format!(
                "/ip4/127.0.0.1/tcp/{}/p2p/{}",
                a.local_addr().port(),
                stale.public.peer_id()
            )));
            thread::sleep(Duration::from_millis(300));
        }
        a.control(crate::Libp2pControl::Connect(format!(
            "/ip4/127.0.0.1/tcp/{}/p2p/{}",
            b.local_addr().port(),
            b.local_peer()
        )));
        let b_id = b.local_peer().clone();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !a
            .status(Duration::from_secs(1))
            .unwrap()
            .peers
            .iter()
            .any(|p| p.peer_id == b_id && p.connected)
        {
            assert!(Instant::now() < deadline, "a's dial to b was backed off");
            thread::sleep(Duration::from_millis(50));
        }
        // A stale record of b's own at b's address must not make b its own peer.
        b.control(crate::Libp2pControl::Connect(format!(
            "/ip4/127.0.0.1/tcp/{}/p2p/{}",
            b.local_addr().port(),
            Keypair::new(secp256k1::SecretKey::from_byte_array([0x50; 32]).unwrap()).public.peer_id()
        )));
        thread::sleep(Duration::from_millis(500));
        assert!(b.status(Duration::from_secs(1)).unwrap().peers.iter().all(|p| p.peer_id != b_id));
        a.shutdown();
        b.shutdown();
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Two nodes connect over TCP, upgrade, and gossip a message each way; a rejected message
    /// is not forwarded and an accepted one is.
    #[test]
    fn gossip_flows_both_ways() {
        let (a, a_rx) = node(1, None);
        let addr = a.local_addr();
        let (b, b_rx) =
            node(2, Some(format!("/ip4/127.0.0.1/tcp/{}/p2p/{}", addr.port(), a.local_peer())));
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut n = 0u8;
        let got_a = loop {
            assert!(Instant::now() < deadline, "no gossip from b to a");
            n += 1;
            b.publish(TOPIC, vec![n; 100]);
            if let Ok(m) = a_rx.recv_timeout(Duration::from_millis(500)) {
                break m;
            }
        };
        assert_eq!(got_a.topic, TOPIC);
        assert_eq!(got_a.from, *b.local_peer());
        assert_eq!(got_a.id.0, crate::gossipsub_message_id(TOPIC, &got_a.data));
        a.validated(got_a.id, Verdict::Accept);
        a.publish(TOPIC, vec![0xee; 5000]);
        let got_b = b_rx.recv_timeout(Duration::from_secs(5)).expect("no gossip from a to b");
        assert_eq!(got_b.data, vec![0xee; 5000]);
        assert_eq!(got_b.from, *a.local_peer());
        a.shutdown();
        b.shutdown();
        // Shutdown drops the message senders.
        let end = Instant::now() + Duration::from_secs(5);
        while !matches!(
            a_rx.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ) {
            assert!(Instant::now() < end);
        }
    }
}
