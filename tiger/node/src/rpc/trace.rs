//! Transaction tracing as base-reth answers it (reth's `DebugApi` and `TraceApi`): a block's
//! transactions replayed over its parent's state after the block's pre-execution changes, with
//! evm2-inspectors' ports of revm-inspectors' `DebugInspector` and parity `TracingInspector`
//! reading the traced ones before they commit.

use std::{cell::Cell, ops::Range, rc::Rc, sync::Arc};

use alloy_consensus::transaction::Recovered;
use alloy_eips::{BlockId, BlockNumberOrTag, eip2718::Encodable2718};
use alloy_primitives::{Address, B256, Bytes, Log, U256};
use alloy_rpc_types_eth::{TransactionInfo, TransactionRequest};
use alloy_rpc_types_trace::parity::{CallOutput, TraceOutput, TransactionTrace};
use alloy_rpc_types_trace::geth::{
    CallFrame, GethDebugBuiltInTracerType, GethDebugTracerConfig, GethDebugTracerType, GethDebugTracingCallOptions, GethDebugTracingOptions, GethDefaultTracingOptions,
    AccountState, FourByteFrame, GethTrace, PreStateFrame, PreStateMode, TraceResult,
};
use base_common_rpc_types::BaseTransactionRequest;
use base_tiger_evm::{BaseBlockExecutor, BaseEvmTypes, BaseTxEnvelope, Transactions};
use evm2::{
    Evm, EvmFeatures, EvmTypesHost, ExecutedTx, Inspector, TxResultWithState,
    evm::{Db, DynDatabase},
    interpreter::{InstrStop, Interpreter, Message, MessageKind, MessageResult, op, opcode::OpCode},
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

/// The halt [`RevmTracer`] gives a frame that revm halts with `InvalidFEOpcode`, which evm2 lacks:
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

/// The bytes a struct log prints besides its numbers, op name, stack, memory, storage and return
/// data: `{"pc":,"op":"","gas":,"gasCost":,"depth":}` (its gas cost is one digit at least).
const STRUCT_LOG_BYTES: usize = 41 + 1;

/// The bytes a call frame prints at least without its input, output and logs: its addresses,
/// gas, value and type.
const FRAME_BYTES: usize = 120;

/// The bytes one storage entry of a struct log prints: two quoted 32-byte hex words, `:` and `,`.
const STORAGE_ENTRY_BYTES: usize = 137;

/// What a tracer prints that grows with the execution, which [`RevmTracer`] counts as it records.
#[derive(Clone, Copy, Debug, Default)]
enum Printed {
    /// Nothing counted while recording: 4byte and noop entries are few, and a prestate is counted
    /// from its frame once built.
    #[default]
    Nothing,
    /// Each recorded step and the parts the options print (the struct logger).
    Steps { stack: bool, memory: bool, storage: bool, return_data: bool },
    /// Each call frame's input and output, and its logs when `logs` (callTracer, flatCallTracer,
    /// parity traces, a `muxTracer` with one of them); only the root's for `only_top_call`.
    Frames { logs: bool, only_top_call: bool },
}

/// A tracer under which evm2's halts that depend on the opcode stop the frame as revm's do, so
/// the tracer records revm's halt: `INVALID` (0xfe) is revm's `InvalidFEOpcode`, another opcode
/// revm defines on some fork is `NotActivated` once revm has charged its static gas, `DUPn` on a
/// short stack is `StackOverflow`, and `CREATE2` on a three-item stack is
/// [`LastStep::revm_create2_halt`]. Every halt ends the frame with all its gas, so only the
/// traces change.
///
/// It also bounds what the tracer records. Past `limit` steps the struct logger records none, as
/// revm-inspectors 0.44.3's `step_limit` does. Frames whose input and output the tracer never
/// prints (struct logger, prestate, `onlyTopCall` subcalls) reach it without them. Every step or
/// frame recorded adds a lower bound on the bytes it prints to `printed`, which the request's
/// tracers share (all of a block's transactions): past base-reth's response size cap the tracer
/// records no more steps, frame data or logs, and the request answers response-too-big.
#[derive(Debug)]
pub(super) struct RevmTracer<I> {
    pub(super) inner: I,
    last: LastStep,
    printed: Printed,
    /// Whether to withhold every frame's input and output from `inner`.
    strip_frames: bool,
    /// The struct logger's nonzero `limit`.
    step_limit: Option<u64>,
    /// The steps recorded so far.
    steps: u64,
    /// Whether `inner` records the current step.
    recording: bool,
    /// The frames open now: the root's depth is 0.
    open: usize,
    /// The storage slots each address's struct logs print, which geth prints whole at each
    /// `SLOAD` and `SSTORE`.
    slots: std::collections::HashMap<Address, std::collections::HashSet<U256>>,
    /// The bytes the request's traces print at least so far.
    budget: Rc<Cell<usize>>,
    /// Whether the tracer counts 4byte selectors, which revm-inspectors skips for precompiles.
    fourbyte: bool,
    /// The 4byte keys (`0x<selector>-<size>`) of the precompile calls `inner` counted.
    precompile_selectors: Vec<String>,
    /// The address the last call instruction named, before EIP-7702 resolution: revm's tracer
    /// reads it as the callee (`bytecode_address`), where evm2's message has the delegate.
    called: Option<Address>,
    /// The precompiles revm's journal knows (the fixed addresses, not the B-20 tokens), lazily.
    precompiles: Option<std::collections::HashSet<Address>>,
    /// The open frame count and remaining gas at each call or create a frame's instruction made,
    /// which revm's tracer reads at that instruction's end: after the call cost and the gas the
    /// callee gets, before the callee runs.
    call_gas: Vec<(usize, u64)>,
}

impl<I> RevmTracer<I> {
    /// Wraps `inner`, a parity tracer, counting toward `budget`.
    pub(super) fn parity(inner: I, budget: &Rc<Cell<usize>>) -> Self {
        Self {
            inner,
            last: LastStep::default(),
            printed: Printed::Frames { logs: false, only_top_call: false },
            strip_frames: false,
            step_limit: None,
            steps: 0,
            recording: false,
            open: 0,
            slots: Default::default(),
            budget: Rc::clone(budget),
            fourbyte: false,
            precompile_selectors: Vec::new(),
            called: None,
            precompiles: None,
            call_gas: Vec::new(),
        }
    }

    /// Whether the request's traces print past base-reth's response size cap.
    pub(super) fn too_big(&self) -> bool {
        self.budget.get() > MAX_RESPONSE_SIZE
    }

    /// Counts `bytes` more printed.
    fn print(&self, bytes: usize) {
        self.budget.set(self.budget.get().saturating_add(bytes));
    }

    /// Whether `inner` gets the input and output of the frame at depth `depth`.
    fn frame_data(&self, depth: usize) -> bool {
        let only_top_call = matches!(self.printed, Printed::Frames { only_top_call: true, .. });
        !(self.strip_frames || self.too_big() || (only_top_call && depth > 0))
    }

    /// Counts `bytes` more printed by the frame at depth `depth`, if the tracer prints it.
    fn print_frame(&self, depth: usize, bytes: usize) {
        if let Printed::Frames { only_top_call, .. } = self.printed
            && !(only_top_call && depth > 0)
        {
            self.print(bytes);
        }
    }

    /// Opens a frame with `input` bytes of input: whether `inner` gets them.
    fn open_frame(&mut self, input: usize) -> bool {
        let depth = self.open;
        self.open += 1;
        self.print_frame(depth, FRAME_BYTES + 2 * input);
        self.frame_data(depth)
    }

    /// Closes the innermost frame with `output` bytes of output: whether `inner` gets them.
    fn close_frame(&mut self, output: usize) -> bool {
        self.open -= 1;
        self.print_frame(self.open, 2 * output);
        self.frame_data(self.open)
    }

    /// The bytes the struct log of the step `interp` is about to run prints at least.
    fn step_bytes<T: EvmTypesHost>(&mut self, interp: &Interpreter<'_, '_, T>) -> usize {
        let Printed::Steps { stack, memory, storage, return_data } = self.printed else { return 0 };
        let digits = |n: u64| n.checked_ilog10().map_or(1, |log| log as usize + 1);
        let mut bytes = STRUCT_LOG_BYTES
            + digits(interp.pc() as u64)
            + OpCode::new_or_unknown(interp.opcode()).as_str().len()
            + digits(interp.gas().remaining())
            + digits(u64::from(interp.message().depth) + 1);
        if stack {
            // `,"stack":[]`, and each word quoted in minimal hex with a comma.
            bytes += 11 + interp.stack().as_slice().iter().map(|word| 6 + (word.bit_len().max(1) - 1) / 4).sum::<usize>();
        }
        if memory {
            // `,"memory":[]`, and each word quoted in hex with a comma.
            bytes += 12 + interp.memory().len() / 32 * 69;
        }
        if return_data {
            bytes += 2 * interp.return_data().len();
        }
        if storage && matches!(interp.opcode(), op::SLOAD | op::SSTORE) {
            let slots = self.slots.entry(interp.message().destination).or_default();
            if let Some(key) = interp.stack().peek(0) {
                slots.insert(key);
            }
            bytes += STORAGE_ENTRY_BYTES * slots.len();
        }
        bytes
    }
}

impl RevmTracer<DebugInspector> {
    /// Wraps the tracer for `opts`, counting toward `budget` what it prints.
    pub(super) fn geth(inner: DebugInspector, opts: &GethDebugTracingOptions, budget: &Rc<Cell<usize>>) -> Self {
        let default = &opts.config;
        let (printed, strip_frames, step_limit) = match &inner {
            DebugInspector::Default(..) => (
                Printed::Steps {
                    stack: !default.disable_stack.unwrap_or_default(),
                    memory: default.enable_memory.unwrap_or_default(),
                    storage: !default.disable_storage.unwrap_or_default(),
                    return_data: default.is_return_data_enabled(),
                },
                true,
                default.limit.filter(|limit| *limit != 0),
            ),
            // It records every step's memory and stack, which it prints in part.
            DebugInspector::Erc7562Tracer(..) => {
                (Printed::Steps { stack: true, memory: true, storage: false, return_data: false }, false, None)
            }
            DebugInspector::CallTracer(_, config) => (
                Printed::Frames {
                    logs: config.with_log.unwrap_or_default(),
                    only_top_call: config.only_top_call.unwrap_or_default(),
                },
                false,
                None,
            ),
            DebugInspector::FlatCallTracer(_) => (Printed::Frames { logs: false, only_top_call: false }, false, None),
            DebugInspector::PreStateTracer(..) => (Printed::Nothing, true, None),
            DebugInspector::Mux(_, config) => {
                let call = config.0.get(&GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::CallTracer));
                let frames = call.is_some() || config.0.contains_key(&GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::FlatCallTracer));
                let logs = call
                    .cloned()
                    .flatten()
                    .and_then(|config| config.into_call_config().ok())
                    .is_some_and(|config| config.with_log.unwrap_or_default());
                let printed =
                    if frames { Printed::Frames { logs, only_top_call: false } } else { Printed::Nothing };
                // A 4byte tracer reads the frames' input.
                let fourbyte = config.0.contains_key(&GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::FourByteTracer));
                (printed, !frames && !fourbyte, None)
            }
            _ => (Printed::Nothing, false, None),
        };
        let fourbyte = match &inner {
            DebugInspector::FourByte(_) => true,
            DebugInspector::Mux(_, config) => {
                config.0.contains_key(&GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::FourByteTracer))
            }
            _ => false,
        };
        Self { printed, strip_frames, step_limit, fourbyte, ..Self::parity(inner, budget) }
    }
}

impl<I: Inspector<BaseEvmTypes>> RevmTracer<I> {
    /// Opens the frame of `message` on `inner` as revm-inspectors sees it: at its journal depth,
    /// the frames open (a Base transaction's protocol calls run at message depth 0 under its
    /// synthetic root, where revm's phase checkpoint puts them at 1), without the input unless
    /// the tracer prints it, and with the caller's gas after the instruction recorded.
    fn open_on<R>(
        &mut self,
        interp: &mut Interpreter<'_, '_, BaseEvmTypes>,
        message: &mut Message<BaseEvmTypes>,
        hook: impl FnOnce(&mut I, &mut Interpreter<'_, '_, BaseEvmTypes>, &mut Message<BaseEvmTypes>) -> R,
    ) -> R {
        if self.open > 0 {
            self.call_gas.push((self.open, interp.gas().remaining()));
        }
        let depth = u16::try_from(self.open).unwrap_or(u16::MAX);
        let keep = self.open_frame(message.input.len());
        let input = if keep { Bytes::new() } else { std::mem::take(&mut message.input) };
        let message_depth = std::mem::replace(&mut message.depth, depth);
        let result = hook(&mut self.inner, interp, message);
        message.depth = message_depth;
        if !keep {
            message.input = input;
        }
        result
    }

    /// Closes the innermost frame with `result` on `inner`, without the output unless the tracer
    /// prints it.
    fn close_on(
        &mut self,
        result: &mut MessageResult<BaseEvmTypes>,
        hook: impl FnOnce(&mut I, &mut MessageResult<BaseEvmTypes>),
    ) {
        if self.close_frame(result.output.len()) {
            return hook(&mut self.inner, result);
        }
        let output = std::mem::take(&mut result.output);
        hook(&mut self.inner, result);
        result.output = output;
    }
}

impl<I: Inspector<BaseEvmTypes>> Inspector<BaseEvmTypes> for RevmTracer<I> {
    fn initialize_interp(&mut self, interp: &mut Interpreter<'_, '_, BaseEvmTypes>) {
        self.inner.initialize_interp(interp);
    }

    fn step(&mut self, interp: &mut Interpreter<'_, '_, BaseEvmTypes>) {
        self.last.step(interp);
        self.called = match interp.opcode() {
            op::CALL | op::CALLCODE | op::DELEGATECALL | op::STATICCALL => {
                interp.stack().peek(1).map(|to| Address::from_word(to.to_be_bytes::<32>().into()))
            }
            _ => None,
        };
        // revm runs no interpreter for a frame without code, so it records no `STOP` for it.
        self.recording = self.step_limit.is_none_or(|limit| self.steps < limit)
            && !self.too_big()
            && !interp.message().code.is_empty();
        if self.recording {
            let bytes = self.step_bytes(interp);
            self.print(bytes);
            self.steps += 1;
            self.inner.step(interp);
        }
    }

    fn step_end(&mut self, interp: &mut Interpreter<'_, '_, BaseEvmTypes>) {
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
                    if remaining < gas {
                        Some(InstrStop::OutOfGas)
                    } else {
                        interp.gas_mut().set_remaining(remaining - gas);
                        Some(InstrStop::NotActivated)
                    }
                }
                _ => None,
            };
            if let Some(revm) = revm {
                interp.set_stop(revm);
            }
        }
        // A call's or create's cost includes the gas its callee got, as revm's tracer reads it.
        let called = self.call_gas.last().filter(|(open, _)| *open == self.open).map(|(_, gas)| *gas);
        if called.is_some() {
            self.call_gas.pop();
        }
        if !self.recording {
            return;
        }
        // revm spends all of a frame's gas at an out-of-gas step, so the step costs all it had.
        let remaining_seen = if interp.result() == Err(InstrStop::OutOfGas) { Some(0) } else { called };
        match remaining_seen {
            Some(gas) => {
                let remaining = interp.gas().remaining();
                interp.gas_mut().set_remaining(gas);
                self.inner.step_end(interp);
                interp.gas_mut().set_remaining(remaining);
            }
            None => self.inner.step_end(interp),
        }
    }

    fn log(&mut self, log: &Log, host: &mut Evm<'_, BaseEvmTypes>) {
        if let Printed::Frames { logs: true, .. } = self.printed {
            self.print(60 + 2 * log.data.data.len() + 69 * log.data.topics().len());
        }
        if !self.too_big() {
            self.inner.log(log, host);
        }
    }

    fn call(
        &mut self,
        interp: &mut Interpreter<'_, '_, BaseEvmTypes>,
        message: &mut Message<BaseEvmTypes>,
    ) -> Option<MessageResult<BaseEvmTypes>> {
        // revm's tracer sees the address the instruction named: for `DELEGATECALL` and `CALLCODE`
        // to an EIP-7702 account that is the account, not its delegate. Its precompiles are the
        // fixed ones its journal warms, not the B-20 tokens evm2 also dispatches.
        let delegated = matches!(message.kind, MessageKind::DelegateCall | MessageKind::CallCode);
        let named = if delegated { self.called.take().unwrap_or(message.code_address) } else { message.destination };
        let fixed = self
            .precompiles
            .get_or_insert_with(|| interp.host().precompiles().addresses().into_iter().collect())
            .contains(&named);
        if self.fourbyte && message.input.len() >= 4 && fixed {
            let key = format!("0x{}-{}", alloy_primitives::hex::encode(&message.input[..4]), message.input.len() - 4);
            self.precompile_selectors.push(key);
        }
        let seen = if delegated { named } else { message.code_address };
        let code_address = std::mem::replace(&mut message.code_address, seen);
        let disable_precompiles = message.disable_precompiles;
        message.disable_precompiles |= !fixed;
        let result = self.open_on(interp, message, |inner, interp, message| inner.call(interp, message));
        message.code_address = code_address;
        message.disable_precompiles = disable_precompiles;
        result
    }

    fn call_end(
        &mut self,
        interp: &mut Interpreter<'_, '_, BaseEvmTypes>,
        message: &Message<BaseEvmTypes>,
        result: &mut MessageResult<BaseEvmTypes>,
    ) {
        self.close_on(result, |inner, result| inner.call_end(interp, message, result));
    }

    fn create(
        &mut self,
        interp: &mut Interpreter<'_, '_, BaseEvmTypes>,
        message: &mut Message<BaseEvmTypes>,
    ) -> Option<MessageResult<BaseEvmTypes>> {
        self.open_on(interp, message, |inner, interp, message| inner.create(interp, message))
    }

    fn create_end(
        &mut self,
        interp: &mut Interpreter<'_, '_, BaseEvmTypes>,
        message: &Message<BaseEvmTypes>,
        result: &mut MessageResult<BaseEvmTypes>,
    ) {
        // evm2 returns a create whose creator's nonce is at its maximum as a successful return
        // without an address; revm-inspectors records it as a `NonceOverflow`.
        let stop = result.stop;
        if stop == InstrStop::Return && result.created_address.is_none() {
            result.stop = InstrStop::NonceOverflow;
        }
        self.close_on(result, |inner, result| inner.create_end(interp, message, result));
        result.stop = stop;
    }

    fn selfdestruct(&mut self, contract: &Address, target: &Address, value: &U256, host: &mut Evm<'_, BaseEvmTypes>) {
        // revm reports a self-destruct only when it journals a transfer or a destruction, so not
        // a contract older than the transaction destroying itself to itself under EIP-6780.
        let journaled = contract != target
            || !host.feature(EvmFeatures::EIP6780)
            || host.state_mut().account(contract, false).is_ok_and(|account| account.is_created());
        if journaled {
            self.inner.selfdestruct(contract, target, value, host);
        }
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
        let budget = Rc::default();
        let traces = self.trace_transactions(
            &block,
            0..block.transactions.len(),
            || Ok(RevmTracer::geth(DebugInspector::new(opts.clone()).map_err(Self::inspector_error)?, &opts, &budget)),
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
            || Ok(RevmTracer::geth(DebugInspector::new(opts.clone()).map_err(Self::inspector_error)?, &opts, &Rc::default())),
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
            Self::trace_call_on(&mut evm, || tx.recovered(gas, nonce), &opts.tracing_options)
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
            Self::trace_call_on(evm, || tx.recovered(gas, nonce), &opts.tracing_options)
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
        tx: impl FnOnce() -> Result<Recovered<BaseTxEnvelope>, RpcError>,
        opts: &GethDebugTracingOptions,
    ) -> Result<Value, RpcError> {
        // reth makes the tracer before revm validates the transaction (its chain id first).
        let inspector = DebugInspector::new(opts.clone()).map_err(Self::inspector_error)?;
        let tx = &tx()?;
        let inspector = Shared::new(RevmTracer::geth(inspector, opts, &Rc::default()));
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
    /// also inside a `muxTracer`. A trace that, with the request's earlier ones, prints past
    /// base-reth's response size cap is base-reth's response-too-big error.
    fn geth_trace(
        inspector: RevmTracer<DebugInspector>,
        opts: &GethDebugTracingOptions,
        context: Option<TransactionContext>,
        tx: &Recovered<BaseTxEnvelope>,
        detached: &TxResultWithState<BaseEvmTypes>,
        evm: &mut Evm<'_, BaseEvmTypes>,
    ) -> Result<GethTrace, RpcError> {
        if inspector.too_big() {
            return Err(Self::response_too_big());
        }
        let budget = Rc::clone(&inspector.budget);
        let precompile_selectors = inspector.precompile_selectors;
        let mut inspector = inspector.inner;
        let env = *evm.block();
        let db = evm.overlay_db_mut();
        let mut trace = inspector.get_result(context, tx, &env, detached, db).map_err(Self::inspector_error)?;
        Self::revm_geth_trace(&mut trace, &opts.tracer_config, &opts.config);
        // revm-inspectors' 4byte tracer skips calls to precompiles.
        let fourbytes: Vec<&mut FourByteFrame> = match &mut trace {
            GethTrace::FourByteTracer(frame) => vec![frame],
            GethTrace::MuxTracer(mux) => mux
                .0
                .values_mut()
                .filter_map(|trace| match trace {
                    GethTrace::FourByteTracer(frame) => Some(frame),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        for frame in fourbytes {
            for key in &precompile_selectors {
                if let Some(count) = frame.0.get_mut(key) {
                    *count -= 1;
                    if *count == 0 {
                        frame.0.remove(key);
                    }
                }
            }
        }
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
        // A prestate prints what the transaction touched, counted once built.
        let accounts = |accounts: &std::collections::BTreeMap<Address, AccountState>| -> usize {
            accounts
                .values()
                .map(|account| {
                    let code = account.code.as_ref().map_or(0, |code| 2 * code.len());
                    FRAME_BYTES + code + STORAGE_ENTRY_BYTES * account.storage.len()
                })
                .sum()
        };
        let printed: usize = std::iter::once(&trace)
            .chain(match &trace {
                GethTrace::MuxTracer(mux) => mux.0.values().collect(),
                _ => Vec::new(),
            })
            .map(|trace| match trace {
                GethTrace::PreStateTracer(PreStateFrame::Default(prestate)) => accounts(&prestate.0),
                GethTrace::PreStateTracer(PreStateFrame::Diff(diff)) => accounts(&diff.pre) + accounts(&diff.post),
                _ => 0,
            })
            .sum();
        budget.set(budget.get().saturating_add(printed));
        if budget.get() > MAX_RESPONSE_SIZE {
            return Err(Self::response_too_big());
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
                    Self::revm_parity_trace(&mut trace.trace);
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
        // revm-inspectors keeps a nonce overflow's unspent gas, as for a revert.
        if frame.error.as_deref() == Some("nonce uint64 overflow") {
            frame.gas_used = U256::ZERO;
        }
        for call in &mut frame.calls {
            Self::revm_call_errors(call);
        }
    }

    /// `trace` as revm-inspectors 0.44.3 prints it: its halt (see [`REVM_HALTS`]), and a reverted
    /// create's result as a call's, gas and revert data, since it created nothing.
    fn revm_parity_trace(trace: &mut TransactionTrace) {
        Self::revm_halt(&mut trace.error, true);
        if let (Some(_), Some(TraceOutput::Create(create))) = (&trace.error, &trace.result) {
            trace.result = Some(TraceOutput::Call(CallOutput { gas_used: create.gas_used, output: create.code.clone() }));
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
        let budget = Rc::default();
        self.trace_transactions(
            block,
            traced,
            || Ok(RevmTracer::parity(TracingInspector::new(TracingInspectorConfig::default_parity()), &budget)),
            |index, _, inspector, _, _| {
                let info = TransactionInfo {
                    hash: Some(block.tx_hashes[index]),
                    index: Some(index as u64),
                    block_hash: Some(block.hash),
                    block_number: Some(block.number()),
                    block_timestamp: Some(block.header.timestamp),
                    base_fee: block.header.base_fee_per_gas,
                };
                if inspector.too_big() {
                    return Err(Self::response_too_big());
                }
                let mut traces = inspector.inner.into_parity_builder().into_localized_transaction_traces(info);
                for trace in &mut traces {
                    Self::revm_parity_trace(&mut trace.trace);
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
        inspector: impl Fn() -> Result<RevmTracer<I>, RpcError>,
        mut read: impl FnMut(
            usize,
            &Recovered<BaseTxEnvelope>,
            RevmTracer<I>,
            &TxResultWithState<BaseEvmTypes>,
            &mut Evm<'_, BaseEvmTypes>,
        ) -> Result<T, RpcError>,
    ) -> Result<Vec<T>, RpcError> {
        self.replay(block, |executor, transactions, _| {
            // reth makes the tracer once the parent's state is open, so a bad tracer config
            // answers after a missing parent, even for a block without transactions.
            let mut first = Some(inspector()?);
            let mut traces = Vec::with_capacity(traced.len());
            for (index, tx) in transactions[..traced.end].iter().enumerate() {
                if index < traced.start {
                    executor.execute_transaction(tx).map_err(Self::handler_error)?;
                    continue;
                }
                let shared = Shared::new(match first.take() {
                    Some(inspector) => inspector,
                    None => inspector()?,
                });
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
        // A call's cost includes the gas its callee gets: 2600 (cold) + 0xffff.
        let first_call = logger["structLogs"].as_array().unwrap().iter().find(|log| log["op"] == "CALL").unwrap().clone();
        assert_eq!(first_call["gasCost"], json!(68_135));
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

    /// Loops on `JUMPDEST; PUSH1 0; JUMP` until out of gas.
    const STEP_LOOP: &str = "0x5b600056";

    /// Calls the empty `0x…ef` with 64 KiB of input until out of gas.
    const CALL_LOOP: &str = "0x5b60006000620100006000600060ef6000f150600056";

    /// Calls the empty `0x…ef` with 64 KiB of input 700 times: about 92 MB of callTracer or
    /// parity trace, under the 160 MiB cap alone and over it twice.
    const CALLS_700: &str = "0x6102bc5b60006000620100006000600060ef6000f150600190038060035700";

    /// A deposit to `to` with gas for [`CALLS_700`].
    fn heavy_deposit(to: &str, nonce: u8) -> Bytes {
        let tx = TxDeposit {
            source_hash: B256::with_last_byte(nonce),
            from: Address::with_last_byte(0x10),
            to: TxKind::Call(to.parse().unwrap()),
            gas_limit: 400_000,
            ..Default::default()
        };
        BaseTxEnvelope::Deposit(alloy_consensus::Sealed::new(tx)).encoded_2718().into()
    }

    /// Every tracer family stops recording once its trace prints past the 160 MiB response cap,
    /// counted across a block's transactions: a gas-capped loop of steps or of 64 KiB calls is
    /// response-too-big, while one transaction of two whose traces together pass the cap is not.
    #[test]
    fn traces_stop_at_the_response_cap() {
        let (_, sender) = signed(0, Address::ZERO, 0, Bytes::new());
        let (steps, calls, calls_700) = (
            "0x00000000000000000000000000000000000000e1",
            "0x00000000000000000000000000000000000000e2",
            "0x00000000000000000000000000000000000000e3",
        );
        let node = traced_node(sender, json!({
            steps: { "balance": "0x0", "code": STEP_LOOP },
            calls: { "balance": "0x0", "code": CALL_LOOP },
            calls_700: { "balance": "0x0", "code": CALLS_700 },
        }));
        advance(&node, &[l1_info(), heavy_deposit(calls_700, 1), heavy_deposit(calls_700, 2)]);
        let too_big = json!({ "code": -32008, "message": "Response is too big", "data": "Exceeded max limit of 167772160" });
        let trace_call = |to: &str, options: Value| {
            let request = json!({ "from": sender, "to": to, "gas": "0x1c9c380" });
            call(&node, "debug_traceCall", json!([request, "latest", options]))["error"].clone()
        };
        assert_eq!(trace_call(steps, json!({})), too_big, "struct logger");
        assert_eq!(trace_call(calls, json!({ "tracer": "callTracer" })), too_big, "callTracer");
        assert_eq!(trace_call(calls, json!({ "tracer": "flatCallTracer" })), too_big, "flatCallTracer");
        let mux = json!({ "tracer": "muxTracer", "tracerConfig": { "callTracer": {}, "4byteTracer": null } });
        assert_eq!(trace_call(calls, mux), too_big, "muxTracer");
        // Tracers that do not print the frames answer.
        assert_eq!(trace_call(calls, json!({ "tracer": "prestateTracer" })), Value::Null);
        assert_eq!(trace_call(calls, json!({ "tracer": "callTracer", "tracerConfig": { "onlyTopCall": true } })), Value::Null);
        let hash = call(&node, "eth_getBlockByNumber", json!(["0x1", false]))["result"]["transactions"][1].clone();
        let one = call(&node, "debug_traceTransaction", json!([hash, { "tracer": "callTracer" }]))["result"]["calls"].clone();
        assert_eq!(one.as_array().unwrap().len(), 700);
        assert_eq!(call(&node, "trace_transaction", json!([hash]))["result"].as_array().unwrap().len(), 701);
        let block = call(&node, "debug_traceBlockByNumber", json!(["0x1", { "tracer": "callTracer" }]));
        assert_eq!(block["error"], too_big, "debug_traceBlockByNumber");
        assert_eq!(call(&node, "trace_block", json!(["0x1"]))["error"], too_big, "trace_block");
    }

    /// Calls `0x…f0` (whose nonce is at its maximum, so its `CREATE` overflows), the `SHA256`
    /// precompile and the empty `0x…ef` with 4 and 8 bytes of input, creates with initcode that
    /// reverts, and calls `0x…f6`, which self-destructs to itself.
    const FRAMES: &str = "0x6000600060006000600060f061fffff15060006000600460006000600261fffff1506000600060086000600060ef61fffff1506460006000fd6000526005601b6000f0506000600060006000600060f661fffff15000";

    /// The frames whose shapes revm-inspectors gives by revm's own rules: a nonce overflow is an
    /// error that keeps its gas, a reverted create's parity result is a call's, an old contract
    /// self-destructing to itself has an empty self-destruct, 4byte skips precompiles, a call to
    /// an account without code steps nothing, and an unfunded create leaves its sender's nonce.
    #[test]
    fn frames_trace_by_revm_rules() {
        let (_, sender) = signed(0, Address::ZERO, 0, Bytes::new());
        let (frames, creator, destructor) = (
            "0x00000000000000000000000000000000000000f5",
            "0x00000000000000000000000000000000000000f0",
            "0x00000000000000000000000000000000000000f6",
        );
        let node = traced_node(sender, json!({
            frames: { "balance": "0x0", "code": FRAMES },
            creator: { "balance": "0x0", "nonce": "0xffffffffffffffff", "code": "0x600060006000f05000" },
            destructor: { "balance": "0x0", "code": "0x30ff" },
            // `STATICCALL`s and `DELEGATECALL`s `0x…f8`, an EIP-7702 account delegated to the
            // `SHA256` precompile, with 4 bytes of input.
            "0x00000000000000000000000000000000000000f7": {
                "balance": "0x0", "code": "0x600060006004600060f861fffffa50600060006004600060f861fffff45000"
            },
            "0x00000000000000000000000000000000000000f8": {
                "balance": "0x0", "code": "0xef01000000000000000000000000000000000000000002"
            },
        }));
        advance(&node, &[l1_info(), heavy_deposit(frames, 1)]);
        let hash = call(&node, "eth_getBlockByNumber", json!(["0x1", false]))["result"]["transactions"][1].clone();
        let calls = call(&node, "debug_traceTransaction", json!([hash, { "tracer": "callTracer" }]))["result"]["calls"].clone();
        let overflow = &calls[0]["calls"][0];
        assert_eq!(
            (overflow["type"].clone(), overflow["error"].clone(), overflow["gasUsed"].clone(), overflow.get("to")),
            (json!("CREATE"), json!("nonce uint64 overflow"), json!("0x0"), None)
        );
        assert_eq!(
            calls[4]["calls"],
            json!([{ "type": "SELFDESTRUCT", "from": Address::ZERO, "gas": "0x0", "gasUsed": "0x0", "input": "0x" }])
        );
        let parity = call(&node, "trace_transaction", json!([hash]))["result"].clone();
        let shapes: Vec<_> = parity
            .as_array()
            .unwrap()
            .iter()
            .map(|trace| (trace["type"].clone(), trace["error"].clone(), trace["result"].get("address").is_some()))
            .collect();
        // The precompile call is left out of parity traces.
        assert_eq!(shapes, [
            (json!("call"), Value::Null, false),
            (json!("call"), Value::Null, false),
            (json!("create"), json!("Nonce overflow"), false),
            (json!("call"), Value::Null, false),
            (json!("create"), json!("Reverted"), false),
            (json!("call"), Value::Null, false),
            (json!("suicide"), Value::Null, false),
        ]);
        assert_eq!(parity[2]["result"], Value::Null);
        assert_eq!(parity[4]["result"]["output"], json!("0x"));
        assert_eq!(parity[6]["action"], json!({ "address": Address::ZERO, "refundAddress": Address::ZERO, "balance": "0x0" }));
        let fourbyte = call(&node, "debug_traceTransaction", json!([hash, { "tracer": "4byteTracer" }]))["result"].clone();
        assert_eq!(fourbyte, json!({ "0x00000000-4": 1 }));
        // A call to an account delegated to a precompile names the account, which revm's tracers
        // do not take for a precompile.
        let delegated = json!({ "from": sender, "to": "0x00000000000000000000000000000000000000f7" });
        let fourbyte = call(&node, "debug_traceCall", json!([delegated, "latest", { "tracer": "4byteTracer" }]))["result"].clone();
        assert_eq!(fourbyte, json!({ "0x00000000-0": 2 }));
        let calls = call(&node, "debug_traceCall", json!([delegated, "latest", { "tracer": "callTracer" }]))["result"]["calls"].clone();
        assert_eq!((calls[1]["type"].clone(), calls[1]["to"].clone()), (json!("DELEGATECALL"), json!("0x00000000000000000000000000000000000000f8")));
        // An out-of-gas step costs all the gas it had: the counter's `SSTORE` (22100) with 3000 left.
        let starved = json!({ "from": sender, "to": COUNTER, "gas": format!("{:#x}", 21_000 + 5_200) });
        let logs = call(&node, "debug_traceCall", json!([starved, "latest"]))["result"]["structLogs"].clone();
        let last = logs.as_array().unwrap().last().unwrap().clone();
        assert_eq!((last["op"].clone(), last["gasCost"].clone()), (json!("SSTORE"), last["gas"].clone()));
        // debug_traceCall: no step for a call to an account without code, and no nonce change for
        // a create its sender cannot fund.
        let empty = json!({ "from": sender, "to": "0x00000000000000000000000000000000000000ef" });
        assert_eq!(call(&node, "debug_traceCall", json!([empty, "latest"]))["result"]["structLogs"], json!([]));
        let unfunded = json!({ "from": "0x00000000000000000000000000000000000000dd", "value": "0x1" });
        let diff = json!({ "tracer": "prestateTracer", "tracerConfig": { "diffMode": true } });
        let result = call(&node, "debug_traceCall", json!([unfunded, "latest", diff]))["result"].clone();
        assert_eq!(result["pre"].get("0x00000000000000000000000000000000000000dd"), None, "{result}");
        assert_eq!(result["post"].get("0x00000000000000000000000000000000000000dd"), None, "{result}");
    }
}
