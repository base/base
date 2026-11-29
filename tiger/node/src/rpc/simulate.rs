//! `eth_simulateV1` as base-reth serves it (`BaseEthApi::simulate_v1` over reth's simulate
//! helpers): the requested blocks sequenced on Base's timestamp schedule, each executed with its
//! pre-execution changes on the state the earlier ones left, its calls built into unsigned
//! transactions with an empty envelope (no L1 fee), and returned as blocks with call results.

use alloy_consensus::{Header, SignableTransaction, TxEip1559, TxEip2930, TxEip7702, TxLegacy, TxType, transaction::Recovered};
use alloy_eips::{BlockId, Encodable2718};
use alloy_primitives::{Address, B256, Bytes, Signature, TxKind, U256};
use alloy_rpc_types_eth::{
    BlockOverrides, Log,
    state::StateOverride,
    simulate::{SimBlock, SimCallResult, SimulateError, SimulatePayload},
};
use base_common_consensus::BaseTxEnvelope as SignedTx;
use base_common_genesis::BaseUpgrade;
use base_common_rpc_types::BaseTransactionRequest;
use base_tiger_evm::{
    BaseBlockExecutionCtx, BaseBlockExecutor, DaFootprintAboveGasLimit, PayerCannotPay, BaseEvmTypes, BasePrecompiles, BaseTxEnvelope, BlockEnvInput, BlockRules,
    assemble_header, computed_header,
};
use evm2::{
    Evm, EvmFeatures, TxResult,
    env::BlockEnv,
    ethereum::{LazyTxEip7702, TxEnvelope},
    evm::Db,
    interpreter::InstrStop,
    registry::HandlerError,
};
use evm2_inspectors::transfer::TransferInspector;
use serde_json::{Value, json};

use super::{call::RPC_GAS_CAP, param, state::RpcDb};
use crate::{Node, RpcError, chain::StoredBlock};

/// reth's `DEFAULT_MAX_SIMULATE_BLOCKS` (`--rpc.max-simulate-blocks`).
const MAX_SIMULATE_BLOCKS: u64 = 256;
/// Seconds between blocks before Denim, as base-reth's simulate schedule assumes.
const LEGACY_BLOCK_TIME: u64 = 2;
/// Milliseconds between blocks from Denim.
const DENIM_BLOCK_TIME_MS: u64 = 200;
/// The prefix of reth's error for a request that does not build into a transaction.
const CONVERT_ERROR: &str = "Failed to convert transaction into RPC response";
/// reth's `SIMULATE_VM_ERROR_CODE`, the code of a halted call's error.
const VM_ERROR_CODE: i32 = -32015;

/// One call's transaction: signed with the zero signature, and its execution form.
struct SimTx {
    signed: SignedTx,
    from: Address,
    exec: Recovered<BaseTxEnvelope>,
}

impl Node {
    /// Answers `eth_simulateV1`; `None` for other methods.
    pub(super) fn rpc_simulate(&self, method: &str, p: &Value) -> Option<Result<Value, RpcError>> {
        (method == "eth_simulateV1").then(|| self.simulate_v1(p))
    }

    fn simulate_v1(&self, p: &Value) -> Result<Value, RpcError> {
        let payload: SimulatePayload<BaseTransactionRequest> = param(p, 0)?;
        if payload.block_state_calls.len() as u64 > MAX_SIMULATE_BLOCKS {
            return Err(RpcError::new(-38026, "too many blocks"));
        }
        let id = param::<Option<BlockId>>(p, 1)?.unwrap_or_default();
        if payload.block_state_calls.is_empty() {
            return Err(RpcError::new(-32602, "calls are empty."));
        }
        let base = self.find_block(p.get(1))?.ok_or_else(|| RpcError::new(-32000, format!("block not found: {id}")))?;
        let blocks = self.sanitize_chain(payload.block_state_calls, &base.header)?;
        let chain = self.chain.read().expect("chain lock");
        let state = self.rpc_state(&chain, &base)?;
        let mut parent = base.header.clone();
        let mut parent_hash = base.hash;
        let mut budget = RPC_GAS_CAP;
        let mut evm: Option<Evm<'_, BaseEvmTypes>> = None;
        let mut out = Vec::with_capacity(blocks.len());
        for block in blocks {
            let overrides = block.block_overrides.unwrap_or_default();
            let timestamp = overrides.time.expect("sanitized blocks have a time");
            let spec = self.spec.spec_at(timestamp);
            let validation = payload.validation;
            let base_fee = if validation {
                BlockRules { chain: &self.spec }.next_base_fee(&parent, timestamp).unwrap_or_default()
            } else {
                0
            };
            let mut env = BlockEnv::<BaseEvmTypes> {
                number: U256::from(parent.number + 1),
                beneficiary: parent.beneficiary,
                timestamp: U256::from(timestamp),
                gas_limit: U256::from(parent.gas_limit),
                basefee: U256::from(base_fee),
                ..BlockEnv::<BaseEvmTypes>::default()
            };
            if let Some(gas_limit) = overrides.gas_limit
                && gas_limit > parent.gas_limit
                && gas_limit > RPC_GAS_CAP
            {
                return Err(RpcError::new(-38026, "Client adjustable limit reached"));
            }
            Self::apply_block_overrides(&mut env, &overrides);
            let config = BaseEvmTypes::execution_config(spec, self.spec.chain_id);
            let mut version = *config.version();
            version.features.remove(EvmFeatures::EIP3607);
            version.tx_gas_limit_cap = u64::MAX;
            if !validation {
                for feature in [
                    EvmFeatures::NONCE_CHECK,
                    EvmFeatures::BASE_FEE_CHECK,
                    EvmFeatures::FEE_CHARGE,
                    EvmFeatures::BALANCE_CHECK,
                    EvmFeatures::BALANCE_TOP_UP,
                ] {
                    version.features.remove(feature);
                }
            }
            let config = config.with_version(version);
            let registry = BaseEvmTypes::tx_registry(spec);
            let mut precompiles = BaseEvmTypes::precompiles(spec, &self.spec);
            let moved = Self::move_precompiles(&mut precompiles, block.state_overrides.as_ref());
            let mut block_evm = match evm.take() {
                None => Evm::new_with_execution_config(config, spec, env, registry, Db::new(RpcDb(&state)), precompiles),
                Some(mut evm) => {
                    evm.set_block_and_execution_config(env, config, spec, registry, precompiles);
                    evm
                }
            };
            for (number, hash) in overrides.block_hash.iter().flatten() {
                block_evm.overlay_db_mut().insert_block_hash(&U256::from(*number), hash);
            }
            if let Some(state_overrides) = &block.state_overrides {
                Self::apply_state_overrides(&mut block_evm, state_overrides).map_err(|error| state.read_error(error))?;
            }
            moved?;
            if payload.trace_transfers {
                block_evm.set_inspector(TransferInspector::new(false).with_logs(true));
            }
            let ctx = BaseBlockExecutionCtx { parent_hash, parent_beacon_block_root: parent.parent_beacon_block_root };
            let mut executor = BaseBlockExecutor::new(block_evm, ctx);
            executor
                .apply_pre_execution()
                .and_then(|()| executor.apply_transition_hooks(&self.spec))
                .map_err(|error| state.read_error(RpcError::internal(error.to_string())))?;
            let block_gas_limit: u64 = env.gas_limit.saturating_to();
            let mut used = 0u64;
            let (mut txs, mut calls) = (Vec::with_capacity(block.calls.len()), Vec::with_capacity(block.calls.len()));
            for mut call in block.calls {
                let remaining = block_gas_limit.saturating_sub(used);
                if call.as_ref().gas.is_some_and(|gas| gas > remaining) {
                    return Err(RpcError::new(-38015, "Block gas limit exceeded by the block's transactions"));
                }
                let mut default_gas = remaining;
                match call.as_ref().gas {
                    Some(gas) if gas > budget => call.as_mut().gas = Some(budget),
                    Some(_) => {}
                    None => default_gas = default_gas.min(budget),
                }
                let tx = Self::resolve(call, default_gas, validation, self.spec.chain_id, executor.evm_mut())
                    .map_err(|error| state.read_error(error))?;
                let balance = Self::account_balance(executor.evm_mut(), &tx.from).map_err(|error| state.read_error(error))?;
                // The block executor meters the DA footprint first; revm then checks the chain id
                // before anything else the transaction carries.
                let wrong_chain = alloy_consensus::Transaction::chain_id(&tx.signed) != Some(self.spec.chain_id);
                let detached = match executor.execute_transaction_detached(&tx.exec) {
                    Err(error) if error.external_ref::<DaFootprintAboveGasLimit>().is_some() => {
                        return Err(state.read_error(Self::simulate_error(error, &tx.signed, balance)));
                    }
                    _ if wrong_chain => return Err(RpcError::new(-32000, "invalid chain ID")),
                    // revm's balance check fails on a cost that overflows u128 whatever the balance,
                    // where evm2's U256 check passes when the balance covers it.
                    Ok(_) | Err(HandlerError::InsufficientFunds) if validation && Self::cost_overflows(&tx.signed) => {
                        return Err(state.read_error(RpcError::new(-32003, "gas uint64 overflow")));
                    }
                    detached => detached.map_err(|error| state.read_error(Self::simulate_error(error, &tx.signed, balance)))?,
                };
                let result = &detached.result;
                let error = (!result.status).then(|| {
                    let gas = alloy_consensus::Transaction::gas_limit(&tx.signed);
                    let error = Self::failure_on(executor.evm_mut(), &tx.exec, result, gas);
                    if payload.trace_transfers {
                        executor.evm_mut().set_inspector(TransferInspector::new(false).with_logs(true));
                    }
                    Self::call_error(result, error)
                });
                calls.push((result.status.then(|| result.logs.clone()), Self::call_result(result, error)));
                executor.commit_detached(&detached);
                let gas_used = detached.result.tx_gas_used();
                if gas_used > budget {
                    return Err(RpcError::new(-38026, "Client adjustable limit reached"));
                }
                budget -= gas_used;
                used = used.saturating_add(gas_used);
                txs.push(tx);
            }
            let (mut finished, result, _) = executor.finish();
            finished.clear_inspector();
            let signed: Vec<SignedTx> = txs.iter().map(|tx| tx.signed.clone()).collect();
            let transactions_root = alloy_consensus::proofs::calculate_transaction_root(&signed);
            // reth computes neither root by default (`--rpc.compute-state-root-for-eth-simulate`).
            let computed = computed_header(&self.spec, timestamp, transactions_root, &result, B256::ZERO, || Ok(B256::ZERO))
                .map_err(RpcError::internal)?;
            let input = BlockEnvInput {
                number: env.number.saturating_to(),
                timestamp: env.timestamp.saturating_to(),
                coinbase: env.beneficiary,
                prev_randao: B256::from(env.prevrandao),
                gas_limit: block_gas_limit,
                base_fee: env.basefee.saturating_to(),
                parent_hash,
                parent_beacon_block_root: parent.parent_beacon_block_root,
            };
            let mut header = assemble_header(&self.spec, &input, parent.extra_data.clone(), Some(0), &computed);
            header.difficulty = env.difficulty;
            let hash = header.hash_slow();
            finished.overlay_db_mut().insert_block_hash(&U256::from(header.number), &hash);
            let stored = StoredBlock {
                tx_hashes: signed.iter().map(|tx| tx.trie_hash()).collect(),
                senders: txs.iter().map(|tx| tx.from).collect(),
                transactions: signed,
                receipts: result.receipts,
                header: header.clone(),
                hash,
                changes: None,
            };
            out.push(Self::simulated_block(self.block_json(&stored, payload.return_full_transactions), &stored, calls));
            parent = header;
            parent_hash = hash;
            evm = Some(finished);
        }
        Ok(Value::Array(out))
    }

    /// reth's `sanitize_base_chain`: every block gets a number and time on Base's schedule (2s
    /// blocks, 200ms from Denim, where blocks may share a second), and number gaps are filled
    /// with empty blocks.
    fn sanitize_chain(
        &self,
        blocks: Vec<SimBlock<BaseTransactionRequest>>,
        parent: &Header,
    ) -> Result<Vec<SimBlock<BaseTransactionRequest>>, RpcError> {
        let (genesis_number, genesis_timestamp) = (self.spec.genesis_number, self.spec.genesis_timestamp);
        let denim = self.spec.upgrades.activation_timestamp(BaseUpgrade::Denim);
        let activation_block = denim.map(|timestamp| {
            genesis_number.saturating_add(timestamp.saturating_sub(genesis_timestamp).div_ceil(LEGACY_BLOCK_TIME))
        });
        let timestamp_for_block = |number: u64| {
            if let Some(activation) = activation_block
                && number >= activation
            {
                let activation_timestamp = genesis_timestamp
                    .saturating_add(activation.saturating_sub(genesis_number).saturating_mul(LEGACY_BLOCK_TIME));
                return activation_timestamp
                    .saturating_add(number.saturating_sub(activation).saturating_mul(DENIM_BLOCK_TIME_MS) / 1_000);
            }
            genesis_timestamp.saturating_add(number.saturating_sub(genesis_number).saturating_mul(LEGACY_BLOCK_TIME))
        };
        let next_timestamp = |number: u64, previous: u64| {
            let scheduled = timestamp_for_block(number);
            if scheduled > previous {
                Ok(scheduled)
            } else if denim.is_some_and(|activation| previous >= activation) {
                Ok(previous)
            } else {
                previous.checked_add(LEGACY_BLOCK_TIME).ok_or_else(|| Self::timestamp_invalid(previous, previous))
            }
        };
        let mut out = Vec::with_capacity(blocks.len());
        let (base_number, mut previous_number, mut previous_timestamp) = (parent.number, parent.number, parent.timestamp);
        for mut block in blocks {
            let overrides = block.block_overrides.get_or_insert_with(BlockOverrides::default);
            let number = match overrides.number {
                Some(number) => u64::try_from(number).unwrap_or(u64::MAX),
                None => {
                    let number = previous_number.saturating_add(1);
                    overrides.number = Some(U256::from(number));
                    number
                }
            };
            if number <= previous_number {
                return Err(RpcError::new(
                    -38020,
                    format!("block numbers must be in order: {number} <= {previous_number}"),
                ));
            }
            if number.saturating_sub(base_number) > MAX_SIMULATE_BLOCKS {
                return Err(RpcError::new(-38026, "too many blocks"));
            }
            for filler in previous_number + 1..number {
                let time = next_timestamp(filler, previous_timestamp)?;
                let overrides =
                    BlockOverrides { number: Some(U256::from(filler)), time: Some(time), ..Default::default() };
                out.push(SimBlock { block_overrides: Some(overrides), state_overrides: None, calls: Vec::new() });
                previous_timestamp = time;
            }
            previous_number = number;
            let time = match overrides.time {
                Some(time) => {
                    let same_allowed =
                        denim.is_some_and(|activation| time >= activation && previous_timestamp >= activation);
                    if time < previous_timestamp || (time == previous_timestamp && !same_allowed) {
                        return Err(Self::timestamp_invalid(time, previous_timestamp));
                    }
                    time
                }
                None => {
                    let time = next_timestamp(number, previous_timestamp)?;
                    overrides.time = Some(time);
                    time
                }
            };
            previous_timestamp = time;
            out.push(block);
        }
        Ok(out)
    }

    /// reth's `apply_precompile_overrides`: the `movePrecompileToAddress` overrides of a block,
    /// which last for that block only. A B-20 token is a precompile there only through
    /// base-reth's dynamic lookup, which a move cannot take it out of: moving one does nothing.
    fn move_precompiles(precompiles: &mut BasePrecompiles, overrides: Option<&StateOverride>) -> Result<(), RpcError> {
        let fixed: Vec<Address> = precompiles.native.fixed().into_iter().map(|(address, _)| address).collect();
        let is_token = |address: &Address| precompiles.native.lookup(*address).is_some() && !fixed.contains(address);
        let (tokens, moves): (Vec<_>, Vec<_>) = overrides
            .into_iter()
            .flatten()
            .filter_map(|(source, account)| account.move_precompile_to.map(|dest| (*source, dest)))
            .partition(|(source, _)| is_token(source));
        let not_a_precompile = |address: Address| RpcError::new(-32000, format!("account {address} is not a precompile"));
        if let Some((source, _)) = tokens.iter().chain(&moves).find(|(source, dest)| source == dest) {
            if !is_token(source) && !precompiles.eth.as_map_mut().contains(source) {
                return Err(not_a_precompile(*source));
            }
            return Err(RpcError::new(-38022, format!("cannot move precompile {source} to itself")));
        }
        let map = precompiles.eth.as_map_mut();
        map.move_precompiles(moves).map_err(|evm2::precompiles::MovePrecompileError::NotAPrecompile(address)| not_a_precompile(address))
    }

    fn timestamp_invalid(got: u64, parent: u64) -> RpcError {
        RpcError::new(-38021, format!("block timestamps must be in order: {got} <= {parent}"))
    }

    /// reth's `resolve_transaction`: the request's defaults filled (sender zero, the state nonce,
    /// the block's remaining gas, the chain id, create, zero fees) and built into a typed
    /// transaction with the zero signature.
    fn resolve(
        mut request: BaseTransactionRequest,
        default_gas: u64,
        validation: bool,
        chain_id: u64,
        evm: &mut Evm<'_, BaseEvmTypes>,
    ) -> Result<SimTx, RpcError> {
        let tx = request.as_mut();
        let ty = tx.preferred_type();
        let from = *tx.from.get_or_insert(Address::ZERO);
        let state_nonce = evm
            .read_account_info(&from)
            .map_err(|error| RpcError::internal(format!("{error:?}")))?
            .map_or(0, |info| info.nonce);
        let nonce = *tx.nonce.get_or_insert(state_nonce);
        // EIP-2681 in both modes, before revm's fee checks.
        if state_nonce == u64::MAX && (!validation || nonce == u64::MAX) {
            return Err(RpcError::internal("nonce has max value".into()));
        }
        if !validation && nonce == u64::MAX {
            tx.nonce = Some(0);
        }
        tx.gas.get_or_insert(default_gas);
        tx.chain_id.get_or_insert(chain_id);
        tx.to.get_or_insert(TxKind::Create);
        if tx.buildable_type().is_none() {
            if matches!(ty, TxType::Legacy | TxType::Eip2930) {
                tx.gas_price.get_or_insert(0);
            } else {
                tx.max_fee_per_gas.get_or_insert(0);
                tx.max_priority_fee_per_gas.get_or_insert(0);
            }
        }
        if request.as_base_tx().is_some() {
            return Err(RpcError::invalid_params(format!("{CONVERT_ERROR}: Base transaction requests are not supported by simulation")));
        }
        let typed = request
            .build_typed_tx()
            .map_err(|_| RpcError::invalid_params(format!("{CONVERT_ERROR}: Required fields missing")))?;
        let signed: SignedTx = typed.into_signed(Signature::new(U256::ZERO, U256::ZERO, false)).into();
        // Without the nonce check revm runs the transaction at the sender's nonce (a create's
        // address comes from it), whatever nonce the request names.
        let exec_nonce = if validation { nonce } else { state_nonce };
        // reth runs the call with an empty envelope, which makes it L1-fee and operator-fee
        // exempt; `BaseTxEnvelope::standard` refuses one, so the variant is built directly.
        let tx = match &signed {
            SignedTx::Legacy(tx) => TxEnvelope::Legacy(TxLegacy { nonce: exec_nonce, ..tx.tx().clone() }),
            SignedTx::Eip2930(tx) => TxEnvelope::Eip2930(TxEip2930 { nonce: exec_nonce, ..tx.tx().clone() }),
            SignedTx::Eip1559(tx) => TxEnvelope::Eip1559(TxEip1559 { nonce: exec_nonce, ..tx.tx().clone() }),
            SignedTx::Eip7702(tx) => TxEnvelope::Eip7702(LazyTxEip7702::from_signed_authorizations(TxEip7702 {
                nonce: exec_nonce,
                ..tx.tx().clone()
            })),
            SignedTx::Deposit(_) | SignedTx::Base(_) => unreachable!("requests build only standard transactions"),
        };
        let exec = Recovered::new_unchecked(BaseTxEnvelope::Standard { tx, enveloped: Bytes::new() }, from);
        Ok(SimTx { signed, from, exec })
    }

    fn account_balance(evm: &mut Evm<'_, BaseEvmTypes>, address: &Address) -> Result<U256, RpcError> {
        let info = evm.read_account_info(address).map_err(|error| RpcError::internal(format!("{error:?}")))?;
        Ok(info.map_or(U256::ZERO, |info| info.balance))
    }

    /// Whether revm's `max_balance_spending` overflows: it multiplies the gas limit by the fee cap
    /// in u128, then adds the value in U256.
    fn cost_overflows(tx: &SignedTx) -> bool {
        use alloy_consensus::Transaction;
        u128::from(tx.gas_limit())
            .checked_mul(tx.max_fee_per_gas())
            .and_then(|fee| U256::from(fee).checked_add(tx.value()))
            .is_none()
    }

    /// reth's error for a call the block executor rejected: the simulate codes for the errors
    /// `as_simulate_error` maps, the `eth_call` ones for the rest.
    fn simulate_error(error: HandlerError, tx: &SignedTx, balance: U256) -> RpcError {
        match error {
            HandlerError::InvalidNonce { expected, got } if got < expected => {
                RpcError::new(-38010, format!("nonce too low: next nonce {expected}, tx nonce {got}"))
            }
            HandlerError::InvalidNonce { .. } => RpcError::new(-38011, "nonce too high"),
            HandlerError::NonceOverflow => RpcError::internal("nonce has max value".into()),
            HandlerError::FeeCapLessThanBaseFee { .. } => {
                RpcError::new(-38012, "max fee per gas less than block base fee")
            }
            HandlerError::IntrinsicGasTooLow { .. } => RpcError::new(-38013, "intrinsic gas too low"),
            HandlerError::InsufficientFunds => {
                use alloy_consensus::Transaction;
                let cost = (U256::from(tx.gas_limit()) * U256::from(tx.max_fee_per_gas())).saturating_add(tx.value());
                RpcError::new(-38014, format!("insufficient funds for gas * price + value: have {balance} want {cost}"))
            }
            HandlerError::RejectCallerWithCode => RpcError::new(-38024, "sender is not an EOA"),
            HandlerError::CreateInitCodeSizeLimit { .. } => RpcError::new(-38025, "max initcode size exceeded"),
            HandlerError::External(error) => {
                if let Some(short) = error.downcast_ref::<PayerCannotPay>() {
                    // A Base transaction's payer: revm's `LackOfFundForMaxFee`, as the simulate code.
                    return RpcError::new(
                        -38014,
                        format!("insufficient funds for gas * price + value: have {} want {}", short.balance, short.required),
                    );
                }
                match error.downcast_ref::<DaFootprintAboveGasLimit>() {
                    // base-reth's `BaseBlockExecutionError::TransactionDaFootprintAboveGasLimit`.
                    Some(footprint) => RpcError::internal(format!(
                        "transaction DA footprint exceeds available block DA footprint. transaction_da_footprint: {}, \
                         available_block_da_footprint: {}",
                        footprint.transaction_da_footprint, footprint.available_block_da_footprint
                    )),
                    None => RpcError::internal(error.to_string()),
                }
            }
            error => Self::handler_error(error),
        }
    }

    /// A failed call's error object: code 3 with the revert output (`0x` when empty) for a
    /// revert, [`VM_ERROR_CODE`] with the halt's message otherwise.
    fn call_error(result: &TxResult<BaseEvmTypes>, error: RpcError) -> SimulateError {
        if result.stop == InstrStop::Revert {
            return SimulateError { code: 3, message: error.message, data: Some(result.output.clone()) };
        }
        SimulateError { code: VM_ERROR_CODE, message: error.message, data: None }
    }

    fn call_result(result: &TxResult<BaseEvmTypes>, error: Option<SimulateError>) -> SimCallResult {
        SimCallResult {
            return_data: if result.status { result.output.clone() } else { Bytes::new() },
            logs: Vec::new(),
            gas_used: result.tx_gas_used(),
            max_used_gas: Some(result.total_gas_spent.max(result.floor_gas)),
            status: result.status,
            error,
        }
    }

    /// The block's RPC form with each call's result, logs numbered across the block's
    /// successful calls.
    fn simulated_block(mut block: Value, stored: &StoredBlock, calls: Vec<(Option<Vec<alloy_primitives::Log>>, SimCallResult)>) -> Value {
        let mut log_index = 0u64;
        let calls: Vec<SimCallResult> = calls
            .into_iter()
            .enumerate()
            .map(|(index, (logs, mut call))| {
                call.logs = logs
                    .unwrap_or_default()
                    .into_iter()
                    .map(|inner| {
                        log_index += 1;
                        Log {
                            inner,
                            block_hash: Some(stored.hash),
                            block_number: Some(stored.number()),
                            block_timestamp: Some(stored.header.timestamp),
                            transaction_hash: Some(stored.tx_hashes[index]),
                            transaction_index: Some(index as u64),
                            log_index: Some(log_index - 1),
                            removed: false,
                        }
                    })
                    .collect();
                call
            })
            .collect();
        block.as_object_mut().expect("blocks serialize to objects").insert("calls".into(), json!(calls));
        block
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::super::test_utils::{REVERTER, node, reply};

    fn simulate(node: &crate::Node, params: Value) -> Value {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "eth_simulateV1", "params": params });
        reply(node, &body.to_string()).expect("a request is answered")
    }

    #[test]
    fn blocks_follow_the_schedule_and_calls_report_as_reth() {
        let node = node();
        let funded = "0x0000000000000000000000000000000000000001";
        let transfer = json!({ "from": funded, "to": "0x000000000000000000000000000000000000beef", "value": "0x5" });
        let payload = json!({
            "blockStateCalls": [
                { "calls": [transfer, { "from": funded, "to": REVERTER }] },
                { "blockOverrides": { "number": "0x3" }, "calls": [] }
            ],
            "traceTransfers": true
        });
        let blocks = simulate(&node, json!([payload]))["result"].clone();
        // Block 2 fills the gap; 2-second blocks from the genesis at time 0.
        let numbers: Vec<_> = blocks.as_array().unwrap().iter().map(|b| (b["number"].clone(), b["timestamp"].clone())).collect();
        assert_eq!(numbers, [(json!("0x1"), json!("0x2")), (json!("0x2"), json!("0x4")), (json!("0x3"), json!("0x6"))]);
        assert_eq!(blocks[1]["parentHash"], blocks[0]["hash"]);
        let calls = &blocks[0]["calls"];
        // The transfer logs as an ERC-20 transfer from the 0xeeee… emitter.
        let log = &calls[0]["logs"][0];
        assert_eq!(log["address"], json!("0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"));
        assert_eq!(log["topics"][2], json!(format!("0x{:0>64}", "beef")));
        assert_eq!(log["data"], json!(format!("0x{:064x}", 5)));
        assert_eq!((calls[0]["status"].clone(), calls[0]["gasUsed"].clone()), (json!("0x1"), json!("0x5208")));
        // A revert is a result, not an error: code 3, the output only in `data`.
        assert_eq!(calls[1]["returnData"], json!("0x"));
        assert_eq!(calls[1]["error"], json!({ "code": 3, "message": "execution reverted", "data": "0xaa" }));
        assert_eq!(blocks[0]["stateRoot"], json!(format!("0x{:064x}", 0)));
        // Request-wide failures abort with the simulate codes.
        let bad_number = json!([{ "blockStateCalls": [{ "blockOverrides": { "number": "0x0" } }] }]);
        assert_eq!(simulate(&node, bad_number)["error"]["code"], json!(-38020));
        let nonce = json!([{ "blockStateCalls": [{ "calls": [{ "from": funded, "to": REVERTER, "nonce": "0x7" }] }], "validation": true }]);
        assert_eq!(simulate(&node, nonce)["error"], json!({ "code": -38011, "message": "nonce too high" }));
        // revm's gas limit × fee cap overflows u128 here; a balance covering it in U256 still fails.
        let rich = json!({ funded: { "balance": format!("0x{}", "f".repeat(60)) } });
        let overflow = json!([{ "blockStateCalls": [{
            "stateOverrides": rich,
            "calls": [{ "from": funded, "to": REVERTER, "gas": "0x2dc6c0", "gasPrice": format!("0x7{}", "f".repeat(27)) }]
        }], "validation": true }]);
        assert_eq!(simulate(&node, overflow)["error"], json!({ "code": -32003, "message": "gas uint64 overflow" }));
    }

    /// base-reth meters a call's Jovian DA footprint before revm checks its chain id, so a call
    /// over the block's DA budget reports the footprint, with reth's text, even with a wrong chain id.
    #[test]
    fn da_footprint_is_reported_before_the_chain_id() {
        let node = node();
        // The DA footprint gas scalar is bytes 18..20 of L1Block slot 8.
        let scalar = format!("0x{}ffff{}", "0".repeat(36), "0".repeat(24));
        let l1_block = json!({ "0x4200000000000000000000000000000000000015": {
            "stateDiff": { format!("0x{:064x}", 8): scalar }
        } });
        let call = |chain_id: &str| {
            json!([{ "blockStateCalls": [{
                "blockOverrides": { "gasLimit": "0x30000" },
                "stateOverrides": l1_block,
                "calls": [{ "from": "0x0000000000000000000000000000000000000001", "to": REVERTER, "chainId": chain_id }]
            }] }])
        };
        for chain_id in ["0x1", "0x7"] {
            let error = simulate(&node, call(chain_id))["error"].clone();
            assert_eq!(error["code"], json!(-32603), "{error}");
            let message = error["message"].as_str().unwrap();
            assert!(
                message.starts_with("transaction DA footprint exceeds available block DA footprint. transaction_da_footprint: "),
                "{message}"
            );
            assert!(message.ends_with("available_block_da_footprint: 196608"), "{message}");
        }
    }
}
