//! The reads that need the pool, forwarded to the copy that leads.

use std::sync::atomic::Ordering;

use jsonrpsee::{
    core::{ClientError, client::ClientT, traits::ToRpcParams},
    types::{ErrorObjectOwned, Params, error::INTERNAL_ERROR_CODE},
};
use serde_json::value::RawValue;

use crate::{Ingress, Refusal};

/// The reads forwarded to the leader. Every block tag goes there: only `pending` needs the pool,
/// and routing by tag belongs to the proxy in front.
pub const FORWARDED_READS: [&str; 3] =
    ["eth_getTransactionCount", "eth_getTransactionByHash", "base_transactionStatus"];

/// Most forwarded reads in flight at once. Each holds a connection to the leader, which also
/// builds blocks, and a read flood must not take its connection slots.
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
    /// Forwards `method` with `params` to the copy that leads, and returns its answer, errors
    /// included. With no copy known to lead, or [`MAX_READS`] reads in flight, the user is told
    /// to retry at once.
    pub async fn forward(
        &self,
        method: &str,
        params: RawParams,
    ) -> Result<Box<RawValue>, ErrorObjectOwned> {
        let Some(copy) = self.leader.load(Ordering::Relaxed).checked_sub(1) else {
            let why = "no copy leads at the moment; retry later";
            return Err(ErrorObjectOwned::owned(Refusal::UNKNOWN, why, None::<()>));
        };
        let Ok(_permit) = self.reads.try_acquire() else {
            let why = "too many reads in flight; retry later";
            return Err(ErrorObjectOwned::owned(Refusal::LATER, why, None::<()>));
        };
        match self.copies[copy].reads.request(method, params).await {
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
