//! Engine-neutral precompile boundary types.
//!
//! Base-owned equivalents of the execution-engine types that surface at the
//! precompile boundary: the precompile result/output/error/halt types, the
//! `AccountInfo`/`Bytecode` state types read and written by native precompiles,
//! and the checkpoint handle used for atomic state batches.
//!
//! The enshrined precompile logic (b20, policy, nonce, tx-context) is written
//! against these types instead of naming an engine directly, so the same logic
//! serves every execution engine. The per-engine conversions live next to each
//! engine's provider (`revm_compat` for revm) and are exact, field-for-field
//! mirrors of the engine types.

use alloc::{string::String, sync::Arc, vec::Vec};
#[cfg(feature = "std")]
use core::cell::Cell;
use core::{
    result,
    sync::atomic::{AtomicUsize, Ordering},
};

use alloy_primitives::{Address, B256, Bytes, KECCAK256_EMPTY, U256, keccak256};

/// Engine-neutral account information.
///
/// Mirrors the fields the enshrined precompiles read; the closure callbacks in
/// [`crate::StorageCtx`] only observe `balance`, `nonce`, `code_hash`, and
/// [`AccountInfo::is_empty_code_hash`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountInfo {
    /// Account balance.
    pub balance: U256,
    /// Account nonce.
    pub nonce: u64,
    /// Hash of the account bytecode, or [`KECCAK256_EMPTY`] for an account without code.
    pub code_hash: B256,
}

impl Default for AccountInfo {
    fn default() -> Self {
        Self { balance: U256::ZERO, nonce: 0, code_hash: KECCAK256_EMPTY }
    }
}

impl AccountInfo {
    /// Returns true if the code hash is the Keccak256 hash of the empty string.
    pub fn is_empty_code_hash(&self) -> bool {
        self.code_hash == KECCAK256_EMPTY
    }
}

/// Engine-neutral account bytecode.
///
/// Holds exactly what native precompiles read and write: the original code bytes, or the delegate
/// of an EIP-7702 delegation designator. Engines rebuild their own bytecode with the matching
/// `new_legacy` / `new_eip7702` constructor, so the stored code and its hash are identical across
/// engines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Bytecode {
    /// Legacy bytecode, kept as its original bytes. Empty bytes mean the account has no code.
    Legacy(Bytes),
    /// EIP-7702 delegation designator (`0xef0100 ‖ delegate`).
    Eip7702(Address),
}

impl Default for Bytecode {
    fn default() -> Self {
        Self::Legacy(Bytes::new())
    }
}

impl Bytecode {
    /// EIP-7702 designator prefix: magic bytes followed by the version byte.
    const EIP7702_PREFIX: [u8; 3] = [0xef, 0x01, 0x00];
    const DESIGNATOR_LEN: usize = Self::EIP7702_PREFIX.len() + size_of::<Address>();

    fn designator(delegate: &Address) -> [u8; Self::DESIGNATOR_LEN] {
        let mut bytes = [0; Self::DESIGNATOR_LEN];
        let (prefix, address) = bytes.split_at_mut(Self::EIP7702_PREFIX.len());
        prefix.copy_from_slice(&Self::EIP7702_PREFIX);
        address.copy_from_slice(delegate.as_slice());
        bytes
    }

    /// Creates legacy bytecode from its original bytes.
    pub const fn new_legacy(raw: Bytes) -> Self {
        Self::Legacy(raw)
    }

    /// Creates an EIP-7702 delegation designator pointing at `delegate`.
    pub const fn new_eip7702(delegate: Address) -> Self {
        Self::Eip7702(delegate)
    }

    /// Returns the delegate address if this is an EIP-7702 designator.
    pub const fn eip7702_address(&self) -> Option<Address> {
        match self {
            Self::Legacy(_) => None,
            Self::Eip7702(delegate) => Some(*delegate),
        }
    }

    /// Returns the original code bytes as stored in the account.
    pub fn original_bytes(&self) -> Bytes {
        match self {
            Self::Legacy(raw) => raw.clone(),
            Self::Eip7702(delegate) => Bytes::copy_from_slice(&Self::designator(delegate)),
        }
    }

    /// Returns the length of the original code bytes.
    pub fn len(&self) -> usize {
        match self {
            Self::Legacy(raw) => raw.len(),
            Self::Eip7702(_) => Self::DESIGNATOR_LEN,
        }
    }

    /// Returns true if the account has no code.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Computes the code hash: the Keccak256 hash of the original bytes.
    pub fn hash_slow(&self) -> B256 {
        match self {
            Self::Legacy(raw) if raw.is_empty() => KECCAK256_EMPTY,
            Self::Legacy(raw) => keccak256(raw),
            Self::Eip7702(delegate) => keccak256(Self::designator(delegate)),
        }
    }
}

/// Opaque handle valid only at the top of its originating provider's stack.
#[derive(Debug)]
pub struct StorageCheckpoint {
    owner: usize,
    fallback: Option<Arc<()>>,
    id: u64,
}

impl StorageCheckpoint {
    // Zero is reserved for the allocation-backed fallback. Identity never enters engine state.
    fn reserve(counter: &AtomicUsize, count: usize) -> Option<usize> {
        counter.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(count)).ok()
    }

    fn next_owner() -> Option<usize> {
        // Proof targets support pointer-width atomics but not necessarily AtomicU64.
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        #[cfg(not(feature = "std"))]
        {
            Self::reserve(&NEXT, 1)
        }
        #[cfg(feature = "std")]
        {
            // Keep concurrent builder workers off a shared cache line between refills.
            const BATCH: usize = 1024;
            std::thread_local! {
                static IDS: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
            }
            IDS.try_with(|ids| {
                let (mut next, mut end) = ids.get();
                if next == end {
                    next = Self::reserve(&NEXT, BATCH)?;
                    end = next + BATCH;
                }
                ids.set((next + 1, end));
                Some(next)
            })
            .ok()
            .flatten()
        }
    }
}

/// Stack of engine journal checkpoints addressed by [`StorageCheckpoint`] handles.
///
/// Lets engine-backed providers hand out neutral handles while keeping each engine's own
/// checkpoint type internal.
#[derive(Debug)]
pub struct CheckpointStack<C> {
    owner: usize,
    fallback: Option<Arc<()>>,
    next_id: u64,
    // Only nested checkpoints need heap storage for their parents.
    top: Option<(u64, C)>,
    parents: Vec<(u64, C)>,
}

impl<C> Default for CheckpointStack<C> {
    fn default() -> Self {
        Self { owner: 0, fallback: None, next_id: 0, top: None, parents: Vec::new() }
    }
}

impl<C> CheckpointStack<C> {
    /// Records an engine checkpoint and returns its handle.
    pub fn push(&mut self, checkpoint: C) -> StorageCheckpoint {
        let id = self.next_id;
        if id == 0 {
            if let Some(owner) = StorageCheckpoint::next_owner() {
                self.owner = owner;
            } else {
                // Process-wide exhaustion must neither recycle IDs nor fail a valid transaction.
                self.fallback = Some(Arc::new(()));
            }
        }
        self.next_id = id.checked_add(1).expect("checkpoint ID exhausted");
        if let Some(parent) = self.top.replace((id, checkpoint)) {
            self.parents.push(parent);
        }
        StorageCheckpoint { owner: self.owner, fallback: self.fallback.clone(), id }
    }

    /// Panics if the handle is stale, foreign, or out of order.
    fn assert_latest(&self, checkpoint: &StorageCheckpoint) {
        let same_owner = match (&self.fallback, &checkpoint.fallback) {
            (None, None) => self.owner == checkpoint.owner,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        };
        assert!(
            same_owner && self.top.as_ref().is_some_and(|(id, _)| *id == checkpoint.id),
            "stale or out-of-order checkpoint"
        );
    }

    /// Removes exactly one checkpoint, validating the handle before changing the stack.
    pub fn take(&mut self, checkpoint: StorageCheckpoint) -> C {
        self.assert_latest(&checkpoint);
        core::mem::replace(&mut self.top, self.parents.pop()).expect("validated checkpoint").1
    }
}

/// Non-fatal precompile halt reason.
///
/// Neutral enshrined logic only ever halts with [`PrecompileHalt::OutOfGas`];
/// the stock-crypto precompile wrappers keep using the engine's own halt enum
/// directly.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PrecompileHalt {
    /// The precompile ran out of gas.
    OutOfGas,
}

/// Status of a precompile execution.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PrecompileStatus {
    /// Precompile executed successfully.
    Success,
    /// Precompile reverted (non-fatal, returns remaining gas).
    Revert,
    /// Precompile halted with a specific reason.
    Halt(PrecompileHalt),
}

/// Fatal precompile error that halts EVM execution.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PrecompileError {
    /// Unrecoverable error that halts EVM execution.
    Fatal(String),
}

/// Rich precompile execution output with gas accounting and status support.
///
/// Field-for-field mirror of `revm`'s `PrecompileOutput`, including the
/// EIP-8037 state-gas accounting fields, so every engine rebuilds the same
/// frame gas from it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PrecompileOutput {
    /// Status of the precompile execution.
    pub status: PrecompileStatus,
    /// Regular gas used by the precompile.
    pub gas_used: u64,
    /// Gas refunded by the precompile.
    pub gas_refunded: i64,
    /// State gas used by the precompile.
    pub state_gas_used: i64,
    /// State gas drawn from regular gas because the reservoir was empty.
    pub state_gas_spilled: u64,
    /// Reservoir gas for EIP-8037.
    pub reservoir: u64,
    /// Output bytes.
    pub bytes: Bytes,
}

impl PrecompileOutput {
    /// Returns a new successful precompile output.
    ///
    /// `reservoir` is the EIP-8037 state-gas reservoir field; Base's call sites
    /// (`StorageCtx::success_output`, `IntoPrecompileResult::into_precompile_result`)
    /// pass the transaction's cumulative state gas here, matching the field the
    /// engine's frame handler reads. The name mirrors the underlying engine type.
    pub const fn new(gas_used: u64, bytes: Bytes, reservoir: u64) -> Self {
        Self {
            status: PrecompileStatus::Success,
            gas_used,
            gas_refunded: 0,
            state_gas_used: 0,
            state_gas_spilled: 0,
            reservoir,
            bytes,
        }
    }

    /// Returns a new halted precompile output with the given halt reason.
    pub const fn halt(reason: PrecompileHalt, reservoir: u64) -> Self {
        Self {
            status: PrecompileStatus::Halt(reason),
            gas_used: 0,
            gas_refunded: 0,
            state_gas_used: 0,
            state_gas_spilled: 0,
            reservoir,
            bytes: Bytes::new(),
        }
    }

    /// Returns a new reverted precompile output.
    pub const fn revert(gas_used: u64, bytes: Bytes, reservoir: u64) -> Self {
        Self {
            status: PrecompileStatus::Revert,
            gas_used,
            gas_refunded: 0,
            state_gas_used: 0,
            state_gas_spilled: 0,
            reservoir,
            bytes,
        }
    }

    /// Returns `true` if the precompile execution was successful.
    pub const fn is_success(&self) -> bool {
        matches!(self.status, PrecompileStatus::Success)
    }

    /// Returns `true` if the precompile reverted.
    pub const fn is_revert(&self) -> bool {
        matches!(self.status, PrecompileStatus::Revert)
    }

    /// Returns `true` if the precompile halted.
    pub const fn is_halt(&self) -> bool {
        matches!(self.status, PrecompileStatus::Halt(_))
    }
}

/// Result of a native precompile execution.
pub type PrecompileResult = result::Result<PrecompileOutput, PrecompileError>;

#[cfg(test)]
mod tests {
    use alloy_primitives::address;

    use super::*;

    #[test]
    fn eip7702_bytecode_round_trips_through_original_bytes() {
        let delegate = address!("0x00000000000000000000000000000000000000dd");
        let code = Bytecode::new_eip7702(delegate);

        let original = code.original_bytes();
        assert_eq!(original.len(), code.len());
        assert_eq!(&original[..3], &[0xef, 0x01, 0x00]);
        assert_eq!(&original[3..], delegate.as_slice());
        assert_eq!(code.hash_slow(), keccak256(&original));
        assert_eq!(code.eip7702_address(), Some(delegate));
    }

    #[test]
    fn empty_bytecode_hashes_to_empty_code_hash() {
        assert!(Bytecode::default().is_empty());
        assert_eq!(Bytecode::default().hash_slow(), KECCAK256_EMPTY);
        assert_eq!(Bytecode::new_legacy(Bytes::from_static(&[0xef])).len(), 1);
    }

    #[test]
    fn checkpoint_owner_reservations_never_wrap() {
        let counter = AtomicUsize::new(usize::MAX - 2);
        assert_eq!(StorageCheckpoint::reserve(&counter, 2), Some(usize::MAX - 2));
        assert_eq!(StorageCheckpoint::reserve(&counter, 1), None);
        assert_eq!(StorageCheckpoint::reserve(&counter, 1), None);
    }

    #[test]
    #[should_panic(expected = "stale or out-of-order checkpoint")]
    fn checkpoint_stack_rejects_foreign_handle_across_workers() {
        let foreign = std::thread::spawn(|| CheckpointStack::default().push(())).join().unwrap();
        let mut stack = CheckpointStack::default();
        stack.push(());
        stack.take(foreign);
    }

    #[test]
    fn checkpoint_stack_rejects_foreign_handle_after_owner_exhaustion() {
        let exhausted =
            || CheckpointStack { next_id: 1, fallback: Some(Arc::new(())), ..Default::default() };
        let mut stack = exhausted();
        let foreign = exhausted().push(());
        let own = stack.push(());
        assert!(std::panic::catch_unwind(|| stack.assert_latest(&foreign)).is_err());
        stack.take(own);
    }

    #[test]
    fn stale_checkpoint_cannot_target_a_reused_depth() {
        let mut stack = CheckpointStack::default();
        let first = stack.push(1);
        // Public commits and reverts consume the handle. Simulate retaining a stale token.
        let stale = StorageCheckpoint { fallback: first.fallback.clone(), ..first };
        assert_eq!(stack.take(first), 1);
        let second = stack.push(2);
        assert!(std::panic::catch_unwind(|| stack.assert_latest(&stale)).is_err());
        assert_eq!(stack.take(second), 2);
    }

    #[test]
    fn checkpoint_stack_reverts_in_reverse_order() {
        let mut stack = CheckpointStack::default();
        let outer = stack.push("outer");
        let inner = stack.push("inner");
        let leaf = stack.push("leaf");
        assert_eq!(stack.take(leaf), "leaf");
        assert_eq!(stack.take(inner), "inner");
        let sibling = stack.push("sibling");
        assert_eq!(stack.take(sibling), "sibling");
        assert_eq!(stack.take(outer), "outer");
    }

    #[test]
    #[should_panic(expected = "stale or out-of-order checkpoint")]
    fn checkpoint_stack_rejects_foreign_handle() {
        let mut stack = CheckpointStack::default();
        let foreign = CheckpointStack::default().push(());
        stack.push(());
        stack.take(foreign);
    }
}
