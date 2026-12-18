//! Base transaction handler hooks.

use alloy_consensus::Transaction;
use alloy_primitives::{Address, U256};
use base_common_consensus::Predeploys;
use base_common_genesis::BaseFeature;
use evm2::{
    AnyError, Evm, EvmFeatures, TxResult, Version,
    ethereum::{
        charge_upfront,
        eip8141::{FrameGas, PreparedFrameTx},
        finalize_gas,
    },
    handler::{GasSettlement, TxHandlerHooks},
    interpreter::Host,
    registry::{FrameTransactionError, HandlerError, HandlerResult},
};

use crate::{BaseEvmTypes, MeteredGas, transaction::BaseTxEnvelope};

/// Base transaction handler hooks.
///
/// For non-deposit transactions these charge the OP-stack L1 data fee and the Isthmus operator
/// fee alongside the standard upfront gas cost, and distribute the collected fees to their
/// vaults at settlement (L1 data fee → [`Predeploys::L1_FEE_VAULT`], base fee →
/// [`Predeploys::BASE_FEE_VAULT`], operator fee → [`Predeploys::OPERATOR_FEE_VAULT`]); the
/// coinbase priority fee and caller gas refund keep the default Ethereum behavior. Deposits are
/// funded on L1 and exempt (and never routed through these hooks).
///
/// With [`EvmFeatures::BALANCE_CHECK`] off (simulation), [`EvmFeatures::BALANCE_TOP_UP`] must be
/// off too, or the transaction fails: these hooks apply the Base simulation
/// rule themselves, charging the fees from the caller's own balance and lifting it to at least
/// `value` only when fees are charged. [`BaseTxHandlerHooks::disable_balance_check`] clears both.
#[derive(Clone, Copy, Debug, Default)]
pub struct BaseTxHandlerHooks;

impl BaseTxHandlerHooks {
    /// Turns off balance checks for simulation, clearing [`EvmFeatures::BALANCE_CHECK`] and
    /// [`EvmFeatures::BALANCE_TOP_UP`] together as these hooks require.
    pub fn disable_balance_check(version: &mut Version) {
        version.features.remove(EvmFeatures::BALANCE_CHECK | EvmFeatures::BALANCE_TOP_UP);
    }

    /// Returns the L1 data fee for `envelope` at the active Base upgrade, priced over the full
    /// EIP-2718 transaction. Deposits are funded on L1 and exempt (zero).
    fn l1_fee(host: &mut Evm<'_, BaseEvmTypes>, envelope: &BaseTxEnvelope) -> U256 {
        let Some(enveloped) = envelope.enveloped() else {
            return U256::ZERO;
        };
        let upgrade = host.config_spec_id().upgrade();
        if upgrade.is_feature_enabled(BaseFeature::FastLzL1Fees)
            && let Some(size) = envelope.fastlz_size()
        {
            return host
                .block_env()
                .ext
                .calculate_tx_l1_cost_fjord_with_fastlz_size(enveloped, size);
        }
        host.block_env().ext.calculate_tx_l1_cost(enveloped, upgrade)
    }

    /// Returns the Isthmus operator fee for `envelope` over `gas`. Zero for deposits and before
    /// Isthmus.
    ///
    /// The operator fee is an Isthmus feature; `L1FeeParams::operator_fee_charge` computes it
    /// unconditionally, so the Isthmus gate is applied here (matching the reference, which gates
    /// in its `reward_beneficiary`). The Base upgrade ladder is discriminant-ordered.
    fn operator_fee(host: &mut Evm<'_, BaseEvmTypes>, envelope: &BaseTxEnvelope, gas: u64) -> U256 {
        let Some(enveloped) = envelope.enveloped() else {
            return U256::ZERO;
        };
        let upgrade = host.config_spec_id().upgrade();
        if !upgrade.is_feature_enabled(BaseFeature::OperatorFee) {
            return U256::ZERO;
        }
        host.block_env().ext.operator_fee_charge(enveloped, U256::from(gas), upgrade)
    }

    /// Rejects the transaction when `caller` cannot cover the full upfront charge — the maximum
    /// gas cost, the transferred value, and the OP-stack L1 data and operator fees.
    ///
    /// The framework's `validate_sender_and_bump_nonce` already rejects a caller that cannot cover
    /// the gas cost and value, but it is unaware of the L1 and operator fees charged here, and
    /// [`charge_upfront`] saturates at zero. Without this guard an underfunded caller would be
    /// charged its whole balance instead of the transaction failing; reject the transaction instead.
    ///
    /// With balance checks disabled (simulation) the caller only has to cover the L1 and operator
    /// fees. A no-op for deposits (funded on L1 and exempt) and when fee charging is
    /// disabled.
    fn ensure_can_pay_fees(
        host: &mut Evm<'_, BaseEvmTypes>,
        envelope: &BaseTxEnvelope,
        caller: Address,
        l1_fee: U256,
        operator_fee: U256,
    ) -> HandlerResult<()> {
        let Some(tx) = envelope.as_standard() else {
            return Ok(());
        };
        if !host.feature(EvmFeatures::FEE_CHARGE) {
            return Ok(());
        }
        let fees = l1_fee.saturating_add(operator_fee);
        let required = if host.feature(EvmFeatures::BALANCE_CHECK) {
            U256::from(tx.gas_limit())
                .saturating_mul(U256::from(tx.max_fee_per_gas()))
                .saturating_add(tx.value())
                .saturating_add(fees)
        } else {
            fees
        };
        let balance = host.state_mut().account(&caller)?.balance();
        if balance < required {
            return Err(HandlerError::InsufficientFunds { fee: required, balance });
        }
        Ok(())
    }

    /// Credits `amount` to `recipient`'s balance.
    fn credit(
        host: &mut Evm<'_, BaseEvmTypes>,
        recipient: Address,
        amount: U256,
    ) -> HandlerResult<()> {
        host.state_mut().account(&recipient)?.add_balance(amount);
        Ok(())
    }
}

impl TxHandlerHooks<BaseEvmTypes> for BaseTxHandlerHooks {
    fn before_frame_execution(
        host: &mut Evm<'_, BaseEvmTypes>,
        envelope: &BaseTxEnvelope,
        _prepared: &PreparedFrameTx,
    ) -> HandlerResult<()> {
        MeteredGas::clear();
        let tx = envelope.frame_transaction().expect("frame handler requires a frame payload");
        // EVM2's empty-proof mode also covers secp256k1. Never allow it to act
        // as authentication without an exact, independently verified PQ claim.
        #[cfg(feature = "devnet-pq")]
        if host.version().chain_id == base_common_consensus::PqAuth::CHAIN
            && host.feature(EvmFeatures::FRAME_PROOF_PLACEHOLDERS)
            && !base_common_consensus::PqAuth::permits(tx)
        {
            return Err(FrameTransactionError::ProofFrameFailed.into());
        }
        if !tx.blob_versioned_hashes.is_empty() {
            return Err(HandlerError::TooManyBlobs {
                have: tx.blob_versioned_hashes.len(),
                max: 0,
            });
        }
        if !host.feature(EvmFeatures::FEE_CHARGE) {
            return Ok(());
        }
        // PreparedFrameTx keeps its gas reservation private. Use the same active schedule,
        // not the fixed wire gas limit. APPROVE escrows only the native maximum cost.
        let maximum = FrameGas::calculate(tx, host.version())?.maximum;
        let gas = U256::from(maximum);
        let budget = tx.fees.max_fee;
        let base = host.block_env().basefee.saturating_mul(gas).min(budget);
        let tip = tx.fees.max_priority_fee_per_gas.saturating_mul(gas).min(budget - base);
        let l1_fee = Self::l1_fee(host, envelope);
        let operator_fee = Self::operator_fee(host, envelope, maximum);
        let required = (base + tip)
            .checked_add(l1_fee)
            .and_then(|v| v.checked_add(operator_fee))
            .ok_or(FrameTransactionError::PaymentOverflow)?;
        if required > budget {
            return Err(HandlerError::FrameFeeBudgetTooLow { required, got: budget });
        }
        let ext = host.ext_mut();
        ext.frame_maximum = maximum;
        ext.l1_fee = l1_fee;
        ext.operator_fee = operator_fee;
        Ok(())
    }

    fn settle_frame_transaction(
        host: &mut Evm<'_, BaseEvmTypes>,
        _envelope: &BaseTxEnvelope,
        _prepared: &PreparedFrameTx,
        mut result: TxResult<BaseEvmTypes>,
    ) -> HandlerResult<TxResult<BaseEvmTypes>> {
        let metered = result.tx_gas_used();
        result.ext.metered_gas = Some(metered);
        if host.feature(EvmFeatures::FEE_CHARGE) {
            let frame = result.frame.as_ref().ok_or(FrameTransactionError::MissingPayer)?;
            let fees = *host.ext();
            // Everest consumes the entire native escrow. Only the Base extras remain due,
            // from the approved payer after rollback handling and before any credits.
            let extra = fees.l1_fee + fees.operator_fee;
            let balance = host.state_mut().account(&frame.payer)?.balance();
            if balance < extra {
                return Err(HandlerError::InsufficientFunds { fee: extra, balance });
            }
            charge_upfront(host, frame.payer, extra)?;
            let base = host
                .block_env()
                .basefee
                .saturating_mul(U256::from(fees.frame_maximum))
                .min(frame.precharge);
            let beneficiary = host.block().beneficiary;
            Self::credit(host, beneficiary, frame.precharge - base)?;
            Self::credit(host, Predeploys::BASE_FEE_VAULT, base)?;
            Self::credit(host, Predeploys::L1_FEE_VAULT, fees.l1_fee)?;
            Self::credit(host, Predeploys::OPERATOR_FEE_VAULT, fees.operator_fee)?;
            result.ext.l1_fee = fees.l1_fee;
            result.ext.regular_gas = Some(result.execution_gas_spent());
            result.total_gas_spent = fees.frame_maximum;
            result.refunded = 0;
        }
        MeteredGas::new(metered).set();
        Ok(result)
    }

    fn before_execution(
        host: &mut Evm<'_, BaseEvmTypes>,
        envelope: &BaseTxEnvelope,
        caller: Address,
        upfront_fee: U256,
    ) -> HandlerResult<()> {
        // Charge the upfront gas cost, the L1 data fee, and the operator fee (on the gas limit)
        // from the caller. Both fees are stashed for settlement so it charges/refunds against the
        // exact amounts collected here, without recomputing them.
        MeteredGas::clear();
        if !host.feature(EvmFeatures::FEE_CHARGE) {
            return Ok(());
        }
        let l1_fee = Self::l1_fee(host, envelope);
        let operator_fee = Self::operator_fee(host, envelope, envelope.gas_limit());
        if !host.feature(EvmFeatures::BALANCE_CHECK) && host.feature(EvmFeatures::BALANCE_TOP_UP) {
            return Err(HandlerError::Fatal(AnyError::from(
                "BALANCE_TOP_UP must be disabled with BALANCE_CHECK",
            )));
        }
        let ext = host.ext_mut();
        ext.l1_fee = l1_fee;
        ext.operator_fee = operator_fee;
        // `validate_sender_and_bump_nonce` only checks the gas cost and value; the L1 and operator
        // fees are charged on top here via `charge_upfront`'s saturating subtraction, so reject an
        // underfunded caller up front rather than silently drain its balance.
        Self::ensure_can_pay_fees(host, envelope, caller, l1_fee, operator_fee)?;
        charge_upfront(
            host,
            caller,
            upfront_fee.saturating_add(l1_fee).saturating_add(operator_fee),
        )?;
        // With balance checks disabled and fees charged, Base keeps the caller able to send
        // `value` after the charge (it is not consensus critical; simulation relies on it).
        if !host.feature(EvmFeatures::BALANCE_CHECK) {
            let value = envelope.as_standard().map_or(U256::ZERO, |tx| tx.value());
            let mut account = host.state_mut().account(&caller)?;
            if account.balance() < value {
                account.set_balance(value);
            }
        }
        Ok(())
    }

    fn settle_transaction(
        host: &mut Evm<'_, BaseEvmTypes>,
        envelope: &BaseTxEnvelope,
        gas: GasSettlement<BaseEvmTypes>,
    ) -> HandlerResult<TxResult<BaseEvmTypes>> {
        let caller = gas.caller;
        let basefee = host.block_env().basefee;
        let l1_fee = host.ext().l1_fee;
        // The operator fee charged upfront (on the gas limit), stashed in before_execution.
        let operator_fee_charged = host.ext().operator_fee;

        let limit = gas.gas_limit;
        let price = gas.gas_price;
        let mut result = finalize_gas(host, gas)?;
        let metered = result.tx_gas_used();
        result.ext.metered_gas = Some(metered);
        MeteredGas::new(metered).set();
        if !host.feature(EvmFeatures::FEE_CHARGE) {
            return Ok(result);
        }
        // Everest bills the entire reservation, including the portion ordinarily refunded.
        if host.config_spec_id().is_feature_enabled(BaseFeature::GasLimitBilling) {
            // Capacity uses pre-refund execution, not the amount billed to the sender.
            result.ext.regular_gas = Some(result.execution_gas_spent());
            result.total_gas_spent = limit;
            result.refunded = 0;
        }
        let gas_used = result.tx_gas_used();
        let beneficiary = host.block().beneficiary;
        Self::credit(host, caller, U256::from(limit.saturating_sub(gas_used)) * price)?;
        Self::credit(host, beneficiary, U256::from(gas_used) * price.saturating_sub(basefee))?;

        // Refund the operator fee down from the amount charged (on the gas limit) to the gas
        // actually used; the net is credited to the operator-fee vault below.
        let operator_fee_used = Self::operator_fee(host, envelope, gas_used);
        let operator_fee_refund = operator_fee_charged.saturating_sub(operator_fee_used);
        Self::credit(host, caller, operator_fee_refund)?;

        // Distribute the collected OP-stack fees to their vaults.
        Self::credit(host, Predeploys::L1_FEE_VAULT, l1_fee)?;
        Self::credit(
            host,
            Predeploys::BASE_FEE_VAULT,
            basefee.saturating_mul(U256::from(gas_used)),
        )?;
        Self::credit(host, Predeploys::OPERATOR_FEE_VAULT, operator_fee_used)?;

        result.ext.l1_fee = l1_fee;
        Ok(result)
    }
}
