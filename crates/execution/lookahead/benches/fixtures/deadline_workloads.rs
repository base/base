//! The workloads of the deadline inspector benchmark, shared with the test that executes them.

use std::sync::Arc;

use alloy_consensus::{Header, Signed, TxLegacy, transaction::Recovered};
use alloy_primitives::{Address, Bytes, Signature, TxKind, U256};
use base_common_chains::ChainConfig;
use base_common_consensus::BaseTxEnvelope;
use base_common_evm::{BaseEvmTypes, BaseTxEnvelope as BaseTxEnv};
use base_execution_chainspec::BaseChainSpecBuilder;
use base_execution_evm::BaseEvmConfig;
use evm2::{
    Evm,
    bytecode::Bytecode,
    evm::{AccountInfo, InMemoryDB},
    interpreter::op,
};
use reth_evm::{ConfigureEvm, FromRecoveredTx};

const CALLER: Address = Address::repeat_byte(0x11);
const TARGET: Address = Address::repeat_byte(0x22);
const CALLEE: Address = Address::repeat_byte(0x33);
const TIGHT_LOOP_ITERATIONS: u16 = 10_000;
const MIXED_ITERATIONS: u16 = 10;

/// Runs `body` `iterations` times. The body keeps the counter on the stack.
pub(crate) fn countdown(iterations: u16, body: &[u8]) -> Vec<u8> {
    const LOOP_START: u8 = 3;
    let mut code = vec![op::PUSH2];
    code.extend(iterations.to_be_bytes());
    code.push(op::JUMPDEST);
    code.extend_from_slice(body);
    code.extend([op::PUSH1, 1, op::SWAP1, op::SUB]);
    code.extend([op::DUP1, op::PUSH1, LOOP_START, op::JUMPI, op::STOP]);
    code
}

/// A countdown that increments a storage slot, hashes, and calls [`CALLEE`] once per iteration.
fn mixed_countdown() -> Vec<u8> {
    // Increment the storage slot numbered by the counter.
    let mut body = vec![op::DUP1, op::SLOAD, op::PUSH1, 1, op::ADD, op::DUP2, op::SSTORE];
    // Hash the counter.
    body.extend([op::DUP1, op::PUSH0, op::MSTORE]);
    body.extend([op::PUSH1, 32, op::PUSH0, op::KECCAK256, op::POP]);
    // Call a contract that returns immediately.
    body.extend([op::PUSH0; 5]);
    body.push(op::PUSH20);
    body.extend_from_slice(CALLEE.as_slice());
    body.extend([op::GAS, op::CALL, op::POP]);
    countdown(MIXED_ITERATIONS, &body)
}

pub(crate) fn evm(target: &[u8]) -> Evm<'static, BaseEvmTypes> {
    let mut db = InMemoryDB::default();
    db.insert_account_info(
        &CALLER,
        AccountInfo::default().with_balance(U256::from(1_000_000_000_000_000_000u128)),
    );
    for (address, code) in [(TARGET, target), (CALLEE, [op::STOP].as_slice())] {
        db.insert_account_info(
            &address,
            AccountInfo::default()
                .with_nonce(1)
                .with_code(Bytecode::new_raw(Bytes::copy_from_slice(code))),
        );
    }
    let evm_config = BaseEvmConfig::base(Arc::new(BaseChainSpecBuilder::base_mainnet().build()));
    // A header before Canyon has no `PUSH0`, so run under the latest mainnet rules.
    let timestamp = ChainConfig::mainnet().denim_timestamp.expect("Denim is scheduled on mainnet");
    let header = Header { number: 1, timestamp, gas_limit: 30_000_000, ..Default::default() };
    let evm_env = evm_config.evm_env(&header).expect("evm env");
    evm_config.evm_with_env(db, evm_env)
}

pub(crate) fn tx() -> Recovered<BaseTxEnv> {
    let tx = TxLegacy { gas_limit: 10_000_000, to: TxKind::Call(TARGET), ..Default::default() };
    let tx = BaseTxEnvelope::Legacy(Signed::new_unchecked(
        tx,
        Signature::test_signature(),
        Default::default(),
    ));
    let tx = Recovered::new_unchecked(tx, CALLER);
    Recovered::new_unchecked(BaseTxEnv::from_recovered_tx(tx), CALLER)
}

/// Each benchmarked workload's name and the code its transaction calls.
pub(crate) fn workloads() -> [(&'static str, Vec<u8>); 2] {
    [("tight_loop", countdown(TIGHT_LOOP_ITERATIONS, &[])), ("mixed", mixed_countdown())]
}
