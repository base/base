//! Worker-side EVM inspector that interrupts execution on deadline or stop signal.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use revm::{
    Inspector,
    interpreter::{
        CallInputs, CallOutcome, CreateInputs, CreateOutcome, Interpreter, InterpreterTypes,
        interpreter_types::LoopControl,
    },
};

use crate::LookaheadLimits;

/// Worker-side EVM inspector that interrupts execution when a transaction deadline or stop signal
/// fires.
///
/// The inspector counts interpreter steps and reads the monotonic clock every
/// `check_interval_steps` steps (default 64), as well as at every call and create boundary
/// (covering precompile calls). A single long opcode or precompile call is not interrupted
/// mid-operation, so there is no fixed upper time bound on overshoot past the deadline.
/// When triggered, it halts the interpreter with `OutOfGas` (rather than `FatalExternalError`,
/// which panics in `revm-handler`) and latches interruption so outer frames unwind immediately
/// instead of catching the halt.
#[derive(Debug)]
pub struct DeadlineInspector {
    check_interval_steps: u32,
    steps_until_check: u32,
    deadline: Option<Instant>,
    stop_signal: Option<Arc<AtomicBool>>,
    interrupted: bool,
    interrupted_flag: Arc<AtomicBool>,
}

impl DeadlineInspector {
    /// Creates an unarmed inspector that checks the clock every `check_interval_steps` steps.
    ///
    /// Zero intervals are clamped to `1`.
    pub fn new(check_interval_steps: u32) -> Self {
        let interval = if check_interval_steps == 0 { 1 } else { check_interval_steps };
        Self {
            check_interval_steps: interval,
            steps_until_check: interval - 1,
            deadline: None,
            stop_signal: None,
            interrupted: false,
            interrupted_flag: Arc::new(AtomicBool::new(false)),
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
        self.interrupted_flag.store(false, Ordering::Relaxed);
        self.steps_until_check = self.check_interval_steps - 1;
        self.deadline = if limits.interruptible {
            limits.deadline.and_then(|d| Instant::now().checked_add(d))
        } else {
            None
        };
    }

    /// Arms the inspector with an explicit monotonic deadline instant.
    pub fn arm_at(&mut self, deadline: Instant) {
        self.interrupted = false;
        self.interrupted_flag.store(false, Ordering::Relaxed);
        self.steps_until_check = self.check_interval_steps - 1;
        self.deadline = Some(deadline);
    }

    /// Disarms the deadline and resets the interruption flag and step counter.
    pub fn disarm(&mut self) {
        self.interrupted = false;
        self.interrupted_flag.store(false, Ordering::Relaxed);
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

    /// Returns a shared handle that becomes `true` when the inspector interrupts execution.
    pub fn interrupted_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.interrupted_flag)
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
            self.interrupted_flag.store(true, Ordering::Relaxed);
            return true;
        }
        if self.deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            self.interrupted = true;
            self.interrupted_flag.store(true, Ordering::Relaxed);
            return true;
        }
        false
    }
}

impl<CTX, INTR: InterpreterTypes> Inspector<CTX, INTR> for DeadlineInspector {
    #[inline]
    fn initialize_interp(&mut self, interp: &mut Interpreter<INTR>, _context: &mut CTX) {
        if self.interrupted && interp.bytecode.action().is_none() {
            interp.halt_oog();
        }
    }

    #[inline]
    fn step(&mut self, interp: &mut Interpreter<INTR>, _context: &mut CTX) {
        if self.interrupted && interp.bytecode.action().is_none() {
            interp.halt_oog();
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
        if self.should_interrupt() && interp.bytecode.action().is_none() {
            interp.halt_oog();
        }
    }

    #[inline]
    fn call(&mut self, _context: &mut CTX, inputs: &mut CallInputs) -> Option<CallOutcome> {
        if !self.interrupted && !self.is_armed() {
            return None;
        }
        if self.should_interrupt() {
            return Some(CallOutcome::new_oog(
                inputs.gas_limit,
                inputs.return_memory_offset.clone(),
                inputs.reservoir,
            ));
        }
        None
    }

    #[inline]
    fn create(&mut self, _context: &mut CTX, inputs: &mut CreateInputs) -> Option<CreateOutcome> {
        if !self.interrupted && !self.is_armed() {
            return None;
        }
        if self.should_interrupt() {
            return Some(CreateOutcome::new_oog(inputs.gas_limit(), inputs.reservoir()));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use revm::{
        Context, InspectEvm, MainBuilder, MainContext,
        bytecode::Bytecode,
        context::TxEnv,
        database::InMemoryDB,
        interpreter::{
            CallInputs, CallOutcome, CreateInputs, CreateOutcome, InputsImpl, InstructionResult,
            SharedMemory, interpreter::ExtBytecode, interpreter_types::LoopControl,
        },
        primitives::{Address, Bytes, TxKind, U256, address, hardfork::SpecId},
        state::AccountInfo,
    };

    use super::*;

    const CALLER: Address = address!("0000000000000000000000000000000000001000");
    const TARGET: Address = address!("0000000000000000000000000000000000002000");
    const INNER: Address = address!("0000000000000000000000000000000000003000");

    // JUMPDEST, PUSH1 0x00, JUMP
    const INFINITE_LOOP: [u8; 4] = [0x5b, 0x60, 0x00, 0x56];

    // PUSH1 0x01, PUSH1 0x02, ADD, POP, STOP
    const SHORT_PROGRAM: [u8; 6] = [0x60, 0x01, 0x60, 0x02, 0x01, 0x50];

    fn setup_db(contracts: &[(Address, &[u8])]) -> InMemoryDB {
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            CALLER,
            AccountInfo { balance: U256::from(1_000_000_000u64), ..Default::default() },
        );
        for (addr, code) in contracts {
            let bytecode = Bytecode::new_raw(Bytes::copy_from_slice(code));
            db.insert_account_info(
                *addr,
                AccountInfo {
                    code_hash: bytecode.hash_slow(),
                    code: Some(bytecode),
                    ..Default::default()
                },
            );
        }
        db
    }

    struct StopOnTargetInspector {
        inner: DeadlineInspector,
        stop: Arc<AtomicBool>,
        stop_on_call_target: Option<Address>,
        stop_on_create: bool,
    }

    impl<CTX, INTR: InterpreterTypes> Inspector<CTX, INTR> for StopOnTargetInspector {
        fn initialize_interp(&mut self, interp: &mut Interpreter<INTR>, context: &mut CTX) {
            self.inner.initialize_interp(interp, context);
        }

        fn step(&mut self, interp: &mut Interpreter<INTR>, context: &mut CTX) {
            self.inner.step(interp, context);
        }

        fn call(&mut self, context: &mut CTX, inputs: &mut CallInputs) -> Option<CallOutcome> {
            if self.stop_on_call_target == Some(inputs.bytecode_address) {
                self.stop.store(true, Ordering::Relaxed);
            }
            Inspector::<CTX, INTR>::call(&mut self.inner, context, inputs)
        }

        fn create(
            &mut self,
            context: &mut CTX,
            inputs: &mut CreateInputs,
        ) -> Option<CreateOutcome> {
            if self.stop_on_create {
                self.stop.store(true, Ordering::Relaxed);
            }
            Inspector::<CTX, INTR>::create(&mut self.inner, context, inputs)
        }
    }

    fn tx_env(gas_limit: u64) -> TxEnv {
        TxEnv::builder()
            .caller(CALLER)
            .kind(TxKind::Call(TARGET))
            .gas_limit(gas_limit)
            .build()
            .expect("valid tx env")
    }

    #[test]
    fn halts_long_running_program_past_deadline() {
        let db = setup_db(&[(TARGET, &INFINITE_LOOP)]);
        let mut inspector = DeadlineInspector::new(64);
        inspector.arm_at(Instant::now() - Duration::from_millis(1));

        let mut evm = Context::mainnet().with_db(db).build_mainnet_with_inspector(&mut inspector);
        let result = evm.inspect_one_tx(tx_env(10_000_000)).expect("evm executes");

        assert!(inspector.was_interrupted());
        assert!(!result.is_success());
    }

    struct MidExecutionTriggerInspector {
        inner: DeadlineInspector,
        trigger_at_step: u32,
        steps_seen: u32,
        expire_deadline: bool,
        stop: Option<Arc<AtomicBool>>,
        triggered: bool,
    }

    impl<CTX, INTR: InterpreterTypes> Inspector<CTX, INTR> for MidExecutionTriggerInspector {
        fn initialize_interp(&mut self, interp: &mut Interpreter<INTR>, context: &mut CTX) {
            self.inner.initialize_interp(interp, context);
        }

        fn step(&mut self, interp: &mut Interpreter<INTR>, context: &mut CTX) {
            self.steps_seen = self.steps_seen.saturating_add(1);
            if !self.triggered && self.steps_seen == self.trigger_at_step {
                self.triggered = true;
                if self.expire_deadline {
                    self.inner.arm_at(Instant::now() - Duration::from_millis(1));
                }
                if let Some(stop) = &self.stop {
                    stop.store(true, Ordering::Relaxed);
                }
            }
            self.inner.step(interp, context);
        }

        fn call(&mut self, context: &mut CTX, inputs: &mut CallInputs) -> Option<CallOutcome> {
            Inspector::<CTX, INTR>::call(&mut self.inner, context, inputs)
        }

        fn create(
            &mut self,
            context: &mut CTX,
            inputs: &mut CreateInputs,
        ) -> Option<CreateOutcome> {
            Inspector::<CTX, INTR>::create(&mut self.inner, context, inputs)
        }
    }

    #[test]
    fn halts_single_frame_loop_when_deadline_expires_mid_execution() {
        let db = setup_db(&[(TARGET, &INFINITE_LOOP)]);
        let mut inner = DeadlineInspector::new(16);
        // Start with an unexpired deadline so entry call() does not interrupt.
        inner.arm_at(Instant::now() + Duration::from_secs(60));
        let mut inspector = MidExecutionTriggerInspector {
            inner,
            trigger_at_step: 100,
            steps_seen: 0,
            expire_deadline: true,
            stop: None,
            triggered: false,
        };

        let mut evm = Context::mainnet().with_db(db).build_mainnet_with_inspector(&mut inspector);
        let result = evm.inspect_one_tx(tx_env(10_000_000)).expect("evm executes");

        assert!(inspector.triggered);
        assert!(inspector.steps_seen >= 100);
        assert!(inspector.inner.was_interrupted());
        assert!(!result.is_success());
    }

    #[test]
    fn halts_single_frame_loop_when_stop_signal_flips_mid_execution() {
        let db = setup_db(&[(TARGET, &INFINITE_LOOP)]);
        let stop = Arc::new(AtomicBool::new(false));
        let mut inner = DeadlineInspector::new(16).with_stop_signal(Arc::clone(&stop));
        inner.arm_at(Instant::now() + Duration::from_secs(60));
        let mut inspector = MidExecutionTriggerInspector {
            inner,
            trigger_at_step: 100,
            steps_seen: 0,
            expire_deadline: false,
            stop: Some(stop),
            triggered: false,
        };

        let mut evm = Context::mainnet().with_db(db).build_mainnet_with_inspector(&mut inspector);
        let result = evm.inspect_one_tx(tx_env(10_000_000)).expect("evm executes");

        assert!(inspector.triggered);
        assert!(inspector.steps_seen >= 100);
        assert!(inspector.inner.was_interrupted());
        assert!(!result.is_success());
    }

    #[test]
    fn does_not_halt_when_unarmed() {
        let db = setup_db(&[(TARGET, &SHORT_PROGRAM)]);
        let mut inspector = DeadlineInspector::new(1);

        let mut evm = Context::mainnet().with_db(db).build_mainnet_with_inspector(&mut inspector);
        let result = evm.inspect_one_tx(tx_env(100_000)).expect("evm executes");

        assert!(!inspector.was_interrupted());
        assert!(result.is_success());
    }

    #[test]
    fn short_program_completes_within_check_interval_even_after_deadline() {
        let mut inspector = DeadlineInspector::new(64);
        inspector.arm_at(Instant::now());

        let bytecode = ExtBytecode::new(Bytecode::new_raw(Bytes::copy_from_slice(&SHORT_PROGRAM)));
        let mut interp = Interpreter::new(
            SharedMemory::new(),
            bytecode,
            InputsImpl::default(),
            false,
            SpecId::OSAKA,
            100_000,
        );
        let mut ctx = ();

        for _ in 0..63 {
            <DeadlineInspector as Inspector<()>>::step(&mut inspector, &mut interp, &mut ctx);
            assert!(!inspector.was_interrupted());
            assert!(interp.bytecode.action().is_none());
        }

        // The 64th step checks the already-expired deadline and halts the interpreter.
        <DeadlineInspector as Inspector<()>>::step(&mut inspector, &mut interp, &mut ctx);
        assert!(inspector.was_interrupted());
        assert!(matches!(
            interp.bytecode.action().as_ref(),
            Some(revm::interpreter::InterpreterAction::Return(res))
                if res.result == InstructionResult::OutOfGas
        ));
    }

    #[test]
    fn stops_on_stop_signal() {
        let db = setup_db(&[(TARGET, &INFINITE_LOOP)]);
        let stop = Arc::new(AtomicBool::new(true));
        let mut inspector = DeadlineInspector::new(64).with_stop_signal(stop);
        inspector.arm(LookaheadLimits::with_deadline(Duration::from_secs(60), true));

        let mut evm = Context::mainnet().with_db(db).build_mainnet_with_inspector(&mut inspector);
        let result = evm.inspect_one_tx(tx_env(10_000_000)).expect("evm executes");

        assert!(inspector.was_interrupted());
        assert!(!result.is_success());
    }

    #[test]
    fn non_interruptible_limits_leave_deadline_unarmed() {
        let mut inspector = DeadlineInspector::new(64);
        inspector.arm(LookaheadLimits::with_deadline(Duration::ZERO, false));
        assert!(!inspector.is_armed());
        assert!(!inspector.was_interrupted());
    }

    #[test]
    fn interrupts_nested_call_and_prevents_outer_continuation() {
        // CALL(gas=GAS, addr=INNER, val=0, 0, 0, 0, 0); POP; SSTORE(0, 1); STOP
        let outer_code: [u8; 22] = [
            0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x61, 0x30, 0x00, 0x5a,
            0xf1, 0x50, 0x60, 0x01, 0x60, 0x00, 0x55, 0x00,
        ];
        let db = setup_db(&[(TARGET, &outer_code), (INNER, &INFINITE_LOOP)]);
        let stop = Arc::new(AtomicBool::new(false));
        let mut inner = DeadlineInspector::new(64).with_stop_signal(Arc::clone(&stop));
        inner.arm(LookaheadLimits::with_deadline(Duration::from_secs(60), true));
        let mut wrapper = StopOnTargetInspector {
            inner,
            stop,
            stop_on_call_target: Some(INNER),
            stop_on_create: false,
        };

        let mut evm = Context::mainnet().with_db(db).build_mainnet_with_inspector(&mut wrapper);
        let exec = evm.inspect_tx(tx_env(10_000_000)).expect("evm executes");

        assert!(wrapper.inner.was_interrupted());
        assert!(!exec.result.is_success());
        let outer_slot = exec
            .state
            .get(&TARGET)
            .and_then(|acct| acct.storage.get(&U256::ZERO))
            .map(|slot| slot.present_value)
            .unwrap_or(U256::ZERO);
        assert_eq!(outer_slot, U256::ZERO);
    }

    #[test]
    fn interrupts_nested_create_and_prevents_outer_continuation() {
        // CREATE(val=0, offset=0, size=1); POP; SSTORE(0, 1); STOP
        let outer_code: [u8; 14] =
            [0x60, 0x01, 0x60, 0x00, 0x60, 0x00, 0xf0, 0x50, 0x60, 0x01, 0x60, 0x00, 0x55, 0x00];
        let db = setup_db(&[(TARGET, &outer_code)]);
        let stop = Arc::new(AtomicBool::new(false));
        let mut inner = DeadlineInspector::new(64).with_stop_signal(Arc::clone(&stop));
        inner.arm(LookaheadLimits::with_deadline(Duration::from_secs(60), true));
        let mut wrapper =
            StopOnTargetInspector { inner, stop, stop_on_call_target: None, stop_on_create: true };

        let mut evm = Context::mainnet().with_db(db).build_mainnet_with_inspector(&mut wrapper);
        let exec = evm.inspect_tx(tx_env(10_000_000)).expect("evm executes");

        assert!(wrapper.inner.was_interrupted());
        assert!(!exec.result.is_success());
        let outer_slot = exec
            .state
            .get(&TARGET)
            .and_then(|acct| acct.storage.get(&U256::ZERO))
            .map(|slot| slot.present_value)
            .unwrap_or(U256::ZERO);
        assert_eq!(outer_slot, U256::ZERO);
    }
}
