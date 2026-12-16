//! TCP dial admission below libp2p's asynchronous DNS resolver.

use std::{
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};

use libp2p::{
    Multiaddr, PeerId, Transport, TransportError,
    core::{
        muxing::StreamMuxerBox,
        transport::{
            Boxed, DialOpts, ListenerId, TransportEvent,
            timeout::{TransportTimeout, TransportTimeoutError},
        },
        upgrade::Version,
    },
    dns,
    identity::Keypair,
    noise::Config as NoiseConfig,
    tcp::{Config, tokio::Transport as Tcp},
    yamux::Config as YamuxConfig,
};

use crate::{ConnectionError, ConnectionGater, GatedSocket, GossipDriverBuilderError, SocketGate};

/// Checks each resolved candidate before TCP opens a socket, including behaviour-initiated dials.
#[derive(derive_more::Debug)]
pub struct GatedTcp {
    #[debug(skip)]
    tcp: Tcp,
    gate: Arc<Mutex<SocketGate>>,
}

impl GatedTcp {
    /// Create a TCP transport sharing the live socket blocklist.
    pub fn new(gate: Arc<Mutex<SocketGate>>) -> Self {
        Self { tcp: Tcp::new(Config::default().nodelay(true)), gate }
    }

    /// Build the swarm transport whose boxed errors are classified by [`Self::block_reason`].
    pub fn build_transport(
        self,
        keypair: &Keypair,
    ) -> Result<Boxed<(PeerId, StreamMuxerBox)>, GossipDriverBuilderError> {
        // Match SwarmBuilder's handshake timeout.
        const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
        let sockets = Arc::clone(&self.gate);
        let noise = NoiseConfig::new(keypair).map_err(|_| GossipDriverBuilderError::TcpError)?;
        // Recheck the socket before Noise in case a block landed during connect.
        let tcp = self
            .and_then(move |stream, _| std::future::ready(GatedSocket::register(stream, sockets)))
            .upgrade(Version::V1Lazy)
            .authenticate(noise)
            .multiplex(YamuxConfig::default())
            // Keep socket errors intact and wrap Noise and Yamux errors as I/O failures.
            .map_err(|mux| {
                mux.either(
                    |auth| auth.either(|tcp| tcp.into_inner(), io::Error::other),
                    io::Error::other,
                )
            });
        let transport = dns::tokio::Transport::system(tcp)
            .map_err(|_| GossipDriverBuilderError::TcpError)?
            .map(|(peer, mux), _| (peer, StreamMuxerBox::new(mux)));
        Ok(TransportTimeout::new(transport, HANDSHAKE_TIMEOUT).boxed())
    }

    /// Inspect the complete error boxed by our TCP/DNS transport, including every candidate.
    pub fn block_reason(error: &TransportError<io::Error>) -> Option<&'static str> {
        let TransportError::Other(error) = error else { return None };
        let TransportTimeoutError::Other(dns) =
            error.get_ref()?.downcast_ref::<TransportTimeoutError<dns::Error<io::Error>>>()?
        else {
            return None;
        };
        Self::dns_block_reason(dns)
    }

    fn dns_block_reason(error: &dns::Error<io::Error>) -> Option<&'static str> {
        match error {
            dns::Error::Transport(error) => {
                error.get_ref()?.downcast_ref::<ConnectionError>()?.block_reason()
            }
            dns::Error::Dial(errors) => {
                // Attribute an entirely blocked dial to its last candidate, once.
                let mut reason = None;
                for error in errors {
                    reason = Some(Self::dns_block_reason(error)?);
                }
                reason
            }
            _ => None,
        }
    }
}

impl Transport for GatedTcp {
    type Output = <Tcp as Transport>::Output;
    type Error = io::Error;
    type Dial = <Tcp as Transport>::Dial;
    type ListenerUpgrade = <Tcp as Transport>::ListenerUpgrade;

    fn dial(
        &mut self,
        addr: Multiaddr,
        opts: DialOpts,
    ) -> Result<Self::Dial, TransportError<Self::Error>> {
        if let Some(ip) = ConnectionGater::ip_from_addr(&addr) {
            SocketGate::lock(&self.gate).admit(ip).map_err(TransportError::Other)?;
        }
        self.tcp.dial(addr, opts)
    }

    fn listen_on(
        &mut self,
        id: ListenerId,
        addr: Multiaddr,
    ) -> Result<(), TransportError<Self::Error>> {
        self.tcp.listen_on(id, addr)
    }

    fn remove_listener(&mut self, id: ListenerId) -> bool {
        self.tcp.remove_listener(id)
    }

    fn poll(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<TransportEvent<Self::ListenerUpgrade, Self::Error>> {
        Pin::new(&mut self.tcp).poll(cx)
    }
}
