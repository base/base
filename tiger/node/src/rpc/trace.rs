//! Transaction tracing as base-reth answers it (reth's `DebugApi`): a block's transactions replayed
//! over its parent's state after the block's pre-execution changes, with evm2-inspectors' port of
//! revm-inspectors' `DebugInspector` reading each one.

use alloy_consensus::transaction::Recovered;
use alloy_eips::{BlockNumberOrTag, eip2718::Encodable2718};
use alloy_primitives::B256;
use alloy_rpc_types_trace::geth::{GethDebugTracingOptions, TraceResult};
use base_tiger_evm::{BaseBlockExecutor, BaseTxEnvelope, Transactions};
use evm2::evm::Db;
use evm2_inspectors::tracing::{DebugInspector, DebugInspectorError, TransactionContext};
use serde_json::{Value, json};

use super::{STATE_ATTEMPTS, param, shared::Shared, state::RpcDb};
use crate::{BlockExecution, Node, RpcError, chain::StoredBlock};

impl Node {
    /// Answers the tracing methods; `None` for other methods.
    pub(super) fn rpc_trace(&self, method: &str, p: &Value) -> Option<Result<Value, RpcError>> {
        Some(match method {
            "debug_traceBlockByNumber" | "debug_traceBlockByHash" => {
                self.debug_trace_block(method.ends_with("ByHash"), p)
            }
            _ => return None,
        })
    }

    /// reth's `debug_trace_block`: every transaction's trace, each as a `{txHash, result}`.
    fn debug_trace_block(&self, by_hash: bool, p: &Value) -> Result<Value, RpcError> {
        let opts: GethDebugTracingOptions = param::<Option<_>>(p, 1)?.unwrap_or_default();
        let block = self.block_by_hash_or_tag(by_hash, p.get(0))?.ok_or_else(|| {
            // reth's `TracingBlockNotFound`: a number or tag as alloy prints it, a hash in full.
            let id = match by_hash {
                true => param::<B256>(p, 0).map(|hash| hash.to_string()),
                false => param::<BlockNumberOrTag>(p, 0).map(|tag| tag.to_string()),
            };
            RpcError::new(-32000, format!("block {} not found", id.unwrap_or_default()))
        })?;
        if block.number() == 0 {
            return Err(RpcError::new(-32000, "genesis is not traceable"));
        }
        let inspector = Shared::new(DebugInspector::new(opts).map_err(Self::inspector_error)?);
        self.replay(&block, |executor, transactions| {
            executor.evm_mut().set_inspector(inspector.handle());
            let mut results = Vec::with_capacity(transactions.len());
            for (index, tx) in transactions.iter().enumerate() {
                let detached = executor.execute_transaction_detached(tx).map_err(Self::handler_error)?;
                let context = TransactionContext {
                    block_hash: Some(block.hash),
                    tx_index: Some(index),
                    tx_hash: Some(block.tx_hashes[index]),
                };
                let evm = executor.evm_mut();
                let env = *evm.block();
                let mut inspector = inspector.0.borrow_mut();
                let result = inspector
                    .get_result(Some(context), tx, &env, &detached, evm.overlay_db_mut())
                    .map_err(Self::inspector_error)?;
                results.push(TraceResult::Success { result, tx_hash: Some(block.tx_hashes[index]) });
                inspector.fuse().map_err(Self::inspector_error)?;
                drop(inspector);
                executor.commit_detached(&detached);
            }
            executor.evm_mut().clear_inspector();
            Ok(json!(results))
        })
    }

    /// Runs `trace` on an executor for `block` over its parent's post-state, the block's
    /// pre-execution changes applied (reth's `apply_pre_execution_changes`), with the block's
    /// transactions in their execution form.
    fn replay<T>(
        &self,
        block: &StoredBlock,
        trace: impl FnOnce(&mut BaseBlockExecutor<'_>, &[Recovered<BaseTxEnvelope>]) -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        let parent_hash = block.header.parent_hash;
        let found = self.chain.read().expect("chain lock").find_block(&parent_hash);
        // reth's state provider error for a parent it does not hold.
        let parent = found
            .map_or(Ok(None), |found| found.load().map_err(RpcError::internal))?
            .ok_or_else(|| RpcError::new(-32001, format!("block not found: hash {parent_hash}")))?;
        let transactions: Vec<Recovered<BaseTxEnvelope>> = block
            .transactions
            .iter()
            .zip(&block.senders)
            .map(|(tx, sender)| {
                Recovered::new_unchecked(Transactions::execution_form(tx, tx.encoded_2718().into()), *sender)
            })
            .collect();
        let env = BlockExecution::env(&block.header);
        let mut trace = Some(trace);
        for _ in 0..STATE_ATTEMPTS {
            // The state opens after the chain lock is released, as `eth_getProof`'s does: a
            // replay can take long, and holding the lock would hold up block imports.
            let parts = {
                let chain = self.chain.read().expect("chain lock");
                Self::check_state_held(&chain, &parent)?;
                chain.state_parts(&parent).map_err(|error| Self::state_error(&chain, &parent, error))?
            };
            let Some(local) = parts.open().map_err(RpcError::internal)? else { continue };
            let state = self.rpc_state_of(local, &parent);
            let trace = trace.take().expect("the replay runs once");
            let replayed = BaseBlockExecutor::for_block(&self.spec, &env, Db::new(RpcDb(&state)))
                .map_err(Self::handler_error)
                .and_then(|mut executor| trace(&mut executor, &transactions));
            return replayed.map_err(|error| state.read_error(error));
        }
        Err(RpcError::internal("the datadir kept changing under the trace".into()))
    }

    /// reth's JSON-RPC error for a tracer that failed (`From<DebugInspectorError>`).
    fn inspector_error(error: DebugInspectorError) -> RpcError {
        match error {
            DebugInspectorError::InvalidTracerConfig => RpcError::invalid_params(error.to_string()),
            error => RpcError::internal(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use alloy_consensus::{SignableTransaction, TxLegacy};
    use alloy_eips::eip2718::Encodable2718;
    use alloy_primitives::{Address, B256, Bytes, Signature, TxKind, U256};
    use base_common_consensus::{BaseTxEnvelope, TxDeposit};
    use serde_json::{Value, json};

    use super::super::test_utils::{advance, node_with, reply};

    /// Adds one to its storage slot 0.
    const COUNTER: &str = "0x00000000000000000000000000000000000000c0";

    fn deposit(to: &str, nonce: u8, mint: u128, input: Bytes) -> Bytes {
        let tx = TxDeposit {
            source_hash: B256::with_last_byte(nonce),
            from: Address::with_last_byte(0x10),
            to: TxKind::Call(to.parse().unwrap()),
            mint,
            gas_limit: 100_000,
            input,
            ..Default::default()
        };
        BaseTxEnvelope::Deposit(alloy_consensus::Sealed::new(tx)).encoded_2718().into()
    }

    /// A legacy transaction from the key `[7; 32]` at gas price 10, and its sender.
    fn signed(nonce: u64, to: Address, value: u64, input: Bytes) -> (Bytes, Address) {
        let tx = TxLegacy {
            chain_id: Some(8453),
            nonce,
            gas_price: 10,
            gas_limit: 100_000,
            to: TxKind::Call(to),
            value: U256::from(value),
            input,
        };
        let key = secp256k1::SecretKey::from_byte_array([7; 32]).unwrap();
        let message = secp256k1::Message::from_digest(tx.signature_hash().0);
        let (recovery, bytes) = secp256k1::SECP256K1.sign_ecdsa_recoverable(message, &key).serialize_compact();
        let signature = Signature::from_bytes_and_parity(&bytes, i32::from(recovery) == 1);
        let public = secp256k1::PublicKey::from_secret_key(secp256k1::SECP256K1, &key).serialize_uncompressed();
        let sender = Address::from_raw_public_key(&public[1..]);
        (BaseTxEnvelope::Legacy(tx.into_signed(signature)).encoded_2718().into(), sender)
    }

    /// A Jovian L1 attributes deposit with L1 base fee 1000 and base fee scalar 1000, which the
    /// receipts read their L1 fee parameters from.
    fn l1_info() -> Bytes {
        let mut input = vec![0x3d, 0xb6, 0xbe, 0x2b, 0, 0, 0x03, 0xe8];
        input.resize(178, 0);
        input[4 + 4 + 4 + 24 + 30..4 + 4 + 4 + 24 + 32].copy_from_slice(&[0x03, 0xe8]);
        deposit("0x4200000000000000000000000000000000000015", 0, 0, input.into())
    }

    fn call(node: &crate::Node, method: &str, params: Value) -> Value {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        reply(node, &body.to_string()).expect("a request is answered")
    }

    /// A node whose genesis holds [`COUNTER`], the fee vaults with one wei each, `funded` with
    /// 1 ETH and the `L1Block` fee parameters (base fee 1000, base fee scalar 1000), serving `debug_`.
    fn traced_node(funded: Address, alloc: Value) -> crate::Node {
        let mut genesis_alloc = json!({
            COUNTER: { "balance": "0x0", "code": "0x60005460010160005500" },
            "0x4200000000000000000000000000000000000011": { "balance": "0x1" },
            "0x4200000000000000000000000000000000000019": { "balance": "0x1" },
            "0x420000000000000000000000000000000000001a": { "balance": "0x1" },
            "0x420000000000000000000000000000000000001b": { "balance": "0x1" },
            "0x4200000000000000000000000000000000000015": { "balance": "0x1", "storage": {
                "0x0000000000000000000000000000000000000000000000000000000000000001": "0x00000000000000000000000000000000000000000000000000000000000003e8",
                "0x0000000000000000000000000000000000000000000000000000000000000003": "0x00000000000000000000000000000000000003e8000000000000000000000000"
            } },
        });
        genesis_alloc[funded.to_string()] = json!({ "balance": "0xde0b6b3a7640000" });
        for (address, account) in alloc.as_object().unwrap() {
            genesis_alloc[address] = account.clone();
        }
        let mut node = node_with(0, json!({ "extraData": "0x0100000032000000060000000000000000", "alloc": genesis_alloc }));
        node.rpc_config = crate::RpcConfig::default().with_http_api("eth,debug,trace");
        node
    }

    /// prestateTracer over a block of the L1 attributes deposit, two deposits to one counter and an L1-fee-paying transfer:
    /// each transaction's pre-state is the state the earlier ones left (the nonce and slot the
    /// first deposit wrote), the second deposit's mint shows in its diff, and the transfer's diff
    /// moves its L1 fee (100 bytes minimum × 16 × 1000 × 1000 / 10¹² = 1600 wei) to the L1 fee vault.
    #[test]
    fn prestate_traces_see_earlier_transactions_and_fees() {
        let to = Address::repeat_byte(2);
        let (transfer, sender) = signed(0, to, 1, Bytes::new());
        let node = traced_node(sender, json!({}));
        advance(&node, &[l1_info(), deposit(COUNTER, 1, 0, Bytes::new()), deposit(COUNTER, 2, 5, Bytes::new()), transfer]);
        let receipt = call(&node, "eth_getBlockReceipts", json!(["0x1"]))["result"][3].clone();
        assert_eq!((receipt["l1Fee"].clone(), receipt["effectiveGasPrice"].clone()), (json!("0x640"), json!("0xa")));
        let hashes: Vec<Value> = call(&node, "eth_getBlockByNumber", json!(["0x1", false]))["result"]["transactions"]
            .as_array()
            .unwrap()
            .clone();
        let slot = |value: u8| (format!("0x{:064x}", 0), json!(format!("0x{value:064x}")));
        let counter = |value: u8| {
            let (key, value) = slot(value);
            json!({ "balance": "0x0", "code": "0x60005460010160005500", "storage": { key: value } })
        };
        let depositor = "0x0000000000000000000000000000000000000010";
        let sender = sender.to_string().to_lowercase();
        let pre = call(&node, "debug_traceBlockByNumber", json!(["0x1", { "tracer": "prestateTracer" }]))["result"].clone();
        assert_eq!(
            pre,
            json!([
                { "txHash": hashes[0], "result": {
                    depositor: { "balance": "0x0" },
                    "0x4200000000000000000000000000000000000015": { "balance": "0x1" },
                } },
                { "txHash": hashes[1], "result": { depositor: { "balance": "0x0", "nonce": 1 }, COUNTER: counter(0) } },
                { "txHash": hashes[2], "result": { depositor: { "balance": "0x0", "nonce": 2 }, COUNTER: counter(1) } },
                { "txHash": hashes[3], "result": {
                    sender.as_str(): { "balance": "0xde0b6b3a7640000" },
                    "0x0202020202020202020202020202020202020202": { "balance": "0x0" },
                    "0x4200000000000000000000000000000000000011": { "balance": "0x1" },
                    "0x4200000000000000000000000000000000000019": { "balance": "0x1" },
                    "0x420000000000000000000000000000000000001a": { "balance": "0x1" },
                    "0x420000000000000000000000000000000000001b": { "balance": "0x1" },
                } },
            ])
        );
        let by_hash = call(&node, "eth_getBlockByNumber", json!(["0x1", false]))["result"]["hash"].clone();
        let diff = json!({ "tracer": "prestateTracer", "tracerConfig": { "diffMode": true } });
        let diffs = call(&node, "debug_traceBlockByHash", json!([by_hash, diff]))["result"].clone();
        let (key, one) = slot(1);
        let (_, two) = slot(2);
        assert_eq!(diffs[2]["result"], json!({
            "pre": { depositor: { "balance": "0x0", "nonce": 2 }, COUNTER: counter(1) },
            "post": { depositor: { "balance": "0x5", "nonce": 3 }, COUNTER: { "storage": { key.clone(): two } } },
        }));
        assert_eq!(diffs[1]["result"]["post"][COUNTER], json!({ "storage": { key: one } }));
        // The sender pays 21000 gas at 10 wei, the L1 fee and the value; the sequencer vault
        // takes the tip over the base fee of 1, the base fee vault the rest of the gas.
        assert_eq!(diffs[3]["result"], json!({
            "pre": {
                sender.as_str(): { "balance": "0xde0b6b3a7640000" },
                "0x0202020202020202020202020202020202020202": { "balance": "0x0" },
                "0x4200000000000000000000000000000000000011": { "balance": "0x1" },
                "0x4200000000000000000000000000000000000019": { "balance": "0x1" },
                "0x420000000000000000000000000000000000001a": { "balance": "0x1" },
            },
            "post": {
                sender.as_str(): { "balance": format!("{:#x}", 1_000_000_000_000_000_000u64 - 210_000 - 1_600 - 1), "nonce": 1 },
                "0x0202020202020202020202020202020202020202": { "balance": "0x1" },
                "0x4200000000000000000000000000000000000011": { "balance": format!("{:#x}", 1 + 9 * 21_000) },
                "0x4200000000000000000000000000000000000019": { "balance": format!("{:#x}", 1 + 21_000) },
                "0x420000000000000000000000000000000000001a": { "balance": format!("{:#x}", 1 + 1_600) },
            },
        }));
        // reth's errors: an unknown block by number and by hash, the genesis, a bad tracer config.
        let error = |method: &str, params: Value| call(&node, method, params)["error"].clone();
        assert_eq!(error("debug_traceBlockByNumber", json!(["0x5"])), json!({ "code": -32000, "message": "block 0x5 not found" }));
        let unknown = B256::repeat_byte(9);
        assert_eq!(
            error("debug_traceBlockByHash", json!([unknown])),
            json!({ "code": -32000, "message": format!("block {unknown} not found") })
        );
        assert_eq!(error("debug_traceBlockByNumber", json!(["earliest"])), json!({ "code": -32000, "message": "genesis is not traceable" }));
        let bad = json!({ "tracer": "prestateTracer", "tracerConfig": { "diffMode": 1 } });
        assert_eq!(error("debug_traceBlockByNumber", json!(["0x1", bad])), json!({ "code": -32602, "message": "invalid tracer config" }));
    }
}
