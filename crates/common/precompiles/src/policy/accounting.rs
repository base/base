//! `PolicyAccounting` — storage port for the `PolicyRegistry` precompile.

use alloc::vec::Vec;

use alloy_primitives::{Address, LogData, U256};
use base_precompile_storage::Result;

/// Composite child-policy IDs, stored inline for the common `<= 4` case and on the heap if a
/// policy ever has more than 4 children.
#[derive(Debug, Clone, Default)]
pub struct ChildPolicyIds {
    inline: [u64; 4],
    inline_len: usize,
    /// Holds every ID when non-empty, in which case `inline` is unused.
    heap: Vec<u64>,
}

impl ChildPolicyIds {
    /// Copies `ids`, allocating only when there are more than 4.
    #[inline]
    pub fn from_slice(ids: &[u64]) -> Self {
        let mut inline = [0; 4];
        if ids.len() > inline.len() {
            return Self::from_vec(ids.to_vec());
        }
        inline[..ids.len()].copy_from_slice(ids);
        Self { inline, inline_len: ids.len(), heap: Vec::new() }
    }

    /// Wraps already allocated `ids`.
    pub const fn from_vec(ids: Vec<u64>) -> Self {
        Self { inline: [0; 4], inline_len: 0, heap: ids }
    }

    /// Returns the child policy IDs as a slice.
    #[inline]
    pub fn as_slice(&self) -> &[u64] {
        if self.heap.is_empty() { &self.inline[..self.inline_len] } else { &self.heap }
    }
}

/// Raw storage port the policy-registry logic operates on.
pub trait PolicyAccounting {
    /// Returns the current call's caller address.
    fn caller(&self) -> Address;

    /// Reads the raw packed policy word for `policy_id` (`U256::ZERO` if never written).
    fn read_policy_word(&self, policy_id: u64) -> Result<U256>;

    /// Writes the raw packed policy word for `policy_id`.
    fn write_policy_word(&mut self, policy_id: u64, word: U256) -> Result<()>;

    /// Returns whether `account` is a recorded member of `policy_id`'s set.
    fn read_member(&self, policy_id: u64, account: Address) -> Result<bool>;

    /// Records `account` as a member of `policy_id`'s set.
    fn set_member(&mut self, policy_id: u64, account: Address) -> Result<()>;

    /// Removes `account` from `policy_id`'s set (zeroes the slot).
    fn delete_member(&mut self, policy_id: u64, account: Address) -> Result<()>;

    /// Reads the staged pending admin for `policy_id` (`Address::ZERO` if none).
    fn read_pending_admin(&self, policy_id: u64) -> Result<Address>;

    /// Stages `admin` as the pending admin for `policy_id`.
    fn write_pending_admin(&mut self, policy_id: u64, admin: Address) -> Result<()>;

    /// Clears the staged pending admin for `policy_id` (zeroes the slot).
    fn delete_pending_admin(&mut self, policy_id: u64) -> Result<()>;

    /// Reads the global monotonic policy-ID counter.
    fn read_next_counter(&self) -> Result<u64>;

    /// Writes the global monotonic policy-ID counter.
    fn write_next_counter(&mut self, counter: u64) -> Result<()>;

    /// Emits `log` as an EVM event from the registry address.
    fn emit_event(&mut self, log: LogData) -> Result<()>;

    /// Writes the registry's bytecode marker so subsequent storage writes are not pruned.
    fn mark_initialized(&mut self) -> Result<()>;

    /// Reads the composite child-policy IDs stored for `policy_id` (empty if none).
    fn read_children(&self, policy_id: u64) -> Result<Vec<u64>>;

    /// Reads composite child-policy IDs without heap allocation for the common `<= 4` case,
    /// falling back to a heap `Vec` if a policy ever has more than 4 children.
    fn read_children_inline(&self, policy_id: u64) -> Result<ChildPolicyIds> {
        Ok(ChildPolicyIds::from_vec(self.read_children(policy_id)?))
    }

    /// Replaces the composite child-policy set for `policy_id` in full.
    fn write_children(&mut self, policy_id: u64, child_policy_ids: &[u64]) -> Result<()>;
}
