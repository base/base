//! Transaction tracing as base-reth answers it (reth's `DebugApi` and `TraceApi`): a block's
//! transactions replayed over its parent's state after the block's pre-execution changes, with
//! evm2-inspectors' ports of revm-inspectors' `DebugInspector` and parity `TracingInspector`
//! reading the traced ones before they commit.

use std::{cell::Cell, ops::Range, rc::Rc, sync::Arc};

use alloy_consensus::{Transaction, transaction::{Recovered, SignerRecoverable}};
use alloy_rlp::Decodable;
use alloy_eips::{BlockId, BlockNumberOrTag, eip2718::Encodable2718};
use alloy_primitives::{Address, B256, Bytes, KECCAK256_EMPTY, Log, U64, U256, map::HashSet};
use alloy_rpc_types_eth::{
    BlockOverrides, Bundle, Index, StateContext, TransactionInfo, TransactionRequest, state::StateOverride,
};
use alloy_rpc_types_trace::filter::TraceFilter;
use alloy_rpc_types_trace::parity::{
    AccountDiff, CallOutput, Delta, LocalizedTransactionTrace, MemoryDelta, StateDiff, StorageDelta, TraceOutput, TraceResults,
    TraceResultsWithTransactionHash, TraceType, TransactionTrace, VmExecutedOperation, VmInstruction, VmTrace,
};
use alloy_rpc_types_trace::geth::{
    CallFrame, GethDebugBuiltInTracerType, GethDebugTracerConfig, GethDebugTracerType, GethDebugTracingCallOptions, GethDebugTracingOptions, GethDefaultTracingOptions,
    AccountState, FourByteFrame, GethTrace, PreStateFrame, PreStateMode, TraceResult,
};
use base_common_consensus::BaseTxEnvelope as SignedTx;
use base_common_rpc_types::BaseTransactionRequest;
use base_tiger_evm::{BaseBlockExecutor, BaseEvmTypes, BaseTxEnvelope, BaseTxHandlerHooks, L1BlockInfo, Transactions};
use evm2::{
    AccountInfo, Evm, EvmFeatures, EvmTypesHost, ExecutedTx, Inspector, TxResultWithState,
    evm::{AccountChangeRef, Db, DynDatabase, PendingState, StateChangeSink, StateChangeSource, StorageChange},
    interpreter::{InstrStop, Interpreter, Message, MessageKind, MessageResult, op, opcode::OpCode},
    registry::HandlerError,
};
use evm2_inspectors::tracing::{
    DebugInspector, DebugInspectorError, TracingInspector, TracingInspectorConfig, TransactionContext,
};
use serde_json::{
    Value, json,
    value::{RawValue, to_raw_value},
};

use super::{
    STATE_OPEN_WINDOW,
    call::CallBlock,
    envelope::MAX_RESPONSE_SIZE,
    param,
    shared::{LastStep, Shared},
    state::RpcDb,
};
use crate::{BlockExecution, Node, RpcError, chain::StoredBlock};

/// `value` as the JSON a trace answers with, serialized once: a `serde_json::Value` of a large
/// trace (a `vmTrace`) takes tens of times its printed size.
fn serialized(value: &impl serde::Serialize) -> Result<Box<RawValue>, RpcError> {
    Ok(to_raw_value(value).expect("traces serialize"))
}

/// base-reth's rejection of a Base transaction request outside `eth_call` and `eth_estimateGas`.
pub(super) const BASE_TX_UNSUPPORTED: &str = "Base transaction requests are supported only by eth_call and eth_estimateGas";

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

/// reth's `DEFAULT_MAX_TRACE_FILTER_BLOCKS`, which base-reth keeps: how far apart `trace_filter`'s
/// first and last blocks may be.
const TRACE_FILTER_BLOCKS_MAX: u64 = 100;

/// The bytes one `vmTrace` instruction prints at least without its pushes and memory.
const VM_OP_BYTES: usize = 60;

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
    /// [`Self::recording`] of each open frame's caller, which a callee's steps overwrite: the
    /// caller's call instruction ends after its callee.
    callers_recording: Vec<bool>,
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
    /// The `vmTrace` being recorded, when the request asks for one.
    vm: Option<VmRecorder>,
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
            callers_recording: Vec::new(),
            open: 0,
            slots: Default::default(),
            budget: Rc::clone(budget),
            fourbyte: false,
            precompile_selectors: Vec::new(),
            called: None,
            precompiles: None,
            call_gas: Vec::new(),
            vm: None,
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

impl RevmTracer<TracingInspector> {
    /// The parity tracer for `types` (reth's `from_parity_config`), recording their `vmTrace`
    /// itself (see [`VmRecorder`]), counting toward `budget`.
    pub(super) fn results(types: &HashSet<TraceType>, budget: &Rc<Cell<usize>>) -> Self {
        let mut tracer = Self::parity(TracingInspector::new(TracingInspectorConfig::default_parity()), budget);
        tracer.vm = types.contains(&TraceType::VmTrace).then(VmRecorder::default);
        tracer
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
        self.callers_recording.push(self.recording);
        if let Some(vm) = &mut self.vm {
            vm.frames.push((VmTrace::default(), None));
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
        self.recording = self.callers_recording.pop().expect("a frame is open");
        if let Some(vm) = &mut self.vm {
            vm.close(result.stop);
        }
        if self.close_frame(result.output.len()) {
            return hook(&mut self.inner, result);
        }
        let output = std::mem::take(&mut result.output);
        hook(&mut self.inner, result);
        result.output = output;
    }
}

impl<I> RevmTracer<I> {
    /// The gas a step that failed its memory expansion leaves as revm reads it: evm2 spends the
    /// expansion it cannot pay with wrapping arithmetic, where revm spends none of it, so the step
    /// costs its static and copy gas only. `None` when evm2 spent nothing on the expansion.
    fn revm_memory_oog_remaining(&self, interp: &Interpreter<'_, '_, BaseEvmTypes>) -> Option<u64> {
        let (_, before) = self.last.step?;
        let gas = interp.gas();
        let words = interp.memory().len() / 32;
        // The yellow paper's memory cost: 3 a word and a 512th of the words squared.
        let cost = |words: u64| 3 * words + words * words / 512;
        let expansion = gas.memory().expansion_cost.checked_sub(cost(words as u64))?;
        (gas.memory().words_num > words && gas.remaining() > before).then(|| gas.remaining().wrapping_add(expansion))
    }
}

impl<I: Inspector<BaseEvmTypes>> Inspector<BaseEvmTypes> for RevmTracer<I> {
    fn initialize_interp(&mut self, interp: &mut Interpreter<'_, '_, BaseEvmTypes>) {
        if let Some((trace, _)) = self.vm.as_mut().and_then(|vm| vm.frames.last_mut()) {
            trace.code = interp.message().code.original_bytes();
        }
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
        // revm runs no interpreter for a call without code, so it records no `STOP` for it, but
        // does for a create with empty initcode.
        let message = interp.message();
        self.recording = self.step_limit.is_none_or(|limit| self.steps < limit)
            && !self.too_big()
            && (!message.code.is_empty() || message.kind.is_create());
        if self.recording {
            let bytes = self.step_bytes(interp);
            self.print(bytes);
            self.steps += 1;
            if let Some(vm) = &mut self.vm {
                vm.step(interp);
            }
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
        let remaining_seen = match interp.result() {
            Err(InstrStop::OutOfGas) => Some(0),
            Err(InstrStop::MemoryOOG) => self.revm_memory_oog_remaining(interp).or(called),
            _ => called,
        };
        if let Some(vm) = &mut self.vm {
            let bytes = vm.step_end(interp, remaining_seen.unwrap_or(interp.gas().remaining()));
            self.print(bytes);
        }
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

/// parity's `vmTrace` as revm-inspectors 0.44.3 builds it from its step deltas, recorded from the
/// hooks [`RevmTracer`] passes on (revm's halt names, a step's cost as revm's tracer reads it).
/// evm2 ends a call or create instruction once its callee returned, where revm-inspectors fills
/// the instruction's remaining gas, result and returned memory at the caller's next step: the
/// same values.
#[derive(Debug, Default)]
struct VmRecorder {
    /// Each open frame's trace, and the step it runs.
    frames: Vec<(VmTrace, Option<VmStep>)>,
    /// The first root frame's trace, once it closed.
    root: Option<VmTrace>,
}

/// A step begun, with what revm-inspectors reads before it runs.
#[derive(Debug)]
struct VmStep {
    pc: usize,
    op: u8,
    gas: u64,
    /// The memory it writes (or an `MLOAD` reads), from its operands.
    memory: Option<Range<usize>>,
    /// An `SSTORE`'s write, from its operands (also when the value does not change).
    store: Option<StorageDelta>,
    /// The callee's trace, for a call or create that entered its frame.
    sub: Option<VmTrace>,
}

impl VmRecorder {
    /// Closes the innermost frame, which ended with `stop`: its trace becomes the subtrace of
    /// the call instruction running in its parent, unless it failed the depth, balance or nonce
    /// check. evm2 never returns `OverflowPayment`, which stands for revm's `InvalidFEOpcode`
    /// here (see [`INVALID_FE_OPCODE`]), a frame that ran.
    fn close(&mut self, stop: InstrStop) {
        let (trace, _) = self.frames.pop().expect("a frame is open");
        let entered = !matches!(stop, InstrStop::CallTooDeep | InstrStop::OutOfFunds | InstrStop::NonceOverflow);
        match self.frames.last_mut() {
            Some((_, Some(step))) if entered && Self::call_like(step.op) => step.sub = Some(trace),
            Some(_) => {}
            None => {
                self.root.get_or_insert(trace);
            }
        }
    }

    /// Begins the step `interp` is about to run.
    fn step(&mut self, interp: &Interpreter<'_, '_, BaseEvmTypes>) {
        let stack = interp.stack();
        let back = |index: usize| stack.peek(index).and_then(|word| usize::try_from(word).ok());
        let op = interp.opcode();
        let (offset, size) = match op {
            op::MLOAD | op::MSTORE => (back(0), Some(32)),
            op::MSTORE8 => (back(0), Some(1)),
            op::CALLDATACOPY | op::CODECOPY | op::RETURNDATACOPY | op::MCOPY => (back(0), back(2)),
            op::EXTCODECOPY => (back(1), back(3)),
            op::CALL | op::CALLCODE => (back(5), back(6)),
            op::DELEGATECALL | op::STATICCALL => (back(4), back(5)),
            _ => (None, None),
        };
        let memory = offset.zip(size.filter(|size| *size != 0)).and_then(|(offset, size)| Some(offset..offset.checked_add(size)?));
        let store = match (op, stack.peek(0), stack.peek(1)) {
            (op::SSTORE, Some(key), Some(val)) => Some(StorageDelta { key, val }),
            _ => None,
        };
        let step = VmStep { pc: interp.pc(), op, gas: interp.gas().remaining(), memory, store, sub: None };
        if let Some((_, current)) = self.frames.last_mut() {
            *current = Some(step);
        }
    }

    /// Ends the current step, which left `gas_seen` gas as revm's tracer reads it: the bytes its
    /// instruction prints at least. An operation rejected before it ran (an undefined opcode, a
    /// stack check) and the `STOP` past the code are no instructions; a halted one has no effects.
    fn step_end(&mut self, interp: &Interpreter<'_, '_, BaseEvmTypes>, gas_seen: u64) -> usize {
        let Some((trace, Some(step))) = self.frames.last_mut().map(|(trace, step)| (trace, step.take())) else {
            return 0;
        };
        let stop = interp.result().err();
        let rejected = matches!(
            stop,
            Some(InstrStop::InvalidOpcode | INVALID_FE_OPCODE | InstrStop::NotActivated | InstrStop::StackUnderflow | InstrStop::StackOverflow)
        );
        if rejected || step.pc >= trace.code.len() {
            return 0;
        }
        let halted = stop.is_some_and(InstrStop::is_halt);
        let call = Self::call_like(step.op);
        let ex = (!halted).then(|| {
            let outputs = if call { 1 } else { OpCode::new(step.op).map_or(0, |op| usize::from(op.outputs())) };
            let stack = interp.stack();
            let stack = stack.as_slice();
            // A call writes only the bytes its callee returned into its output range.
            let range = step.memory.map(|range| match call {
                true => range.start..range.start + range.len().min(interp.return_data().len()),
                false => range,
            });
            let mem = range.filter(|range| !range.is_empty()).and_then(|range| {
                let data = interp.memory().as_slice().get(range.clone())?;
                Some(MemoryDelta { off: range.start, data: Bytes::copy_from_slice(data) })
            });
            VmExecutedOperation {
                used: interp.gas().remaining(),
                push: stack[stack.len().saturating_sub(outputs)..].to_vec(),
                mem,
                store: step.store,
            }
        });
        let bytes = VM_OP_BYTES + ex.as_ref().map_or(0, |ex| 70 * ex.push.len() + ex.mem.as_ref().map_or(0, |mem| 2 * mem.data.len()));
        trace.ops.push(VmInstruction {
            pc: step.pc,
            cost: step.gas.saturating_sub(gas_seen),
            ex,
            sub: step.sub.filter(|_| !halted),
            op: Some(OpCode::new_or_unknown(step.op).to_string()),
            idx: None,
        });
        bytes
    }

    /// Whether `op` calls or creates.
    const fn call_like(op: u8) -> bool {
        matches!(op, op::CALL | op::CALLCODE | op::DELEGATECALL | op::STATICCALL | op::CREATE | op::CREATE2)
    }
}

/// One transaction's accounts and the slots it changed, from its pending state.
#[derive(Debug, Default)]
struct TxChanges(std::collections::BTreeMap<Address, TxAccount>);

/// An account a transaction loaded: before and after it, and the slots it changed.
#[derive(Debug, Default)]
struct TxAccount {
    original: Option<AccountInfo>,
    current: Option<AccountInfo>,
    created: bool,
    selfdestructed: bool,
    storage: Vec<(U256, U256, U256)>,
}

impl StateChangeSink for TxChanges {
    type Error = core::convert::Infallible;

    fn account(&mut self, change: AccountChangeRef<'_>) -> Result<(), Self::Error> {
        let account = self.0.entry(change.address).or_default();
        account.original = change.original.cloned();
        account.current = change.current.cloned();
        account.created = change.created;
        account.selfdestructed = change.selfdestructed;
        Ok(())
    }

    fn account_read(&mut self, address: Address, info: Option<&AccountInfo>) -> Result<(), Self::Error> {
        let account = self.0.entry(address).or_default();
        account.original = info.cloned();
        account.current = info.cloned();
        Ok(())
    }

    fn storage(&mut self, change: StorageChange) -> Result<(), Self::Error> {
        self.0.entry(change.address).or_default().storage.push((change.key, change.original, change.current));
        Ok(())
    }
}

impl Node {
    /// Answers the tracing methods; `None` for other methods.
    pub(super) fn rpc_trace(&self, method: &str, p: &Value) -> Option<Result<Box<RawValue>, RpcError>> {
        Some(match method {
            "debug_traceBlockByNumber" | "debug_traceBlockByHash" => {
                self.debug_trace_block(method.ends_with("ByHash"), p)
            }
            "debug_traceTransaction" => self.debug_trace_transaction(p),
            "debug_traceCall" => self.debug_trace_call(p),
            "debug_traceCallMany" => self.debug_trace_call_many(p),
            "debug_traceBlock" => self.debug_trace_raw_block(p),
            "trace_block" => self.trace_block(p),
            "trace_transaction" => self.trace_transaction(p),
            "trace_call" => self.trace_call(p),
            "trace_callMany" => self.trace_call_many(p),
            "trace_rawTransaction" => self.trace_raw_transaction(p),
            "trace_replayTransaction" => self.trace_replay_transaction(p),
            "trace_replayBlockTransactions" => self.trace_replay_block_transactions(p),
            "trace_get" => self.trace_get(p),
            "trace_filter" => self.trace_filter(p),
            _ => return None,
        })
    }

    /// reth's `debug_trace_block`: every transaction's trace, each as a `{txHash, result}`.
    fn debug_trace_block(&self, by_hash: bool, p: &Value) -> Result<Box<RawValue>, RpcError> {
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
        self.geth_block_traces(&block, &opts)
    }

    /// reth's `debug_trace_raw_block` (`debug_traceBlock`): [`Self::debug_trace_block`] for an
    /// RLP-encoded block, which need not be in the chain but whose parent must.
    fn debug_trace_raw_block(&self, p: &Value) -> Result<Box<RawValue>, RpcError> {
        let raw: Bytes = param(p, 0)?;
        let opts: GethDebugTracingOptions = param::<Option<_>>(p, 1)?.unwrap_or_default();
        let block = alloy_consensus::Block::<SignedTx>::decode(&mut raw.as_ref())
            .map_err(|error| RpcError::internal(format!("failed to decode raw block {error}")))?;
        let senders = block
            .body
            .transactions
            .iter()
            .map(SignerRecoverable::recover_signer)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| RpcError::invalid_params("invalid transaction signature".into()))?;
        let block = StoredBlock {
            hash: block.header.hash_slow(),
            tx_hashes: block.body.transactions.iter().map(SignedTx::trie_hash).collect(),
            header: block.header,
            transactions: block.body.transactions,
            senders,
            receipts: Vec::new(),
            changes: None,
        };
        self.geth_block_traces(&block, &opts)
    }

    /// reth's `trace_block`: every transaction of `block` traced for `opts`, each as a
    /// `{txHash, result}`.
    fn geth_block_traces(&self, block: &StoredBlock, opts: &GethDebugTracingOptions) -> Result<Box<RawValue>, RpcError> {
        let budget = Rc::default();
        let traces = self.trace_transactions(
            block,
            0..block.transactions.len(),
            || Ok(RevmTracer::geth(DebugInspector::new(opts.clone()).map_err(Self::inspector_error)?, opts, &budget)),
            |index, tx, inspector, detached, evm| {
                let hash = block.tx_hashes[index];
                let context = TransactionContext { block_hash: Some(block.hash), tx_index: Some(index), tx_hash: Some(hash) };
                let result = Self::geth_trace(inspector, opts, Some(context), tx, detached, evm)?;
                Ok(TraceResult::Success { result, tx_hash: Some(hash) })
            },
        )?;
        serialized(&traces)
    }

    /// reth's `debug_trace_transaction`: the trace of an included transaction, the transactions
    /// before it in its block replayed first.
    fn debug_trace_transaction(&self, p: &Value) -> Result<Box<RawValue>, RpcError> {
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
        serialized(&traces.pop().expect("one transaction is traced"))
    }

    /// reth's `debug_trace_call`: the request traced as `eth_call` runs it (reth's
    /// `prepare_call_env`), over the state after block `at`, or with `txIndex` inside block `at`
    /// before its transaction at that index.
    fn debug_trace_call(&self, p: &Value) -> Result<Box<RawValue>, RpcError> {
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
        let mut trace = || -> Result<Box<RawValue>, RpcError> {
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
    ) -> Result<Box<RawValue>, RpcError> {
        let block = self.find_block(Some(&json!(at)))?.ok_or_else(|| Self::tracing_block_not_found(&at))?;
        if tx_index >= block.transactions.len() {
            return Err(RpcError::invalid_params(format!(
                "tx_index {tx_index} out of bounds for block with {} transactions",
                block.transactions.len()
            )));
        }
        self.replay(&block, |executor, transactions, parent| {
            for tx in &transactions[..tx_index] {
                executor.execute_transaction(tx).map_err(|error| Self::replay_rejected(error, tx, executor.evm_mut()))?;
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
    ) -> Result<Box<RawValue>, RpcError> {
        // reth makes the tracer before revm validates the transaction (its chain id first).
        DebugInspector::new(opts.clone()).map_err(Self::inspector_error)?;
        let (trace, _) = Self::geth_call_on(evm, &tx()?, opts, &Rc::default())?;
        serialized(&trace)
    }

    /// reth's error for a traced transaction the executor rejected. An underfunded standard
    /// transaction gets base-reth's have/want: its handler first takes the L1 data and operator
    /// fees from the balance, then checks revm's `max_balance_spending` (gas limit × fee cap in
    /// u128, plus value) against what is left.
    pub(super) fn replay_rejected(error: HandlerError, tx: &Recovered<BaseTxEnvelope>, evm: &mut Evm<'_, BaseEvmTypes>) -> RpcError {
        let Some(standard) = tx.inner().as_standard() else { return Self::base_tx_rejected(error, tx.signer()) };
        if error != HandlerError::InsufficientFunds {
            return Self::base_tx_rejected(error, tx.signer());
        }
        let balance = match evm.read_account_info(&tx.signer()) {
            Ok(account) => account.map_or(U256::ZERO, |account| account.balance),
            Err(error) => return RpcError::internal(format!("{error:?}")),
        };
        let fees = BaseTxHandlerHooks::l1_fee(evm, tx.inner())
            .saturating_add(BaseTxHandlerHooks::operator_fee(evm, tx.inner(), standard.gas_limit()));
        let insufficient = |have: U256, want: U256| {
            RpcError::new(-32003, format!("insufficient funds for gas * price + value: have {have} want {want}"))
        };
        let Some(left) = balance.checked_sub(fees) else { return insufficient(balance, fees) };
        let spending = u128::from(standard.gas_limit())
            .checked_mul(standard.max_fee_per_gas())
            .and_then(|fee| U256::from(fee).checked_add(standard.value()));
        match spending {
            Some(spending) => insufficient(left, spending),
            None => RpcError::new(-32003, "gas uint64 overflow"),
        }
    }

    /// Runs the call `tx` on `evm` under a `DebugInspector` for `opts`: its trace, and its
    /// result and pending state.
    fn geth_call_on(
        evm: &mut Evm<'_, BaseEvmTypes>,
        tx: &Recovered<BaseTxEnvelope>,
        opts: &GethDebugTracingOptions,
        budget: &Rc<Cell<usize>>,
    ) -> Result<(GethTrace, TxResultWithState<BaseEvmTypes>), RpcError> {
        let inspector = DebugInspector::new(opts.clone()).map_err(Self::inspector_error)?;
        let inspector = Shared::new(RevmTracer::geth(inspector, opts, budget));
        evm.set_inspector(inspector.handle());
        let detached = evm.transact(tx).map(ExecutedTx::detach);
        evm.clear_inspector();
        let detached = detached.map_err(|error| Self::base_tx_rejected(error, tx.signer()))?;
        let trace = Self::geth_trace(inspector.into_inner(), opts, None, tx, &detached, evm)?;
        Ok((trace, detached))
    }

    /// reth's `debug_traceCallMany`: bundles of requests traced as `debug_traceCall` traces one,
    /// each over the ones before it, on block `blockNumber`'s environment and state after its first
    /// `transactionIndex` transactions (all by default); each bundle runs a block and 12 seconds
    /// after the one before it. The state overrides apply before the first request only.
    fn debug_trace_call_many(&self, p: &Value) -> Result<Box<RawValue>, RpcError> {
        let bundles: Vec<Bundle<BaseTransactionRequest>> = param(p, 0)?;
        let context: StateContext = param::<Option<_>>(p, 1)?.unwrap_or_default();
        let opts: GethDebugTracingCallOptions = param::<Option<_>>(p, 2)?.unwrap_or_default();
        if bundles.is_empty() {
            return Err(RpcError::invalid_params("bundles are empty.".into()));
        }
        let target = context.block_number.unwrap_or_default();
        let block = self.find_block(Some(&json!(target)))?.ok_or_else(|| Self::block_not_found(Some(&json!(target))))?;
        let replayed = context.transaction_index.unwrap_or_default().index().unwrap_or(block.transactions.len());
        // reth reads the block's own state when all its transactions run, but a pending block's.
        if target.is_pending() || replayed != block.transactions.len() {
            return self.replay(&block, |executor, transactions, parent| {
                for tx in transactions.iter().take(replayed) {
                    executor.execute_transaction(tx).map_err(|error| Self::replay_rejected(error, tx, executor.evm_mut()))?;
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
                self.trace_bundles(&chain, evm, &call, &bundles, &opts)
            });
        }
        let call = self.call_block(Some(&json!(block.hash)), false)?;
        let chain = self.chain.read().expect("chain lock");
        let state = self.rpc_state(&chain, &call.parent)?;
        let mut evm = self.call_evm(&chain, &state, &call, super::call::CallKind::Call);
        self.trace_bundles(&chain, &mut evm, &call, &bundles, &opts).map_err(|error| state.read_error(error))
    }

    /// The traces of `bundles` on `evm`, a call EVM on `call`'s environment.
    fn trace_bundles(
        &self,
        chain: &crate::Chain,
        evm: &mut Evm<'_, BaseEvmTypes>,
        call: &CallBlock,
        bundles: &[Bundle<BaseTransactionRequest>],
        opts: &GethDebugTracingCallOptions,
    ) -> Result<Box<RawValue>, RpcError> {
        // reth makes the tracer once the state is ready.
        DebugInspector::new(opts.tracing_options.clone()).map_err(Self::inspector_error)?;
        let mut state_overrides = opts.state_overrides.clone();
        let budget = Rc::default();
        let mut env = call.env;
        let mut traces = Vec::with_capacity(bundles.len());
        for (bundle_index, bundle) in bundles.iter().enumerate() {
            let mut bundle_traces = Vec::with_capacity(bundle.transactions.len());
            for (index, request) in bundle.transactions.iter().enumerate() {
                let overrides = state_overrides.take();
                let mut at =
                    CallBlock { parent: Arc::clone(&call.parent), env, spec_timestamp: call.spec_timestamp, forecast_millis: None };
                if let Some(block_overrides) = &bundle.block_override {
                    Self::apply_block_overrides(&mut at.env, block_overrides);
                }
                evm.set_block(at.env);
                // A later bundle's `BLOCKHASH` reads blocks past the state's window, which reth
                // reads from the chain: canonical hashes, zero for blocks it does not hold.
                let number: u64 = at.env.number.saturating_to();
                for ancestor in number.saturating_sub(crate::BLOCK_HASH_WINDOW).max(call.parent.number() + 1)..number {
                    let hash = chain.canonical_hash(ancestor).unwrap_or_default();
                    evm.overlay_db_mut().insert_block_hash(&U256::from(ancestor), &hash);
                }
                if request.as_base_tx().is_some() {
                    if let Some(overrides) = &overrides {
                        Self::apply_state_overrides(evm, overrides)?;
                    }
                    return Err(RpcError::invalid_params(BASE_TX_UNSUPPORTED.into()));
                }
                let request: TransactionRequest = request.clone().into();
                let (tx, gas, nonce) =
                    self.prepare_call_on(chain, evm, &request, &at, overrides.as_ref(), bundle.block_override.as_ref())?;
                let (trace, detached) = Self::geth_call_on(evm, &tx.recovered(gas, nonce)?, &opts.tracing_options, &budget)?;
                if index + 1 < bundle.transactions.len() || bundle_index + 1 < bundles.len() {
                    evm.commit_source(&detached.pending_state);
                }
                bundle_traces.push(trace);
            }
            env.number += U256::from(1);
            env.timestamp += U256::from(12);
            traces.push(bundle_traces);
        }
        serialized(&traces)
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
    fn trace_block(&self, p: &Value) -> Result<Box<RawValue>, RpcError> {
        let block = self.find_block(p.get(0))?.ok_or_else(|| Self::block_not_found(p.get(0)))?;
        if block.transactions.is_empty() {
            return serialized(&Value::Array(Vec::new()));
        }
        let traces = self.parity_traces(&block, 0..block.transactions.len())?;
        serialized(&traces.into_iter().flatten().collect::<Vec<_>>())
    }

    /// reth's `trace_transaction`: the parity traces of an included transaction, or `null`.
    fn trace_transaction(&self, p: &Value) -> Result<Box<RawValue>, RpcError> {
        let hash: B256 = param(p, 0)?;
        let Some((block, index)) = self.indexed_transaction(&hash) else { return serialized(&Value::Null) };
        let mut traces = self.parity_traces(&block, index..index + 1)?;
        serialized(&traces.pop().expect("one transaction is traced"))
    }

    /// reth's `trace_get`: the parity trace of an included transaction at a `traceAddress`, or
    /// `null`.
    fn trace_get(&self, p: &Value) -> Result<Box<RawValue>, RpcError> {
        let hash: B256 = param(p, 0)?;
        let indices: Vec<Index> = param(p, 1)?;
        let Some((block, index)) = self.indexed_transaction(&hash) else { return serialized(&Value::Null) };
        let traces = self.parity_traces(&block, index..index + 1)?;
        let address: Vec<usize> = indices.into_iter().map(usize::from).collect();
        serialized(&traces.into_iter().flatten().find(|trace| trace.trace.trace_address == address))
    }

    /// reth's `trace_filter`: the parity traces of the canonical blocks `fromBlock` to `toBlock`
    /// (the head by default, at most [`TRACE_FILTER_BLOCKS_MAX`] apart, those tiger holds) that
    /// match the addresses, past the first `after`, at most `count` (Base has no block rewards).
    fn trace_filter(&self, p: &Value) -> Result<Box<RawValue>, RpcError> {
        let filter: TraceFilter = param(p, 0)?;
        let matcher = filter.matcher();
        let chain = self.chain.read().expect("chain lock");
        let latest = chain.head().number();
        let start = filter.from_block.unwrap_or(latest);
        let (earliest, pruned) = (chain.earliest(), Self::is_pruned(&chain, start));
        drop(chain);
        let end = filter.to_block.unwrap_or(latest);
        for number in [start, end] {
            if number > latest {
                return Err(RpcError::new(-32001, format!("block not found: {}", BlockId::number(number))));
            }
        }
        // Blocks below the first one the datadir holds are skipped, as base-reth skips blocks
        // it lacks; only pruned bodies are its pruned history.
        if pruned {
            return Err(Self::pruned(start, earliest));
        }
        if start > end {
            return Err(RpcError::invalid_params("invalid parameters: fromBlock cannot be greater than toBlock".into()));
        }
        if end - start > TRACE_FILTER_BLOCKS_MAX {
            return Err(RpcError::invalid_params(format!(
                "Block range too large; currently limited to {TRACE_FILTER_BLOCKS_MAX} blocks"
            )));
        }
        let mut after = filter.after.map(|after| usize::try_from(after).unwrap_or(usize::MAX));
        let count = filter.count.map(|count| usize::try_from(count).unwrap_or(usize::MAX));
        let mut traces = Vec::new();
        for number in start..=end {
            let block = self.chain.read().expect("chain lock").canonical_block(number);
            let Some(block) = block.filter(|block| !block.transactions.is_empty()) else { continue };
            let matched = self.parity_traces(&block, 0..block.transactions.len())?.into_iter().flatten();
            traces.extend(matched.filter(|trace| matcher.matches(&trace.trace)));
            // reth's `apply_trace_filter_pagination`, after each block.
            if let Some(cutoff) = after.filter(|cutoff| *cutoff < traces.len()) {
                traces.drain(..cutoff);
                after = None;
            }
            if let Some(count) = count.filter(|count| after.is_none() && *count < traces.len()) {
                traces.truncate(count);
                return serialized(&traces);
            }
        }
        if after.is_some_and(|cutoff| cutoff >= traces.len()) {
            return serialized(&Value::Array(Vec::new()));
        }
        serialized(&traces)
    }

    /// reth's `trace_call`: the request run as `eth_call` runs it (reth's `prepare_call_env`)
    /// over the state after block `at`, traced as `types` ask.
    fn trace_call(&self, p: &Value) -> Result<Box<RawValue>, RpcError> {
        let request: BaseTransactionRequest = param(p, 0)?;
        let types: HashSet<TraceType> = param(p, 1)?;
        let at: BlockId = param::<Option<BlockId>>(p, 2)?.unwrap_or_default();
        let state_overrides: Option<StateOverride> = param(p, 3)?;
        let block_overrides: Option<BlockOverrides> = param(p, 4)?;
        let base_tx = request.as_base_tx().is_some();
        let request: TransactionRequest = request.into();
        let mut block = self.call_block(Some(&json!(at)), false)?;
        let chain = self.chain.read().expect("chain lock");
        let state = self.rpc_state(&chain, &block.parent)?;
        let mut trace = || -> Result<Box<RawValue>, RpcError> {
            if base_tx {
                let mut evm = self.call_evm(&chain, &state, &block, super::call::CallKind::Call);
                if let Some(overrides) = &state_overrides {
                    Self::apply_state_overrides(&mut evm, overrides)?;
                }
                return Err(RpcError::invalid_params(BASE_TX_UNSUPPORTED.into()));
            }
            let (mut evm, tx, gas, nonce) =
                self.prepare_call(&chain, &state, &request, &mut block, state_overrides.as_ref(), block_overrides.as_ref())?;
            let tx = tx.recovered(gas, nonce)?;
            let (results, _) = Self::trace_results_on(&mut evm, &tx, &types, &Rc::default())?;
            serialized(&results)
        };
        trace().map_err(|error| state.read_error(error))
    }

    /// reth's `trace_callMany`: each request run as `trace_call` runs it, without overrides, over
    /// the state after block `at` and the requests before it.
    fn trace_call_many(&self, p: &Value) -> Result<Box<RawValue>, RpcError> {
        let calls: Vec<(BaseTransactionRequest, HashSet<TraceType>)> = param(p, 0)?;
        let at: BlockId = param::<Option<BlockId>>(p, 1)?.unwrap_or_default();
        let block = self.call_block(Some(&json!(at)), false)?;
        let chain = self.chain.read().expect("chain lock");
        let state = self.rpc_state(&chain, &block.parent)?;
        let budget = Rc::default();
        let trace = || -> Result<Box<RawValue>, RpcError> {
            let mut evm = self.call_evm(&chain, &state, &block, super::call::CallKind::Call);
            let mut results = Vec::with_capacity(calls.len());
            for (index, (request, types)) in calls.iter().enumerate() {
                if request.as_base_tx().is_some() {
                    return Err(RpcError::invalid_params(BASE_TX_UNSUPPORTED.into()));
                }
                // Each request starts from the block's environment, as reth's does.
                evm.set_block(block.env);
                let request: TransactionRequest = request.clone().into();
                let (tx, gas, nonce) = self.prepare_call_on(&chain, &mut evm, &request, &block, None, None)?;
                let tx = tx.recovered(gas, nonce)?;
                let (result, detached) = Self::trace_results_on(&mut evm, &tx, types, &budget)?;
                results.push(result);
                if index + 1 < calls.len() {
                    evm.commit_source(&detached.pending_state);
                }
            }
            serialized(&results)
        };
        trace().map_err(|error| state.read_error(error))
    }

    /// reth's `trace_rawTransaction`: the signed transaction run as block `at`'s environment runs
    /// it, every check and fee included, over the state after it.
    fn trace_raw_transaction(&self, p: &Value) -> Result<Box<RawValue>, RpcError> {
        let raw: Bytes = param(p, 0)?;
        let types: HashSet<TraceType> = param(p, 1)?;
        let at: BlockId = param::<Option<BlockId>>(p, 2)?.unwrap_or_default();
        let signed = Self::recover_raw_transaction(&raw)?;
        let block = self.call_block(Some(&json!(at)), false)?;
        let tx = Recovered::new_unchecked(Transactions::execution_form(signed.inner(), raw), signed.signer());
        let chain = self.chain.read().expect("chain lock");
        let state = self.rpc_state(&chain, &block.parent)?;
        let trace = || -> Result<Box<RawValue>, RpcError> {
            let mut evm = self.call_evm(&chain, &state, &block, super::call::CallKind::Call);
            let spec = self.spec.spec_at(block.spec_timestamp);
            evm.set_block_and_execution_config(
                block.env,
                BaseEvmTypes::execution_config(spec, self.spec.chain_id),
                spec,
                BaseEvmTypes::tx_registry(spec),
                BaseEvmTypes::precompiles(spec, &self.spec),
            );
            evm.ext_mut().l1 = L1BlockInfo::fetch(&mut evm, spec).map_err(Self::handler_error)?;
            let (results, _) = Self::trace_results_on(&mut evm, &tx, &types, &Rc::default())?;
            serialized(&results)
        };
        trace().map_err(|error| state.read_error(error))
    }

    /// reth's `trace_replayTransaction`: an included transaction traced as `types` ask, with its
    /// hash, or `null`.
    fn trace_replay_transaction(&self, p: &Value) -> Result<Box<RawValue>, RpcError> {
        let hash: B256 = param(p, 0)?;
        let types: HashSet<TraceType> = param(p, 1)?;
        let Some((block, index)) = self.indexed_transaction(&hash) else { return serialized(&Value::Null) };
        let mut traces = self.replay_results(&block, index..index + 1, &types)?;
        serialized(&traces.pop().expect("one transaction is traced"))
    }

    /// reth's `trace_replayBlockTransactions`: every transaction of the block traced as `types`
    /// ask, with its hash; `null` for an unknown block, `[]` for one without transactions.
    fn trace_replay_block_transactions(&self, p: &Value) -> Result<Box<RawValue>, RpcError> {
        let types: HashSet<TraceType> = param(p, 1)?;
        let Some(block) = self.find_block(p.get(0))? else { return serialized(&Value::Null) };
        if block.transactions.is_empty() {
            return serialized(&Value::Array(Vec::new()));
        }
        serialized(&self.replay_results(&block, 0..block.transactions.len(), &types)?)
    }

    /// The trace results of `block`'s transactions in `traced`, each with its hash.
    fn replay_results(
        &self,
        block: &StoredBlock,
        traced: Range<usize>,
        types: &HashSet<TraceType>,
    ) -> Result<Vec<TraceResultsWithTransactionHash>, RpcError> {
        let budget = Rc::default();
        self.trace_transactions(
            block,
            traced,
            || Ok(RevmTracer::results(types, &budget)),
            |index, _, inspector, detached, evm| {
                let full_trace = Self::trace_results(inspector, types, detached, evm)?;
                Ok(TraceResultsWithTransactionHash { full_trace, transaction_hash: block.tx_hashes[index] })
            },
        )
    }

    /// Runs `tx` on `evm` under a parity tracer for `types`: its trace results, and the result
    /// and pending state.
    fn trace_results_on(
        evm: &mut Evm<'_, BaseEvmTypes>,
        tx: &Recovered<BaseTxEnvelope>,
        types: &HashSet<TraceType>,
        budget: &Rc<Cell<usize>>,
    ) -> Result<(TraceResults, TxResultWithState<BaseEvmTypes>), RpcError> {
        let inspector = Shared::new(RevmTracer::results(types, budget));
        evm.set_inspector(inspector.handle());
        let detached = evm.transact(tx).map(ExecutedTx::detach);
        evm.clear_inspector();
        let detached = detached.map_err(|error| Self::base_tx_rejected(error, tx.signer()))?;
        let results = Self::trace_results(inspector.into_inner(), types, &detached, evm)?;
        Ok((results, detached))
    }

    /// reth's `into_trace_results_with_state` for a transaction `evm` ran but did not commit,
    /// with revm-inspectors 0.44.3's traces (see [`Self::revm_parity_trace`]), `vmTrace` (see
    /// [`VmRecorder`]) and state diff (see [`Self::state_diff`]), which the evm2 port's differ from.
    fn trace_results(
        inspector: RevmTracer<TracingInspector>,
        types: &HashSet<TraceType>,
        detached: &TxResultWithState<BaseEvmTypes>,
        evm: &mut Evm<'_, BaseEvmTypes>,
    ) -> Result<TraceResults, RpcError> {
        if inspector.too_big() {
            return Err(Self::response_too_big());
        }
        let budget = Rc::clone(&inspector.budget);
        let vm_trace = inspector.vm.map(|vm| vm.root.unwrap_or_default());
        let mut results = inspector.inner.into_parity_builder().into_trace_results(&detached.result, types);
        for trace in &mut results.trace {
            Self::revm_parity_trace(trace);
        }
        if results.vm_trace.is_some() {
            results.vm_trace = vm_trace;
        }
        if let Some(diff) = &mut results.state_diff {
            *diff = Self::state_diff(&detached.pending_state, evm.overlay_db_mut());
            let printed: usize = diff
                .values()
                .map(|account| FRAME_BYTES + STORAGE_ENTRY_BYTES * account.storage.len())
                .sum();
            budget.set(budget.get().saturating_add(printed));
            if budget.get() > MAX_RESPONSE_SIZE {
                return Err(Self::response_too_big());
            }
        }
        Ok(results)
    }

    /// revm-inspectors 0.44.3's `populate_state_diff` for a transaction's `pending` state over
    /// `db`, the state before it: an account it destroyed is removed (unless it did not exist), one
    /// that did not exist is added when created or left non-empty, and any other one's changes are
    /// listed, its code when the code hash changed (EIP-7702 too), its slots when changed.
    fn state_diff(pending: &PendingState, db: &mut dyn DynDatabase) -> StateDiff {
        let mut changes = TxChanges::default();
        let Ok(()) = pending.visit(&mut changes);
        // revm-inspectors' `load_account_code`, a failed read as no code.
        let mut code = |info: &AccountInfo| -> Bytes {
            if info.code_hash == KECCAK256_EMPTY {
                return Bytes::new();
            }
            match &info.code {
                Some(code) => code.original_bytes(),
                None => db.get_code_by_hash(&info.code_hash).map_or_else(|_| Bytes::new(), |code| code.original_bytes()),
            }
        };
        let mut diff = StateDiff::default();
        for (address, account) in changes.0 {
            let existed = account.original.is_some();
            if account.selfdestructed && !existed {
                continue;
            }
            let before = account.original.unwrap_or_default();
            let after = account.current.unwrap_or_default();
            let changed = account.storage.iter().filter(|(_, from, to)| from != to);
            let mut entry = AccountDiff::default();
            if account.selfdestructed {
                entry.balance = Delta::Removed(before.balance);
                entry.nonce = Delta::Removed(U64::from(before.nonce));
                entry.code = Delta::Removed(code(&before));
            } else if !existed && (account.created || !after.is_empty()) {
                entry.balance = Delta::Added(after.balance);
                entry.nonce = Delta::Added(U64::from(after.nonce));
                entry.code = Delta::Added(code(&after));
                entry.storage = changed.map(|(key, _, to)| (B256::from(*key), Delta::Added(B256::from(*to)))).collect();
            } else {
                if before.code_hash != after.code_hash {
                    entry.code = Delta::changed(code(&before), code(&after));
                }
                entry.storage =
                    changed.map(|(key, from, to)| (B256::from(*key), Delta::changed(B256::from(*from), B256::from(*to)))).collect();
                if entry.storage.is_empty() && before == after {
                    continue;
                }
                entry.balance = match before.balance == after.balance {
                    true => Delta::Unchanged,
                    false => Delta::changed(before.balance, after.balance),
                };
                entry.nonce = match before.nonce == after.nonce {
                    true => Delta::Unchanged,
                    false => Delta::changed(U64::from(before.nonce), U64::from(after.nonce)),
                };
            }
            diff.insert(address, entry);
        }
        diff
    }

    /// The localized parity traces of `block`'s transactions in `traced`, with reth's
    /// `TracingInspectorConfig::default_parity`.
    fn parity_traces(&self, block: &StoredBlock, traced: Range<usize>) -> Result<Vec<Vec<LocalizedTransactionTrace>>, RpcError> {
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
                Ok(traces)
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
                    executor.execute_transaction(tx).map_err(|error| Self::replay_rejected(error, tx, executor.evm_mut()))?;
                    continue;
                }
                let shared = Shared::new(match first.take() {
                    Some(inspector) => inspector,
                    None => inspector()?,
                });
                executor.evm_mut().set_inspector(shared.handle());
                let detached = executor.execute_transaction_detached(tx);
                executor.evm_mut().clear_inspector();
                let detached = detached.map_err(|error| Self::replay_rejected(error, tx, executor.evm_mut()))?;
                traces.push(read(index, tx, shared.into_inner(), &detached, executor.evm_mut())?);
                executor.commit_detached(&detached);
            }
            Ok(traces)
        })
    }

    /// Runs `trace` on an executor for `block` over its parent's post-state, the block's
    /// pre-execution changes applied (reth's `apply_pre_execution_changes`), with the block's
    /// transactions in their execution form and the parent.
    pub(super) fn replay<T>(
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
            // A block (such as a raw one) not numbered after its parent moves the `BLOCKHASH`
            // window off the parent's ancestry: reth answers it by number, zero for unknown ones.
            let (parts, moved) = {
                let chain = self.chain.read().expect("chain lock");
                Self::check_state_held(&chain, &parent)?;
                let parts = chain.state_parts(&parent).map_err(|error| Self::state_error(&chain, &parent, error))?;
                let moved = if block.number() == parent.number() + 1 {
                    Vec::new()
                } else {
                    Self::moved_block_hashes(&chain, block.number(), parent.number())
                };
                (parts, moved)
            };
            let Some(local) = parts.open().map_err(RpcError::internal)? else { continue };
            let state = self.rpc_state_of(local, &parent);
            let trace = trace.take().expect("the replay runs once");
            let replayed = BaseBlockExecutor::for_block(&self.spec, &env, Db::new(RpcDb(&state)))
                .map_err(Self::handler_error)
                .and_then(|mut executor| {
                    for (at, hash) in &moved {
                        executor.evm_mut().overlay_db_mut().insert_block_hash(&U256::from(*at), hash);
                    }
                    trace(&mut executor, &transactions, &parent)
                });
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
            // Creates with empty initcode.
            "0x00000000000000000000000000000000000000fa": { "balance": "0x0", "code": "0x5f5f5ff05000" },
            // Copies 64 bytes of calldata to 1 MiB, an expansion its gas cannot pay.
            "0x00000000000000000000000000000000000000f9": { "balance": "0x0", "code": "0x60406000621000003700" },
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
        // Its callee runs no code, yet the call steps cost the gas they forward, and vmTrace keeps
        // them with an empty subtrace.
        let logs = call(&node, "debug_traceCall", json!([delegated, "latest"]))["result"]["structLogs"].clone();
        for limit in 1..logs.as_array().unwrap().len() {
            let limited = call(&node, "debug_traceCall", json!([delegated, "latest", { "limit": limit }]))["result"]["structLogs"].clone();
            assert_eq!(limited.as_array().unwrap().last().unwrap(), &logs[limit - 1], "limit {limit}");
        }
        let costs: Vec<Value> = logs.as_array().unwrap().iter().filter(|log| log["op"].as_str().unwrap().ends_with("CALL")).map(|log| log["gasCost"].clone()).collect();
        let vm = call(&node, "trace_call", json!([delegated, ["vmTrace"]]))["result"]["vmTrace"]["ops"].clone();
        let ops: Vec<Value> = vm.as_array().unwrap().iter().filter(|op| op["op"].as_str().unwrap().ends_with("CALL")).map(|op| json!([op["cost"], op["sub"]])).collect();
        // The 65535 forwarded, f8 cold (2600) then warm (100), its delegation (100), one word.
        let empty = json!({ "code": "0x", "ops": [] });
        assert_eq!(costs, vec![json!(65_535 + 2_600 + 100 + 3), json!(65_535 + 100 + 100)]);
        assert_eq!(ops, vec![json!([costs[0], empty]), json!([costs[1], empty])]);
        // An out-of-gas step costs all the gas it had: the counter's `SSTORE` (22100) with 3000 left.
        let starved = json!({ "from": sender, "to": COUNTER, "gas": format!("{:#x}", 21_000 + 5_200) });
        let logs = call(&node, "debug_traceCall", json!([starved, "latest"]))["result"]["structLogs"].clone();
        let last = logs.as_array().unwrap().last().unwrap().clone();
        assert_eq!((last["op"].clone(), last["gasCost"].clone()), (json!("SSTORE"), last["gas"].clone()));
        // revm runs empty initcode, so its implicit `STOP` is a step.
        let empty_create = json!({ "from": sender, "to": "0x00000000000000000000000000000000000000fa" });
        let logs = call(&node, "debug_traceCall", json!([empty_create, "latest"]))["result"]["structLogs"].clone();
        let ops: Vec<(Value, Value)> = logs.as_array().unwrap().iter().map(|log| (log["op"].clone(), log["depth"].clone())).collect();
        let step = |op: &str, depth: u64| (json!(op), json!(depth));
        assert_eq!(ops, vec![step("PUSH0", 1), step("PUSH0", 1), step("PUSH0", 1), step("CREATE", 1), step("STOP", 2), step("POP", 1), step("STOP", 1)]);
        // A copy whose memory expansion fails costs its static and copy gas (3 + 3 × 2 words),
        // as revm charges them before the expansion; vmTrace keeps it without effects.
        let copier = json!({ "from": sender, "to": "0x00000000000000000000000000000000000000f9", "gas": format!("{:#x}", 21_000 + 100) });
        let logs = call(&node, "debug_traceCall", json!([copier, "latest"]))["result"]["structLogs"].clone();
        let last = logs.as_array().unwrap().last().unwrap().clone();
        assert_eq!(
            (last["op"].clone(), last["gas"].clone(), last["gasCost"].clone(), last["error"].clone()),
            (json!("CALLDATACOPY"), json!(91), json!(9), json!("Some(MemoryOOG)"))
        );
        let ops = call(&node, "trace_call", json!([copier, ["vmTrace"]]))["result"]["vmTrace"]["ops"].clone();
        let last = ops.as_array().unwrap().last().unwrap().clone();
        assert_eq!((last["op"].clone(), last["cost"].clone(), last["ex"].clone()), (json!("CALLDATACOPY"), json!(9), Value::Null));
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

    /// `trace_replay*`, `trace_call*` and `trace_rawTransaction` as reth answers them: a deposit to
    /// a contract that calls one returning a byte into a 32-byte range, and an L1-fee transfer to
    /// [`COUNTER`]. The call instruction's `vmTrace` entry costs the gas it forwarded, leaves the
    /// gas left after its callee returned, pushes the result, writes only the returned byte and
    /// holds the callee's trace; state diffs add an account that did not exist, leave out one
    /// touched but still empty, and `trace_callMany` runs each call over the ones before it. Then
    /// `trace_get`, `trace_filter`, `debug_traceCallMany` and `debug_traceBlock` over the block.
    #[test]
    fn trace_results_filters_and_bundles_trace_as_reth() {
        let root = "0x00000000000000000000000000000000000000c2";
        let returner = "0x00000000000000000000000000000000000000c1";
        let (transfer, sender) = signed(0, COUNTER.parse().unwrap(), 1, Bytes::new());
        let node = traced_node(
            sender,
            json!({
                root: { "balance": "0x0", "code": "0x602060006000600060006 0c15af100".replace(' ', "") },
                returner: { "balance": "0x0", "code": "0x602a60005260016 01ff3".replace(' ', "") },
                // Returns `BLOCKHASH(1)`.
                "0x00000000000000000000000000000000000000c3": { "balance": "0x0", "code": "0x6001406000526020 6000f3".replace(' ', "") },
            }),
        );
        advance(&node, &[l1_info(), deposit(root, 1, 0, Bytes::new()), transfer]);
        let hashes = call(&node, "eth_getBlockByNumber", json!(["0x1", false]))["result"]["transactions"].clone();
        let all = json!(["trace", "vmTrace", "stateDiff"]);
        let replayed = call(&node, "trace_replayTransaction", json!([hashes[1], all]))["result"].clone();
        let op = |pc: u64, op: &str, cost: u64, used: u64, push: Value| {
            json!({ "pc": pc, "op": op, "cost": cost, "ex": { "used": used, "push": push, "mem": null, "store": null }, "sub": null })
        };
        // 79000 gas after the intrinsic 21000; the call costs 2600 (cold) + 3 (memory) + the 75184
        // it forwards (all but a 64th of what is left), and its callee spends 18.
        let mut call_op = op(13, "CALL", 2_603 + 75_184, 79_000 - 3 * 6 - 2 - 2_603 - 18, json!(["0x1"]));
        call_op["ex"]["mem"] = json!({ "off": 0, "data": "0x2a" });
        let mut mstore = op(4, "MSTORE", 6, 75_184 - 12, json!([]));
        mstore["ex"]["mem"] = json!({ "off": 0, "data": format!("0x{:064x}", 0x2a) });
        call_op["sub"] = json!({ "code": "0x602a6000526001601ff3", "ops": [
            op(0, "PUSH1", 3, 75_181, json!(["0x2a"])),
            op(2, "PUSH1", 3, 75_178, json!(["0x0"])),
            mstore,
            op(5, "PUSH1", 3, 75_169, json!(["0x1"])),
            op(7, "PUSH1", 3, 75_166, json!(["0x1f"])),
            op(9, "RETURN", 0, 75_166, json!([])),
        ] });
        let depositor = "0x0000000000000000000000000000000000000010";
        assert_eq!(replayed, json!({
            "output": "0x",
            // The L1 attributes deposit before it came from the same depositor.
            "stateDiff": { depositor: { "balance": "=", "code": "=", "nonce": { "*": { "from": "0x1", "to": "0x2" } }, "storage": {} } },
            "trace": [
                { "action": { "from": depositor, "callType": "call", "gas": "0x13498", "input": "0x", "to": root, "value": "0x0" },
                  "result": { "gasUsed": format!("{:#x}", 79_000 - 76_359), "output": "0x" }, "subtraces": 1, "traceAddress": [], "type": "call" },
                { "action": { "from": root, "callType": "call", "gas": "0x125b0", "input": "0x", "to": returner, "value": "0x0" },
                  "result": { "gasUsed": "0x12", "output": "0x2a" }, "subtraces": 0, "traceAddress": [0], "type": "call" },
            ],
            "vmTrace": { "code": "0x6020600060006000600060c15af100", "ops": [
                op(0, "PUSH1", 3, 78_997, json!(["0x20"])),
                op(2, "PUSH1", 3, 78_994, json!(["0x0"])),
                op(4, "PUSH1", 3, 78_991, json!(["0x0"])),
                op(6, "PUSH1", 3, 78_988, json!(["0x0"])),
                op(8, "PUSH1", 3, 78_985, json!(["0x0"])),
                op(10, "PUSH1", 3, 78_982, json!(["0xc1"])),
                op(12, "GAS", 2, 78_980, json!([format!("{:#x}", 78_980)])),
                call_op,
                op(14, "STOP", 0, 76_359, json!([])),
            ] },
            "transactionHash": hashes[1],
        }));
        // The transfer pays 43112 gas at 10 wei (the tip over the base fee of 1 to the sequencer
        // vault) and the L1 fee of 1600; the operator fee vault gets 0 and stays out.
        let block = call(&node, "trace_replayBlockTransactions", json!(["0x1", ["stateDiff"]]))["result"].clone();
        let changed = |from: u64, to: u64| json!({ "*": { "from": format!("{from:#x}"), "to": format!("{to:#x}") } });
        let word = |value: u8| format!("0x{value:064x}");
        let slot = |from: u8, to: u8| json!({ word(0): { "*": { "from": word(from), "to": word(to) } } });
        let gas = 21_000 + 22_112;
        let funds = 1_000_000_000_000_000_000u64;
        let account = |balance: Value, nonce: Value, storage: Value| json!({ "balance": balance, "code": "=", "nonce": nonce, "storage": storage });
        assert_eq!(block[2], json!({
            "output": "0x", "trace": [], "vmTrace": null, "transactionHash": hashes[2],
            "stateDiff": {
                COUNTER: account(changed(0, 1), json!("="), slot(0, 1)),
                sender.to_string().to_lowercase(): account(changed(funds, funds - 10 * gas - 1_600 - 1), changed(0, 1), json!({})),
                "0x4200000000000000000000000000000000000011": account(changed(1, 1 + 9 * gas), json!("="), json!({})),
                "0x4200000000000000000000000000000000000019": account(changed(1, 1 + gas), json!("="), json!({})),
                "0x420000000000000000000000000000000000001a": account(changed(1, 1 + 1_600), json!("="), json!({})),
            },
        }));
        assert_eq!(block[1]["stateDiff"], replayed["stateDiff"]);
        // Two calls from the zero address: the second sees the first's slot and nonce.
        let counter = json!({ "to": COUNTER });
        let many = call(&node, "trace_callMany", json!([[[counter, ["stateDiff"]], [counter, ["stateDiff"]]], "latest"]))["result"].clone();
        let zero = "0x0000000000000000000000000000000000000000";
        assert_eq!(many, json!([
            { "output": "0x", "trace": [], "vmTrace": null, "stateDiff": {
                COUNTER: account(json!("="), json!("="), slot(1, 2)),
                zero: { "balance": { "+": "0x0" }, "code": { "+": "0x" }, "nonce": { "+": "0x1" }, "storage": {} },
            } },
            { "output": "0x", "trace": [], "vmTrace": null, "stateDiff": {
                COUNTER: account(json!("="), json!("="), slot(2, 3)),
                zero: account(json!("="), changed(1, 2), json!({})),
            } },
        ]));
        assert_eq!(call(&node, "trace_call", json!([counter, ["stateDiff"]]))["result"], many[0]);
        // A signed transaction runs with its fees, over the state after the block.
        let (raw, _) = signed(1, COUNTER.parse().unwrap(), 0, Bytes::new());
        let traced = call(&node, "trace_rawTransaction", json!([raw, ["stateDiff"]]))["result"]["stateDiff"].clone();
        let raw_gas = 21_000 + 5_012;
        let paid = funds - 10 * gas - 1_600 - 1;
        assert_eq!(traced[COUNTER], account(json!("="), json!("="), slot(1, 2)));
        assert_eq!(traced[sender.to_string().to_lowercase()], account(changed(paid, paid - 10 * raw_gas - 1_600), changed(1, 2), json!({})));
        // reth's errors and nulls.
        let error = |method: &str, params: Value| call(&node, method, params)["error"].clone();
        let (stale, _) = signed(0, COUNTER.parse().unwrap(), 1, Bytes::new());
        assert_eq!(
            error("trace_rawTransaction", json!([stale, ["trace"]])),
            json!({ "code": -32000, "message": "nonce too low: next nonce 1, tx nonce 0" })
        );
        assert_eq!(call(&node, "trace_replayTransaction", json!([B256::repeat_byte(9), ["trace"]]))["result"], Value::Null);
        assert_eq!(call(&node, "trace_replayBlockTransactions", json!(["0x9", ["trace"]]))["result"], Value::Null);
        assert_eq!(error("trace_call", json!([counter, ["trace"], "0x9"])), json!({ "code": -32001, "message": "block not found: 0x9" }));

        // trace_get by `traceAddress`, and trace_filter by address and page over the block's
        // four traces (the L1 attributes deposit, the deposit's two, the transfer).
        let localized = call(&node, "trace_transaction", json!([hashes[1]]))["result"].clone();
        assert_eq!(call(&node, "trace_get", json!([hashes[1], ["0x0"]]))["result"], localized[1]);
        assert_eq!(call(&node, "trace_get", json!([hashes[1], []]))["result"], localized[0]);
        assert_eq!(call(&node, "trace_get", json!([hashes[1], ["0x1"]]))["result"], Value::Null);
        let filter = |filter: Value| call(&node, "trace_filter", json!([filter]));
        assert_eq!(filter(json!({ "fromBlock": "0x1", "toAddress": [returner] }))["result"], json!([localized[1]]));
        assert_eq!(filter(json!({ "after": 1, "count": 1 }))["result"], json!([localized[0]]));
        assert_eq!(filter(json!({ "after": 4 }))["result"], json!([]));
        assert_eq!(filter(json!({ "toBlock": "0x5" }))["error"], json!({ "code": -32001, "message": "block not found: 0x5" }));
        assert_eq!(
            filter(json!({ "fromBlock": "0x1", "toBlock": "0x0" }))["error"],
            json!({ "code": -32602, "message": "invalid parameters: fromBlock cannot be greater than toBlock" })
        );

        // debug_traceCallMany before the block's transactions: the second bundle sees the first's
        // slot.
        let diff = json!({ "tracer": "prestateTracer", "tracerConfig": { "diffMode": true } });
        let context = json!({ "blockNumber": "0x1", "transactionIndex": 0 });
        let bundles = json!([{ "transactions": [counter] }, { "transactions": [counter] }]);
        let many = call(&node, "debug_traceCallMany", json!([bundles, context, diff]))["result"].clone();
        assert_eq!(many[0][0]["post"][COUNTER]["storage"], json!({ word(0): word(1) }));
        assert_eq!(many[1][0]["post"][COUNTER]["storage"], json!({ word(0): word(2) }));
        assert_eq!(error("debug_traceCallMany", json!([[]])), json!({ "code": -32602, "message": "bundles are empty." }));
        // Over the genesis state, the third bundle runs at block 2 and reads block 1's hash from
        // the chain, the first two (blocks 0 and 1) zero.
        let hasher = json!({ "transactions": [{ "to": "0x00000000000000000000000000000000000000c3" }] });
        let outputs = call(&node, "debug_traceCallMany", json!([[hasher, hasher, hasher], { "blockNumber": "0x0" }, { "tracer": "callTracer" }]))["result"]
            .as_array()
            .unwrap()
            .iter()
            .map(|bundle| bundle[0]["output"].clone())
            .collect::<Vec<_>>();
        let block_one = call(&node, "eth_getBlockByNumber", json!(["0x1", false]))["result"]["hash"].clone();
        assert_eq!(outputs, vec![json!(word(0)), json!(word(0)), block_one]);
        // Over the replayed pending block, whose transfer read the L1 fee parameters, calls pay
        // the L1 fee vault nothing, as base-reth's: it holds the transfer's 1600 only.
        let bundles = json!([{ "transactions": [{}, {}] }]);
        let pending = json!([bundles, { "blockNumber": "pending" }, { "tracer": "prestateTracer" }]);
        let pre = call(&node, "debug_traceCallMany", pending)["result"].clone();
        assert_eq!(pre[0][1]["0x420000000000000000000000000000000000001a"], json!({ "balance": format!("{:#x}", 1 + 1_600) }));
        // debug_traceBlock traces the block's RLP as debug_traceBlockByNumber traces the block.
        let raw = call(&node, "debug_getRawBlock", json!(["0x1"]))["result"].clone();
        let by_number = call(&node, "debug_traceBlockByNumber", json!(["0x1", { "tracer": "callTracer" }]))["result"].clone();
        assert_eq!(call(&node, "debug_traceBlock", json!([raw, { "tracer": "callTracer" }]))["result"], by_number);
        // An underfunded transaction fails with base-reth's have (the balance less the L1 fee)
        // and want (gas limit × gas price + value).
        let funds = 1_000_000_000_000_000_000u64;
        let raw: Bytes = serde_json::from_value(raw).unwrap();
        let mut block = <alloy_consensus::Block<BaseTxEnvelope> as alloy_rlp::Decodable>::decode(&mut raw.as_ref()).unwrap();
        let (rich, _) = signed(0, COUNTER.parse().unwrap(), funds, Bytes::new());
        block.body.transactions[2] = <BaseTxEnvelope as alloy_eips::Decodable2718>::decode_2718(&mut rich.as_ref()).unwrap();
        let raw = Bytes::from(alloy_rlp::encode(&block));
        let rejected = error("debug_traceBlock", json!([raw, { "tracer": "callTracer" }]));
        assert_eq!(rejected["code"], json!(-32003));
        let message = rejected["message"].as_str().unwrap();
        let (have, want) = message
            .strip_prefix("insufficient funds for gas * price + value: have ")
            .and_then(|rest| rest.split_once(" want "))
            .unwrap_or_else(|| panic!("{message}"));
        assert_eq!(want, (u128::from(funds) + 100_000 * 10).to_string());
        let have: u64 = have.parse().unwrap();
        assert!(have < funds && have > funds - 10_000, "the L1 fee comes off the balance: {message}");
        // A raw block numbered 3 over block 0: its `BLOCKHASH(1)` is outside block 0's ancestry,
        // and block 1 is still in base-reth's memory, so it reads zero instead of failing.
        let hasher = deposit("0x00000000000000000000000000000000000000c3", 2, 0, Bytes::new());
        block.body.transactions[2] = <BaseTxEnvelope as alloy_eips::Decodable2718>::decode_2718(&mut hasher.as_ref()).unwrap();
        block.header.number = 3;
        let raw = Bytes::from(alloy_rlp::encode(&block));
        let traces = call(&node, "debug_traceBlock", json!([raw, { "tracer": "callTracer" }]));
        assert_eq!(traces["result"][2]["result"]["output"], json!(format!("0x{:064x}", 0)), "{traces}");
        assert_eq!(
            error("debug_traceBlock", json!(["0x01"])),
            json!({ "code": -32603, "message": "failed to decode raw block unexpected string" })
        );
    }
}
