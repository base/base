//! Base transaction registry.

use alloy_eips::eip2718::EIP8141_TX_TYPE_ID;
use alloy_primitives::U256;
use base_common_consensus::{DEPOSIT_TX_TYPE_ID, TxDeposit};
use base_common_genesis::BaseFeature;
use evm2::{
    Evm, EvmFeatures, SpecId, TxResult,
    env::TxEnvExt,
    ethereum::{
        TxEnvelope, eip1559, eip2930, eip7702, eip8141::FrameHandler, execute_initial_frame,
        finalize_gas, initial_gas_and_reservoir, intrinsic_and_floor_gas, legacy,
        prepare_initial_frame, validate_execution_gas_limit_cap, warm_base_accounts,
    },
    evm::StateCheckpoint,
    handler::GasSettlement,
    interpreter::{GasTracker, InstrStop},
    registry::{HandlerError, HandlerResult, TxRegistry, TxRequest, handler},
};

use crate::{
    BaseEvmTypes, BaseSpecId, BaseTxEnvelope, BaseTxHandlerHooks, BaseTxResultExt, MeteredGas,
};

impl BaseEvmTypes {
    /// Builds the Base transaction registry for `spec`.
    ///
    /// Registers the deposit handler (type `0x7e`) and the standard Ethereum
    /// transaction handlers (legacy/2930/1559, plus 7702 once `spec` enables
    /// Prague and 8141 at Zenith; EIP-4844 blob transactions are unsupported on Base and
    /// intentionally omitted), the latter wired with [`BaseTxHandlerHooks`] so
    /// non-deposit transactions run the L1 fee settlement path. Unregistered
    /// types are rejected with [`HandlerError::UnsupportedTransactionType`].
    pub fn tx_registry(spec: BaseSpecId) -> TxRegistry<Self, TxResult<Self>> {
        let mut registry = TxRegistry::new().with_handler(
            DEPOSIT_TX_TYPE_ID,
            BaseTxEnvelope::as_deposit,
            handler(|_| Ok(()), |req, ()| Self::handle_deposit(req)),
        );
        registry.register(
            0,
            |tx: &BaseTxEnvelope| tx.as_standard().and_then(TxEnvelope::as_legacy),
            handler(
                legacy::prepare_with_hooks::<Self, BaseTxHandlerHooks>,
                legacy::execute_prepared::<Self, BaseTxHandlerHooks>,
            ),
        );
        registry.register(
            1,
            |tx: &BaseTxEnvelope| tx.as_standard().and_then(TxEnvelope::as_eip2930),
            handler(
                eip2930::prepare_with_hooks::<Self, BaseTxHandlerHooks>,
                eip2930::execute_prepared::<Self, BaseTxHandlerHooks>,
            ),
        );
        registry.register(
            2,
            |tx: &BaseTxEnvelope| tx.as_standard().and_then(TxEnvelope::as_eip1559),
            handler(
                eip1559::prepare_with_hooks::<Self, BaseTxHandlerHooks>,
                eip1559::execute_prepared::<Self, BaseTxHandlerHooks>,
            ),
        );
        // Type 3 (EIP-4844 blob transactions) is intentionally not registered:
        // Base rejects blob transactions, so no handler exists for them.
        // Set-code transactions activate with Prague (Isthmus on Base), matching upstream
        // `ethereum_tx_registry`.
        if SpecId::from(spec).enables(SpecId::PRAGUE) {
            registry.register(
                4,
                |tx: &BaseTxEnvelope| tx.as_standard().and_then(TxEnvelope::as_eip7702),
                handler(
                    eip7702::prepare_with_hooks::<Self, BaseTxHandlerHooks>,
                    eip7702::execute_prepared::<Self, BaseTxHandlerHooks>,
                ),
            );
        }
        // The native handler also supports prefix validation and protocol proof verifiers.
        if spec.upgrade() == base_common_genesis::BaseUpgrade::Zenith {
            registry.register(
                EIP8141_TX_TYPE_ID,
                |tx: &BaseTxEnvelope| tx.as_standard().and_then(TxEnvelope::as_eip8141),
                FrameHandler::<BaseTxHandlerHooks>::new(),
            );
        }
        registry
    }

    /// Executes a deposit transaction under the OP-stack deposit rules.
    ///
    /// The minted value is credited to the sender before execution and kept regardless of the
    /// outcome. System-transaction deposits are rejected (post-Regolith) and settled as failed
    /// deposits. Deposits are exempt from the L1 data fee, the operator fee, and the
    /// beneficiary reward, so gas is finalized without charging any fee. A halted deposit is
    /// charged the full gas limit — there is no L2 fee payer to refund — while a reverted
    /// deposit reports its actual gas, like any transaction.
    pub fn handle_deposit(
        req: TxRequest<'_, '_, Self, TxDeposit>,
    ) -> HandlerResult<TxResult<Self>> {
        MeteredGas::clear();
        let host = req.host;
        let tx: &TxDeposit = *req.tx;

        // Credit the mint and bump the sender nonce, capturing the pre-bump nonce for a create
        // deposit's contract-address derivation.
        let nonce = Self::prepare_deposit_sender(host, tx)?;

        // A failed deposit keeps only the mint and nonce bump. The simulation-only balance
        // adjustment must therefore follow this checkpoint.
        let start = host.state().checkpoint();
        if !host.feature(EvmFeatures::BALANCE_CHECK) {
            let mut account = host.state_mut().account(&tx.from)?;
            if account.balance() < tx.value {
                account.set_balance(tx.value);
            }
        }

        // System-transaction deposits are rejected post-Regolith.
        if tx.is_system_transaction
            && host.config_spec_id().is_feature_enabled(BaseFeature::DepositGasAccounting)
        {
            return Ok(Self::failed_deposit(host, start, tx));
        }

        // `prepare_deposit_sender` already warmed the sender. Warm the destination, coinbase,
        // and precompiles to match the standard handlers' EIP-2929 access costs.
        warm_base_accounts(host, tx.to);

        // Meter the deposit like a standard transaction: charge intrinsic gas up front, then
        // run the call/create frame with the remaining gas. A deposit that cannot afford its
        // intrinsic cost is settled as a failed deposit.
        let (intrinsic, floor_gas) =
            intrinsic_and_floor_gas(host.version(), tx.from, tx.to, &tx.input, 0, 0, tx.value);
        if tx.gas_limit < intrinsic.max(floor_gas)
            || validate_execution_gas_limit_cap(host.version(), tx.gas_limit, intrinsic, floor_gas)
                .is_err()
        {
            return Ok(Self::failed_deposit(host, start, tx));
        }
        let (execution_gas_limit, reservoir) =
            initial_gas_and_reservoir(host.version(), tx.gas_limit, intrinsic, 0);
        let mut tx_gas =
            GasTracker::new_with_execution_gas_and_reservoir(execution_gas_limit, reservoir);
        // Only database and fatal errors propagate. Transaction errors settle as failed deposits.
        let frame = match prepare_initial_frame(
            host,
            tx.from,
            nonce,
            tx.to,
            &tx.input,
            tx.value,
            &mut tx_gas,
        ) {
            Ok(frame) => frame,
            Err(err @ (HandlerError::Database(_) | HandlerError::Fatal(_))) => return Err(err),
            Err(_) => return Ok(Self::failed_deposit(host, start, tx)),
        };
        *host.tx_env_mut() = TxEnvExt {
            origin: tx.from,
            gas_price: U256::ZERO,
            chain_id: U256::from(host.version().chain_id),
            ..TxEnvExt::default()
        };
        // `?` propagates every error here because `ExecutionError` has only the `Database` and
        // `Fatal` variants, both of which must propagate.
        let result =
            execute_initial_frame(host, frame, &mut tx_gas, execution_gas_limit, reservoir)?;

        // A halt has no L2 fee payer to refund, so it is charged the full gas limit. evm2 has
        // already rolled back the execution state; the mint and nonce bump are retained. A
        // top-level `OutOfFunds` (the sender cannot cover `value`) is a failed deposit too: the
        // OP-stack charges it the full gas limit, but evm2 classifies the stop as a revert. At
        // depth 0 this stop can only come from the initial transfer.
        if result.stop.is_halt() || result.stop == InstrStop::OutOfFunds {
            return Ok(Self::failed_deposit(host, start, tx));
        }

        // Success or revert: finalize gas like a standard transaction, but skip the fee charge
        // and beneficiary reward (deposits are funded on L1). As with prepare_initial_frame, only
        // database and unrecoverable execution errors propagate; any other error settles as a
        // failed deposit.
        match finalize_gas(
            host,
            GasSettlement {
                caller: tx.from,
                gas_price: U256::ZERO,
                gas_limit: tx.gas_limit,
                floor_gas,
                initial_state_gas: 0,
                result,
            },
        ) {
            Ok(mut result) => {
                let metered = result.tx_gas_used();
                result.ext.metered_gas = Some(metered);
                MeteredGas::new(metered).set();
                Ok(result)
            }
            Err(err @ (HandlerError::Database(_) | HandlerError::Fatal(_))) => Err(err),
            Err(_) => Ok(Self::failed_deposit(host, start, tx)),
        }
    }

    /// Credits a deposit's minted value to the sender and bumps its nonce, returning the
    /// sender's pre-bump nonce (used to derive a create deposit's contract address).
    ///
    /// The mint is added before execution and retained regardless of the deposit's outcome.
    /// The nonce is bumped once here (mirroring the standard-transaction handlers; evm2 only
    /// bumps automatically for nested creates).
    pub fn prepare_deposit_sender(host: &mut Evm<'_, Self>, tx: &TxDeposit) -> HandlerResult<u64> {
        let mut account = host.state_mut().account(&tx.from)?;
        account.warm();
        account.add_balance(U256::from(tx.mint));
        let nonce = account.nonce();
        account.bump_nonce();
        Ok(nonce)
    }

    /// Rolls the deposit back to `start`, keeping only the mint and nonce bump applied by
    /// [`prepare_deposit_sender`](Self::prepare_deposit_sender), and builds the result for a
    /// failed deposit: status `false`, the full gas limit charged, and no output. The halt reason
    /// is reported uniformly as [`InstrStop::OutOfGas`] since the full gas limit is consumed.
    pub fn failed_deposit(
        host: &mut Evm<'_, Self>,
        start: StateCheckpoint,
        tx: &TxDeposit,
    ) -> TxResult<Self> {
        let features = host.version().features;
        host.state_mut().rollback(start, features);
        TxResult::<Self> {
            status: false,
            total_gas_spent: tx.gas_limit,
            // A failed deposit bills its entire limit but does not spend the state
            // reservoir as regular gas. Rolled-back writes consume no state capacity.
            ext: BaseTxResultExt {
                regular_gas: Some(tx.gas_limit.min(host.version().tx_gas_caps().1)),
                ..Default::default()
            },
            stop: InstrStop::OutOfGas,
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use alloy_consensus::transaction::Recovered;
    use alloy_primitives::{Address, Bytes, TxKind, U256};
    use base_common_genesis::BaseUpgrade;
    use evm2::{Evm, Precompiles, env::BlockEnv, evm::InMemoryDB};

    use super::*;

    const SENDER: Address = Address::repeat_byte(0x11);
    const TARGET: Address = Address::repeat_byte(0x22);
    const SPEC: BaseSpecId = BaseSpecId::new(BaseUpgrade::Regolith);

    /// Builds an in-memory EVM wired with the Base transaction registry.
    fn new_evm() -> Evm<'static, BaseEvmTypes> {
        Evm::new(
            SPEC,
            BlockEnv::<BaseEvmTypes>::default(),
            BaseEvmTypes::tx_registry(SPEC),
            InMemoryDB::default(),
            Precompiles::base(SPEC.into()),
        )
    }

    /// Builds a deposit with the shared `SENDER`, a 100k gas limit, and the given fields.
    fn deposit(to: TxKind, mint: u128, value: U256, input: Bytes, is_system: bool) -> TxDeposit {
        TxDeposit {
            from: SENDER,
            to,
            mint,
            value,
            gas_limit: 100_000,
            input,
            is_system_transaction: is_system,
            ..Default::default()
        }
    }

    /// Routes `tx` through the registry and commits the resulting state changes.
    fn run(evm: &mut Evm<'static, BaseEvmTypes>, tx: TxDeposit) -> TxResult<BaseEvmTypes> {
        let recovered = Recovered::new_unchecked(BaseTxEnvelope::Deposit(tx), SENDER);
        evm.transact(&recovered).expect("deposit must not fatally error").commit()
    }

    fn balance(evm: &mut Evm<'static, BaseEvmTypes>, addr: Address) -> U256 {
        evm.state_mut()
            .account_info_untracked(&addr)
            .unwrap()
            .map(|i| i.balance)
            .unwrap_or_default()
    }

    fn nonce(evm: &mut Evm<'static, BaseEvmTypes>, addr: Address) -> u64 {
        evm.state_mut().account_info_untracked(&addr).unwrap().map(|i| i.nonce).unwrap_or_default()
    }

    #[test]
    fn registry_registers_deposit_and_standard_handlers() {
        // PectraBlobSchedule maps to Cancun despite its name; Azul inherits Osaka.
        for upgrade in [
            BaseUpgrade::Regolith,
            BaseUpgrade::Holocene,
            BaseUpgrade::PectraBlobSchedule,
            BaseUpgrade::Isthmus,
            BaseUpgrade::Azul,
            BaseUpgrade::Everest,
            BaseUpgrade::Zenith,
        ] {
            let registry = BaseEvmTypes::tx_registry(BaseSpecId::new(upgrade));
            assert_eq!(registry.contains(EIP8141_TX_TYPE_ID), upgrade == BaseUpgrade::Zenith);
            assert!(registry.contains(DEPOSIT_TX_TYPE_ID), "deposit handler must be registered");
            for ty in [0, 1, 2] {
                assert!(registry.contains(ty), "standard handler {ty} must be registered");
            }
            // Type 3 (EIP-4844 blob transactions) is intentionally unregistered — Base rejects
            // them.
            assert!(!registry.contains(3), "EIP-4844 blob handler must not be registered");
            assert_eq!(
                registry.contains(4),
                (upgrade as u8) >= (BaseUpgrade::Isthmus as u8),
                "EIP-7702 handler must be registered from Isthmus (Prague) only, at {upgrade:?}",
            );
        }
    }

    #[test]
    fn mint_is_credited_and_nonce_bumped() {
        let mut evm = new_evm();
        let result =
            run(&mut evm, deposit(TxKind::Call(TARGET), 1_000, U256::ZERO, Bytes::new(), false));
        assert!(result.status);
        assert_eq!(balance(&mut evm, SENDER), U256::from(1_000));
        assert_eq!(nonce(&mut evm, SENDER), 1);
    }

    #[test]
    fn value_is_transferred_to_target() {
        let mut evm = new_evm();
        let result = run(
            &mut evm,
            deposit(TxKind::Call(TARGET), 1_000, U256::from(300), Bytes::new(), false),
        );
        assert!(result.status);
        assert_eq!(balance(&mut evm, SENDER), U256::from(700));
        assert_eq!(balance(&mut evm, TARGET), U256::from(300));
    }

    #[test]
    fn system_transaction_is_rejected_with_full_gas() {
        let mut evm = new_evm();
        let tx = deposit(TxKind::Call(TARGET), 1_000, U256::ZERO, Bytes::new(), true);
        let gas_limit = tx.gas_limit;
        let result = run(&mut evm, tx);
        assert!(!result.status);
        assert_eq!(result.total_gas_spent, gas_limit);
        // The mint is credited and the nonce bumped even though execution is skipped.
        assert_eq!(balance(&mut evm, SENDER), U256::from(1_000));
        assert_eq!(nonce(&mut evm, SENDER), 1);
    }

    #[test]
    fn create_deposit_deploys_contract() {
        let mut evm = new_evm();
        // Init code `STOP` deploys empty runtime code and succeeds.
        let init = Bytes::from_static(&[0x00]);
        let result = run(&mut evm, deposit(TxKind::Create, 1_000, U256::ZERO, init, false));
        assert!(result.status);
        assert_eq!(result.created_address, Some(SENDER.create(0)));
        assert_eq!(nonce(&mut evm, SENDER), 1);
    }

    #[test]
    fn reverted_deposit_reports_actual_gas_and_keeps_mint() {
        let mut evm = new_evm();
        // Init code `PUSH1 0, PUSH1 0, REVERT` reverts during contract creation.
        let init = Bytes::from_static(&[0x60, 0x00, 0x60, 0x00, 0xfd]);
        let tx = deposit(TxKind::Create, 1_000, U256::ZERO, init, false);
        let gas_limit = tx.gas_limit;
        let result = run(&mut evm, tx);
        assert!(!result.status);
        // A revert is metered like any transaction, not charged the full limit.
        assert!(result.total_gas_spent < gas_limit);
        assert_eq!(balance(&mut evm, SENDER), U256::from(1_000));
    }

    #[test]
    fn halted_deposit_is_charged_full_gas_and_keeps_mint() {
        let mut evm = new_evm();
        // Init code `INVALID` halts during contract creation, consuming all gas.
        let init = Bytes::from_static(&[0xfe]);
        let tx = deposit(TxKind::Create, 1_000, U256::ZERO, init, false);
        let gas_limit = tx.gas_limit;
        let result = run(&mut evm, tx);
        assert!(!result.status);
        assert_eq!(result.total_gas_spent, gas_limit);
        assert_eq!(balance(&mut evm, SENDER), U256::from(1_000));
    }

    #[test]
    fn halted_call_deposit_rolls_back_value_transfer() {
        // Deploy `INVALID` at the target so a call to it halts *after* the value transfer,
        // exercising that the transfer is unwound.
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            &TARGET,
            evm2::AccountInfo {
                code: Some(evm2::bytecode::Bytecode::new_legacy(Bytes::from_static(&[0xfe]))),
                ..Default::default()
            },
        );
        let mut evm = Evm::new(
            SPEC,
            BlockEnv::<BaseEvmTypes>::default(),
            BaseEvmTypes::tx_registry(SPEC),
            db,
            Precompiles::base(SPEC.into()),
        );

        let tx = deposit(TxKind::Call(TARGET), 1_000, U256::from(500), Bytes::new(), false);
        let gas_limit = tx.gas_limit;
        let result = run(&mut evm, tx);

        assert!(!result.status);
        assert_eq!(result.total_gas_spent, gas_limit);
        // The value transfer was rolled back with the halted execution: the target keeps nothing,
        // and the sender retains the full mint (value returned).
        assert_eq!(balance(&mut evm, TARGET), U256::ZERO);
        assert_eq!(balance(&mut evm, SENDER), U256::from(1_000));
    }

    #[test]
    fn deposit_warms_the_coinbase_once_eip3651_is_active() {
        // The deposit handler pre-warms the destination, coinbase, and precompiles via
        // `warm_base_accounts` (the sender in `prepare_deposit_sender`), which warms the coinbase only
        // once EIP-3651 is active. The deposit path bypasses the framework's normal tx-setup
        // warming, so nothing else warms the coinbase here: a contract that EXTCODESIZE's the
        // coinbase pays cold gas (2600) before EIP-3651 and warm gas (100) after. The 2500-gas
        // drop across the EIP-3651 boundary proves the deposit handler warms the base set.
        const COINBASE: Address = Address::repeat_byte(0x33);

        // PUSH20 COINBASE, EXTCODESIZE, POP, STOP — its only cost that varies across the two forks
        // is the warm/cold account access for the coinbase.
        let mut probe = vec![0x73];
        probe.extend_from_slice(COINBASE.as_slice());
        probe.extend_from_slice(&[0x3b, 0x50, 0x00]);
        let probe = Bytes::from(probe);

        let gas_at = |upgrade: BaseUpgrade| {
            let spec = BaseSpecId::new(upgrade);
            let mut db = InMemoryDB::default();
            db.insert_account_info(
                &TARGET,
                evm2::AccountInfo {
                    code: Some(evm2::bytecode::Bytecode::new_legacy(probe.clone())),
                    ..Default::default()
                },
            );
            let block = BlockEnv::<BaseEvmTypes> { beneficiary: COINBASE, ..Default::default() };
            let mut evm = Evm::new(
                spec,
                block,
                BaseEvmTypes::tx_registry(spec),
                db,
                Precompiles::base(spec.into()),
            );
            run(&mut evm, deposit(TxKind::Call(TARGET), 1_000, U256::ZERO, Bytes::new(), false))
                .total_gas_spent
        };

        // Regolith is pre-EIP-3651 (coinbase cold); Canyon activates EIP-3651 (coinbase warm).
        assert_eq!(
            gas_at(BaseUpgrade::Regolith) - gas_at(BaseUpgrade::Canyon),
            2500,
            "the deposit handler warms the coinbase once EIP-3651 is active",
        );
    }
}
