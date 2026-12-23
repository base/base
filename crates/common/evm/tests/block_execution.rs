//! Block-executor tests for `base-common-evm`.
//!
//! Runs a block of a deposit followed by a standard EIP-1559 transaction through the
//! [`BaseBlockExecutor`] and asserts the receipts (types, status, cumulative gas, deposit
//! nonce/version) and post-block state, covering receipt building, cumulative gas, and block-state
//! commit.

use alloy_consensus::{TxEip1559, transaction::Recovered};
use alloy_eips::Encodable2718;
use alloy_primitives::{Address, Bytes, TxKind, U256};
use base_common_consensus::{
    BaseReceipt, Predeploys, TxBase, TxBaseConstants, TxBaseSigned, TxDeposit,
};
use base_common_evm::{
    BaseBlockExecutionCtx, BaseBlockExecutor, BaseEvmExt, BaseEvmTypes, BaseSpecId, BaseTxEnvelope,
    L1Block, TxBaseSimulation, TxBaseSimulationMode,
};
use base_common_genesis::{BaseFeature, BaseUpgrade};
use base_common_l1_fees::L1FeeParams;
use evm2::{
    Evm, Precompiles, env::BlockEnv, ethereum::TxEnvelope, evm::InMemoryDB, registry::HandlerError,
};

/// Execution forks whose spec includes every earlier fork. The deferred state root commitment
/// keeps its chain's existing EVM fork, so its isolated commitment-only spec is excluded.
fn fork_ladder() -> impl Iterator<Item = BaseUpgrade> {
    BaseUpgrade::EXECUTION_VARIANTS
        .into_iter()
        .filter(|upgrade| *upgrade != BaseUpgrade::DeferredStateRoot)
}

const SENDER: Address = Address::repeat_byte(0x11);
const TARGET: Address = Address::repeat_byte(0x22);
const COINBASE: Address = Address::repeat_byte(0x33);

const fn cumulative_gas(receipt: &BaseReceipt) -> u64 {
    match receipt {
        BaseReceipt::Deposit(r) => r.inner.cumulative_gas_used,
        BaseReceipt::Legacy(r)
        | BaseReceipt::Eip2930(r)
        | BaseReceipt::Eip1559(r)
        | BaseReceipt::Eip7702(r) => r.cumulative_gas_used,
        BaseReceipt::Base(r) => r.inner.cumulative_gas_used,
    }
}

fn nonce(evm: &mut Evm<'static, BaseEvmTypes>, addr: Address) -> u64 {
    evm.state_mut().account_info_untracked(&addr).unwrap().map(|i| i.nonce).unwrap_or_default()
}

fn balance(evm: &mut Evm<'static, BaseEvmTypes>, addr: Address) -> U256 {
    evm.state_mut().account_info_untracked(&addr).unwrap().map(|i| i.balance).unwrap_or_default()
}

/// Marks `block`'s L1 fee parameters as already loaded for its number, so execution prices fees
/// from them instead of reading the (empty) `L1Block` predeploy.
fn preloaded_l1_fee_params(block: &BlockEnv<BaseEvmTypes>) -> BaseEvmExt {
    BaseEvmExt { l1_fee_params: Some((block.number, block.ext)), ..Default::default() }
}

#[test]
fn executes_block_of_deposit_then_standard_tx() {
    for upgrade in fork_ladder() {
        let spec = BaseSpecId::new(upgrade);
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            &SENDER,
            evm2::AccountInfo {
                balance: U256::from(10u128.pow(18)),
                nonce: 0,
                ..Default::default()
            },
        );
        let block = BlockEnv::<BaseEvmTypes> {
            beneficiary: COINBASE,
            basefee: U256::from(500),
            gas_limit: U256::from(1_000_000u64),
            ext: L1FeeParams {
                l1_base_fee: U256::from(1_000_000_000u64),
                l1_fee_overhead: Some(U256::from(188u64)),
                l1_base_fee_scalar: U256::from(1_000u64),
                ..Default::default()
            },
            ..Default::default()
        };
        let evm = Evm::new(
            spec,
            block,
            BaseEvmTypes::tx_registry(spec),
            db,
            Precompiles::base(spec.into()),
        )
        .with_ext(preloaded_l1_fee_params(&block));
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
            .execute_transaction(&Recovered::new_unchecked(
                BaseTxEnvelope::Deposit(deposit),
                SENDER,
            ))
            .unwrap_or_else(|e| panic!("deposit executes at {upgrade:?}: {e}"));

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
            .unwrap_or_else(|e| panic!("standard tx executes at {upgrade:?}: {e}"));

        let (mut evm, result, _block_state) = executor.finish();

        // Two receipts, in order, of the expected variants.
        assert_eq!(result.receipts.len(), 2, "{upgrade:?}");
        match &result.receipts[0] {
            BaseReceipt::Deposit(r) => {
                assert!(r.inner.status.coerce_status(), "deposit succeeded at {upgrade:?}");
                // Pre-execution sender nonce from Regolith; receipt version from Canyon.
                let expected_nonce = (upgrade >= BaseUpgrade::Regolith).then_some(0);
                let expected_version = (upgrade >= BaseUpgrade::Canyon).then_some(1);
                assert_eq!(r.deposit_nonce, expected_nonce, "deposit_nonce at {upgrade:?}");
                assert_eq!(
                    r.deposit_receipt_version, expected_version,
                    "deposit_receipt_version at {upgrade:?}"
                );
            }
            other => panic!("expected deposit receipt at {upgrade:?}, got {other:?}"),
        }
        assert!(
            matches!(result.receipts[1], BaseReceipt::Eip1559(_)),
            "second receipt is EIP-1559 at {upgrade:?}"
        );

        // Pin exact per-receipt cumulative gas and block gas used across every upgrade:
        // deposit uses 21,000; standard EOA transfer uses 21,000 pre-Everest and its full
        // 100,000 gas limit under GasLimitBilling (Everest+).
        let expected_standard_gas =
            if upgrade.is_feature_enabled(BaseFeature::GasLimitBilling) { 100_000 } else { 21_000 };
        assert_eq!(cumulative_gas(&result.receipts[0]), 21_000, "deposit gas at {upgrade:?}");
        assert_eq!(
            cumulative_gas(&result.receipts[1]),
            21_000 + expected_standard_gas,
            "cumulative gas at {upgrade:?}"
        );
        assert_eq!(result.gas_used, 21_000 + expected_standard_gas, "block gas at {upgrade:?}");

        // Both transactions bumped the sender nonce (deposit → 1, standard → 2).
        assert_eq!(nonce(&mut evm, SENDER), 2, "{upgrade:?}");
        // The standard transaction's L1 data fee was collected into the vault (the deposit is exempt).
        assert!(balance(&mut evm, Predeploys::L1_FEE_VAULT) > U256::ZERO, "{upgrade:?}");
    }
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

/// Builds a Jovian executor with the given block gas limit and DA-footprint gas scalar, pricing
/// nonzero L1 data and operator fees.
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
            l1_base_fee: U256::from(1_000_000_000u64),
            l1_base_fee_scalar: U256::from(1_000),
            operator_fee_scalar: Some(U256::from(2_000)),
            operator_fee_constant: Some(U256::from(7)),
            da_footprint_gas_scalar: Some(U256::from(da_scalar)),
            ..Default::default()
        },
        ..Default::default()
    };
    let spec = BaseSpecId::new(BaseUpgrade::Jovian);
    let evm =
        Evm::new(spec, block, BaseEvmTypes::tx_registry(spec), db, Precompiles::base(spec.into()))
            .with_ext(preloaded_l1_fee_params(&block));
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

/// The DA footprint check reads the L1 fee parameters from the `L1Block` predeploy without caching
/// them, so a transaction it rejects leaves them for the next transaction to load.
#[test]
fn da_footprint_rejection_does_not_cache_fee_params() {
    let mut packed = [0u8; 32];
    packed[L1Block::DA_FOOTPRINT_GAS_SCALAR_OFFSET..][..2].copy_from_slice(&u16::MAX.to_be_bytes());
    let mut db = InMemoryDB::default();
    db.insert_account_storage(
        &Predeploys::L1_BLOCK_INFO,
        &L1Block::OPERATOR_FEE_SCALARS_SLOT,
        &U256::from_be_bytes(packed),
    );
    let spec = BaseSpecId::new(BaseUpgrade::Jovian);
    let block = BlockEnv::<BaseEvmTypes> { gas_limit: U256::from(1_000_000), ..Default::default() };
    let evm =
        Evm::new(spec, block, BaseEvmTypes::tx_registry(spec), db, Precompiles::base(spec.into()));
    let mut executor = BaseBlockExecutor::new(evm, BaseBlockExecutionCtx::default());
    let err = executor
        .execute_transaction(&jovian_transfer())
        .expect_err("a tx over the block DA footprint budget is rejected");
    assert!(format!("{err}").contains("DA footprint"), "got: {err}");
    assert_eq!(executor.evm_mut().ext().l1_fee_params, None);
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
fn base_tx_block_gas_reservation_includes_payer_auth() {
    // A payer auth blob (`K1 authenticator || data`) so the payer-auth reservation is non-zero.
    let mut payer_auth = TxBaseConstants::K1_AUTHENTICATOR.to_vec();
    payer_auth.extend_from_slice(&[0xab; 65]);
    let signed = TxBaseSigned::new(
        TxBase {
            gas_limit: 100_000,
            payer: Some(TARGET),
            sender: Some(SENDER),
            ..Default::default()
        },
        Bytes::from(TxBaseConstants::K1_AUTHENTICATOR.to_vec()),
        Bytes::from(payer_auth),
    );
    // The block admits the 100k gas limit alone, but not once the payer-auth reservation is added.
    let mut executor = executor_with_block_gas_limit(BaseSpecId::new(BaseUpgrade::Cobalt), 105_000);
    let err = executor
        .execute_transaction(&Recovered::new_unchecked(base_tx_envelope(signed), SENDER))
        .expect_err("payer-auth reservation pushes the Base tx over the block gas limit");
    assert!(format!("{err}").contains("more than the block's available gas"), "got: {err}");
}

/// The execution envelope of `signed`, carrying its EIP-2718 encoding.
fn base_tx_envelope(signed: TxBaseSigned) -> BaseTxEnvelope {
    let encoded = base_common_consensus::BaseTxEnvelope::Base(signed.clone()).encoded_2718();
    BaseTxEnvelope::base_tx(signed, encoded.into())
}

#[test]
fn rejects_base_tx_transaction_before_everest() {
    let signed = TxBaseSigned::new(
        TxBase { gas_limit: 100_000, sender: Some(SENDER), ..Default::default() },
        Bytes::from(TxBaseConstants::K1_AUTHENTICATOR.to_vec()),
        Bytes::new(),
    );
    let mut executor =
        executor_with_block_gas_limit(BaseSpecId::new(BaseUpgrade::Cobalt), 30_000_000);
    let err = executor
        .execute_transaction(&Recovered::new_unchecked(base_tx_envelope(signed), SENDER))
        .expect_err("Base transactions are not active before Everest");
    if cfg!(feature = "std") {
        assert!(format!("{err}").contains("not active before Everest"), "got: {err}");
    } else {
        assert!(
            matches!(err, HandlerError::UnsupportedTransactionType(0x79)),
            "no_std rejects Base tx as unsupported, got: {err}",
        );
    }
    assert!(executor.receipts().is_empty(), "a rejected transaction has no receipt");
}

/// A read-only simulation skips signature checks and fee settlement, so a block never executes
/// one, even where Base transactions are active.
#[test]
fn rejects_base_tx_simulation_in_block() {
    let signed = TxBaseSigned::new(
        TxBase { gas_limit: 100_000, ..Default::default() },
        Bytes::new(),
        Bytes::new(),
    );
    let encoded = base_common_consensus::BaseTxEnvelope::Base(signed.clone()).encoded_2718();
    let simulation = BaseTxEnvelope::base_tx_simulation(
        signed,
        encoded.into(),
        TxBaseSimulation { mode: TxBaseSimulationMode::Call, unsigned_open_payer: None },
    );
    let mut executor =
        executor_with_block_gas_limit(BaseSpecId::new(BaseUpgrade::Everest), 30_000_000);
    let err = executor
        .execute_transaction(&Recovered::new_unchecked(simulation, SENDER))
        .expect_err("a block must not execute a Base transaction simulation");
    assert!(format!("{err}").contains("simulation in block execution"), "got: {err}");
    assert!(executor.receipts().is_empty(), "a rejected transaction has no receipt");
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

/// `eth_simulateV1` passes an empty envelope with fallback bytes. With fee charging on, the
/// fallback must price the L1 data fee, operator fee, and DA footprint exactly as the real
/// envelope does.
#[test]
fn simulation_prices_fees_from_da_fallback() {
    let real = jovian_transfer();
    let enveloped = real.enveloped().cloned().expect("standard tx has an envelope");
    // `BaseTxEnvelope::standard` rejects empty bytes, so build the simulated envelope directly.
    let simulated = Recovered::new_unchecked(
        BaseTxEnvelope::Standard {
            tx: real.as_standard().cloned().unwrap(),
            enveloped: Bytes::new(),
        },
        SENDER,
    );
    let run = |tx: &Recovered<BaseTxEnvelope>| {
        let mut executor = jovian_executor(60_000_000, 1_000);
        let executed = executor
            .execute_transaction_without_commit_with_da_fallback(tx, || enveloped.to_vec())
            .expect("tx executes");
        let outcome = (executed.result.result.ext.clone(), executed.da_footprint);
        executor.commit_transaction(executed).expect("tx commits");
        let (mut evm, ..) = executor.finish();
        let vaults = [Predeploys::L1_FEE_VAULT, Predeploys::OPERATOR_FEE_VAULT, SENDER]
            .map(|vault| balance(&mut evm, vault));
        (outcome, vaults)
    };
    let expected = run(&real);
    assert!(expected.0.0.l1_fee > U256::ZERO, "the real envelope pays an L1 data fee");
    assert_eq!(run(&simulated), expected, "the fallback bytes must price the simulated tx");
}

/// An EVM reused with a fresh block env at the same height, as when a payload at that height is
/// rebuilt, reloads the L1 fee parameters from the `L1Block` predeploy rather than pricing with
/// the new env's empty extension.
#[test]
fn fresh_block_env_at_same_height_reloads_fee_params() {
    let mut scalars = [0u8; 32];
    scalars[L1Block::BASE_FEE_SCALAR_OFFSET..][..4].copy_from_slice(&1_000u32.to_be_bytes());
    let mut db = InMemoryDB::default();
    db.insert_account_info(
        &SENDER,
        evm2::AccountInfo { balance: U256::from(10u128.pow(18)), ..Default::default() },
    );
    for (slot, value) in [
        (L1Block::L1_BASE_FEE_SLOT, U256::from(1_000_000_000u64)),
        (L1Block::ECOTONE_L1_FEE_SCALARS_SLOT, U256::from_be_bytes(scalars)),
    ] {
        db.insert_account_storage(&Predeploys::L1_BLOCK_INFO, &slot, &value);
    }
    let spec = BaseSpecId::new(BaseUpgrade::Isthmus);
    let block = BlockEnv::<BaseEvmTypes> { beneficiary: COINBASE, ..Default::default() };
    let mut evm =
        Evm::new(spec, block, BaseEvmTypes::tx_registry(spec), db, Precompiles::base(spec.into()));
    let l1_fee = |evm: &mut Evm<'static, BaseEvmTypes>, nonce: u64| {
        let tx = TxEnvelope::Eip1559(TxEip1559 {
            chain_id: 1,
            nonce,
            gas_limit: 100_000,
            max_fee_per_gas: 1_000,
            to: TxKind::Call(TARGET),
            ..Default::default()
        });
        let envelope = BaseTxEnvelope::standard(tx, Bytes::from(vec![0x02u8; 120]));
        evm.transact(&Recovered::new_unchecked(envelope, SENDER)).unwrap().commit().ext.l1_fee
    };
    let first = l1_fee(&mut evm, 0);
    assert!(first > U256::ZERO, "the predeploy's parameters price an L1 data fee");
    evm.set_block(block);
    assert_eq!(l1_fee(&mut evm, 1), first, "the fresh block env must reload the parameters");
}
