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
use libp2p::{core::Endpoint, tcp::tokio::TcpStream};
use tokio::sync::oneshot;

use crate::{ConnectionError, Metrics};

/// IP rules and live sockets share a lock so a block cannot race socket registration.
#[derive(Debug, Default)]
pub struct SocketGate {
    addresses: HashSet<IpAddr>,
    subnets: HashSet<IpNet>,
    next_id: u64,
    sockets: HashMap<u64, (IpAddr, oneshot::Sender<()>)>,
}

impl SocketGate {
    /// Keep the existing rules and registrations after a panic. In particular, socket
    /// cleanup must not panic again while unwinding.
    pub fn lock(gate: &Mutex<Self>) -> MutexGuard<'_, Self> {
        gate.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Convert only prefixes wholly within the IPv4-mapped range (`::ffff:0:0/96`).
    fn canonical_subnet(subnet: IpNet) -> IpNet {
        let subnet = subnet.trunc();
        if let IpNet::V6(net) = subnet
            && net.prefix_len() >= 96
            && let Some(ip) = net.addr().to_ipv4_mapped()
        {
            return IpNet::new_assert(ip.into(), net.prefix_len() - 96);
        }
        subnet
    }

    /// Block an address and interrupt its active sockets.
    pub fn block_addr(&mut self, ip: IpAddr) {
        let ip = ip.to_canonical();
        self.addresses.insert(ip);
        self.disconnect(ip.into());
    }

    /// Remove an exact address rule, retaining any overlapping subnet rules.
    pub fn unblock_addr(&mut self, ip: IpAddr) {
        self.addresses.remove(&ip.to_canonical());
    }

    /// Canonical address rules for the admin RPC.
    pub fn addresses(&self) -> Vec<IpAddr> {
        self.addresses.iter().copied().collect()
    }

    /// Block a network and interrupt its active sockets.
    pub fn block_subnet(&mut self, subnet: IpNet) {
        let subnet = Self::canonical_subnet(subnet);
        self.subnets.insert(subnet);
        self.disconnect(subnet);
    }

    /// Remove a network rule regardless of host bits or mapped address form.
    pub fn unblock_subnet(&mut self, subnet: IpNet) {
        self.subnets.remove(&Self::canonical_subnet(subnet));
    }

    /// Canonical network rules for the admin RPC.
    pub fn subnets(&self) -> Vec<IpNet> {
        self.subnets.iter().copied().collect()
    }

    /// Whether a network rule covers the address.
    pub fn in_blocked_subnet(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        self.subnets.iter().any(|net| net.contains(&ip))
    }

    /// Check a remote IP against both sets of rules.
    pub fn check(&self, ip: IpAddr) -> Result<(), ConnectionError> {
        let ip = ip.to_canonical();
        if self.addresses.contains(&ip) {
            return Err(ConnectionError::AddressBlocked { ip });
        }
        if self.in_blocked_subnet(ip) {
            return Err(ConnectionError::SubnetBlocked { ip });
        }
        Ok(())
    }

    /// Record denials here because failed transports never reach swarm admission.
    pub fn admit(&self, ip: IpAddr, endpoint: Endpoint) -> io::Result<()> {
        self.check(ip).map_err(|error| {
            let reason = match error {
                ConnectionError::AddressBlocked { .. } => "blocked_address",
                ConnectionError::SubnetBlocked { .. } => "blocked_subnet",
                _ => unreachable!("socket checks only reject addresses and subnets"),
            };
            Metrics::record_block_reason(endpoint, reason);
            io::Error::new(io::ErrorKind::PermissionDenied, error)
        })
    }

    /// Wake matching sockets even when they are idle or still negotiating Noise.
    fn disconnect(&mut self, subnet: IpNet) {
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
    pub fn register(
        stream: TcpStream,
        gate: Arc<Mutex<SocketGate>>,
        endpoint: Endpoint,
    ) -> io::Result<Self> {
        let ip = stream.0.peer_addr()?.ip().to_canonical();
        let mut state = SocketGate::lock(&gate);
        state.admit(ip, endpoint)?;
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

    #[test]
    fn mapped_address_and_subnet_rules_unblock_independently() {
        let mut gate = SocketGate::default();
        let native = "192.0.2.9".parse().unwrap();
        let mapped = "::ffff:192.0.2.9".parse().unwrap();
        gate.block_addr(native);
        gate.block_subnet("::ffff:192.0.2.7/120".parse().unwrap());
        assert!(
            matches!(gate.check(mapped), Err(ConnectionError::AddressBlocked { ip }) if ip == native)
        );

        gate.unblock_addr(mapped);
        assert!(
            matches!(gate.check(mapped), Err(ConnectionError::SubnetBlocked { ip }) if ip == native)
        );
        gate.unblock_subnet("192.0.2.0/24".parse().unwrap());
        gate.check(mapped).unwrap();
    }

    #[tokio::test]
    async fn poisoned_gate_allows_cleanup_and_preserves_blocks() {
        let mut gate = ConnectionGater::default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let socket =
            GatedSocket::register(TcpStream(stream), Arc::clone(&gate.sockets), Endpoint::Dialer)
                .unwrap();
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
        let err =
            GatedSocket::register(TcpStream(stream), Arc::clone(&gate.sockets), Endpoint::Dialer)
                .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }
}
