//! The JSON-RPC server, with explicit limits.

use std::{net::SocketAddr, sync::Arc};

use alloy_primitives::Bytes;
use base_execution_txpool::{SendRawTransactionValidityOptions, TransactionValidity};
use base_health::EthHealthCheckLayer;
use jsonrpsee::{
    RpcModule,
    server::{BatchRequestConfig, ServerBuilder, ServerConfig, ServerHandle},
    types::{ErrorObjectOwned, error::METHOD_NOT_FOUND_CODE},
};

use crate::{FORWARDED_READS, Ingress, Method, RawParams, SYNC_REFUSAL};

/// Most open connections. A submission is held up to [`crate::Limits::verdict`], so connections
/// are the ingress's concurrency: 100 would serve 33 submissions a second while no copy leads.
pub const MAX_CONNECTIONS: u32 = 4_096;

/// Most calls in one batch request, so one request cannot fan out tens of thousands of items.
pub const MAX_BATCH: u32 = 100;

/// Largest request and response body: 10 MB.
pub const MAX_BODY_BYTES: u32 = 10_000_000;

/// The ingress's JSON-RPC server.
#[derive(Debug, Clone, Copy)]
pub struct Server;

impl Server {
    /// Starts serving `ingress` on `listen`, and returns the server and where it listens. A
    /// plain `GET /` answers 200 for liveness and readiness probes: readiness is listening.
    pub async fn start(
        listen: SocketAddr,
        ingress: Arc<Ingress>,
    ) -> std::io::Result<(ServerHandle, SocketAddr)> {
        let config = ServerConfig::builder()
            .max_connections(MAX_CONNECTIONS)
            .set_batch_request_config(BatchRequestConfig::Limit(MAX_BATCH))
            .max_request_body_size(MAX_BODY_BYTES)
            .max_response_body_size(MAX_BODY_BYTES)
            .build();
        let server = ServerBuilder::default()
            .set_config(config)
            .set_http_middleware(tower::ServiceBuilder::new().layer(EthHealthCheckLayer))
            .build(listen)
            .await?;
        let local_addr = server.local_addr()?;
        Ok((server.start(Self::module(ingress)), local_addr))
    }

    /// The methods: the two submissions, the forwarded reads, and the sync refusal. Anything
    /// else is `-32601`.
    pub fn module(ingress: Arc<Ingress>) -> RpcModule<Ingress> {
        let mut module = RpcModule::from_arc(ingress);
        module
            .register_async_method(Method::Raw.name(), |params, ingress, _| async move {
                let (raw,): (Bytes,) = params.parse()?;
                ingress.submit(raw, TransactionValidity::default(), Method::Raw).await
            })
            .expect("unique method names");
        module
            .register_async_method(Method::Validity.name(), |params, ingress, _| async move {
                let (raw, options): (Bytes, SendRawTransactionValidityOptions) = params.parse()?;
                ingress.submit(raw, options.into(), Method::Validity).await
            })
            .expect("unique method names");
        for method in FORWARDED_READS {
            module
                .register_async_method(method, move |params, ingress, _| async move {
                    ingress.forward(method, RawParams::new(&params)).await
                })
                .expect("unique method names");
        }
        module
            .register_method("eth_sendRawTransactionSync", |_, _, _| {
                Err::<(), _>(ErrorObjectOwned::owned(
                    METHOD_NOT_FOUND_CODE,
                    SYNC_REFUSAL,
                    None::<()>,
                ))
            })
            .expect("unique method names");
        module
    }
}
