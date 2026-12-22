//! Production EVM-backed [`PrecompileStorageProvider`].
//!
//! [`EvmPrecompileStorageProvider`] wraps an alloy-evm [`PrecompileInput`] and implements
//! [`PrecompileStorageProvider`] by delegating to the live [`EvmInternals`] journal.
//! It is constructed inside each native precompile's `run()` function and passed to
//! [`StorageCtx::enter`] so that `#[contract]`-generated storage types read/write real EVM state.

use alloc::string::ToString;

use alloy_evm::precompiles::PrecompileInput;
use alloy_primitives::{Address, Log, LogData, U256};
use revm::{
    context::journaled_state::{JournalCheckpoint, account::JournaledAccountTr},
    context_interface::cfg::GasParams,
    interpreter::gas::{Gas, LOG},
};

use crate::{
    error::{BasePrecompileError, Result},
    neutral::{AccountInfo, Bytecode, CheckpointStack},
    provider::{
        KECCAK256_GAS, KECCAK256_WORD_GAS, PrecompileStorageProvider, StorageFeatures,
        validate_loaded_code_presence,
    },
};

/// Production [`PrecompileStorageProvider`] backed by a live EVM journal.
///
/// Constructed from a [`PrecompileInput`] inside each native precompile's `run()` function.
/// Pass `&mut self` to [`StorageCtx::enter`] to give `#[contract]` storage types access to
/// the real EVM journal.
#[derive(Debug)]
pub struct EvmPrecompileStorageProvider<'a> {
    internals: alloy_evm::EvmInternals<'a>,
    caller: Address,
    call_value: U256,
    gas: Gas,
    gas_params: GasParams,
    is_static: bool,
    block_number: u64,
    timestamp: U256,
    chain_id: u64,
    beneficiary: Address,
    origin: Address,
    state_gas_used: u64,
    storage_features: StorageFeatures,
    checkpoints: CheckpointStack<JournalCheckpoint>,
}

impl<'a> EvmPrecompileStorageProvider<'a> {
    /// Consume a [`PrecompileInput`] and build the provider.
    ///
    /// `gas_params` drives all EIP-2929/2200/3529 cost calculations.
    /// Pass [`GasParams::default`] when the active spec is unknown at call site.
    pub fn new(input: PrecompileInput<'a>, gas_params: GasParams) -> Self {
        Self::new_with_storage_features(input, gas_params, StorageFeatures::Legacy)
    }

    /// Consume a [`PrecompileInput`] and build the provider with fork-specific storage features.
    pub fn new_with_storage_features(
        input: PrecompileInput<'a>,
        gas_params: GasParams,
        storage_features: StorageFeatures,
    ) -> Self {
        let PrecompileInput { gas, caller, value, is_static, internals, .. } = input;

        let block_number = internals.block_env().number().to::<u64>();
        let timestamp = internals.block_env().timestamp();
        let chain_id = internals.chain_id();
        let beneficiary = internals.block_env().beneficiary();
        let origin = internals.tx_origin();

        Self {
            internals,
            caller,
            call_value: value,
            gas: Gas::new(gas),
            gas_params,
            is_static,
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

    /// Admit an account read and charge its actual journal-reported price before invoking `read`.
    fn read_account(
        &mut self,
        address: Address,
        read: impl FnOnce(&mut dyn JournaledAccountTr) -> Result<()>,
    ) -> Result<()> {
        self.deduct_gas(self.gas_params.warm_storage_read_cost())?;
        let cold_cost = self.gas_params.cold_account_additional_cost();
        let mut account = self
            .internals
            .load_account_mut_skip_cold_load(address, self.gas.remaining() < cold_cost)?;
        if account.is_cold && !self.gas.record_regular_cost(cold_cost) {
            return Err(BasePrecompileError::OutOfGas);
        }
        read(account.data.as_mut())
    }
}

impl PrecompileStorageProvider for EvmPrecompileStorageProvider<'_> {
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

        // Yellow Paper G_codedeposit: 200 gas per byte of deployed bytecode.
        self.deduct_gas(self.gas_params.code_deposit_cost(code_len))?;

        // Charge CREATE equivalent costs whenever code is written to an account that had no code,
        // regardless of its balance. A prefunded account (balance > 0, no code) passes the
        // factory's collision check (which only rejects accounts that already have code), but
        // must still pay G_create and the keccak hash cost.
        let is_new_code = {
            let state_load = self
                .internals
                .load_account(address)
                .map_err(|e| BasePrecompileError::Fatal(e.to_string()))?;
            state_load.data.info.is_empty_code_hash()
        };

        if is_new_code {
            // Yellow Paper G_create: base cost for creating a new contract account.
            self.deduct_gas(self.gas_params.create_cost())?;
            // Yellow Paper G_sha3 + G_sha3word: cost of computing the stored code hash.
            let num_words = code_len.div_ceil(32) as u64;
            self.deduct_gas(
                KECCAK256_GAS.saturating_add(KECCAK256_WORD_GAS.saturating_mul(num_words)),
            )?;
        }

        self.internals
            .set_code(address, code.into())
            .map_err(|e| BasePrecompileError::Fatal(e.to_string()))
    }

    fn with_account_info(
        &mut self,
        address: Address,
        f: &mut dyn FnMut(&AccountInfo),
    ) -> Result<()> {
        if self.storage_features.read_admission_enabled() {
            return self.read_account(address, |account| {
                f(&AccountInfo::from(&account.account().info));
                Ok(())
            });
        }
        // Extract is_cold and copy AccountInfo before releasing the internals borrow.
        // load_account is sufficient: every caller only needs code_hash — never info.code.
        // code_hash is always eagerly populated; load_account_code would fetch bytecode from
        // the database unnecessarily.
        let (info, is_cold) = {
            let state_load = self
                .internals
                .load_account(address)
                .map_err(|e| BasePrecompileError::Fatal(e.to_string()))?;
            (AccountInfo::from(&state_load.data.info), state_load.is_cold)
        };

        // EIP-2929: warm base cost always charged (100)
        self.deduct_gas(self.gas_params.warm_storage_read_cost())?;
        // dynamic cold penalty — total 2600 for a cold account access
        if is_cold {
            self.deduct_gas(self.gas_params.cold_account_additional_cost())?;
        }

        f(&info);
        Ok(())
    }

    fn with_account_code(&mut self, address: Address, f: &mut dyn FnMut(&Bytecode)) -> Result<()> {
        if self.storage_features.read_admission_enabled() {
            return self.read_account(address, |account| {
                let expected_hash = *account.code_hash();
                let code = Bytecode::from(account.load_code()?);
                validate_loaded_code_presence(expected_hash, &code)?;
                f(&code);
                Ok(())
            });
        }
        // Load and copy the full bytecode before releasing the journal borrow.
        let (code, is_cold) = {
            let state_load = self
                .internals
                .load_account_code(address)
                .map_err(|e| BasePrecompileError::Fatal(e.to_string()))?;
            let expected_hash = *state_load.data.code_hash();
            let code = state_load.data.code().map(Bytecode::from).ok_or_else(|| {
                BasePrecompileError::Fatal(
                    "account code unavailable after successful EVM load".to_string(),
                )
            })?;
            validate_loaded_code_presence(expected_hash, &code)?;
            (code, state_load.is_cold)
        };

        // EIP-2929: charge the same account-access cost as `with_account_info`.
        self.deduct_gas(self.gas_params.warm_storage_read_cost())?;
        if is_cold {
            self.deduct_gas(self.gas_params.cold_account_additional_cost())?;
        }

        f(&code);
        Ok(())
    }

    fn sload(&mut self, address: Address, key: U256) -> Result<U256> {
        let checkpoint = self.internals.checkpoint();
        let result = (|| {
            if self.storage_features.read_admission_enabled() {
                self.deduct_gas(self.gas_params.warm_storage_read_cost())?;
                let cold_cost = self.gas_params.cold_storage_additional_cost();
                let skip_cold = self.gas.remaining() < cold_cost;
                // A storage access has one cold surcharge, determined by the slot, not its account.
                // Use the same affordability gate for prerequisite account metadata.
                let slot = self
                    .internals
                    .load_account_mut_skip_cold_load(address, skip_cold)?
                    .sload(key, skip_cold)?
                    .map(|slot| slot.present_value());
                if slot.is_cold {
                    self.deduct_gas(cold_cost)?;
                }
                return Ok(slot.data);
            }
            let s = self
                .internals
                .sload(address, key)
                .map_err(|e| BasePrecompileError::Fatal(e.to_string()))?;

            // EIP-2929: warm base cost always charged
            self.deduct_gas(self.gas_params.warm_storage_read_cost())?;
            // dynamic cold penalty
            if s.is_cold {
                self.deduct_gas(self.gas_params.cold_storage_additional_cost())?;
            }

            Ok(s.data)
        })();

        if result.is_ok() {
            self.internals.checkpoint_commit();
        } else {
            self.internals.checkpoint_revert(checkpoint);
        }

        result
    }

    fn tload(&mut self, address: Address, key: U256) -> Result<U256> {
        self.deduct_gas(self.gas_params.warm_storage_read_cost())?;
        Ok(self.internals.tload(address, key))
    }

    fn tload_unmetered(&mut self, address: Address, key: U256) -> Result<U256> {
        Ok(self.internals.tload(address, key))
    }

    fn sstore(&mut self, address: Address, key: U256, value: U256) -> Result<()> {
        if self.is_static {
            return Err(BasePrecompileError::StaticCallViolation);
        }
        // EIP-2200: if remaining gas is at or below the call stipend (2300), halt with
        // out-of-gas. This is the reentrancy sentry that Solidity's `.transfer()` relies on:
        // forwarding only 2300 gas guarantees the recipient cannot perform state-changing
        // SSTOREs. Without this guard, a warm-dirty rewrite (~200 gas) would succeed where
        // the EVM SSTORE opcode would have halted, breaking the 2300-gas invariant.
        if self.gas.remaining() <= self.gas_params.call_stipend() {
            return Err(BasePrecompileError::OutOfGas);
        }
        let checkpoint = self.internals.checkpoint();
        let result = (|| {
            let s = self
                .internals
                .sstore(address, key, value)
                .map_err(|e| BasePrecompileError::Fatal(e.to_string()))?;

            // EIP-2929: static warm base cost
            self.deduct_gas(self.gas_params.sstore_static_gas())?;
            // EIP-2929 + EIP-2200: dynamic cost (cold penalty + net-metering)
            self.deduct_gas(self.gas_params.sstore_dynamic_gas(true, &s.data, s.is_cold))?;
            // EIP-3529: net-metering refund
            self.refund_gas(self.gas_params.sstore_refund(true, &s.data));

            Ok(())
        })();

        if result.is_ok() {
            self.internals.checkpoint_commit();
        } else {
            self.internals.checkpoint_revert(checkpoint);
        }

        result
    }

    fn tstore(&mut self, address: Address, key: U256, value: U256) -> Result<()> {
        if self.is_static {
            return Err(BasePrecompileError::StaticCallViolation);
        }
        self.deduct_gas(self.gas_params.warm_storage_read_cost())?;
        self.internals.tstore(address, key, value);
        Ok(())
    }

    fn emit_event(&mut self, address: Address, event: LogData) -> Result<()> {
        if self.is_static {
            return Err(BasePrecompileError::StaticCallViolation);
        }
        let cost =
            LOG + self.gas_params.log_cost(event.topics().len() as u8, event.data.len() as u64);
        self.deduct_gas(cost)?;
        self.internals.log(Log { address, data: event });
        Ok(())
    }

    fn deduct_gas(&mut self, gas: u64) -> Result<()> {
        if !self.gas.record_regular_cost(gas) {
            return Err(BasePrecompileError::OutOfGas);
        }
        Ok(())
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
        self.gas.total_gas_spent()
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
        self.checkpoints.push(self.internals.checkpoint());
    }

    fn checkpoint_commit(&mut self) {
        self.checkpoints.pop();
        self.internals.checkpoint_commit();
    }

    fn checkpoint_revert(&mut self) {
        self.internals.checkpoint_revert(self.checkpoints.pop());
    }
}

impl From<alloy_evm::EvmInternalsError> for BasePrecompileError {
    fn from(e: alloy_evm::EvmInternalsError) -> Self {
        Self::Fatal(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use alloy_evm::{EvmInternals, eth::EthEvmContext, precompiles::PrecompileInput};
    use alloy_primitives::{Address, B256, Bytes, U256};
    use revm::{
        Database,
        context::ErasedError,
        context_interface::{JournalTr, cfg::GasParams},
        database::EmptyDB,
        primitives::hardfork::SpecId,
        state::{AccountInfo as RevmAccountInfo, Bytecode as RevmBytecode},
    };

    use crate::{
        BytesLikeHandler, Handler, JournalStorageProvider, StorageCtx,
        error::BasePrecompileError,
        hashmap::HashMapStorageProvider,
        neutral::Bytecode,
        provider::{PrecompileStorageProvider, StorageFeatures},
    };

    fn make_evm_provider<'a>(
        ctx: &'a mut EthEvmContext<EmptyDB>,
        gas_params: GasParams,
        gas: u64,
        is_static: bool,
    ) -> super::EvmPrecompileStorageProvider<'a> {
        make_evm_provider_with_features(ctx, gas_params, gas, is_static, StorageFeatures::Legacy)
    }

    fn make_evm_provider_with_features<'a, DB: alloy_evm::Database>(
        ctx: &'a mut EthEvmContext<DB>,
        gas_params: GasParams,
        gas: u64,
        is_static: bool,
        storage_features: StorageFeatures,
    ) -> super::EvmPrecompileStorageProvider<'a> {
        let input = PrecompileInput {
            data: &[],
            gas,
            reservoir: 0,
            caller: Address::ZERO,
            value: U256::ZERO,
            target_address: Address::ZERO,
            is_static,
            bytecode_address: Address::ZERO,
            internals: EvmInternals::from_context(ctx),
        };
        super::EvmPrecompileStorageProvider::new_with_storage_features(
            input,
            gas_params,
            storage_features,
        )
    }

    fn check_guard_cleanup(provider: &mut impl PrecompileStorageProvider, case: &str) {
        let addr = Address::repeat_byte(0x42);
        let key = U256::from(7);
        provider.tstore(addr, key, U256::from(5)).unwrap();
        let result = catch_unwind(AssertUnwindSafe(|| {
            StorageCtx::enter(provider, |ctx| {
                let outer = ctx.checkpoint();
                ctx.tstore(addr, key, U256::from(11)).unwrap();
                if case == "borrowed" || case == "borrowed_unwind" {
                    let mut guard = Some(outer);
                    ctx.with_account_info(addr, |_| {
                        let _guard = guard.take().unwrap();
                        if case == "borrowed_unwind" {
                            panic!("original panic");
                        }
                        Ok(())
                    })
                    .unwrap();
                    assert_eq!(ctx.tload_unmetered(addr, key).unwrap(), U256::from(5));
                    return;
                }
                let inner = ctx.checkpoint();
                ctx.tstore(addr, key, U256::from(22)).unwrap();
                match case {
                    "nested" => {
                        drop(inner);
                        outer.commit();
                    }
                    "sibling" => {
                        drop(inner);
                        let sibling = ctx.checkpoint();
                        assert_eq!(ctx.tload_unmetered(addr, key).unwrap(), U256::from(11));
                        ctx.tstore(addr, key, U256::from(33)).unwrap();
                        drop(sibling);
                        outer.commit();
                    }
                    "exit" => {
                        drop(inner);
                        drop(outer);
                    }
                    "commit" => outer.commit(),
                    "drop" => drop(outer),
                    "inverted_unwind" => {
                        let _guards = (outer, inner);
                        panic!("original panic");
                    }
                    _ => unreachable!(),
                }
            });
        }));
        let value = provider.tload_unmetered(addr, key).unwrap();
        let committed = matches!(case, "nested" | "sibling");
        assert_eq!(value, U256::from(if committed { 11 } else { 5 }), "{case}");
        if committed || matches!(case, "borrowed" | "exit") {
            result.unwrap();
        } else if case.ends_with("unwind") {
            assert_eq!(result.unwrap_err().downcast_ref::<&str>(), Some(&"original panic"));
        } else {
            assert!(result.is_err());
        }
    }

    #[rstest::rstest]
    fn guard_cleanup_preserves_parent(
        #[values(
            "nested",
            "sibling",
            "exit",
            "commit",
            "drop",
            "borrowed",
            "inverted_unwind",
            "borrowed_unwind"
        )]
        case: &str,
        #[values(true, false)] metered: bool,
    ) {
        let mut ctx = EthEvmContext::new(EmptyDB::default(), SpecId::AMSTERDAM);
        let parent = ctx.journaled_state.checkpoint();
        if metered {
            check_guard_cleanup(
                &mut make_evm_provider(&mut ctx, GasParams::default(), 100_000, false),
                case,
            );
        } else {
            check_guard_cleanup(
                &mut JournalStorageProvider::new(
                    EvmInternals::from_context(&mut ctx),
                    Address::ZERO,
                ),
                case,
            );
        }
        assert_eq!(ctx.journaled_state.depth(), 1);
        ctx.journaled_state.checkpoint_revert(parent);
    }

    fn check_nested_checkpoints(provider: &mut impl PrecompileStorageProvider) {
        let addr = Address::repeat_byte(0x42);
        let key = U256::from(7);
        provider.checkpoint();
        provider.tstore(addr, key, U256::ONE).unwrap();
        provider.checkpoint();
        provider.tstore(addr, key, U256::from(2)).unwrap();
        provider.checkpoint_commit();
        assert_eq!(provider.tload_unmetered(addr, key).unwrap(), U256::from(2));

        provider.checkpoint();
        provider.tstore(addr, key, U256::from(3)).unwrap();
        assert_eq!(provider.tload_unmetered(addr, key).unwrap(), U256::from(3));
        provider.checkpoint_revert();
        assert_eq!(provider.tload_unmetered(addr, key).unwrap(), U256::from(2));
        provider.checkpoint_revert();
        assert_eq!(provider.tload_unmetered(addr, key).unwrap(), U256::ZERO);

        assert!(catch_unwind(AssertUnwindSafe(|| provider.checkpoint_commit())).is_err());
        assert!(catch_unwind(AssertUnwindSafe(|| provider.checkpoint_revert())).is_err());
    }

    #[test]
    fn evm_checkpoints_preserve_parent_journal_depth() {
        let mut ctx = EthEvmContext::new(EmptyDB::default(), SpecId::AMSTERDAM);
        let parent = ctx.journaled_state.checkpoint();
        check_nested_checkpoints(&mut make_evm_provider(
            &mut ctx,
            GasParams::default(),
            100_000,
            false,
        ));
        assert_eq!(ctx.journaled_state.depth(), 1);
        ctx.journaled_state.checkpoint_revert(parent);
    }

    #[test]
    fn journal_checkpoints_preserve_parent_journal_depth() {
        let mut ctx = EthEvmContext::new(EmptyDB::default(), SpecId::AMSTERDAM);
        let parent = ctx.journaled_state.checkpoint();
        check_nested_checkpoints(&mut JournalStorageProvider::new(
            EvmInternals::from_context(&mut ctx),
            Address::ZERO,
        ));
        assert_eq!(ctx.journaled_state.depth(), 1);
        ctx.journaled_state.checkpoint_revert(parent);
    }

    // The external Database trait is not mockable with our internal automock attribute. Track
    // metadata, slot, and code independently so materializing a warm account isn't a slot read.
    #[derive(Debug, Default, PartialEq, Eq)]
    struct Reads {
        metadata: usize,
        storage: usize,
        code: usize,
    }

    #[derive(Debug)]
    struct CountingDb {
        reads: Reads,
        info: RevmAccountInfo,
        code: RevmBytecode,
        fail: Option<Read>,
    }

    impl Default for CountingDb {
        fn default() -> Self {
            let code = RevmBytecode::new_raw(Bytes::from_static(&[0x00]));
            let info = RevmAccountInfo {
                code: None,
                code_hash: code.hash_slow(),
                nonce: 7,
                ..Default::default()
            };
            Self { reads: Reads::default(), info, code, fail: None }
        }
    }

    impl CountingDb {
        fn check(&self, read: Read) -> Result<(), ErasedError> {
            if self.fail == Some(read) {
                return Err(ErasedError::new(std::io::Error::other("fixture database failure")));
            }
            Ok(())
        }
    }

    impl Database for CountingDb {
        type Error = ErasedError;

        fn basic(&mut self, _: Address) -> Result<Option<RevmAccountInfo>, Self::Error> {
            self.reads.metadata += 1;
            self.check(Read::Info)?;
            Ok(Some(self.info.clone()))
        }

        fn storage(&mut self, _: Address, _: U256) -> Result<U256, Self::Error> {
            self.reads.storage += 1;
            self.check(Read::Slot)?;
            Ok(U256::from(17))
        }

        fn code_by_hash(&mut self, _: B256) -> Result<RevmBytecode, Self::Error> {
            self.reads.code += 1;
            self.check(Read::Code)?;
            Ok(self.code.clone())
        }

        fn block_hash(&mut self, _: u64) -> Result<B256, Self::Error> {
            unreachable!("state reads don't access block headers")
        }
    }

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
        ) -> Result<(), BasePrecompileError> {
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
            params.warm_storage_read_cost()
                + match self {
                    Self::Slot => params.cold_storage_additional_cost(),
                    Self::Info | Self::Code => params.cold_account_additional_cost(),
                }
        }
    }

    fn everest(
        ctx: &mut EthEvmContext<CountingDb>,
        gas: u64,
    ) -> super::EvmPrecompileStorageProvider<'_> {
        make_evm_provider_with_features(
            ctx,
            GasParams::new_spec(SpecId::OSAKA),
            gas,
            false,
            StorageFeatures::Everest,
        )
    }

    #[test]
    fn everest_read_boundaries_and_backend_reads() {
        let params = GasParams::new_spec(SpecId::OSAKA);
        let warm = params.warm_storage_read_cost();
        for read in Read::ALL {
            let cold = read.cold_cost(&params);
            for access_listed in [false, true] {
                for gas in [warm - 1, warm, cold - 1, cold] {
                    let mut ctx = EthEvmContext::new(CountingDb::default(), SpecId::OSAKA);
                    if access_listed {
                        ctx.journaled_state.warm_access_list(
                            [(Read::ADDRESS, [Read::KEY].into_iter().collect())]
                                .into_iter()
                                .collect(),
                        );
                    }
                    let price = if access_listed { warm } else { cold };
                    let admitted = gas >= price;
                    if admitted {
                        let mut provider = everest(&mut ctx, gas);
                        read.run(&mut provider).unwrap();
                        assert_eq!(provider.gas_used(), price);
                    } else {
                        assert_eq!(
                            read.run(&mut everest(&mut ctx, gas)),
                            Err(BasePrecompileError::OutOfGas)
                        );
                    }
                    assert_eq!(
                        ctx.journaled_state.database.reads,
                        Reads {
                            metadata: usize::from(admitted),
                            storage: usize::from(admitted && read == Read::Slot),
                            code: usize::from(admitted && read == Read::Code),
                        },
                        "{read:?} access_listed={access_listed} gas={gas}"
                    );
                }
            }
        }
    }

    #[test]
    fn warm_account_can_materialize_without_loading_a_refused_cold_slot() {
        let mut ctx = EthEvmContext::new(CountingDb::default(), SpecId::OSAKA);
        ctx.journaled_state.warm_coinbase_account(Read::ADDRESS);
        let warm = GasParams::new_spec(SpecId::OSAKA).warm_storage_read_cost();
        assert_eq!(
            Read::Slot.run(&mut everest(&mut ctx, warm)),
            Err(BasePrecompileError::OutOfGas)
        );
        assert_eq!(ctx.journaled_state.database.reads, Reads { metadata: 1, storage: 0, code: 0 });
        Read::Info.run(&mut everest(&mut ctx, warm)).unwrap();
    }

    #[test]
    fn everest_reverted_reads_retry_at_the_cold_price() {
        let params = GasParams::new_spec(SpecId::OSAKA);
        for read in Read::ALL {
            let cold = read.cold_cost(&params);
            let mut ctx = EthEvmContext::new(CountingDb::default(), SpecId::OSAKA);
            {
                let mut provider = everest(&mut ctx, cold + params.warm_storage_read_cost());
                provider.checkpoint();
                provider.checkpoint();
                read.run(&mut provider).unwrap();
                provider.checkpoint_commit();
                read.run(&mut provider).unwrap();
                assert_eq!(provider.gas_used(), cold + params.warm_storage_read_cost());
                provider.checkpoint_revert();
            }
            assert_eq!(
                read.run(&mut everest(&mut ctx, cold - 1)),
                Err(BasePrecompileError::OutOfGas)
            );
            let mut retry = everest(&mut ctx, cold);
            read.run(&mut retry).unwrap();
            assert_eq!(retry.gas_used(), cold);
        }
    }

    #[test]
    fn admitted_database_and_code_integrity_errors_remain_fatal() {
        for read in Read::ALL {
            let db = CountingDb { fail: Some(read), ..Default::default() };
            let mut ctx = EthEvmContext::new(db, SpecId::OSAKA);
            assert!(matches!(
                read.run(&mut everest(&mut ctx, 10_000)),
                Err(BasePrecompileError::Fatal(_))
            ));
        }
        let db = CountingDb { code: RevmBytecode::default(), ..Default::default() };
        let mut ctx = EthEvmContext::new(db, SpecId::OSAKA);
        assert!(matches!(
            Read::Code.run(&mut everest(&mut ctx, 10_000)),
            Err(BasePrecompileError::Fatal(_))
        ));
    }

    #[test]
    fn empty_code_hash_does_not_fetch_bytecode() {
        let info = RevmAccountInfo { code: None, ..Default::default() };
        let db = CountingDb { info, ..Default::default() };
        let mut ctx = EthEvmContext::new(db, SpecId::OSAKA);
        let mut empty = false;
        everest(&mut ctx, 10_000)
            .with_account_code(Read::ADDRESS, &mut |code| empty = code.is_empty())
            .unwrap();
        assert!(empty);
        assert_eq!(ctx.journaled_state.database.reads, Reads { metadata: 1, storage: 0, code: 0 });
    }

    /// EIP-2200 stipend boundary: `remaining == call_stipend` (2300) must block.
    #[test]
    fn sstore_oog_at_call_stipend_boundary() {
        let gas_params = GasParams::default();
        let mut ctx = EthEvmContext::new(EmptyDB::default(), SpecId::AMSTERDAM);
        let mut provider =
            make_evm_provider(&mut ctx, gas_params.clone(), gas_params.call_stipend(), false);

        assert_eq!(
            provider.sstore(Address::ZERO, U256::ZERO, U256::from(1u64)),
            Err(BasePrecompileError::OutOfGas),
        );
    }

    /// Below the stipend (2299): also blocked.
    #[test]
    fn sstore_oog_below_call_stipend() {
        let gas_params = GasParams::default();
        let mut ctx = EthEvmContext::new(EmptyDB::default(), SpecId::AMSTERDAM);
        let mut provider =
            make_evm_provider(&mut ctx, gas_params.clone(), gas_params.call_stipend() - 1, false);

        assert_eq!(
            provider.sstore(Address::ZERO, U256::ZERO, U256::from(1u64)),
            Err(BasePrecompileError::OutOfGas),
        );
    }

    /// Strictly above the stipend: guard passes, sstore completes.
    #[test]
    fn sstore_allowed_above_call_stipend() {
        let gas_params = GasParams::default();
        let mut ctx = EthEvmContext::new(EmptyDB::default(), SpecId::AMSTERDAM);
        // Large margin covers the stipend guard + cold sstore costs (~2600 gas).
        let gas = gas_params.call_stipend() + 1_000_000;
        let mut provider = make_evm_provider(&mut ctx, gas_params, gas, false);

        assert!(provider.sstore(Address::ZERO, U256::ZERO, U256::from(1u64)).is_ok());
    }

    #[test]
    fn cobalt_bytes_shrink_records_revm_storage_refund() {
        let gas_params = GasParams::new_spec(SpecId::OSAKA);
        let mut ctx = EthEvmContext::new(EmptyDB::default(), SpecId::OSAKA);
        let address = Address::repeat_byte(0x42);
        let base_slot = U256::from(10u64);
        let mut provider = make_evm_provider_with_features(
            &mut ctx,
            gas_params,
            1_000_000,
            false,
            StorageFeatures::Cobalt,
        );

        StorageCtx::enter(&mut provider, |storage| {
            let mut slot = BytesLikeHandler::<Bytes>::new(base_slot, address, storage);
            slot.write(Bytes::from(vec![0x11; 64])).unwrap();
            assert_eq!(storage.gas_refunded(), 0);

            slot.write(Bytes::from_static(b"short")).unwrap();
            assert!(storage.gas_refunded() > 0, "clearing long-data slots must record a refund");
        });
    }

    /// Static-call violation is checked before the stipend guard.
    #[test]
    fn sstore_static_violation_checked_before_stipend_guard() {
        let gas_params = GasParams::default();
        let mut ctx = EthEvmContext::new(EmptyDB::default(), SpecId::AMSTERDAM);
        // Gas at stipend boundary — both guards would fire, static takes priority.
        let mut provider =
            make_evm_provider(&mut ctx, gas_params.clone(), gas_params.call_stipend(), true);

        assert_eq!(
            provider.sstore(Address::ZERO, U256::ZERO, U256::from(1u64)),
            Err(BasePrecompileError::StaticCallViolation),
        );
    }

    #[test]
    fn unmetered_tload_does_not_expose_opcode_gas() {
        let gas_params = GasParams::new_spec(SpecId::AMSTERDAM);
        let warm_read_cost = gas_params.warm_storage_read_cost();
        let mut ctx = EthEvmContext::new(EmptyDB::default(), SpecId::AMSTERDAM);
        let mut provider = make_evm_provider(&mut ctx, gas_params, 1_000_000, false);

        assert_eq!(provider.tload_unmetered(Address::ZERO, U256::ZERO).unwrap(), U256::ZERO);
        assert_eq!(provider.gas_used(), 0);

        assert_eq!(provider.tload(Address::ZERO, U256::ZERO).unwrap(), U256::ZERO);
        assert_eq!(provider.gas_used(), warm_read_cost);
    }

    #[test]
    fn sstore_oog_reverts_local_journal_mutation() {
        let gas_params = GasParams::new_spec(SpecId::AMSTERDAM);
        let mut ctx = EthEvmContext::new(EmptyDB::default(), SpecId::AMSTERDAM);
        let address = Address::repeat_byte(0x42);
        let key = U256::from(7);
        let value = U256::from(99);

        {
            let input = PrecompileInput {
                data: &[],
                gas: gas_params
                    .call_stipend()
                    .saturating_add(gas_params.sstore_static_gas())
                    .saturating_add(1),
                reservoir: 0,
                caller: Address::ZERO,
                value: U256::ZERO,
                target_address: address,
                is_static: false,
                bytecode_address: address,
                internals: EvmInternals::from_context(&mut ctx),
            };
            let mut provider = super::EvmPrecompileStorageProvider::new(input, gas_params.clone());

            let err = provider.sstore(address, key, value).unwrap_err();

            assert_eq!(err, BasePrecompileError::OutOfGas);
        }

        {
            let input = PrecompileInput {
                data: &[],
                gas: u64::MAX,
                reservoir: 0,
                caller: Address::ZERO,
                value: U256::ZERO,
                target_address: address,
                is_static: false,
                bytecode_address: address,
                internals: EvmInternals::from_context(&mut ctx),
            };
            let mut provider = super::EvmPrecompileStorageProvider::new(input, gas_params.clone());

            assert_eq!(provider.sload(address, key).unwrap(), U256::ZERO);
            assert_eq!(
                provider.gas_used(),
                gas_params
                    .warm_storage_read_cost()
                    .saturating_add(gas_params.cold_storage_additional_cost())
            );
        }
    }

    /// An OOG `sload` must not leave the slot warmed in the journal.
    ///
    /// We give the provider exactly `warm_storage_read_cost - 1` gas so that the
    /// cold read fails (it cannot even afford the warm base cost). A second provider
    /// with unlimited gas then reads the same slot: if the journal still carries the
    /// spurious warm entry the second read would be charged only `warm_storage_read_cost`,
    /// but the slot was never successfully accessed so it must still be cold.
    #[test]
    fn sload_oog_does_not_warm_slot() {
        let gas_params = GasParams::new_spec(SpecId::AMSTERDAM);
        let address = Address::repeat_byte(0x77);
        let key = U256::from(5);

        let mut ctx = EthEvmContext::new(EmptyDB::default(), SpecId::AMSTERDAM);

        // First provider: gas just below warm_storage_read_cost → OOG on sload.
        {
            let input = PrecompileInput {
                data: &[],
                gas: gas_params.warm_storage_read_cost() - 1,
                reservoir: 0,
                caller: Address::ZERO,
                value: U256::ZERO,
                target_address: address,
                is_static: false,
                bytecode_address: address,
                internals: EvmInternals::from_context(&mut ctx),
            };
            let mut provider = super::EvmPrecompileStorageProvider::new(input, gas_params.clone());
            assert_eq!(provider.sload(address, key), Err(BasePrecompileError::OutOfGas));
        }

        // Second provider: unlimited gas. The slot must still be cold, so the full
        // cold read cost (warm_base + cold_additional) must be charged.
        {
            let input = PrecompileInput {
                data: &[],
                gas: u64::MAX,
                reservoir: 0,
                caller: Address::ZERO,
                value: U256::ZERO,
                target_address: address,
                is_static: false,
                bytecode_address: address,
                internals: EvmInternals::from_context(&mut ctx),
            };
            let mut provider = super::EvmPrecompileStorageProvider::new(input, gas_params.clone());
            assert_eq!(provider.sload(address, key).unwrap(), U256::ZERO);
            assert_eq!(
                provider.gas_used(),
                gas_params
                    .warm_storage_read_cost()
                    .saturating_add(gas_params.cold_storage_additional_cost()),
                "slot must still be cold after a failed OOG read"
            );
        }
    }

    /// `set_code` in a static context returns `StaticCallViolation` before any gas is charged.
    #[test]
    fn set_code_static_violation_before_gas_charge() {
        let gas_params = GasParams::default();
        let mut ctx = EthEvmContext::new(EmptyDB::default(), SpecId::AMSTERDAM);
        let gas = 1_000_000;
        let mut provider = make_evm_provider(&mut ctx, gas_params, gas, true);

        assert_eq!(
            provider.set_code(Address::ZERO, Bytecode::new_legacy([0x60u8, 0x00].as_ref().into())),
            Err(BasePrecompileError::StaticCallViolation),
        );
        // No gas must have been consumed.
        assert_eq!(provider.gas_used(), 0);
    }

    /// `set_code` on a prefunded account (balance > 0, no code) must charge the same gas
    /// as a fully empty account. Before the fix, `is_empty()` returned false for prefunded
    /// accounts, silently skipping `G_create` and the keccak hash cost (~32 036 gas).
    #[test]
    fn set_code_prefunded_account_charges_same_gas_as_empty_account() {
        let addr = Address::from([0x43u8; 20]);
        let code = Bytecode::new_legacy([0x60u8, 0x00].as_ref().into());

        let mut empty_provider = HashMapStorageProvider::new(1);
        empty_provider.set_code(addr, code.clone()).unwrap();
        let gas_for_empty = empty_provider.gas_deducted();

        let mut prefunded_provider = HashMapStorageProvider::new(1);
        prefunded_provider.set_balance(addr, U256::from(1u64));
        prefunded_provider.set_code(addr, code).unwrap();
        let gas_for_prefunded = prefunded_provider.gas_deducted();

        assert!(gas_for_empty > 0, "set_code must charge non-zero gas");
        assert_eq!(
            gas_for_empty, gas_for_prefunded,
            "prefunded account must pay identical gas to an empty account"
        );
    }

    /// `set_code` on an account that already has code must replace it without error.
    #[test]
    fn set_code_existing_account_replaces_code() {
        let mut provider = HashMapStorageProvider::new(1);
        let addr = Address::from([0x42u8; 20]);
        let code1 = Bytecode::new_legacy([0x60u8, 0x00].as_ref().into());
        let code2 = Bytecode::new_legacy([0x60u8, 0x01].as_ref().into());
        let expected_hash = code2.hash_slow();

        provider.set_code(addr, code1).unwrap();
        provider.set_code(addr, code2).unwrap();

        assert_eq!(
            provider.get_account_info(addr).map(|i| i.code_hash),
            Some(expected_hash),
            "second set_code must replace the stored code hash"
        );
    }

    #[test]
    fn set_code_static_context_reverts_before_code_mutation() {
        let mut provider = HashMapStorageProvider::new(1);
        provider.set_static(true);
        let addr = Address::from([0x42u8; 20]);
        let code = Bytecode::new_legacy([0x60u8, 0x00].as_ref().into());

        let err = provider.set_code(addr, code).unwrap_err();

        assert_eq!(err, BasePrecompileError::StaticCallViolation);
        assert!(provider.get_account_info(addr).is_none());
    }
}
