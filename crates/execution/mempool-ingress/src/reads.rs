//! The reads that need the pool, forwarded to the replica that leads.

use std::sync::atomic::Ordering;

use base_mempool_rpc::SubmitError;
use jsonrpsee::{
    core::{ClientError, client::ClientT, traits::ToRpcParams},
    types::{ErrorObjectOwned, Params, error::INTERNAL_ERROR_CODE},
};
use serde_json::value::RawValue;

use crate::Ingress;

/// The reads forwarded to the leader. Every block tag goes there: only `pending` needs the pool,
/// and routing by tag belongs to the proxy in front.
pub const FORWARDED_READS: [&str; 3] =
    ["eth_getTransactionCount", "eth_getTransactionByHash", "base_transactionStatus"];

/// Most forwarded reads one ingress has in flight to the leader; more wait for a slot. Each holds
/// one of the leader's connections, of which a reth node accepts 500 by default
/// (`--rpc.max-connections`), and the leader needs some for the batches and the reloads: at 64,
/// seven ingresses' reads leave it more than 50.
pub const MAX_READS: usize = 64;

/// Why `eth_sendRawTransactionSync` is refused.
pub const SYNC_REFUSAL: &str = "not served here: send through eth_sendRawTransaction, or through \
                                an RPC node, which forwards and waits for the receipt";

/// A call's params, forwarded as they came.
#[derive(Debug)]
pub struct RawParams(pub Option<Box<RawValue>>);

impl RawParams {
    /// The params of a call the server already parsed, so they are valid JSON.
    pub fn new(params: &Params<'_>) -> Self {
        Self(params.as_str().and_then(|raw| RawValue::from_string(raw.to_owned()).ok()))
    }
}

impl ToRpcParams for RawParams {
    fn to_rpc_params(self) -> Result<Option<Box<RawValue>>, serde_json::Error> {
        Ok(self.0)
    }
}

impl Ingress {
    /// Forwards `method` with `params` to the replica that leads, and returns its answer, errors
    /// included. With no replica known to lead, the user is told to retry at once. The request
    /// timeout bounds the whole read, the wait for one of the [`MAX_READS`] slots included.
    pub async fn forward(
        &self,
        method: &str,
        params: RawParams,
    ) -> Result<Box<RawValue>, ErrorObjectOwned> {
        let Some(replica) = self.leader.load(Ordering::Relaxed).checked_sub(1) else {
            let why = "no replica leads at the moment; retry later";
            return Err(ErrorObjectOwned::owned(SubmitError::UNKNOWN, why, None::<()>));
        };
        let read = self.replicas[replica].reads.request(method, params);
        let Ok(answer) = tokio::time::timeout(self.limits.request, read).await else {
            return Err(ErrorObjectOwned::owned(
                INTERNAL_ERROR_CODE,
                "the leader did not answer in time",
                None::<()>,
            ));
        };
        match answer {
            Ok(answer) => Ok(answer),
            Err(ClientError::Call(error)) => Err(error),
            Err(error) => Err(ErrorObjectOwned::owned(
                INTERNAL_ERROR_CODE,
                format!("the leader did not answer: {error}"),
                None::<()>,
            )),
        }
    }
}
