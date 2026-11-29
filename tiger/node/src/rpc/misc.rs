//! Methods that read no chain state, answered as base-reth answers them on a Base RPC node: no
//! local accounts or mining, an empty transaction pool, and the devp2p network's peer count.

use alloy_primitives::{Bytes, U64, keccak256};
use serde_json::{Value, json};

use super::param;
use crate::{Node, RpcError};

/// reth's `eth_protocolVersion` answer.
const PROTOCOL_VERSION: u64 = 5;

impl Node {
    /// Answers the stateless `eth_`, `net_`, `web3_` and `txpool_` methods; `None` for others.
    pub(super) fn rpc_misc(&self, method: &str, p: &Value) -> Option<Result<Value, RpcError>> {
        let empty_pool = || json!({ "pending": {}, "queued": {} });
        Some(Ok(match method {
            "eth_protocolVersion" => json!(U64::from(PROTOCOL_VERSION)),
            "eth_accounts" => json!([]),
            "eth_hashrate" => json!("0x0"),
            // reth's `unimplemented` for the miner methods it leaves to the payload builder.
            "eth_mining" | "eth_coinbase" => return Some(Err(RpcError::internal("unimplemented".into()))),
            // The node holds no keys: every account a request could sign with is unknown.
            "eth_sign" | "eth_signTransaction" | "eth_sendTransaction" => {
                return Some(Err(RpcError::new(-32602, "unknown account")));
            }
            "net_listening" => json!(true),
            "net_peerCount" => {
                let network = self.sync.get().and_then(|sync| sync.network.as_ref());
                json!(U64::from(network.map_or(0, |network| network.peer_count())))
            }
            "web3_sha3" => match param::<Bytes>(p, 0) {
                Ok(input) => json!(keccak256(input)),
                Err(error) => return Some(Err(error)),
            },
            "txpool_status" => json!({ "pending": "0x0", "queued": "0x0" }),
            "txpool_content" | "txpool_contentFrom" | "txpool_inspect" => empty_pool(),
            _ => return None,
        }))
    }
}
