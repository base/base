use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use anyhow::Context;
use axum::{Router, http::header::CONTENT_TYPE, routing::get};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing::info;

/// Liveness endpoint of the process.
#[derive(Debug)]
pub struct HealthServer {
    listener: TcpListener,
}

impl HealthServer {
    /// Address that deployments probe.
    pub const ADDRESS: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 3001);

    /// Binds the listener, so an occupied port fails startup.
    pub async fn bind(address: SocketAddr) -> anyhow::Result<Self> {
        let listener = TcpListener::bind(address)
            .await
            .with_context(|| format!("failed to bind health server to {address}"))?;
        Ok(Self { listener })
    }

    /// Serves `GET /_health` until cancelled.
    pub async fn run(self, cancel: CancellationToken) -> anyhow::Result<()> {
        info!(address = %self.listener.local_addr()?, "started health server");
        let app = Router::new().route(
            "/_health",
            get(async || ([(CONTENT_TYPE, "application/json")], r#"{"status":"healthy"}"#)),
        );
        axum::serve(self.listener, app).with_graceful_shutdown(cancel.cancelled_owned()).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn serves_health_until_cancelled() {
        let server = HealthServer::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let address = server.listener.local_addr().unwrap();
        let cancel = CancellationToken::new();
        let task = tokio::spawn(server.run(cancel.clone()));

        let response = reqwest::get(format!("http://{address}/_health")).await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.text().await.unwrap(), r#"{"status":"healthy"}"#);

        cancel.cancel();
        task.await.unwrap().unwrap();
    }
}
