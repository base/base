//! TCP dial admission below libp2p's asynchronous DNS resolver.

use std::{
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};

use libp2p::{
    Multiaddr, Transport, TransportError,
    core::{
        Endpoint,
        transport::{DialOpts, ListenerId, TransportEvent},
    },
    tcp::{Config, tokio::Transport as Tcp},
};

use crate::{ConnectionGater, SocketGate};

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
            SocketGate::lock(&self.gate)
                .admit(ip, Endpoint::Dialer)
                .map_err(TransportError::Other)?;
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
