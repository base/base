//! Custom EVM inspector for metering per-contract opcode and precompile gas usage.

use std::sync::Arc;

use alloy_primitives::{Address, map::HashMap};
use evm2::{
    EvmTypesHost, Inspector, InspectorConfig,
    interpreter::{Interpreter, Message, MessageResult, opcode::OpCode},
};

use crate::meter::MeteredOpcodes;

/// Accumulated gas data for a single opcode executed by one contract.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct OpcodeGasUsage {
    /// Number of times this opcode was executed.
    pub(crate) count: u64,
    /// Total gas consumed across all executions.
    pub(crate) gas_used: u64,
}

/// Accumulated gas data for a single precompile address.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct PrecompileGasUsage {
    /// Number of calls to this precompile.
    pub(crate) count: u64,
    /// Total gas consumed across all calls.
    pub(crate) gas_used: u64,
}

/// Pending opcode frame used to attribute gas after `step_end`.
#[derive(Debug, Clone, Copy)]
struct OpcodeFrame {
    contract_address: Address,
    opcode: OpCode,
    gas_remaining: u64,
    depth: u16,
    child_gas: u64,
}

/// EVM inspector that tracks per-contract opcode gas usage and precompile call costs.
///
/// Opcode gas is keyed by the current EVM target address (`interp.message().destination`), which
/// is also the address used by storage opcodes. This keeps storage-related opcode costs separated
/// by the contract whose storage context is being executed.
///
/// When no opcodes are configured, `step`/`step_end` are no-ops to avoid per-opcode overhead when
/// only precompile tracking is needed.
#[derive(Debug)]
pub(crate) struct MeteringInspector {
    opcode_gas: HashMap<(Address, OpCode), OpcodeGasUsage>,
    precompile_gas: HashMap<Address, PrecompileGasUsage>,
    metered_opcodes: Arc<MeteredOpcodes>,
    opcode_frames: Vec<OpcodeFrame>,
}

impl MeteringInspector {
    /// Creates a new inspector that tracks the configured precompiles and opcodes.
    pub(crate) fn new(metered_opcodes: Arc<MeteredOpcodes>) -> Self {
        Self {
            opcode_gas: HashMap::default(),
            precompile_gas: HashMap::default(),
            metered_opcodes,
            opcode_frames: Vec::new(),
        }
    }

    /// Extracts the accumulated opcode gas data and resets the map.
    ///
    /// Call this after each transaction to get per-transaction opcode data.
    pub(crate) fn take_opcode_gas(&mut self) -> HashMap<(Address, OpCode), OpcodeGasUsage> {
        self.opcode_frames.clear();
        std::mem::take(&mut self.opcode_gas)
    }

    /// Extracts the accumulated precompile gas data and resets the map.
    ///
    /// Call this after each transaction to get per-transaction precompile data.
    pub(crate) fn take_precompile_gas(&mut self) -> HashMap<Address, PrecompileGasUsage> {
        std::mem::take(&mut self.precompile_gas)
    }

    // EVM2 returns child gas before the parent step ends. Exclude only the direct
    // child's spend; it already includes any deeper calls and creations.
    fn record_child_gas(&mut self, depth: u16, spent: u64) {
        if let Some(frame) = self.opcode_frames.last_mut()
            && depth.checked_sub(1) == Some(frame.depth)
        {
            frame.child_gas = spent;
        }
    }
}

impl<T: EvmTypesHost> Inspector<T> for MeteringInspector {
    fn inspector_config(&self) -> InspectorConfig {
        InspectorConfig::new()
            .with_steps(self.metered_opcodes.opcodes.iter().map(|op| op.get()).collect())
    }

    fn step(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        let Some(opcode) = OpCode::new(interp.opcode()) else { return };
        if self.metered_opcodes.opcodes.contains(&opcode) {
            self.opcode_frames.push(OpcodeFrame {
                depth: interp.message().depth,
                child_gas: 0,
                contract_address: interp.message().destination,
                opcode,
                gas_remaining: interp.gas().remaining(),
            });
        }
    }

    fn step_end(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        if self.opcode_frames.last().is_some_and(|frame| frame.depth == interp.message().depth)
            && let Some(frame) = self.opcode_frames.pop()
        {
            let cost = frame
                .gas_remaining
                .saturating_sub(interp.gas().remaining())
                .saturating_sub(frame.child_gas);
            let entry = self.opcode_gas.entry((frame.contract_address, frame.opcode)).or_default();
            entry.count = entry.count.saturating_add(1);
            entry.gas_used = entry.gas_used.saturating_add(cost);
        }
    }

    fn call_end(
        &mut self,
        _interp: &mut Interpreter<'_, '_, T>,
        message: &Message<T>,
        result: &mut MessageResult<T>,
    ) {
        self.record_child_gas(message.depth, result.gas.spent());
        let target = message.call_target;
        if self.metered_opcodes.meters_precompile(target) {
            let entry = self.precompile_gas.entry(target).or_default();
            entry.count = entry.count.saturating_add(1);
            entry.gas_used = entry.gas_used.saturating_add(result.gas.spent());
        }
    }

    fn create_end(
        &mut self,
        _interp: &mut Interpreter<'_, '_, T>,
        message: &Message<T>,
        result: &mut MessageResult<T>,
    ) {
        self.record_child_gas(message.depth, result.gas.spent());
    }
}
