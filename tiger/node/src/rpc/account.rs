//! `eth_getAccount`, `eth_getAccountInfo` and `eth_getStorageValues`: reth's account and batched
//! storage reads, over the same state as `eth_getBalance` and `eth_getProof`.

use std::collections::HashMap;

use alloy_primitives::{Address, B256, KECCAK256_EMPTY, U256};
use alloy_serde::JsonStorageKey;
use serde_json::{Value, json};

use super::param;
use crate::{Node, RpcError};

/// reth's `DEFAULT_MAX_STORAGE_VALUES_SLOTS`: the most slots one `eth_getStorageValues` reads.
const MAX_STORAGE_VALUES_SLOTS: usize = 1024;

impl Node {
    /// Answers the account reads; `None` for other methods.
    pub(super) fn rpc_account(&self, method: &str, p: &Value) -> Option<Result<Value, RpcError>> {
        Some(match method {
            "eth_getAccount" => self.get_account(p),
            "eth_getAccountInfo" => self.get_account_info(p),
            "eth_getStorageValues" => self.storage_values(p),
            _ => return None,
        })
    }

    /// The account's trie fields, its storage root included; `null` for no account. Bounded by
    /// the proof window, as `eth_getProof` is.
    fn get_account(&self, p: &Value) -> Result<Value, RpcError> {
        let address: Address = param(p, 0)?;
        self.ensure_within_proof_window(p.get(1))?;
        let block = self.state_block(p.get(1))?;
        let exists = {
            let chain = self.chain.read().expect("chain lock");
            self.rpc_state(&chain, &block)?.account(&address)?.is_some()
        };
        if !exists {
            return Ok(Value::Null);
        }
        let proof = self.proof(&block, address, &[])?;
        Ok(json!({
            "nonce": proof["nonce"],
            "balance": proof["balance"],
            "storageRoot": proof["storageHash"],
            "codeHash": proof["codeHash"],
        }))
    }

    /// The account's balance, nonce and code; zeros and empty code for no account.
    fn get_account_info(&self, p: &Value) -> Result<Value, RpcError> {
        let address: Address = param(p, 0)?;
        let block = self.state_block(p.get(1))?;
        let chain = self.chain.read().expect("chain lock");
        let state = self.rpc_state(&chain, &block)?;
        let Some(account) = state.account(&address)? else {
            return Ok(json!({ "balance": "0x0", "nonce": "0x0", "code": "0x" }));
        };
        let code = if account.code_hash == KECCAK256_EMPTY { Default::default() } else { state.code(&account.code_hash)? };
        Ok(json!({ "balance": account.balance, "nonce": alloy_primitives::U64::from(account.nonce), "code": code }))
    }

    /// The values of the slots each address lists, in their order.
    fn storage_values(&self, p: &Value) -> Result<Value, RpcError> {
        let requests: HashMap<Address, Vec<JsonStorageKey>> = param(p, 0)?;
        if requests.is_empty() {
            return Err(RpcError::invalid_params("empty request".into()));
        }
        let total: usize = requests.values().map(Vec::len).sum();
        if total > MAX_STORAGE_VALUES_SLOTS {
            return Err(RpcError::invalid_params(format!(
                "total slot count {total} exceeds limit {MAX_STORAGE_VALUES_SLOTS}"
            )));
        }
        let block = self.state_block(p.get(1))?;
        let chain = self.chain.read().expect("chain lock");
        let state = self.rpc_state(&chain, &block)?;
        let mut values = serde_json::Map::with_capacity(requests.len());
        for (address, slots) in requests {
            let slots = slots
                .iter()
                .map(|slot| state.storage(&address, &U256::from_be_bytes(slot.as_b256().0)).map(B256::from))
                .collect::<Result<Vec<_>, _>>()?;
            values.insert(address.to_string().to_lowercase(), json!(slots));
        }
        Ok(Value::Object(values))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::super::test_utils::{REVERTER, node, reply};

    fn call(node: &crate::Node, method: &str, params: Value) -> Value {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        reply(node, &body.to_string()).expect("a request is answered")
    }

    #[test]
    fn account_reads_answer_as_reth() {
        let node = node();
        let funded = "0x0000000000000000000000000000000000000001";
        let account = call(&node, "eth_getAccount", json!([funded, "latest"]))["result"].clone();
        assert_eq!(account["balance"], json!("0xde0b6b3a7640000"));
        assert_eq!(account["storageRoot"], json!(alloy_trie::EMPTY_ROOT_HASH));
        assert_eq!(account["codeHash"], json!(alloy_primitives::KECCAK256_EMPTY));
        let absent = "0x00000000000000000000000000000000000000ff";
        assert_eq!(call(&node, "eth_getAccount", json!([absent, "latest"]))["result"], Value::Null);
        assert_eq!(call(&node, "eth_getAccount", json!([absent, "pending"]))["error"]["code"], json!(-32001));
        let info = call(&node, "eth_getAccountInfo", json!([REVERTER, "latest"]))["result"].clone();
        assert_eq!(info["code"], json!("0x60aa60005360016000fd"));
        let values = call(&node, "eth_getStorageValues", json!([{ REVERTER: ["0x0", "0x1"] }]))["result"].clone();
        assert_eq!(values, json!({ REVERTER: [format!("0x{:064x}", 0), format!("0x{:064x}", 0)] }));
        assert_eq!(call(&node, "eth_getStorageValues", json!([{}]))["error"]["message"], json!("empty request"));
        let too_many = json!([{ REVERTER: vec!["0x0"; 1025] }]);
        assert_eq!(
            call(&node, "eth_getStorageValues", too_many)["error"]["message"],
            json!("total slot count 1025 exceeds limit 1024")
        );
    }
}
