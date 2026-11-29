//! The `debug_` methods that read the chain without executing it, answered as base-reth's
//! `DebugApi` answers them: raw block transactions, code by hash, the chain config, and the
//! methods reth leaves as stubs.

use alloy_eips::eip2718::Encodable2718;
use alloy_genesis::ChainConfig;
use alloy_primitives::{B256, Bytes, U256};
use serde_json::{Value, json};

use super::param;
use crate::{Node, RpcError};

impl Node {
    /// Answers the chain-reading `debug_` methods; `None` for others.
    pub(super) fn rpc_debug(&self, method: &str, p: &Value) -> Option<Result<Value, RpcError>> {
        Some(match method {
            // reth's `block_with_senders_by_id(..).unwrap_or_default()`: an unknown block, and
            // the pending block a Base node never builds, have no transactions.
            "debug_getRawTransactions" if p.get(0).and_then(Value::as_str) == Some("pending") => Ok(json!([])),
            "debug_getRawTransactions" => self.find_block(p.get(0)).map(|block| {
                let transactions = block.iter().flat_map(|block| block.transactions.iter());
                json!(transactions.map(|transaction| Bytes::from(transaction.encoded_2718())).collect::<Vec<_>>())
            }),
            "debug_codeByHash" => param::<B256>(p, 0).and_then(|hash| self.code_by_hash(hash, p.get(1))),
            "debug_chainConfig" => Ok(json!(self.debug_chain_config())),
            // Stubs in reth: `null` once the parameters decode.
            "debug_getModifiedAccountsByHash" | "debug_getModifiedAccountsByNumber" | "debug_storageRangeAt" => {
                Ok(Value::Null)
            }
            _ => return None,
        })
    }

    /// The code with hash `hash` in the state after the block `tag` names (latest when absent),
    /// `null` when that state holds no such code.
    fn code_by_hash(&self, hash: B256, tag: Option<&Value>) -> Result<Value, RpcError> {
        let block = self.state_block(tag)?;
        let chain = self.chain.read().expect("chain lock");
        let state = self.rpc_state(&chain, &block)?;
        match state.local.code(&hash) {
            Ok(code) => Ok(json!(code)),
            Err(_) if state.local.is_unknown() => Ok(Value::Null),
            Err(error) => Err(RpcError::internal(error)),
        }
    }

    /// reth's `chain_config`: the genesis file's config with the chain id, the merge at genesis,
    /// and the Ethereum fork activations and blob parameters of Base's schedule (Shanghai at
    /// Canyon, Cancun at Ecotone, Prague at Isthmus, Osaka at Azul) laid over it. A fork Base
    /// leaves unscheduled keeps the genesis file's value.
    pub(super) fn debug_chain_config(&self) -> ChainConfig {
        let upgrades = &self.spec.upgrades;
        let mut config = ChainConfig {
            chain_id: self.spec.chain_id,
            terminal_total_difficulty_passed: true,
            terminal_total_difficulty: Some(U256::ZERO),
            deposit_contract_address: None,
            ..self.chain_config.clone()
        };
        // The block forks are the genesis file's own, except that EIP-158 is Spurious Dragon,
        // which base-reth schedules at `eip155Block`.
        config.eip158_block = config.eip155_block.or(config.eip158_block);
        config.shanghai_time = upgrades.canyon_time.or(config.shanghai_time);
        config.cancun_time = upgrades.ecotone_time.or(config.cancun_time);
        config.prague_time = upgrades.isthmus_time.or(config.prague_time);
        config.osaka_time = upgrades.base.azul.or(config.osaka_time);
        if config.dao_fork_block.is_some() {
            config.dao_fork_support = true;
        }
        let blob_forks = [("cancun", upgrades.ecotone_time), ("prague", upgrades.isthmus_time), ("osaka", upgrades.base.azul)];
        for (fork, time) in blob_forks {
            if let Some(params) = time.and_then(|time| self.blob_params(time)) {
                config.blob_schedule.entry(fork.to_owned()).or_insert(params);
            }
        }
        config
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{hex, keccak256};
    use serde_json::{Value, json};

    use super::super::test_utils::{genesis, node, node_with, reply};

    fn call(node: &crate::Node, method: &str, params: Value) -> Value {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        reply(node, &body.to_string()).expect("a request is answered")
    }

    #[test]
    fn code_by_hash_answers_as_reth() {
        let mut node = node();
        node.rpc_config = crate::RpcConfig::default().with_http_api("debug");
        let code = hex!("60aa60005360016000fd");
        assert_eq!(call(&node, "debug_codeByHash", json!([keccak256(code)]))["result"], json!("0x60aa60005360016000fd"));
        assert_eq!(call(&node, "debug_codeByHash", json!([keccak256([1u8])]))["result"], Value::Null);
        let missing = call(&node, "debug_codeByHash", json!([keccak256(code), "0xffff"]))["error"].clone();
        assert_eq!(missing, json!({ "code": -32001, "message": "block not found: 0xffff" }));
    }

    #[test]
    fn chain_config_maps_base_upgrades_onto_ethereum_forks() {
        let mut config = genesis()["config"].clone();
        config["ecotoneTime"] = json!(4);
        config["isthmusTime"] = json!(8);
        config["jovianTime"] = json!(8);
        config["base"] = json!({ "azul": 12 });
        config.as_object_mut().expect("config object").remove("eip158Block");
        let mut node = node_with(0, json!({ "config": config }));
        node.rpc_config = crate::RpcConfig::default().with_http_api("debug");
        let answer = call(&node, "debug_chainConfig", json!([]))["result"].clone();
        assert_eq!(answer["eip158Block"], json!(0));
        assert_eq!(
            [&answer["shanghaiTime"], &answer["cancunTime"], &answer["pragueTime"], &answer["osakaTime"]],
            [&json!(0), &json!(4), &json!(8), &json!(12)],
        );
        assert_eq!(answer["terminalTotalDifficulty"], json!(0));
        assert_eq!(answer["ecotoneTime"], json!(4));
        assert_eq!(answer["blobSchedule"]["cancun"], json!({ "target": 3, "max": 6, "baseFeeUpdateFraction": 3338477 }));
        assert_eq!(answer["blobSchedule"]["osaka"], json!({ "target": 6, "max": 9, "baseFeeUpdateFraction": 5007716 }));
    }
}
