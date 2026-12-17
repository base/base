//! Amsterdam execution-spec fixtures adapted to Base's Denim → Everest boundary.
//!
//! Source: <https://github.com/ethereum/execution-specs/tree/tests-glamsterdam-devnet%40v8.1.0/tests/amsterdam>.
//! Each test identifies the upstream case. Instead of comparing L1 state roots we inspect the
//! Base transaction's return bytes, logs and metered gas (distinct from Everest's billed limit).

use alloy_consensus::{TxEip1559, transaction::Recovered};
use alloy_primitives::{Address, Bytes, Log, TxKind, U256, address, hex, keccak256};
use base_common_evm2::{BaseEvmTypes, BaseSpecId, BaseTxEnvelope, BaseUpgrade};
use evm2::{
    AccountInfo, Evm, Precompiles,
    bytecode::Bytecode,
    env::BlockEnv,
    ethereum::TxEnvelope,
    evm::{InMemoryDB, TxResult},
    interpreter::op,
};

const BEFORE: BaseUpgrade = BaseUpgrade::Denim;
const AFTER: BaseUpgrade = BaseUpgrade::Everest;
const SENDER: Address = Address::repeat_byte(0x11);
const CONTRACT: Address = Address::repeat_byte(0x22);
const CALLEE: Address = Address::repeat_byte(0x33);
const GAS_LIMIT: u64 = 200_000;

fn execute(upgrade: BaseUpgrade, code: &[u8], value: u64, input: &[u8]) -> TxResult<BaseEvmTypes> {
    let mut db = InMemoryDB::default();
    db.insert_account_info(
        &SENDER,
        AccountInfo { balance: U256::from(1_000_000_000), ..Default::default() },
    );
    for (address, bytes) in [(CONTRACT, code), (CALLEE, &[op::STOP][..])] {
        db.insert_account_info(
            &address,
            AccountInfo {
                balance: U256::ONE,
                code: Some(Bytecode::new_legacy(Bytes::copy_from_slice(bytes))),
                ..Default::default()
            },
        );
    }
    let spec = BaseSpecId::new(upgrade);
    let mut evm = Evm::new(
        spec,
        BlockEnv::<BaseEvmTypes>::default(),
        BaseEvmTypes::tx_registry(spec),
        db,
        Precompiles::base(spec.into()),
    );
    let tx = TxEnvelope::Eip1559(TxEip1559 {
        chain_id: 1,
        gas_limit: GAS_LIMIT,
        to: TxKind::Call(CONTRACT),
        value: U256::from(value),
        input: Bytes::copy_from_slice(input),
        ..Default::default()
    });
    // L1 fee scalars are zero; the standard handler still requires a nonempty envelope.
    let envelope = BaseTxEnvelope::standard(tx, Bytes::from_static(&[0x02]));
    evm.transact(&Recovered::new_unchecked(envelope, SENDER)).unwrap().commit()
}

/// Return the low byte of each stack word, top first, instead of the upstream SSTOREs.
fn return_stack(code: &mut Vec<u8>, count: u8) {
    for offset in 0..count {
        code.extend([op::PUSH1, offset, op::MSTORE8]);
    }
    code.extend([op::PUSH1, count, op::PUSH0, op::RETURN]);
}

/// `eip8024_dupn_swapn_exchange/test_eip_vectors.py`: all three EIP example programs.
#[test]
fn deep_stack_vectors_activate_at_everest() {
    let mut pushes = vec![op::PUSH1, 1, op::PUSH1, 0];
    pushes.extend([op::DUP1; 15]);
    let mut dup = pushes.clone();
    dup.extend([op::DUPN, 0x80]);
    let mut swap = pushes;
    swap.extend([op::PUSH1, 2, op::SWAPN, 0x80]);
    let mut duplicated = vec![0; 18];
    duplicated[0] = 1;
    duplicated[17] = 1;
    let mut swapped = duplicated.clone();
    swapped[17] = 2;
    for (mut code, expected) in
        [(dup, duplicated), (swap, swapped), (hex!("600060016002e88e").to_vec(), vec![2, 0, 1])]
    {
        return_stack(&mut code, u8::try_from(expected.len()).unwrap());
        assert!(!execute(BEFORE, &code, 0, &[]).status);
        let result = execute(AFTER, &code, 0, &[]);
        assert!(result.status);
        assert_eq!(result.output.as_ref(), expected.as_slice());
    }
}

/// Extend upstream valid/invalid immediate cases to a deterministic exhaustive byte sweep.
/// The stack is numbered by depth. EXCHANGE is an involution even for nonadjacent operands.
#[test]
fn all_stack_immediates() {
    for opcode in [op::DUPN, op::SWAPN, op::EXCHANGE] {
        for immediate in 0..=u8::MAX {
            let exchange = opcode == op::EXCHANGE;
            let height = if exchange { 30 } else { 236 };
            let mut code: Vec<_> = (1..=height).rev().flat_map(|n| [op::PUSH1, n]).collect();
            code.extend([opcode, immediate]);
            if exchange {
                code.extend([opcode, immediate]);
            }
            return_stack(&mut code, if exchange { height } else { 1 });
            let result = execute(AFTER, &code, 0, &[]);
            let reserved_start = if exchange { 0x52 } else { 0x5b };
            assert_eq!(
                result.status,
                !(reserved_start..=0x7f).contains(&immediate),
                "{opcode:#x} {immediate:#x}"
            );
            if !result.status {
                continue;
            }
            if exchange {
                assert!(result.output.iter().copied().eq(1..=height), "{immediate:#x}");
            } else {
                // The two valid ranges encode depths 17..144 and 145..235 respectively.
                let depth = if immediate >= 128 { immediate - 128 + 17 } else { immediate + 145 };
                assert_eq!(
                    result.output.as_ref(),
                    &[depth + u8::from(opcode == op::SWAPN)],
                    "{opcode:#x} {immediate:#x}"
                );
            }
        }
    }
}

fn transfer(from: Address, to: Address) -> Log {
    Log::new_unchecked(
        address!("fffffffffffffffffffffffffffffffffffffffe"),
        vec![keccak256("Transfer(address,address,uint256)"), from.into_word(), to.into_word()],
        U256::ONE.to_be_bytes::<32>().into(),
    )
}

/// `eip7708_eth_transfer_logs/test_transfer_logs.py`: `test_contract_log_and_transfer_ordering`,
/// `test_zero_value_transfer_no_log` and `test_inner_call_succeeds_outer_reverts_no_log`.
#[test]
fn native_transfers_interleave_with_contract_logs_and_revert_together() {
    // MSTORE(0, 0xdeadbeef); LOG0(0, 32); CALL(50000, CALLEE, 1, 0, 0, 0, 0).
    let mut code = hex!("63deadbeef5f5260205fa05f5f5f5f600173").to_vec();
    code.extend(CALLEE.as_slice());
    code.extend(hex!("61c350f1"));
    let emitted =
        Log::new_unchecked(CONTRACT, vec![], U256::from(0xdead_beefu64).to_be_bytes::<32>().into());
    for upgrade in [BEFORE, AFTER] {
        let result = execute(upgrade, &code, 1, &[]);
        assert!(result.status);
        if upgrade == BEFORE {
            assert_eq!(result.logs.as_slice(), std::slice::from_ref(&emitted));
        } else {
            assert_eq!(
                result.logs,
                [transfer(SENDER, CONTRACT), emitted.clone(), transfer(CONTRACT, CALLEE)]
            );
        }
        let mut revert = code.clone();
        revert.extend([op::PUSH0, op::PUSH0, op::REVERT]);
        let reverted = execute(upgrade, &revert, 1, &[]);
        assert!(!reverted.status);
        assert!(reverted.logs.is_empty());
        let zero = execute(upgrade, &[op::STOP], 0, &[]);
        assert!(zero.status && zero.logs.is_empty());
    }
}

/// `eip7976_increase_calldata_floor_cost/test_fork_transition.py`:
/// `test_floor_cost_across_amsterdam_transition`, extended to mixed calldata.
#[test]
fn calldata_floor_and_intrinsic_gas() {
    for data in [&[][..], &[0; 256], &[0xff; 256], &[0, 1, 0, 2]] {
        let bytes = u64::try_from(data.len()).unwrap();
        let nonzero = u64::try_from(data.iter().filter(|&&b| b != 0).count()).unwrap();
        // EIP-2780 non-self zero-value call: sender base + cold destination.
        for (upgrade, floor) in
            [(BEFORE, 21_000 + 10 * (bytes + 3 * nonzero)), (AFTER, 12_000 + 3_000 + 64 * bytes)]
        {
            let result = execute(upgrade, &[], 0, data);
            assert!(result.status);
            assert_eq!(result.ext.metered_gas, Some(floor));
            assert_eq!(result.tx_gas_used(), if upgrade == AFTER { GAS_LIMIT } else { floor });
        }
    }
}

/// `eip8038_state_access_gas_cost_increase/test_eip_mainnet.py::test_extcodesize`,
/// extended with a second access to distinguish cold and warm code reads.
#[test]
fn cold_and_warm_code_reads() {
    let mut code = vec![op::PUSH20];
    code.extend(CALLEE.as_slice());
    code.push(op::EXTCODESIZE);
    code.extend_from_within(..);
    return_stack(&mut code, 2);
    // Two PUSH20s, two PUSH1/MSTORE8 pairs, then PUSH1/PUSH0/RETURN and one memory word.
    let overhead = 2 * 3 + 2 * (3 + 3) + 3 + 2 + 3;
    for (upgrade, intrinsic, cold, warm) in
        [(BEFORE, 21_000, 2_600, 100), (AFTER, 15_000, 3_100, 200)]
    {
        let result = execute(upgrade, &code, 0, &[]);
        assert!(result.status);
        assert_eq!(result.output.as_ref(), &[1, 1]);
        assert_eq!(result.ext.metered_gas, Some(intrinsic + cold + warm + overhead));
    }
}
