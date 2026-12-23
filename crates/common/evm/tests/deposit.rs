//! Regression fixtures for Base deposits across gas schedules.

use std::collections::BTreeMap;

use alloy_consensus::transaction::Recovered;
use alloy_primitives::{Address, B256, Bytes, TxKind, U256, keccak256};
use base_common_consensus::TxDeposit;
use base_common_evm::{BaseEvmTypes, BaseSpecId, BaseTxEnvelope, BaseTxHandlerHooks};
use base_common_genesis::BaseUpgrade;
use evm2::{
    Evm, ExecutionConfig, Precompiles, Version, bytecode::Bytecode as Evm2Bytecode, env::BlockEnv,
    evm::InMemoryDB,
};

/// Execution forks whose spec includes every earlier fork. The deferred state root commitment
/// keeps its chain's existing EVM fork, so its isolated commitment-only spec is excluded.
fn fork_ladder() -> impl Iterator<Item = BaseUpgrade> {
    BaseUpgrade::EXECUTION_VARIANTS
        .into_iter()
        .filter(|upgrade| *upgrade != BaseUpgrade::DeferredStateRoot)
}

const SENDER: Address = Address::repeat_byte(0x11);
const SOURCE_HASH: B256 = B256::repeat_byte(0xab);

/// An account to seed into the executor before execution.
#[derive(Clone)]
struct Seed {
    address: Address,
    balance: U256,
    nonce: u64,
    code: Vec<u8>,
}

/// A deposit scenario plus the accounts/slots whose post-state to compare.
struct Fixture {
    seed: Vec<Seed>,
    to: TxKind,
    mint: u128,
    value: U256,
    gas_limit: u64,
    input: Vec<u8>,
    is_system: bool,
    /// Addresses (with the storage slots) whose post-state is compared across forks.
    compare: Vec<(Address, Vec<U256>)>,
}

/// The normalized post-state of a single account.
#[derive(Debug, PartialEq, Eq)]
struct AccountState {
    balance: U256,
    nonce: u64,
    code_hash: B256,
    storage: BTreeMap<U256, U256>,
}

/// The normalized observable outcome of executing a deposit.
#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    success: bool,
    gas_used: u64,
    created: Option<Address>,
    logs: Vec<alloy_primitives::Log>,
    accounts: BTreeMap<Address, AccountState>,
}

/// Normalizes an empty/zero code hash to the canonical empty-code keccak so the two engines'
/// representations of a code-less account compare equal.
fn norm_code_hash(hash: B256) -> B256 {
    if hash == B256::ZERO { keccak256([]) } else { hash }
}

/// Executes `fixture` through the evm2 deposit handler at `upgrade` and captures its outcome.
fn run_evm2(fixture: &Fixture, upgrade: BaseUpgrade) -> Outcome {
    run_evm2_with(fixture, upgrade, true)
}

/// Executes `fixture` through evm2, optionally with balance checks disabled (simulation).
fn run_evm2_with(fixture: &Fixture, upgrade: BaseUpgrade, balance_check: bool) -> Outcome {
    let mut db = InMemoryDB::default();
    for seed in &fixture.seed {
        let mut info =
            evm2::AccountInfo { balance: seed.balance, nonce: seed.nonce, ..Default::default() };
        if !seed.code.is_empty() {
            info.code = Some(Evm2Bytecode::new_legacy(Bytes::from(seed.code.clone())));
        }
        db.insert_account_info(&seed.address, info);
    }
    let spec = BaseSpecId::new(upgrade);
    let mut version = Version::new(spec.into());
    if !balance_check {
        BaseTxHandlerHooks::disable_balance_check(&mut version);
    }
    let mut evm = Evm::new_with_execution_config(
        ExecutionConfig::for_spec_and_version(spec, version),
        spec,
        BlockEnv::<BaseEvmTypes>::default(),
        BaseEvmTypes::tx_registry(spec),
        db,
        Precompiles::base(spec.into()),
    );

    let tx = TxDeposit {
        source_hash: SOURCE_HASH,
        from: SENDER,
        to: fixture.to,
        mint: fixture.mint,
        value: fixture.value,
        gas_limit: fixture.gas_limit,
        is_system_transaction: fixture.is_system,
        input: Bytes::from(fixture.input.clone()),
    };
    let recovered = Recovered::new_unchecked(BaseTxEnvelope::Deposit(tx), SENDER);
    let result = evm.transact(&recovered).expect("deposit must not fatally error").commit();

    let mut accounts = BTreeMap::new();
    for (address, slots) in &fixture.compare {
        let info = evm.state_mut().account_info_untracked(address).unwrap().unwrap_or_default();
        let mut storage = BTreeMap::new();
        for slot in slots {
            let value = evm.state_mut().storage_slot(address, *slot).unwrap().current();
            storage.insert(*slot, value);
        }
        accounts.insert(
            *address,
            AccountState {
                balance: info.balance,
                nonce: info.nonce,
                code_hash: norm_code_hash(info.code_hash),
                storage,
            },
        );
    }

    Outcome {
        success: result.status,
        gas_used: result.tx_gas_used(),
        created: result.created_address,
        logs: result.logs,
        accounts,
    }
}

/// Checks mint retention, nonce, transfer rollback, exact gas, and expected storage across a fork.
fn assert_deposit_for(
    fixture: &Fixture,
    upgrade: BaseUpgrade,
    success: bool,
    gas_used: u64,
    expected_storage: &[(Address, U256, U256)],
) -> Outcome {
    let outcome = run_evm2(fixture, upgrade);
    assert_eq!(outcome.success, success, "{upgrade:?}");
    assert_eq!(outcome.gas_used, gas_used, "{upgrade:?}");
    let sender = &outcome.accounts[&SENDER];
    assert_eq!(sender.nonce, 1, "{upgrade:?}");
    let transfer = if success { fixture.value } else { U256::ZERO };
    assert_eq!(sender.balance, U256::from(fixture.mint) - transfer, "{upgrade:?}");
    assert_eq!(
        outcome.created,
        (success && fixture.to.is_create()).then(|| SENDER.create(0)),
        "{upgrade:?}"
    );
    for (address, state) in &outcome.accounts {
        if *address != SENDER {
            assert_eq!(state.balance, transfer, "{upgrade:?}");
        }
    }
    for &(address, slot, expected) in expected_storage {
        assert_eq!(
            outcome.accounts[&address].storage[&slot], expected,
            "storage mismatch at {address} slot {slot} @ {upgrade:?}",
        );
    }
    outcome
}

/// Checks mint retention, nonce, transfer rollback, exact gas, and expected storage at every
/// execution upgrade.
fn assert_deposit(
    fixture: Fixture,
    success: bool,
    gas_used: u64,
    expected_storage: &[(Address, U256, U256)],
) {
    for upgrade in fork_ladder() {
        assert_deposit_for(&fixture, upgrade, success, gas_used, expected_storage);
    }
}

#[test]
fn mint_only_to_eoa() {
    assert_deposit(
        Fixture {
            seed: vec![],
            to: TxKind::Call(Address::repeat_byte(0x22)),
            mint: 1_000,
            value: U256::ZERO,
            gas_limit: 100_000,
            input: vec![],
            is_system: false,
            compare: vec![(SENDER, vec![]), (Address::repeat_byte(0x22), vec![])],
        },
        true,
        21_000,
        &[],
    );
}

#[test]
fn mint_and_value_transfer() {
    assert_deposit(
        Fixture {
            seed: vec![],
            to: TxKind::Call(Address::repeat_byte(0x22)),
            mint: 1_000,
            value: U256::from(300),
            gas_limit: 100_000,
            input: vec![],
            is_system: false,
            compare: vec![(SENDER, vec![]), (Address::repeat_byte(0x22), vec![])],
        },
        true,
        21_000,
        &[],
    );
}

#[test]
fn call_contract_with_sstore() {
    // Runtime code: PUSH1 0x2a, PUSH1 0x00, SSTORE, STOP  (stores 42 at slot 0).
    let target = Address::repeat_byte(0x33);
    assert_deposit(
        Fixture {
            seed: vec![Seed {
                address: target,
                balance: U256::ZERO,
                nonce: 1,
                code: vec![0x60, 0x2a, 0x60, 0x00, 0x55, 0x00],
            }],
            to: TxKind::Call(target),
            mint: 1_000,
            value: U256::from(50),
            gas_limit: 200_000,
            input: vec![],
            is_system: false,
            compare: vec![(SENDER, vec![]), (target, vec![U256::ZERO])],
        },
        true,
        43_106,
        &[(target, U256::ZERO, U256::from(42))],
    );
}

#[test]
fn deposit_sender_is_warm() {
    // Runtime code: CALLER, EXTCODESIZE, POP, STOP. A cold sender would cost 2,500 extra gas.
    let target = Address::repeat_byte(0x34);
    assert_deposit(
        Fixture {
            seed: vec![Seed {
                address: target,
                balance: U256::ZERO,
                nonce: 1,
                code: vec![0x33, 0x3b, 0x50, 0x00],
            }],
            to: TxKind::Call(target),
            mint: 1_000,
            value: U256::ZERO,
            gas_limit: 100_000,
            input: vec![],
            is_system: false,
            compare: vec![(SENDER, vec![])],
        },
        true,
        21_104,
        &[],
    );
}

/// With balance checks disabled (simulation), the handler lifts the depositor to at least `value`, so
/// an unfunded value transfer succeeds instead of failing. A deposit that then fails (a system
/// transaction, too little intrinsic gas, or a halt) keeps only its mint and nonce bump, not the
/// lift.
#[test]
fn balance_check_disabled_lifts_depositor_to_value() {
    let target = Address::repeat_byte(0x22);
    let deposit = |is_system: bool, gas_limit: u64, code: Vec<u8>| Fixture {
        seed: vec![Seed { address: target, balance: U256::ZERO, nonce: 0, code }],
        to: TxKind::Call(target),
        mint: 100,
        value: U256::from(300),
        gas_limit,
        input: vec![],
        is_system,
        compare: vec![(SENDER, vec![]), (target, vec![])],
    };
    let fixtures = [
        ("success", deposit(false, 100_000, vec![])),
        ("system transaction", deposit(true, 100_000, vec![])),
        ("below intrinsic gas", deposit(false, 1_000, vec![])),
        // INVALID halts the frame.
        ("halt", deposit(false, 100_000, vec![0xfe])),
    ];
    for (name, fixture) in &fixtures {
        for upgrade in fork_ladder() {
            let evm2 = run_evm2_with(fixture, upgrade, false);
            // Pre-Regolith (Bedrock) executes system transactions normally; Regolith+ rejects them.
            let success = *name == "success"
                || (*name == "system transaction" && upgrade == BaseUpgrade::Bedrock);
            assert_eq!(evm2.success, success, "{name} at {upgrade:?}");
            assert_eq!(
                evm2.accounts[&SENDER].balance,
                U256::from(if success { 0 } else { 100 }),
                "{name} at {upgrade:?}"
            );
            assert_eq!(
                evm2.accounts[&target].balance,
                U256::from(if success { 300 } else { 0 }),
                "{name} at {upgrade:?}"
            );
        }
    }
}

#[test]
fn create_deposit() {
    // Init code: PUSH1 0x00, PUSH1 0x00, RETURN  (deploys empty runtime code, succeeds).
    let fixture = Fixture {
        seed: vec![],
        to: TxKind::Create,
        mint: 1_000,
        value: U256::ZERO,
        gas_limit: 200_000,
        input: vec![0x60, 0x00, 0x60, 0x00, 0xf3],
        is_system: false,
        compare: vec![(SENDER, vec![]), (SENDER.create(0), vec![])],
    };
    for upgrade in fork_ladder() {
        let expected_gas = if matches!(upgrade, BaseUpgrade::Bedrock | BaseUpgrade::Regolith) {
            53_062
        } else {
            53_064
        };
        assert_deposit_for(&fixture, upgrade, true, expected_gas, &[]);
    }
}

#[test]
fn reverted_deposit() {
    // Init code: PUSH1 0x00, PUSH1 0x00, REVERT.
    let fixture = Fixture {
        seed: vec![],
        to: TxKind::Create,
        mint: 1_000,
        value: U256::ZERO,
        gas_limit: 200_000,
        input: vec![0x60, 0x00, 0x60, 0x00, 0xfd],
        is_system: false,
        compare: vec![(SENDER, vec![])],
    };
    for upgrade in fork_ladder() {
        let expected_gas = if matches!(upgrade, BaseUpgrade::Bedrock | BaseUpgrade::Regolith) {
            53_062
        } else {
            53_064
        };
        assert_deposit_for(&fixture, upgrade, false, expected_gas, &[]);
    }
}

#[test]
fn halted_deposit() {
    // Init code: INVALID.
    assert_deposit(
        Fixture {
            seed: vec![],
            to: TxKind::Create,
            mint: 1_000,
            value: U256::ZERO,
            gas_limit: 200_000,
            input: vec![0xfe],
            is_system: false,
            compare: vec![(SENDER, vec![])],
        },
        false,
        200_000,
        &[],
    );
}

#[test]
fn system_transaction_rejected() {
    let fixture = Fixture {
        seed: vec![],
        to: TxKind::Call(Address::repeat_byte(0x22)),
        mint: 1_000,
        value: U256::ZERO,
        gas_limit: 100_000,
        input: vec![],
        is_system: true,
        compare: vec![(SENDER, vec![])],
    };
    for upgrade in fork_ladder() {
        // Pre-Regolith (Bedrock) executes system deposits normally; Regolith+ rejects them with
        // the full gas limit charged.
        if upgrade == BaseUpgrade::Bedrock {
            assert_deposit_for(&fixture, upgrade, true, 21_000, &[]);
        } else {
            assert_deposit_for(&fixture, upgrade, false, 100_000, &[]);
        }
    }
}

#[test]
fn halted_call_with_value_rolls_back_transfer() {
    // Call a target whose code is `INVALID` (0xfe) with a nonzero value: the executor must
    // transfer the value, halt, then roll the transfer back — leaving the value with the sender
    // (mint kept) and nothing at the target. This checks the
    // value-rollback path that the zero-value halt/revert fixtures don't exercise.
    let target = Address::repeat_byte(0x44);
    assert_deposit(
        Fixture {
            seed: vec![Seed { address: target, balance: U256::ZERO, nonce: 0, code: vec![0xfe] }],
            to: TxKind::Call(target),
            mint: 1_000,
            value: U256::from(500),
            gas_limit: 200_000,
            input: vec![],
            is_system: false,
            compare: vec![(SENDER, vec![]), (target, vec![])],
        },
        false,
        200_000,
        &[],
    );
}

#[test]
fn value_exceeding_post_mint_balance_charges_full_gas_limit() {
    // The sender holds only the 1_000 minted wei but sends 5_000. The OP-stack treats the failed
    // top-level transfer as a failed deposit charged the full gas limit, for calls and creates.
    let target = Address::repeat_byte(0x66);
    assert_deposit(
        Fixture {
            seed: vec![],
            to: TxKind::Call(target),
            mint: 1_000,
            value: U256::from(5_000),
            gas_limit: 200_000,
            input: vec![],
            is_system: false,
            compare: vec![(SENDER, vec![]), (target, vec![])],
        },
        false,
        200_000,
        &[],
    );
    assert_deposit(
        Fixture {
            seed: vec![],
            to: TxKind::Create,
            mint: 1_000,
            value: U256::from(5_000),
            gas_limit: 200_000,
            input: vec![0x60, 0x00, 0x60, 0x00, 0xf3],
            is_system: false,
            compare: vec![(SENDER, vec![]), (SENDER.create(0), vec![])],
        },
        false,
        200_000,
        &[],
    );
}

#[test]
fn warm_account_access() {
    // The called contract runs `EXTCODESIZE(0x1)` — an account access whose EIP-2929 warm/cold
    // gas is only charged as warm if the deposit handler pre-warms the same base set
    // (sender, coinbase, destination, precompiles) that the standard handlers do. This is the
    // account-warmth gas path the value-transfer/SSTORE fixtures never exercise.
    let target = Address::repeat_byte(0x55);
    assert_deposit(
        Fixture {
            seed: vec![Seed {
                address: target,
                balance: U256::ZERO,
                nonce: 0,
                // PUSH1 0x01, EXTCODESIZE, POP, STOP
                code: vec![0x60, 0x01, 0x3b, 0x50, 0x00],
            }],
            to: TxKind::Call(target),
            mint: 1_000,
            value: U256::ZERO,
            gas_limit: 200_000,
            input: vec![],
            is_system: false,
            compare: vec![(SENDER, vec![])],
        },
        true,
        21_105,
        &[],
    );
}

#[test]
fn l1_info_system_deposit_executes_only_before_regolith() {
    // Runtime code: PUSH1 0x2a, PUSH1 0x00, SSTORE, PUSH1 0x00, PUSH1 0x00, LOG0, STOP.
    let l1_block = Address::repeat_byte(0x15);
    const GAS_LIMIT: u64 = 150_000_000;
    let fixture = Fixture {
        seed: vec![Seed {
            address: l1_block,
            balance: U256::ZERO,
            nonce: 1,
            code: vec![0x60, 0x2a, 0x60, 0x00, 0x55, 0x60, 0x00, 0x60, 0x00, 0xa0, 0x00],
        }],
        to: TxKind::Call(l1_block),
        mint: 0,
        value: U256::ZERO,
        gas_limit: GAS_LIMIT,
        input: vec![],
        is_system: true,
        compare: vec![(SENDER, vec![]), (l1_block, vec![U256::ZERO])],
    };

    for upgrade in fork_ladder() {
        let outcome = run_evm2(&fixture, upgrade);
        if upgrade == BaseUpgrade::Bedrock {
            assert!(outcome.success, "Bedrock executes system deposits");
            assert!(outcome.gas_used < GAS_LIMIT);
            assert_eq!(outcome.logs.len(), 1);
            assert_eq!(outcome.logs[0].address, l1_block);
            assert!(outcome.logs[0].topics().is_empty());
            assert!(outcome.logs[0].data.data.is_empty());
            assert_eq!(outcome.accounts[&l1_block].storage[&U256::ZERO], U256::from(0x2a));
        } else {
            assert!(!outcome.success, "Regolith+ rejects system deposits at {upgrade:?}");
            assert_eq!(outcome.gas_used, GAS_LIMIT, "{upgrade:?}");
            assert!(outcome.logs.is_empty(), "{upgrade:?}");
            assert_eq!(outcome.accounts[&l1_block].storage[&U256::ZERO], U256::ZERO, "{upgrade:?}");
        }
    }
}

/// Calldata of 1,000 non-zero bytes: 37,000 intrinsic gas (`21_000 + 1_000 * 16`), rising to a
/// 61,000 EIP-7623 calldata floor (`21_000 + 4_000 * 10`) from Isthmus (Prague) onwards.
fn calldata_heavy_input() -> Vec<u8> {
    vec![0x01; 1_000]
}

#[test]
fn calldata_heavy_deposit_pays_the_calldata_floor() {
    let fixture = Fixture {
        seed: vec![],
        to: TxKind::Call(Address::repeat_byte(0x22)),
        mint: 1_000,
        value: U256::ZERO,
        gas_limit: 100_000,
        input: calldata_heavy_input(),
        is_system: false,
        compare: vec![(SENDER, vec![]), (Address::repeat_byte(0x22), vec![])],
    };
    for upgrade in fork_ladder() {
        let expected_gas = if upgrade >= BaseUpgrade::Isthmus { 61_000 } else { 37_000 };
        assert_deposit_for(&fixture, upgrade, true, expected_gas, &[]);
    }
}

#[test]
fn deposit_below_the_calldata_floor_fails() {
    let fixture = Fixture {
        seed: vec![],
        to: TxKind::Call(Address::repeat_byte(0x22)),
        mint: 1_000,
        value: U256::ZERO,
        gas_limit: 50_000,
        input: calldata_heavy_input(),
        is_system: false,
        compare: vec![(SENDER, vec![]), (Address::repeat_byte(0x22), vec![])],
    };
    for upgrade in fork_ladder() {
        if upgrade >= BaseUpgrade::Isthmus {
            assert_deposit_for(&fixture, upgrade, false, 50_000, &[]);
        } else {
            assert_deposit_for(&fixture, upgrade, true, 37_000, &[]);
        }
    }
}

#[test]
fn deposit_above_eip7825_cap_uses_full_execution_gas() {
    // Contract: GAS PUSH1 0 SSTORE STOP — records the gas available inside the top-level frame.
    let target = Address::repeat_byte(0x77);
    let fixture = Fixture {
        seed: vec![Seed {
            address: target,
            balance: U256::ZERO,
            nonce: 0,
            code: vec![0x5a, 0x60, 0x00, 0x55, 0x00],
        }],
        to: TxKind::Call(target),
        mint: 0,
        value: U256::ZERO,
        gas_limit: 20_000_000,
        input: vec![],
        is_system: false,
        compare: vec![(SENDER, vec![]), (target, vec![U256::ZERO])],
    };

    let outcome = run_evm2(&fixture, BaseUpgrade::Azul);
    assert!(outcome.success, "deposit above 2^24 gas must succeed at Azul");
    let observed_gas = outcome.accounts[&target].storage[&U256::ZERO];
    assert!(
        observed_gas > U256::from(1u64 << 24),
        "deposit execution gas must not be clamped to EIP-7825 2^24 cap (got {observed_gas})",
    );
}
