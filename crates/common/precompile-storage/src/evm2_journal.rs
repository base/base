//! Gas-free evm2-state-backed [`PrecompileStorageProvider`].
//!
//! [`Evm2JournalStorageProvider`] is the evm2 counterpart of the revm
//! [`JournalStorageProvider`](crate::JournalStorageProvider): it reads and writes the live evm2
//! [`Evm`] state without metering any gas. It exists for the *enshrined* Base transaction execution path,
//! which runs around (not inside) an EVM call and meters its own gas via the Base transaction intrinsic
//! schedule; the metered [`Evm2PrecompileStorageProvider`](crate::Evm2PrecompileStorageProvider)
//! would double-count storage gas there.
//!
//! Account and slot accesses warm exactly what the revm journal provider warms, so the calls that
//! follow observe the same EIP-2929 warm set on both engines.

use alloc::{
    borrow::Cow,
    string::{String, ToString},
};
use core::fmt::Display;

use alloy_primitives::{Address, B256, KECCAK256_EMPTY, LogData, U256, keccak256};
use evm2::{
    Evm, EvmTypes,
    evm::{AccountLoad, StateCheckpoint},
    interpreter::Host,
};

use crate::{
    error::{BasePrecompileError, Result},
    evm2_compat::Evm2TxOrigin,
    neutral::{AccountInfo, Bytecode, CheckpointStack},
    provider::{PrecompileStorageProvider, validate_loaded_code_presence},
};

/// Gas-free [`PrecompileStorageProvider`] backed by a live evm2 [`Evm`] state.
///
/// Pass `&mut self` to [`StorageCtx::enter`](crate::StorageCtx::enter) so `#[contract]` storage
/// types read and write the evm2 state. All gas accounting methods are no-ops:
/// [`gas_limit`](PrecompileStorageProvider::gas_limit) reports [`u64::MAX`] and nothing is ever
/// deducted.
///
/// State failures surface to the storage layer as [`BasePrecompileError::Fatal`], which callers
/// may stringify into a transaction-level error. The provider therefore also records the first
/// such failure so the caller can tell a database fault apart from an invalid transaction via
/// [`take_database_error`](Self::take_database_error).
#[derive(Debug)]
pub struct Evm2JournalStorageProvider<'e, 'db, T: EvmTypes> {
    evm: &'e mut Evm<'db, T>,
    database_error: Option<String>,
    caller: Address,
    block_number: u64,
    timestamp: U256,
    chain_id: u64,
    beneficiary: Address,
    origin: Address,
    checkpoints: CheckpointStack<StateCheckpoint>,
}

impl<'e, 'db, T> Evm2JournalStorageProvider<'e, 'db, T>
where
    T: EvmTypes,
    T::EvmExt: Evm2TxOrigin,
{
    /// Builds a gas-free provider over `evm`, attributing storage access to `caller`. Block
    /// metadata and the transaction origin are snapshotted from the EVM.
    pub fn new(evm: &'e mut Evm<'db, T>, caller: Address) -> Self {
        let block = evm.block();
        let block_number = block.number.saturating_to::<u64>();
        let timestamp = block.timestamp;
        let beneficiary = block.beneficiary;
        let chain_id = evm.version().chain_id;
        let origin = evm.ext().tx_origin();
        Self {
            evm,
            database_error: None,
            caller,
            block_number,
            timestamp,
            chain_id,
            beneficiary,
            origin,
            checkpoints: CheckpointStack::default(),
        }
    }
}

impl<T: EvmTypes> Evm2JournalStorageProvider<'_, '_, T> {
    /// Takes the first state failure observed since construction (or the previous take), if any.
    pub const fn take_database_error(&mut self) -> Option<String> {
        self.database_error.take()
    }

    fn database_failure(
        database_error: &mut Option<String>,
        error: impl Display,
    ) -> BasePrecompileError {
        let message = error.to_string();
        database_error.get_or_insert_with(|| message.clone());
        BasePrecompileError::Fatal(message)
    }

    /// Loads (and warms) `address`.
    fn load_account(&mut self, address: Address, load_code: bool) -> Result<AccountLoad> {
        Host::<T>::load_account(self.evm, &address, load_code, false)
            .map_err(|error| Self::database_failure(&mut self.database_error, error))
    }

    /// Code hash of a loaded account, reporting accounts without code as [`KECCAK256_EMPTY`].
    ///
    /// evm2 reports a zero code hash for accounts absent from state, where revm reports the empty
    /// code hash.
    fn code_hash(account: &AccountLoad) -> B256 {
        if account.code_hash.is_zero() { KECCAK256_EMPTY } else { account.code_hash }
    }
}

impl<T: EvmTypes> PrecompileStorageProvider for Evm2JournalStorageProvider<'_, '_, T> {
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
        self.load_account(address, false)?;
        self.evm
            .state_mut()
            .account(&address)
            .map_err(|error| Self::database_failure(&mut self.database_error, error))?
            .set_code_slow(code.into());
        Ok(())
    }

    fn with_account_info(
        &mut self,
        address: Address,
        f: &mut dyn FnMut(&AccountInfo),
    ) -> Result<()> {
        let account = self.load_account(address, false)?;
        f(&AccountInfo {
            balance: account.balance,
            nonce: account.nonce,
            code_hash: Self::code_hash(&account),
        });
        Ok(())
    }

    fn with_account_code(&mut self, address: Address, f: &mut dyn FnMut(&Bytecode)) -> Result<()> {
        let account = self.load_account(address, true)?;
        let code = Bytecode::from(&account.code);
        validate_loaded_code_presence(account.code_hash, &code)?;
        f(&code);
        Ok(())
    }

    fn sload(&mut self, address: Address, key: U256) -> Result<U256> {
        // revm loads (and warms) the account before reading a slot; mirror it so later account
        // reads see the same warm state on both engines.
        self.load_account(address, false)?;
        Host::<T>::sload(self.evm, &address, &key, false)
            .map(|slot| slot.value)
            .map_err(|error| Self::database_failure(&mut self.database_error, error))
    }

    fn tload(&mut self, address: Address, key: U256) -> Result<U256> {
        Ok(Host::<T>::tload(self.evm, &address, &key))
    }

    fn tload_unmetered(&mut self, address: Address, key: U256) -> Result<U256> {
        Ok(Host::<T>::tload(self.evm, &address, &key))
    }

    fn sstore(&mut self, address: Address, key: U256, value: U256) -> Result<()> {
        // Writing only mutates storage; it deliberately does not change nonce/balance/code. Code-less
        // enshrined system accounts that hold persistent storage (e.g. the 2D `NonceManager`) are
        // made EIP-161-non-empty out of band by the Everest transition's code stub. The write
        // touches the account, as revm's sstore does; evm2's host sstore does not.
        // Expects a non-empty target (enshrined accounts carry code stubs): evm2 finalizes a write
        // to an absent account differently from revm.
        self.load_account(address, false)?;
        self.evm
            .state_mut()
            .account(&address)
            .map_err(|error| Self::database_failure(&mut self.database_error, error))?
            .touch();
        Host::<T>::sstore(self.evm, &address, &key, &value, false)
            .map(|_| ())
            .map_err(|error| Self::database_failure(&mut self.database_error, error))
    }

    fn tstore(&mut self, address: Address, key: U256, value: U256) -> Result<()> {
        Host::<T>::tstore(self.evm, &address, &key, &value);
        Ok(())
    }

    fn emit_event(&mut self, address: Address, event: LogData) -> Result<()> {
        Host::<T>::log(
            self.evm,
            &address,
            Cow::Borrowed(event.topics()),
            Cow::Borrowed(event.data.as_ref()),
        );
        Ok(())
    }

    fn deduct_gas(&mut self, _gas: u64) -> Result<()> {
        Ok(())
    }

    fn deduct_state_gas(&mut self, _gas: u64) -> Result<()> {
        Ok(())
    }

    fn refund_gas(&mut self, _gas: i64) {}

    fn gas_limit(&self) -> u64 {
        u64::MAX
    }

    fn gas_used(&self) -> u64 {
        0
    }

    fn state_gas_used(&self) -> u64 {
        0
    }

    fn gas_refunded(&self) -> i64 {
        0
    }

    fn reservoir(&self) -> u64 {
        0
    }

    fn is_static(&self) -> bool {
        false
    }

    fn call_value(&self) -> U256 {
        U256::ZERO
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

    fn metered_keccak256(&mut self, data: &[u8]) -> Result<B256> {
        Ok(keccak256(data))
    }
}

#[cfg(test)]
mod tests {
    use alloy_consensus::transaction::Recovered;
    #[cfg(feature = "revm")]
    use alloy_evm::{EvmInternals, eth::EthEvmContext};
    use alloy_primitives::Bytes;
    use evm2::{
        BaseEvmTypes, Precompiles, SpecId,
        env::BlockEnv,
        ethereum::TxEnvelope,
        evm::InMemoryDB,
        registry::{TxRegistry, handler},
    };
    #[cfg(feature = "revm")]
    use revm::{
        database::InMemoryDB as RevmDb, primitives::hardfork::SpecId as RevmSpecId,
        state::AccountInfo as RevmAccountInfo,
    };

    use super::*;
    #[cfg(feature = "revm")]
    use crate::JournalStorageProvider;

    /// An existing empty account (no nonce, balance or code) with one stored slot: the EIP-161
    /// case where whether a write touches the account decides if it is cleared.
    const ADDR: Address = Address::repeat_byte(0x42);
    const SLOT: U256 = U256::from_limbs([1, 0, 0, 0]);

    /// Runs `body` inside a transaction on an evm2 EVM holding `ADDR`, then reports whether the
    /// finalized transaction touched `ADDR`.
    fn evm2_touched(body: fn(&mut Evm<'_, BaseEvmTypes>)) -> bool {
        let mut db = InMemoryDB::default();
        db.insert_account_info(&ADDR, evm2::AccountInfo::default());
        db.insert_account_storage(&ADDR, &SLOT, &U256::from(5));
        let registry = TxRegistry::new().with_handler(
            0,
            |tx: &TxEnvelope| Some(tx),
            handler(
                |_| Ok(()),
                move |req, ()| {
                    body(req.host);
                    Ok(evm2::TxResult::<BaseEvmTypes>::default())
                },
            ),
        );
        let mut evm = Evm::<BaseEvmTypes>::new(
            SpecId::OSAKA,
            BlockEnv::<BaseEvmTypes>::default(),
            registry,
            db,
            Precompiles::base(SpecId::OSAKA),
        );
        let tx = Recovered::new_unchecked(TxEnvelope::Legacy(Default::default()), Address::ZERO);
        let executed = evm.transact(&tx).unwrap();
        executed.changes().account_changes_for(&ADDR).is_some_and(|account| account.touched)
    }

    /// Runs `body` against the revm journal holding `ADDR` and reports whether it touched `ADDR`.
    #[cfg(feature = "revm")]
    fn revm_touched(body: fn(EvmInternals<'_>)) -> bool {
        let mut db = RevmDb::default();
        db.insert_account_info(ADDR, RevmAccountInfo::default());
        db.insert_account_storage(ADDR, SLOT, U256::from(5)).unwrap();
        let mut ctx = EthEvmContext::new(db, RevmSpecId::OSAKA);
        body(EvmInternals::from_context(&mut ctx));
        ctx.journaled_state.inner.state.get(&ADDR).is_some_and(|account| account.is_touched())
    }

    /// An sstore touches its account, so EIP-161 clears an empty one, as revm does.
    #[test]
    fn sstore_touches_the_account() {
        let evm2 = evm2_touched(|evm| {
            Evm2JournalStorageProvider::new(evm, Address::ZERO)
                .sstore(ADDR, SLOT, U256::ZERO)
                .unwrap();
        });
        assert!(evm2, "an sstore must touch its account");
        #[cfg(feature = "revm")]
        assert_eq!(
            revm_touched(|internals| {
                JournalStorageProvider::new(internals, Address::ZERO)
                    .sstore(ADDR, SLOT, U256::ZERO)
                    .unwrap();
            }),
            evm2,
        );
    }

    #[test]
    fn set_code_warms_the_account_for_subsequent_calls() {
        let mut evm = Evm::<BaseEvmTypes>::new(
            SpecId::OSAKA,
            BlockEnv::<BaseEvmTypes>::default(),
            TxRegistry::new(),
            InMemoryDB::default(),
            Precompiles::base(SpecId::OSAKA),
        );
        Evm2JournalStorageProvider::new(&mut evm, Address::ZERO)
            .set_code(ADDR, Bytecode::new_legacy(Bytes::from_static(&[0x00])))
            .unwrap();
        let account = Host::<BaseEvmTypes>::load_account(&mut evm, &ADDR, true, false).unwrap();
        assert!(!account.is_cold);
    }

    /// Nested checkpoints unwind in LIFO order: the inner revert drops only its own write, and
    /// the outer commit keeps the rest.
    #[test]
    fn nested_checkpoints_revert_in_lifo_order() {
        let mut evm = Evm::<BaseEvmTypes>::new(
            SpecId::OSAKA,
            BlockEnv::<BaseEvmTypes>::default(),
            TxRegistry::new(),
            InMemoryDB::default(),
            Precompiles::base(SpecId::OSAKA),
        );
        let mut provider = Evm2JournalStorageProvider::new(&mut evm, Address::ZERO);
        provider.checkpoint();
        provider.sstore(ADDR, SLOT, U256::from(1)).unwrap();
        provider.checkpoint();
        provider.sstore(ADDR, SLOT, U256::from(2)).unwrap();
        provider.checkpoint_revert();
        assert_eq!(provider.sload(ADDR, SLOT).unwrap(), U256::from(1));
        provider.checkpoint_commit();
        assert_eq!(provider.sload(ADDR, SLOT).unwrap(), U256::from(1));
    }
}
