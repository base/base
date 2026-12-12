//! The JSON-RPC server.

use std::{net::SocketAddr, sync::Arc};

use alloy_primitives::Bytes;
use base_health::EthHealthCheckLayer;
use base_mempool_check::CheckConfig;
use base_mempool_rpc::{
    DEFAULT_MAX_VALIDITY_PREDICATES, SendRawTransactionValidityOptions, TransactionValidity,
};
use jsonrpsee::{
    RpcModule,
    server::{ServerBuilder, ServerConfig, ServerHandle},
    types::{ErrorObjectOwned, error::METHOD_NOT_FOUND_CODE},
};

use crate::{FORWARDED_READS, Ingress, Method, RawParams, SYNC_REFUSAL};

/// Most open connections. A submission holds its connection until a replica that may lead answers
/// or every such replica has let it go, and a forwarded read until the leader answers it, so this
/// bounds the requests in flight. The value is not derived from anything yet: it waits for the
/// load benchmark to measure it.
pub const MAX_CONNECTIONS: u32 = 4_096;

/// Most bytes of one predicate in JSON: a storage predicate with every field at its longest is
/// about 330.
pub const MAX_PREDICATE_JSON_BYTES: usize = 512;

/// Most bytes of a request around its transaction and predicates: the JSON-RPC envelope, the
/// method name and the predicates' signature.
pub const ENVELOPE_BYTES: usize = 1024;

/// Most bytes of one request: the largest submission, a transaction of
/// [`CheckConfig::DEFAULT_MAX_TX_BYTES`] in hex with the most predicates, plus its envelope.
/// The proxy in front of the ingress sends one submission per request. A JSON-RPC batch of
/// smaller calls also fits, and the server runs its calls one after another, so a connection
/// still has one call in flight. The server's default, 10 megabytes, let each of
/// [`MAX_CONNECTIONS`] hold far more than that.
pub const MAX_REQUEST_BYTES: u32 = (2 * CheckConfig::DEFAULT_MAX_TX_BYTES
    + DEFAULT_MAX_VALIDITY_PREDICATES * MAX_PREDICATE_JSON_BYTES
    + ENVELOPE_BYTES) as u32;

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
            .max_request_body_size(MAX_REQUEST_BYTES)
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
