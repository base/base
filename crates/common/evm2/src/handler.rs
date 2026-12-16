//! Base transaction handler hooks.

use alloy_consensus::Transaction;
use alloy_primitives::{Address, U256};
use base_common_consensus::Predeploys;
use base_common_genesis::BaseFeature;
use evm2::{
    AnyError, Evm, EvmFeatures, TxResult, Version,
    ethereum::{charge_upfront, default_settle_gas},
    handler::{GasSettlement, TxHandlerHooks},
    interpreter::Host,
    registry::{HandlerError, HandlerResult},
    version::GasId,
};

use crate::{BaseEvmTypes, L1Block, transaction::BaseTxEnvelope};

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
/// off too, or the transaction fails: revm never tops the caller up, and these hooks apply its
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
        L1Block::tx_l1_fee(host, enveloped)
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
    /// The framework's `validate_sender_and_bump_nonce` already rejects a caller that cannot cover the gas cost
    /// and value, but it is unaware of the L1 and operator fees charged here, and
    /// [`charge_upfront`] saturates at zero. Without this guard an underfunded caller would be
    /// charged its whole balance instead of the transaction failing; this mirrors the revm reference, which rejects such a caller with `LackOfFundForMaxFee`.
    ///
    /// With balance checks disabled (simulation) the caller only has to cover the L1 and operator
    /// fees, as in revm. A no-op for deposits (funded on L1 and exempt) and when fee charging is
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
    fn before_execution(
        host: &mut Evm<'_, BaseEvmTypes>,
        envelope: &BaseTxEnvelope,
        caller: Address,
        upfront_fee: U256,
    ) -> HandlerResult<()> {
        // Charge the upfront gas cost, the L1 data fee, and the operator fee (on the gas limit)
        // from the caller. Both fees are stashed for settlement so it charges/refunds against the
        // exact amounts collected here, without recomputing them.
        host.ext_mut().tx_origin = caller;
        L1Block::ensure_fee_params(host)?;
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
        // With balance checks disabled and fees charged, revm keeps the caller able to send
        // `value` after the charge (it is not consensus critical; simulation relies on it).
        if host.feature(EvmFeatures::FEE_CHARGE) && !host.feature(EvmFeatures::BALANCE_CHECK) {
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
        mut gas: GasSettlement<BaseEvmTypes>,
    ) -> HandlerResult<TxResult<BaseEvmTypes>> {
        // The gas this transaction metered: what it is charged, and its receipt reports, without
        // gas-limit billing (`max(spent - capped refund, floor)`, as `finalize_gas` computes it).
        // Reported in the result for the builder's transaction events; nothing on the consensus
        // path reads it.
        let refund_quotient = host.version().gas_params.get(GasId::MaxRefundQuotient);
        let spent = gas
            .gas_limit
            .saturating_sub(gas.result.gas.remaining())
            .saturating_sub(gas.result.gas.reservoir());
        let metered = spent
            .saturating_sub(gas.result.final_refund(gas.gas_limit, refund_quotient))
            .max(gas.floor_gas);

        // Gas-limit billing: a non-deposit transaction is billed, and reported, for the whole
        // `gas_limit` it reserved. Spending the remaining gas and dropping the refund counter
        // before settlement makes every fee, refund and receipt path below observe
        // `gas_used == gas_limit`, matching the revm reference's `BaseHandler::refund`.
        // Fee-charge-disabled simulation (`eth_call`, `eth_estimateGas`) keeps metered gas so
        // estimation still finds the gas a call needs.
        let bill_gas_limit =
            host.config_spec_id().upgrade().is_feature_enabled(BaseFeature::GasLimitBilling)
                && host.feature(EvmFeatures::FEE_CHARGE);
        if bill_gas_limit {
            gas.result.gas.spend_all();
            gas.result.gas.set_refunded(0);
        }
        let caller = gas.caller;
        let basefee = host.block_env().basefee;
        let l1_fee = host.ext().l1_fee;
        // The operator fee charged upfront (on the gas limit), stashed in before_execution.
        let operator_fee_charged = host.ext().operator_fee;

        // Default settlement refunds the caller's unused gas and pays the coinbase the priority
        // fee. The base fee is credited to its vault below (the OP-stack does not burn it).
        let mut result = default_settle_gas(host, gas)?;
        let gas_used = result.tx_gas_used();
        debug_assert!(bill_gas_limit || gas_used == metered, "metered gas mirrors finalize_gas");

        if host.feature(EvmFeatures::FEE_CHARGE) {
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
            // Only a charged L1 fee is reported; with fee charging off nothing was collected.
            result.ext.l1_fee = l1_fee;
        }

        result.ext.metered_gas_used = Some(metered);
        Ok(result)
    }
}
