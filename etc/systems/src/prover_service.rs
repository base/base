//! In-process prover-service JSON-RPC server backed by a Postgres testcontainer.

use std::{net::SocketAddr, num::NonZeroU32, time::Duration};

use base_prover_service::{ProverServiceServer, ServerConfig, WorkerApiConfig, WorkerQueueConfig};
use base_prover_service_db::{DatabaseConfig, ProofRequestRepo};
use base_prover_service_protocol::{ProverRequesterApiServer, ProverWorkerApiServer};
use eyre::{Result, WrapErr};
use jsonrpsee::server::{Server, ServerHandle};
use sqlx::postgres::PgSslMode;
use testcontainers::{ContainerAsync, runners::AsyncRunner};
use testcontainers_modules::postgres::Postgres;
use tracing::info;
use url::Url;

/// Production default shared with the prover-service binary.
const MAX_PROOF_RETRIES: i32 = 3;
/// Dry-run SP1 execute can outlive the production 300s default lock.
const DEFAULT_LOCK_DURATION_SECONDS: u32 = 1800;
const MAX_LOCK_DURATION_SECONDS: u32 = 3600;
const TEST_DB_MAX_CONNECTIONS: NonZeroU32 = NonZeroU32::new(5).unwrap();
const TEST_DB_CONNECTION_TIMEOUT: Duration = Duration::from_secs(5);

/// In-process prover-service requester and worker JSON-RPC on one listen address.
pub struct InProcessProverService {
    /// Shared requester and worker JSON-RPC URL.
    url: Url,
    server_handle: Option<ServerHandle>,
    _postgres: ContainerAsync<Postgres>,
}

impl std::fmt::Debug for InProcessProverService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InProcessProverService").field("url", &self.url).finish_non_exhaustive()
    }
}

impl InProcessProverService {
    /// Starts Postgres, applies prover-service migrations, and binds JSON-RPC on `127.0.0.1:0`.
    pub async fn start() -> Result<Self> {
        let postgres = Postgres::default()
            .start()
            .await
            .wrap_err("failed to start prover-service Postgres testcontainer")?;
        let port = postgres
            .get_host_port_ipv4(5432)
            .await
            .wrap_err("failed to map prover-service Postgres port")?;
        let db_config = DatabaseConfig {
            host: "127.0.0.1".to_string(),
            port,
            database: "postgres".to_string(),
            username: "postgres".to_string(),
            password: "postgres".to_string(),
            ssl_mode: PgSslMode::Disable,
            max_connections: TEST_DB_MAX_CONNECTIONS,
            connection_timeout: TEST_DB_CONNECTION_TIMEOUT,
        };
        let pool = db_config.init_pool().await.map_err(|error| {
            eyre::eyre!("failed to connect to prover-service Postgres: {error:#}")
        })?;
        sqlx::migrate!("../../crates/proof/prover-service/db/migrations")
            .run(&pool)
            .await
            .wrap_err("failed to apply prover-service migrations")?;
        let repo = ProofRequestRepo::new(pool);

        let server_config = ServerConfig {
            max_proof_retries: MAX_PROOF_RETRIES,
            worker: WorkerApiConfig::new(
                DEFAULT_LOCK_DURATION_SECONDS,
                MAX_LOCK_DURATION_SECONDS,
                WorkerApiConfig::DEFAULT_MAX_TEE_CLAIM_AGE_SECONDS,
                WorkerApiConfig::DEFAULT_MAX_ZK_CLAIM_AGE_SECONDS,
            ),
            worker_queue: WorkerQueueConfig::default(),
        };

        let server = ProverServiceServer::new(repo, server_config);
        let mut module = ProverWorkerApiServer::into_rpc(server.clone());
        module
            .merge(ProverRequesterApiServer::into_rpc(server))
            .wrap_err("requester and worker namespaces should not collide")?;

        let addr: SocketAddr =
            "127.0.0.1:0".parse().wrap_err("test listen address should parse")?;
        let rpc_server = Server::builder()
            .build(addr)
            .await
            .wrap_err("failed to bind prover-service JSON-RPC")?;
        let local_addr = rpc_server
            .local_addr()
            .wrap_err("failed to read prover-service JSON-RPC listen address")?;
        let server_handle = rpc_server.start(module);
        let url = Url::parse(&format!("http://{local_addr}"))
            .wrap_err("failed to parse prover-service JSON-RPC URL")?;
        info!(url = %url, "started in-process prover-service");

        Ok(Self { url, server_handle: Some(server_handle), _postgres: postgres })
    }

    /// Returns the shared requester and worker JSON-RPC URL.
    pub const fn url(&self) -> &Url {
        &self.url
    }
}

impl Drop for InProcessProverService {
    fn drop(&mut self) {
        if let Some(handle) = self.server_handle.take() {
            let _ = handle.stop();
        }
    }
}
