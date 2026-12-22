//! Production evm2-backed [`PrecompileStorageProvider`].
//!
//! [`Evm2PrecompileStorageProvider`] borrows the running evm2 [`Evm`] host for one native
//! precompile call and implements [`PrecompileStorageProvider`] against its state journal, with
//! the same gas accounting as the revm-backed
//! [`EvmPrecompileStorageProvider`](crate::EvmPrecompileStorageProvider).

use alloc::{borrow::Cow, string::ToString};
use core::fmt::Display;

use alloy_primitives::{Address, B256, KECCAK256_EMPTY, LogData, U256};
use evm2::{
    Evm, EvmTypes,
    evm::{AccountLoad, StateCheckpoint},
    interpreter::{GasTracker, Host, Message, gas::LOG},
    version::{GasId, GasParams},
};

use crate::{
    error::{BasePrecompileError, Result},
    neutral::{AccountInfo, Bytecode, CheckpointStack},
    provider::{
        KECCAK256_GAS, KECCAK256_WORD_GAS, PrecompileStorageProvider, StorageFeatures,
        validate_loaded_code_presence,
    },
};

/// Production [`PrecompileStorageProvider`] backed by a live evm2 [`Evm`] host.
///
/// Constructed for one precompile call from the host and the call's [`Message`]. Pass `&mut self`
/// to [`StorageCtx::enter`](crate::StorageCtx::enter) so `#[contract]` storage types read and
/// write the evm2 state journal.
#[derive(Debug)]
pub struct Evm2PrecompileStorageProvider<'e, 'db, T: EvmTypes> {
    evm: &'e mut Evm<'db, T>,
    caller: Address,
    call_value: U256,
    gas: GasTracker,
    gas_params: &'static GasParams,
    is_static: bool,
    block_number: u64,
    timestamp: U256,
    chain_id: u64,
    beneficiary: Address,
    origin: Address,
    state_gas_used: u64,
    storage_features: StorageFeatures,
    checkpoints: CheckpointStack<StateCheckpoint>,
}

impl<'e, 'db, T: EvmTypes> Evm2PrecompileStorageProvider<'e, 'db, T> {
    /// Builds the provider for the precompile call described by `message`.
    ///
    /// Pass `gas.remaining()` from the precompile frame's [`GasTracker`] as `gas_limit` so any
    /// gas already spent on the frame is accounted for. `gas_params` drives all EIP-2929/2200/3529
    /// cost calculations.
    pub fn new(
        evm: &'e mut Evm<'db, T>,
        message: &Message<T>,
        gas_limit: u64,
        gas_params: &'static GasParams,
        storage_features: StorageFeatures,
    ) -> Self {
        let block = evm.block();
        let block_number = block.number.saturating_to::<u64>();
        let timestamp = block.timestamp;
        let beneficiary = block.beneficiary;
        let chain_id = evm.version().chain_id;
        let origin = evm.tx_env().origin;

        Self {
            evm,
            caller: message.caller,
            call_value: message.value,
            gas: GasTracker::new(gas_limit),
            gas_params,
            is_static: message.is_static(),
            block_number,
            timestamp,
            chain_id,
            beneficiary,
            origin,
            state_gas_used: 0,
            storage_features,
            checkpoints: CheckpointStack::default(),
        }
    }
}

impl<T: EvmTypes> Evm2PrecompileStorageProvider<'_, '_, T> {
    fn host_failure(error: impl Display) -> BasePrecompileError {
        BasePrecompileError::Fatal(error.to_string())
    }

    /// Loads (and warms) `address` without charging gas, optionally skipping a cold load.
    fn load_account(
        &mut self,
        address: Address,
        load_code: bool,
        skip_cold_load: bool,
    ) -> Result<AccountLoad> {
        Host::<T>::load_account(self.evm, &address, load_code, skip_cold_load).map_err(Into::into)
    }

    /// Admits an account read under Everest read-admission rules, charging warm gas first and
    /// skipping any cold database read that exceeds remaining gas.
    fn read_account(&mut self, address: Address, load_code: bool) -> Result<AccountLoad> {
        self.deduct_gas(self.gas_params.get(GasId::WarmStorageReadCost))?;
        let cold_cost = self.gas_params.cold_account_additional_cost();
        let skip_cold = self.gas.remaining() < cold_cost;
        let account = self.load_account(address, load_code, skip_cold)?;
        if account.is_cold {
            self.deduct_gas(cold_cost)?;
        }
        Ok(account)
    }

    /// Code hash of a loaded account, reporting accounts without code as [`KECCAK256_EMPTY`].
    ///
    /// evm2 reports a zero code hash for accounts absent from state, where revm reports the empty
    /// code hash.
    fn code_hash(account: &AccountLoad) -> B256 {
        if account.code_hash.is_zero() { KECCAK256_EMPTY } else { account.code_hash }
    }

    /// EIP-2929 account access: the warm read cost, plus the cold surcharge for a cold account.
    fn charge_account_access(&mut self, is_cold: bool) -> Result<()> {
        self.deduct_gas(self.gas_params.get(GasId::WarmStorageReadCost))?;
        if is_cold {
            self.deduct_gas(self.gas_params.cold_account_additional_cost())?;
        }
        Ok(())
    }

    /// Runs `f`, rolling every state change it made back if it fails.
    fn atomically<R>(&mut self, f: impl FnOnce(&mut Self) -> Result<R>) -> Result<R> {
        let checkpoint = self.evm.state().checkpoint();
        let result = f(self);
        if result.is_err() {
            let features = self.evm.version().features;
            self.evm.state_mut().rollback(checkpoint, features);
        }
        result
    }
}

impl<T> PrecompileStorageProvider for Evm2PrecompileStorageProvider<'_, '_, T>
where
    T: EvmTypes,
{
    fn chain_id(&self) -> u64 {
        self.chain_id
    }

    fn timestamp(&self) -> U256 {
        self.timestamp
    }

    fn beneficiary(&self) -> Address {
        self.beneficiary
    }

    fn block_number(&self) -> u64 {
        self.block_number
    }

    fn origin(&self) -> Address {
        self.origin
    }

    fn set_code(&mut self, address: Address, code: Bytecode) -> Result<()> {
        if self.is_static {
            return Err(BasePrecompileError::StaticCallViolation);
        }

        let code_len = code.len();
        self.deduct_gas(
            self.gas_params.get(GasId::CodeDepositCost).saturating_mul(code_len as u64),
        )?;

        // Charge CREATE-equivalent costs whenever code lands on an account without code, even a
        // prefunded one (see `EvmPrecompileStorageProvider::set_code`).
        let account = self.load_account(address, false, false)?;
        if Self::code_hash(&account) == KECCAK256_EMPTY {
            self.deduct_gas(self.gas_params.get(GasId::Create))?;
            let num_words = code_len.div_ceil(32) as u64;
            self.deduct_gas(
                KECCAK256_GAS.saturating_add(KECCAK256_WORD_GAS.saturating_mul(num_words)),
            )?;
        }

        self.evm
            .state_mut()
            .account(&address)
            .map_err(Self::host_failure)?
            .set_code_slow(code.into());
        Ok(())
    }

    fn with_account_info(
        &mut self,
        address: Address,
        f: &mut dyn FnMut(&AccountInfo),
    ) -> Result<()> {
        let account = if self.storage_features.read_admission_enabled() {
            self.read_account(address, false)?
        } else {
            let account = self.load_account(address, false, false)?;
            self.charge_account_access(account.is_cold)?;
            account
        };
        f(&AccountInfo {
            balance: account.balance,
            nonce: account.nonce,
            code_hash: Self::code_hash(&account),
        });
        Ok(())
    }

    fn with_account_code(&mut self, address: Address, f: &mut dyn FnMut(&Bytecode)) -> Result<()> {
        if self.storage_features.read_admission_enabled() {
            let account = self.read_account(address, true)?;
            let code = Bytecode::from(&account.code);
            validate_loaded_code_presence(account.code_hash, &code)?;
            f(&code);
            return Ok(());
        }
        let account = self.load_account(address, true, false)?;
        let code = Bytecode::from(&account.code);
        validate_loaded_code_presence(account.code_hash, &code)?;
        self.charge_account_access(account.is_cold)?;
        f(&code);
        Ok(())
    }

    fn sload(&mut self, address: Address, key: U256) -> Result<U256> {
        self.atomically(|this| {
            if this.storage_features.read_admission_enabled() {
                this.deduct_gas(this.gas_params.get(GasId::WarmStorageReadCost))?;
                let cold_cost = this.gas_params.get(GasId::ColdStorageAdditionalCost);
                let skip_cold = this.gas.remaining() < cold_cost;
                // A storage access has one cold surcharge, determined by the slot, not its
                // account. Use the same affordability gate for prerequisite account metadata,
                // and mirror revm's account warming so later account reads see the same warm
                // state on both engines.
                this.load_account(address, false, skip_cold)?;
                let slot = Host::<T>::sload(this.evm, &address, &key, skip_cold)?;
                if slot.is_cold {
                    this.deduct_gas(cold_cost)?;
                }
                return Ok(slot.value);
            }
            // revm loads (and warms) the account before reading a slot; mirror it so later
            // account reads see the same warm state on both engines.
            this.load_account(address, false, false)?;
            let slot = Host::<T>::sload(this.evm, &address, &key, false)?;

            this.deduct_gas(this.gas_params.get(GasId::WarmStorageReadCost))?;
            if slot.is_cold {
                this.deduct_gas(this.gas_params.get(GasId::ColdStorageAdditionalCost))?;
            }
            Ok(slot.value)
        })
    }

    fn tload(&mut self, address: Address, key: U256) -> Result<U256> {
        self.deduct_gas(self.gas_params.get(GasId::WarmStorageReadCost))?;
        Ok(Host::<T>::tload(self.evm, &address, &key))
    }

    fn tload_unmetered(&mut self, address: Address, key: U256) -> Result<U256> {
        Ok(Host::<T>::tload(self.evm, &address, &key))
    }

    fn sstore(&mut self, address: Address, key: U256, value: U256) -> Result<()> {
        if self.is_static {
            return Err(BasePrecompileError::StaticCallViolation);
        }
        // EIP-2200 stipend sentry: see `EvmPrecompileStorageProvider::sstore`.
        if self.gas.remaining() <= self.gas_params.get(GasId::CallStipend) {
            return Err(BasePrecompileError::OutOfGas);
        }
        self.atomically(|this| {
            this.load_account(address, false, false)?;
            // revm's sstore materializes and touches the account (EIP-161); evm2's host sstore
            // does neither. Inside `atomically`, an out-of-gas revert also undoes both.
            {
                let mut account =
                    this.evm.state_mut().account(&address).map_err(Self::host_failure)?;
                account.get_or_insert();
                account.touch();
            }
            let store = Host::<T>::sstore(this.evm, &address, &key, &value, false)?;

            this.deduct_gas(this.gas_params.get(GasId::SstoreStatic))?;
            this.deduct_gas(this.gas_params.sstore_dynamic_gas(true, &store))?;
            this.refund_gas(this.gas_params.sstore_refund(true, &store));
            Ok(())
        })
    }

    fn tstore(&mut self, address: Address, key: U256, value: U256) -> Result<()> {
        if self.is_static {
            return Err(BasePrecompileError::StaticCallViolation);
        }
        self.deduct_gas(self.gas_params.get(GasId::WarmStorageReadCost))?;
        Host::<T>::tstore(self.evm, &address, &key, &value);
        Ok(())
    }

    fn emit_event(&mut self, address: Address, event: LogData) -> Result<()> {
        if self.is_static {
            return Err(BasePrecompileError::StaticCallViolation);
        }
        let cost = u64::from(LOG)
            .saturating_add(self.gas_params.log_cost(event.topics().len() as u8, event.data.len()));
        self.deduct_gas(cost)?;
        Host::<T>::log(
            self.evm,
            &address,
            Cow::Borrowed(event.topics()),
            Cow::Borrowed(event.data.as_ref()),
        );
        Ok(())
    }

    fn deduct_gas(&mut self, gas: u64) -> Result<()> {
        self.gas.try_spend(gas).map_err(|_| BasePrecompileError::OutOfGas)
    }

    fn deduct_state_gas(&mut self, gas: u64) -> Result<()> {
        // No separate reservoir in the precompile context; state gas is drawn from regular gas.
        self.deduct_gas(gas)?;
        self.state_gas_used = self.state_gas_used.saturating_add(gas);
        Ok(())
    }

    fn refund_gas(&mut self, gas: i64) {
        self.gas.record_refund(gas);
    }

    fn gas_limit(&self) -> u64 {
        self.gas.limit()
    }

    fn gas_used(&self) -> u64 {
        self.gas.spent()
    }

    fn state_gas_used(&self) -> u64 {
        self.state_gas_used
    }

    fn gas_refunded(&self) -> i64 {
        self.gas.refunded()
    }

    fn reservoir(&self) -> u64 {
        0
    }

    fn storage_features(&self) -> StorageFeatures {
        self.storage_features
    }

    fn is_static(&self) -> bool {
        self.is_static
    }

    fn call_value(&self) -> U256 {
        self.call_value
    }

    fn caller(&self) -> Address {
        self.caller
    }

    fn replace_caller(&mut self, caller: Address) -> Address {
        core::mem::replace(&mut self.caller, caller)
    }

    fn checkpoint(&mut self) {
        self.checkpoints.push(self.evm.state().checkpoint());
    }

    fn checkpoint_commit(&mut self) {
        self.checkpoints.pop();
    }

    fn checkpoint_revert(&mut self) {
        let checkpoint = self.checkpoints.pop();
        let features = self.evm.version().features;
        self.evm.state_mut().rollback(checkpoint, features);
    }
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;
    use core::{
        error::Error,
        fmt,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use alloy_consensus::transaction::Recovered;
    #[cfg(feature = "revm")]
    use alloy_evm::{EvmInternals, eth::EthEvmContext, precompiles::PrecompileInput};
    use alloy_primitives::{Bytes, b256, keccak256};
    use evm2::{
        BaseEvmTypes, Precompiles, SpecId, Version,
        bytecode::Bytecode as Evm2Bytecode,
        env::BlockEnv,
        ethereum::TxEnvelope,
        evm::{Database as Evm2Database, Db as Evm2Db, InMemoryDB},
        interpreter::MessageKind,
        registry::{TxRegistry, handler},
    };
    #[cfg(feature = "revm")]
    use revm::{
        Database as RevmDatabase,
        context::JournalTr,
        context_interface::cfg::GasParams as RevmGasParams,
        database::InMemoryDB as RevmDb,
        database_interface::ErasedError,
        primitives::hardfork::SpecId as RevmSpecId,
        state::{AccountInfo as RevmAccountInfo, Bytecode as RevmBytecode},
    };

    use super::*;
    #[cfg(feature = "revm")]
    use crate::EvmPrecompileStorageProvider;
    use crate::StorageCtx;

    /// An existing empty account (no nonce, balance or code) with one stored slot: the EIP-161
    /// case where whether a write touches the account decides if it is cleared.
    const ADDR: Address = Address::repeat_byte(0x42);
    const SLOT: U256 = U256::from_limbs([1, 0, 0, 0]);
    const GAS: u64 = 100_000;

    fn evm2_db() -> InMemoryDB {
        let mut db = InMemoryDB::default();
        db.insert_account_info(&ADDR, evm2::AccountInfo::default());
        db.insert_account_storage(&ADDR, &SLOT, &U256::from(5));
        db
    }

    fn evm2(
        db: InMemoryDB,
        registry: TxRegistry<BaseEvmTypes, evm2::TxResult<BaseEvmTypes>>,
    ) -> Evm<'static, BaseEvmTypes> {
        Evm::new(
            SpecId::OSAKA,
            BlockEnv::<BaseEvmTypes>::default(),
            registry,
            db,
            Precompiles::base(SpecId::OSAKA),
        )
    }

    fn provider<'e, 'db>(
        evm: &'e mut Evm<'db, BaseEvmTypes>,
        gas_limit: u64,
    ) -> Evm2PrecompileStorageProvider<'e, 'db, BaseEvmTypes> {
        provider_with_static(evm, gas_limit, false)
    }

    fn provider_with_static<'e, 'db>(
        evm: &'e mut Evm<'db, BaseEvmTypes>,
        gas_limit: u64,
        is_static: bool,
    ) -> Evm2PrecompileStorageProvider<'e, 'db, BaseEvmTypes> {
        let message = Message::<BaseEvmTypes> {
            gas_limit,
            kind: if is_static { MessageKind::StaticCall } else { MessageKind::Call },
            ..Default::default()
        };
        Evm2PrecompileStorageProvider::new(
            evm,
            &message,
            gas_limit,
            &Version::base(SpecId::OSAKA).gas_params,
            StorageFeatures::Legacy,
        )
    }

    /// Runs a provider `sstore` of zero to `ADDR` with `gas_limit` inside a transaction, and
    /// reports whether the finalized transaction touched `ADDR`.
    fn evm2_sstore_touched(gas_limit: u64) -> bool {
        let registry = TxRegistry::new().with_handler(
            0,
            |tx: &TxEnvelope| Some(tx),
            handler(
                |_| Ok(()),
                move |req, ()| {
                    let _ = provider(req.host, gas_limit).sstore(ADDR, SLOT, U256::ZERO);
                    Ok(evm2::TxResult::<BaseEvmTypes>::default())
                },
            ),
        );
        let mut evm = evm2(evm2_db(), registry);
        let tx = Recovered::new_unchecked(TxEnvelope::Legacy(Default::default()), Address::ZERO);
        let executed = evm.transact(&tx).unwrap();
        executed.changes().account_changes_for(&ADDR).is_some_and(|a| a.touched)
    }

    /// An sstore touches its account, so EIP-161 clears an empty one, as revm does.
    #[test]
    fn sstore_touches_the_account() {
        assert!(evm2_sstore_touched(GAS), "an sstore must touch its account");
    }

    #[cfg(feature = "revm")]
    #[test]
    fn sstore_touches_the_account_like_revm() {
        let mut db = RevmDb::default();
        db.insert_account_info(ADDR, RevmAccountInfo::default());
        db.insert_account_storage(ADDR, SLOT, U256::from(5)).unwrap();
        let mut ctx = EthEvmContext::new(db, RevmSpecId::OSAKA);
        let input = PrecompileInput {
            data: &[],
            gas: GAS,
            reservoir: 0,
            caller: Address::ZERO,
            value: U256::ZERO,
            target_address: Address::ZERO,
            is_static: false,
            bytecode_address: Address::ZERO,
            internals: EvmInternals::from_context(&mut ctx),
        };
        EvmPrecompileStorageProvider::new(input, RevmGasParams::new_spec(RevmSpecId::OSAKA))
            .sstore(ADDR, SLOT, U256::ZERO)
            .unwrap();
        let revm = ctx.journaled_state.inner.state[&ADDR].is_touched();
        assert_eq!(evm2_sstore_touched(GAS), revm);
    }

    /// An sstore that runs out of gas rolls back its write and the account and slot warming.
    #[test]
    fn out_of_gas_sstore_rolls_back_write_and_warmth() {
        let mut evm = evm2(evm2_db(), TxRegistry::new());
        // Past the 2,300 stipend sentry, but short of a cold slot write.
        let result = provider(&mut evm, 3_000).sstore(ADDR, SLOT, U256::from(9));
        assert!(matches!(result, Err(BasePrecompileError::OutOfGas)), "{result:?}");

        let account = Host::<BaseEvmTypes>::load_account(&mut evm, &ADDR, false, false).unwrap();
        assert!(account.is_cold, "the account warm must roll back");
        let slot = Host::<BaseEvmTypes>::sload(&mut evm, &ADDR, &SLOT, false).unwrap();
        assert!(slot.is_cold, "the slot warm must roll back");
        assert_eq!(slot.value, U256::from(5), "the write must roll back");
        assert!(!evm2_sstore_touched(3_000), "the touch must roll back");
    }

    #[test]
    fn origin_reads_tx_env_origin() {
        let origin = Address::repeat_byte(0x99);
        let mut evm = evm2(InMemoryDB::default(), TxRegistry::new());
        evm.tx_env_mut().origin = origin;
        assert_eq!(provider(&mut evm, GAS).origin(), origin);
    }

    #[test]
    fn sload_charges_cold_then_warm_and_oog_rolls_back_warming() {
        let params = Version::base(SpecId::OSAKA).gas_params;
        let warm = params.get(GasId::WarmStorageReadCost);
        let cold = warm + params.get(GasId::ColdStorageAdditionalCost);

        // OOG on cold sload rolls back both account and slot warming.
        let mut evm = evm2(evm2_db(), TxRegistry::new());
        assert_eq!(
            provider(&mut evm, cold - 1).sload(ADDR, SLOT),
            Err(BasePrecompileError::OutOfGas)
        );
        let account = Host::<BaseEvmTypes>::load_account(&mut evm, &ADDR, false, false).unwrap();
        assert!(account.is_cold, "OOG sload must roll back account warming");
        let slot = Host::<BaseEvmTypes>::sload(&mut evm, &ADDR, &SLOT, false).unwrap();
        assert!(slot.is_cold, "OOG sload must roll back slot warming");

        // Fresh EVM: cold read charges warm + cold, second read charges warm only.
        let mut evm = evm2(evm2_db(), TxRegistry::new());
        let mut p = provider(&mut evm, GAS);
        assert_eq!(p.sload(ADDR, SLOT).unwrap(), U256::from(5));
        assert_eq!(p.gas_used(), cold);
        assert_eq!(p.sload(ADDR, SLOT).unwrap(), U256::from(5));
        assert_eq!(p.gas_used(), cold + warm);
    }

    #[test]
    fn sstore_static_precedes_stipend_and_clearing_records_refund() {
        let params = Version::base(SpecId::OSAKA).gas_params;
        let stipend = params.get(GasId::CallStipend);

        // Static call takes precedence over the EIP-2200 CallStipend check and spends no gas.
        let mut evm = evm2(evm2_db(), TxRegistry::new());
        let mut static_p = provider_with_static(&mut evm, stipend, true);
        assert_eq!(
            static_p.sstore(ADDR, SLOT, U256::from(9)),
            Err(BasePrecompileError::StaticCallViolation)
        );
        assert_eq!(static_p.gas_used(), 0);

        // Non-static at exactly CallStipend halts out of gas before writing.
        let mut low_p = provider(&mut evm, stipend);
        assert_eq!(low_p.sstore(ADDR, SLOT, U256::from(9)), Err(BasePrecompileError::OutOfGas));
        assert_eq!(low_p.gas_used(), 0);

        // Clearing an existing non-zero slot records an EIP-3529 refund.
        let mut p = provider(&mut evm, GAS);
        p.sstore(ADDR, SLOT, U256::ZERO).unwrap();
        assert!(p.gas_refunded() > 0, "clearing a pre-existing slot must record a refund");
    }

    #[test]
    fn set_code_static_and_create_keccak_gas() {
        let params = Version::base(SpecId::OSAKA).gas_params;
        let code = Bytecode::new_legacy(Bytes::from_static(&[0x60, 0x00]));
        let deposit_cost = params.get(GasId::CodeDepositCost) * code.len() as u64;
        let create_and_hash = params.get(GasId::Create)
            + KECCAK256_GAS
            + KECCAK256_WORD_GAS * code.len().div_ceil(32) as u64;

        // Static call rejects before spending gas.
        let mut evm = evm2(InMemoryDB::default(), TxRegistry::new());
        let mut static_p = provider_with_static(&mut evm, GAS, true);
        assert_eq!(
            static_p.set_code(ADDR, code.clone()),
            Err(BasePrecompileError::StaticCallViolation)
        );
        assert_eq!(static_p.gas_used(), 0);

        // Empty account pays deposit + CREATE + keccak.
        let mut empty_evm = evm2(InMemoryDB::default(), TxRegistry::new());
        let mut empty_p = provider(&mut empty_evm, GAS);
        empty_p.set_code(ADDR, code.clone()).unwrap();
        let empty_gas = empty_p.gas_used();
        assert_eq!(empty_gas, deposit_cost + create_and_hash);

        // Prefunded account (balance > 0, no code) pays the same as an empty account.
        let mut prefunded_db = InMemoryDB::default();
        prefunded_db.insert_account_info(
            &ADDR,
            evm2::AccountInfo { balance: U256::from(1), ..Default::default() },
        );
        let mut prefunded_evm = evm2(prefunded_db, TxRegistry::new());
        let mut prefunded_p = provider(&mut prefunded_evm, GAS);
        prefunded_p.set_code(ADDR, code).unwrap();
        assert_eq!(prefunded_p.gas_used(), empty_gas);

        // Account that already has code pays only the code deposit cost.
        let mut coded_p = provider(&mut empty_evm, GAS);
        coded_p.set_code(ADDR, Bytecode::new_legacy(Bytes::from_static(&[0x60, 0x01]))).unwrap();
        assert_eq!(coded_p.gas_used(), deposit_cost);
    }

    #[test]
    fn with_account_info_normalizes_zero_code_hash_to_keccak_empty() {
        let params = Version::base(SpecId::OSAKA).gas_params;
        let warm = params.get(GasId::WarmStorageReadCost);
        let cold = warm + params.cold_account_additional_cost();

        let mut evm = evm2(InMemoryDB::default(), TxRegistry::new());
        let mut p = provider(&mut evm, GAS);
        let mut seen_hash = None;
        p.with_account_info(ADDR, &mut |info| {
            seen_hash = Some(info.code_hash);
        })
        .unwrap();
        assert_eq!(seen_hash, Some(KECCAK256_EMPTY));
        assert_eq!(p.gas_used(), cold);

        p.with_account_info(ADDR, &mut |_| {}).unwrap();
        assert_eq!(p.gas_used(), cold + warm);
    }

    #[test]
    fn with_account_code_rejects_missing_code_for_non_empty_hash() {
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            &ADDR,
            evm2::AccountInfo { code_hash: keccak256(b"missing"), ..Default::default() },
        );
        let mut evm = evm2(db, TxRegistry::new());
        let result = provider(&mut evm, GAS).with_account_code(ADDR, &mut |_| {});
        assert!(matches!(result, Err(BasePrecompileError::Fatal(_))), "{result:?}");
    }

    #[test]
    fn emit_event_checks_static_and_charges_log_gas() {
        let params = Version::base(SpecId::OSAKA).gas_params;
        let event = LogData::new_unchecked(
            alloc::vec![b256!(
                "0x1111111111111111111111111111111111111111111111111111111111111111"
            )],
            Bytes::from_static(b"data"),
        );
        let expected_cost =
            u64::from(LOG) + params.log_cost(event.topics().len() as u8, event.data.len());

        let mut evm = evm2(InMemoryDB::default(), TxRegistry::new());
        let mut static_p = provider_with_static(&mut evm, GAS, true);
        assert_eq!(
            static_p.emit_event(ADDR, event.clone()),
            Err(BasePrecompileError::StaticCallViolation)
        );
        assert_eq!(static_p.gas_used(), 0);

        assert_eq!(
            provider(&mut evm, expected_cost - 1).emit_event(ADDR, event.clone()),
            Err(BasePrecompileError::OutOfGas)
        );

        let mut p = provider(&mut evm, GAS);
        p.emit_event(ADDR, event).unwrap();
        assert_eq!(p.gas_used(), expected_cost);
    }

    /// An sstore to an absent account materializes and touches it so EIP-161 finalization wipes
    /// the written slot instead of persisting orphan storage, matching revm.
    #[test]
    fn sstore_on_absent_account_does_not_persist_orphan_storage() {
        let registry = TxRegistry::new().with_handler(
            0,
            |tx: &TxEnvelope| Some(tx),
            handler(
                |_| Ok(()),
                move |req, ()| {
                    provider(req.host, GAS).sstore(ADDR, SLOT, U256::from(99)).unwrap();
                    Ok(evm2::TxResult::<BaseEvmTypes>::default())
                },
            ),
        );
        let mut evm = evm2(InMemoryDB::default(), registry);
        let tx = Recovered::new_unchecked(TxEnvelope::Legacy(Default::default()), Address::ZERO);
        let _ = evm.transact(&tx).unwrap().commit();
        let slot = Host::<BaseEvmTypes>::sload(&mut evm, &ADDR, &SLOT, false).unwrap();
        assert_eq!(slot.value, U256::ZERO, "EIP-161 must wipe slots written to an absent account");
    }

    #[test]
    fn nested_checkpoints_and_storage_ctx_guard_unwind_in_lifo_order() {
        let mut evm = evm2(InMemoryDB::default(), TxRegistry::new());
        let mut p = provider(&mut evm, GAS);
        StorageCtx::enter(&mut p, |ctx| {
            let outer = ctx.checkpoint();
            ctx.sstore(ADDR, SLOT, U256::from(1)).unwrap();
            {
                let _inner = ctx.checkpoint();
                ctx.sstore(ADDR, SLOT, U256::from(2)).unwrap();
                assert_eq!(ctx.sload(ADDR, SLOT).unwrap(), U256::from(2));
            }
            assert_eq!(ctx.sload(ADDR, SLOT).unwrap(), U256::from(1));
            outer.commit();
            assert_eq!(ctx.sload(ADDR, SLOT).unwrap(), U256::from(1));
        });
    }

    /// The provider uses the explicit `gas_limit` (the frame's `gas.remaining()`) rather than
    /// `message.gas_limit`, so gas pre-spent on the frame is respected.
    #[test]
    fn provider_uses_explicit_gas_limit_over_message_gas_limit() {
        let mut evm = evm2(InMemoryDB::default(), TxRegistry::new());
        let message = Message::<BaseEvmTypes> { gas_limit: GAS, ..Default::default() };
        let mut p = Evm2PrecompileStorageProvider::new(
            &mut evm,
            &message,
            50,
            &Version::base(SpecId::OSAKA).gas_params,
            StorageFeatures::Legacy,
        );
        assert_eq!(p.gas_limit(), 50);
        assert_eq!(p.deduct_gas(51), Err(BasePrecompileError::OutOfGas));
        p.deduct_gas(50).unwrap();
        assert_eq!(p.gas_used(), 50);
    }

    /// `set_code` touches its target account for both non-empty and empty bytecode (guaranteed by
    /// evm2's `set_code_slow`), so EIP-161 clears an empty account when empty code is written.
    #[test]
    fn set_code_touches_the_account() {
        for bytecode in [
            Bytecode::new_legacy(Bytes::from_static(&[0x60, 0x00])),
            Bytecode::new_legacy(Bytes::new()),
        ] {
            let registry = TxRegistry::new().with_handler(
                0,
                |tx: &TxEnvelope| Some(tx),
                handler(
                    |_| Ok(()),
                    move |req, ()| {
                        provider(req.host, GAS).set_code(ADDR, bytecode.clone()).unwrap();
                        Ok(evm2::TxResult::<BaseEvmTypes>::default())
                    },
                ),
            );
            let mut evm = evm2(evm2_db(), registry);
            let tx =
                Recovered::new_unchecked(TxEnvelope::Legacy(Default::default()), Address::ZERO);
            let executed = evm.transact(&tx).unwrap();
            assert!(
                executed.changes().account_changes_for(&ADDR).is_some_and(|a| a.touched),
                "set_code must touch the account"
            );
        }
    }

    #[derive(Debug, Default, PartialEq, Eq)]
    struct Reads {
        metadata: usize,
        storage: usize,
        code: usize,
    }

    #[derive(Debug, Default)]
    struct AtomicReads {
        metadata: AtomicUsize,
        storage: AtomicUsize,
        code: AtomicUsize,
    }

    impl AtomicReads {
        fn snapshot(&self) -> Reads {
            Reads {
                metadata: self.metadata.load(Ordering::Relaxed),
                storage: self.storage.load(Ordering::Relaxed),
                code: self.code.load(Ordering::Relaxed),
            }
        }
    }

    #[derive(Debug)]
    struct FixtureDbError;

    impl fmt::Display for FixtureDbError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("fixture database failure")
        }
    }

    impl Error for FixtureDbError {}

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Read {
        Info,
        Slot,
        Code,
    }

    impl Read {
        const ADDRESS: Address = Address::repeat_byte(0x35);
        const KEY: U256 = U256::ONE;
        const ALL: [Self; 3] = [Self::Info, Self::Slot, Self::Code];

        fn run(
            self,
            storage: &mut impl PrecompileStorageProvider,
        ) -> core::result::Result<(), BasePrecompileError> {
            match self {
                Self::Slot => assert_eq!(storage.sload(Self::ADDRESS, Self::KEY)?, U256::from(17)),
                Self::Info => {
                    let mut nonce = None;
                    storage
                        .with_account_info(Self::ADDRESS, &mut |info| nonce = Some(info.nonce))?;
                    assert_eq!(nonce, Some(7));
                }
                Self::Code => {
                    let mut len = None;
                    storage.with_account_code(Self::ADDRESS, &mut |code| len = Some(code.len()))?;
                    assert_eq!(len, Some(1));
                }
            }
            Ok(())
        }

        fn cold_cost(self, params: &GasParams) -> u64 {
            params.get(GasId::WarmStorageReadCost)
                + match self {
                    Self::Slot => params.get(GasId::ColdStorageAdditionalCost),
                    Self::Info | Self::Code => params.cold_account_additional_cost(),
                }
        }
    }

    // External `Database` traits are not mockable with our internal automock attribute. Track
    // metadata, slot, and code independently so materializing a warm account isn't a slot read.
    #[derive(Debug)]
    struct CountingDb {
        reads: Arc<AtomicReads>,
        code_hash: B256,
        code: Bytes,
        nonce: u64,
        fail: Option<Read>,
    }

    impl Default for CountingDb {
        fn default() -> Self {
            let code = Bytes::from_static(&[0x00]);
            Self {
                reads: Arc::new(AtomicReads::default()),
                code_hash: keccak256(&code),
                code,
                nonce: 7,
                fail: None,
            }
        }
    }

    impl CountingDb {
        fn check(&self, read: Read) -> core::result::Result<(), FixtureDbError> {
            if self.fail == Some(read) {
                return Err(FixtureDbError);
            }
            Ok(())
        }
    }

    impl Evm2Database for CountingDb {
        type Error = FixtureDbError;

        fn get_account(
            &mut self,
            _: &Address,
        ) -> core::result::Result<Option<evm2::AccountInfo>, Self::Error> {
            self.reads.metadata.fetch_add(1, Ordering::Relaxed);
            self.check(Read::Info)?;
            Ok(Some(evm2::AccountInfo {
                code: None,
                code_hash: self.code_hash,
                nonce: self.nonce,
                ..Default::default()
            }))
        }

        fn get_storage(
            &mut self,
            _: &Address,
            _: &U256,
        ) -> core::result::Result<U256, Self::Error> {
            self.reads.storage.fetch_add(1, Ordering::Relaxed);
            self.check(Read::Slot)?;
            Ok(U256::from(17))
        }

        fn get_code_by_hash(
            &mut self,
            _: &B256,
        ) -> core::result::Result<Evm2Bytecode, Self::Error> {
            self.reads.code.fetch_add(1, Ordering::Relaxed);
            self.check(Read::Code)?;
            Ok(Evm2Bytecode::new_legacy(self.code.clone()))
        }

        fn get_block_hash(&mut self, _: &U256) -> core::result::Result<B256, Self::Error> {
            unreachable!("state reads don't access block headers")
        }
    }

    #[cfg(feature = "revm")]
    impl RevmDatabase for CountingDb {
        type Error = ErasedError;

        fn basic(
            &mut self,
            _: Address,
        ) -> core::result::Result<Option<RevmAccountInfo>, Self::Error> {
            self.reads.metadata.fetch_add(1, Ordering::Relaxed);
            self.check(Read::Info).map_err(ErasedError::new)?;
            Ok(Some(RevmAccountInfo {
                code: None,
                code_hash: self.code_hash,
                nonce: self.nonce,
                ..Default::default()
            }))
        }

        fn storage(&mut self, _: Address, _: U256) -> core::result::Result<U256, Self::Error> {
            self.reads.storage.fetch_add(1, Ordering::Relaxed);
            self.check(Read::Slot).map_err(ErasedError::new)?;
            Ok(U256::from(17))
        }

        fn code_by_hash(&mut self, _: B256) -> core::result::Result<RevmBytecode, Self::Error> {
            self.reads.code.fetch_add(1, Ordering::Relaxed);
            self.check(Read::Code).map_err(ErasedError::new)?;
            Ok(RevmBytecode::new_raw(self.code.clone()))
        }

        fn block_hash(&mut self, _: u64) -> core::result::Result<B256, Self::Error> {
            unreachable!("state reads don't access block headers")
        }
    }

    fn evm2_with_db<D: Evm2Database + 'static>(db: D) -> Evm<'static, BaseEvmTypes> {
        Evm::new(
            SpecId::OSAKA,
            BlockEnv::<BaseEvmTypes>::default(),
            TxRegistry::new(),
            Evm2Db::new(db),
            Precompiles::base(SpecId::OSAKA),
        )
    }

    fn everest_provider<'e, 'db>(
        evm: &'e mut Evm<'db, BaseEvmTypes>,
        gas_limit: u64,
    ) -> Evm2PrecompileStorageProvider<'e, 'db, BaseEvmTypes> {
        let message = Message::<BaseEvmTypes> { gas_limit, ..Default::default() };
        Evm2PrecompileStorageProvider::new(
            evm,
            &message,
            gas_limit,
            &Version::base(SpecId::OSAKA).gas_params,
            StorageFeatures::Everest,
        )
    }

    #[test]
    fn everest_read_boundaries_and_backend_reads() {
        let params = &Version::base(SpecId::OSAKA).gas_params;
        let warm = params.get(GasId::WarmStorageReadCost);
        for read in Read::ALL {
            let cold = read.cold_cost(params);
            for access_listed in [false, true] {
                for gas in [warm - 1, warm, cold - 1, cold] {
                    let db = CountingDb::default();
                    let reads = Arc::clone(&db.reads);
                    let mut evm = evm2_with_db(db);
                    if access_listed {
                        evm.state_mut().prewarm_storage(&Read::ADDRESS, [Read::KEY]);
                    }
                    let price = if access_listed { warm } else { cold };
                    let admitted = gas >= price;
                    if admitted {
                        let mut p = everest_provider(&mut evm, gas);
                        read.run(&mut p).unwrap();
                        assert_eq!(p.gas_used(), price);
                    } else {
                        assert_eq!(
                            read.run(&mut everest_provider(&mut evm, gas)),
                            Err(BasePrecompileError::OutOfGas)
                        );
                    }
                    assert_eq!(
                        reads.snapshot(),
                        Reads {
                            metadata: usize::from(admitted),
                            storage: usize::from(admitted && read == Read::Slot),
                            code: usize::from(admitted && read == Read::Code),
                        },
                        "{read:?} access_listed={access_listed} gas={gas}"
                    );
                    if !access_listed && !admitted {
                        let account = Host::<BaseEvmTypes>::load_account(
                            &mut evm,
                            &Read::ADDRESS,
                            false,
                            false,
                        )
                        .unwrap();
                        assert!(
                            account.is_cold,
                            "OOG {read:?} at gas={gas} must not leave the account warm"
                        );
                        if read == Read::Slot {
                            let slot = Host::<BaseEvmTypes>::sload(
                                &mut evm,
                                &Read::ADDRESS,
                                &Read::KEY,
                                false,
                            )
                            .unwrap();
                            assert!(
                                slot.is_cold,
                                "OOG sload at gas={gas} must not leave the slot warm"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn everest_under_gassed_cold_reads_return_oog_without_touching_failing_db_or_missing_code() {
        let params = &Version::base(SpecId::OSAKA).gas_params;
        let warm = params.get(GasId::WarmStorageReadCost);
        for read in Read::ALL {
            let cold = read.cold_cost(params);
            for gas in [warm - 1, warm, cold - 1] {
                let db = CountingDb { fail: Some(read), ..Default::default() };
                let reads = Arc::clone(&db.reads);
                let mut evm = evm2_with_db(db);
                assert_eq!(
                    read.run(&mut everest_provider(&mut evm, gas)),
                    Err(BasePrecompileError::OutOfGas),
                    "{read:?} at gas={gas} must return OutOfGas instead of Fatal"
                );
                assert_eq!(reads.snapshot(), Reads::default());
            }
        }

        // Missing bytecode for a non-empty code hash must also halt OutOfGas when under-gassed.
        let cold_code = Read::Code.cold_cost(params);
        for gas in [warm - 1, warm, cold_code - 1] {
            let db = CountingDb { code: Bytes::new(), ..Default::default() };
            let reads = Arc::clone(&db.reads);
            let mut evm = evm2_with_db(db);
            assert_eq!(
                Read::Code.run(&mut everest_provider(&mut evm, gas)),
                Err(BasePrecompileError::OutOfGas)
            );
            assert_eq!(reads.snapshot(), Reads::default());
        }
    }

    #[test]
    fn everest_warm_account_can_materialize_without_loading_a_refused_cold_slot() {
        let db = CountingDb::default();
        let reads = Arc::clone(&db.reads);
        let mut evm = evm2_with_db(db);
        evm.state_mut().prewarm(&Read::ADDRESS);
        let warm = Version::base(SpecId::OSAKA).gas_params.get(GasId::WarmStorageReadCost);
        assert_eq!(
            Read::Slot.run(&mut everest_provider(&mut evm, warm)),
            Err(BasePrecompileError::OutOfGas)
        );
        assert_eq!(reads.snapshot(), Reads { metadata: 1, storage: 0, code: 0 });
        Read::Info.run(&mut everest_provider(&mut evm, warm)).unwrap();
    }

    #[test]
    fn everest_reverted_reads_retry_at_the_cold_price() {
        let params = &Version::base(SpecId::OSAKA).gas_params;
        let warm = params.get(GasId::WarmStorageReadCost);
        for read in Read::ALL {
            let cold = read.cold_cost(params);
            let mut evm = evm2_with_db(CountingDb::default());
            {
                let mut p = everest_provider(&mut evm, cold + warm);
                p.checkpoint();
                p.checkpoint();
                read.run(&mut p).unwrap();
                p.checkpoint_commit();
                read.run(&mut p).unwrap();
                assert_eq!(p.gas_used(), cold + warm);
                p.checkpoint_revert();
            }
            assert_eq!(
                read.run(&mut everest_provider(&mut evm, cold - 1)),
                Err(BasePrecompileError::OutOfGas)
            );
            let mut retry = everest_provider(&mut evm, cold);
            read.run(&mut retry).unwrap();
            assert_eq!(retry.gas_used(), cold);
        }
    }

    #[test]
    fn everest_admitted_database_and_code_integrity_errors_remain_fatal() {
        for read in Read::ALL {
            let db = CountingDb { fail: Some(read), ..Default::default() };
            let mut evm = evm2_with_db(db);
            assert!(matches!(
                read.run(&mut everest_provider(&mut evm, 10_000)),
                Err(BasePrecompileError::Fatal(_))
            ));
        }
        let db = CountingDb { code: Bytes::new(), ..Default::default() };
        let mut evm = evm2_with_db(db);
        assert!(matches!(
            Read::Code.run(&mut everest_provider(&mut evm, 10_000)),
            Err(BasePrecompileError::Fatal(_))
        ));
    }

    #[test]
    fn everest_empty_code_hash_does_not_fetch_bytecode() {
        for code_hash in [KECCAK256_EMPTY, B256::ZERO] {
            let db = CountingDb { code_hash, code: Bytes::new(), ..Default::default() };
            let reads = Arc::clone(&db.reads);
            let mut evm = evm2_with_db(db);
            let mut empty = false;
            everest_provider(&mut evm, 10_000)
                .with_account_code(Read::ADDRESS, &mut |code| empty = code.is_empty())
                .unwrap();
            assert!(empty);
            assert_eq!(reads.snapshot(), Reads { metadata: 1, storage: 0, code: 0 });
        }
    }

    #[cfg(feature = "revm")]
    #[test]
    fn everest_read_admission_matches_revm() {
        #[derive(Debug, PartialEq, Eq)]
        enum Outcome {
            Ok(u64),
            OutOfGas,
            Fatal,
        }

        fn classify(res: core::result::Result<(), BasePrecompileError>, gas_used: u64) -> Outcome {
            match res {
                Ok(()) => Outcome::Ok(gas_used),
                Err(BasePrecompileError::OutOfGas) => Outcome::OutOfGas,
                Err(BasePrecompileError::Fatal(_)) => Outcome::Fatal,
                Err(other) => panic!("unexpected error: {other:?}"),
            }
        }

        let params = &Version::base(SpecId::OSAKA).gas_params;
        let warm = params.get(GasId::WarmStorageReadCost);

        for read in Read::ALL {
            let cold = read.cold_cost(params);
            for access_listed in [false, true] {
                for fail in [None, Some(read)] {
                    for gas in [warm - 1, warm, cold - 1, cold] {
                        let evm2_db = CountingDb { fail, ..Default::default() };
                        let evm2_reads = Arc::clone(&evm2_db.reads);
                        let mut evm = evm2_with_db(evm2_db);
                        if access_listed {
                            evm.state_mut().prewarm_storage(&Read::ADDRESS, [Read::KEY]);
                        }
                        let mut evm2_p = everest_provider(&mut evm, gas);
                        let evm2_res = read.run(&mut evm2_p);
                        let evm2_outcome = classify(evm2_res, evm2_p.gas_used());

                        let revm_db = CountingDb { fail, ..Default::default() };
                        let revm_reads = Arc::clone(&revm_db.reads);
                        let mut ctx = EthEvmContext::new(revm_db, RevmSpecId::OSAKA);
                        if access_listed {
                            ctx.journaled_state.warm_access_list(
                                [(Read::ADDRESS, [Read::KEY].into_iter().collect())]
                                    .into_iter()
                                    .collect(),
                            );
                        }
                        let input = PrecompileInput {
                            data: &[],
                            gas,
                            reservoir: 0,
                            caller: Address::ZERO,
                            value: U256::ZERO,
                            target_address: Address::ZERO,
                            is_static: false,
                            bytecode_address: Address::ZERO,
                            internals: EvmInternals::from_context(&mut ctx),
                        };
                        let mut revm_p = EvmPrecompileStorageProvider::new_with_storage_features(
                            input,
                            RevmGasParams::new_spec(RevmSpecId::OSAKA),
                            StorageFeatures::Everest,
                        );
                        let revm_res = read.run(&mut revm_p);
                        let revm_outcome = classify(revm_res, revm_p.gas_used());

                        assert_eq!(
                            evm2_outcome, revm_outcome,
                            "outcome mismatch for {read:?} access_listed={access_listed} fail={fail:?} gas={gas}"
                        );
                        assert_eq!(
                            evm2_reads.snapshot(),
                            revm_reads.snapshot(),
                            "DB read mismatch for {read:?} access_listed={access_listed} fail={fail:?} gas={gas}"
                        );
                    }
                }
            }
        }
    }
}
