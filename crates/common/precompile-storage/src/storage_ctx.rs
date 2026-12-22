//! Explicit storage context for Base native precompiles.
//!
//! [`StorageCtx`] is a token that provides access to the current
//! scoped [`PrecompileStorageProvider`]. All storage operations within a
//! precompile call receive a context from [`StorageCtx::enter`].

use alloc::string::ToString;
use core::{
    cell::{Cell, RefCell},
    fmt,
};

use alloy_primitives::{Address, B256, Bytes, LogData, U256};

use crate::{
    error::{BasePrecompileError, DelegateCallNotAllowed, Result},
    neutral::{AccountInfo, Bytecode, PrecompileOutput, PrecompileResult},
    provider::{PrecompileStorageProvider, StorageFeatures},
};

// Open provider frames can outlive their guards until the next borrow. The live guard
// depth must remain writable during callbacks; None poisons the scope after an inverted drop.
type ScopedProvider<'a> =
    (RefCell<(&'a mut dyn PrecompileStorageProvider, usize)>, Cell<Option<usize>>);

/// Scoped handle providing access to the active [`PrecompileStorageProvider`].
///
/// Values of this type are created by [`StorageCtx::enter`] and cannot outlive
/// that closure.
#[derive(Clone, Copy)]
pub struct StorageCtx<'a> {
    scope: &'a ScopedProvider<'a>,
}

impl fmt::Debug for StorageCtx<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StorageCtx").finish_non_exhaustive()
    }
}

impl StorageCtx<'_> {
    /// Enter the storage context. All storage operations must happen within the closure.
    ///
    /// # Panics
    /// Dropping a guard out of order invalidates this context. The next access or normal
    /// return panics, and the scope rolls back all still-open checkpoints in reverse order.
    pub fn enter<S, R>(storage: &mut S, f: impl for<'ctx> FnOnce(StorageCtx<'ctx>) -> R) -> R
    where
        S: PrecompileStorageProvider,
    {
        let scope: ScopedProvider<'_> = (RefCell::new((storage, 0)), Cell::new(Some(0)));
        // Depth zero owns cleanup after the closure releases all provider borrows.
        let root = CheckpointGuard { storage: StorageCtx { scope: &scope }, depth: 0 };
        let result = f(root.storage);
        assert_eq!(root.storage.active_depth(), 0, "unclosed checkpoint");
        result
    }

    /// Enters the storage context for one native precompile call.
    ///
    /// `min_gas` is the base cost every call pays, out of the `gas` the call carries. A call
    /// carrying less halts out of gas without constructing the provider, so a call that cannot
    /// pay costs the node only the lookup.
    ///
    /// Native precompiles only run in their own account context: a delegated call
    /// (`DELEGATECALL`/`CALLCODE`, `is_direct_call == false`) reverts with
    /// [`DelegateCallNotAllowed`] and `min_gas` used, without constructing the provider.
    pub fn enter_direct_call<S>(
        is_direct_call: bool,
        gas: u64,
        min_gas: u64,
        make_storage: impl FnOnce() -> S,
        f: impl for<'ctx> FnOnce(StorageCtx<'ctx>) -> PrecompileResult,
    ) -> PrecompileResult
    where
        S: PrecompileStorageProvider,
    {
        if gas < min_gas {
            return BasePrecompileError::OutOfGas.into_precompile_result(0, 0);
        }
        if !is_direct_call {
            return BasePrecompileError::revert(DelegateCallNotAllowed {})
                .into_precompile_result(min_gas, 0);
        }
        Self::enter(&mut make_storage(), f)
    }
}

impl<'a> StorageCtx<'a> {
    const fn active_depth(&self) -> usize {
        self.scope.1.get().expect("stale or out-of-order checkpoint")
    }

    fn rollback_to(
        (provider, open): &mut (&mut dyn PrecompileStorageProvider, usize),
        depth: usize,
    ) {
        while *open > depth {
            provider.checkpoint_revert();
            *open -= 1;
        }
    }

    fn with_storage<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut dyn PrecompileStorageProvider) -> R,
    {
        let mut guard = self.scope.0.borrow_mut();
        Self::rollback_to(&mut guard, self.active_depth());
        f(guard.0)
    }

    fn try_with_storage<F, R>(&self, f: F) -> Result<R>
    where
        F: FnOnce(&mut dyn PrecompileStorageProvider) -> Result<R>,
    {
        let mut guard = self.scope.0.try_borrow_mut().map_err(|_| {
            BasePrecompileError::Fatal("Storage context is already mutably borrowed".to_string())
        })?;
        Self::rollback_to(&mut guard, self.active_depth());
        f(guard.0)
    }

    // --- Provider method delegates ---

    /// Executes a closure with account info, returning the closure's result.
    pub fn with_account_info<T>(
        &self,
        address: Address,
        mut f: impl FnMut(&AccountInfo) -> Result<T>,
    ) -> Result<T> {
        let mut result: Option<Result<T>> = None;
        self.try_with_storage(|s| {
            s.with_account_info(address, &mut |info| {
                result = Some(f(info));
            })
        })?;
        result.unwrap_or_else(|| {
            Err(BasePrecompileError::Fatal(
                "with_account_info callback was not invoked".to_string(),
            ))
        })
    }

    /// Executes a closure with full account bytecode, returning the closure's result.
    pub fn with_account_code<T>(
        &self,
        address: Address,
        mut f: impl FnMut(&Bytecode) -> Result<T>,
    ) -> Result<T> {
        let mut result: Option<Result<T>> = None;
        self.try_with_storage(|s| {
            s.with_account_code(address, &mut |code| {
                result = Some(f(code));
            })
        })?;
        result.unwrap_or_else(|| {
            Err(BasePrecompileError::Fatal(
                "with_account_code callback was not invoked".to_string(),
            ))
        })
    }

    /// Returns the current chain ID.
    pub fn chain_id(&self) -> u64 {
        self.with_storage(|s| s.chain_id())
    }
    /// Returns the current block timestamp.
    pub fn timestamp(&self) -> U256 {
        self.with_storage(|s| s.timestamp())
    }
    /// Returns the block beneficiary (coinbase).
    pub fn beneficiary(&self) -> Address {
        self.with_storage(|s| s.beneficiary())
    }
    /// Returns the current block number.
    pub fn block_number(&self) -> u64 {
        self.with_storage(|s| s.block_number())
    }
    /// Returns the transaction origin (`tx.origin`).
    pub fn origin(&self) -> Address {
        self.with_storage(|s| s.origin())
    }

    /// Sets the bytecode at the given address.
    pub fn set_code(&self, address: Address, code: Bytecode) -> Result<()> {
        self.try_with_storage(|s| s.set_code(address, code))
    }

    /// Performs an SLOAD (persistent storage read).
    pub fn sload(&self, address: Address, key: U256) -> Result<U256> {
        self.try_with_storage(|s| s.sload(address, key))
    }

    /// Performs a TLOAD (transient storage read).
    pub fn tload(&self, address: Address, key: U256) -> Result<U256> {
        self.try_with_storage(|s| s.tload(address, key))
    }

    /// Reads transient storage without exposing a TLOAD opcode charge.
    ///
    /// Use this only when the native operation applies its own gas schedule.
    pub fn tload_unmetered(&self, address: Address, key: U256) -> Result<U256> {
        self.try_with_storage(|s| s.tload_unmetered(address, key))
    }

    /// Performs an SSTORE (persistent storage write).
    pub fn sstore(&self, address: Address, key: U256, value: U256) -> Result<()> {
        self.try_with_storage(|s| s.sstore(address, key, value))
    }

    /// Checks whether the current call context permits storage writes.
    pub fn ensure_writable(&self) -> Result<()> {
        if self.is_static() { Err(BasePrecompileError::StaticCallViolation) } else { Ok(()) }
    }

    /// Performs a TSTORE (transient storage write).
    pub fn tstore(&self, address: Address, key: U256, value: U256) -> Result<()> {
        self.try_with_storage(|s| s.tstore(address, key, value))
    }

    /// Emits an event from the given contract address.
    pub fn emit_event(&self, address: Address, event: LogData) -> Result<()> {
        self.try_with_storage(|s| s.emit_event(address, event))
    }

    /// Adds gas to the refund counter.
    pub fn refund_gas(&self, gas: i64) {
        self.with_storage(|s| s.refund_gas(gas))
    }
    /// Returns the gas limit for this precompile call.
    pub fn gas_limit(&self) -> u64 {
        self.with_storage(|s| s.gas_limit())
    }
    /// Returns the gas used so far.
    pub fn gas_used(&self) -> u64 {
        self.with_storage(|s| s.gas_used())
    }
    /// Returns the state-creating gas spent so far (EIP-8037).
    pub fn state_gas_used(&self) -> u64 {
        self.with_storage(|s| s.state_gas_used())
    }
    /// Returns the gas refunded so far.
    pub fn gas_refunded(&self) -> i64 {
        self.with_storage(|s| s.gas_refunded())
    }
    /// Returns the remaining EIP-8037 state-gas reservoir.
    pub fn reservoir(&self) -> u64 {
        self.with_storage(|s| s.reservoir())
    }
    /// Returns the active persistent-storage features.
    pub fn storage_features(&self) -> StorageFeatures {
        self.with_storage(|s| s.storage_features())
    }
    /// Returns whether the current call context is static.
    pub fn is_static(&self) -> bool {
        self.with_storage(|s| s.is_static())
    }
    /// Returns the native value (in wei) attached to this precompile call.
    pub fn call_value(&self) -> U256 {
        self.with_storage(|s| s.call_value())
    }
    /// Returns the address that called this precompile.
    pub fn caller(&self) -> Address {
        self.with_storage(|s| s.caller())
    }

    /// Executes `f` with a temporary caller override, restoring the previous caller on exit.
    pub fn with_caller<R>(&self, caller: Address, f: impl FnOnce() -> R) -> R {
        let previous = self.with_storage(|s| s.replace_caller(caller));
        let _guard = CallerGuard { storage: *self, previous: Some(previous) };
        f()
    }

    /// Deducts gas from the remaining gas, returning `OutOfGas` if insufficient.
    pub fn deduct_gas(&self, gas: u64) -> Result<()> {
        self.try_with_storage(|s| s.deduct_gas(gas))
    }

    /// Computes keccak256 and charges the appropriate gas.
    pub fn metered_keccak256(&self, data: &[u8]) -> Result<B256> {
        self.try_with_storage(|s| s.metered_keccak256(data))
    }

    /// Creates a journal checkpoint and returns a RAII guard that auto-reverts on drop.
    pub fn checkpoint(&self) -> CheckpointGuard<'a> {
        let (storage, live) = self.scope;
        let mut scope = storage.borrow_mut();
        let depth = self.active_depth();
        Self::rollback_to(&mut scope, depth);
        let (provider, open) = &mut *scope;
        provider.checkpoint();
        *open += 1;
        live.set(Some(depth + 1));
        CheckpointGuard { storage: *self, depth: depth + 1 }
    }

    /// Returns a success [`PrecompileOutput`] with the current gas used and accumulated refund.
    ///
    /// The `gas_refunded` field is populated so the engine's frame handler can propagate it to the
    /// transaction-level refund counter, where the EIP-3529 cap (`gas_used / 5`) is applied.
    pub fn success_output(&self, output: Bytes) -> PrecompileOutput {
        let mut out = PrecompileOutput::new(self.gas_used(), output, self.state_gas_used());
        out.gas_refunded = self.gas_refunded();
        out
    }

    /// Returns a [`PrecompileResult`] constructed from the given error.
    pub fn error_result(&self, error: impl Into<BasePrecompileError>) -> PrecompileResult {
        error.into().into_precompile_result_with_features(
            self.gas_used(),
            self.state_gas_used(),
            self.storage_features(),
        )
    }

    /// Converts a `Result<T>` into a [`PrecompileResult`], reading all gas accounting fields
    /// from the current context.
    ///
    /// On success, `encode_ok` encodes the value and the output carries `gas_used`,
    /// `state_gas_used`, and `gas_refunded` from the context — the same fields that
    /// [`success_output`](Self::success_output) sets. On error, delegates to
    /// [`BasePrecompileError::into_precompile_result_with_features`].
    ///
    /// Use this instead of calling [`IntoPrecompileResult::into_precompile_result`] directly,
    /// so callers do not have to manually thread gas values through.
    pub fn result_output<T>(
        &self,
        result: Result<T>,
        encode_ok: impl FnOnce(T) -> Bytes,
    ) -> PrecompileResult {
        match result {
            Ok(output) => Ok(self.success_output(encode_ok(output))),
            Err(error) => self.error_result(error),
        }
    }
}

/// RAII guard for temporary caller overrides.
#[derive(Debug)]
struct CallerGuard<'a> {
    storage: StorageCtx<'a>,
    previous: Option<Address>,
}

impl Drop for CallerGuard<'_> {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            match self.storage.scope.0.try_borrow_mut() {
                Ok(mut guard) => {
                    guard.0.replace_caller(previous);
                }
                Err(_) => tracing::warn!(
                    "skipping caller restore: RefCell already borrowed (likely during unwind)"
                ),
            }
        }
    }
}

/// RAII guard for atomic state mutation batching.
///
/// On drop, automatically reverts all state changes made since the checkpoint
/// unless [`commit`](CheckpointGuard::commit) is called. A dropped guard's rollback runs
/// before the next storage access or at scope exit, including during unwinding.
#[derive(Debug)]
pub struct CheckpointGuard<'a> {
    storage: StorageCtx<'a>,
    depth: usize,
}

impl CheckpointGuard<'_> {
    /// Commits all state changes since the checkpoint.
    ///
    /// Panics if a newer checkpoint is still open.
    pub fn commit(self) {
        assert_eq!(self.storage.active_depth(), self.depth, "stale or out-of-order checkpoint");
        let mut scope = self.storage.scope.0.borrow_mut();
        StorageCtx::rollback_to(&mut scope, self.depth);
        let (provider, open) = &mut *scope;
        provider.checkpoint_commit();
        *open -= 1;
    }
}

impl Drop for CheckpointGuard<'_> {
    fn drop(&mut self) {
        let (storage, live) = self.storage.scope;
        if self.depth == 0 {
            StorageCtx::rollback_to(&mut storage.borrow_mut(), 0);
        } else {
            // Callbacks can drop guards during a borrow, even while unwinding.
            live.set((live.get() == Some(self.depth)).then_some(self.depth - 1));
        }
    }
}

#[cfg(any(test, feature = "test-utils"))]
use crate::hashmap::HashMapStorageProvider;

#[cfg(any(test, feature = "test-utils"))]
impl StorageCtx<'_> {
    fn with_hashmap<R>(&self, f: impl FnOnce(&mut HashMapStorageProvider) -> R) -> R {
        self.with_storage(|provider| {
            // SAFETY: Test-utils code always uses `HashMapStorageProvider`. The borrow
            // guard stays alive for the full callback, preserving `RefCell` borrow checks.
            f(unsafe {
                &mut *(provider as *mut dyn PrecompileStorageProvider
                    as *mut HashMapStorageProvider)
            })
        })
    }

    /// Executes a closure with account info from the test storage provider.
    pub fn with_test_account_info<T>(
        &self,
        address: Address,
        f: impl FnOnce(Option<&AccountInfo>) -> T,
    ) -> T {
        self.with_hashmap(|storage| f(storage.get_account_info(address)))
    }

    /// Executes a closure with emitted events from the test storage provider.
    pub fn with_events<T>(&self, address: Address, f: impl FnOnce(&[LogData]) -> T) -> T {
        self.with_hashmap(|storage| {
            let events = storage.get_events(address);
            f(events)
        })
    }

    /// Returns account info for the given address (test-utils only).
    pub fn get_account_info(&self, address: Address) -> Option<AccountInfo> {
        self.with_test_account_info(address, |account| account.cloned())
    }

    /// Returns emitted events for the given address (test-utils only).
    pub fn get_events(&self, address: Address) -> Vec<LogData> {
        self.with_events(address, <[LogData]>::to_vec)
    }

    /// Sets the nonce for the given address (test-utils only).
    pub fn set_nonce(&self, address: Address, nonce: u64) {
        self.with_hashmap(|storage| storage.set_nonce(address, nonce))
    }

    /// Overrides the block timestamp (test-utils only).
    pub fn set_timestamp(&self, timestamp: U256) {
        self.with_hashmap(|storage| storage.set_timestamp(timestamp))
    }

    /// Clears all transient storage (test-utils only).
    pub fn clear_transient(&self) {
        self.with_hashmap(HashMapStorageProvider::clear_transient)
    }
    /// Clears emitted events for the given address (test-utils only).
    pub fn clear_events(&self, address: Address) {
        self.with_hashmap(|storage| storage.clear_events(address));
    }
    /// Returns the SLOAD counter (test-utils only).
    pub fn counter_sload(&self) -> u64 {
        self.with_hashmap(|storage| storage.counter_sload())
    }
    /// Returns the SSTORE counter (test-utils only).
    pub fn counter_sstore(&self) -> u64 {
        self.with_hashmap(|storage| storage.counter_sstore())
    }
    /// Resets the SLOAD/SSTORE counters (test-utils only).
    pub fn reset_counters(&self) {
        self.with_hashmap(HashMapStorageProvider::reset_counters)
    }

    /// Returns true if the contract at the given address has non-empty bytecode (test-utils only).
    pub fn has_bytecode(&self, address: Address) -> Result<bool> {
        self.with_account_info(address, |info| Ok(!info.is_empty_code_hash()))
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::U256;
    use alloy_sol_types::SolError;

    use super::*;

    #[test]
    #[should_panic(expected = "already borrowed")]
    fn test_reentrant_with_storage_panics() {
        let mut storage = crate::hashmap::HashMapStorageProvider::new(1);
        StorageCtx::enter(&mut storage, |ctx| ctx.with_storage(|_| ctx.with_storage(|_| ())));
    }

    #[test]
    fn test_with_caller_restores_previous_caller() {
        let mut storage = crate::hashmap::HashMapStorageProvider::new(1);
        let original = Address::repeat_byte(0x11);
        let outer = Address::repeat_byte(0x22);
        let inner = Address::repeat_byte(0x33);
        storage.set_caller(original);

        StorageCtx::enter(&mut storage, |ctx| {
            assert_eq!(ctx.caller(), original);
            let value = ctx.with_caller(outer, || {
                assert_eq!(ctx.caller(), outer);
                ctx.with_caller(inner, || {
                    assert_eq!(ctx.caller(), inner);
                    7
                })
            });

            assert_eq!(value, 7);
            assert_eq!(ctx.caller(), original);
        });
    }

    #[test]
    fn test_checkpoint_commit_and_revert() {
        let mut storage = crate::hashmap::HashMapStorageProvider::new(1);
        let addr = Address::ZERO;
        let key = U256::from(1);

        StorageCtx::enter(&mut storage, |ctx| {
            ctx.sstore(addr, key, U256::from(42)).unwrap();
            let guard = ctx.checkpoint();
            ctx.sstore(addr, key, U256::from(99)).unwrap();
            guard.commit();
            assert_eq!(ctx.sload(addr, key).unwrap(), U256::from(99));

            {
                let _guard = ctx.checkpoint();
                ctx.sstore(addr, key, U256::from(1)).unwrap();
            }
            assert_eq!(ctx.sload(addr, key).unwrap(), U256::from(99));
        });
    }

    #[test]
    #[should_panic(expected = "stale or out-of-order checkpoint")]
    fn checkpoint_commit_rejects_non_lifo_order() {
        let mut storage = crate::hashmap::HashMapStorageProvider::new(1);

        StorageCtx::enter(&mut storage, |ctx| {
            let outer = ctx.checkpoint();
            let _inner = ctx.checkpoint();

            outer.commit();
        });
    }

    #[test]
    fn result_output_success_propagates_gas_refunded() {
        let mut storage = crate::hashmap::HashMapStorageProvider::new(1);
        let addr = Address::ZERO;
        let key = U256::from(1);

        let output = StorageCtx::enter(&mut storage, |ctx| {
            // Write a non-zero value then clear it to generate an EIP-3529 refund.
            ctx.sstore(addr, key, U256::from(42)).unwrap();
            ctx.sstore(addr, key, U256::ZERO).unwrap();

            ctx.result_output::<Bytes>(Ok(Bytes::new()), |b| b)
        })
        .unwrap();

        assert!(output.is_success());
        assert!(output.gas_refunded > 0, "clearing a slot must propagate a non-zero refund");
    }

    #[test]
    fn result_output_error_does_not_expose_refund() {
        let mut storage = crate::hashmap::HashMapStorageProvider::new(1);
        let addr = Address::ZERO;
        let key = U256::from(1);

        let output = StorageCtx::enter(&mut storage, |ctx| {
            ctx.sstore(addr, key, U256::from(1)).unwrap();
            ctx.sstore(addr, key, U256::ZERO).unwrap();

            ctx.result_output::<Bytes>(Err(BasePrecompileError::Revert(Bytes::new())), |b| b)
        })
        .unwrap();

        assert!(output.is_revert());
        assert_eq!(output.gas_refunded, 0, "error path must not propagate gas_refunded");
    }

    #[test]
    fn result_output_gates_abi_decode_error_encoding_at_cobalt() {
        let selector = [0xde, 0xad, 0xbe, 0xef];
        let error =
            || BasePrecompileError::AbiDecodeFailed { selector, error: "decoder error".into() };

        let mut legacy = crate::hashmap::HashMapStorageProvider::new(1);
        let legacy_output = StorageCtx::enter(&mut legacy, |ctx| {
            ctx.result_output::<Bytes>(Err(error()), |output| output)
        })
        .unwrap();
        assert_eq!(
            legacy_output.bytes,
            Bytes::from([selector.as_slice(), b"decoder error"].concat())
        );

        let mut cobalt = crate::hashmap::HashMapStorageProvider::new_with_storage_features(
            1,
            StorageFeatures::Cobalt,
        );
        let cobalt_output = StorageCtx::enter(&mut cobalt, |ctx| {
            ctx.result_output::<Bytes>(Err(error()), |output| output)
        })
        .unwrap();
        assert_eq!(cobalt_output.bytes, Bytes::from(selector.to_vec()));
    }

    #[test]
    fn result_output_success_no_refund() {
        let mut storage = crate::hashmap::HashMapStorageProvider::new(1);

        let output = StorageCtx::enter(&mut storage, |ctx| {
            ctx.result_output::<Bytes>(Ok(Bytes::new()), |b| b)
        })
        .unwrap();

        assert!(output.is_success());
        assert_eq!(output.gas_refunded, 0);
    }

    #[test]
    fn enter_direct_call_rejects_delegated_calls_before_running() {
        let delegated = StorageCtx::enter_direct_call::<HashMapStorageProvider>(
            false,
            100,
            0,
            || panic!("a delegated call must not construct the provider"),
            |_| panic!("a delegated call must not run the precompile body"),
        )
        .unwrap();
        let direct = StorageCtx::enter_direct_call(
            true,
            100,
            0,
            || HashMapStorageProvider::new(1),
            |ctx| Ok(ctx.success_output(Bytes::from_static(b"ran"))),
        )
        .unwrap();

        assert!(delegated.is_revert());
        assert_eq!(delegated.gas_used, 0);
        assert_eq!(delegated.bytes, Bytes::from(DelegateCallNotAllowed {}.abi_encode()));
        assert_eq!(direct.bytes, Bytes::from_static(b"ran"));
    }

    #[test]
    fn enter_direct_call_charges_min_gas_before_running() {
        let min_gas = 400;
        for is_direct_call in [true, false] {
            let short = StorageCtx::enter_direct_call::<HashMapStorageProvider>(
                is_direct_call,
                min_gas - 1,
                min_gas,
                || panic!("a call below the base cost must not construct the provider"),
                |_| panic!("a call below the base cost must not run the precompile body"),
            )
            .unwrap();
            assert!(short.is_halt(), "direct={is_direct_call}");
        }

        let delegated = StorageCtx::enter_direct_call::<HashMapStorageProvider>(
            false,
            min_gas,
            min_gas,
            || panic!("a delegated call must not construct the provider"),
            |_| panic!("a delegated call must not run the precompile body"),
        )
        .unwrap();
        assert!(delegated.is_revert());
        assert_eq!(delegated.gas_used, min_gas);
        assert_eq!(delegated.bytes, Bytes::from(DelegateCallNotAllowed {}.abi_encode()));

        let direct = StorageCtx::enter_direct_call(
            true,
            min_gas,
            min_gas,
            || HashMapStorageProvider::new(1),
            |ctx| Ok(ctx.success_output(Bytes::from_static(b"ran"))),
        )
        .unwrap();
        assert_eq!(direct.bytes, Bytes::from_static(b"ran"));
    }
}
