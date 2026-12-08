//! The ingress: its copies, the leader it learned, and starting and stopping it.

use std::{
    net::SocketAddr,
    sync::{Arc, atomic::AtomicUsize},
};

use base_mempool_check::{Check, CheckConfig};
use jsonrpsee::{core::ClientError, server::ServerHandle};
use tokio::{task::JoinHandle, time::Instant};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::{Copy, IngressConfig, Limits, Server};

/// The stateless ingress. It refuses what needs no state to refuse, sends every other
/// transaction to every copy of the mempool, and answers the user with the verdict of the copy
/// that leads. It holds no transaction past its delivery.
#[derive(Debug)]
pub struct Ingress {
    /// The stateless part of the mempool's check.
    pub check: Check,
    /// The copies: the sequencers first, then the observers.
    pub copies: Vec<Copy>,
    /// One plus the index of the copy that last answered as the leader; 0 before any did.
    pub leader: Arc<AtomicUsize>,
    /// Timeouts and the outbox bound.
    pub limits: Limits,
}

impl Ingress {
    /// Starts the ingress: a task per copy, and the server once it listens.
    pub async fn start(config: IngressConfig) -> std::io::Result<IngressHandle> {
        let stop = CancellationToken::new();
        let leader = Arc::new(AtomicUsize::new(0));
        let urls = config.sequencers.iter().map(|url| (url, true));
        let urls = urls.chain(config.observers.iter().map(|url| (url, false)));
        let mut copies = Vec::new();
        let mut tasks = Vec::new();
        for (index, (url, may_lead)) in urls.enumerate() {
            let (copy, task) =
                Copy::new(url, index, may_lead, Arc::clone(&leader), config.limits, stop.clone())
                    .map_err(|error: ClientError| std::io::Error::other(error.to_string()))?;
            copies.push(copy);
            tasks.push(tokio::spawn(task.run()));
        }
        let check_config = CheckConfig {
            signature_mode: config.signature_mode,
            ..CheckConfig::new(config.chain_id)
        };
        let ingress =
            Self { check: Check::new(check_config), copies, leader, limits: config.limits };
        let (server, local_addr) = match Server::start(config.listen, Arc::new(ingress)).await {
            Ok(server) => server,
            Err(error) => {
                stop.cancel();
                return Err(error);
            }
        };
        info!(address = %local_addr, sequencers = config.sequencers.len(), observers = config.observers.len(), "ingress listening");
        Ok(IngressHandle { server, local_addr, tasks, stop, limits: config.limits })
    }
}

/// A running ingress.
#[derive(Debug)]
pub struct IngressHandle {
    server: ServerHandle,
    local_addr: SocketAddr,
    tasks: Vec<JoinHandle<()>>,
    stop: CancellationToken,
    limits: Limits,
}

impl IngressHandle {
    /// Where the server listens.
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Stops the ingress and drains it: the server stops listening and finishes the calls in
    /// flight, then each copy gets what its outbox still holds. A copy that has not taken it
    /// within [`Limits::request`] loses it.
    pub async fn stop(self) {
        if self.server.stop().is_ok() {
            self.server.stopped().await;
        }
        self.stop.cancel();
        let deadline = Instant::now() + self.limits.request;
        for task in self.tasks {
            let abort = task.abort_handle();
            if tokio::time::timeout_at(deadline, task).await.is_err() {
                warn!("a copy did not take its outbox before the deadline");
                abort.abort();
            }
        }
    }
}
