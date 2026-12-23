//! Integration tests for enshrined Base transaction (type `0x79`) execution on `base-common-evm2`.
//!
//! [`TxBaseHandler`]: base_common_evm2::TxBaseHandler

use std::collections::{BTreeMap, BTreeSet};

use alloy_consensus::transaction::Recovered;
use alloy_eips::Encodable2718;
use alloy_primitives::{Address, B256, Bytes, Log, U256, address, keccak256};
use base_common_consensus::{
    AccountChange, BaseReceipt, BaseTxEnvelope as ConsensusEnvelope, Call, Delegation, Predeploys,
    TxBase, TxBaseConstants, TxBaseSigned,
};
use base_common_evm2::{
    BaseBlockExecutionCtx, BaseBlockExecutor, BaseEvmTypes, BaseSpecId, BaseTxEnvelope, L1Block,
    TxBaseSimulation, TxBaseSimulationMode,
};
use base_common_genesis::BaseUpgrade;
use evm2::{
    Evm, EvmFeatures, ExecutionConfig, Version, bytecode::Bytecode as Evm2Bytecode, env::BlockEnv,
    evm::InMemoryDB, registry::HandlerError,
};
use k256::ecdsa::SigningKey;

const UPGRADE: BaseUpgrade = BaseUpgrade::Everest;
const CHAIN_ID: u64 = 8453;
const NOW: u64 = 1_000;
const BASE_FEE: u64 = 1_000_000_000;
const COINBASE: Address = address!("0x00000000000000000000000000000000000000bb");
const STOP: Address = address!("0x00000000000000000000000000000000000000c1");
const REVERT: Address = address!("0x00000000000000000000000000000000000000c2");
const INVALID: Address = address!("0x00000000000000000000000000000000000000c3");
/// Stores its first calldata word in slot 0.
const STORE: Address = address!("0x00000000000000000000000000000000000000c4");
/// Emits a log, so a delegated sender's call shows it ran the delegate's code.
const LOGGER: Address = address!("0x00000000000000000000000000000000000000c5");

const fn contracts() -> [(Address, Bytes); 5] {
    [
        (STOP, Bytes::from_static(&[0x00])),
        (REVERT, Bytes::from_static(&[0x60, 0x00, 0x60, 0x00, 0xfd])),
        (INVALID, Bytes::from_static(&[0xfe])),
        // PUSH1 0 CALLDATALOAD PUSH1 0 SSTORE STOP
        (STORE, Bytes::from_static(&[0x60, 0x00, 0x35, 0x60, 0x00, 0x55, 0x00])),
        // PUSH1 0 PUSH1 0 LOG0 STOP
        (LOGGER, Bytes::from_static(&[0x60, 0x00, 0x60, 0x00, 0xa0, 0x00])),
    ]
}

/// Nonzero L1 data-fee and operator-fee parameters, read from the `L1Block` predeploy by both
/// engines.
fn l1_block_storage() -> [(U256, U256); 4] {
    let mut scalars = [0u8; 32];
    scalars[L1Block::BASE_FEE_SCALAR_OFFSET..][..4].copy_from_slice(&1_000u32.to_be_bytes());
    scalars[L1Block::BLOB_BASE_FEE_SCALAR_OFFSET..][..4].copy_from_slice(&500u32.to_be_bytes());
    let mut operator = [0u8; 32];
    operator[L1Block::OPERATOR_FEE_SCALAR_OFFSET..][..4].copy_from_slice(&2_000u32.to_be_bytes());
    [
        (L1Block::L1_BASE_FEE_SLOT, U256::from(1_000_000_000u64)),
        (L1Block::ECOTONE_L1_FEE_SCALARS_SLOT, U256::from_be_bytes(scalars)),
        (L1Block::ECOTONE_L1_BLOB_BASE_FEE_SLOT, U256::from(10)),
        (L1Block::OPERATOR_FEE_SCALARS_SLOT, U256::from_be_bytes(operator)),
    ]
}

fn signing_key(byte: u8) -> SigningKey {
    SigningKey::from_slice(&[byte; 32]).unwrap()
}

fn eoa_address(key: &SigningKey) -> Address {
    let point = key.verifying_key().to_encoded_point(false);
    Address::from_slice(&keccak256(&point.as_bytes()[1..])[12..])
}

/// 65-byte `r || s || v` signature over `hash`.
fn eoa_sig(key: &SigningKey, hash: B256) -> Bytes {
    let (signature, recid) = key.sign_prehash_recoverable(hash.as_slice()).unwrap();
    let mut out = signature.to_bytes().to_vec();
    out.push(recid.to_byte() + 27);
    Bytes::from(out)
}

const fn call(to: Address) -> Call {
    Call { to, value: U256::ZERO, data: Bytes::new() }
}

fn store(word: u8) -> Call {
    Call { data: Bytes::from(U256::from(word).to_be_bytes_vec()), ..call(STORE) }
}

/// A Base transaction case: its body, and whether a separate payer sponsors it.
#[derive(Debug, Clone)]
struct Case {
    name: &'static str,
    tx: TxBase,
    sponsored: bool,
}

impl Case {
    fn new(name: &'static str, calls: Vec<Vec<Call>>) -> Self {
        let tx = TxBase {
            chain_id: CHAIN_ID,
            max_priority_fee_per_gas: 1_000_000_000,
            max_fee_per_gas: 5_000_000_000,
            gas_limit: 1_000_000,
            calls,
            ..Default::default()
        };
        Self { name, tx, sponsored: false }
    }

    const fn sponsored(mut self) -> Self {
        self.sponsored = true;
        self
    }

    fn sender_key() -> SigningKey {
        signing_key(0x78)
    }

    fn payer_key() -> SigningKey {
        signing_key(0x79)
    }

    /// The signed transaction and its actors: `(signed, sender, payer)`.
    fn signed(&self) -> (TxBaseSigned, Address, Address) {
        let sender = eoa_address(&Self::sender_key());
        let mut tx = self.tx.clone();
        let payer = if self.sponsored { eoa_address(&Self::payer_key()) } else { sender };
        if self.sponsored {
            // An open payer authorizes with a plain EOA signature, recovered to `payer`.
            tx.payer = Some(TxBaseConstants::OPEN_PAYER);
        }
        let sender_auth = eoa_sig(&Self::sender_key(), tx.sender_signature_hash());
        let payer_auth = if self.sponsored {
            eoa_sig(&Self::payer_key(), tx.payer_signature_hash(sender))
        } else {
            Bytes::new()
        };
        (TxBaseSigned::new(tx, sender_auth, payer_auth), sender, payer)
    }
}

/// How the transaction is executed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Included, with fee charging on or off (`eth_call` of a signed transaction).
    Verified { fee_charge: bool },
    /// A read-only `eth_call` simulation.
    Call,
    /// A read-only `eth_estimateGas` simulation.
    Estimate,
}

impl Mode {
    const ALL: [Self; 4] = [
        Self::Verified { fee_charge: true },
        Self::Verified { fee_charge: false },
        Self::Call,
        Self::Estimate,
    ];

    const fn fee_charge(self) -> bool {
        matches!(self, Self::Verified { fee_charge: true })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct AccountState {
    balance: U256,
    nonce: u64,
    code_hash: B256,
    storage: BTreeMap<U256, U256>,
}

#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    success: bool,
    gas_used: u64,
    metered_gas_used: Option<u64>,
    /// The phases an included transaction committed, which its receipt reports.
    committed_phases: Option<u64>,
    output: Bytes,
    logs: Vec<Log>,
    accounts: BTreeMap<Address, AccountState>,
}

/// The accounts and slots compared after the transaction.
type Watched = BTreeMap<Address, BTreeSet<U256>>;

/// Normalizes an empty/zero code hash to the canonical empty-code keccak.
fn norm_code_hash(hash: B256) -> B256 {
    if hash == B256::ZERO { keccak256([]) } else { hash }
}

/// The pre-state both engines start from: the funded payer (the sender when self-paid), the
/// contracts, and the `L1Block` fee parameters.
fn funded(payer: Address) -> (Address, U256) {
    (payer, U256::from(10u128.pow(18)))
}

fn encoded(signed: &TxBaseSigned) -> Bytes {
    ConsensusEnvelope::Base(signed.clone()).encoded_2718().into()
}

/// An evm2 instance with the pre-state, block, and precompiles configured for `mode`.
fn build_evm2(payer: Address, mode: Mode) -> Evm<'static, BaseEvmTypes> {
    build_evm2_funded(&[funded(payer)], mode)
}

/// Like [`build_evm2`], with each of `funded` holding its balance.
fn build_evm2_funded(funded: &[(Address, U256)], mode: Mode) -> Evm<'static, BaseEvmTypes> {
    let accounts: Vec<_> = funded
        .iter()
        .map(|(address, balance)| {
            (*address, evm2::AccountInfo { balance: *balance, ..Default::default() })
        })
        .collect();
    build_evm2_with_accounts(&accounts, mode)
}

/// Like [`build_evm2_funded`], seeding arbitrary account metadata for each entry in `accounts`.
fn build_evm2_with_accounts(
    accounts: &[(Address, evm2::AccountInfo)],
    mode: Mode,
) -> Evm<'static, BaseEvmTypes> {
    let mut db = InMemoryDB::default();
    for (address, info) in accounts {
        db.insert_account_info(address, info.clone());
    }
    for (address, code) in contracts() {
        let code = Some(Evm2Bytecode::new_legacy(code));
        db.insert_account_info(&address, evm2::AccountInfo { code, ..Default::default() });
    }
    for (slot, value) in l1_block_storage() {
        db.insert_account_storage(&Predeploys::L1_BLOCK_INFO, &slot, &value);
    }
    let spec = BaseSpecId::new(UPGRADE);
    let mut version = Version::new(spec.into());
    version.chain_id = CHAIN_ID;
    version.features.set(EvmFeatures::FEE_CHARGE, mode.fee_charge());
    let block = BlockEnv::<BaseEvmTypes> {
        number: U256::from(1),
        timestamp: U256::from(NOW),
        basefee: U256::from(BASE_FEE),
        beneficiary: COINBASE,
        ..Default::default()
    };
    Evm::new_with_execution_config(
        ExecutionConfig::for_spec_and_version(spec, version),
        spec,
        block,
        BaseEvmTypes::tx_registry(spec),
        db,
        BaseEvmTypes::native_precompiles(spec, None),
    )
}

/// Runs `case` in `mode` through evm2, reading back the `watched` accounts and slots.
fn run_evm2(case: &Case, mode: Mode, watched: &Watched) -> Option<Outcome> {
    let (signed, sender, payer) = case.signed();
    let mut evm = build_evm2(payer, mode);
    let simulation = |mode| TxBaseSimulation { mode, unsigned_open_payer: None };
    let envelope = match mode {
        Mode::Verified { .. } => BaseTxEnvelope::base_tx(signed.clone(), encoded(&signed)),
        Mode::Call => BaseTxEnvelope::base_tx_simulation(
            signed.clone(),
            encoded(&signed),
            simulation(TxBaseSimulationMode::Call),
        ),
        Mode::Estimate => BaseTxEnvelope::base_tx_simulation(
            signed.clone(),
            encoded(&signed),
            simulation(TxBaseSimulationMode::Estimate),
        ),
    };
    let result = evm.transact(&Recovered::new_unchecked(envelope, sender)).ok()?.commit();

    let accounts = watched
        .iter()
        .map(|(address, slots)| {
            let info = evm.state_mut().account_info_untracked(address).unwrap().unwrap_or_default();
            let storage = slots
                .iter()
                .map(|slot| (*slot, evm.state_mut().storage_slot_untracked(address, slot).unwrap()))
                .collect();
            let state = AccountState {
                balance: info.balance,
                nonce: info.nonce,
                code_hash: norm_code_hash(info.code_hash),
                storage,
            };
            (*address, state)
        })
        .collect();

    Some(Outcome {
        success: result.status,
        gas_used: result.tx_gas_used(),
        metered_gas_used: result.ext.metered_gas_used,
        committed_phases: matches!(mode, Mode::Verified { .. })
            .then_some(result.ext.base_tx_committed_phases)
            .flatten(),
        output: result.output,
        logs: result.logs,
        accounts,
    })
}

#[test]
fn base_tx_execution_across_modes() {
    let sender = eoa_address(&Case::sender_key());
    let mut two_d_nonce = Case::new("2D nonce", vec![vec![call(STOP)]]);
    two_d_nonce.tx.nonce_key = U256::from(7);
    let mut delegation = Case::new("EIP-7702 delegation", vec![vec![call(sender)]]);
    delegation.tx.account_changes = vec![AccountChange::Delegation(Delegation { target: LOGGER })];
    let cases = [
        (Case::new("success", vec![vec![call(STOP)]]), true, 1, None, 0),
        (Case::new("sponsored success", vec![vec![call(STOP)]]).sponsored(), true, 1, None, 0),
        // Phase 0's write and log survive; phase 1's write rolls back with its revert.
        (
            Case::new(
                "phase revert",
                vec![vec![store(1), call(LOGGER)], vec![store(2), call(REVERT)]],
            ),
            false,
            1,
            Some(U256::from(1)),
            1,
        ),
        (Case::new("halt", vec![vec![call(INVALID)]]), false, 0, None, 0),
        // The sponsored sender holds no ether, so the transfer fails in the frame (OutOfFunds).
        (
            Case::new(
                "unaffordable value",
                vec![vec![Call { value: U256::from(1), ..call(STOP) }], vec![call(STOP)]],
            )
            .sponsored(),
            false,
            0,
            None,
            0,
        ),
        // Slot 0 goes 0 -> 1 -> 0 across two calls of one phase, earning the restore refund.
        (
            Case::new("cross-call refund", vec![vec![store(1), store(0)]]),
            true,
            1,
            Some(U256::ZERO),
            0,
        ),
        (two_d_nonce, true, 1, None, 0),
        (delegation, true, 1, None, 1),
    ];

    for (case, expected_success, expected_phases, expected_slot0, expected_logs) in &cases {
        let (_, sender, payer) = case.signed();
        for mode in Mode::ALL {
            let mut watched: Watched = [sender, payer, COINBASE, STOP, STORE]
                .into_iter()
                .chain([
                    Predeploys::BASE_FEE_VAULT,
                    Predeploys::L1_FEE_VAULT,
                    Predeploys::OPERATOR_FEE_VAULT,
                ])
                .map(|address| (address, BTreeSet::new()))
                .collect();
            // Slot 0 of STORE also shows a simulation's writes rolling back.
            watched.entry(STORE).or_default().insert(U256::ZERO);
            let outcome = run_evm2(case, mode, &watched)
                .unwrap_or_else(|| panic!("{} must execute on evm2 in {mode:?}", case.name));
            assert_eq!(outcome.success, *expected_success, "{} in {mode:?}", case.name);
            assert_eq!(outcome.logs.len(), *expected_logs, "{} logs in {mode:?}", case.name);
            assert_eq!(outcome.output, Bytes::new(), "{} output in {mode:?}", case.name);
            assert!(outcome.gas_used > 0, "{} gas_used in {mode:?}", case.name);

            let (_, initial_payer_balance) = funded(payer);
            let expected_nonce = u64::from(case.tx.nonce_key.is_zero());

            match mode {
                Mode::Verified { fee_charge: true } => {
                    // Under Everest gas-limit billing, verified fee-charged txs bill the full
                    // reserved gas budget: `gas_limit` plus the open-EOA payer auth cost (5,100 =
                    // K1_AUTH_COST = 3,000 ecrecover + 2,100 cold SLOAD) when sponsored.
                    let expected_gas_used =
                        case.tx.gas_limit + if case.sponsored { 5_100 } else { 0 };
                    assert_eq!(outcome.gas_used, expected_gas_used, "{} billed gas", case.name);
                    if case.name == "success" {
                        // AA_BASE_COST (12,000) + K1_AUTH_COST (5,100) + COLD_ACCOUNT_ACCESS
                        // (2,600) + intrinsic calldata tokens (550).
                        assert_eq!(outcome.metered_gas_used, Some(20_250), "success metered_gas");
                    } else if case.name == "sponsored success" {
                        // Adds K1_AUTH_COST (5,100) + COLD_ACCOUNT_ACCESS (2,600) for the payer.
                        assert_eq!(
                            outcome.metered_gas_used,
                            Some(27_950),
                            "sponsored success metered_gas"
                        );
                    }

                    let (signed, _, _) = case.signed();
                    let storage: BTreeMap<U256, U256> = l1_block_storage().into_iter().collect();
                    let params = L1Block::read_fee_params(UPGRADE, |slot| {
                        Ok::<_, std::convert::Infallible>(
                            storage.get(&slot).copied().unwrap_or_default(),
                        )
                    })
                    .unwrap();
                    let enveloped = encoded(&signed);
                    let expected_l1_fee = params.calculate_tx_l1_cost(&enveloped, UPGRADE);
                    let expected_operator_fee = params.operator_fee_charge(
                        &enveloped,
                        U256::from(outcome.gas_used),
                        UPGRADE,
                    );
                    let expected_base_fee = U256::from(outcome.gas_used) * U256::from(BASE_FEE);
                    let expected_coinbase =
                        U256::from(outcome.gas_used) * U256::from(case.tx.max_priority_fee_per_gas);
                    let expected_total_fee = expected_base_fee
                        + expected_coinbase
                        + expected_l1_fee
                        + expected_operator_fee;

                    assert_eq!(
                        outcome.accounts[&COINBASE].balance, expected_coinbase,
                        "{} coinbase balance",
                        case.name
                    );
                    assert_eq!(
                        outcome.accounts[&Predeploys::BASE_FEE_VAULT].balance,
                        expected_base_fee,
                        "{} base fee vault balance",
                        case.name
                    );
                    assert_eq!(
                        outcome.accounts[&Predeploys::L1_FEE_VAULT].balance,
                        expected_l1_fee,
                        "{} l1 fee vault balance",
                        case.name
                    );
                    assert_eq!(
                        outcome.accounts[&Predeploys::OPERATOR_FEE_VAULT].balance,
                        expected_operator_fee,
                        "{} operator fee vault balance",
                        case.name
                    );
                    assert_eq!(
                        outcome.accounts[&payer].balance,
                        initial_payer_balance - expected_total_fee,
                        "{} payer balance",
                        case.name
                    );
                    if case.sponsored {
                        assert_eq!(
                            outcome.accounts[&sender].balance,
                            U256::ZERO,
                            "{} sponsored sender must not be charged",
                            case.name
                        );
                    }
                    assert_eq!(
                        outcome.accounts[&sender].nonce, expected_nonce,
                        "{} sender nonce",
                        case.name
                    );
                }
                Mode::Verified { fee_charge: false } => {
                    assert_eq!(outcome.accounts[&COINBASE].balance, U256::ZERO);
                    assert_eq!(outcome.accounts[&Predeploys::BASE_FEE_VAULT].balance, U256::ZERO);
                    assert_eq!(outcome.accounts[&Predeploys::L1_FEE_VAULT].balance, U256::ZERO);
                    assert_eq!(
                        outcome.accounts[&Predeploys::OPERATOR_FEE_VAULT].balance,
                        U256::ZERO
                    );
                    assert_eq!(outcome.accounts[&payer].balance, initial_payer_balance);
                    assert_eq!(outcome.accounts[&sender].nonce, expected_nonce);
                }
                Mode::Call | Mode::Estimate => {
                    assert_eq!(outcome.accounts[&COINBASE].balance, U256::ZERO);
                    assert_eq!(outcome.accounts[&Predeploys::BASE_FEE_VAULT].balance, U256::ZERO);
                    assert_eq!(outcome.accounts[&Predeploys::L1_FEE_VAULT].balance, U256::ZERO);
                    assert_eq!(
                        outcome.accounts[&Predeploys::OPERATOR_FEE_VAULT].balance,
                        U256::ZERO
                    );
                    assert_eq!(outcome.accounts[&payer].balance, initial_payer_balance);
                    // Simulation rolls back nonce bumps as well as storage writes.
                    assert_eq!(outcome.accounts[&sender].nonce, 0);
                }
            }

            if matches!(mode, Mode::Verified { .. }) {
                assert_eq!(
                    outcome.committed_phases,
                    Some(*expected_phases),
                    "{} committed_phases in {mode:?}",
                    case.name
                );
                if let Some(expected) = expected_slot0 {
                    assert_eq!(
                        outcome.accounts[&STORE].storage[&U256::ZERO],
                        *expected,
                        "{} STORE[0] in {mode:?}",
                        case.name
                    );
                }
            } else {
                // Simulations must not persist storage writes to the underlying DB.
                assert_eq!(
                    outcome.accounts[&STORE].storage[&U256::ZERO],
                    U256::ZERO,
                    "{} simulation leaked STORE[0] in {mode:?}",
                    case.name
                );
            }
        }
    }
}

/// `eth_simulateV1` passes a Base transaction with an empty envelope. With fee charging on, the
/// block executor prices it from the fallback bytes exactly as the signed envelope (exercised by
/// [`base_tx_execution_across_modes`]). The committed transaction's receipt reports its committed
/// phases.
#[test]
fn empty_envelope_is_priced_from_da_fallback() {
    let case = Case::new("phase revert", vec![vec![call(STOP)], vec![call(REVERT)]]);
    let (signed, sender, payer) = case.signed();
    let run = |enveloped: Bytes| {
        let evm = build_evm2(payer, Mode::Verified { fee_charge: true });
        let mut executor = BaseBlockExecutor::new(evm, BaseBlockExecutionCtx::default());
        let tx =
            Recovered::new_unchecked(BaseTxEnvelope::base_tx(signed.clone(), enveloped), sender);
        let executed = executor
            .execute_transaction_without_commit_with_da_fallback(&tx, || encoded(&signed).to_vec())
            .expect("tx executes");
        let l1_fee = executed.result.result.ext.l1_fee;
        executor.commit_transaction(executed).expect("tx commits");
        let BaseReceipt::Base(receipt) = &executor.receipts()[0] else {
            panic!("a Base transaction has a Base receipt");
        };
        let committed_phases = receipt.committed_phases;
        let (mut evm, ..) = executor.finish();
        let balances = [payer, Predeploys::L1_FEE_VAULT, Predeploys::OPERATOR_FEE_VAULT]
            .map(|address| evm.read_account_info(&address).unwrap().unwrap_or_default().balance);
        (l1_fee, committed_phases, balances)
    };
    let signed_envelope = run(encoded(&signed));
    assert!(signed_envelope.0 > U256::ZERO, "the signed envelope pays an L1 data fee");
    assert_eq!(signed_envelope.1, 1, "phase 0 commits and phase 1 reverts");
    assert_eq!(
        run(Bytes::new()),
        signed_envelope,
        "the fallback bytes must price the empty envelope"
    );
}

/// A transaction rejected after its pre-call writes leaves no trace, as revm's
/// `discard_transaction_state` guarantees. The sponsored payer covers the pipeline's worst-case
/// gas check but not the L1 and operator fees added by the pre-charge, so the transaction is
/// rejected only after it installed its delegation and bumped the sender's nonce. The sender's
/// next transaction must then see neither.
#[test]
fn rejected_tx_discards_pre_call_writes() {
    let sender = eoa_address(&Case::sender_key());
    let mut rejected = Case::new("unaffordable delegation", vec![vec![call(sender)]]).sponsored();
    // Pricing at the max fee makes the pre-charge's gas part equal the pipeline's check.
    rejected.tx.max_priority_fee_per_gas = 1_000_000_000;
    rejected.tx.max_fee_per_gas = 2_000_000_000;
    rejected.tx.account_changes = vec![AccountChange::Delegation(Delegation { target: LOGGER })];
    let (signed, _, payer) = rejected.signed();
    let envelope = || BaseTxEnvelope::base_tx(signed.clone(), encoded(&signed));
    let mode = Mode::Verified { fee_charge: true };

    // An unfunded payer fails the pipeline's balance check, which reports the worst-case gas.
    let mut evm = build_evm2_funded(&[], mode);
    let Err(HandlerError::InsufficientFunds { fee: required, .. }) =
        evm.transact(&Recovered::new_unchecked(envelope(), sender)).map(|_| ())
    else {
        panic!("an unfunded payer fails the pipeline's balance check");
    };

    let sender_funds = U256::from(10u128.pow(18));
    let mut evm = build_evm2_funded(&[(payer, required), (sender, sender_funds)], mode);
    let error =
        evm.transact(&Recovered::new_unchecked(envelope(), sender)).map(|_| ()).unwrap_err();
    assert!(
        matches!(error, HandlerError::InsufficientFunds { fee, balance } if fee > required && balance == required),
        "the pre-charge must reject the transaction, got {error:?}",
    );
    let info = |evm: &mut Evm<'static, BaseEvmTypes>, address| {
        evm.state_mut().account_info_untracked(&address).unwrap().unwrap_or_default()
    };
    let sender_info = info(&mut evm, sender);
    assert_eq!(sender_info.nonce, 0, "the nonce bump is discarded");
    assert_eq!(norm_code_hash(sender_info.code_hash), keccak256([]), "the delegation is discarded");
    assert_eq!(info(&mut evm, payer).balance, required, "the payer is not charged");

    // The sender's own transaction at the same nonce runs on untouched state: a leaked delegation
    // would run LOGGER and emit a log.
    let (next, ..) = Case::new("next", vec![vec![call(sender)]]).signed();
    let result = evm
        .transact(&Recovered::new_unchecked(
            BaseTxEnvelope::base_tx(next.clone(), encoded(&next)),
            sender,
        ))
        .expect("the next transaction is accepted at nonce 0")
        .commit();
    assert!(result.status);
    assert!(result.logs.is_empty(), "the sender has no delegated code");
    assert_eq!(info(&mut evm, sender).nonce, 1);
}

/// Sponsored Base transactions on 2D and nonce-free channels neither bump the sender's protocol
/// nonce nor debit the sender for fees. `consume_sender_nonce` must still touch the sender so
/// empty senders are pruned under EIP-161 at commit, matching REVM.
#[test]
fn sponsored_tx_touches_sender_on_all_nonce_channels() {
    let sender = eoa_address(&Case::sender_key());
    let payer = eoa_address(&Case::payer_key());
    let balance = U256::from(10u128.pow(18));

    let mode = Mode::Verified { fee_charge: true };
    let payer_info = evm2::AccountInfo { balance, ..Default::default() };
    for nonce_key in [U256::ZERO, U256::from(1u64), TxBaseConstants::NONCE_KEY_MAX] {
        // Empty sender account is pruned under EIP-161 on 2D and nonce-free channels (on the
        // protocol channel its nonce bumps to 1 so it is non-empty).
        let mut empty_case = Case::new("empty sender", vec![vec![call(STOP)]]).sponsored();
        empty_case.tx.nonce_key = nonce_key;
        if nonce_key == TxBaseConstants::NONCE_KEY_MAX {
            empty_case.tx.valid_before = NOW + 10;
        }
        let (signed, ..) = empty_case.signed();
        let mut evm = build_evm2_with_accounts(
            &[(payer, payer_info.clone()), (sender, evm2::AccountInfo::default())],
            mode,
        );
        let result = evm
            .transact(&Recovered::new_unchecked(
                BaseTxEnvelope::base_tx(signed.clone(), encoded(&signed)),
                sender,
            ))
            .expect("empty sender tx executes")
            .commit();
        assert!(result.status, "nonce_key {nonce_key}");
        let sender_after = evm.state_mut().account_info_untracked(&sender).unwrap();
        if nonce_key.is_zero() {
            assert_eq!(sender_after.unwrap().nonce, 1);
        } else {
            assert!(
                sender_after.is_none(),
                "nonce_key {nonce_key}: empty sender must be touched and pruned under EIP-161"
            );
        }
    }
}

#[test]
fn base_tx_warms_coinbase_and_isolates_warmth_across_txs() {
    let sender = eoa_address(&Case::sender_key());
    let balance = U256::from(10u128.pow(18));
    // Probes COINBASE warmth via `COINBASE BALANCE POP STOP` (warm = 100, cold = 2600).
    let probe_coinbase = address!("0x00000000000000000000000000000000000000d1");
    // Probes a cold account (`0x00..d3`) via `PUSH1 0xd3 BALANCE POP STOP`.
    let probe_cold = address!("0x00000000000000000000000000000000000000d2");
    let coinbase_code = Evm2Bytecode::new_raw(Bytes::from_static(&[0x41, 0x31, 0x50, 0x00]));
    let cold_code = Evm2Bytecode::new_raw(Bytes::from_static(&[0x60, 0xd3, 0x31, 0x50, 0x00]));

    let mode = Mode::Verified { fee_charge: false };
    let mut evm = build_evm2_with_accounts(
        &[
            (sender, evm2::AccountInfo { balance, ..Default::default() }),
            (
                probe_coinbase,
                evm2::AccountInfo {
                    code_hash: coinbase_code.hash_slow(),
                    code: Some(coinbase_code),
                    ..Default::default()
                },
            ),
            (
                probe_cold,
                evm2::AccountInfo {
                    code_hash: cold_code.hash_slow(),
                    code: Some(cold_code),
                    ..Default::default()
                },
            ),
        ],
        mode,
    );

    // Two identical calls to `probe_cold` in separate transactions must meter the exact same gas
    // (proving warmth from tx 1 does not leak into tx 2), while `probe_coinbase` stays warm.
    let (tx1, ..) = Case::new("cold1", vec![vec![call(probe_cold)]]).signed();
    let mut c2 = Case::new("cold2", vec![vec![call(probe_cold)]]);
    c2.tx.nonce_sequence = 1;
    let (tx2, ..) = c2.signed();
    let mut c3 = Case::new("coinbase", vec![vec![call(probe_coinbase)]]);
    c3.tx.nonce_sequence = 2;
    let (tx3, ..) = c3.signed();

    let r1 = evm
        .transact(&Recovered::new_unchecked(
            BaseTxEnvelope::base_tx(tx1.clone(), encoded(&tx1)),
            sender,
        ))
        .unwrap()
        .commit();
    let r2 = evm
        .transact(&Recovered::new_unchecked(
            BaseTxEnvelope::base_tx(tx2.clone(), encoded(&tx2)),
            sender,
        ))
        .unwrap()
        .commit();
    let r3 = evm
        .transact(&Recovered::new_unchecked(
            BaseTxEnvelope::base_tx(tx3.clone(), encoded(&tx3)),
            sender,
        ))
        .unwrap()
        .commit();

    assert!(r1.status && r2.status && r3.status);
    assert_eq!(r1.tx_gas_used(), r2.tx_gas_used(), "account warmth must not leak across txs");
    assert!(
        r3.tx_gas_used() + 2_000 < r1.tx_gas_used(),
        "coinbase must be pre-warmed under EIP-3651 (coinbase={} vs cold={})",
        r3.tx_gas_used(),
        r1.tx_gas_used(),
    );
}

#[test]
fn base_tx_estimate_mode_headroom_succeeds_in_call_mode() {
    let sender = eoa_address(&Case::sender_key());
    let balance = U256::from(10u128.pow(18));
    let nested_caller = Address::repeat_byte(0x77);
    // Forward all available gas via `CALL(GAS, STORE, 0, 0, 0, 0, 0)` and revert if the child fails,
    // exercising the 63/64 EIP-150 headroom rule during estimation.
    let mut wrapper_code = vec![
        0x60, 0x00, 0x60, 0x00, // retSize=0, retOffset=0
        0x60, 0x00, 0x60, 0x00, // argsSize=0, argsOffset=0
        0x60, 0x00, // value=0
    ];
    wrapper_code.push(0x73);
    wrapper_code.extend_from_slice(STORE.as_slice());
    wrapper_code.push(0x5a); // GAS
    wrapper_code.push(0xf1); // CALL
    let stop_pc = (wrapper_code.len() + 2 + 1 + 5) as u8;
    wrapper_code.extend_from_slice(&[
        0x60, stop_pc, // PUSH1 stop_pc
        0x57,    // JUMPI
        0x60, 0x00, 0x60, 0x00, 0xfd, // REVERT(0, 0)
        0x5b, // JUMPDEST
        0x00, // STOP
    ]);
    let wrapper_bytecode = Evm2Bytecode::new_legacy(Bytes::from(wrapper_code));

    let mut case = Case::new("estimate_nested", vec![vec![call(nested_caller)]]);
    case.tx.gas_limit = 500_000;
    let (signed, ..) = case.signed();

    let mut evm = build_evm2_with_accounts(
        &[
            (sender, evm2::AccountInfo { balance, ..Default::default() }),
            (
                nested_caller,
                evm2::AccountInfo {
                    code_hash: wrapper_bytecode.hash_slow(),
                    code: Some(wrapper_bytecode),
                    ..Default::default()
                },
            ),
        ],
        Mode::Estimate,
    );
    let raw_call_env = BaseTxEnvelope::base_tx_simulation(
        signed.clone(),
        encoded(&signed),
        TxBaseSimulation { mode: TxBaseSimulationMode::Call, unsigned_open_payer: None },
    );
    let raw_call_res = evm.call_tx(&Recovered::new_unchecked(raw_call_env, sender)).unwrap();
    assert!(raw_call_res.status, "call simulation at high gas limit must succeed");
    let raw_metered_gas = raw_call_res.tx_gas_used();

    let est_env = BaseTxEnvelope::base_tx_simulation(
        signed.clone(),
        encoded(&signed),
        TxBaseSimulation { mode: TxBaseSimulationMode::Estimate, unsigned_open_payer: None },
    );
    let est_res = evm.call_tx(&Recovered::new_unchecked(est_env, sender)).unwrap();
    assert!(est_res.status, "estimate simulation must succeed");
    let estimated_gas = est_res.tx_gas_used();
    assert!(
        estimated_gas > raw_metered_gas && estimated_gas <= 500_000,
        "estimate ({estimated_gas}) must add EIP-150 63/64 headroom above raw metered gas ({raw_metered_gas})",
    );

    // Re-running with `Call` mode at the estimated gas limit must succeed,
    // while running at raw metered gas (without 63/64 headroom) must fail.
    let mut tight_tx = signed.tx().clone();
    tight_tx.gas_limit = estimated_gas;
    let tight_signed = Case { tx: tight_tx, ..Case::new("tight", vec![]) }.signed().0;
    let call_env = BaseTxEnvelope::base_tx_simulation(
        tight_signed.clone(),
        encoded(&tight_signed),
        TxBaseSimulation { mode: TxBaseSimulationMode::Call, unsigned_open_payer: None },
    );
    let call_res = evm.call_tx(&Recovered::new_unchecked(call_env, sender)).unwrap();
    assert!(call_res.status, "call at estimated gas ({estimated_gas}) must succeed");

    let mut under_tx = signed.tx().clone();
    under_tx.gas_limit = raw_metered_gas;
    let under_signed = Case { tx: under_tx, ..Case::new("under", vec![]) }.signed().0;
    let under_env = BaseTxEnvelope::base_tx_simulation(
        under_signed.clone(),
        encoded(&under_signed),
        TxBaseSimulation { mode: TxBaseSimulationMode::Call, unsigned_open_payer: None },
    );
    let under_res = evm.call_tx(&Recovered::new_unchecked(under_env, sender));
    assert!(
        under_res.is_err() || !under_res.unwrap().status,
        "call at raw metered gas ({raw_metered_gas}) without EIP-150 headroom must fail",
    );
}

#[test]
fn base_tx_enforces_base_time_millisecond_window() {
    let sender = eoa_address(&Case::sender_key());
    let balance = U256::from(10u128.pow(18));
    let block_ts_secs: u64 = 1_700_000_000;
    let millis_part: u64 = 500;
    let now_ms: u64 = block_ts_secs * 1_000 + millis_part;
    assert!(
        now_ms >= base_common_consensus::TxBaseConstants::TIMESTAMP_MS_THRESHOLD,
        "test timestamp must be in millisecond range (>= TIMESTAMP_MS_THRESHOLD)",
    );

    let mut db = InMemoryDB::default();
    db.insert_account_info(&sender, evm2::AccountInfo { balance, ..Default::default() });
    for (address, code) in contracts() {
        let code = Some(Evm2Bytecode::new_legacy(code));
        db.insert_account_info(&address, evm2::AccountInfo { code, ..Default::default() });
    }
    for (slot, value) in l1_block_storage() {
        db.insert_account_storage(&Predeploys::L1_BLOCK_INFO, &slot, &value);
    }
    db.insert_account_storage(
        &Predeploys::BASE_TIME,
        &base_common_evm2::BaseTime::TIMESTAMP_MILLIS_PART_SLOT,
        &U256::from(millis_part),
    );
    let spec = BaseSpecId::new(UPGRADE);
    let mut version = Version::new(spec.into());
    version.chain_id = CHAIN_ID;
    version.features &= !EvmFeatures::FEE_CHARGE;
    let block = BlockEnv::<BaseEvmTypes> {
        number: U256::from(1),
        timestamp: U256::from(block_ts_secs),
        basefee: U256::from(BASE_FEE),
        beneficiary: COINBASE,
        ..Default::default()
    };
    let mut evm = Evm::new_with_execution_config(
        ExecutionConfig::for_spec_and_version(spec, version),
        spec,
        block,
        BaseEvmTypes::tx_registry(spec),
        db,
        BaseEvmTypes::native_precompiles(spec, None),
    );

    // Exact sub-second millisecond match succeeds (would fail if BaseTime millis_part were ignored).
    let mut in_window = Case::new("in_window", vec![vec![call(STORE)]]);
    in_window.tx.valid_after = now_ms;
    in_window.tx.valid_before = now_ms;
    let (tx_ok, ..) = in_window.signed();
    let ok_res = evm
        .transact(&Recovered::new_unchecked(
            BaseTxEnvelope::base_tx(tx_ok.clone(), encoded(&tx_ok)),
            sender,
        ))
        .unwrap()
        .commit();
    assert!(ok_res.status);

    // 1 ms too early is rejected.
    let mut too_early = Case::new("too_early", vec![vec![call(STORE)]]);
    too_early.tx.nonce_sequence = 1;
    too_early.tx.valid_after = now_ms + 1;
    let (tx_early, ..) = too_early.signed();
    assert!(
        evm.transact(&Recovered::new_unchecked(
            BaseTxEnvelope::base_tx(tx_early.clone(), encoded(&tx_early)),
            sender,
        ))
        .is_err(),
        "tx with valid_after > now_ms ({now_ms}) must be rejected",
    );

    // 1 ms expired is rejected (would succeed if BaseTime millis_part were ignored).
    let mut expired = Case::new("expired", vec![vec![call(STORE)]]);
    expired.tx.nonce_sequence = 1;
    expired.tx.valid_before = now_ms - 1;
    let (tx_expired, ..) = expired.signed();
    assert!(
        evm.transact(&Recovered::new_unchecked(
            BaseTxEnvelope::base_tx(tx_expired.clone(), encoded(&tx_expired)),
            sender,
        ))
        .is_err(),
        "tx with valid_before < now_ms ({now_ms}) must be rejected",
    );
}

#[test]
fn base_tx_db_error_propagates_as_fatal_during_pre_call_and_call() {
    #[derive(Debug)]
    struct FailOnAccountDb {
        inner: InMemoryDB,
        fail_account: Address,
    }

    impl evm2::evm::Database for FailOnAccountDb {
        type Error = std::io::Error;

        fn get_account(
            &mut self,
            address: &Address,
        ) -> Result<Option<evm2::AccountInfo>, Self::Error> {
            if *address == self.fail_account {
                return Err(std::io::Error::other("injected db failure"));
            }
            evm2::evm::Database::get_account(&mut self.inner, address)
                .map_err(|_| std::io::Error::other("infallible"))
        }

        fn get_code_by_hash(
            &mut self,
            code_hash: &alloy_primitives::B256,
        ) -> Result<Evm2Bytecode, Self::Error> {
            evm2::evm::Database::get_code_by_hash(&mut self.inner, code_hash)
                .map_err(|_| std::io::Error::other("infallible"))
        }

        fn get_storage(&mut self, address: &Address, index: &U256) -> Result<U256, Self::Error> {
            if *address == self.fail_account {
                return Err(std::io::Error::other("injected storage failure"));
            }
            evm2::evm::Database::get_storage(&mut self.inner, address, index)
                .map_err(|_| std::io::Error::other("infallible"))
        }

        fn get_block_hash(&mut self, number: &U256) -> Result<alloy_primitives::B256, Self::Error> {
            evm2::evm::Database::get_block_hash(&mut self.inner, number)
                .map_err(|_| std::io::Error::other("infallible"))
        }
    }

    let sender = eoa_address(&Case::sender_key());
    let balance = U256::from(10u128.pow(18));
    let (signed, ..) = Case::new("db_err", vec![vec![call(STORE)]]).signed();

    for fail_account in [sender, STORE] {
        let mut inner = InMemoryDB::default();
        inner.insert_account_info(&sender, evm2::AccountInfo { balance, ..Default::default() });
        for (address, code) in contracts() {
            let code = Some(Evm2Bytecode::new_legacy(code));
            inner.insert_account_info(&address, evm2::AccountInfo { code, ..Default::default() });
        }
        for (slot, value) in l1_block_storage() {
            inner.insert_account_storage(&Predeploys::L1_BLOCK_INFO, &slot, &value);
        }
        let spec = BaseSpecId::new(UPGRADE);
        let mut version = Version::new(spec.into());
        version.chain_id = CHAIN_ID;
        let block = BlockEnv::<BaseEvmTypes> {
            number: U256::from(1),
            timestamp: U256::from(NOW),
            basefee: U256::from(BASE_FEE),
            beneficiary: COINBASE,
            ..Default::default()
        };
        let mut evm = Evm::new_with_execution_config(
            ExecutionConfig::for_spec_and_version(spec, version),
            spec,
            block,
            BaseEvmTypes::tx_registry(spec),
            evm2::evm::Db::new(FailOnAccountDb { inner, fail_account }),
            BaseEvmTypes::native_precompiles(spec, None),
        );

        let err = evm
            .transact(&Recovered::new_unchecked(
                BaseTxEnvelope::base_tx(signed.clone(), encoded(&signed)),
                sender,
            ))
            .expect_err("DB failure must abort tx");
        if fail_account == sender {
            assert!(
                matches!(err, evm2::registry::HandlerError::Fatal(_)),
                "pre-call DB failure on {fail_account} must propagate as Fatal, got {err:?}",
            );
        } else {
            assert!(
                matches!(err, evm2::registry::HandlerError::Database(ref e) if e.is_fatal()),
                "call DB failure on {fail_account} must propagate as fatal Database error, got {err:?}",
            );
        }
    }
}
