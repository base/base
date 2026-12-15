//! IP admission and disconnection at the TCP layer, below libp2p DNS resolution.

use std::{
    collections::{HashMap, HashSet},
    io,
    net::IpAddr,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll},
};

use futures::{AsyncRead, AsyncWrite};
use ipnet::IpNet;
use libp2p::tcp::tokio::TcpStream;
use tokio::sync::oneshot;

use crate::ConnectionError;

/// IP rules and live sockets share a lock so a block cannot race socket registration.
#[derive(Debug, Default)]
pub struct SocketGate {
    /// Canonical addresses denied by the admin RPC.
    pub addresses: HashSet<IpAddr>,
    /// Canonical networks denied by the admin RPC.
    pub subnets: HashSet<IpNet>,
    next_id: u64,
    sockets: HashMap<u64, (IpAddr, oneshot::Sender<()>)>,
}

impl SocketGate {
    /// Keep the existing rules and registrations after a panic. In particular, socket
    /// cleanup must not panic again while unwinding.
    pub fn lock(gate: &Mutex<Self>) -> MutexGuard<'_, Self> {
        gate.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Check a canonical remote IP against both sets of rules.
    pub fn check(&self, ip: IpAddr) -> Result<(), ConnectionError> {
        if self.addresses.contains(&ip) {
            return Err(ConnectionError::AddressBlocked { ip });
        }
        if self.subnets.iter().any(|net| net.contains(&ip)) {
            return Err(ConnectionError::SubnetBlocked { ip });
        }
        Ok(())
    }

    /// Wake matching sockets even when they are idle or still negotiating Noise.
    ///
    /// Pass a canonical subnet (see [`crate::ConnectionGater::canonical_subnet`]) so mapped
    /// `IPv6` prefixes match the `IPv4` addresses stored at socket registration.
    pub fn disconnect(&mut self, subnet: IpNet) {
        for (_, (_, close)) in self.sockets.extract_if(|_, (ip, _)| subnet.contains(&*ip)) {
            let _ = close.send(());
        }
    }
}

/// A socket registered until the transport drops it, including failed or cancelled dials.
#[derive(Debug)]
pub struct GatedSocket {
    stream: TcpStream,
    id: u64,
    gate: Arc<Mutex<SocketGate>>,
    close: oneshot::Receiver<()>,
}

impl GatedSocket {
    /// Use the connected socket, since the swarm retains the original DNS multiaddr.
    pub fn register(stream: TcpStream, gate: Arc<Mutex<SocketGate>>) -> io::Result<Self> {
        let ip = stream.0.peer_addr()?.ip().to_canonical();
        let mut state = SocketGate::lock(&gate);
        state.check(ip).map_err(|err| io::Error::new(io::ErrorKind::PermissionDenied, err))?;
        let (tx, close) = oneshot::channel();
        let id = state.next_id;
        state.next_id += 1;
        state.sockets.insert(id, (ip, tx));
        drop(state);
        Ok(Self { stream, id, gate, close })
    }

    fn check_open(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        if self.close.is_terminated() || Pin::new(&mut self.close).poll(cx).is_ready() {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        Ok(())
    }
}

impl Drop for GatedSocket {
    fn drop(&mut self) {
        SocketGate::lock(&self.gate).sockets.remove(&self.id);
    }
}

impl AsyncRead for GatedSocket {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        self.check_open(cx)?;
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for GatedSocket {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.check_open(cx)?;
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_close(cx)
    }
}

#[cfg(test)]
mod tests {
    use std::panic::catch_unwind;

    use tokio::net::TcpListener;

    use super::*;
    use crate::{ConnectionGate, ConnectionGater};

    #[tokio::test]
    async fn poisoned_gate_allows_cleanup_and_preserves_blocks() {
        let mut gate = ConnectionGater::default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let socket = GatedSocket::register(TcpStream(stream), Arc::clone(&gate.sockets)).unwrap();
        gate.block_subnet("192.0.2.0/24".parse().unwrap());
        assert!(
            catch_unwind(|| {
                let _guard = gate.sockets.lock().unwrap();
                panic!("poison socket gate");
            })
            .is_err()
        );

        drop(socket);
        assert!(gate.check_ip_in_blocked_subnets(&"192.0.2.1".parse().unwrap()));
        gate.block_addr(addr.ip());
        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let err = GatedSocket::register(TcpStream(stream), Arc::clone(&gate.sockets)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }
}
