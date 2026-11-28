//! An inspector the RPC keeps a handle to while an EVM borrowing the node's state runs it.
//!
//! evm2 hands an installed inspector back by type only for `'static` EVMs, and RPC EVMs borrow a
//! short-lived `NodeState`, so the inspector lives behind a shared cell instead.

use std::{cell::RefCell, rc::Rc};

use alloy_primitives::{Address, Log, U256};
use evm2::{
    EvmFeatures, EvmTypesHost,
    Inspector,
    interpreter::{InstrStop, Interpreter, Message, MessageResult, op},
};

/// An inspector shared between an EVM and the RPC method that reads its result.
#[derive(Debug, Default)]
pub(super) struct Shared<I>(pub(super) Rc<RefCell<I>>);

impl<I> Shared<I> {
    /// Wraps `inspector`.
    pub(super) fn new(inspector: I) -> Self {
        Self(Rc::new(RefCell::new(inspector)))
    }

    /// Another handle to the same inspector, to install on an EVM.
    pub(super) fn handle(&self) -> Self {
        Self(Rc::clone(&self.0))
    }

    /// The inspector, once every other handle (the EVM's) is gone.
    pub(super) fn into_inner(self) -> I {
        match Rc::try_unwrap(self.0) {
            Ok(cell) => cell.into_inner(),
            Err(_) => panic!("the EVM still holds the inspector"),
        }
    }
}

impl<T: EvmTypesHost, I: Inspector<T>> Inspector<T> for Shared<I> {
    fn initialize_interp(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        self.0.borrow_mut().initialize_interp(interp);
    }

    fn step(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        self.0.borrow_mut().step(interp);
    }

    fn step_end(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        self.0.borrow_mut().step_end(interp);
    }

    fn log(&mut self, log: &Log, host: &mut T::Host<'_>) {
        self.0.borrow_mut().log(log, host);
    }

    fn call(&mut self, interp: &mut Interpreter<'_, '_, T>, message: &mut Message<T>) -> Option<MessageResult<T>> {
        self.0.borrow_mut().call(interp, message)
    }

    fn call_end(&mut self, interp: &mut Interpreter<'_, '_, T>, message: &Message<T>, result: &mut MessageResult<T>) {
        self.0.borrow_mut().call_end(interp, message, result);
    }

    fn create(&mut self, interp: &mut Interpreter<'_, '_, T>, message: &mut Message<T>) -> Option<MessageResult<T>> {
        self.0.borrow_mut().create(interp, message)
    }

    fn create_end(&mut self, interp: &mut Interpreter<'_, '_, T>, message: &Message<T>, result: &mut MessageResult<T>) {
        self.0.borrow_mut().create_end(interp, message, result);
    }

    fn selfdestruct(&mut self, contract: &Address, target: &Address, value: &U256, host: &mut T::Host<'_>) {
        self.0.borrow_mut().selfdestruct(contract, target, value, host);
    }
}

/// The opcode and remaining gas of the last instruction stepped, and the halt revm reports for it
/// when that differs from evm2's by more than the opcode.
#[derive(Debug, Default)]
pub(super) struct LastStep {
    pub(super) step: Option<(u8, u64)>,
    pub(super) revm_halt: Option<InstrStop>,
}

impl LastStep {
    /// revm's halt for `CREATE2` on a three-item stack, where evm2 pops the salt first and halts
    /// with `StackUnderflow`. revm pops value, offset and length, checks the length, charges the
    /// initcode gas and expands memory, and only then pops the salt.
    pub(super) fn revm_create2_halt<T: EvmTypesHost>(interp: &Interpreter<'_, '_, T>) -> InstrStop {
        let stack = interp.stack();
        let (Some(offset), Some(len)) = (stack.peek(1), stack.peek(2)) else {
            return InstrStop::StackUnderflow;
        };
        let Ok(len) = usize::try_from(len) else { return InstrStop::InvalidOperandOOG };
        if len == 0 {
            return InstrStop::StackUnderflow;
        }
        let version = interp.version();
        let mut remaining = interp.gas().remaining();
        if version.features.contains(EvmFeatures::EIP3860) {
            if len > version.max_initcode_size {
                return InstrStop::CreateInitCodeSizeLimit;
            }
            let cost = version.gas_params.initcode_cost(len);
            if remaining < cost {
                return InstrStop::OutOfGas;
            }
            remaining -= cost;
        }
        let Ok(offset) = usize::try_from(offset) else { return InstrStop::InvalidOperandOOG };
        let words = offset.saturating_add(len).div_ceil(32);
        let current = interp.memory().len() / 32;
        if words > current {
            if interp.memory().limit_reached(words) {
                return InstrStop::MemoryLimitOOG;
            }
            let cost = version.gas_params.memory_cost(words) - version.gas_params.memory_cost(current);
            if remaining < cost {
                return InstrStop::MemoryOOG;
            }
        }
        InstrStop::StackUnderflow
    }
}

impl<T: EvmTypesHost> Inspector<T> for LastStep {
    fn step(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        let opcode = interp.opcode();
        self.step = Some((opcode, interp.gas().remaining()));
        self.revm_halt = (opcode == op::CREATE2 && interp.stack().len() == 3).then(|| Self::revm_create2_halt(interp));
    }
}
