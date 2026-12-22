//! Optional admin JSON-RPC handler.
//!
//! Provides `admin_startProposer`, `admin_stopProposer`, and `admin_proposerRunning` JSON-RPC
//! methods for controlling the proposer driver at runtime.
//!
//! `admin_stopProposer` cancels the active proving pipeline and waits for any in-flight L1
//! transaction to settle before returning (without closing `SimpleTxManager`, so
//! `admin_startProposer` can reuse it). It is cancel-safe and can be retried if a client times out
//! while waiting for settlement.
//! While a stop is draining, `admin_startProposer` fails fast instead of blocking.

use std::{net::SocketAddr, sync::Arc};

use eyre::Context;
use jsonrpsee::{
    core::RpcResult,
    server::{RpcModule, Server, ServerHandle},
    types::ErrorObjectOwned,
};
use tracing::info;

use crate::driver::ProposerDriverControl;

/// Bound admin JSON-RPC server ready to start accepting requests.
#[derive(Debug)]
pub struct BoundAdminServer {
    server: Server,
    module: RpcModule<()>,
    local_addr: SocketAddr,
}

impl BoundAdminServer {
    /// Returns the local address the server is bound to.
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Starts accepting JSON-RPC requests.
    pub fn start(self) -> ServerHandle {
        info!(addr = %self.local_addr, "admin RPC server listening");
        self.server.start(self.module)
    }
}

/// Admin JSON-RPC server backed by a [`ProposerDriverControl`] handle.
#[derive(Debug)]
pub struct ProposerAdminApiServerImpl;

impl ProposerAdminApiServerImpl {
    /// Bind the admin server on the given socket address without accepting requests yet.
    pub async fn bind(
        addr: SocketAddr,
        driver: Arc<dyn ProposerDriverControl>,
    ) -> eyre::Result<BoundAdminServer> {
        let server =
            Server::builder().build(addr).await.wrap_err("failed to bind admin RPC server")?;
        let local_addr =
            server.local_addr().wrap_err("failed to get admin server local address")?;
        let module = Self::module(driver)?;
        Ok(BoundAdminServer { server, module, local_addr })
    }

    /// Bind and start the admin server on the given socket address.
    pub async fn spawn(
        addr: SocketAddr,
        driver: Arc<dyn ProposerDriverControl>,
    ) -> eyre::Result<ServerHandle> {
        Self::bind(addr, driver).await.map(BoundAdminServer::start)
    }

    /// Build the admin RPC module.
    pub fn module(driver: Arc<dyn ProposerDriverControl>) -> eyre::Result<RpcModule<()>> {
        let mut module = RpcModule::new(());

        let start_driver = Arc::clone(&driver);
        module
            .register_async_method("admin_startProposer", move |_, _, _| {
                let driver = Arc::clone(&start_driver);
                async move { driver.start_proposer().await.map_err(|e| Self::rpc_error(e.to_string())) }
            })
            .wrap_err("failed to register admin_startProposer")?;

        let stop_driver = Arc::clone(&driver);
        module
            .register_async_method("admin_stopProposer", move |_, _, _| {
                let driver = Arc::clone(&stop_driver);
                async move { driver.stop_proposer().await.map_err(|e| Self::rpc_error(e.to_string())) }
            })
            .wrap_err("failed to register admin_stopProposer")?;

        module
            .register_method("admin_proposerRunning", move |_, _, _| {
                RpcResult::Ok(driver.is_running())
            })
            .wrap_err("failed to register admin_proposerRunning")?;

        Ok(module)
    }

    /// Convert a driver control error into a JSON-RPC error object.
    pub fn rpc_error(msg: String) -> ErrorObjectOwned {
        ErrorObjectOwned::owned(-32000, msg, None::<()>)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use async_trait::async_trait;

    use super::*;
    use crate::driver::DriverControlError;

    #[derive(Debug, Default)]
    struct MockDriver {
        running: AtomicBool,
    }

    #[async_trait]
    impl ProposerDriverControl for MockDriver {
        async fn start_proposer(&self) -> Result<(), DriverControlError> {
            self.running.store(true, Ordering::Release);
            Ok(())
        }

        async fn stop_proposer(&self) -> Result<(), DriverControlError> {
            self.running.store(false, Ordering::Release);
            Ok(())
        }

        fn is_running(&self) -> bool {
            self.running.load(Ordering::Acquire)
        }
    }

    #[tokio::test]
    async fn module_registers_admin_methods() {
        let driver: Arc<dyn ProposerDriverControl> = Arc::new(MockDriver::default());
        let module = ProposerAdminApiServerImpl::module(driver).unwrap();
        let params = Vec::<()>::new();

        let running: bool = module.call("admin_proposerRunning", params.clone()).await.unwrap();
        assert!(!running);

        let _: () = module.call("admin_startProposer", params.clone()).await.unwrap();
        let running: bool = module.call("admin_proposerRunning", params.clone()).await.unwrap();
        assert!(running);

        let _: () = module.call("admin_stopProposer", params.clone()).await.unwrap();
        let running: bool = module.call("admin_proposerRunning", params).await.unwrap();
        assert!(!running);
    }

    #[tokio::test]
    async fn bind_rejects_occupied_port_before_start() {
        let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = occupied.local_addr().unwrap();
        let driver: Arc<dyn ProposerDriverControl> = Arc::new(MockDriver::default());

        let err = ProposerAdminApiServerImpl::bind(addr, driver)
            .await
            .expect_err("binding an occupied admin port should fail fast");
        assert!(err.to_string().contains("failed to bind admin RPC server"), "got: {err}");
    }
}
