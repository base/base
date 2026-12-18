//! Differential parity harness for deposit execution.
//!
//! Runs the same OP-stack deposit through the `base-common-evm2` handler and the revm-based
//! `base-common-evm` reference, then asserts the two engines agree on the observable outcome:
//! success, gas used, logs, the created contract address, and the post-state (balance, nonce,
//! code hash, and storage) of every account the fixture cares about.
//!
//! Every fixture is swept across [`forks`] (Bedrock through Everest) on both engines, exercising
//! the Base fork schedule: evm2 selects the spec via [`BaseSpecId`] and revm via its own
//! `BaseSpecId`, both from the same [`BaseUpgrade`]. Both take the same `base_common_consensus::TxDeposit` fields (shared thanks to the type dedup).

use std::collections::BTreeMap;

use alloy_consensus::transaction::Recovered;
use alloy_primitives::{Address, B256, Bytes, Log, TxKind, U256, keccak256};
// shared consensus deposit type.
use base_common_consensus::TxDeposit;
// revm reference side.
use base_common_evm::{
    BaseSpecId as RevmBaseSpecId, BaseTransaction, Builder, DefaultBase, L1BlockInfo,
};
// evm2 side.
use base_common_evm2::{BaseEvmTypes, BaseSpecId, BaseTxEnvelope, BaseTxHandlerHooks};
use base_common_genesis::BaseUpgrade;
use evm2::{
    Evm, ExecutionConfig, Precompiles, Version, bytecode::Bytecode as Evm2Bytecode, env::BlockEnv,
    evm::InMemoryDB,
};
use revm::{
    ExecuteEvm,
    bytecode::Bytecode as RevmBytecode,
    context::{CfgEnv, Context, TxEnv},
    context_interface::result::{ExecutionResult, Output, ResultAndState},
    database::InMemoryDB as RevmDb,
    primitives::TxKind as RevmTxKind,
    state::AccountInfo as RevmAccountInfo,
};

const SENDER: Address = Address::repeat_byte(0x11);
const SOURCE_HASH: B256 = B256::repeat_byte(0xab);

/// Base upgrades the parity fixtures are swept across: the whole execution fork ladder.
fn forks() -> impl Iterator<Item = BaseUpgrade> {
    BaseUpgrade::EXECUTION_VARIANTS.into_iter()
}

/// An account to seed into both engines before execution.
#[derive(Clone)]
struct Seed {
    address: Address,
    balance: U256,
    nonce: u64,
    code: Vec<u8>,
}

/// A deposit scenario plus the accounts/slots whose post-state to compare.
#[derive(Clone)]
struct Fixture {
    seed: Vec<Seed>,
    to: TxKind,
    mint: u128,
    value: U256,
    gas_limit: u64,
    input: Vec<u8>,
    is_system: bool,
    /// Addresses (with the storage slots) whose post-state is compared across engines.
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
    logs: Vec<Log>,
    created: Option<Address>,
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
        logs: result.logs,
        created: result.created_address,
        accounts,
    }
}

/// Executes `fixture` through the revm-based `base-common-evm` reference at `upgrade`.
fn run_revm(fixture: &Fixture, upgrade: BaseUpgrade) -> Outcome {
    run_revm_with(fixture, upgrade, true)
}

/// Executes `fixture` through revm, optionally with balance checks disabled (simulation).
fn run_revm_with(fixture: &Fixture, upgrade: BaseUpgrade, balance_check: bool) -> Outcome {
    let mut db = RevmDb::default();
    for seed in &fixture.seed {
        let mut info =
            RevmAccountInfo { balance: seed.balance, nonce: seed.nonce, ..Default::default() };
        if !seed.code.is_empty() {
            info.code = Some(RevmBytecode::new_legacy(Bytes::from(seed.code.clone())));
        }
        db.insert_account_info(seed.address, info);
    }
    let ctx = Context::base()
        .with_db(db)
        .with_chain(L1BlockInfo {
            l2_block: Some(U256::ZERO),
            operator_fee_scalar: Some(U256::ZERO),
            operator_fee_constant: Some(U256::ZERO),
            ..Default::default()
        })
        .with_cfg({
            let mut cfg = CfgEnv::new_with_spec(RevmBaseSpecId::new(upgrade));
            cfg.disable_balance_check = !balance_check;
            cfg
        });
    let mut evm = ctx.build_base();

    let kind = match fixture.to {
        TxKind::Call(address) => RevmTxKind::Call(address),
        TxKind::Create => RevmTxKind::Create,
    };
    let mut builder = BaseTransaction::builder()
        .base(
            TxEnv::builder()
                .caller(SENDER)
                .kind(kind)
                .gas_limit(fixture.gas_limit)
                .value(fixture.value)
                .data(Bytes::from(fixture.input.clone())),
        )
        .source_hash(SOURCE_HASH)
        .mint(fixture.mint);
    if fixture.is_system {
        builder = builder.is_system_transaction();
    }
    let tx = builder.build_fill();

    let ResultAndState { result, state } = evm.transact(tx).unwrap();

    let created = match &result {
        ExecutionResult::Success { output: Output::Create(_, address), .. } => *address,
        _ => None,
    };
    let mut accounts = BTreeMap::new();
    for (address, slots) in &fixture.compare {
        let account = state.get(address);
        let mut storage = BTreeMap::new();
        for slot in slots {
            let value = account
                .and_then(|a| a.storage.get(slot))
                .map(|s| s.present_value())
                .unwrap_or_default();
            storage.insert(*slot, value);
        }
        // revm's state holds only the accounts the transaction touched; an untouched account
        // keeps its seeded (or empty) pre-state.
        let (balance, nonce, code_hash) = account
            .map(|account| (account.info.balance, account.info.nonce, account.info.code_hash))
            .or_else(|| {
                let seed = fixture.seed.iter().find(|seed| seed.address == *address)?;
                Some((seed.balance, seed.nonce, keccak256(&seed.code)))
            })
            .unwrap_or_default();
        accounts.insert(
            *address,
            AccountState { balance, nonce, code_hash: norm_code_hash(code_hash), storage },
        );
    }

    Outcome {
        success: result.is_success(),
        gas_used: result.tx_gas_used(),
        logs: result.logs().to_vec(),
        created,
        accounts,
    }
}

/// Asserts the two engines produce identical outcomes for `fixture` at every fork in [`forks`].
fn assert_parity(fixture: Fixture) {
    for upgrade in forks() {
        let evm2 = run_evm2(&fixture, upgrade);
        let revm = run_revm(&fixture, upgrade);
        assert_eq!(evm2, revm, "evm2 and revm deposit outcomes diverged at {upgrade:?}");
    }
}

#[test]
fn parity_mint_only_to_eoa() {
    assert_parity(Fixture {
        seed: vec![],
        to: TxKind::Call(Address::repeat_byte(0x22)),
        mint: 1_000,
        value: U256::ZERO,
        gas_limit: 100_000,
        input: vec![],
        is_system: false,
        compare: vec![(SENDER, vec![]), (Address::repeat_byte(0x22), vec![])],
    });
}

#[test]
fn parity_mint_and_value_transfer() {
    assert_parity(Fixture {
        seed: vec![],
        to: TxKind::Call(Address::repeat_byte(0x22)),
        mint: 1_000,
        value: U256::from(300),
        gas_limit: 100_000,
        input: vec![],
        is_system: false,
        compare: vec![(SENDER, vec![]), (Address::repeat_byte(0x22), vec![])],
    });
}

#[test]
fn parity_call_contract_with_sstore() {
    // Runtime code: PUSH1 0x2a, PUSH1 0x00, SSTORE, STOP  (stores 42 at slot 0).
    let target = Address::repeat_byte(0x33);
    assert_parity(Fixture {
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
    });
}

#[test]
fn parity_deposit_sender_is_warm() {
    // Runtime code: CALLER, EXTCODESIZE, POP, STOP. A cold sender would cost 2,500 extra gas.
    let target = Address::repeat_byte(0x34);
    assert_parity(Fixture {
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
    });
}

/// With balance checks disabled (simulation), revm lifts the depositor to at least `value`, so
/// an unfunded value transfer succeeds instead of failing. A deposit that then fails (a system
/// transaction, too little intrinsic gas, or a halt) keeps only its mint and nonce bump, not the
/// lift.
#[test]
fn parity_balance_check_disabled_lifts_depositor_to_value() {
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
        for upgrade in forks() {
            let evm2 = run_evm2_with(fixture, upgrade, false);
            let revm = run_revm_with(fixture, upgrade, false);
            assert_eq!(evm2, revm, "{name} deposit outcomes diverged at {upgrade:?}");
        }
    }
}

#[test]
fn parity_create_deposit() {
    // Init code: PUSH1 0x00, PUSH1 0x00, RETURN  (deploys empty runtime code, succeeds).
    assert_parity(Fixture {
        seed: vec![],
        to: TxKind::Create,
        mint: 1_000,
        value: U256::ZERO,
        gas_limit: 200_000,
        input: vec![0x60, 0x00, 0x60, 0x00, 0xf3],
        is_system: false,
        compare: vec![(SENDER, vec![]), (SENDER.create(0), vec![])],
    });
}

#[test]
fn parity_reverted_deposit() {
    // Init code: PUSH1 0x00, PUSH1 0x00, REVERT.
    assert_parity(Fixture {
        seed: vec![],
        to: TxKind::Create,
        mint: 1_000,
        value: U256::ZERO,
        gas_limit: 200_000,
        input: vec![0x60, 0x00, 0x60, 0x00, 0xfd],
        is_system: false,
        compare: vec![(SENDER, vec![])],
    });
}

#[test]
fn parity_halted_deposit() {
    // Init code: INVALID.
    assert_parity(Fixture {
        seed: vec![],
        to: TxKind::Create,
        mint: 1_000,
        value: U256::ZERO,
        gas_limit: 200_000,
        input: vec![0xfe],
        is_system: false,
        compare: vec![(SENDER, vec![])],
    });
}

#[test]
fn parity_system_transaction() {
    assert_parity(Fixture {
        seed: vec![],
        to: TxKind::Call(Address::repeat_byte(0x22)),
        mint: 1_000,
        value: U256::ZERO,
        gas_limit: 100_000,
        input: vec![],
        is_system: true,
        compare: vec![(SENDER, vec![])],
    });
}

/// A pre-Regolith L1-info deposit: a 150M-gas system transaction into a contract that stores a
/// value and emits a log, standing in for the `L1Block` update. Before Regolith it executes and
/// reports its actual gas; from Regolith it is rejected as a failed deposit charged its gas limit.
#[test]
fn parity_l1_info_system_deposit_executes_only_before_regolith() {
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
    assert_parity(fixture.clone());

    let bedrock = run_evm2(&fixture, BaseUpgrade::Bedrock);
    assert!(bedrock.success);
    assert!(bedrock.gas_used < GAS_LIMIT);
    assert_eq!(bedrock.logs.len(), 1);
    assert_eq!(bedrock.accounts[&l1_block].storage[&U256::ZERO], U256::from(0x2a));

    let regolith = run_evm2(&fixture, BaseUpgrade::Regolith);
    assert!(!regolith.success);
    assert_eq!(regolith.gas_used, GAS_LIMIT);
    assert!(regolith.logs.is_empty());
    assert_eq!(regolith.accounts[&l1_block].storage[&U256::ZERO], U256::ZERO);
}

#[test]
fn parity_halted_call_with_value_rolls_back_transfer() {
    // Call a target whose code is `INVALID` (0xfe) with a nonzero value: both engines must
    // transfer the value, halt, then roll the transfer back — leaving the value with the sender
    // (mint kept) and nothing at the target. This is the authoritative cross-engine proof of the
    // value-rollback path that the zero-value halt/revert fixtures don't exercise.
    let target = Address::repeat_byte(0x44);
    assert_parity(Fixture {
        seed: vec![Seed { address: target, balance: U256::ZERO, nonce: 0, code: vec![0xfe] }],
        to: TxKind::Call(target),
        mint: 1_000,
        value: U256::from(500),
        gas_limit: 200_000,
        input: vec![],
        is_system: false,
        compare: vec![(SENDER, vec![]), (target, vec![])],
    });
}

#[test]
fn parity_value_exceeding_post_mint_balance_charges_full_gas_limit() {
    // The sender holds only the 1_000 minted wei but sends 5_000. The OP-stack treats the failed
    // top-level transfer as a failed deposit charged the full gas limit, for calls and creates.
    let target = Address::repeat_byte(0x66);
    assert_parity(Fixture {
        seed: vec![],
        to: TxKind::Call(target),
        mint: 1_000,
        value: U256::from(5_000),
        gas_limit: 200_000,
        input: vec![],
        is_system: false,
        compare: vec![(SENDER, vec![]), (target, vec![])],
    });
    assert_parity(Fixture {
        seed: vec![],
        to: TxKind::Create,
        mint: 1_000,
        value: U256::from(5_000),
        gas_limit: 200_000,
        input: vec![0x60, 0x00, 0x60, 0x00, 0xf3],
        is_system: false,
        compare: vec![(SENDER, vec![]), (SENDER.create(0), vec![])],
    });
}

#[test]
fn parity_warm_account_access() {
    // The called contract runs `EXTCODESIZE(0x1)` — an account access whose EIP-2929 warm/cold
    // gas only agrees with the reference if the deposit handler pre-warms the same base set
    // (sender, coinbase, destination, precompiles) that the standard handlers do. This is the
    // account-warmth gas path the value-transfer/SSTORE fixtures never exercise.
    let target = Address::repeat_byte(0x55);
    assert_parity(Fixture {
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
    });
}

/// Calldata of 1,000 non-zero bytes: 37,000 intrinsic gas but a 61,000 EIP-7623 calldata floor
/// from Isthmus (Prague) onwards.
fn calldata_heavy_input() -> Vec<u8> {
    vec![0x01; 1_000]
}

#[test]
fn parity_calldata_heavy_deposit_pays_the_calldata_floor() {
    assert_parity(Fixture {
        seed: vec![],
        to: TxKind::Call(Address::repeat_byte(0x22)),
        mint: 1_000,
        value: U256::ZERO,
        gas_limit: 100_000,
        input: calldata_heavy_input(),
        is_system: false,
        compare: vec![(SENDER, vec![]), (Address::repeat_byte(0x22), vec![])],
    });
}

#[test]
fn parity_deposit_below_the_calldata_floor_fails() {
    assert_parity(Fixture {
        seed: vec![],
        to: TxKind::Call(Address::repeat_byte(0x22)),
        mint: 1_000,
        value: U256::ZERO,
        gas_limit: 50_000,
        input: calldata_heavy_input(),
        is_system: false,
        compare: vec![(SENDER, vec![]), (Address::repeat_byte(0x22), vec![])],
    });
}

#[test]
fn parity_deposit_above_eip7825_cap_uses_full_execution_gas() {
    // Deposits are exempt from the EIP-7825 cap. `GAS PUSH1 0 SSTORE` records
    // the gas the top-level frame sees in slot 0.
    let target = Address::repeat_byte(0x22);
    assert_parity(Fixture {
        seed: vec![Seed {
            address: target,
            balance: U256::ZERO,
            nonce: 1,
            code: vec![0x5a, 0x60, 0x00, 0x55],
        }],
        to: TxKind::Call(target),
        mint: 0,
        value: U256::ZERO,
        gas_limit: 20_000_000,
        input: vec![],
        is_system: false,
        compare: vec![(SENDER, vec![]), (target, vec![U256::ZERO])],
    });
}
