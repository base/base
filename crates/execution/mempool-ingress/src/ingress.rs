//! The ingress: its replicas, the leader it learned, and starting and stopping it.

use core::time::Duration;
use std::{
    net::SocketAddr,
    sync::{Arc, atomic::AtomicUsize},
};

use base_mempool_check::{Check, CheckConfig};
use jsonrpsee::server::ServerHandle;
use tokio::{task::JoinHandle, time::Instant};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::{IngressConfig, Limits, Replica, ReplicaTask, Server};

/// The stateless ingress. It refuses what needs no state to refuse, sends every other transaction
/// to every replica of the mempool, and answers the user with the verdict of the replica that
/// leads. It holds no transaction past its delivery.
#[derive(Debug)]
pub struct Ingress {
    /// The stateless part of the mempool's check.
    pub check: Check,
    /// The replicas: the sequencers first, then the shadow builders.
    pub replicas: Vec<Arc<Replica>>,
    /// One plus the index of the replica reads are forwarded to: the last that answered as the
    /// leader, until another does or its call fails. 0 for none.
    pub leader: Arc<AtomicUsize>,
    /// Timeouts and the outbox bound.
    pub limits: Limits,
}

impl Ingress {
    /// Starts the ingress: a task per replica, and the server once it listens.
    pub async fn start(config: IngressConfig) -> eyre::Result<IngressHandle> {
        let stop = CancellationToken::new();
        let leader = Arc::new(AtomicUsize::new(0));
        let urls = config.sequencers.iter().map(|url| (url, true));
        let urls = urls.chain(config.shadow_builders.iter().map(|url| (url, false)));
        let mut tasks = Vec::new();
        for (index, (url, may_lead)) in urls.enumerate() {
            let (replica, rx) = Replica::new(url, index, may_lead, &config.limits)?;
            let leader = Arc::clone(&leader);
            tasks.push(ReplicaTask {
                replica,
                rx,
                leader,
                limits: config.limits,
                stop: stop.clone(),
            });
        }
        let replicas = tasks.iter().map(|task| Arc::clone(&task.replica)).collect();
        let tasks = tasks.into_iter().map(|task| tokio::spawn(task.run())).collect();
        let check_config = CheckConfig {
            signature_mode: config.signature_mode,
            ..CheckConfig::new(config.chain_id)
        };
        let ingress =
            Self { check: Check::new(check_config), replicas, leader, limits: config.limits };
        let (server, local_addr) = match Server::start(config.listen, Arc::new(ingress)).await {
            Ok(server) => server,
            Err(error) => {
                stop.cancel();
                return Err(error.into());
            }
        };
        info!(address = %local_addr, sequencers = config.sequencers.len(), shadow_builders = config.shadow_builders.len(), "ingress listening");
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
    /// flight, then each replica gets what its outbox still holds. A replica that has not taken it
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
                warn!("a replica did not take its outbox before the deadline");
                abort.abort();
            }
        }
    }
}
