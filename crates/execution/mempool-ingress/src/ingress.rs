//! The ingress: its copies, the leader it learned, and starting and stopping it.

use core::time::Duration;
use std::{
    net::SocketAddr,
    sync::{Arc, atomic::AtomicUsize},
};

use base_mempool_check::{Check, CheckConfig};
use jsonrpsee::server::ServerHandle;
use tokio::{sync::Semaphore, task::JoinHandle, time::Instant};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::{Copy, CopyTask, IngressConfig, Limits, MAX_READS, Server};

/// The stateless ingress. It refuses what needs no state to refuse, sends every other
/// transaction to every copy of the mempool, and answers the user with the verdict of the copy
/// that leads. It holds no transaction past its delivery.
#[derive(Debug)]
pub struct Ingress {
    /// The stateless part of the mempool's check.
    pub check: Check,
    /// The copies: the sequencers first, then the observers.
    pub copies: Vec<Arc<Copy>>,
    /// One plus the index of the copy reads are forwarded to: the last that answered as the
    /// leader, while it still does. 0 for none.
    pub leader: Arc<AtomicUsize>,
    /// Timeouts and the outbox bound.
    pub limits: Limits,
    /// Room for the forwarded reads in flight, [`MAX_READS`].
    pub reads: Semaphore,
}

impl Ingress {
    /// Starts the ingress: a task per copy, and the server once it listens.
    pub async fn start(config: IngressConfig) -> eyre::Result<IngressHandle> {
        let stop = CancellationToken::new();
        let leader = Arc::new(AtomicUsize::new(0));
        let urls = config.sequencers.iter().map(|url| (url, true));
        let urls = urls.chain(config.observers.iter().map(|url| (url, false)));
        let mut tasks = Vec::new();
        for (index, (url, may_lead)) in urls.enumerate() {
            let (copy, rx) = Copy::new(url, index, may_lead, &config.limits)?;
            let leader = Arc::clone(&leader);
            tasks.push(CopyTask { copy, rx, leader, limits: config.limits, stop: stop.clone() });
        }
        let copies = tasks.iter().map(|task| Arc::clone(&task.copy)).collect();
        let tasks = tasks.into_iter().map(|task| tokio::spawn(task.run())).collect();
        let check_config = CheckConfig {
            signature_mode: config.signature_mode,
            ..CheckConfig::new(config.chain_id)
        };
        let ingress = Self {
            check: Check::new(check_config),
            copies,
            leader,
            limits: config.limits,
            reads: Semaphore::new(MAX_READS),
        };
        let (server, local_addr) = match Server::start(config.listen, Arc::new(ingress)).await {
            Ok(server) => server,
            Err(error) => {
                stop.cancel();
                return Err(error.into());
            }
        };
        info!(address = %local_addr, sequencers = config.sequencers.len(), observers = config.observers.len(), "ingress listening");
        Ok(IngressHandle { server, local_addr, tasks, stop, drain: config.limits.request })
    }
}

/// A running ingress.
#[derive(Debug)]
pub struct IngressHandle {
    server: ServerHandle,
    local_addr: SocketAddr,
    tasks: Vec<JoinHandle<()>>,
    stop: CancellationToken,
    drain: Duration,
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
        let deadline = Instant::now() + self.drain;
        for task in self.tasks {
            let abort = task.abort_handle();
            if tokio::time::timeout_at(deadline, task).await.is_err() {
                warn!("a copy did not take its outbox before the deadline");
                abort.abort();
            }
        }
    }
}
