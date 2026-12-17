//! Live EVM2 journal and gas accounting for native precompiles.
use alloc::string::ToString;

use alloy_primitives::{Address, Log, LogData, U256};
use evm2::{
    Evm, EvmTypes, SpecId, Version,
    evm::StateCheckpoint,
    interpreter::{GasTracker, Host, Message},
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

/// Journal-backed storage scoped to a single native call.
#[derive(Debug)]
pub struct EvmPrecompileStorageProvider<'a, 'db, T: EvmTypes> {
    internals: &'a mut Evm<'db, T>,
    caller: Address,
    call_value: U256,
    gas: GasTracker,
    is_static: bool,
    state_gas_used: u64,
    storage_features: StorageFeatures,
    checkpoints: CheckpointStack<StateCheckpoint>,
    gas_params: &'static GasParams,
}
impl<'a, 'db, T: EvmTypes> EvmPrecompileStorageProvider<'a, 'db, T> {
    /// Native storage prices follow Osaka regardless of the host fork.
    pub fn new_with_storage_features(
        internals: &'a mut Evm<'db, T>,
        message: &Message<T>,
        gas: u64,
        storage_features: StorageFeatures,
    ) -> Self {
        Self {
            internals,
            caller: message.caller,
            call_value: message.value,
            gas: GasTracker::new(gas),
            is_static: message.is_static(),
            state_gas_used: 0,
            storage_features,
            checkpoints: CheckpointStack::default(),
            gas_params: &Version::base(SpecId::OSAKA).gas_params,
        }
    }
}
impl<T: EvmTypes> PrecompileStorageProvider for EvmPrecompileStorageProvider<'_, '_, T> {
    fn chain_id(&self) -> u64 {
        Evm::tx_env(self.internals).chain_id.to()
    }

    fn timestamp(&self) -> U256 {
        self.internals.block().timestamp
    }

    fn beneficiary(&self) -> Address {
        self.internals.block().beneficiary
    }

    fn block_number(&self) -> u64 {
        self.internals.block().number.to()
    }

    fn set_code(&mut self, address: Address, code: Bytecode) -> Result<()> {
        if self.is_static {
            return Err(BasePrecompileError::StaticCallViolation);
        }

        let code_len = code.len();

        // Yellow Paper G_codedeposit: 200 gas per byte of deployed bytecode.
        self.deduct_gas(
            self.gas_params.get(GasId::CodeDepositCost).saturating_mul(code_len as u64),
        )?;

        // Charge CREATE equivalent costs whenever code is written to an account that had no code,
        // regardless of its balance. A prefunded account (balance > 0, no code) passes the
        // factory's collision check (which only rejects accounts that already have code), but
        // must still pay G_create and the keccak hash cost.
        let is_new_code = {
            let mut account = self
                .internals
                .state_mut()
                .account(&address)
                .map_err(|e| BasePrecompileError::Fatal(e.to_string()))?;
            let _ = account.warm();
            account.is_empty_code_hash()
        };

        if is_new_code {
            // Yellow Paper G_create: base cost for creating a new contract account.
            self.deduct_gas(self.gas_params.get(GasId::Create))?;
            // Yellow Paper G_sha3 + G_sha3word: cost of computing the stored code hash.
            let num_words = code_len.div_ceil(32) as u64;
            self.deduct_gas(
                KECCAK256_GAS.saturating_add(KECCAK256_WORD_GAS.saturating_mul(num_words)),
            )?;
        }

        let mut account = self
            .internals
            .state_mut()
            .account(&address)
            .map_err(|e| BasePrecompileError::Fatal(e.to_string()))?;
        account.touch();
        account.set_code_slow(code.into());
        Ok(())
    }
    fn with_account_info(
        &mut self,
        address: Address,
        f: &mut dyn FnMut(&AccountInfo),
    ) -> Result<()> {
        // Extract is_cold and copy AccountInfo before releasing the internals borrow.
        // load_account is sufficient: every caller only needs code_hash — never info.code.
        // code_hash is always eagerly populated; load_account_code would fetch bytecode from
        // the database unnecessarily.
        let (info, is_cold) = {
            let mut account = self
                .internals
                .state_mut()
                .account(&address)
                .map_err(|e| BasePrecompileError::Fatal(e.to_string()))?;
            (
                AccountInfo {
                    balance: account.balance(),
                    nonce: account.nonce(),
                    code_hash: account.code_hash(),
                },
                account.warm(),
            )
        };

        // EIP-2929: warm base cost always charged (100)
        self.deduct_gas(self.gas_params.get(GasId::WarmStorageReadCost))?;
        // dynamic cold penalty — total 2600 for a cold account access
        if is_cold {
            self.deduct_gas(self.gas_params.cold_account_additional_cost())?;
        }

        f(&info);
        Ok(())
    }

    fn with_account_code(&mut self, address: Address, f: &mut dyn FnMut(&Bytecode)) -> Result<()> {
        // Load and copy the full bytecode before releasing the journal borrow.
        let (code, is_cold) = {
            let mut account = self
                .internals
                .state_mut()
                .account(&address)
                .map_err(|e| BasePrecompileError::Fatal(e.to_string()))?;
            let is_cold = account.warm();
            let expected_hash = account.code_hash();
            let code = Bytecode::from(
                &account.load_code().map_err(|e| BasePrecompileError::Fatal(e.to_string()))?,
            );
            validate_loaded_code_presence(expected_hash, &code)?;
            (code, is_cold)
        };

        // EIP-2929: charge the same account-access cost as `with_account_info`.
        self.deduct_gas(self.gas_params.get(GasId::WarmStorageReadCost))?;
        if is_cold {
            self.deduct_gas(self.gas_params.cold_account_additional_cost())?;
        }

        f(&code);
        Ok(())
    }

    fn sload(&mut self, address: Address, key: U256) -> Result<U256> {
        let checkpoint = self.internals.state_mut().checkpoint();
        let result = (|| {
            // Native contracts can access storage outside the current call target.
            // EVM2's opcode host warms the slot only; also warm its owning account.
            let _ = self
                .internals
                .state_mut()
                .account(&address)
                .map_err(|e| BasePrecompileError::Fatal(e.to_string()))?
                .warm();
            let s = self
                .internals
                .sload(&address, &key, false)
                .map_err(|e| BasePrecompileError::Fatal(e.to_string()))?;

            // EIP-2929: warm base cost always charged
            self.deduct_gas(self.gas_params.get(GasId::WarmStorageReadCost))?;
            // dynamic cold penalty
            if s.is_cold {
                self.deduct_gas(self.gas_params.get(GasId::ColdStorageAdditionalCost))?;
            }

            Ok(s.value)
        })();

        if result.is_err() {
            let features = self.internals.version().features;
            self.internals.state_mut().rollback(checkpoint, features);
        }

        result
    }

    fn tload(&mut self, address: Address, key: U256) -> Result<U256> {
        self.deduct_gas(self.gas_params.get(GasId::WarmStorageReadCost))?;
        Ok(self.internals.state_mut().tload(&address, &key))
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
        if self.gas.remaining() <= self.gas_params.get(GasId::CallStipend) {
            return Err(BasePrecompileError::OutOfGas);
        }
        let checkpoint = self.internals.state_mut().checkpoint();
        let result = (|| {
            // Native contracts can access storage outside the current call target.
            // EVM2's opcode host warms the slot only; also warm its owning account.
            let _ = self
                .internals
                .state_mut()
                .account(&address)
                .map_err(|e| BasePrecompileError::Fatal(e.to_string()))?
                .warm();
            let s = self
                .internals
                .sstore(&address, &key, &value, false)
                .map_err(|e| BasePrecompileError::Fatal(e.to_string()))?;

            // EIP-2929: static warm base cost
            self.deduct_gas(self.gas_params.get(GasId::SstoreStatic))?;
            // EIP-2929 + EIP-2200: dynamic cost (cold penalty + net-metering)
            self.deduct_gas(self.gas_params.sstore_dynamic_gas(true, &s))?;
            // EIP-3529: net-metering refund
            self.refund_gas(self.gas_params.sstore_refund(true, &s));

            Ok(())
        })();

        if result.is_err() {
            let features = self.internals.version().features;
            self.internals.state_mut().rollback(checkpoint, features);
        }

        result
    }

    fn tstore(&mut self, address: Address, key: U256, value: U256) -> Result<()> {
        if self.is_static {
            return Err(BasePrecompileError::StaticCallViolation);
        }
        self.deduct_gas(self.gas_params.get(GasId::WarmStorageReadCost))?;
        self.internals.state_mut().tstore(&address, &key, &value);
        Ok(())
    }

    fn emit_event(&mut self, address: Address, event: LogData) -> Result<()> {
        if self.is_static {
            return Err(BasePrecompileError::StaticCallViolation);
        }
        const LOG_BASE_GAS: u64 = 375;
        let cost =
            LOG_BASE_GAS + self.gas_params.log_cost(event.topics().len() as u8, event.data.len());
        self.deduct_gas(cost)?;
        self.internals.log(Log { address, data: event });
        Ok(())
    }

    fn deduct_gas(&mut self, gas: u64) -> Result<()> {
        if self.gas.try_spend(gas).is_err() {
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
        self.checkpoints.push(self.internals.state_mut().checkpoint());
    }

    fn checkpoint_commit(&mut self) {
        self.checkpoints.pop();
    }

    fn checkpoint_revert(&mut self) {
        let features = self.internals.version().features;
        self.internals.state_mut().rollback(self.checkpoints.pop(), features);
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use alloy_primitives::{Address, Bytes, U256};
    use evm2::{
        BaseEvmTypes, Evm, Precompiles, SpecId, Version,
        ethereum::ethereum_tx_registry,
        evm::InMemoryDB,
        interpreter::GasTracker,
        version::{GasId, GasParams},
    };

    use crate::{
        BytesLikeHandler, Handler, StorageCtx,
        error::BasePrecompileError,
        hashmap::HashMapStorageProvider,
        neutral::Bytecode,
        provider::{PrecompileStorageProvider, StorageFeatures},
    };

    fn new_evm() -> Evm<'static, BaseEvmTypes> {
        let spec = SpecId::OSAKA;
        Evm::new(
            spec,
            Default::default(),
            ethereum_tx_registry(spec),
            InMemoryDB::default(),
            Precompiles::base(spec),
        )
    }
    fn make_evm_provider<'a>(
        ctx: &'a mut Evm<'static, BaseEvmTypes>,
        params: &'static GasParams,
        gas: u64,
        is_static: bool,
    ) -> super::EvmPrecompileStorageProvider<'a, 'static, BaseEvmTypes> {
        make_evm_provider_with_features(ctx, params, gas, is_static, StorageFeatures::Legacy)
    }
    fn make_evm_provider_with_features<'a>(
        ctx: &'a mut Evm<'static, BaseEvmTypes>,
        params: &'static GasParams,
        gas: u64,
        is_static: bool,
        storage_features: StorageFeatures,
    ) -> super::EvmPrecompileStorageProvider<'a, 'static, BaseEvmTypes> {
        super::EvmPrecompileStorageProvider {
            internals: ctx,
            caller: Address::ZERO,
            call_value: U256::ZERO,
            gas: GasTracker::new(gas),
            is_static,
            state_gas_used: 0,
            storage_features,
            checkpoints: Default::default(),
            gas_params: params,
        }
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
                    assert_eq!(ctx.tload(addr, key).unwrap(), U256::from(5));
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
                        assert_eq!(ctx.tload(addr, key).unwrap(), U256::from(11));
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
        let value = provider.tload(addr, key).unwrap();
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
    ) {
        let mut ctx = new_evm();
        let parent = ctx.state_mut().checkpoint();
        check_guard_cleanup(
            &mut make_evm_provider(
                &mut ctx,
                &Version::base(SpecId::OSAKA).gas_params,
                100_000,
                false,
            ),
            case,
        );
        let features = ctx.version().features;
        ctx.state_mut().rollback(parent.clone(), features);
        assert_eq!(ctx.state_mut().checkpoint(), parent);
    }

    fn check_nested_checkpoints(provider: &mut impl PrecompileStorageProvider) {
        let addr = Address::repeat_byte(0x42);
        let key = U256::from(7);
        provider.checkpoint();
        provider.tstore(addr, key, U256::ONE).unwrap();
        provider.checkpoint();
        provider.tstore(addr, key, U256::from(2)).unwrap();
        provider.checkpoint_commit();
        assert_eq!(provider.tload(addr, key).unwrap(), U256::from(2));

        provider.checkpoint();
        provider.tstore(addr, key, U256::from(3)).unwrap();
        assert_eq!(provider.tload(addr, key).unwrap(), U256::from(3));
        provider.checkpoint_revert();
        assert_eq!(provider.tload(addr, key).unwrap(), U256::from(2));
        provider.checkpoint_revert();
        assert_eq!(provider.tload(addr, key).unwrap(), U256::ZERO);

        assert!(catch_unwind(AssertUnwindSafe(|| provider.checkpoint_commit())).is_err());
        assert!(catch_unwind(AssertUnwindSafe(|| provider.checkpoint_revert())).is_err());
    }

    #[test]
    fn evm_checkpoints_preserve_parent_journal_depth() {
        let mut ctx = new_evm();
        let parent = ctx.state_mut().checkpoint();
        check_nested_checkpoints(&mut make_evm_provider(
            &mut ctx,
            &Version::base(SpecId::OSAKA).gas_params,
            100_000,
            false,
        ));
        let features = ctx.version().features;
        ctx.state_mut().rollback(parent.clone(), features);
        assert_eq!(ctx.state_mut().checkpoint(), parent);
    }

    /// EIP-2200 stipend boundary: `remaining == call_stipend` (2300) must block.
    #[test]
    fn sstore_oog_at_call_stipend_boundary() {
        let gas_params = &Version::base(SpecId::OSAKA).gas_params;
        let mut ctx = new_evm();
        let mut provider =
            make_evm_provider(&mut ctx, gas_params, gas_params.get(GasId::CallStipend), false);

        assert_eq!(
            provider.sstore(Address::ZERO, U256::ZERO, U256::from(1u64)),
            Err(BasePrecompileError::OutOfGas),
        );
    }

    /// Below the stipend (2299): also blocked.
    #[test]
    fn sstore_oog_below_call_stipend() {
        let gas_params = &Version::base(SpecId::OSAKA).gas_params;
        let mut ctx = new_evm();
        let mut provider =
            make_evm_provider(&mut ctx, gas_params, gas_params.get(GasId::CallStipend) - 1, false);

        assert_eq!(
            provider.sstore(Address::ZERO, U256::ZERO, U256::from(1u64)),
            Err(BasePrecompileError::OutOfGas),
        );
    }

    /// Strictly above the stipend: guard passes, sstore completes.
    #[test]
    fn sstore_allowed_above_call_stipend() {
        let gas_params = &Version::base(SpecId::OSAKA).gas_params;
        let mut ctx = new_evm();
        // Large margin covers the stipend guard + cold sstore costs (~2600 gas).
        let gas = gas_params.get(GasId::CallStipend) + 1_000_000;
        let mut provider = make_evm_provider(&mut ctx, gas_params, gas, false);

        assert!(provider.sstore(Address::ZERO, U256::ZERO, U256::from(1u64)).is_ok());
    }

    #[test]
    fn cobalt_bytes_shrink_records_evm2_storage_refund() {
        let gas_params = &Version::base(SpecId::OSAKA).gas_params;
        let mut ctx = new_evm();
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
        let gas_params = &Version::base(SpecId::OSAKA).gas_params;
        let mut ctx = new_evm();
        // Gas at stipend boundary — both guards would fire, static takes priority.
        let mut provider =
            make_evm_provider(&mut ctx, gas_params, gas_params.get(GasId::CallStipend), true);

        assert_eq!(
            provider.sstore(Address::ZERO, U256::ZERO, U256::from(1u64)),
            Err(BasePrecompileError::StaticCallViolation),
        );
    }

    #[test]
    fn tload_charges_warm_read_cost() {
        let gas_params = &Version::base(SpecId::OSAKA).gas_params;
        let warm_read_cost = gas_params.get(GasId::WarmStorageReadCost);
        let mut ctx = new_evm();
        let mut provider = make_evm_provider(&mut ctx, gas_params, 1_000_000, false);

        assert_eq!(provider.tload(Address::ZERO, U256::ZERO).unwrap(), U256::ZERO);
        assert_eq!(provider.gas_used(), warm_read_cost);
    }

    #[test]
    fn sstore_oog_reverts_local_journal_mutation() {
        let gas_params = &Version::base(SpecId::OSAKA).gas_params;
        let mut ctx = new_evm();
        let address = Address::repeat_byte(0x42);
        let key = U256::from(7);
        let value = U256::from(99);

        {
            let mut provider = make_evm_provider(
                &mut ctx,
                gas_params,
                gas_params
                    .get(GasId::CallStipend)
                    .saturating_add(gas_params.get(GasId::SstoreStatic))
                    .saturating_add(1),
                false,
            );

            let err = provider.sstore(address, key, value).unwrap_err();

            assert_eq!(err, BasePrecompileError::OutOfGas);
        }

        {
            let mut provider = make_evm_provider(&mut ctx, gas_params, u64::MAX, false);

            assert_eq!(provider.sload(address, key).unwrap(), U256::ZERO);
            assert_eq!(
                provider.gas_used(),
                gas_params
                    .get(GasId::WarmStorageReadCost)
                    .saturating_add(gas_params.get(GasId::ColdStorageAdditionalCost))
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
        let gas_params = &Version::base(SpecId::OSAKA).gas_params;
        let address = Address::repeat_byte(0x77);
        let key = U256::from(5);

        let mut ctx = new_evm();

        // First provider: gas just below warm_storage_read_cost → OOG on sload.
        {
            let mut provider = make_evm_provider(
                &mut ctx,
                gas_params,
                gas_params.get(GasId::WarmStorageReadCost) - 1,
                false,
            );
            assert_eq!(provider.sload(address, key), Err(BasePrecompileError::OutOfGas));
        }

        // Second provider: unlimited gas. The slot must still be cold, so the full
        // cold read cost (warm_base + cold_additional) must be charged.
        {
            let mut provider = make_evm_provider(&mut ctx, gas_params, u64::MAX, false);
            assert_eq!(provider.sload(address, key).unwrap(), U256::ZERO);
            assert_eq!(
                provider.gas_used(),
                gas_params
                    .get(GasId::WarmStorageReadCost)
                    .saturating_add(gas_params.get(GasId::ColdStorageAdditionalCost)),
                "slot must still be cold after a failed OOG read"
            );
        }
    }

    /// `set_code` in a static context returns `StaticCallViolation` before any gas is charged.
    #[test]
    fn set_code_static_violation_before_gas_charge() {
        let gas_params = &Version::base(SpecId::OSAKA).gas_params;
        let mut ctx = new_evm();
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
