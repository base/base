//! `eth_callMany` as reth's `call_many` answers it: bundles of calls, each over the state the
//! ones before it left, on one block's environment and its state after a number of its
//! transactions.

use std::sync::Arc;

use alloy_rpc_types_eth::{Bundle, StateContext, TransactionRequest, state::StateOverride};
use base_common_rpc_types::BaseTransactionRequest;
use base_tiger_evm::BaseEvmTypes;
use evm2::{Evm, ExecutedTx};
use serde_json::{Value, json};

use super::{call::CallBlock, param, trace::BASE_TX_UNSUPPORTED};
use crate::{Chain, Node, RpcError};

impl Node {
    /// reth's `call_many`: the bundles run on block `blockNumber`'s environment over its state
    /// after its first `transactionIndex` transactions (all by default). The state overrides apply
    /// before the first call only; a call's block overrides start from the block's environment.
    pub(super) fn eth_call_many(&self, p: &Value) -> Result<Value, RpcError> {
        let bundles: Vec<Bundle<BaseTransactionRequest>> = param(p, 0)?;
        let context: StateContext = param::<Option<_>>(p, 1)?.unwrap_or_default();
        let state_override: Option<StateOverride> = param(p, 2)?;
        if bundles.is_empty() {
            return Err(RpcError::invalid_params("bundles are empty.".into()));
        }
        let target = context.block_number.unwrap_or_default();
        let block = self.find_block(Some(&json!(target)))?.ok_or_else(|| Self::block_not_found(Some(&json!(target))))?;
        let replayed = context.transaction_index.unwrap_or_default().index().unwrap_or(block.transactions.len());
        // reth reads the block's own state when all its transactions run, but not a pending block's.
        if target.is_pending() || replayed != block.transactions.len() {
            return self.replay(&block, |executor, transactions, parent| {
                for tx in transactions.iter().take(replayed) {
                    executor.execute_transaction(tx).map_err(Self::handler_error)?;
                }
                let evm = executor.evm_mut();
                let call = CallBlock {
                    parent: Arc::clone(parent),
                    env: *evm.block(),
                    spec_timestamp: block.header.timestamp,
                    forecast_millis: None,
                };
                self.reconfigure_for_call(evm, &call);
                let chain = self.chain.read().expect("chain lock");
                self.call_bundles(&chain, evm, &call, &bundles, state_override)
            });
        }
        let call = self.call_block(Some(&json!(block.hash)), false)?;
        let chain = self.chain.read().expect("chain lock");
        let state = self.rpc_state(&chain, &call.parent)?;
        let mut evm = self.call_evm(&chain, &state, &call, super::call::CallKind::Call);
        self.call_bundles(&chain, &mut evm, &call, &bundles, state_override).map_err(|error| state.read_error(error))
    }

    /// The results of `bundles` on `evm`, a call EVM on `call`'s environment: per call its output
    /// as `value` or its failure as `error`, each call committed for the next. An empty bundle
    /// has no entry. A call that does not execute fails the request, named by its position.
    fn call_bundles(
        &self,
        chain: &Chain,
        evm: &mut Evm<'_, BaseEvmTypes>,
        call: &CallBlock,
        bundles: &[Bundle<BaseTransactionRequest>],
        mut state_override: Option<StateOverride>,
    ) -> Result<Value, RpcError> {
        let mut results = Vec::with_capacity(bundles.len());
        for (bundle_index, bundle) in bundles.iter().enumerate().filter(|(_, bundle)| !bundle.transactions.is_empty()) {
            let mut bundle_results = Vec::with_capacity(bundle.transactions.len());
            for (tx_index, request) in bundle.transactions.iter().enumerate() {
                let positioned = |error: RpcError| RpcError {
                    message: format!("call_many error in bundle {bundle_index} and transaction {tx_index}: {}", error.message),
                    ..error
                };
                let overrides = state_override.take();
                let mut at = CallBlock { parent: Arc::clone(&call.parent), env: call.env, ..*call };
                if let Some(block_overrides) = &bundle.block_override {
                    Self::apply_block_overrides(&mut at.env, block_overrides);
                }
                evm.set_block(at.env);
                if request.as_base_tx().is_some() {
                    if let Some(overrides) = &overrides {
                        Self::apply_state_overrides(evm, overrides).map_err(positioned)?;
                    }
                    return Err(positioned(RpcError::invalid_params(BASE_TX_UNSUPPORTED.into())));
                }
                let request: TransactionRequest = request.clone().into();
                let (tx, gas, nonce) = self
                    .prepare_call_on(chain, evm, &request, &at, overrides.as_ref(), bundle.block_override.as_ref())
                    .map_err(positioned)?;
                let recovered = tx.recovered(gas, nonce).map_err(positioned)?;
                let executed = evm.transact(&recovered).map(ExecutedTx::detach).map_err(Self::handler_error).map_err(positioned)?;
                bundle_results.push(match executed.result.status {
                    true => json!({ "value": executed.result.output }),
                    false => {
                        let gas_used = executed.result.tx_gas_used();
                        json!({ "error": Self::failure_on(evm, &recovered, &executed.result, gas_used).message })
                    }
                });
                evm.commit_source(&executed.pending_state);
            }
            results.push(bundle_results);
        }
        Ok(json!(results))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::super::test_utils::{REVERTER, node, reply};

    fn call(node: &crate::Node, params: Value) -> Value {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "eth_callMany", "params": params });
        reply(node, &body.to_string()).expect("a request is answered")
    }

    #[test]
    fn calls_see_the_state_earlier_calls_left() {
        let node = node();
        // Stores its calldata word in slot 0, or returns slot 0 on empty calldata.
        let store = "0x3615600c57600035600055005b60005460005260206000f3";
        let seven = format!("0x{:064x}", 7);
        let bundles = json!([
            { "transactions": [{ "to": REVERTER, "input": seven }, { "to": REVERTER }] },
            { "transactions": [] },
            { "transactions": [{ "to": REVERTER }] },
        ]);
        let answer = call(&node, json!([bundles, null, { REVERTER: { "code": store } }]));
        let word = json!(format!("0x{:064x}", 7));
        assert_eq!(answer["result"], json!([[{ "value": "0x" }, { "value": word }], [{ "value": word }]]));
        // Without the override the code reverts; the second call has no gas for its intrinsic cost.
        let bundles = json!([{ "transactions": [{ "to": REVERTER }] }, { "transactions": [{ "to": REVERTER, "gas": "0x1" }] }]);
        let answer = call(&node, json!([bundles]));
        let error = json!({ "code": -32000, "message": "call_many error in bundle 1 and transaction 0: intrinsic gas too low" });
        assert_eq!(answer["error"], error);
        let answer = call(&node, json!([[{ "transactions": [{ "to": REVERTER }] }]]));
        assert_eq!(answer["result"], json!([[{ "error": "execution reverted" }]]));
        assert_eq!(call(&node, json!([[]]))["error"], json!({ "code": -32602, "message": "bundles are empty." }));
    }
}
