//! Block-executor tests for `base-common-evm2`.
//!
//! Runs a block of a deposit followed by a standard EIP-1559 transaction through the
//! [`BaseBlockExecutor`] and asserts the receipts (types, status, cumulative gas, deposit
//! nonce/version) and post-block state.

use alloy_consensus::{TxEip1559, TxEip8141, transaction::Recovered};
use alloy_eips::{
    Encodable2718,
    eip8141::{ApprovalScope, Frame, FrameLimits, FrameMode, FrameStatus, TransactionFees},
};
use alloy_primitives::{Address, B256, Bytes, TxKind, U256};
use base_common_consensus::{BaseReceiptEnvelope, Predeploys, TxDeposit};
use base_common_evm2::{
    BaseBlockExecutionCtx, BaseBlockExecutor, BaseEvmTypes, BaseSpecId, BaseTxEnvelope,
};
use base_common_genesis::BaseUpgrade;
use base_common_l1_fees::L1FeeParams;
use evm2::{
    AccountInfo, Evm, Precompiles,
    bytecode::Bytecode,
    env::BlockEnv,
    ethereum::{TxEnvelope, eip8141::FrameGas},
    evm::InMemoryDB,
    registry::HandlerError,
};

const SENDER: Address = Address::repeat_byte(0x11);
const TARGET: Address = Address::repeat_byte(0x22);
const COINBASE: Address = Address::repeat_byte(0x33);

const fn cumulative_gas(receipt: &BaseReceiptEnvelope) -> u64 {
    match receipt {
        BaseReceiptEnvelope::Deposit(r) => r.receipt.inner.cumulative_gas_used,
        BaseReceiptEnvelope::Eip8141(r) => r.payload().cumulative_gas_used,
        BaseReceiptEnvelope::Legacy(r)
        | BaseReceiptEnvelope::Eip2930(r)
        | BaseReceiptEnvelope::Eip1559(r)
        | BaseReceiptEnvelope::Eip7702(r) => r.receipt.cumulative_gas_used,
    }
}

fn nonce(evm: &mut Evm<'static, BaseEvmTypes>, addr: Address) -> u64 {
    evm.state_mut().account_info_untracked(&addr).unwrap().map(|i| i.nonce).unwrap_or_default()
}

fn balance(evm: &mut Evm<'static, BaseEvmTypes>, addr: Address) -> U256 {
    evm.state_mut().account_info_untracked(&addr).unwrap().map(|i| i.balance).unwrap_or_default()
}

#[test]
fn executes_block_of_deposit_then_standard_tx() {
    let spec = BaseSpecId::new(BaseUpgrade::Ecotone);
    let mut db = InMemoryDB::default();
    db.insert_account_info(
        &SENDER,
        evm2::AccountInfo { balance: U256::from(10u128.pow(18)), nonce: 0, ..Default::default() },
    );
    let block = BlockEnv::<BaseEvmTypes> {
        beneficiary: COINBASE,
        basefee: U256::from(500),
        ext: L1FeeParams {
            l1_base_fee: U256::from(1_000_000_000u64),
            l1_base_fee_scalar: U256::from(1_000u64),
            ..Default::default()
        },
        ..Default::default()
    };
    let evm =
        Evm::new(spec, block, BaseEvmTypes::tx_registry(spec), db, Precompiles::base(spec.into()));
    let mut executor = BaseBlockExecutor::new(evm, BaseBlockExecutionCtx::default());

    // A deposit that mints to the sender, then a standard EIP-1559 transfer from the same sender.
    let deposit = TxDeposit {
        from: SENDER,
        to: TxKind::Call(TARGET),
        mint: 1_000,
        gas_limit: 100_000,
        ..Default::default()
    };
    executor
        .execute_transaction(&Recovered::new_unchecked(BaseTxEnvelope::Deposit(deposit), SENDER))
        .expect("deposit executes");

    let standard = TxEnvelope::Eip1559(TxEip1559 {
        chain_id: 1,
        nonce: 1,
        gas_limit: 100_000,
        max_fee_per_gas: 1_000,
        max_priority_fee_per_gas: 100,
        to: TxKind::Call(TARGET),
        value: U256::from(10),
        input: Bytes::new(),
        access_list: Default::default(),
    });
    let enveloped = Bytes::from(vec![0x02u8; 120]);
    executor
        .execute_transaction(&Recovered::new_unchecked(
            BaseTxEnvelope::standard(standard, enveloped),
            SENDER,
        ))
        .expect("standard tx executes");

    let (mut evm, result, _block_state) = executor.finish();

    // Two receipts, in order, of the expected variants.
    assert_eq!(result.receipts.len(), 2);
    match &result.receipts[0] {
        BaseReceiptEnvelope::Deposit(r) => {
            assert!(r.receipt.inner.status.coerce_status(), "deposit succeeded");
            // Pre-execution sender nonce (0), and Canyon-gated receipt version (Ecotone > Canyon).
            assert_eq!(r.receipt.deposit_nonce, Some(0));
            assert_eq!(r.receipt.deposit_receipt_version, Some(1));
        }
        other => panic!("expected deposit receipt, got {other:?}"),
    }
    assert!(
        matches!(result.receipts[1], BaseReceiptEnvelope::Eip1559(_)),
        "second receipt is EIP-1559"
    );

    // Cumulative gas is monotonic and the block gas equals the last receipt's cumulative gas.
    assert!(cumulative_gas(&result.receipts[0]) < cumulative_gas(&result.receipts[1]));
    assert_eq!(result.gas_used, cumulative_gas(&result.receipts[1]));

    // Both transactions bumped the sender nonce (deposit → 1, standard → 2).
    assert_eq!(nonce(&mut evm, SENDER), 2);
    // The standard transaction's L1 data fee was collected into the vault (the deposit is exempt).
    assert!(balance(&mut evm, Predeploys::L1_FEE_VAULT) > U256::ZERO);
}

/// Builds an executor over a block whose gas limit is `block_gas_limit`, with `SENDER` funded.
fn executor_with_block_gas_limit(
    spec: BaseSpecId,
    block_gas_limit: u64,
) -> BaseBlockExecutor<'static> {
    let mut db = InMemoryDB::default();
    db.insert_account_info(
        &SENDER,
        evm2::AccountInfo { balance: U256::from(10u128.pow(18)), nonce: 0, ..Default::default() },
    );
    let block = BlockEnv::<BaseEvmTypes> {
        beneficiary: COINBASE,
        gas_limit: U256::from(block_gas_limit),
        ..Default::default()
    };
    let evm =
        Evm::new(spec, block, BaseEvmTypes::tx_registry(spec), db, Precompiles::base(spec.into()));
    BaseBlockExecutor::new(evm, BaseBlockExecutionCtx::default())
}

#[test]
fn rejects_standard_tx_over_block_gas_limit() {
    // Block allows 50k gas; the transaction reserves its 100k gas limit.
    let mut executor = executor_with_block_gas_limit(BaseSpecId::new(BaseUpgrade::Ecotone), 50_000);
    let standard = TxEnvelope::Eip1559(TxEip1559 {
        chain_id: 1,
        nonce: 0,
        gas_limit: 100_000,
        max_fee_per_gas: 1_000,
        max_priority_fee_per_gas: 100,
        to: TxKind::Call(TARGET),
        value: U256::ZERO,
        input: Bytes::new(),
        access_list: Default::default(),
    });
    let err = executor
        .execute_transaction(&Recovered::new_unchecked(
            BaseTxEnvelope::standard(standard, Bytes::from(vec![0x02u8; 120])),
            SENDER,
        ))
        .expect_err("tx over the block gas limit is rejected");
    assert!(format!("{err}").contains("more than the block's available gas"), "got: {err}");
}

#[test]
fn rejects_post_regolith_deposit_over_block_gas_limit() {
    // Post-Regolith deposits ARE subject to the block-gas check.
    let mut executor =
        executor_with_block_gas_limit(BaseSpecId::new(BaseUpgrade::Regolith), 50_000);
    let deposit = TxDeposit {
        from: SENDER,
        to: TxKind::Call(TARGET),
        gas_limit: 100_000,
        ..Default::default()
    };
    executor
        .execute_transaction(&Recovered::new_unchecked(BaseTxEnvelope::Deposit(deposit), SENDER))
        .expect_err("post-Regolith deposit over the block gas limit is rejected");
}

/// Builds a Jovian executor with the given block gas limit and DA-footprint gas scalar.
fn jovian_executor(block_gas_limit: u64, da_scalar: u128) -> BaseBlockExecutor<'static> {
    let mut db = InMemoryDB::default();
    db.insert_account_info(
        &SENDER,
        evm2::AccountInfo { balance: U256::from(10u128.pow(18)), nonce: 0, ..Default::default() },
    );
    let block = BlockEnv::<BaseEvmTypes> {
        beneficiary: COINBASE,
        gas_limit: U256::from(block_gas_limit),
        ext: L1FeeParams {
            da_footprint_gas_scalar: Some(U256::from(da_scalar)),
            ..Default::default()
        },
        ..Default::default()
    };
    let spec = BaseSpecId::new(BaseUpgrade::Jovian);
    let evm =
        Evm::new(spec, block, BaseEvmTypes::tx_registry(spec), db, Precompiles::base(spec.into()));
    BaseBlockExecutor::new(evm, BaseBlockExecutionCtx::default())
}

fn jovian_transfer() -> Recovered<BaseTxEnvelope> {
    let standard = TxEnvelope::Eip1559(TxEip1559 {
        chain_id: 1,
        nonce: 0,
        gas_limit: 100_000,
        max_fee_per_gas: 1_000,
        max_priority_fee_per_gas: 100,
        to: TxKind::Call(TARGET),
        value: U256::ZERO,
        input: Bytes::new(),
        access_list: Default::default(),
    });
    Recovered::new_unchecked(
        BaseTxEnvelope::standard(standard, Bytes::from(vec![0x02u8; 120])),
        SENDER,
    )
}

#[test]
fn jovian_rejects_tx_over_da_footprint_budget() {
    // A large DA scalar makes even a minimal transaction's DA footprint exceed the block budget.
    let mut executor = jovian_executor(60_000_000, 1_000_000);
    let err = executor
        .execute_transaction(&jovian_transfer())
        .expect_err("a tx over the block DA footprint budget is rejected");
    assert!(format!("{err}").contains("DA footprint"), "got: {err}");
}

#[test]
fn jovian_accumulates_blob_gas_used() {
    // A modest DA scalar keeps the footprint within budget; it is surfaced as blob_gas_used.
    let mut executor = jovian_executor(60_000_000, 1_000);
    executor.execute_transaction(&jovian_transfer()).expect("tx within DA budget executes");
    let (_evm, result, _) = executor.finish();
    assert!(result.blob_gas_used > 0, "the DA footprint is surfaced as blob_gas_used");
}

#[test]
fn pre_jovian_block_has_no_da_footprint() {
    // Before Jovian, the DA footprint is not metered and blob_gas_used stays zero.
    let mut executor =
        executor_with_block_gas_limit(BaseSpecId::new(BaseUpgrade::Isthmus), 60_000_000);
    executor.execute_transaction(&jovian_transfer()).expect("tx executes");
    let (_evm, result, _) = executor.finish();
    assert_eq!(result.blob_gas_used, 0, "no DA footprint before Jovian");
}

#[test]
fn azul_enforces_eip7825_per_tx_gas_cap() {
    // Azul maps to the Osaka EVM spec, which caps a transaction's gas limit at 2^24 (EIP-7825).
    // The block has ample room, so the block-gas pre-check passes and the standard handler's cap
    // check is what rejects the transaction.
    const OSAKA_TX_GAS_CAP: u64 = 1 << 24;
    let mut executor =
        executor_with_block_gas_limit(BaseSpecId::new(BaseUpgrade::Azul), 60_000_000);
    let standard = TxEnvelope::Eip1559(TxEip1559 {
        chain_id: 1,
        nonce: 0,
        gas_limit: OSAKA_TX_GAS_CAP + 1,
        max_fee_per_gas: 1_000,
        max_priority_fee_per_gas: 100,
        to: TxKind::Call(TARGET),
        value: U256::ZERO,
        input: Bytes::new(),
        access_list: Default::default(),
    });
    executor
        .execute_transaction(&Recovered::new_unchecked(
            BaseTxEnvelope::standard(standard, Bytes::from(vec![0x02u8; 120])),
            SENDER,
        ))
        .expect_err("a standard tx over the Osaka per-tx gas cap is rejected at Azul");
}

#[test]
fn azul_exempts_deposits_from_the_per_tx_gas_cap() {
    // Deposits are funded on L1 and are never subject to the EIP-7825 per-tx gas cap.
    const OSAKA_TX_GAS_CAP: u64 = 1 << 24;
    let mut executor =
        executor_with_block_gas_limit(BaseSpecId::new(BaseUpgrade::Azul), 60_000_000);
    let deposit = TxDeposit {
        from: SENDER,
        to: TxKind::Call(TARGET),
        gas_limit: OSAKA_TX_GAS_CAP + 1,
        ..Default::default()
    };
    executor
        .execute_transaction(&Recovered::new_unchecked(BaseTxEnvelope::Deposit(deposit), SENDER))
        .expect("a deposit over the Osaka per-tx gas cap is exempt");
}

#[test]
fn exempts_pre_regolith_deposit_from_block_gas_limit() {
    // Pre-Regolith (Bedrock) deposits are exempt from the block-gas check.
    let mut executor = executor_with_block_gas_limit(BaseSpecId::new(BaseUpgrade::Bedrock), 50_000);
    let deposit = TxDeposit {
        from: SENDER,
        to: TxKind::Call(TARGET),
        gas_limit: 100_000,
        ..Default::default()
    };
    executor
        .execute_transaction(&Recovered::new_unchecked(BaseTxEnvelope::Deposit(deposit), SENDER))
        .expect("pre-Regolith deposit is exempt from the block gas limit");
}

#[test]
fn everest_reserves_against_both_dimensions_but_bills_receipts_separately() {
    // A deposit funds a new recipient (120 bytes at 1,530 gas per byte). Its
    // 21,000 regular gas is independent of the state reservation.
    let mut executor =
        executor_with_block_gas_limit(BaseSpecId::new(BaseUpgrade::Everest), 383_600);
    let deposit = TxDeposit {
        from: SENDER,
        to: TxKind::Call(TARGET),
        mint: 10,
        value: U256::from(10),
        gas_limit: 250_000,
        ..Default::default()
    };
    executor
        .execute_transaction(&Recovered::new_unchecked(BaseTxEnvelope::Deposit(deposit), SENDER))
        .unwrap();
    let standard = |gas_limit| {
        let tx = TxEnvelope::Eip1559(TxEip1559 {
            chain_id: 1,
            nonce: 1,
            gas_limit,
            max_fee_per_gas: 1_000,
            max_priority_fee_per_gas: 100,
            to: TxKind::Call(TARGET),
            ..Default::default()
        });
        Recovered::new_unchecked(BaseTxEnvelope::standard(tx, Bytes::from(vec![0x02; 120])), SENDER)
    };
    // State capacity binds. The next transfer is billed 200,000 but consumes
    // only 15,000 regular gas; the receipt total may exceed the block limit.
    executor.execute_transaction(&standard(200_001)).unwrap_err();
    executor.execute_transaction(&standard(200_000)).unwrap();
    let (_, result, _) = executor.finish();
    let BaseReceiptEnvelope::Deposit(receipt) = &result.receipts[0] else {
        panic!("missing deposit")
    };
    assert!(receipt.receipt.inner.status.coerce_status());
    let logs = &receipt.receipt.inner.logs;
    assert_eq!(logs.len(), 1, "only the EVM transfer is logged, not the L1 mint");
    assert_eq!(
        logs[0].topics(),
        &[evm2::constants::EIP7708_TRANSFER_TOPIC, SENDER.into_word(), TARGET.into_word()]
    );
    assert_eq!(cumulative_gas(&result.receipts[0]), 204_600);
    assert_eq!(cumulative_gas(&result.receipts[1]), 404_600);
    assert_eq!(result.gas_used, 183_600);
}

#[test]
fn everest_failed_deposit_consumes_limit_without_state_or_transfer_logs() {
    let mut executor =
        executor_with_block_gas_limit(BaseSpecId::new(BaseUpgrade::Everest), 100_000);
    let deposit = TxDeposit {
        from: SENDER,
        to: TxKind::Call(TARGET),
        value: U256::from(10),
        gas_limit: 100_000, // insufficient for a new account
        ..Default::default()
    };
    executor
        .execute_transaction(&Recovered::new_unchecked(BaseTxEnvelope::Deposit(deposit), SENDER))
        .unwrap();
    let (mut evm, result, _) = executor.finish();
    let BaseReceiptEnvelope::Deposit(receipt) = &result.receipts[0] else {
        panic!("missing deposit")
    };
    assert!(!receipt.receipt.inner.status.coerce_status());
    assert!(receipt.receipt.inner.logs.is_empty());
    assert_eq!(balance(&mut evm, TARGET), U256::ZERO);
    assert_eq!(cumulative_gas(&result.receipts[0]), 100_000);
    assert_eq!(result.gas_used, 100_000);
}

#[test]
fn everest_reserves_only_execution_cap_for_regular_gas() {
    let spec = BaseSpecId::new(BaseUpgrade::Everest);
    let cap = evm2::Version::base(spec.into()).tx_gas_limit_cap;
    let mut executor = executor_with_block_gas_limit(spec, cap + 15_000);
    let transfer = |nonce| {
        let tx = TxEnvelope::Eip1559(TxEip1559 {
            chain_id: 1,
            nonce,
            gas_limit: cap + 15_000,
            max_fee_per_gas: 1_000,
            max_priority_fee_per_gas: 100,
            to: TxKind::Call(TARGET),
            ..Default::default()
        });
        Recovered::new_unchecked(BaseTxEnvelope::standard(tx, Bytes::from(vec![0x02; 120])), SENDER)
    };
    executor.execute_transaction(&transfer(0)).unwrap();
    executor.execute_transaction(&transfer(1)).unwrap();
    executor.execute_transaction(&transfer(2)).unwrap_err();
    let (_, result, _) = executor.finish();
    assert_eq!(result.gas_used, 30_000);
    assert_eq!(cumulative_gas(&result.receipts[1]), 2 * (cap + 15_000));
}

// Separate APPROVE scopes: sender authorizes execution and TARGET sponsors payment.
fn sponsored_frame(max_fee: U256) -> TxEip8141 {
    let verify = |target: Address, scope: ApprovalScope| Frame {
        mode: FrameMode::Verify,
        target: target.into(),
        flags: scope as u8,
        limits: FrameLimits { execution: 100_000, state: 300_000 },
        ..Default::default()
    };
    TxEip8141 {
        chain_id: 1,
        sender: SENDER,
        frames: vec![
            verify(SENDER, ApprovalScope::Execution),
            verify(TARGET, ApprovalScope::Payment),
        ],
        fees: TransactionFees { max_fee, max_priority_fee_per_gas: U256::ONE },
        ..Default::default()
    }
}

fn frame_env(tx: TxEip8141) -> Recovered<BaseTxEnvelope> {
    let encoded = tx.encoded_2718().into();
    Recovered::new_unchecked(BaseTxEnvelope::standard(TxEnvelope::Eip8141(tx), encoded), SENDER)
}

fn zenith(payer_balance: U256) -> Evm<'static, BaseEvmTypes> {
    let spec = BaseSpecId::new(BaseUpgrade::Zenith);
    let mut db = InMemoryDB::default();
    for (address, scope, balance) in [
        (SENDER, ApprovalScope::Execution, U256::ZERO),
        (TARGET, ApprovalScope::Payment, payer_balance),
    ] {
        let code = Bytecode::new_legacy(Bytes::from(vec![0x60, scope as u8, 0x5f, 0x5f, 0xaa]));
        db.insert_account_info(
            &address,
            AccountInfo::default().with_balance(balance).with_code(code),
        );
    }
    let block = BlockEnv::<BaseEvmTypes> {
        beneficiary: COINBASE,
        basefee: U256::ONE,
        // Each dimension fits but the combined fee reservation exceeds this limit.
        gas_limit: U256::from(600_000),
        ext: L1FeeParams {
            l1_base_fee: U256::from(1_000_000),
            l1_base_fee_scalar: U256::from(1_000),
            operator_fee_constant: Some(U256::from(7)),
            ..Default::default()
        },
        ..Default::default()
    };
    Evm::new(spec, block, BaseEvmTypes::tx_registry(spec), db, BaseEvmTypes::precompiles(spec))
}

#[test]
fn zenith_bills_the_approved_payer_and_preserves_frame_receipts() {
    let initial = U256::from(1_000_000_000);
    let mut evm = zenith(initial);
    let tx = sponsored_frame(initial);
    let maximum = FrameGas::calculate(&tx, evm.version()).unwrap().maximum;
    let env = frame_env(tx);
    assert_eq!(evm.validate_frame_prefix(&env, 2).unwrap().payer, TARGET);
    let mut executor = BaseBlockExecutor::new(evm, BaseBlockExecutionCtx::default());
    executor.execute_transaction(&env).unwrap();
    let (mut evm, output, _) = executor.finish();
    let receipt = output.receipts[0].as_eip8141().unwrap();
    assert_eq!(receipt.payer, TARGET);
    assert_eq!(receipt.cumulative_gas_used, maximum);
    assert!(output.gas_used < maximum);
    assert_eq!(receipt.frame_receipts.len(), 2);
    assert!(receipt.frame_receipts.iter().all(|r| r.status == FrameStatus::Success));
    assert_eq!(nonce(&mut evm, SENDER), 1);
    assert_eq!(balance(&mut evm, SENDER), U256::ZERO);
    let l1 = balance(&mut evm, Predeploys::L1_FEE_VAULT);
    assert!(l1 > U256::ZERO);
    assert_eq!(balance(&mut evm, Predeploys::OPERATOR_FEE_VAULT), U256::from(7));
    assert_eq!(balance(&mut evm, Predeploys::BASE_FEE_VAULT), U256::from(maximum));
    assert_eq!(balance(&mut evm, COINBASE), U256::from(maximum));
    assert_eq!(balance(&mut evm, TARGET), initial - U256::from(2 * maximum + 7) - l1);
}

#[test]
fn frame_extras_must_fit_both_signed_budget_and_remaining_payer_balance() {
    let tx = sponsored_frame(U256::from(1_000_000_000));
    let maximum = FrameGas::calculate(&tx, zenith(U256::ZERO).version()).unwrap().maximum;
    let escrow = U256::from(2 * maximum);
    let mut evm = zenith(escrow);
    assert!(matches!(
        evm.transact(&frame_env(sponsored_frame(escrow))),
        Err(HandlerError::FrameFeeBudgetTooLow { .. })
    ));
    assert!(matches!(evm.transact(&frame_env(tx)), Err(HandlerError::InsufficientFunds { .. })));
    assert_eq!(nonce(&mut evm, SENDER), 0);
    assert_eq!(balance(&mut evm, TARGET), escrow);
    assert_eq!(balance(&mut evm, COINBASE), U256::ZERO);
}

#[test]
fn frame_blob_hashes_are_rejected_even_with_valid_version() {
    let mut evm = zenith(U256::from(1_000_000_000));
    let mut tx = sponsored_frame(U256::MAX);
    tx.blob_versioned_hashes.push(B256::repeat_byte(1));
    assert!(matches!(
        evm.transact(&frame_env(tx)),
        Err(HandlerError::TooManyBlobs { have: 1, max: 0 })
    ));
}

#[test]
fn everest_rejects_frames_even_when_submitted_outside_the_pool() {
    let mut executor =
        executor_with_block_gas_limit(BaseSpecId::new(BaseUpgrade::Everest), 2_000_000);
    let tx = frame_env(sponsored_frame(U256::from(1_000_000_000)));
    assert!(matches!(
        executor.execute_transaction(&tx),
        Err(HandlerError::UnsupportedTransactionType(6))
    ));
    let (mut evm, output, _) = executor.finish();
    assert!(output.receipts.is_empty());
    assert_eq!(output.gas_used, 0);
    assert_eq!(nonce(&mut evm, SENDER), 0);
}
