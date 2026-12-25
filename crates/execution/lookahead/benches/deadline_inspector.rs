//! Benchmarks what [`DeadlineInspector`] costs the scout: no inspector, an inspector with no step
//! hooks, and the deadline inspector across clock check intervals.

use std::{hint::black_box, sync::Arc, time::Duration};

use alloy_consensus::{Header, Signed, TxLegacy, transaction::Recovered};
use alloy_primitives::{Address, Bytes, Signature, TxKind, U256};
use base_common_consensus::BaseTxEnvelope;
use base_common_evm::{BaseEvmTypes, BaseTxEnvelope as BaseTxEnv};
use base_execution_chainspec::BaseChainSpecBuilder;
use base_execution_evm::BaseEvmConfig;
use base_execution_lookahead::{DeadlineInspector, LookaheadLimits, SharedDeadlineInspector};
use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use evm2::{
    Evm, Inspector, InspectorConfig,
    bytecode::Bytecode,
    evm::{AccountInfo, InMemoryDB},
};
use reth_evm::{ConfigureEvm, FromRecoveredTx};

const CALLER: Address = Address::repeat_byte(0x11);
const TARGET: Address = Address::repeat_byte(0x22);
const CALLEE: Address = Address::repeat_byte(0x33);
const ITERATIONS: u16 = 2_000;
const INTERVALS: [u32; 4] = [16, 64, 256, 1024];

/// An installed inspector that observes no instruction.
#[derive(Debug)]
struct NoStepsInspector;

impl Inspector<BaseEvmTypes> for NoStepsInspector {
    fn inspector_config(&self) -> InspectorConfig {
        InspectorConfig::without_steps()
    }
}

/// `PUSH2 iterations; JUMPDEST; body; PUSH1 1; SWAP1; SUB; DUP1; PUSH1 3; JUMPI; STOP`.
fn countdown(body: &[u8]) -> Vec<u8> {
    let mut code = vec![0x61];
    code.extend_from_slice(&ITERATIONS.to_be_bytes());
    code.push(0x5b);
    code.extend_from_slice(body);
    code.extend_from_slice(&[0x60, 0x01, 0x90, 0x03, 0x80, 0x60, 0x03, 0x57, 0x00]);
    code
}

/// A countdown that `STATICCALL`s [`CALLEE`] once per iteration.
fn calling_countdown() -> Vec<u8> {
    let mut body = vec![0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x73];
    body.extend_from_slice(CALLEE.as_slice());
    body.extend_from_slice(&[0x5a, 0xfa, 0x50]);
    countdown(&body)
}

fn evm(target: &[u8]) -> Evm<'static, BaseEvmTypes> {
    // PUSH1 0x00, SLOAD, POP, STOP
    let callee: [u8; 5] = [0x60, 0x00, 0x54, 0x50, 0x00];
    let mut db = InMemoryDB::default();
    db.insert_account_info(
        &CALLER,
        AccountInfo::default().with_balance(U256::from(1_000_000_000_000_000_000u128)),
    );
    for (address, code) in [(TARGET, target), (CALLEE, callee.as_slice())] {
        db.insert_account_info(
            &address,
            AccountInfo::default()
                .with_nonce(1)
                .with_code(Bytecode::new_raw(Bytes::copy_from_slice(code))),
        );
    }
    let evm_config = BaseEvmConfig::base(Arc::new(BaseChainSpecBuilder::base_mainnet().build()));
    let header = Header { number: 1, gas_limit: 30_000_000, ..Default::default() };
    let evm_env = evm_config.evm_env(&header).expect("evm env");
    evm_config.evm_with_env(db, evm_env)
}

fn tx() -> Recovered<BaseTxEnv> {
    let tx = TxLegacy { gas_limit: 10_000_000, to: TxKind::Call(TARGET), ..Default::default() };
    let tx = BaseTxEnvelope::Legacy(Signed::new_unchecked(
        tx,
        Signature::test_signature(),
        Default::default(),
    ));
    let tx = Recovered::new_unchecked(tx, CALLER);
    Recovered::new_unchecked(BaseTxEnv::from_recovered_tx(tx), CALLER)
}

fn deadline_inspector_benches(c: &mut Criterion) {
    let tx = tx();
    let limits = LookaheadLimits::with_deadline(Duration::from_secs(60), true);
    for (workload, code) in [("tight_loop", countdown(&[])), ("calls", calling_countdown())] {
        let mut group = c.benchmark_group(format!("deadline_inspector/{workload}"));
        let mut run = |id: BenchmarkId,
                       mut evm: Evm<'static, BaseEvmTypes>,
                       shared: Option<SharedDeadlineInspector>| {
            group.bench_function(id, |b| {
                b.iter(|| {
                    if let Some(shared) = &shared {
                        shared.0.borrow_mut().arm(limits);
                    }
                    let result = evm.transact(&tx).expect("evm executes").discard();
                    assert!(result.status);
                    black_box(result)
                });
            });
        };

        run(BenchmarkId::from_parameter("no_inspector"), evm(&code), None);

        let mut no_steps = evm(&code);
        no_steps.set_inspector(NoStepsInspector);
        run(BenchmarkId::from_parameter("no_step_hooks"), no_steps, None);

        for interval in INTERVALS {
            let shared = SharedDeadlineInspector::new(DeadlineInspector::new(interval));
            let mut armed = evm(&code);
            armed.set_inspector(shared.clone());
            run(BenchmarkId::new("deadline", interval), armed, Some(shared));
        }
        group.finish();
    }
}

criterion_group!(benches, deadline_inspector_benches);
criterion_main!(benches);
