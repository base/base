//! Worker-side EVM inspector that interrupts execution on deadline or stop signal.

use std::{
    cell::RefCell,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use evm2::{
    EvmTypesHost, Inspector, InspectorConfig, OpcodeSet,
    interpreter::{GasTracker, InstrStop, Interpreter, Message, MessageResult, op},
};

use crate::LookaheadLimits;

/// Worker-side EVM inspector that interrupts execution when a transaction deadline or stop signal
/// fires.
///
/// The inspector counts the [`Self::HOOKED_OPCODES`] that execute and reads the monotonic clock
/// every `check_interval_steps` of them (default 64). The call and create entry hooks (covering
/// precompile calls) check the clock too; the return hooks only pass on a stop that already
/// happened. Other instructions run without a hook. A single long opcode or precompile call is not
/// interrupted mid-operation, so there is no fixed upper time bound on overshoot past the deadline.
///
/// When triggered, it halts the running frame with `OutOfGas` and latches interruption. Each
/// enclosing frame is halted as soon as its child returns, before it runs another instruction, so
/// a contract cannot catch the stop. The halted transaction is an ordinary failed result, which
/// the caller discards.
#[derive(Debug, Clone)]
pub struct DeadlineInspector {
    check_interval_steps: u32,
    steps_until_check: u32,
    deadline: Option<Instant>,
    stop_signal: Option<Arc<AtomicBool>>,
    interrupted: bool,
}

impl DeadlineInspector {
    /// The instructions before which the inspector may read the clock.
    ///
    /// - `JUMPDEST`: every jump lands on one, so every loop iteration executes one.
    /// - State accesses, and instructions whose work grows with their operands. A frame without
    ///   loops runs each instruction at most once, and these are the ones that can make that slow.
    ///
    /// Calls and creates are covered by their own hooks, which run whatever the steps.
    pub const HOOKED_OPCODES: OpcodeSet = {
        let opcodes = [
            op::JUMPDEST,
            op::SLOAD,
            op::SSTORE,
            op::BALANCE,
            op::EXTCODESIZE,
            op::EXTCODEHASH,
            op::EXTCODECOPY,
            op::BLOCKHASH,
            op::KECCAK256,
            op::EXP,
            op::CALLDATACOPY,
            op::CODECOPY,
            op::RETURNDATACOPY,
            op::MCOPY,
        ];
        let mut set = OpcodeSet::EMPTY;
        let mut index = 0;
        while index < opcodes.len() {
            set.insert(opcodes[index]);
            index += 1;
        }
        set
    };

    /// Creates an unarmed inspector that checks the clock every `check_interval_steps` steps.
    ///
    /// Zero intervals are clamped to `1`.
    pub const fn new(check_interval_steps: u32) -> Self {
        let interval = if check_interval_steps == 0 { 1 } else { check_interval_steps };
        Self {
            check_interval_steps: interval,
            steps_until_check: interval - 1,
            deadline: None,
            stop_signal: None,
            interrupted: false,
        }
    }

    /// Attaches a cooperative stop flag checked alongside the deadline.
    #[must_use]
    pub fn with_stop_signal(mut self, stop_signal: Arc<AtomicBool>) -> Self {
        self.stop_signal = Some(stop_signal);
        self
    }

    /// Arms the inspector for the next transaction according to `limits`.
    ///
    /// Clears any prior interruption flag and resets the step counter. When `limits.interruptible`
    /// is `false`, no deadline is armed (an attached stop signal remains active).
    pub fn arm(&mut self, limits: LookaheadLimits) {
        self.interrupted = false;
        self.steps_until_check = self.check_interval_steps - 1;
        self.deadline = if limits.interruptible {
            limits.deadline.and_then(|d| Instant::now().checked_add(d))
        } else {
            None
        };
    }

    /// Arms the inspector with an explicit monotonic deadline instant.
    pub const fn arm_at(&mut self, deadline: Instant) {
        self.interrupted = false;
        self.steps_until_check = self.check_interval_steps - 1;
        self.deadline = Some(deadline);
    }

    /// Disarms the deadline and resets the interruption flag and step counter.
    pub const fn disarm(&mut self) {
        self.interrupted = false;
        self.steps_until_check = self.check_interval_steps - 1;
        self.deadline = None;
    }

    /// Returns `true` when either a deadline or a stop signal is configured.
    pub const fn is_armed(&self) -> bool {
        self.deadline.is_some() || self.stop_signal.is_some()
    }

    /// Returns `true` if the inspector interrupted execution since the last arm/disarm.
    pub const fn was_interrupted(&self) -> bool {
        self.interrupted
    }

    /// Returns the configured step interval between clock checks.
    pub const fn check_interval_steps(&self) -> u32 {
        self.check_interval_steps
    }

    fn should_interrupt(&mut self) -> bool {
        if self.interrupted {
            return true;
        }
        if self.stop_signal.as_ref().is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            self.interrupted = true;
            return true;
        }
        if self.deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            self.interrupted = true;
            return true;
        }
        false
    }
}

impl DeadlineInspector {
    /// Returns the result that stands in for a message that is not run because of an interruption.
    pub fn interrupted_result<T: EvmTypesHost>(message: &Message<T>) -> MessageResult<T> {
        MessageResult::<T> {
            stop: InstrStop::OutOfGas,
            gas: GasTracker::new_spent_with_reservoir(message.gas_limit, message.reservoir),
            ..Default::default()
        }
    }

    /// Halts `interp`'s frame if execution was interrupted.
    #[inline]
    pub const fn halt_if_interrupted<T: EvmTypesHost>(&self, interp: &mut Interpreter<'_, '_, T>) {
        if self.interrupted {
            interp.set_stop(InstrStop::OutOfGas);
        }
    }
}

impl<T: EvmTypesHost> Inspector<T> for DeadlineInspector {
    fn inspector_config(&self) -> InspectorConfig {
        InspectorConfig::new().with_steps(Self::HOOKED_OPCODES)
    }

    #[inline]
    fn initialize_interp(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        self.halt_if_interrupted(interp);
    }

    #[inline]
    fn step(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        if self.interrupted {
            interp.set_stop(InstrStop::OutOfGas);
            return;
        }
        if !self.is_armed() {
            return;
        }
        if self.steps_until_check > 0 {
            self.steps_until_check -= 1;
            return;
        }
        self.steps_until_check = self.check_interval_steps - 1;
        if self.should_interrupt() {
            interp.set_stop(InstrStop::OutOfGas);
        }
    }

    #[inline]
    fn call(
        &mut self,
        _interp: &mut Interpreter<'_, '_, T>,
        message: &mut Message<T>,
    ) -> Option<MessageResult<T>> {
        if !self.interrupted && !self.is_armed() {
            return None;
        }
        self.should_interrupt().then(|| Self::interrupted_result::<T>(message))
    }

    #[inline]
    fn call_end(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        _message: &Message<T>,
        _result: &mut MessageResult<T>,
    ) {
        self.halt_if_interrupted(interp);
    }

    #[inline]
    fn create(
        &mut self,
        _interp: &mut Interpreter<'_, '_, T>,
        message: &mut Message<T>,
    ) -> Option<MessageResult<T>> {
        if !self.interrupted && !self.is_armed() {
            return None;
        }
        self.should_interrupt().then(|| Self::interrupted_result::<T>(message))
    }

    #[inline]
    fn create_end(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        _message: &Message<T>,
        _result: &mut MessageResult<T>,
    ) {
        self.halt_if_interrupted(interp);
    }
}

/// A [`DeadlineInspector`] shared between the EVM that runs it and the code that arms it.
///
/// The EVM owns its installed inspector and does not hand it back by type, so the caller keeps a
/// clone to arm it before each transaction and to ask whether it interrupted.
#[derive(Debug, Clone)]
pub struct SharedDeadlineInspector(pub Rc<RefCell<DeadlineInspector>>);

impl SharedDeadlineInspector {
    /// Shares `inspector`.
    pub fn new(inspector: DeadlineInspector) -> Self {
        Self(Rc::new(RefCell::new(inspector)))
    }
}

impl<T: EvmTypesHost> Inspector<T> for SharedDeadlineInspector {
    fn inspector_config(&self) -> InspectorConfig {
        Inspector::<T>::inspector_config(&*self.0.borrow())
    }

    #[inline]
    fn initialize_interp(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        self.0.borrow_mut().initialize_interp(interp);
    }

    #[inline]
    fn step(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        self.0.borrow_mut().step(interp);
    }

    #[inline]
    fn call(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        message: &mut Message<T>,
    ) -> Option<MessageResult<T>> {
        self.0.borrow_mut().call(interp, message)
    }

    #[inline]
    fn call_end(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        message: &Message<T>,
        result: &mut MessageResult<T>,
    ) {
        self.0.borrow_mut().call_end(interp, message, result);
    }

    #[inline]
    fn create(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        message: &mut Message<T>,
    ) -> Option<MessageResult<T>> {
        self.0.borrow_mut().create(interp, message)
    }

    #[inline]
    fn create_end(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        message: &Message<T>,
        result: &mut MessageResult<T>,
    ) {
        self.0.borrow_mut().create_end(interp, message, result);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use alloy_consensus::{Header, Signed, TxLegacy, transaction::Recovered};
    use alloy_primitives::{Address, Bytes, Signature, TxKind, U256};
    use base_common_consensus::BaseTxEnvelope;
    use base_common_evm::{BaseEvmTypes, BaseTxEnvelope as BaseTxEnv};
    use base_execution_chainspec::BaseChainSpecBuilder;
    use base_execution_evm::BaseEvmConfig;
    use evm2::{
        Evm,
        bytecode::Bytecode,
        evm::{AccountInfo, InMemoryDB},
    };
    use reth_evm::{ConfigureEvm, FromRecoveredTx};

    use super::*;

    const CALLER: Address = Address::repeat_byte(0x11);
    const TARGET: Address = Address::repeat_byte(0x22);
    const INNER: Address = Address::repeat_byte(0x33);
    const GAS_LIMIT: u64 = 10_000_000;

    // JUMPDEST, PUSH1 0x00, JUMP
    const INFINITE_LOOP: [u8; 4] = [0x5b, 0x60, 0x00, 0x56];

    // PUSH1 0x01, PUSH1 0x00, SSTORE, STOP
    const STORE_ONCE: [u8; 6] = [0x60, 0x01, 0x60, 0x00, 0x55, 0x00];

    /// `SSTORE(1, 1)`, `CALL(INNER)` with `child_gas`, then `SSTORE(0, 1)` whatever it returned.
    fn catching_caller(child_gas: u16) -> Vec<u8> {
        let mut code = vec![0x60, 0x01, 0x60, 0x01, 0x55];
        code.extend_from_slice(&[0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x60, 0x00]);
        code.push(0x73);
        code.extend_from_slice(INNER.as_slice());
        code.push(0x61);
        code.extend_from_slice(&child_gas.to_be_bytes());
        code.extend_from_slice(&[0xf1, 0x50, 0x60, 0x01, 0x60, 0x00, 0x55, 0x00]);
        code
    }

    /// `CREATE` with [`INFINITE_LOOP`] as initcode, then `SSTORE(0, 1)` whatever it returned.
    fn catching_creator() -> Vec<u8> {
        let mut code = vec![0x63];
        code.extend_from_slice(&INFINITE_LOOP);
        code.extend_from_slice(&[0x60, 0x00, 0x52, 0x60, 0x04, 0x60, 0x1c, 0x60, 0x00, 0xf0]);
        code.extend_from_slice(&[0x50, 0x60, 0x01, 0x60, 0x00, 0x55, 0x00]);
        code
    }

    fn evm(contracts: &[(Address, &[u8])]) -> Evm<'static, BaseEvmTypes> {
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            &CALLER,
            AccountInfo::default().with_balance(U256::from(1_000_000_000_000_000_000u128)),
        );
        for (address, code) in contracts {
            db.insert_account_info(
                address,
                AccountInfo::default()
                    .with_nonce(1)
                    .with_code(Bytecode::new_raw(Bytes::copy_from_slice(code))),
            );
        }
        let evm_config =
            BaseEvmConfig::base(Arc::new(BaseChainSpecBuilder::base_mainnet().build()));
        let header = Header { number: 1, gas_limit: 30_000_000, ..Default::default() };
        let evm_env = evm_config.evm_env(&header).expect("evm env");
        evm_config.evm_with_env(db, evm_env)
    }

    fn tx() -> Recovered<BaseTxEnv> {
        let tx = TxLegacy { gas_limit: GAS_LIMIT, to: TxKind::Call(TARGET), ..Default::default() };
        let tx = BaseTxEnvelope::Legacy(Signed::new_unchecked(
            tx,
            Signature::test_signature(),
            Default::default(),
        ));
        let tx = Recovered::new_unchecked(tx, CALLER);
        Recovered::new_unchecked(BaseTxEnv::from_recovered_tx(tx), CALLER)
    }

    /// Where a [`TriggerInspector`] makes the interruption due.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Trigger {
        /// Once the first frame has started.
        FirstFrame,
        /// At the first hooked instruction of a child frame.
        ChildStep,
        /// Never.
        Never,
    }

    /// Makes `inner` due partway through execution, then forwards every hook to it.
    #[derive(Debug)]
    pub struct TriggerInspector {
        inner: DeadlineInspector,
        trigger: Trigger,
        stop: Arc<AtomicBool>,
        steps: u32,
    }

    impl TriggerInspector {
        fn new(interval: u32, trigger: Trigger) -> Self {
            let stop = Arc::new(AtomicBool::new(false));
            let mut inner = DeadlineInspector::new(interval).with_stop_signal(Arc::clone(&stop));
            inner.arm_at(Instant::now() + Duration::from_secs(600));
            Self { inner, trigger, stop, steps: 0 }
        }
    }

    impl<T: EvmTypesHost> Inspector<T> for TriggerInspector {
        fn inspector_config(&self) -> InspectorConfig {
            Inspector::<T>::inspector_config(&self.inner)
        }

        fn initialize_interp(&mut self, interp: &mut Interpreter<'_, '_, T>) {
            self.inner.initialize_interp(interp);
            if self.trigger == Trigger::FirstFrame {
                self.stop.store(true, Ordering::Relaxed);
            }
        }

        fn step(&mut self, interp: &mut Interpreter<'_, '_, T>) {
            self.steps += 1;
            if self.trigger == Trigger::ChildStep && interp.message().depth > 0 {
                self.stop.store(true, Ordering::Relaxed);
            }
            self.inner.step(interp);
        }

        fn call(
            &mut self,
            interp: &mut Interpreter<'_, '_, T>,
            message: &mut Message<T>,
        ) -> Option<MessageResult<T>> {
            self.inner.call(interp, message)
        }

        fn call_end(
            &mut self,
            interp: &mut Interpreter<'_, '_, T>,
            message: &Message<T>,
            result: &mut MessageResult<T>,
        ) {
            self.inner.call_end(interp, message, result);
        }

        fn create(
            &mut self,
            interp: &mut Interpreter<'_, '_, T>,
            message: &mut Message<T>,
        ) -> Option<MessageResult<T>> {
            self.inner.create(interp, message)
        }

        fn create_end(
            &mut self,
            interp: &mut Interpreter<'_, '_, T>,
            message: &Message<T>,
            result: &mut MessageResult<T>,
        ) {
            self.inner.create_end(interp, message, result);
        }
    }

    /// Runs one transaction and returns whether it succeeded and the gas it used.
    fn run(contracts: &[(Address, &[u8])], inspector: &mut TriggerInspector) -> (bool, u64) {
        let mut evm = evm(contracts);
        let result = evm.transact_with_inspector(&tx(), inspector).expect("executes").discard();
        (result.status, result.tx_gas_used())
    }

    #[test]
    fn halts_execution_past_its_deadline() {
        // Ends on its own well within the gas limit, so only the deadline can fail it.
        let mut code = [op::JUMPDEST].repeat(200);
        code.push(op::STOP);

        let mut inspector = DeadlineInspector::new(64);
        inspector.arm_at(Instant::now());
        let mut evm = evm(&[(TARGET, &code)]);
        let result =
            evm.transact_with_inspector(&tx(), &mut inspector).expect("executes").discard();

        assert!(inspector.was_interrupted());
        assert!(!result.status);
        assert_eq!(result.tx_gas_used(), GAS_LIMIT);
    }

    #[test]
    fn halts_a_loop_when_the_stop_signal_flips_mid_execution() {
        let mut inspector = TriggerInspector::new(16, Trigger::FirstFrame);
        let (success, _) = run(&[(TARGET, &INFINITE_LOOP)], &mut inspector);

        assert!(!success);
        assert!(inspector.inner.was_interrupted());
        assert_eq!(inspector.steps, 16, "the clock is read once per interval of hooked steps");
    }

    #[test]
    fn halts_straight_line_storage_reads() {
        // 100 times PUSH1 0x00, SLOAD, POP, then SSTORE(0, 1).
        let mut code = [0x60, 0x00, 0x54, 0x50].repeat(100);
        code.extend_from_slice(&STORE_ONCE);

        let (success, _) =
            run(&[(TARGET, &code)], &mut TriggerInspector::new(1, Trigger::FirstFrame));

        assert!(!success);
    }

    #[test]
    fn a_contract_cannot_catch_a_stop_inside_a_nested_call() {
        let caller = catching_caller(50_000);
        let contracts: [(Address, &[u8]); 2] = [(TARGET, &caller), (INNER, &INFINITE_LOOP)];

        // Uninterrupted, the child runs out of its own gas and the parent carries on.
        let (success, _) = run(&contracts, &mut TriggerInspector::new(1, Trigger::Never));
        assert!(success);

        let mut inspector = TriggerInspector::new(1, Trigger::ChildStep);
        let (success, gas_used) = run(&contracts, &mut inspector);
        assert!(inspector.inner.was_interrupted());
        assert!(!success);
        assert_eq!(gas_used, GAS_LIMIT, "the parent is halted, not resumed");
    }

    #[test]
    fn a_contract_cannot_catch_a_stop_inside_a_nested_create() {
        let creator = catching_creator();
        let contracts: [(Address, &[u8]); 1] = [(TARGET, &creator)];

        let (success, _) = run(&contracts, &mut TriggerInspector::new(1, Trigger::Never));
        assert!(success);

        let mut inspector = TriggerInspector::new(1, Trigger::ChildStep);
        let (success, gas_used) = run(&contracts, &mut inspector);
        assert!(inspector.inner.was_interrupted());
        assert!(!success);
        assert_eq!(gas_used, GAS_LIMIT);
    }

    #[test]
    fn a_stopped_transaction_leaves_the_evm_clean() {
        let caller = catching_caller(50_000);
        let contracts: [(Address, &[u8]); 2] = [(TARGET, &caller), (INNER, &INFINITE_LOOP)];
        let fresh = evm(&contracts).transact(&tx()).expect("executes").discard();

        let mut evm = evm(&contracts);
        let mut inspector = TriggerInspector::new(1, Trigger::ChildStep);
        let stopped =
            evm.transact_with_inspector(&tx(), &mut inspector).expect("executes").discard();
        assert!(!stopped.status);

        // The same nonce, cold accounts and empty slots as if the stopped run never happened.
        let next = evm.transact(&tx()).expect("executes").discard();
        assert_eq!((next.status, next.tx_gas_used()), (fresh.status, fresh.tx_gas_used()));
    }

    #[test]
    fn does_not_halt_when_unarmed() {
        let mut inspector = DeadlineInspector::new(1);
        let mut evm = evm(&[(TARGET, &STORE_ONCE)]);
        let result =
            evm.transact_with_inspector(&tx(), &mut inspector).expect("executes").discard();

        assert!(!inspector.was_interrupted());
        assert!(result.status);
    }

    #[test]
    fn a_shared_inspector_is_armed_from_outside_the_evm() {
        let shared = SharedDeadlineInspector::new(DeadlineInspector::new(64));
        let mut evm = evm(&[(TARGET, &INFINITE_LOOP)]);
        evm.set_inspector(shared.clone());
        shared.0.borrow_mut().arm_at(Instant::now());

        let result = evm.transact(&tx()).expect("executes").discard();

        assert!(shared.0.borrow().was_interrupted());
        assert!(!result.status);
    }

    #[test]
    fn steps_only_the_hooked_opcodes() {
        let expected = InspectorConfig::new().with_steps(DeadlineInspector::HOOKED_OPCODES);
        let inspector = DeadlineInspector::new(64);
        assert_eq!(Inspector::<BaseEvmTypes>::inspector_config(&inspector), expected);
        let shared = SharedDeadlineInspector::new(inspector);
        assert_eq!(Inspector::<BaseEvmTypes>::inspector_config(&shared), expected);
        assert!(DeadlineInspector::HOOKED_OPCODES.contains(op::JUMPDEST));
        assert!(!DeadlineInspector::HOOKED_OPCODES.contains(op::ADD));
    }

    #[test]
    fn stops_on_stop_signal() {
        let stop = Arc::new(AtomicBool::new(true));
        let mut inspector = DeadlineInspector::new(64).with_stop_signal(stop);
        inspector.arm(LookaheadLimits::with_deadline(Duration::from_secs(60), true));
        let mut evm = evm(&[(TARGET, &INFINITE_LOOP)]);
        let result =
            evm.transact_with_inspector(&tx(), &mut inspector).expect("executes").discard();

        assert!(inspector.was_interrupted());
        assert!(!result.status);
    }

    #[test]
    fn non_interruptible_limits_leave_deadline_unarmed() {
        let mut inspector = DeadlineInspector::new(64);
        inspector.arm(LookaheadLimits::with_deadline(Duration::ZERO, false));
        assert!(!inspector.is_armed());
        assert!(!inspector.was_interrupted());
    }
}
