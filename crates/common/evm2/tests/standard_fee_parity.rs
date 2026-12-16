//! Differential parity harness for standard-transaction fee distribution.
//!
//! Runs the same EIP-1559 transaction through the `base-common-evm2` handler hooks and the
//! revm-based `base-common-evm` reference, asserting the two engines agree on the fee outcome:
//! success, gas used, and the post-state balances of the caller, the coinbase, and the three
//! OP-stack fee vaults (L1 / base fee / operator fee).
//!
//! The transaction fields (from the decoded tx) drive execution and the same arbitrary
//! enveloped bytes drive the L1 data-fee byte count on both sides, so no signing is needed.
//! Swept across Ecotone, Fjord, Isthmus, and Jovian to exercise each fee branch (linear vs
//! `FastLZ` L1 cost, and the Isthmus/Jovian operator-fee formulas).

use std::collections::BTreeMap;

use alloy_consensus::{TxEip1559, transaction::Recovered};
use alloy_primitives::{Address, Bytes, TxKind, U256};
use base_common_consensus::Predeploys;
use base_common_evm::{
    BaseSpecId as RevmBaseSpecId, BaseTransaction, Builder, DefaultBase, L1BlockInfo, MeteredGas,
};
use base_common_evm2::{BaseEvmExt, BaseEvmTypes, BaseSpecId, BaseTxEnvelope, BaseTxHandlerHooks};
use base_common_genesis::BaseUpgrade;
use base_common_l1_fees::L1FeeParams;
use evm2::{
    Evm, EvmFeatures, ExecutionConfig, Precompiles, Version, env::BlockEnv, ethereum::TxEnvelope,
    evm::InMemoryDB, registry::HandlerError,
};
use revm::{
    ExecuteEvm,
    context::{BlockEnv as RevmBlockEnv, CfgEnv, Context, TxEnv},
    context_interface::result::ResultAndState,
    database::InMemoryDB as RevmDb,
    state::AccountInfo as RevmAccountInfo,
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
const L1_BASE_FEE_SCALAR: u64 = 1_000;
const OPERATOR_FEE_SCALAR: u64 = 2_000;
const OPERATOR_FEE_CONSTANT: u64 = 7;
/// The whole execution fork ladder, covering each distinct fee branch: pre-Ecotone (overhead L1
/// cost), Ecotone (linear L1 cost), Fjord (FastLZ-estimated L1 cost), Isthmus (operator fee), and
/// Jovian (operator fee × multiplier), plus the Base-specific upgrades after it.
const FORKS: [BaseUpgrade; 14] = BaseUpgrade::EXECUTION_VARIANTS;

/// Arbitrary EIP-2718-shaped bytes priced for the L1 data fee (same on both engines).
fn enveloped() -> Bytes {
    Bytes::from(vec![0x02u8; 120])
}

/// The fee accounts whose post-state is compared across engines.
const fn fee_accounts() -> [Address; 5] {
    [
        SENDER,
        COINBASE,
        Predeploys::L1_FEE_VAULT,
        Predeploys::BASE_FEE_VAULT,
        Predeploys::OPERATOR_FEE_VAULT,
    ]
}

/// Marks the block environment's L1 fee parameters as already loaded for block 0, like the revm
/// reference's preloaded `L1BlockInfo { l2_block: Some(0), .. }`, so execution prices fees from
/// them instead of reading the (empty) `L1Block` predeploy.
fn preloaded_l1_fee_params() -> BaseEvmExt {
    BaseEvmExt { l1_fee_params_block: Some(U256::ZERO), ..Default::default() }
}

#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    success: bool,
    gas_used: u64,
    /// The gas metered before gas-limit billing, as reported for the builder's events.
    metered_gas_used: Option<u64>,
    balances: BTreeMap<Address, U256>,
}

fn l1_fee_params() -> L1FeeParams {
    L1FeeParams {
        l1_base_fee: U256::from(L1_BASE_FEE),
        l1_base_fee_scalar: U256::from(L1_BASE_FEE_SCALAR),
        operator_fee_scalar: Some(U256::from(OPERATOR_FEE_SCALAR)),
        operator_fee_constant: Some(U256::from(OPERATOR_FEE_CONSTANT)),
        ..Default::default()
    }
}

/// The EIP-1559 transfer exercised by the harness, paired with its enveloped bytes.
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

/// Builds an evm2 instance at `upgrade` with `SENDER` funded to `balance`.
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
        .with_ext(preloaded_l1_fee_params())
}

/// Runs the EIP-1559 transfer through evm2 at `upgrade` and captures the fee outcome.
fn run_evm2(upgrade: BaseUpgrade) -> Outcome {
    let mut evm = build_evm2(upgrade, U256::from(10u128.pow(18)));
    let envelope = eip1559_envelope();
    let result = evm.transact(&Recovered::new_unchecked(envelope, SENDER)).unwrap().commit();

    let balances = fee_accounts()
        .into_iter()
        .map(|address| {
            let balance = evm
                .state_mut()
                .account_info_untracked(&address)
                .unwrap()
                .map(|info| info.balance)
                .unwrap_or_default();
            (address, balance)
        })
        .collect();

    Outcome {
        success: result.status,
        gas_used: result.tx_gas_used(),
        metered_gas_used: result.ext.metered_gas_used,
        balances,
    }
}

/// Runs the same transfer through the revm reference at `upgrade`.
fn run_revm(upgrade: BaseUpgrade) -> Outcome {
    let mut db = RevmDb::default();
    db.insert_account_info(
        SENDER,
        RevmAccountInfo { balance: U256::from(10u128.pow(18)), nonce: 0, ..Default::default() },
    );
    let params = l1_fee_params();
    let ctx = Context::base()
        .with_db(db)
        .with_chain(L1BlockInfo {
            l2_block: Some(U256::ZERO),
            l1_base_fee: params.l1_base_fee,
            l1_base_fee_scalar: params.l1_base_fee_scalar,
            operator_fee_scalar: params.operator_fee_scalar,
            operator_fee_constant: params.operator_fee_constant,
            ..Default::default()
        })
        .with_block(RevmBlockEnv { basefee: BASEFEE, beneficiary: COINBASE, ..Default::default() })
        .with_cfg(CfgEnv::new_with_spec(RevmBaseSpecId::new(upgrade)));
    let mut evm = ctx.build_base();

    let tx = BaseTransaction::builder()
        .base(
            // Leave tx_type unset: the builder infers EIP-1559 from the priority fee, and (unlike
            // an explicit type) build_fill then keeps the enveloped bytes we provide instead of
            // overriding them with a `[0x00]` placeholder.
            TxEnv::builder()
                .caller(SENDER)
                .nonce(0)
                .chain_id(Some(CHAIN_ID))
                .kind(TxKind::Call(TARGET))
                .gas_limit(GAS_LIMIT)
                .max_fee_per_gas(MAX_FEE)
                .gas_priority_fee(Some(PRIORITY_FEE)),
        )
        .enveloped_tx(Some(enveloped()))
        .build_fill();
    let ResultAndState { result, state } = evm.transact(tx).unwrap();
    let metered_gas_used = MeteredGas::take().map(|metered| metered.gas_used);

    let balances = fee_accounts()
        .into_iter()
        .map(|address| {
            let balance = state.get(&address).map(|a| a.info.balance).unwrap_or_default();
            (address, balance)
        })
        .collect();

    Outcome {
        success: result.is_success(),
        gas_used: result.tx_gas_used(),
        metered_gas_used,
        balances,
    }
}

#[test]
fn standard_transaction_fee_distribution_matches_revm() {
    for upgrade in FORKS {
        let evm2 = run_evm2(upgrade);
        let revm = run_revm(upgrade);
        assert_eq!(evm2, revm, "standard-tx fee distribution diverged at {upgrade:?}");
    }
}

/// A caller funded for the gas cost but not the additional L1 and operator fees must have its
/// transaction rejected, matching the revm reference's `LackOfFundForMaxFee`. Without the
/// affordability check `charge_upfront`'s saturating subtraction would silently drain the
/// caller's balance instead of failing the transaction.
#[test]
fn underfunded_caller_is_rejected_not_wrapped() {
    // Exactly the max gas cost (gas_limit * max_fee), with zero value: enough to clear the
    // framework's sender validation, but nothing left for the L1 or operator fee charged on top.
    let balance = U256::from(GAS_LIMIT) * U256::from(MAX_FEE);
    let mut evm = build_evm2(BaseUpgrade::Isthmus, balance);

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
            if fee == balance + fees && got == balance),
        "got {error:?}",
    );

    // The rejected transaction must not have touched the caller's balance (in particular, it must
    // not have wrapped to a spurious value).
    let balance_after = evm
        .state_mut()
        .account_info_untracked(&SENDER)
        .unwrap()
        .map(|info| info.balance)
        .unwrap_or_default();
    assert_eq!(balance_after, balance, "rejected tx must leave the caller balance untouched");
}

/// With balance checks disabled (simulation) and fees charged, the caller must still cover the L1
/// and operator fees from its own balance, then pays what gas it can and is lifted to at least
/// `value`, as in revm. With fee charging also off, revm leaves the balance alone. The max fee is
/// high enough that the fees sit below the max upfront cost, so a top-up to that cost would hide
/// an unaffordable fee.
#[test]
fn balance_check_disabled_matches_revm() {
    let value = U256::from(1_000_000);
    let max_fee = 10_000_000;
    let params = l1_fee_params();
    let fees = params.calculate_tx_l1_cost(&enveloped(), BaseUpgrade::Isthmus)
        + params.operator_fee_charge(&enveloped(), U256::from(GAS_LIMIT), BaseUpgrade::Isthmus);
    let gas_cost = U256::from(GAS_LIMIT) * U256::from(u128::from(BASEFEE) + PRIORITY_FEE);
    assert!(fees < U256::from(GAS_LIMIT) * U256::from(max_fee), "fees must be below max upfront");
    // Empty, short of the fees, exactly the fees, and the fees plus more than the gas.
    let balances = [U256::ZERO, fees / U256::from(2), fees, fees + gas_cost * U256::from(2)];
    for (fee_charge, balance) in [true, false].into_iter().flat_map(|f| balances.map(|b| (f, b))) {
        let evm2 = {
            let spec = BaseSpecId::new(BaseUpgrade::Isthmus);
            let mut version = Version::new(spec.into());
            BaseTxHandlerHooks::disable_balance_check(&mut version);
            version.features.set(EvmFeatures::FEE_CHARGE, fee_charge);
            let mut db = InMemoryDB::default();
            db.insert_account_info(&SENDER, evm2::AccountInfo { balance, ..Default::default() });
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
            .with_ext(preloaded_l1_fee_params());
            let tx = TxEnvelope::Eip1559(TxEip1559 {
                chain_id: CHAIN_ID,
                gas_limit: GAS_LIMIT,
                max_fee_per_gas: max_fee,
                max_priority_fee_per_gas: PRIORITY_FEE,
                to: TxKind::Call(TARGET),
                value,
                ..Default::default()
            });
            let envelope = BaseTxEnvelope::standard(tx, enveloped());
            let status = evm
                .transact(&Recovered::new_unchecked(envelope, SENDER))
                .map(|executed| executed.commit().status);
            status.map(|status| {
                let [sender, target] = [SENDER, TARGET].map(|address| {
                    evm.state_mut()
                        .account_info_untracked(&address)
                        .unwrap()
                        .map(|info| info.balance)
                        .unwrap_or_default()
                });
                (status, sender, target)
            })
        };
        let revm = {
            let mut db = RevmDb::default();
            db.insert_account_info(SENDER, RevmAccountInfo { balance, ..Default::default() });
            let mut cfg = CfgEnv::new_with_spec(RevmBaseSpecId::new(BaseUpgrade::Isthmus));
            cfg.disable_balance_check = true;
            cfg.disable_fee_charge = !fee_charge;
            let mut evm = Context::base()
                .with_db(db)
                .with_chain(L1BlockInfo {
                    l2_block: Some(U256::ZERO),
                    l1_base_fee: params.l1_base_fee,
                    l1_base_fee_scalar: params.l1_base_fee_scalar,
                    operator_fee_scalar: params.operator_fee_scalar,
                    operator_fee_constant: params.operator_fee_constant,
                    ..Default::default()
                })
                .with_block(RevmBlockEnv {
                    basefee: BASEFEE,
                    beneficiary: COINBASE,
                    ..Default::default()
                })
                .with_cfg(cfg)
                .build_base();
            let tx = BaseTransaction::builder()
                .base(
                    TxEnv::builder()
                        .caller(SENDER)
                        .chain_id(Some(CHAIN_ID))
                        .kind(TxKind::Call(TARGET))
                        .gas_limit(GAS_LIMIT)
                        .max_fee_per_gas(max_fee)
                        .gas_priority_fee(Some(PRIORITY_FEE))
                        .value(value),
                )
                .enveloped_tx(Some(enveloped()))
                .build_fill();
            evm.transact(tx).ok().map(|ResultAndState { result, state }| {
                let [sender, target] = [SENDER, TARGET]
                    .map(|address| state.get(&address).map(|a| a.info.balance).unwrap_or_default());
                (result.is_success(), sender, target)
            })
        };
        // A caller short of the fees is rejected when fees are charged; otherwise evm2 executes
        // like revm.
        if fee_charge && balance < fees {
            assert_eq!(
                evm2,
                Err(HandlerError::InsufficientFunds { fee: fees, balance }),
                "balance {balance}"
            );
            assert_eq!(revm, None, "balance {balance}");
        } else {
            assert_eq!(evm2.ok(), revm, "balance {balance}, fee charge {fee_charge}");
        }
    }
}
