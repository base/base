//! Standard-transaction fee tests for `base-common-evm2`.
//!
//! Asserts evm2's fee routing directly, computing the expected fees from the engine-neutral
//! [`L1FeeParams`] (the fee-math source of truth).
//!
//! Swept across Bedrock, Regolith, Canyon, Ecotone, Fjord, Isthmus, and Jovian to exercise each
//! L1-cost branch (pre-Ecotone overhead/scalar, linear Ecotone, `FastLZ` Fjord) and the
//! Isthmus/Jovian operator-fee formulas.

use alloy_consensus::{TxEip1559, transaction::Recovered};
use alloy_primitives::{Address, B256, Bytes, TxKind, U256};
use base_common_consensus::{Predeploys, TxDeposit};
use base_common_evm2::{
    BaseEvmExt, BaseEvmTypes, BaseSpecId, BaseTxEnvelope, BaseTxHandlerHooks, L1Block,
};
use base_common_genesis::BaseUpgrade;
use base_common_l1_fees::L1FeeParams;
use evm2::{
    Evm, EvmFeatures, ExecutionConfig, Precompiles, Version, bytecode::Bytecode, env::BlockEnv,
    ethereum::TxEnvelope, evm::InMemoryDB, registry::HandlerError,
};

const SENDER: Address = Address::repeat_byte(0x11);
const TARGET: Address = Address::repeat_byte(0x22);
const COINBASE: Address = Address::repeat_byte(0x33);
const CHAIN_ID: u64 = 1;
const GAS_LIMIT: u64 = 100_000;
const MAX_FEE: u128 = 1_000;
const PRIORITY_FEE: u128 = 100;
const BASEFEE: u64 = 500;
const L1_BASE_FEE: u64 = 1_000_000_000;
const L1_FEE_OVERHEAD: u64 = 188;
const L1_BASE_FEE_SCALAR: u64 = 1_000;
const OPERATOR_FEE_SCALAR: u64 = 2_000;
const OPERATOR_FEE_CONSTANT: u64 = 7;
// Bedrock/Regolith/Canyon (pre-Ecotone overhead/scalar L1 cost), Ecotone (linear L1 cost),
// Fjord (FastLZ-estimated L1 cost), Isthmus (operator fee), and Jovian (operator fee ×
// multiplier) — exercising each distinct fee branch.
const FORKS: [BaseUpgrade; 7] = [
    BaseUpgrade::Bedrock,
    BaseUpgrade::Regolith,
    BaseUpgrade::Canyon,
    BaseUpgrade::Ecotone,
    BaseUpgrade::Fjord,
    BaseUpgrade::Isthmus,
    BaseUpgrade::Jovian,
];

/// Arbitrary EIP-2718-shaped bytes that drive the L1 data-fee byte count.
fn enveloped() -> Bytes {
    Bytes::from(vec![0x02u8; 120])
}

fn l1_fee_params() -> L1FeeParams {
    L1FeeParams {
        l1_base_fee: U256::from(L1_BASE_FEE),
        l1_fee_overhead: Some(U256::from(L1_FEE_OVERHEAD)),
        l1_base_fee_scalar: U256::from(L1_BASE_FEE_SCALAR),
        operator_fee_scalar: Some(U256::from(OPERATOR_FEE_SCALAR)),
        operator_fee_constant: Some(U256::from(OPERATOR_FEE_CONSTANT)),
        ..Default::default()
    }
}

/// The EIP-1559 transfer exercised by the tests, paired with its enveloped bytes.
fn eip1559_envelope() -> BaseTxEnvelope {
    let tx = TxEnvelope::Eip1559(TxEip1559 {
        chain_id: CHAIN_ID,
        nonce: 0,
        gas_limit: GAS_LIMIT,
        max_fee_per_gas: MAX_FEE,
        max_priority_fee_per_gas: PRIORITY_FEE,
        to: TxKind::Call(TARGET),
        value: U256::ZERO,
        input: Bytes::new(),
        access_list: Default::default(),
    });
    BaseTxEnvelope::standard(tx, enveloped())
}

/// Builds an evm2 instance at `upgrade` with `SENDER` funded to `balance` and `COINBASE` as the
/// block beneficiary.
fn build_evm2(upgrade: BaseUpgrade, balance: U256) -> Evm<'static, BaseEvmTypes> {
    let mut db = InMemoryDB::default();
    db.insert_account_info(&SENDER, evm2::AccountInfo { balance, nonce: 0, ..Default::default() });
    let spec = BaseSpecId::new(upgrade);
    let block = BlockEnv::<BaseEvmTypes> {
        beneficiary: COINBASE,
        basefee: U256::from(BASEFEE),
        ext: l1_fee_params(),
        ..Default::default()
    };
    Evm::new(spec, block, BaseEvmTypes::tx_registry(spec), db, Precompiles::base(spec.into()))
        .with_ext(preloaded_l1_fee_params(&block))
}

fn balance(evm: &mut Evm<'static, BaseEvmTypes>, addr: Address) -> U256 {
    evm.state_mut()
        .account_info_untracked(&addr)
        .unwrap()
        .map(|info| info.balance)
        .unwrap_or_default()
}

/// Isthmus and later collect the operator fee; earlier forks do not.
const fn operator_fee_active(upgrade: BaseUpgrade) -> bool {
    (upgrade as u8) >= (BaseUpgrade::Isthmus as u8)
}

/// Marks `block`'s L1 fee parameters as already loaded for its number so execution prices fees
/// from them instead of reading the (empty) `L1Block` predeploy.
fn preloaded_l1_fee_params(block: &BlockEnv<BaseEvmTypes>) -> BaseEvmExt {
    BaseEvmExt { l1_fee_params: Some((block.number, block.ext)), ..Default::default() }
}

#[test]
fn fee_distribution_routes_each_fee_to_its_vault() {
    let params = l1_fee_params();
    for upgrade in FORKS {
        let initial = U256::from(10u128.pow(18));
        let mut evm = build_evm2(upgrade, initial);
        let result =
            evm.transact(&Recovered::new_unchecked(eip1559_envelope(), SENDER)).unwrap().commit();
        assert!(result.status, "standard tx succeeds at {upgrade:?}");
        let gas_used = U256::from(result.tx_gas_used());

        // Expected fees, computed independently from the surviving L1FeeParams. This guards evm2's
        // routing (which sink each fee lands in), not the fee math itself.
        let expected_l1 = params.calculate_tx_l1_cost(&enveloped(), upgrade);
        assert!(expected_l1 > U256::ZERO, "L1 fee must be nonzero @ {upgrade:?}");
        let expected_base = U256::from(BASEFEE) * gas_used;
        // Effective priority = min(max_priority, max_fee - basefee) = 100 here.
        let expected_priority = U256::from(PRIORITY_FEE) * gas_used;
        let expected_operator = if operator_fee_active(upgrade) {
            params.operator_fee_charge(&enveloped(), gas_used, upgrade)
        } else {
            U256::ZERO
        };

        assert_eq!(
            balance(&mut evm, Predeploys::L1_FEE_VAULT),
            expected_l1,
            "L1 data fee vault @ {upgrade:?}",
        );
        assert_eq!(
            balance(&mut evm, Predeploys::BASE_FEE_VAULT),
            expected_base,
            "base fee vault @ {upgrade:?}",
        );
        assert_eq!(
            balance(&mut evm, COINBASE),
            expected_priority,
            "coinbase priority fee @ {upgrade:?}",
        );
        assert_eq!(
            balance(&mut evm, Predeploys::OPERATOR_FEE_VAULT),
            expected_operator,
            "operator fee vault @ {upgrade:?}",
        );

        // Conservation: everything debited from the caller lands in exactly these sinks (the
        // transfer value is zero and the empty target is untouched), so nothing is dropped or
        // misrouted.
        let debit = initial - balance(&mut evm, SENDER);
        assert_eq!(
            debit,
            expected_l1 + expected_base + expected_priority + expected_operator,
            "no fee dropped or misrouted @ {upgrade:?}",
        );
    }
}

#[test]
fn operator_fee_is_gated_by_isthmus_and_scaled_by_jovian() {
    let params = l1_fee_params();

    // Pre-Isthmus: no operator fee is collected even though the scalars are configured.
    let mut pre = build_evm2(BaseUpgrade::Fjord, U256::from(10u128.pow(18)));
    let _ = pre.transact(&Recovered::new_unchecked(eip1559_envelope(), SENDER)).unwrap().commit();
    assert_eq!(
        balance(&mut pre, Predeploys::OPERATOR_FEE_VAULT),
        U256::ZERO,
        "operator fee is not collected before Isthmus",
    );

    // Isthmus vs Jovian: the identical transaction uses the same gas, but Jovian applies the
    // operator-fee multiplier, so its operator fee is strictly larger and matches the Jovian
    // formula.
    let mut ist = build_evm2(BaseUpgrade::Isthmus, U256::from(10u128.pow(18)));
    let ist_gas = U256::from(
        ist.transact(&Recovered::new_unchecked(eip1559_envelope(), SENDER))
            .unwrap()
            .commit()
            .tx_gas_used(),
    );
    let mut jov = build_evm2(BaseUpgrade::Jovian, U256::from(10u128.pow(18)));
    let jov_gas = U256::from(
        jov.transact(&Recovered::new_unchecked(eip1559_envelope(), SENDER))
            .unwrap()
            .commit()
            .tx_gas_used(),
    );

    let ist_op = balance(&mut ist, Predeploys::OPERATOR_FEE_VAULT);
    let jov_op = balance(&mut jov, Predeploys::OPERATOR_FEE_VAULT);
    assert_eq!(ist_op, params.operator_fee_charge(&enveloped(), ist_gas, BaseUpgrade::Isthmus));
    assert_eq!(jov_op, params.operator_fee_charge(&enveloped(), jov_gas, BaseUpgrade::Jovian));
    assert!(jov_op > ist_op, "the Jovian multiplier increases the operator fee");
}

#[test]
fn underfunded_caller_is_rejected_not_wrapped() {
    // Exactly the max gas cost (gas_limit * max_fee), with zero value: enough to clear the
    // framework's sender validation, but nothing left for the L1 or operator fee charged on top.
    // Without the affordability check, charge_upfront's saturating subtraction would wrap into a
    // spurious balance instead of failing.
    let balance_before = U256::from(GAS_LIMIT) * U256::from(MAX_FEE);
    let mut evm = build_evm2(BaseUpgrade::Isthmus, balance_before);

    let error = evm
        .transact(&Recovered::new_unchecked(eip1559_envelope(), SENDER))
        .map(|_| ())
        .expect_err("underfunded caller must be rejected, not charged");
    // The required amount is the max gas cost plus the L1 and operator fees.
    let params = l1_fee_params();
    let fees = params.calculate_tx_l1_cost(&enveloped(), BaseUpgrade::Isthmus)
        + params.operator_fee_charge(&enveloped(), U256::from(GAS_LIMIT), BaseUpgrade::Isthmus);
    assert!(
        matches!(error, HandlerError::InsufficientFunds { fee, balance: got }
            if fee == balance_before + fees && got == balance_before),
        "got {error:?}",
    );
    assert_eq!(
        balance(&mut evm, SENDER),
        balance_before,
        "a rejected tx must leave the caller balance untouched",
    );
}

#[test]
fn l1_fee_is_priced_from_the_l1_block_predeploy() {
    let base_fee_scalar = U256::from(L1_BASE_FEE_SCALAR) << 96;
    let mut db = InMemoryDB::default();
    let initial = U256::from(10u128.pow(18));
    db.insert_account_info(&SENDER, evm2::AccountInfo { balance: initial, ..Default::default() });
    db.insert_account_info(&Predeploys::L1_BLOCK_INFO, evm2::AccountInfo::default());
    for (slot, value) in [
        (L1Block::L1_BASE_FEE_SLOT, U256::from(L1_BASE_FEE)),
        (L1Block::ECOTONE_L1_FEE_SCALARS_SLOT, base_fee_scalar),
    ] {
        db.insert_account_storage(&Predeploys::L1_BLOCK_INFO, &slot, &value);
    }
    let spec = BaseSpecId::new(BaseUpgrade::Ecotone);
    let block = BlockEnv::<BaseEvmTypes> {
        beneficiary: COINBASE,
        basefee: U256::from(BASEFEE),
        ..Default::default()
    };
    let mut evm =
        Evm::new(spec, block, BaseEvmTypes::tx_registry(spec), db, Precompiles::base(spec.into()));

    let _ = evm.transact(&Recovered::new_unchecked(eip1559_envelope(), SENDER)).unwrap().commit();

    let params = L1FeeParams {
        l1_base_fee: U256::from(L1_BASE_FEE),
        l1_base_fee_scalar: U256::from(L1_BASE_FEE_SCALAR),
        l1_blob_base_fee: Some(U256::ZERO),
        l1_blob_base_fee_scalar: Some(U256::ZERO),
        ..Default::default()
    };
    let expected = params.calculate_tx_l1_cost(&enveloped(), BaseUpgrade::Ecotone);
    assert!(expected > U256::ZERO);
    assert_eq!(balance(&mut evm, Predeploys::L1_FEE_VAULT), expected);

    // Pre-Ecotone (Bedrock/Regolith/Canyon): reads overhead (slot 5) and scalar (slot 6).
    for upgrade in [BaseUpgrade::Bedrock, BaseUpgrade::Regolith, BaseUpgrade::Canyon] {
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            &SENDER,
            evm2::AccountInfo { balance: initial, ..Default::default() },
        );
        db.insert_account_info(&Predeploys::L1_BLOCK_INFO, evm2::AccountInfo::default());
        for (slot, value) in [
            (L1Block::L1_BASE_FEE_SLOT, U256::from(L1_BASE_FEE)),
            (L1Block::L1_OVERHEAD_SLOT, U256::from(L1_FEE_OVERHEAD)),
            (L1Block::L1_SCALAR_SLOT, U256::from(L1_BASE_FEE_SCALAR)),
        ] {
            db.insert_account_storage(&Predeploys::L1_BLOCK_INFO, &slot, &value);
        }
        let spec = BaseSpecId::new(upgrade);
        let block = BlockEnv::<BaseEvmTypes> {
            beneficiary: COINBASE,
            basefee: U256::from(BASEFEE),
            ..Default::default()
        };
        let mut evm = Evm::new(
            spec,
            block,
            BaseEvmTypes::tx_registry(spec),
            db,
            Precompiles::base(spec.into()),
        );
        let _ =
            evm.transact(&Recovered::new_unchecked(eip1559_envelope(), SENDER)).unwrap().commit();

        let pre_params = L1FeeParams {
            l1_base_fee: U256::from(L1_BASE_FEE),
            l1_fee_overhead: Some(U256::from(L1_FEE_OVERHEAD)),
            l1_base_fee_scalar: U256::from(L1_BASE_FEE_SCALAR),
            ..Default::default()
        };
        let expected_pre = pre_params.calculate_tx_l1_cost(&enveloped(), upgrade);
        assert!(expected_pre > U256::ZERO, "pre-Ecotone L1 fee must be nonzero @ {upgrade:?}");
        assert_eq!(
            balance(&mut evm, Predeploys::L1_FEE_VAULT),
            expected_pre,
            "pre-Ecotone L1 fee vault @ {upgrade:?}",
        );
    }
}

#[test]
fn balance_top_up_without_balance_check_is_fatal() {
    // The hooks apply the simulation rule themselves, so a version that turns off the balance
    // check but leaves the top-up on would charge fees the caller never had: it fails instead,
    // whether or not fee charging is enabled.
    let balance_before = U256::from(10u128.pow(18));
    for fee_charge in [true, false] {
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            &SENDER,
            evm2::AccountInfo { balance: balance_before, ..Default::default() },
        );
        let spec = BaseSpecId::new(BaseUpgrade::Isthmus);
        let mut version = Version::new(spec.into());
        version.features.remove(EvmFeatures::BALANCE_CHECK);
        version.features.set(EvmFeatures::FEE_CHARGE, fee_charge);
        assert!(version.features.contains(EvmFeatures::BALANCE_TOP_UP));
        let block = BlockEnv::<BaseEvmTypes> {
            beneficiary: COINBASE,
            basefee: U256::from(BASEFEE),
            ext: l1_fee_params(),
            ..Default::default()
        };
        let mut evm = Evm::new_with_execution_config(
            ExecutionConfig::for_spec_and_version(spec, version),
            spec,
            block,
            BaseEvmTypes::tx_registry(spec),
            db,
            Precompiles::base(spec.into()),
        )
        .with_ext(preloaded_l1_fee_params(&block));

        let error = evm
            .transact(&Recovered::new_unchecked(eip1559_envelope(), SENDER))
            .map(|_| ())
            .expect_err("BALANCE_TOP_UP without BALANCE_CHECK must be rejected");
        assert!(matches!(error, HandlerError::Fatal(_)), "fee_charge={fee_charge}: got {error:?}");
        assert_eq!(balance(&mut evm, SENDER), balance_before, "the caller must not be charged");
    }
}

#[test]
fn fee_charge_disabled_skips_l1_block_reads_and_fee_computation() {
    let initial = U256::from(10u128.pow(18));
    let mut db = InMemoryDB::default();
    db.insert_account_info(&SENDER, evm2::AccountInfo { balance: initial, ..Default::default() });
    db.insert_account_info(&Predeploys::L1_BLOCK_INFO, evm2::AccountInfo::default());
    db.insert_account_storage(
        &Predeploys::L1_BLOCK_INFO,
        &L1Block::L1_BASE_FEE_SLOT,
        &U256::from(L1_BASE_FEE),
    );
    db.insert_account_storage(
        &Predeploys::L1_BLOCK_INFO,
        &L1Block::ECOTONE_L1_FEE_SCALARS_SLOT,
        &(U256::from(L1_BASE_FEE_SCALAR) << 96),
    );

    let spec = BaseSpecId::new(BaseUpgrade::Everest);
    let mut version = Version::new(spec.into());
    version.features.remove(EvmFeatures::FEE_CHARGE);
    let block = BlockEnv::<BaseEvmTypes> {
        beneficiary: COINBASE,
        basefee: U256::from(BASEFEE),
        ..Default::default()
    };
    let mut evm = Evm::new_with_execution_config(
        ExecutionConfig::for_spec_and_version(spec, version),
        spec,
        block,
        BaseEvmTypes::tx_registry(spec),
        db,
        Precompiles::base(spec.into()),
    );

    let result =
        evm.transact(&Recovered::new_unchecked(eip1559_envelope(), SENDER)).unwrap().commit();
    assert!(result.is_success());
    assert!(
        !L1Block::fee_params_loaded(&evm),
        "FEE_CHARGE disabled must short-circuit before L1Block::ensure_fee_params",
    );
    assert_eq!(result.ext.l1_fee, U256::ZERO);
    assert_eq!(evm.ext().l1_fee, U256::ZERO);
    assert_eq!(evm.ext().operator_fee, U256::ZERO);
    assert_eq!(balance(&mut evm, SENDER), initial);
    assert_eq!(balance(&mut evm, Predeploys::L1_FEE_VAULT), U256::ZERO);
    assert_eq!(balance(&mut evm, Predeploys::BASE_FEE_VAULT), U256::ZERO);
    assert_eq!(balance(&mut evm, Predeploys::OPERATOR_FEE_VAULT), U256::ZERO);
    // Everest gas-limit billing stays metered when FEE_CHARGE is disabled.
    assert_eq!(result.tx_gas_used(), 21_000);
}

#[test]
fn everest_gas_limit_billing_bills_full_gas_limit_ignores_refunds_and_exempts_deposits() {
    // Contract that clears slot 0 (which yields an SSTORE refund before Everest).
    let refund_target = Address::repeat_byte(0x44);
    let initial = U256::from(10u128.pow(18));
    let params = l1_fee_params();

    let mut db = InMemoryDB::default();
    db.insert_account_info(&SENDER, evm2::AccountInfo { balance: initial, ..Default::default() });
    let code = Bytecode::new_raw(Bytes::from_static(&[0x60, 0x00, 0x60, 0x00, 0x55, 0x00]));
    db.insert_account_info(
        &refund_target,
        evm2::AccountInfo { code_hash: code.hash_slow(), code: Some(code), ..Default::default() },
    );
    db.insert_account_storage(&refund_target, &U256::ZERO, &U256::from(1));

    let spec = BaseSpecId::new(BaseUpgrade::Everest);
    let block = BlockEnv::<BaseEvmTypes> {
        beneficiary: COINBASE,
        basefee: U256::from(BASEFEE),
        ext: params,
        ..Default::default()
    };
    let mut evm =
        Evm::new(spec, block, BaseEvmTypes::tx_registry(spec), db, Precompiles::base(spec.into()))
            .with_ext(preloaded_l1_fee_params(&block));

    let tx = TxEnvelope::Eip1559(TxEip1559 {
        chain_id: CHAIN_ID,
        nonce: 0,
        gas_limit: GAS_LIMIT,
        max_fee_per_gas: MAX_FEE,
        max_priority_fee_per_gas: PRIORITY_FEE,
        to: TxKind::Call(refund_target),
        value: U256::ZERO,
        input: Bytes::new(),
        access_list: Default::default(),
    });
    let result = evm
        .transact(&Recovered::new_unchecked(BaseTxEnvelope::standard(tx, enveloped()), SENDER))
        .unwrap()
        .commit();
    assert!(result.is_success());
    // Everest bills the full gas_limit and ignores SSTORE refunds, while reporting metered gas.
    assert_eq!(result.tx_gas_used(), GAS_LIMIT);
    assert_eq!(result.ext.metered_gas_used, Some(21_206));
    let expected_l1_fee = params.calculate_tx_l1_cost(&enveloped(), BaseUpgrade::Everest);
    let expected_op_fee =
        params.operator_fee_charge(&enveloped(), U256::from(GAS_LIMIT), BaseUpgrade::Everest);
    let expected_exec_fee = U256::from(u128::from(BASEFEE) + PRIORITY_FEE) * U256::from(GAS_LIMIT);
    assert_eq!(balance(&mut evm, COINBASE), U256::from(PRIORITY_FEE) * U256::from(GAS_LIMIT));
    assert_eq!(
        balance(&mut evm, Predeploys::BASE_FEE_VAULT),
        U256::from(BASEFEE) * U256::from(GAS_LIMIT),
    );
    assert_eq!(balance(&mut evm, Predeploys::OPERATOR_FEE_VAULT), expected_op_fee);
    assert_eq!(
        balance(&mut evm, SENDER),
        initial - expected_l1_fee - expected_op_fee - expected_exec_fee,
    );

    // Calldata-heavy tx under Everest: still bills GAS_LIMIT, while metered_gas_used reports the
    // EIP-7623 calldata floor (21_000 + 1_000 * 40 = 61_000).
    let calldata_tx = TxEnvelope::Eip1559(TxEip1559 {
        chain_id: CHAIN_ID,
        nonce: 1,
        gas_limit: GAS_LIMIT,
        max_fee_per_gas: MAX_FEE,
        max_priority_fee_per_gas: PRIORITY_FEE,
        to: TxKind::Call(TARGET),
        value: U256::ZERO,
        input: Bytes::from(vec![0xff; 1_000]),
        access_list: Default::default(),
    });
    let floor_res = evm
        .transact(&Recovered::new_unchecked(
            BaseTxEnvelope::standard(calldata_tx, enveloped()),
            SENDER,
        ))
        .unwrap()
        .commit();
    assert!(floor_res.is_success());
    assert_eq!(floor_res.tx_gas_used(), GAS_LIMIT);
    assert_eq!(floor_res.ext.metered_gas_used, Some(61_000));

    // Deposits remain exempt from Everest gas-limit billing.
    let deposit = BaseTxEnvelope::Deposit(TxDeposit {
        source_hash: B256::ZERO,
        from: SENDER,
        to: TxKind::Call(TARGET),
        mint: 0,
        value: U256::ZERO,
        gas_limit: GAS_LIMIT,
        is_system_transaction: false,
        input: Bytes::new(),
    });
    let dep_result = evm.transact(&Recovered::new_unchecked(deposit, SENDER)).unwrap().commit();
    assert!(dep_result.is_success());
    assert_eq!(dep_result.tx_gas_used(), 21_000);
}

#[test]
fn sstore_refund_and_eip7623_calldata_floor_settlement() {
    // 1. Pre-Everest (Azul): clearing a non-zero slot earns an EIP-3529 refund (capped at gas/5).
    let refund_target = Address::repeat_byte(0x45);
    let initial = U256::from(10u128.pow(18));
    let mut db = InMemoryDB::default();
    db.insert_account_info(&SENDER, evm2::AccountInfo { balance: initial, ..Default::default() });
    let code = Bytecode::new_raw(Bytes::from_static(&[0x60, 0x00, 0x60, 0x00, 0x55, 0x00]));
    db.insert_account_info(
        &refund_target,
        evm2::AccountInfo { code_hash: code.hash_slow(), code: Some(code), ..Default::default() },
    );
    db.insert_account_storage(&refund_target, &U256::ZERO, &U256::from(1));

    let spec = BaseSpecId::new(BaseUpgrade::Azul);
    let block = BlockEnv::<BaseEvmTypes> {
        beneficiary: COINBASE,
        basefee: U256::from(BASEFEE),
        ext: l1_fee_params(),
        ..Default::default()
    };
    let mut evm =
        Evm::new(spec, block, BaseEvmTypes::tx_registry(spec), db, Precompiles::base(spec.into()))
            .with_ext(preloaded_l1_fee_params(&block));

    let clear_tx = TxEnvelope::Eip1559(TxEip1559 {
        chain_id: CHAIN_ID,
        nonce: 0,
        gas_limit: GAS_LIMIT,
        max_fee_per_gas: MAX_FEE,
        max_priority_fee_per_gas: PRIORITY_FEE,
        to: TxKind::Call(refund_target),
        value: U256::ZERO,
        input: Bytes::new(),
        access_list: Default::default(),
    });
    let clear_res = evm
        .transact(&Recovered::new_unchecked(
            BaseTxEnvelope::standard(clear_tx, enveloped()),
            SENDER,
        ))
        .unwrap()
        .commit();
    assert!(clear_res.is_success());
    // 21_000 intrinsic + 2_100 cold slot + 2_900 clear + 6 PUSH1*2 = 26_006; refund is min(4800, 26006/5=5201) = 4800 -> 21_206.
    assert_eq!(clear_res.tx_gas_used(), 21_206);
    assert_eq!(balance(&mut evm, COINBASE), U256::from(PRIORITY_FEE) * U256::from(21_206u64));

    // 2. Calldata-heavy tx settles at EIP-7623 floor (21_000 + 1000 * 4 * 10 = 61_000).
    let mut evm = build_evm2(BaseUpgrade::Azul, initial);
    let calldata_tx = TxEnvelope::Eip1559(TxEip1559 {
        chain_id: CHAIN_ID,
        nonce: 0,
        gas_limit: GAS_LIMIT,
        max_fee_per_gas: MAX_FEE,
        max_priority_fee_per_gas: PRIORITY_FEE,
        to: TxKind::Call(TARGET),
        value: U256::ZERO,
        input: Bytes::from(vec![0x01u8; 1_000]),
        access_list: Default::default(),
    });
    let floor_res = evm
        .transact(&Recovered::new_unchecked(
            BaseTxEnvelope::standard(calldata_tx, enveloped()),
            SENDER,
        ))
        .unwrap()
        .commit();
    assert!(floor_res.is_success());
    assert_eq!(floor_res.tx_gas_used(), 61_000);
    assert_eq!(balance(&mut evm, COINBASE), U256::from(PRIORITY_FEE) * U256::from(61_000u64));
}

#[test]
fn balance_check_disabled_simulation_across_funding_levels() {
    let params = l1_fee_params();
    let upgrade = BaseUpgrade::Isthmus;
    let value = U256::from(1_000_000);
    let max_fee = 10_000_000;
    let fees = params.calculate_tx_l1_cost(&enveloped(), upgrade)
        + params.operator_fee_charge(&enveloped(), U256::from(GAS_LIMIT), upgrade);
    let effective_gas_price = U256::from(u128::from(BASEFEE) + PRIORITY_FEE);
    let gas_cost = U256::from(GAS_LIMIT) * effective_gas_price;
    let actual_exec_fee = U256::from(21_000u64) * effective_gas_price;
    let actual_op_fee = params.operator_fee_charge(&enveloped(), U256::from(21_000u64), upgrade);
    let actual_l1_fee = params.calculate_tx_l1_cost(&enveloped(), upgrade);
    let total_actual_fee = actual_l1_fee + actual_exec_fee + actual_op_fee;

    // Empty, short of L1+operator fees, exact L1+operator fees, and overfunded.
    let levels = [
        ("empty", U256::ZERO),
        ("underfunded", fees / U256::from(2)),
        ("exact_fees", fees),
        ("overfunded", fees + gas_cost * U256::from(2) + value),
    ];

    for fee_charge in [true, false] {
        for (label, initial_balance) in levels {
            let mut db = InMemoryDB::default();
            db.insert_account_info(
                &SENDER,
                evm2::AccountInfo { balance: initial_balance, nonce: 0, ..Default::default() },
            );
            let spec = BaseSpecId::new(upgrade);
            let mut version = Version::new(spec.into());
            BaseTxHandlerHooks::disable_balance_check(&mut version);
            version.features.set(EvmFeatures::FEE_CHARGE, fee_charge);
            let block = BlockEnv::<BaseEvmTypes> {
                beneficiary: COINBASE,
                basefee: U256::from(BASEFEE),
                ext: params,
                ..Default::default()
            };
            let mut evm = Evm::new_with_execution_config(
                ExecutionConfig::for_spec_and_version(spec, version),
                spec,
                block,
                BaseEvmTypes::tx_registry(spec),
                db,
                Precompiles::base(spec.into()),
            )
            .with_ext(preloaded_l1_fee_params(&block));

            let tx = TxEnvelope::Eip1559(TxEip1559 {
                chain_id: CHAIN_ID,
                gas_limit: GAS_LIMIT,
                max_fee_per_gas: max_fee,
                max_priority_fee_per_gas: PRIORITY_FEE,
                to: TxKind::Call(TARGET),
                value,
                ..Default::default()
            });
            let outcome = evm.transact(&Recovered::new_unchecked(
                BaseTxEnvelope::standard(tx, enveloped()),
                SENDER,
            ));

            if fee_charge && initial_balance < fees {
                let err = outcome.err().unwrap_or_else(|| {
                    panic!("{label} (fee_charge=true) must reject when balance < L1+operator fees")
                });
                assert!(
                    matches!(
                        err,
                        HandlerError::InsufficientFunds { fee, balance }
                            if fee == fees && balance == initial_balance
                    ),
                    "{label}: unexpected error {err:?}",
                );
                continue;
            }

            let result = outcome.expect(label).commit();
            if fee_charge {
                assert!(result.is_success(), "{label} fee_charge=true");
                assert_eq!(result.tx_gas_used(), 21_000, "{label} fee_charge=true");
                assert_eq!(balance(&mut evm, TARGET), value, "{label} fee_charge=true");
                if label == "overfunded" {
                    assert_eq!(
                        balance(&mut evm, SENDER),
                        initial_balance - total_actual_fee - value,
                        "{label} fee_charge=true",
                    );
                } else {
                    // Exact L1+operator fees: upfront saturates to 0, lifted to `value` for the
                    // transfer, then unused gas + operator fee delta are refunded.
                    assert_eq!(
                        balance(&mut evm, SENDER),
                        U256::from(GAS_LIMIT - 21_000) * effective_gas_price
                            + (fees - actual_l1_fee - actual_op_fee),
                        "{label} fee_charge=true",
                    );
                }
            } else {
                // With FEE_CHARGE disabled, no fees are charged and balance is not lifted for
                // value transfers, so only callers with `balance >= value` succeed.
                assert_eq!(balance(&mut evm, COINBASE), U256::ZERO, "{label} fee_charge=false");
                if initial_balance >= value {
                    assert!(result.is_success(), "{label} fee_charge=false");
                    assert_eq!(balance(&mut evm, TARGET), value, "{label} fee_charge=false");
                    assert_eq!(
                        balance(&mut evm, SENDER),
                        initial_balance - value,
                        "{label} fee_charge=false",
                    );
                } else {
                    assert!(!result.is_success(), "{label} fee_charge=false");
                    assert_eq!(balance(&mut evm, TARGET), U256::ZERO, "{label} fee_charge=false");
                    assert_eq!(
                        balance(&mut evm, SENDER),
                        initial_balance,
                        "{label} fee_charge=false",
                    );
                }
            }
        }
    }
}
