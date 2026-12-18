//! Differential parity harness for enshrined Base transaction (type `0x79`) execution.
//!
//! Runs the same signed Base transaction through the `base-common-evm2` [`TxBaseHandler`] and the
//! revm-based `base-common-evm` reference ([`TxBaseExecutor`]), asserting the two engines agree on
//! whether it is accepted, its success, gas used, metered gas, output, and logs, and the post-state
//! (balance, nonce, code hash, and every slot the reference wrote) of each account either engine
//! could touch: the actors, the coinbase, the fee vaults, and everything in the reference's state.
//!
//! Every case runs as an included transaction with fee charging on and off, and as an `eth_call`
//! and `eth_estimateGas` simulation.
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
use base_common_evm::{
    BaseSpecId as RevmBaseSpecId, BaseTransaction, Builder, DefaultBase, MeteredGas,
    TxBaseCommittedPhases, TxBaseExecutionMode, TxBaseExecutor, TxBaseTransactionParts,
};
use base_common_evm2::{
    BaseBlockExecutionCtx, BaseBlockExecutor, BaseEvmTypes, BaseSpecId, BaseTxEnvelope, L1Block,
    TxBaseSimulation, TxBaseSimulationMode,
};
use base_common_genesis::BaseUpgrade;
use evm2::{
    AccountInfo as Evm2AccountInfo, Evm, EvmFeatures, ExecutionConfig, Version,
    bytecode::Bytecode as Evm2Bytecode, env::BlockEnv, evm::InMemoryDB, registry::HandlerError,
};
use k256::ecdsa::SigningKey;
use revm::{
    Database as _, DatabaseCommit,
    context::{BlockEnv as RevmBlockEnv, CfgEnv, Context, TxEnv},
    context_interface::ContextTr,
    database::InMemoryDB as RevmDb,
    inspector::NoOpInspector,
    state::{AccountInfo as RevmAccountInfo, Bytecode as RevmBytecode, EvmState},
};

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

/// Runs `case` in `mode` through the revm reference, returning its outcome and the accounts and
/// slots its state touched.
fn run_revm(case: &Case, mode: Mode, watched: &mut Watched) -> Option<Outcome> {
    let (signed, sender, payer) = case.signed();
    let mut db = RevmDb::default();
    let (funded_address, funding) = funded(payer);
    db.insert_account_info(
        funded_address,
        RevmAccountInfo { balance: funding, ..Default::default() },
    );
    for (address, code) in contracts() {
        db.insert_account_info(
            address,
            RevmAccountInfo::default().with_code(RevmBytecode::new_legacy(code)),
        );
    }
    for (slot, value) in l1_block_storage() {
        db.insert_account_storage(Predeploys::L1_BLOCK_INFO, slot, value).unwrap();
    }
    let mut cfg = CfgEnv::new_with_spec(RevmBaseSpecId::new(UPGRADE)).with_chain_id(CHAIN_ID);
    cfg.disable_fee_charge = !mode.fee_charge();
    let mut evm = Context::base()
        .with_db(db)
        .with_cfg(cfg)
        .with_block(RevmBlockEnv {
            number: U256::from(1),
            timestamp: U256::from(NOW),
            basefee: BASE_FEE,
            beneficiary: COINBASE,
            ..Default::default()
        })
        .build_base()
        .with_inspector(NoOpInspector);

    let inner = signed.tx();
    let mut parts = TxBaseTransactionParts::new(signed.clone());
    parts.mode = match mode {
        Mode::Verified { .. } => TxBaseExecutionMode::Verified,
        Mode::Call => TxBaseExecutionMode::Call,
        Mode::Estimate => TxBaseExecutionMode::Simulate,
    };
    evm.ctx_mut().tx = BaseTransaction {
        base: TxEnv {
            caller: sender,
            gas_limit: inner.gas_limit,
            gas_price: inner.max_fee_per_gas,
            gas_priority_fee: Some(inner.max_priority_fee_per_gas),
            chain_id: Some(inner.chain_id),
            nonce: inner.nonce_sequence,
            ..Default::default()
        },
        enveloped_tx: Some(encoded(&signed)),
        enveloped_tx_fastlz_size: None,
        deposit: Default::default(),
        base_tx: Some(parts),
    };
    let (result, state) = if matches!(mode, Mode::Verified { .. }) {
        let result = TxBaseExecutor::execute(&mut evm);
        (result, evm.ctx_mut().journal_mut().finalize())
    } else {
        (TxBaseExecutor::simulate(&mut evm), EvmState::default())
    };
    let metered_gas_used = MeteredGas::take().map(|metered| metered.gas_used);
    let committed_phases = TxBaseCommittedPhases::take();
    let committed_phases = matches!(mode, Mode::Verified { .. }).then_some(committed_phases);
    let result = result.map_err(|e| eprintln!("revm {}: {e:?}", case.name)).ok()?;

    for (address, account) in &state {
        watched.entry(*address).or_default().extend(account.storage.keys().copied());
    }
    let db = evm.ctx_mut().db_mut();
    db.commit(state);
    let accounts = watched
        .iter()
        .map(|(address, slots)| {
            let info = db.basic(*address).unwrap().unwrap_or_default();
            let storage =
                slots.iter().map(|slot| (*slot, db.storage(*address, *slot).unwrap())).collect();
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
        success: result.is_success(),
        gas_used: result.tx_gas_used(),
        metered_gas_used,
        committed_phases,
        output: result.output().cloned().unwrap_or_default(),
        logs: result.logs().to_vec(),
        accounts,
    })
}

/// An evm2 instance with the same pre-state, block, and precompiles as the revm reference, with
/// fee charging per `mode`.
fn build_evm2(payer: Address, mode: Mode) -> Evm<'static, BaseEvmTypes> {
    build_evm2_funded(&[funded(payer)], mode)
}

/// Like [`build_evm2`], with each of `funded` holding its balance.
fn build_evm2_funded(funded: &[(Address, U256)], mode: Mode) -> Evm<'static, BaseEvmTypes> {
    let mut db = InMemoryDB::default();
    for (address, balance) in funded {
        db.insert_account_info(
            address,
            evm2::AccountInfo { balance: *balance, ..Default::default() },
        );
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
fn base_tx_execution_matches_revm() {
    let sender = eoa_address(&Case::sender_key());
    let mut two_d_nonce = Case::new("2D nonce", vec![vec![call(STOP)]]);
    two_d_nonce.tx.nonce_key = U256::from(7);
    let mut delegation = Case::new("EIP-7702 delegation", vec![vec![call(sender)]]);
    delegation.tx.account_changes = vec![AccountChange::Delegation(Delegation { target: LOGGER })];
    let cases = [
        Case::new("success", vec![vec![call(STOP)]]),
        Case::new("sponsored success", vec![vec![call(STOP)]]).sponsored(),
        // Phase 0's write and log survive; phase 1's write rolls back with its revert.
        Case::new("phase revert", vec![vec![store(1), call(LOGGER)], vec![store(2), call(REVERT)]]),
        Case::new("halt", vec![vec![call(INVALID)]]),
        // The sponsored sender holds no ether, so the transfer fails in the frame (OutOfFunds).
        Case::new(
            "unaffordable value",
            vec![vec![Call { value: U256::from(1), ..call(STOP) }], vec![call(STOP)]],
        )
        .sponsored(),
        // Slot 0 goes 0 -> 1 -> 0 across two calls of one phase, earning the restore refund.
        Case::new("cross-call refund", vec![vec![store(1), store(0)]]),
        two_d_nonce,
        delegation,
    ];

    for case in &cases {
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
            let revm = run_revm(case, mode, &mut watched);
            let evm2 = run_evm2(case, mode, &watched);
            assert!(revm.is_some(), "{} must execute on revm in {mode:?}", case.name);
            assert_eq!(evm2, revm, "{} diverged in {mode:?}", case.name);
        }
    }
}

/// `eth_simulateV1` passes a Base transaction with an empty envelope. With fee charging on, the
/// block executor prices it from the fallback bytes exactly as the signed envelope, which
/// [`base_tx_execution_matches_revm`] checks against revm, and as revm's block executor does. The
/// committed transaction's receipt reports its committed phases.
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

fn build_evm2_with_accounts(
    accounts: &[(Address, Evm2AccountInfo)],
    mode: Mode,
) -> Evm<'static, BaseEvmTypes> {
    let mut db = InMemoryDB::default();
    for (address, info) in accounts {
        db.insert_account_info(address, info.clone());
    }
    for (address, code) in contracts() {
        let code = Some(Evm2Bytecode::new_legacy(code));
        db.insert_account_info(&address, Evm2AccountInfo { code, ..Default::default() });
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

/// Sponsored Base transactions on 2D and nonce-free channels neither bump the sender's protocol
/// nonce nor debit the sender for fees. `consume_sender_nonce` must still touch the sender so
/// EIP-161 empty-account pruning and delegated `SELFDESTRUCT` debits commit on every nonce channel.
#[test]
fn sponsored_tx_touches_sender_on_all_nonce_channels() {
    let sender = eoa_address(&Case::sender_key());
    let payer = eoa_address(&Case::payer_key());
    let destructor = address!("0x00000000000000000000000000000000000000f3");
    let beneficiary = address!("0x00000000000000000000000000000000000000f4");
    let balance = U256::from(10u128.pow(18));

    // `PUSH20 beneficiary; SELFDESTRUCT`
    let mut destruct_code = vec![0x73];
    destruct_code.extend_from_slice(beneficiary.as_slice());
    destruct_code.push(0xff);

    let mode = Mode::Verified { fee_charge: true };
    let payer_info = Evm2AccountInfo { balance, ..Default::default() };
    for nonce_key in [U256::ZERO, U256::from(1u64), TxBaseConstants::NONCE_KEY_MAX] {
        // 1. Empty sender account is pruned under EIP-161 on 2D and nonce-free channels (on the
        //    protocol channel its nonce bumps to 1 so it is non-empty).
        let mut empty_case = Case::new("empty sender", vec![vec![call(STOP)]]).sponsored();
        empty_case.tx.nonce_key = nonce_key;
        if nonce_key == TxBaseConstants::NONCE_KEY_MAX {
            empty_case.tx.valid_before = NOW + 10;
        }
        let (signed, ..) = empty_case.signed();
        let mut evm = build_evm2_with_accounts(
            &[(payer, payer_info.clone()), (sender, Evm2AccountInfo::default())],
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

        // 2. Delegated sender `SELFDESTRUCT` commits both the sender debit and beneficiary credit.
        let mut sd_case = Case::new("sender selfdestruct", vec![vec![call(sender)]]).sponsored();
        sd_case.tx.nonce_key = nonce_key;
        if nonce_key == TxBaseConstants::NONCE_KEY_MAX {
            sd_case.tx.valid_before = NOW + 10;
        }
        let (signed, ..) = sd_case.signed();
        let code = Evm2Bytecode::new_legacy(Bytes::from(destruct_code.clone()));
        let delegation = Evm2Bytecode::new_eip7702(destructor);
        let mut evm = build_evm2_with_accounts(
            &[
                (payer, payer_info.clone()),
                (destructor, Evm2AccountInfo::new(U256::ZERO, 0, code.hash_slow(), Some(code))),
                (
                    sender,
                    Evm2AccountInfo::new(balance, 0, delegation.hash_slow(), Some(delegation)),
                ),
            ],
            mode,
        );
        let result = evm
            .transact(&Recovered::new_unchecked(
                BaseTxEnvelope::base_tx(signed.clone(), encoded(&signed)),
                sender,
            ))
            .expect("selfdestruct tx executes")
            .commit();
        assert!(result.status, "nonce_key {nonce_key}");
        assert_eq!(
            evm.state_mut().account_info_untracked(&sender).unwrap().unwrap_or_default().balance,
            U256::ZERO,
            "nonce_key {nonce_key}: sender debit must commit"
        );
        assert_eq!(
            evm.state_mut()
                .account_info_untracked(&beneficiary)
                .unwrap()
                .unwrap_or_default()
                .balance,
            balance,
            "nonce_key {nonce_key}: beneficiary credit must commit"
        );
    }
}
