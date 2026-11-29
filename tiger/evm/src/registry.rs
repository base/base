//! Base transaction registry.

use alloy_primitives::U256;
use base_common_consensus::{BASE_TX_TYPE_ID, DEPOSIT_TX_TYPE_ID, TxDeposit};
use base_common_genesis::BaseFeature;
use evm2::{
    Evm, SpecId, TxResult,
    env::TxEnvExt,
    ethereum::{
        TxEnvelope, eip1559, eip2930, eip7702, execute_initial_frame, finalize_gas, floor_gas,
        initial_gas_and_reservoir, intrinsic_gas, legacy, prepare_initial_frame,
        warm_base_accounts,
    },
    handler::GasSettlement,
    interpreter::{GasTracker, InstrStop},
    registry::{HandlerError, HandlerResult, TxRegistry, TxRequest},
};

use crate::{BaseEvmTypes, BaseSpecId, BaseTxEnvelope, BaseTxHandlerHooks};

impl BaseEvmTypes {
    /// Builds the Base transaction registry for `spec`.
    ///
    /// Registers the deposit handler (type `0x7e`) and the standard Ethereum
    /// transaction handlers (legacy/2930/1559, plus 7702 once `spec` enables
    /// Prague; EIP-4844 blob transactions are unsupported on Base and
    /// intentionally omitted), the latter wired with [`BaseTxHandlerHooks`] so
    /// non-deposit transactions run the L1 fee settlement path. Unregistered
    /// types are rejected with [`HandlerError::UnsupportedTransactionType`].
    pub fn tx_registry(spec: BaseSpecId) -> TxRegistry<Self, TxResult<Self>> {
        let mut registry = TxRegistry::new().with_handler(
            DEPOSIT_TX_TYPE_ID,
            BaseTxEnvelope::as_deposit,
            Self::handle_deposit,
        );
        registry.register(
            0,
            |tx: &BaseTxEnvelope| tx.as_standard().and_then(TxEnvelope::as_legacy),
            legacy::handle_with_hooks::<Self, BaseTxHandlerHooks>,
        );
        registry.register(
            1,
            |tx: &BaseTxEnvelope| tx.as_standard().and_then(TxEnvelope::as_eip2930),
            eip2930::handle_with_hooks::<Self, BaseTxHandlerHooks>,
        );
        registry.register(
            2,
            |tx: &BaseTxEnvelope| tx.as_standard().and_then(TxEnvelope::as_eip1559),
            eip1559::handle_with_hooks::<Self, BaseTxHandlerHooks>,
        );
        // Type 3 (EIP-4844 blob transactions) is intentionally not registered:
        // Base rejects blob transactions, so no handler exists for them.
        // Set-code transactions activate with Prague (Isthmus on Base), matching upstream
        // `ethereum_tx_registry` and the revm reference's `Eip7702NotSupported` rejection.
        if SpecId::from(spec).enables(SpecId::PRAGUE) {
            registry.register(
                4,
                |tx: &BaseTxEnvelope| tx.as_standard().and_then(TxEnvelope::as_eip7702),
                eip7702::handle_with_hooks::<Self, BaseTxHandlerHooks>,
            );
        }
        // Base transactions (EIP-8430) activate with Everest. Before it the type is unregistered,
        // so a block carrying one is invalid, as the reference rejects it before Everest.
        if spec.is_feature_enabled(BaseFeature::TxBase) {
            registry.register(BASE_TX_TYPE_ID, BaseTxEnvelope::as_base_tx, Self::handle_base_tx);
        }
        registry
    }

    /// Executes a deposit transaction, mirroring the OP-stack deposit rules of the revm
    /// execution path (`base-common-evm`), for which Base is always Regolith-active.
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
        let host = req.host;
        let tx: &TxDeposit = *req.tx;
        host.ext_mut().tx_origin = tx.from;

        // Credit the mint and bump the sender nonce, capturing the pre-bump nonce for a create
        // deposit's contract-address derivation.
        let nonce = Self::prepare_deposit_sender(host, tx)?;

        // System-transaction deposits are rejected post-Regolith (always active on Base).
        if tx.is_system_transaction {
            return Ok(Self::failed_deposit(tx));
        }

        // Pre-warm the sender, destination, coinbase, and precompiles, matching the standard
        // transaction handlers so warm/cold (EIP-2929) access gas agrees with the reference.
        warm_base_accounts(host, tx.from, tx.to);

        // Meter the deposit like a standard transaction: charge intrinsic gas up front, then
        // run the call/create frame with the remaining gas. A deposit that cannot afford its
        // intrinsic cost is settled as a failed deposit.
        let intrinsic = intrinsic_gas(host.version(), tx.from, tx.to, &tx.input, 0, 0, tx.value);
        // The EIP-7623 calldata floor applies to deposits too (revm validates and charges it for
        // every transaction type).
        let floor = floor_gas(host.version(), tx.from, tx.to, &tx.input, 0, 0, tx.value);
        if tx.gas_limit < intrinsic || tx.gas_limit < floor {
            return Ok(Self::failed_deposit(tx));
        }
        // A deposit past those checks has base-reth load its sender with its code (a delegated
        // sender's designator), a read of the block for its execution witness though a deposit
        // never runs it. A failed deposit loads the sender without code.
        host.state_mut().account(&tx.from, false).map_err(HandlerError::Fatal)?.load_code().map_err(HandlerError::Fatal)?;
        // base-reth parity (known base-reth bug #4, from revm): a create deposit whose sender is
        // at nonce u64::MAX cannot bump the nonce, and revm's create frame then returns success
        // with all its gas left and no account created. The deposit succeeds, uses only its
        // intrinsic gas (or the EIP-7623 floor), and the nonce stays at u64::MAX. Only deposits
        // reach this: other transactions reject a sender at u64::MAX before execution. revm's
        // create frame checks the caller can afford `value` before bumping the nonce, so an
        // unaffordable value still fails the deposit below.
        if tx.to.is_create() && nonce == u64::MAX && Self::sender_balance(host, tx)? >= tx.value {
            return Ok(TxResult::<Self> {
                status: true,
                total_gas_spent: intrinsic,
                floor_gas: floor,
                stop: InstrStop::Return,
                ..Default::default()
            });
        }
        let (execution_gas_limit, reservoir) =
            initial_gas_and_reservoir(host.version(), tx.gas_limit, intrinsic, 0);
        let mut tx_gas =
            GasTracker::new_with_execution_gas_and_reservoir(execution_gas_limit, reservoir);
        // Deposits cannot fail fatally per the OP-stack spec (the revm reference catches every
        // transaction-level error in `catch_error` and returns a failed deposit); only a database
        // error is genuinely fatal. `prepare_initial_frame` only produces `Fatal` errors today,
        // but matching on the variant future-proofs against evm2 introducing typed frame errors:
        // a `Fatal` propagates, anything else settles as a failed deposit.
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
            Err(err @ HandlerError::Fatal(_)) => return Err(err),
            Err(_) => return Ok(Self::failed_deposit(tx)),
        };
        let tx_env = TxEnvExt {
            origin: tx.from,
            gas_price: U256::ZERO,
            chain_id: U256::from(host.version().chain_id),
            ..TxEnvExt::default()
        };
        let result = execute_initial_frame(
            host,
            &tx_env,
            frame,
            &mut tx_gas,
            execution_gas_limit,
            reservoir,
        );

        // A halt has no L2 fee payer to refund, so it is charged the full gas limit. evm2 has
        // already rolled back the execution state; the mint and nonce bump are retained. A
        // top-level `OutOfFunds` (the sender cannot cover `value`) is a failed deposit too: the
        // OP-stack charges it the full gas limit, but evm2 classifies the stop as a revert. At
        // depth 0 this stop can only come from the initial transfer.
        if result.stop.is_halt() || result.stop == InstrStop::OutOfFunds {
            return Ok(Self::failed_deposit(tx));
        }

        // Success or revert: finalize gas like a standard transaction, but skip the fee charge
        // and beneficiary reward (deposits are funded on L1). As with prepare_initial_frame, a
        // database error propagates as fatal while any other error settles as a failed deposit —
        // deposits never fail fatally per the OP-stack spec. finalize_gas only surfaces `Fatal`
        // errors today; the match makes the invariant explicit and future-proofs it.
        match finalize_gas(
            host,
            GasSettlement {
                caller: tx.from,
                gas_price: U256::ZERO,
                gas_limit: tx.gas_limit,
                floor_gas: floor,
                initial_state_gas: 0,
                state_refund: 0,
                result,
            },
        ) {
            Ok(result) => Ok(result),
            Err(err @ HandlerError::Fatal(_)) => Err(err),
            Err(_) => Ok(Self::failed_deposit(tx)),
        }
    }

    /// Credits a deposit's minted value to the sender and bumps its nonce, returning the
    /// sender's pre-bump nonce (used to derive a create deposit's contract address).
    ///
    /// The mint is added before execution and retained regardless of the deposit's outcome.
    /// The nonce is bumped once here (mirroring the standard-transaction handlers; evm2 only
    /// bumps automatically for nested creates).
    pub fn prepare_deposit_sender(host: &mut Evm<'_, Self>, tx: &TxDeposit) -> HandlerResult<u64> {
        let mut account = host.state_mut().account(&tx.from, false).map_err(HandlerError::Fatal)?;
        account.add_balance(U256::from(tx.mint));
        let nonce = account.nonce();
        account.bump_nonce();
        Ok(nonce)
    }

    /// The sender's balance (after the mint).
    fn sender_balance(host: &mut Evm<'_, Self>, tx: &TxDeposit) -> HandlerResult<U256> {
        let account = host.state_mut().account(&tx.from, false).map_err(HandlerError::Fatal)?;
        Ok(account.balance())
    }

    /// Builds the result for a failed deposit: status `false`, the full gas limit charged, and
    /// no output.
    ///
    /// The sender's mint and nonce bump are applied by
    /// [`prepare_deposit_sender`](Self::prepare_deposit_sender) and any execution state has
    /// already been rolled back, so only the result is assembled here. The halt reason is
    /// reported uniformly as [`InstrStop::OutOfGas`] since the full gas limit is consumed.
    pub fn failed_deposit(tx: &TxDeposit) -> TxResult<Self> {
        TxResult::<Self> {
            status: false,
            total_gas_spent: tx.gas_limit,
            stop: InstrStop::OutOfGas,
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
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
        ] {
            let registry = BaseEvmTypes::tx_registry(BaseSpecId::new(upgrade));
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
    fn delegation_designator_is_followed_before_prague() {
        // From the RPC fuzzer: an eth_call state override put a 7702 designator on an account at
        // a pre-Isthmus block; base-reth (revm) runs the delegate's code, on any fork.
        const DELEGATOR: Address = Address::repeat_byte(0x33);
        const IMPLEMENTATION: Address = Address::repeat_byte(0x44);
        const CALLER: Address = Address::repeat_byte(0x55);
        let code = |bytes: Vec<u8>| {
            let code = evm2::bytecode::Bytecode::new_raw(bytes.into());
            evm2::AccountInfo { code_hash: code.hash_slow(), code: Some(code), ..Default::default() }
        };
        let mut db = InMemoryDB::default();
        let mut designator = vec![0xef, 0x01, 0x00];
        designator.extend_from_slice(IMPLEMENTATION.as_slice());
        db.insert_account_info(&DELEGATOR, code(designator));
        // CALLER PUSH1 0 SSTORE STOP: records who called, in the delegator's storage.
        db.insert_account_info(&IMPLEMENTATION, code(vec![0x33, 0x60, 0x00, 0x55, 0x00]));
        // CALL(GAS, DELEGATOR, 0, 0, 0, 0, 0) STOP.
        let mut call = vec![0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x73];
        call.extend_from_slice(DELEGATOR.as_slice());
        call.extend([0x5a, 0xf1, 0x00]);
        db.insert_account_info(&CALLER, code(call));
        let mut evm = Evm::new_with_execution_config(
            BaseEvmTypes::execution_config(SPEC, 8453),
            SPEC,
            BlockEnv::<BaseEvmTypes>::default(),
            BaseEvmTypes::tx_registry(SPEC),
            db,
            Precompiles::base(SPEC.into()),
        );
        let slot = |evm: &mut Evm<'static, BaseEvmTypes>| {
            evm.state_mut().storage_slot_untracked(&DELEGATOR, &U256::ZERO).unwrap()
        };
        // The transaction's own call.
        assert!(run(&mut evm, deposit(TxKind::Call(DELEGATOR), 0, U256::ZERO, Bytes::new(), false)).status);
        assert_eq!(slot(&mut evm), U256::from_be_slice(SENDER.as_slice()));
        // A CALL from a contract.
        assert!(run(&mut evm, deposit(TxKind::Call(CALLER), 0, U256::ZERO, Bytes::new(), false)).status);
        assert_eq!(slot(&mut evm), U256::from_be_slice(CALLER.as_slice()));
    }

    #[test]
    fn create_deposit_from_max_nonce_sender_succeeds_with_intrinsic_gas() {
        // From diff-fuzz gen seed 3 case 511 (Beryl): base-reth (revm) reports status 1 and only
        // intrinsic gas, creating nothing; the nonce stays at u64::MAX.
        let spec = BaseSpecId::new(BaseUpgrade::Beryl);
        let mut db = InMemoryDB::default();
        db.insert_account_info(&SENDER, evm2::AccountInfo { nonce: u64::MAX, ..Default::default() });
        let mut evm = Evm::new(
            spec,
            BlockEnv::<BaseEvmTypes>::default(),
            BaseEvmTypes::tx_registry(spec),
            db,
            Precompiles::base(spec.into()),
        );
        // PUSH32 0xef00..00, PUSH0, MSTORE, PUSH1 0x21, PUSH0, RETURN: 8 non-zero, 31 zero bytes.
        let mut initcode = vec![0x7f, 0xef];
        initcode.extend([0u8; 31]);
        initcode.extend([0x5f, 0x52, 0x60, 0x21, 0x5f, 0xf3]);
        let mut tx = deposit(TxKind::Create, 1_000, U256::ZERO, initcode.into(), false);
        tx.gas_limit = 0x5707c;
        let result = run(&mut evm, tx);
        assert!(result.status);
        // 21000 + 32000 (create) + 16 * 8 + 4 * 31 (calldata) + 2 * 2 (EIP-3860 initcode words).
        assert_eq!(result.tx_gas_used(), 53_256);
        assert_eq!(result.created_address, None);
        assert_eq!(nonce(&mut evm, SENDER), u64::MAX);
        assert_eq!(balance(&mut evm, SENDER), U256::from(1_000));
        assert_eq!(evm.state_mut().account_info_untracked(&SENDER.create(u64::MAX)).unwrap(), None);
    }

    #[test]
    fn create_deposit_from_max_nonce_sender_with_unaffordable_value_fails() {
        // From diff-fuzz gen seed 3 case 1709 (Granite): revm checks the value transfer before
        // the nonce bump, so base-reth fails the deposit and charges the whole gas limit.
        let spec = BaseSpecId::new(BaseUpgrade::Granite);
        let mut db = InMemoryDB::default();
        db.insert_account_info(&SENDER, evm2::AccountInfo { nonce: u64::MAX, ..Default::default() });
        let mut evm = Evm::new(
            spec,
            BlockEnv::<BaseEvmTypes>::default(),
            BaseEvmTypes::tx_registry(spec),
            db,
            Precompiles::base(spec.into()),
        );
        let mut tx = deposit(TxKind::Create, 1_000, U256::from(1_001), Bytes::from_static(&[0x00]), false);
        tx.gas_limit = 0x1a432;
        let result = run(&mut evm, tx);
        assert!(!result.status);
        assert_eq!(result.tx_gas_used(), 0x1a432);
        assert_eq!(nonce(&mut evm, SENDER), u64::MAX);
        assert_eq!(balance(&mut evm, SENDER), U256::from(1_000));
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
        // exercising that the transfer is unwound (relied on for parity with the revm reference).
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
        // The deposit handler pre-warms its base set (sender, destination, coinbase, precompiles)
        // via `warm_base_accounts`, which — like the standard handlers — warms the coinbase only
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
