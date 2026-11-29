//! The `debug_` methods that read the chain without executing it, answered as base-reth's
//! `DebugApi` answers them: raw block transactions, code by hash, the chain config, and the
//! methods reth leaves as stubs.

use alloy_eips::eip2718::Encodable2718;
use alloy_genesis::ChainConfig;
use alloy_primitives::{B256, Bytes, KECCAK256_EMPTY, U256};
use serde_json::{Value, json};

use super::param;
use crate::{Chain, Node, RpcError, chain::StoredBlock};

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

    /// reth's `bytecode_by_hash` on the state at the block `tag` names (latest when absent),
    /// `null` for code it does not hold.
    ///
    /// reth reads its in-memory blocks up to that block, then its database, which holds the code
    /// of every persisted block, later ones included. Which blocks base-reth has persisted
    /// depends on its timing, so tiger answers any code it holds, as if its block were
    /// persisted. The empty code is no exception: a block carries it when it creates an account
    /// (see [`Self::creates_empty_code`]), and reth's storage v2 persists a block's contracts
    /// unfiltered, so base-reth holds it from the first such block on. Genesis never writes it.
    fn code_by_hash(&self, hash: B256, tag: Option<&Value>) -> Result<Value, RpcError> {
        self.state_block(tag)?;
        let chain = self.chain.read().expect("chain lock");
        let head = chain.head();
        if hash == KECCAK256_EMPTY {
            for number in chain.genesis.header.number + 1..=head.number() {
                let Some(block) = chain.canonical_block(number) else { continue };
                if Self::creates_empty_code(&chain, &block)? {
                    return Ok(json!(Bytes::new()));
                }
            }
            return Ok(Value::Null);
        }
        let state = self.rpc_state(&chain, &head)?;
        match state.local.code(&hash) {
            Ok(code) => Ok(json!(code)),
            Err(_) if state.local.is_unknown() => Ok(Value::Null),
            Err(error) => Err(RpcError::internal(error)),
        }
    }

    /// Whether `block` brings an account with empty code into being, or empties an account's
    /// code: revm's `has_new_contract`, which puts the empty code into the block's contracts.
    /// A block whose changes the node no longer holds counts as one.
    fn creates_empty_code(chain: &Chain, block: &StoredBlock) -> Result<bool, RpcError> {
        let Some(changes) = &block.changes else { return Ok(true) };
        let emptied = changes
            .accounts
            .iter()
            .filter(|(_, info)| info.is_some_and(|info| info.code_hash == KECCAK256_EMPTY))
            .collect::<Vec<_>>();
        if emptied.is_empty() {
            return Ok(false);
        }
        let Some(parent) = chain.block(&block.header.parent_hash) else { return Ok(true) };
        let before = chain.state_after(&parent).map_err(RpcError::internal)?;
        for (address, _) in emptied {
            let account = before.account(address).map_err(RpcError::internal)?;
            if account.is_none_or(|account| account.code_hash != KECCAK256_EMPTY) {
                return Ok(true);
            }
        }
        Ok(false)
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
    use alloy_eips::eip2718::Encodable2718;
    use alloy_primitives::{Address, Bytes, KECCAK256_EMPTY, TxKind, hex, keccak256};
    use base_common_consensus::{BaseTxEnvelope, TxDeposit};
    use serde_json::{Value, json};

    use super::super::test_utils::{advance, genesis, node_with, reply};

    fn call(node: &crate::Node, method: &str, params: Value) -> Value {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        reply(node, &body.to_string()).expect("a request is answered")
    }

    #[test]
    fn code_by_hash_answers_as_reth() {
        let mut node = node_with(0, json!({ "extraData": "0x0100000032000000060000000000000000" }));
        node.rpc_config = crate::RpcConfig::default().with_http_api("debug");
        let code = hex!("60aa60005360016000fd");
        assert_eq!(call(&node, "debug_codeByHash", json!([keccak256(code)]))["result"], json!("0x60aa60005360016000fd"));
        assert_eq!(call(&node, "debug_codeByHash", json!([keccak256([1u8])]))["result"], Value::Null);
        let missing = call(&node, "debug_codeByHash", json!([keccak256(code), "0xffff"]))["error"].clone();
        assert_eq!(missing, json!({ "code": -32001, "message": "block not found: 0xffff" }));

        // Block 1 creates code 0x60aa from a funded account; block 2 mints to a new account
        // (empty code), which reth's in-memory blocks carry from block 2 on.
        let deposit = |from: u8, mint: u128, to: TxKind, input: &[u8]| {
            let deposit = TxDeposit { from: Address::with_last_byte(from), to, mint, gas_limit: 1_000_000, input: Bytes::copy_from_slice(input), ..Default::default() };
            Bytes::from(BaseTxEnvelope::Deposit(alloy_consensus::Sealed::new(deposit)).encoded_2718())
        };
        advance(&node, &[deposit(0x01, 0, TxKind::Create, &hex!("6160aa6000526002601ef3"))]);
        let empty = KECCAK256_EMPTY;
        // No block has created an account with empty code yet.
        assert_eq!(call(&node, "debug_codeByHash", json!([empty, "0x1"]))["result"], Value::Null);
        advance(&node, &[deposit(0x11, 1, TxKind::Call(Address::with_last_byte(0x12)), &[])]);
        let created = keccak256([0x60u8, 0xaa]);
        // Code a later block created: base-reth sees it once that block is persisted, the empty
        // code of block 2's new account included.
        assert_eq!(call(&node, "debug_codeByHash", json!([created, "0x0"]))["result"], json!("0x60aa"));
        assert_eq!(call(&node, "debug_codeByHash", json!([empty, "0x1"]))["result"], json!("0x"));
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

