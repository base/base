//! Transaction tracing as base-reth answers it (reth's `DebugApi` and `TraceApi`): a block's
//! transactions replayed over its parent's state after the block's pre-execution changes, with
//! evm2-inspectors' ports of revm-inspectors' `DebugInspector` and parity `TracingInspector`
//! reading the traced ones before they commit.

use std::{ops::Range, sync::Arc};

use alloy_consensus::transaction::Recovered;
use alloy_eips::{BlockId, BlockNumberOrTag, eip2718::Encodable2718};
use alloy_primitives::{Address, B256, Log, U256};
use alloy_rpc_types_eth::{TransactionInfo, TransactionRequest};
use alloy_rpc_types_trace::geth::{
    CallFrame, GethDebugTracerConfig, GethDebugTracingCallOptions, GethDebugTracingOptions, GethDefaultTracingOptions,
    GethTrace, PreStateFrame, PreStateMode, TraceResult,
};
use base_common_rpc_types::BaseTransactionRequest;
use base_tiger_evm::{BaseBlockExecutor, BaseEvmTypes, BaseTxEnvelope, Transactions};
use evm2::{
    Evm, EvmTypesHost, ExecutedTx, Inspector, TxResultWithState,
    evm::{Db, DynDatabase},
    interpreter::{InstrStop, Interpreter, Message, MessageResult, op},
};
use evm2_inspectors::tracing::{
    DebugInspector, DebugInspectorError, TracingInspector, TracingInspectorConfig, TransactionContext,
};
use serde_json::{Value, json};

use super::{
    STATE_OPEN_WINDOW,
    call::CallBlock,
    envelope::MAX_RESPONSE_SIZE,
    param,
    shared::{LastStep, Shared},
    state::RpcDb,
};
use crate::{BlockExecution, Node, RpcError, chain::StoredBlock};

/// base-reth's rejection of a Base transaction request outside `eth_call` and `eth_estimateGas`.
const BASE_TX_UNSUPPORTED: &str = "Base transaction requests are supported only by eth_call and eth_estimateGas";

/// The halt [`RevmHalts`] gives a frame that revm halts with `InvalidFEOpcode`, which evm2 lacks:
/// a halt evm2 never returns, so the tracers print its name, which [`REVM_HALTS`] renames. evm2
/// declares `OverflowPayment` (a halt, not a revert) but no instruction, message or handler
/// returns it at the pinned rev; re-check that on an evm2 bump (see the pin in Cargo.toml).
const INVALID_FE_OPCODE: InstrStop = InstrStop::OverflowPayment;

/// The halts the evm2-inspectors port prints by name, as revm-inspectors 0.44.3 prints them:
/// evm2's name, then geth's message (callTracer) and parity's (flatCallTracer, `trace_`).
const REVM_HALTS: [(&str, &str, &str); 12] = [
    ("CallTooDeep", "max call depth exceeded", "Max call depth exceeded"),
    ("CreateContractSizeLimit", "max code size exceeded", "Out of gas"),
    ("CreateInitCodeSizeLimit", "max initcode size exceeded", "Out of gas"),
    ("NotActivated", "invalid opcode", "Bad instruction"),
    ("StackUnderflow", "stack underflow", "Stack underflow"),
    ("CallNotAllowedInsideStatic", "write protection", "Mutable Call In Static Context"),
    ("StateChangeDuringStaticCall", "write protection", "Mutable Call In Static Context"),
    ("OutOfOffset", "return data out of bounds", "Out of bounds"),
    ("CreateContractStartingWithEF", "invalid code: must not begin with 0xef", "Invalid code"),
    ("CreateCollision", "contract address collision", "Contract address collision"),
    ("NonceOverflow", "nonce uint64 overflow", "Nonce overflow"),
    ("OverflowPayment", "invalid opcode: INVALID", "Bad instruction"),
];

/// A tracer under which evm2's halts that depend on the opcode stop the frame as revm's do, so
/// the tracer records revm's halt: `INVALID` (0xfe) is revm's `InvalidFEOpcode`, another opcode
/// revm defines on some fork is `NotActivated` once revm has charged its static gas, `DUPn` on a
/// short stack is `StackOverflow`, and `CREATE2` on a three-item stack is
/// [`LastStep::revm_create2_halt`]. Every halt ends the frame with all its gas, so only the
/// traces change.
///
/// It also bounds the struct logger's work: past `limit` steps the tracer records none, as
/// revm-inspectors 0.44.3's `step_limit` does, and once the memory the recorded steps print
/// alone exceeds base-reth's response size cap it records none and the trace is too big.
#[derive(Debug)]
pub(super) struct RevmHalts<I> {
    pub(super) inner: I,
    last: LastStep,
    /// The struct logger's nonzero `limit`.
    step_limit: Option<u64>,
    /// Whether the struct logger prints each step's memory.
    memory: bool,
    /// The steps recorded so far.
    steps: u64,
    /// A lower bound on the bytes the recorded steps' memory prints as: two hex digits a byte.
    memory_bytes: usize,
    /// Whether the tracer records the current step.
    recording: bool,
}

impl<I> RevmHalts<I> {
    /// Wraps `inner`.
    pub(super) fn new(inner: I) -> Self {
        Self { inner, last: LastStep::default(), step_limit: None, memory: false, steps: 0, memory_bytes: 0, recording: false }
    }

    /// Whether the steps' memory alone prints past base-reth's response size cap.
    pub(super) fn too_big(&self) -> bool {
        self.memory_bytes > MAX_RESPONSE_SIZE
    }
}

impl RevmHalts<DebugInspector> {
    /// Wraps the tracer for `opts`, bounding the struct logger's steps by its options.
    pub(super) fn geth(inner: DebugInspector, opts: &GethDebugTracingOptions) -> Self {
        let struct_logger = matches!(inner, DebugInspector::Default(..));
        Self {
            step_limit: opts.config.limit.filter(|limit| struct_logger && *limit != 0),
            memory: struct_logger && opts.config.enable_memory.unwrap_or_default(),
            ..Self::new(inner)
        }
    }
}

impl<T: EvmTypesHost, I: Inspector<T>> Inspector<T> for RevmHalts<I> {
    fn initialize_interp(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        self.inner.initialize_interp(interp);
    }

    fn step(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        self.last.step(interp);
        let within_limit = self.step_limit.is_none_or(|limit| self.steps < limit);
        if within_limit && self.memory {
            self.memory_bytes = self.memory_bytes.saturating_add(2 * interp.memory().len());
        }
        self.recording = within_limit && !self.too_big();
        if self.recording {
            self.steps += 1;
            self.inner.step(interp);
        }
    }

    fn step_end(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        debug_assert_ne!(interp.result(), Err(INVALID_FE_OPCODE), "evm2 returned the halt standing in for InvalidFEOpcode");
        if let (Err(stop @ (InstrStop::InvalidOpcode | InstrStop::StackUnderflow)), Some((opcode, remaining))) =
            (interp.result(), self.last.step)
        {
            let revm = match (stop, opcode) {
                (InstrStop::StackUnderflow, op::CREATE2) => self.last.revm_halt,
                (InstrStop::StackUnderflow, op::DUP1..=op::DUP16) => Some(InstrStop::StackOverflow),
                (InstrStop::StackUnderflow, _) => None,
                (_, op::INVALID) => Some(INVALID_FE_OPCODE),
                (_, opcode) if Node::revm_defines(opcode) => {
                    let gas = Node::gated_static_gas(opcode);
                    interp.gas_mut().set_remaining(remaining.wrapping_sub(gas));
                    Some(if remaining < gas { InstrStop::OutOfGas } else { InstrStop::NotActivated })
                }
                _ => None,
            };
            if let Some(revm) = revm {
                interp.set_stop(revm);
            }
        }
        if self.recording {
            self.inner.step_end(interp);
        }
    }

    fn log(&mut self, log: &Log, host: &mut T::Host<'_>) {
        self.inner.log(log, host);
    }

    fn call(&mut self, interp: &mut Interpreter<'_, '_, T>, message: &mut Message<T>) -> Option<MessageResult<T>> {
        self.inner.call(interp, message)
    }

    fn call_end(&mut self, interp: &mut Interpreter<'_, '_, T>, message: &Message<T>, result: &mut MessageResult<T>) {
        self.inner.call_end(interp, message, result);
    }

    fn create(&mut self, interp: &mut Interpreter<'_, '_, T>, message: &mut Message<T>) -> Option<MessageResult<T>> {
        self.inner.create(interp, message)
    }

    fn create_end(&mut self, interp: &mut Interpreter<'_, '_, T>, message: &Message<T>, result: &mut MessageResult<T>) {
        self.inner.create_end(interp, message, result);
    }

    fn selfdestruct(&mut self, contract: &Address, target: &Address, value: &U256, host: &mut T::Host<'_>) {
        self.inner.selfdestruct(contract, target, value, host);
    }
}

impl Node {
    /// Answers the tracing methods; `None` for other methods.
    pub(super) fn rpc_trace(&self, method: &str, p: &Value) -> Option<Result<Value, RpcError>> {
        Some(match method {
            "debug_traceBlockByNumber" | "debug_traceBlockByHash" => {
                self.debug_trace_block(method.ends_with("ByHash"), p)
            }
            "debug_traceTransaction" => self.debug_trace_transaction(p),
            "debug_traceCall" => self.debug_trace_call(p),
            "trace_block" => self.trace_block(p),
            "trace_transaction" => self.trace_transaction(p),
            _ => return None,
        })
    }

    /// reth's `debug_trace_block`: every transaction's trace, each as a `{txHash, result}`.
    fn debug_trace_block(&self, by_hash: bool, p: &Value) -> Result<Value, RpcError> {
        let opts: GethDebugTracingOptions = param::<Option<_>>(p, 1)?.unwrap_or_default();
        let block = self.block_by_hash_or_tag(by_hash, p.get(0))?.ok_or_else(|| {
            let id = match by_hash {
                true => param::<B256>(p, 0).map(BlockId::from),
                false => param::<BlockNumberOrTag>(p, 0).map(BlockId::from),
            };
            Self::tracing_block_not_found(&id.unwrap_or_default())
        })?;
        if block.number() == 0 {
            return Err(RpcError::new(-32000, "genesis is not traceable"));
        }
        // reth makes the inspector once, before the first transaction, and fuses it after each.
        let inspector = DebugInspector::new(opts.clone()).map_err(Self::inspector_error)?;
        let traces = self.trace_transactions(
            &block,
            0..block.transactions.len(),
            || Ok(RevmHalts::geth(inspector.try_clone().map_err(Self::inspector_error)?, &opts)),
            |index, tx, inspector, detached, evm| {
                let hash = block.tx_hashes[index];
                let context = TransactionContext { block_hash: Some(block.hash), tx_index: Some(index), tx_hash: Some(hash) };
                let result = Self::geth_trace(inspector, &opts, Some(context), tx, detached, evm)?;
                Ok(TraceResult::Success { result, tx_hash: Some(hash) })
            },
        )?;
        Ok(json!(traces))
    }

    /// reth's `debug_trace_transaction`: the trace of an included transaction, the transactions
    /// before it in its block replayed first.
    fn debug_trace_transaction(&self, p: &Value) -> Result<Value, RpcError> {
        let hash: B256 = param(p, 0)?;
        let opts: GethDebugTracingOptions = param::<Option<_>>(p, 1)?.unwrap_or_default();
        let (block, index) =
            self.indexed_transaction(&hash).ok_or_else(|| RpcError::new(-32000, "transaction not found"))?;
        let mut traces = self.trace_transactions(
            &block,
            index..index + 1,
            || Ok(RevmHalts::geth(DebugInspector::new(opts.clone()).map_err(Self::inspector_error)?, &opts)),
            |index, tx, inspector, detached, evm| {
                let context = TransactionContext { block_hash: Some(block.hash), tx_index: Some(index), tx_hash: Some(hash) };
                Self::geth_trace(inspector, &opts, Some(context), tx, detached, evm)
            },
        )?;
        Ok(json!(traces.pop().expect("one transaction is traced")))
    }

    /// reth's `debug_trace_call`: the request traced as `eth_call` runs it (reth's
    /// `prepare_call_env`), over the state after block `at`, or with `txIndex` inside block `at`
    /// before its transaction at that index.
    fn debug_trace_call(&self, p: &Value) -> Result<Value, RpcError> {
        let request: BaseTransactionRequest = param(p, 0)?;
        let at: BlockId = param::<Option<BlockId>>(p, 1)?.unwrap_or_default();
        let opts: GethDebugTracingCallOptions = param::<Option<_>>(p, 2)?.unwrap_or_default();
        let base_tx = request.as_base_tx().is_some();
        let request: TransactionRequest = request.into();
        if let Some(tx_index) = opts.tx_index {
            return self.debug_trace_call_at_index(&request, base_tx, at, tx_index as usize, opts);
        }
        let mut block = self.call_block(Some(&json!(at)), false).map_err(|error| match error.code {
            // reth: an unknown block is -32000 here (execution-apis#855).
            -32001 => Self::tracing_block_not_found(&at),
            _ => error,
        })?;
        let chain = self.chain.read().expect("chain lock");
        let state = self.rpc_state(&chain, &block.parent)?;
        let mut trace = || -> Result<Value, RpcError> {
            if base_tx {
                return Err(self.reject_base_tx(&mut self.call_evm(&chain, &state, &block, super::call::CallKind::Call), &opts));
            }
            let (mut evm, tx, gas, nonce) = self.prepare_call(
                &chain,
                &state,
                &request,
                &mut block,
                opts.state_overrides.as_ref(),
                opts.block_overrides.as_ref(),
            )?;
            Self::trace_call_on(&mut evm, &tx.recovered(gas, nonce)?, &opts.tracing_options)
        };
        trace().map_err(|error| state.read_error(error))
    }

    /// reth's `debug_trace_call_at_tx_index`.
    fn debug_trace_call_at_index(
        &self,
        request: &TransactionRequest,
        base_tx: bool,
        at: BlockId,
        tx_index: usize,
        opts: GethDebugTracingCallOptions,
    ) -> Result<Value, RpcError> {
        let block = self.find_block(Some(&json!(at)))?.ok_or_else(|| Self::tracing_block_not_found(&at))?;
        if tx_index >= block.transactions.len() {
            return Err(RpcError::invalid_params(format!(
                "tx_index {tx_index} out of bounds for block with {} transactions",
                block.transactions.len()
            )));
        }
        self.replay(&block, |executor, transactions, parent| {
            for tx in &transactions[..tx_index] {
                executor.execute_transaction(tx).map_err(Self::handler_error)?;
            }
            let evm = executor.evm_mut();
            let mut call = CallBlock {
                parent: Arc::clone(parent),
                env: *evm.block(),
                spec_timestamp: block.header.timestamp,
                forecast_millis: None,
            };
            if let Some(overrides) = &opts.block_overrides {
                Self::apply_block_overrides(&mut call.env, overrides);
            }
            self.reconfigure_for_call(evm, &call);
            if base_tx {
                return Err(self.reject_base_tx(evm, &opts));
            }
            let chain = self.chain.read().expect("chain lock");
            let (tx, gas, nonce) = self.prepare_call_on(
                &chain,
                evm,
                request,
                &call,
                opts.state_overrides.as_ref(),
                opts.block_overrides.as_ref(),
            )?;
            drop(chain);
            Self::trace_call_on(evm, &tx.recovered(gas, nonce)?, &opts.tracing_options)
        })
    }

    /// base-reth's rejection of a Base transaction request, which comes after the state overrides
    /// are applied (their errors first).
    fn reject_base_tx(&self, evm: &mut Evm<'_, BaseEvmTypes>, opts: &GethDebugTracingCallOptions) -> RpcError {
        if let Some(Err(error)) = opts.state_overrides.as_ref().map(|overrides| Self::apply_state_overrides(evm, overrides)) {
            return error;
        }
        RpcError::invalid_params(BASE_TX_UNSUPPORTED.into())
    }

    /// Runs the call `tx` on `evm` under a `DebugInspector` for `opts`, and its trace.
    fn trace_call_on(
        evm: &mut Evm<'_, BaseEvmTypes>,
        tx: &Recovered<BaseTxEnvelope>,
        opts: &GethDebugTracingOptions,
    ) -> Result<Value, RpcError> {
        let inspector = DebugInspector::new(opts.clone()).map_err(Self::inspector_error)?;
        let inspector = Shared::new(RevmHalts::geth(inspector, opts));
        evm.set_inspector(inspector.handle());
        let detached = evm.transact(tx).map(ExecutedTx::detach);
        evm.clear_inspector();
        let detached = detached.map_err(Self::handler_error)?;
        Ok(json!(Self::geth_trace(inspector.into_inner(), opts, None, tx, &detached, evm)?))
    }

    /// `DebugInspector::get_result` for a transaction `evm` ran but did not commit, with the
    /// rules of revm-inspectors 0.44.3 (base-reth's) that the evm2 port lacks (see
    /// [`Self::revm_geth_trace`]), and the prestate one: the default (non-diff) prestate leaves out
    /// accounts that were empty before the transaction, as geth does even when fees fund them,
    /// also inside a `muxTracer`. A struct log whose memory alone passes base-reth's response size
    /// cap is base-reth's response-too-big error.
    fn geth_trace(
        inspector: RevmHalts<DebugInspector>,
        opts: &GethDebugTracingOptions,
        context: Option<TransactionContext>,
        tx: &Recovered<BaseTxEnvelope>,
        detached: &TxResultWithState<BaseEvmTypes>,
        evm: &mut Evm<'_, BaseEvmTypes>,
    ) -> Result<GethTrace, RpcError> {
        if inspector.too_big() {
            return Err(Self::response_too_big());
        }
        let mut inspector = inspector.inner;
        let env = *evm.block();
        let db = evm.overlay_db_mut();
        let mut trace = inspector.get_result(context, tx, &env, detached, db).map_err(Self::inspector_error)?;
        Self::revm_geth_trace(&mut trace, &opts.tracer_config, &opts.config);
        let prestates: Vec<&mut PreStateMode> = match &mut trace {
            GethTrace::PreStateTracer(PreStateFrame::Default(prestate)) => vec![prestate],
            GethTrace::MuxTracer(mux) => mux
                .0
                .values_mut()
                .filter_map(|trace| match trace {
                    GethTrace::PreStateTracer(PreStateFrame::Default(prestate)) => Some(prestate),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        for prestate in prestates {
            let mut kept = std::collections::BTreeMap::new();
            for (address, account) in std::mem::take(&mut prestate.0) {
                let before = db
                    .get_account(&address)
                    .map_err(|code| RpcError::internal(format!("database error {code:?}")))?
                    .unwrap_or_default();
                if !before.is_empty() {
                    kept.insert(address, account);
                }
            }
            prestate.0 = kept;
        }
        Ok(trace)
    }

    /// Makes the port's `trace` for `config` read as revm-inspectors 0.44.3's: the struct logger
    /// stops at a nonzero `limit` logs and names step halts as revm does (no error on a `REVERT`), a `onlyTopCall` call
    /// frame has no subcalls (its selfdestruct neither), and halts print as [`REVM_HALTS`] says.
    fn revm_geth_trace(trace: &mut GethTrace, config: &GethDebugTracerConfig, default: &GethDefaultTracingOptions) {
        match trace {
            GethTrace::Default(frame) => {
                if let Some(limit) = default.limit.filter(|limit| *limit != 0) {
                    frame.struct_logs.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
                }
                // revm names only halts, not a `REVERT`.
                for log in &mut frame.struct_logs {
                    log.error = match log.error.take().as_deref() {
                        Some("Some(Revert)") | None => None,
                        Some("Some(InvalidOpcode)") => Some("Some(OpcodeNotFound)".to_owned()),
                        Some("Some(OverflowPayment)") => Some("Some(InvalidFEOpcode)".to_owned()),
                        Some(error) => Some(error.to_owned()),
                    };
                }
            }
            GethTrace::CallTracer(frame) => {
                if config.clone().into_call_config().is_ok_and(|config| config.only_top_call == Some(true)) {
                    frame.calls.clear();
                }
                Self::revm_call_errors(frame);
            }
            GethTrace::FlatCallTracer(traces) => {
                for trace in traces {
                    Self::revm_halt(&mut trace.trace.error, true);
                }
            }
            GethTrace::MuxTracer(mux) => {
                let configs = config.clone().into_mux_config().unwrap_or_default();
                for (kind, trace) in &mut mux.0 {
                    let config = configs.0.get(kind).cloned().flatten().unwrap_or_default();
                    Self::revm_geth_trace(trace, &config, default);
                }
            }
            _ => {}
        }
    }

    /// [`Self::revm_halt`] on `frame` and its subcalls.
    fn revm_call_errors(frame: &mut CallFrame) {
        Self::revm_halt(&mut frame.error, false);
        for call in &mut frame.calls {
            Self::revm_call_errors(call);
        }
    }

    /// `error` as revm-inspectors 0.44.3 prints the halt (see [`REVM_HALTS`]), parity's or geth's.
    fn revm_halt(error: &mut Option<String>, parity: bool) {
        let Some(text) = error else { return };
        if let Some((_, geth, parity_text)) = REVM_HALTS.iter().find(|(name, ..)| name == text) {
            *text = if parity { parity_text } else { geth }.to_string();
        }
    }

    /// reth's `trace_block`: the parity traces of every transaction, in order; `[]` for a block
    /// without transactions (whose state reth never opens).
    fn trace_block(&self, p: &Value) -> Result<Value, RpcError> {
        let block = self.find_block(p.get(0))?.ok_or_else(|| Self::block_not_found(p.get(0)))?;
        if block.transactions.is_empty() {
            return Ok(json!([]));
        }
        let traces = self.parity_traces(&block, 0..block.transactions.len())?;
        Ok(json!(traces.into_iter().flatten().collect::<Vec<_>>()))
    }

    /// reth's `trace_transaction`: the parity traces of an included transaction, or `null`.
    fn trace_transaction(&self, p: &Value) -> Result<Value, RpcError> {
        let hash: B256 = param(p, 0)?;
        let Some((block, index)) = self.indexed_transaction(&hash) else { return Ok(Value::Null) };
        let mut traces = self.parity_traces(&block, index..index + 1)?;
        Ok(json!(traces.pop().expect("one transaction is traced")))
    }

    /// The localized parity traces of `block`'s transactions in `traced`, with reth's
    /// `TracingInspectorConfig::default_parity`.
    fn parity_traces(&self, block: &StoredBlock, traced: Range<usize>) -> Result<Vec<Vec<Value>>, RpcError> {
        self.trace_transactions(
            block,
            traced,
            || Ok(RevmHalts::new(TracingInspector::new(TracingInspectorConfig::default_parity()))),
            |index, _, inspector, _, _| {
                let info = TransactionInfo {
                    hash: Some(block.tx_hashes[index]),
                    index: Some(index as u64),
                    block_hash: Some(block.hash),
                    block_number: Some(block.number()),
                    block_timestamp: Some(block.header.timestamp),
                    base_fee: block.header.base_fee_per_gas,
                };
                let mut traces = inspector.inner.into_parity_builder().into_localized_transaction_traces(info);
                for trace in &mut traces {
                    Self::revm_halt(&mut trace.trace.error, true);
                }
                Ok(traces.iter().map(|trace| json!(trace)).collect())
            },
        )
    }

    /// The block and index of included transaction `hash`.
    fn indexed_transaction(&self, hash: &B256) -> Option<(Arc<StoredBlock>, usize)> {
        let chain = self.chain.read().expect("chain lock");
        let (number, index) = chain.transaction(hash)?;
        Some((chain.canonical_block(number).expect("indexed transactions are canonical"), index))
    }

    /// Replays `block` through its transaction `traced.end - 1`: the ones before `traced`
    /// commit uninspected, and each in `traced` runs under a fresh `inspector()`, after which
    /// `read` gets its index, the transaction, the inspector, its result and pending state, and
    /// the EVM still holding the state before it.
    fn trace_transactions<I: Inspector<BaseEvmTypes> + 'static, T>(
        &self,
        block: &StoredBlock,
        traced: Range<usize>,
        inspector: impl Fn() -> Result<RevmHalts<I>, RpcError>,
        mut read: impl FnMut(
            usize,
            &Recovered<BaseTxEnvelope>,
            RevmHalts<I>,
            &TxResultWithState<BaseEvmTypes>,
            &mut Evm<'_, BaseEvmTypes>,
        ) -> Result<T, RpcError>,
    ) -> Result<Vec<T>, RpcError> {
        self.replay(block, |executor, transactions, _| {
            let mut traces = Vec::with_capacity(traced.len());
            for (index, tx) in transactions[..traced.end].iter().enumerate() {
                if index < traced.start {
                    executor.execute_transaction(tx).map_err(Self::handler_error)?;
                    continue;
                }
                let shared = Shared::new(inspector()?);
                executor.evm_mut().set_inspector(shared.handle());
                let detached = executor.execute_transaction_detached(tx);
                executor.evm_mut().clear_inspector();
                let detached = detached.map_err(Self::handler_error)?;
                traces.push(read(index, tx, shared.into_inner(), &detached, executor.evm_mut())?);
                executor.commit_detached(&detached);
            }
            Ok(traces)
        })
    }

    /// Runs `trace` on an executor for `block` over its parent's post-state, the block's
    /// pre-execution changes applied (reth's `apply_pre_execution_changes`), with the block's
    /// transactions in their execution form and the parent.
    fn replay<T>(
        &self,
        block: &StoredBlock,
        trace: impl FnOnce(&mut BaseBlockExecutor<'_>, &[Recovered<BaseTxEnvelope>], &Arc<StoredBlock>) -> Result<T, RpcError>,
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
        let deadline = std::time::Instant::now() + STATE_OPEN_WINDOW;
        while std::time::Instant::now() < deadline {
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
                .and_then(|mut executor| trace(&mut executor, &transactions, &parent));
            return replayed.map_err(|error| state.read_error(error));
        }
        Err(RpcError::internal("the datadir kept changing under the trace".into()))
    }

    /// reth's `TracingBlockNotFound`: `-32000`, a number or tag as alloy prints it, a hash bare.
    fn tracing_block_not_found(id: &BlockId) -> RpcError {
        let id = match id {
            BlockId::Hash(hash) => hash.block_hash.to_string(),
            BlockId::Number(number) => number.to_string(),
        };
        RpcError::new(-32000, format!("block {id} not found"))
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

    /// A node whose genesis holds [`COUNTER`], the fee vaults but the (empty) operator fee vault
    /// with one wei each, `funded` with 1 ETH and the `L1Block` fee parameters (base fee 1000,
    /// base fee scalar 1000), serving `debug_`.
    fn traced_node(funded: Address, alloc: Value) -> crate::Node {
        let mut genesis_alloc = json!({
            COUNTER: { "balance": "0x0", "code": "0x60005460010160005500" },
            "0x4200000000000000000000000000000000000011": { "balance": "0x1" },
            "0x4200000000000000000000000000000000000019": { "balance": "0x1" },
            "0x420000000000000000000000000000000000001a": { "balance": "0x1" },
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
                // The depositor is empty before its first deposit.
                { "txHash": hashes[0], "result": { "0x4200000000000000000000000000000000000015": { "balance": "0x1" } } },
                { "txHash": hashes[1], "result": { depositor: { "balance": "0x0", "nonce": 1 }, COUNTER: counter(0) } },
                { "txHash": hashes[2], "result": { depositor: { "balance": "0x0", "nonce": 2 }, COUNTER: counter(1) } },
                // The recipient and the operator fee vault (an operator fee of 0) were empty before
                // it: base-reth leaves them out, as geth does.
                { "txHash": hashes[3], "result": {
                    sender.as_str(): { "balance": "0xde0b6b3a7640000" },
                    "0x4200000000000000000000000000000000000011": { "balance": "0x1" },
                    "0x4200000000000000000000000000000000000019": { "balance": "0x1" },
                    "0x420000000000000000000000000000000000001a": { "balance": "0x1" },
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

    /// Calls [`super::super::test_utils::REVERTER`], then [`COUNTER`], then self-destructs its
    /// 7 wei to the empty `0x…be`.
    const CALLER: &str = "0x00000000000000000000000000000000000000ca";

    /// One deposit to [`CALLER`] traced by every method: the reverted and the nested calls and the
    /// self-destruct in each shape, the same trace by transaction as in the block, `debug_traceCall`
    /// before and after the transaction, and the methods' errors.
    #[test]
    fn nested_calls_reverts_and_selfdestructs_trace_as_reth() {
        let caller_code = "0x6000600060006000600060aa61fffff1506000600060006000600060c061fffff15060beff";
        let (_, sender) = signed(0, Address::ZERO, 0, Bytes::new());
        let node = traced_node(sender, json!({ CALLER: { "balance": "0x7", "code": caller_code } }));
        advance(&node, &[l1_info(), deposit(CALLER, 1, 0, Bytes::new())]);
        let hash = call(&node, "eth_getBlockByNumber", json!(["0x1", false]))["result"]["transactions"][1].clone();
        let depositor = "0x0000000000000000000000000000000000000010";
        let reverter = super::super::test_utils::REVERTER;
        let heir = "0x00000000000000000000000000000000000000be";
        // Gas: the revert frame runs 18 gas; the counter 2 pushes, SLOAD (cold), ADD, a push and
        // SSTORE (0 to 1) = 22112; the caller 21000 intrinsic, two cold CALLs with their pushes and
        // POPs and their callees, then a push and SELFDESTRUCT to a cold new account (5000 + 2600 + 25000).
        let calls = call(&node, "debug_traceBlockByNumber", json!(["0x1", { "tracer": "callTracer" }]))["result"][1].clone();
        assert_eq!(calls, json!({ "txHash": hash, "result": {
            "from": depositor, "gas": "0x186a0", "gasUsed": format!("{:#x}", 21_000 + 2_641 + 24_735 + 32_603),
            "to": CALLER, "input": "0x", "value": "0x0", "type": "CALL",
            "calls": [
                { "from": CALLER, "gas": "0xffff", "gasUsed": "0x12", "to": reverter, "input": "0x", "output": "0xaa",
                  "error": "execution reverted", "value": "0x0", "type": "CALL" },
                { "from": CALLER, "gas": "0xffff", "gasUsed": "0x5660", "to": COUNTER, "input": "0x", "value": "0x0", "type": "CALL" },
                { "from": CALLER, "gas": "0x0", "gasUsed": "0x0", "to": heir, "input": "0x", "value": "0x7", "type": "SELFDESTRUCT" },
            ],
        } }));
        // debug_traceTransaction replays the L1 attributes deposit first and traces the same.
        assert_eq!(call(&node, "debug_traceTransaction", json!([hash, { "tracer": "callTracer" }]))["result"], calls["result"]);
        // `onlyTopCall` leaves out the self-destruct too.
        let top = json!({ "tracer": "callTracer", "tracerConfig": { "onlyTopCall": true } });
        assert_eq!(call(&node, "debug_traceTransaction", json!([hash, top]))["result"]["calls"], Value::Null);
        let logger = call(&node, "debug_traceTransaction", json!([hash]))["result"].clone();
        assert_eq!((logger["failed"].clone(), logger["gas"].clone()), (json!(false), json!(80_979)));
        // Parity traces: the revert is `Reverted` without a result, the self-destruct a `suicide`.
        let block = call(&node, "trace_block", json!(["0x1"]))["result"].clone();
        let shapes: Vec<_> = block
            .as_array()
            .unwrap()
            .iter()
            .map(|trace| (trace["transactionPosition"].clone(), trace["type"].clone(), trace["traceAddress"].clone(), trace["error"].clone()))
            .collect();
        assert_eq!(shapes, [
            (json!(0), json!("call"), json!([]), Value::Null),
            (json!(1), json!("call"), json!([]), Value::Null),
            (json!(1), json!("call"), json!([0]), json!("Reverted")),
            (json!(1), json!("call"), json!([1]), Value::Null),
            (json!(1), json!("suicide"), json!([2]), Value::Null),
        ]);
        assert_eq!(block[4]["action"], json!({ "address": CALLER, "refundAddress": heir, "balance": "0x7" }));
        assert_eq!(block[1]["subtraces"], json!(3));
        assert_eq!(call(&node, "trace_transaction", json!([hash]))["result"], json!(block.as_array().unwrap()[1..]));
        // debug_traceCall reads the counter after block 1, or inside it before transaction 1.
        let read = json!({ "from": depositor, "to": COUNTER });
        let prestate = json!({ "tracer": "prestateTracer" });
        let slot = |options: Value| {
            let trace = call(&node, "debug_traceCall", json!([read, "0x1", options]));
            trace["result"][COUNTER]["storage"][format!("0x{:064x}", 0)].clone()
        };
        assert_eq!(slot(prestate.clone()), json!(format!("0x{:064x}", 1)));
        let mut before = prestate.clone();
        before["txIndex"] = json!("0x1");
        assert_eq!(slot(before), json!(format!("0x{:064x}", 0)));
        // reth's errors: unknown transactions, blocks and indexes, and Base transaction requests.
        let error = |method: &str, params: Value| call(&node, method, params)["error"].clone();
        let unknown = B256::repeat_byte(9);
        assert_eq!(error("debug_traceTransaction", json!([unknown])), json!({ "code": -32000, "message": "transaction not found" }));
        assert_eq!(call(&node, "trace_transaction", json!([unknown]))["result"], Value::Null);
        assert_eq!(error("trace_block", json!(["0x9"])), json!({ "code": -32001, "message": "block not found: 0x9" }));
        assert_eq!(error("debug_traceCall", json!([read, "0x9"])), json!({ "code": -32000, "message": "block 0x9 not found" }));
        let mut past_end = prestate.clone();
        past_end["txIndex"] = json!("0x2");
        assert_eq!(
            error("debug_traceCall", json!([read, "0x1", past_end])),
            json!({ "code": -32602, "message": "tx_index 2 out of bounds for block with 2 transactions" })
        );
        let base_tx = json!({ "from": depositor, "type": "0x79" });
        assert_eq!(
            error("debug_traceCall", json!([base_tx, "latest"])),
            json!({ "code": -32602, "message": super::BASE_TX_UNSUPPORTED })
        );
        assert_eq!(call(&node, "trace_block", json!(["0x0"]))["result"], json!([]));
    }

    /// Calls the reverter, then the halts revm names by opcode or evm2 by another name, each with
    /// 4096 gas: `INVALID`, `DUP1` and `ADD` on an empty stack, and the counter's `SSTORE` under a
    /// `STATICCALL`.
    const HALTS: &str = "0x6000600060006000600060aa611000f1506000600060006000600060f1611000f150\
6000600060006000600060f2611000f1506000600060006000600060f4611000f150600060006000600060c0611000\
fa5000";

    /// Each halt in [`HALTS`] reads as base-reth (revm-inspectors 0.44.3) prints it, in the call,
    /// parity and struct-log traces, and the struct logger stops at `limit`.
    #[test]
    fn halts_trace_with_revm_names() {
        let (_, sender) = signed(0, Address::ZERO, 0, Bytes::new());
        let halts = "0x00000000000000000000000000000000000000ab";
        let node = traced_node(sender, json!({
            halts: { "balance": "0x0", "code": HALTS },
            "0x00000000000000000000000000000000000000f1": { "balance": "0x0", "code": "0xfe" },
            "0x00000000000000000000000000000000000000f2": { "balance": "0x0", "code": "0x80" },
            "0x00000000000000000000000000000000000000f4": { "balance": "0x0", "code": "0x01" },
        }));
        advance(&node, &[l1_info(), deposit(halts, 1, 0, Bytes::new())]);
        let hash = call(&node, "eth_getBlockByNumber", json!(["0x1", false]))["result"]["transactions"][1].clone();
        let calls = call(&node, "debug_traceTransaction", json!([hash, { "tracer": "callTracer" }]))["result"]["calls"].clone();
        let errors: Vec<_> = calls.as_array().unwrap().iter().map(|call| (call["to"].clone(), call["error"].clone())).collect();
        assert_eq!(errors, [
            (json!(super::super::test_utils::REVERTER), json!("execution reverted")),
            (json!("0x00000000000000000000000000000000000000f1"), json!("invalid opcode: INVALID")),
            (json!("0x00000000000000000000000000000000000000f2"), json!("Out of stack")),
            (json!("0x00000000000000000000000000000000000000f4"), json!("stack underflow")),
            (json!(COUNTER), json!("write protection")),
        ]);
        let parity = call(&node, "trace_transaction", json!([hash]))["result"].clone();
        let errors: Vec<_> = parity.as_array().unwrap().iter().map(|trace| trace["error"].clone()).collect();
        assert_eq!(errors, [
            Value::Null,
            json!("Reverted"),
            json!("Bad instruction"),
            json!("Out of stack"),
            json!("Stack underflow"),
            json!("Mutable Call In Static Context"),
        ]);
        // revm names the halting steps, but not the `REVERT`.
        let logs = call(&node, "debug_traceTransaction", json!([hash]))["result"]["structLogs"].clone();
        let errors: Vec<_> = logs
            .as_array()
            .unwrap()
            .iter()
            .filter(|log| log.get("error").is_some())
            .map(|log| (log["op"].clone(), log["error"].clone()))
            .collect();
        assert_eq!(errors, [
            (json!("INVALID"), json!("Some(InvalidFEOpcode)")),
            (json!("DUP1"), json!("Some(StackOverflow)")),
            (json!("ADD"), json!("Some(StackUnderflow)")),
            (json!("SSTORE"), json!("Some(StateChangeDuringStaticCall)")),
        ]);
        let limited = call(&node, "debug_traceTransaction", json!([hash, { "limit": 3 }]))["result"]["structLogs"].clone();
        assert_eq!(limited, json!(logs.as_array().unwrap()[..3]));
    }

    /// Expands memory to 1 MiB, then loops until out of gas.
    const MEMORY_LOOP: &str = "0x6001620fffe0525b600756";

    /// The struct logger records at most `limit` steps, and a trace whose memory alone passes
    /// base-reth's 160 MiB response cap is jsonrpsee's response-too-big error.
    #[test]
    fn struct_logs_stop_at_limit_and_response_cap() {
        let (_, sender) = signed(0, Address::ZERO, 0, Bytes::new());
        let looper = "0x00000000000000000000000000000000000000ee";
        let node = traced_node(sender, json!({ looper: { "balance": "0x0", "code": MEMORY_LOOP } }));
        advance(&node, &[l1_info()]);
        let request = json!({ "from": sender, "to": looper, "gas": "0x2dc6c0" });
        let trace = |options: Value| call(&node, "debug_traceCall", json!([request, "latest", options]));
        let limited = trace(json!({ "enableMemory": true, "limit": 10 }))["result"]["structLogs"].clone();
        assert_eq!(limited.as_array().unwrap().len(), 10);
        assert_eq!(limited[9]["memory"].as_array().unwrap().len(), 32_768);
        assert_eq!(
            trace(json!({ "enableMemory": true }))["error"],
            json!({ "code": -32008, "message": "Response is too big", "data": "Exceeded max limit of 167772160" })
        );
    }
}
