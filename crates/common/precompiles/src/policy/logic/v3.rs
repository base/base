//! Version 3 of the `PolicyRegistry` precompile logic, activated at Denim.

use alloc::vec::Vec;

use alloy_primitives::{Address, U256};
use alloy_sol_types::SolEvent;
use base_precompile_storage::{BasePrecompileError, Result};

use crate::{
    IPolicyRegistry, IPolicyRegistry::PolicyType, PackedPolicy, PolicyAccounting,
    PolicyRegistryLogic,
};

/// Third `PolicyRegistry` implementation. Activated at Denim, adding inverted policy IDs.
#[derive(Debug, Default, Clone, Copy)]
pub struct PolicyRegistryV3;

impl PolicyRegistryV3 {
    /// Built-in policy ID that always authorizes every account.
    ///
    /// Encoded as BLOCKLIST (type=0) with counter=0 — an empty blocklist authorizes
    /// everyone. Also the EVM zero default: zero-initialized policy ID fields map here.
    pub const ALWAYS_ALLOW_ID: u64 = 0;

    /// Built-in policy ID that always rejects every account.
    ///
    /// Encoded as ALLOWLIST (type=1) with counter=1 and an empty member set, so no account
    /// is on the allowlist and nobody passes.
    pub const ALWAYS_BLOCK_ID: u64 = (1u64 << Self::POLICY_ID_TYPE_SHIFT) | 1;

    /// Number of built-in policies; the counter lands here after initialization.
    pub const BUILTIN_POLICY_COUNT: u64 = 2;

    /// Mask covering the low 56 bits of a policy ID (the counter space).
    pub const COUNTER_MASK: u64 = (1u64 << 56) - 1;

    /// Bit 63 of a policy ID. When set, authorization evaluates the base policy and negates
    /// the result without creating or storing a second policy record.
    pub const INVERTED_POLICY_BIT: u64 = 1u64 << 63;

    /// Maximum number of accounts per membership batch (`createPolicyWithAccounts`,
    /// `updateAllowlist`, `updateBlocklist`).
    pub const MAX_ACCOUNTS_PER_BATCH: usize = 64;

    /// Minimum number of child policies a composite must reference.
    pub const MIN_CHILD_POLICIES: usize = 2;

    /// Maximum number of child policies a composite may reference. Distinct from
    /// [`Self::MAX_ACCOUNTS_PER_BATCH`], which caps account-membership batches.
    pub const MAX_CHILD_POLICIES: usize = 4;

    const ALLOWLIST_TYPE: u8 = PolicyType::ALLOWLIST as u8;
    const BLOCKLIST_TYPE: u8 = PolicyType::BLOCKLIST as u8;
    const UNION_TYPE: u8 = PolicyType::UNION as u8;
    const INTERSECT_TYPE: u8 = PolicyType::INTERSECT as u8;
    const POLICY_ID_TYPE_SHIFT: usize = 56;

    /// Returns the policy type encoded in the top byte of `policy_id`.
    const fn policy_id_type(policy_id: u64) -> u8 {
        (policy_id >> Self::POLICY_ID_TYPE_SHIFT) as u8
    }

    /// Encodes a policy ID from its type discriminant and counter.
    pub const fn make_id(policy_type: u8, counter: u64) -> u64 {
        (policy_type as u64) << Self::POLICY_ID_TYPE_SHIFT | (counter & Self::COUNTER_MASK)
    }

    /// Returns `policy_id` with its invert flag toggled.
    pub const fn inverted_policy_id(policy_id: u64) -> u64 {
        policy_id ^ Self::INVERTED_POLICY_BIT
    }

    /// Reads a custom (non-built-in) policy word, reverting `PolicyNotFound` if absent.
    fn require_existing_policy<S: PolicyAccounting>(
        &self,
        storage: &S,
        policy_id: u64,
    ) -> Result<PackedPolicy> {
        let packed = PackedPolicy::from_raw(storage.read_policy_word(policy_id)?);
        if !packed.exists() {
            return Err(BasePrecompileError::revert(IPolicyRegistry::PolicyNotFound {}));
        }
        Ok(packed)
    }

    /// Reverts `BatchSizeTooLarge` when a membership batch exceeds the limit.
    fn require_account_batch_size(accounts: &[Address]) -> Result<()> {
        if accounts.len() > Self::MAX_ACCOUNTS_PER_BATCH {
            return Err(BasePrecompileError::revert(IPolicyRegistry::BatchSizeTooLarge {
                maxBatchSize: U256::from(Self::MAX_ACCOUNTS_PER_BATCH),
            }));
        }
        Ok(())
    }

    /// Validates the policy exists and the caller is its current admin.
    /// Returns `(packed, caller)` on success.
    fn require_admin<S: PolicyAccounting>(
        &self,
        storage: &S,
        policy_id: u64,
    ) -> Result<(PackedPolicy, Address)> {
        let packed = self.require_existing_policy(storage, policy_id)?;
        let caller = storage.caller();
        if packed.admin() != caller {
            return Err(BasePrecompileError::revert(IPolicyRegistry::Unauthorized {}));
        }
        Ok((packed, caller))
    }

    /// Returns whether `policy_id`'s top byte encodes a composite gate (UNION or INTERSECT).
    const fn is_composite(policy_id: u64) -> bool {
        let policy_type = Self::policy_id_type(policy_id);
        policy_type == Self::UNION_TYPE || policy_type == Self::INTERSECT_TYPE
    }

    /// Returns whether `policy_id`'s top byte is a supported policy type (simple or composite).
    /// Type bytes above INTERSECT are malformed.
    const fn is_well_formed(policy_id: u64) -> bool {
        Self::policy_id_type(policy_id) <= Self::INTERSECT_TYPE
    }

    /// Returns whether `policy_id` is a built-in sentinel (`ALWAYS_ALLOW` / `ALWAYS_BLOCK`).
    const fn is_builtin(policy_id: u64) -> bool {
        policy_id == Self::ALWAYS_ALLOW_ID || policy_id == Self::ALWAYS_BLOCK_ID
    }

    /// Removes the invert flag so a read can resolve the stored base policy.
    const fn base_policy_id(policy_id: u64) -> u64 {
        policy_id & !Self::INVERTED_POLICY_BIT
    }

    /// Reverts `ChildPoliciesOutsideOfRange` when the child count is outside `[2, 4]`.
    fn require_child_policy_in_range(child_policy_ids: &[u64]) -> Result<()> {
        let count = child_policy_ids.len();
        if !(Self::MIN_CHILD_POLICIES..=Self::MAX_CHILD_POLICIES).contains(&count) {
            return Err(BasePrecompileError::revert(
                IPolicyRegistry::ChildPoliciesOutsideOfRange {},
            ));
        }
        Ok(())
    }

    /// Requires every composite child to be a created, custom, simple policy. Two passes so
    /// `PolicyNotFound` (any non-existent child) takes precedence over `InvalidChildPolicy`
    /// (a built-in sentinel or a composite) across the whole set — the canonical revert order.
    fn validate_composite_child_policies<S: PolicyAccounting>(
        &self,
        storage: &S,
        child_policy_ids: &[u64],
    ) -> Result<()> {
        for &child in child_policy_ids {
            // Reverts PolicyNotFound when the child's base policy does not exist.
            self.require_existing_policy(storage, Self::base_policy_id(child))?;
        }
        for &child in child_policy_ids {
            let base = Self::base_policy_id(child);
            if Self::is_builtin(base) || Self::is_composite(base) {
                return Err(BasePrecompileError::revert(IPolicyRegistry::InvalidChildPolicy {
                    childPolicyId: child,
                }));
            }
        }
        Ok(())
    }

    /// Evaluates one child of a composite. The write path rejects composite children (see
    /// [`Self::validate_composite_child_policies`]); this guard enforces that rule on read even
    /// if storage bypassed validation (e.g. an RPC state override), which bounds evaluation depth.
    fn is_authorized_child<S: PolicyAccounting>(
        &self,
        storage: &S,
        child: u64,
        account: Address,
    ) -> Result<bool> {
        if Self::is_composite(Self::base_policy_id(child)) {
            return Ok(false);
        }
        self.is_authorized(storage, child, account)
    }

    /// Evaluates a UNION (OR) composite over its live child set: authorized if any child
    /// authorizes. An empty set is unauthorized. A composite child counts as unauthorized.
    fn is_authorized_union<S: PolicyAccounting>(
        &self,
        storage: &S,
        policy_id: u64,
        account: Address,
    ) -> Result<bool> {
        for &child in storage.read_children_inline(policy_id)?.as_slice() {
            if self.is_authorized_child(storage, child, account)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Evaluates an INTERSECT (AND) composite over its live child set: authorized only if every
    /// child authorizes. An empty set is authorized. A composite child fails the intersection.
    fn is_authorized_intersect<S: PolicyAccounting>(
        &self,
        storage: &S,
        policy_id: u64,
        account: Address,
    ) -> Result<bool> {
        for &child in storage.read_children_inline(policy_id)?.as_slice() {
            if !self.is_authorized_child(storage, child, account)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Validates policy-creation inputs and returns the raw policy type discriminator.
    ///
    /// Only the simple leaf types are admissible here; `UNION`/`INTERSECT` must go through
    /// [`Self::create_composite_policy`], which is the only path that writes a child set. Inlined
    /// rather than shared with [`super::PolicyRegistryV1`] so that widening the rule for a later
    /// fork cannot reach back and change what that frozen version accepts.
    fn validate_create_policy_inputs(admin: Address, policy_type: PolicyType) -> Result<u8> {
        if admin == Address::ZERO {
            return Err(BasePrecompileError::revert(IPolicyRegistry::ZeroAddress {}));
        }
        if !matches!(policy_type, PolicyType::BLOCKLIST | PolicyType::ALLOWLIST) {
            return Err(BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {}));
        }
        Ok(policy_type.as_discriminant())
    }

    /// First-touch setup for the registry: writes the bytecode marker and the two built-in
    /// policies, then leaves the counter at [`Self::BUILTIN_POLICY_COUNT`].
    ///
    /// Gated on the counter, so subsequent calls cost a single read and bail. The bytecode
    /// marker must precede any storage write because the EVM path can prune writes made
    /// under an empty native-precompile account. Kept inherent to V3 (off the trait) so it
    /// stays frozen with this version — it is an internal bootstrap primitive, not an ABI op.
    ///
    /// Both built-ins have a renounced (zero) admin:
    /// - [`Self::ALWAYS_ALLOW_ID`] (counter=0, BLOCKLIST): no members blocked — everyone authorized.
    /// - [`Self::ALWAYS_BLOCK_ID`] (counter=1, ALLOWLIST): no members allowed — nobody authorized.
    pub(crate) fn ensure_initialized_and_get_counter<S: PolicyAccounting>(
        &self,
        storage: &mut S,
    ) -> Result<u64> {
        let counter = storage.read_next_counter()?;
        if counter >= Self::BUILTIN_POLICY_COUNT {
            return Ok(counter);
        }
        // Assert that the ID constants match the enum discriminants and counter slots,
        // catching any future drift from enum reordering or constant changes.
        debug_assert_eq!(
            Self::make_id(PolicyType::BLOCKLIST.as_discriminant(), 0),
            Self::ALWAYS_ALLOW_ID
        );
        debug_assert_eq!(
            Self::make_id(PolicyType::ALLOWLIST.as_discriminant(), 1),
            Self::ALWAYS_BLOCK_ID
        );
        storage.mark_initialized()?;
        let builtin = PackedPolicy::new(Address::ZERO).into_u256();
        storage.write_policy_word(Self::ALWAYS_ALLOW_ID, builtin)?;
        storage.write_policy_word(Self::ALWAYS_BLOCK_ID, builtin)?;
        storage.write_next_counter(Self::BUILTIN_POLICY_COUNT)?;
        Ok(Self::BUILTIN_POLICY_COUNT)
    }

    /// Shared creation core after inputs have been validated.
    fn create_policy_inner<S: PolicyAccounting>(
        &self,
        storage: &mut S,
        admin: Address,
        policy_type: PolicyType,
        policy_type_u8: u8,
    ) -> Result<u64> {
        let counter = self.ensure_initialized_and_get_counter(storage)?;
        let is_counter_overflowed = counter >= Self::COUNTER_MASK;
        if is_counter_overflowed {
            return Err(BasePrecompileError::under_overflow());
        }
        storage.write_next_counter(counter + 1)?;
        let policy_id = Self::make_id(policy_type_u8, counter);
        storage.write_policy_word(policy_id, PackedPolicy::new(admin).into_u256())?;

        let caller = storage.caller();
        storage.emit_event(
            IPolicyRegistry::PolicyCreated {
                policyId: policy_id,
                creator: caller,
                policyType: policy_type,
            }
            .encode_log_data(),
        )?;
        storage.emit_event(
            IPolicyRegistry::PolicyAdminUpdated {
                policyId: policy_id,
                previousAdmin: Address::ZERO,
                newAdmin: admin,
            }
            .encode_log_data(),
        )?;

        Ok(policy_id)
    }

    /// Adds/removes `accounts` for `policy_id`, enforcing type, admin, and batch-size guards.
    /// Returns the caller on success.
    fn update_membership<S: PolicyAccounting>(
        &self,
        storage: &mut S,
        policy_id: u64,
        expected_type: u8,
        add: bool,
        accounts: &[Address],
    ) -> Result<Address> {
        // Check order matches Solidity canonical: existence → type → admin → batch size.
        let packed = self.require_existing_policy(storage, policy_id)?;
        if Self::policy_id_type(policy_id) != expected_type {
            return Err(BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {}));
        }
        let caller = storage.caller();
        if packed.admin() != caller {
            return Err(BasePrecompileError::revert(IPolicyRegistry::Unauthorized {}));
        }
        Self::require_account_batch_size(accounts)?;
        for account in accounts {
            if add {
                storage.set_member(policy_id, *account)?;
            } else {
                storage.delete_member(policy_id, *account)?;
            }
        }
        Ok(caller)
    }
}

impl<S: PolicyAccounting> PolicyRegistryLogic<S> for PolicyRegistryV3 {
    fn create_policy(
        &self,
        storage: &mut S,
        admin: Address,
        policy_type: PolicyType,
    ) -> Result<u64> {
        let policy_type_u8 = Self::validate_create_policy_inputs(admin, policy_type)?;
        self.create_policy_inner(storage, admin, policy_type, policy_type_u8)
    }

    fn create_policy_with_accounts(
        &self,
        storage: &mut S,
        admin: Address,
        policy_type: PolicyType,
        accounts: Vec<Address>,
    ) -> Result<u64> {
        let policy_type_u8 = Self::validate_create_policy_inputs(admin, policy_type)?;
        Self::require_account_batch_size(&accounts)?;
        let policy_id = self.create_policy_inner(storage, admin, policy_type, policy_type_u8)?;
        let caller = storage.caller();
        for account in &accounts {
            storage.set_member(policy_id, *account)?;
        }
        match policy_type {
            PolicyType::ALLOWLIST => storage.emit_event(
                IPolicyRegistry::AllowlistUpdated {
                    policyId: policy_id,
                    updater: caller,
                    allowed: true,
                    accounts,
                }
                .encode_log_data(),
            )?,
            PolicyType::BLOCKLIST => storage.emit_event(
                IPolicyRegistry::BlocklistUpdated {
                    policyId: policy_id,
                    updater: caller,
                    blocked: true,
                    accounts,
                }
                .encode_log_data(),
            )?,
            _ => return Err(BasePrecompileError::enum_conversion_error()),
        }
        Ok(policy_id)
    }

    fn create_composite_policy(
        &self,
        storage: &mut S,
        admin: Address,
        policy_type: PolicyType,
        child_policy_ids: Vec<u64>,
    ) -> Result<u64> {
        if admin == Address::ZERO {
            return Err(BasePrecompileError::revert(IPolicyRegistry::ZeroAddress {}));
        }
        if !matches!(policy_type, PolicyType::UNION | PolicyType::INTERSECT) {
            return Err(BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {}));
        }
        Self::require_child_policy_in_range(&child_policy_ids)?;
        self.validate_composite_child_policies(storage, &child_policy_ids)?;

        // Reuse the simple create core for counter/ID/PolicyCreated+PolicyAdminUpdated events.
        let policy_id =
            self.create_policy_inner(storage, admin, policy_type, policy_type.as_discriminant())?;
        storage.write_children(policy_id, &child_policy_ids)?;
        storage.emit_event(
            IPolicyRegistry::CompositePolicyUpdated {
                policyId: policy_id,
                updater: storage.caller(),
                childPolicyIds: child_policy_ids,
            }
            .encode_log_data(),
        )?;
        Ok(policy_id)
    }

    fn update_composite(
        &self,
        storage: &mut S,
        policy_id: u64,
        child_policy_ids: Vec<u64>,
    ) -> Result<()> {
        let packed = self.require_existing_policy(storage, policy_id)?;
        if !Self::is_composite(policy_id) {
            return Err(BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {}));
        }
        if packed.admin() != storage.caller() {
            return Err(BasePrecompileError::revert(IPolicyRegistry::Unauthorized {}));
        }
        Self::require_child_policy_in_range(&child_policy_ids)?;
        self.validate_composite_child_policies(storage, &child_policy_ids)?;

        storage.write_children(policy_id, &child_policy_ids)?;
        storage.emit_event(
            IPolicyRegistry::CompositePolicyUpdated {
                policyId: policy_id,
                updater: storage.caller(),
                childPolicyIds: child_policy_ids,
            }
            .encode_log_data(),
        )?;
        Ok(())
    }

    fn stage_update_admin(
        &self,
        storage: &mut S,
        policy_id: u64,
        new_admin: Address,
    ) -> Result<()> {
        let (_, caller) = self.require_admin(storage, policy_id)?;
        if new_admin == Address::ZERO {
            storage.delete_pending_admin(policy_id)?;
        } else {
            storage.write_pending_admin(policy_id, new_admin)?;
        }
        storage.emit_event(
            IPolicyRegistry::PolicyAdminStaged {
                policyId: policy_id,
                currentAdmin: caller,
                pendingAdmin: new_admin,
            }
            .encode_log_data(),
        )?;
        Ok(())
    }

    fn finalize_update_admin(&self, storage: &mut S, policy_id: u64) -> Result<()> {
        let packed = self.require_existing_policy(storage, policy_id)?;
        let pending = storage.read_pending_admin(policy_id)?;
        if pending == Address::ZERO {
            return Err(BasePrecompileError::revert(IPolicyRegistry::NoPendingAdmin {}));
        }
        let caller = storage.caller();
        if pending != caller {
            return Err(BasePrecompileError::revert(IPolicyRegistry::Unauthorized {}));
        }
        let previous_admin = packed.admin();
        storage.write_policy_word(policy_id, packed.with_admin(caller).into_u256())?;
        storage.delete_pending_admin(policy_id)?;
        storage.emit_event(
            IPolicyRegistry::PolicyAdminUpdated {
                policyId: policy_id,
                previousAdmin: previous_admin,
                newAdmin: caller,
            }
            .encode_log_data(),
        )?;
        Ok(())
    }

    fn renounce_admin(&self, storage: &mut S, policy_id: u64) -> Result<()> {
        let (packed, caller) = self.require_admin(storage, policy_id)?;
        storage.write_policy_word(policy_id, packed.with_admin(Address::ZERO).into_u256())?;
        storage.delete_pending_admin(policy_id)?;
        storage.emit_event(
            IPolicyRegistry::PolicyAdminUpdated {
                policyId: policy_id,
                previousAdmin: caller,
                newAdmin: Address::ZERO,
            }
            .encode_log_data(),
        )?;
        Ok(())
    }

    fn update_allowlist(
        &self,
        storage: &mut S,
        policy_id: u64,
        allowed: bool,
        accounts: Vec<Address>,
    ) -> Result<()> {
        let caller =
            self.update_membership(storage, policy_id, Self::ALLOWLIST_TYPE, allowed, &accounts)?;
        storage.emit_event(
            IPolicyRegistry::AllowlistUpdated {
                policyId: policy_id,
                updater: caller,
                allowed,
                accounts,
            }
            .encode_log_data(),
        )
    }

    fn update_blocklist(
        &self,
        storage: &mut S,
        policy_id: u64,
        blocked: bool,
        accounts: Vec<Address>,
    ) -> Result<()> {
        let caller =
            self.update_membership(storage, policy_id, Self::BLOCKLIST_TYPE, blocked, &accounts)?;
        storage.emit_event(
            IPolicyRegistry::BlocklistUpdated {
                policyId: policy_id,
                updater: caller,
                blocked,
                accounts,
            }
            .encode_log_data(),
        )
    }

    fn is_authorized(&self, storage: &S, policy_id: u64, account: Address) -> Result<bool> {
        // Built-in short-circuits precede any storage read: ALWAYS_ALLOW_ID = 0 is the EVM
        // default for any uninitialized policy field, so this must work before init has run.
        // Inverted built-ins have a different ID and therefore fall through to the invert branch.
        if policy_id == Self::ALWAYS_ALLOW_ID {
            return Ok(true);
        }
        if policy_id == Self::ALWAYS_BLOCK_ID {
            return Ok(false);
        }
        let is_policy_inverted = policy_id & Self::INVERTED_POLICY_BIT != 0;
        if is_policy_inverted {
            let base = Self::base_policy_id(policy_id);
            if !self.policy_exists(storage, base)? {
                return Ok(false);
            }
            return self.is_authorized(storage, base, account).map(|authorized| !authorized);
        }
        // Malformed IDs (type byte > INTERSECT) are treated as unauthorized rather than reverting.
        if !Self::is_well_formed(policy_id) {
            return Ok(false);
        }
        match Self::policy_id_type(policy_id) {
            Self::UNION_TYPE => self.is_authorized_union(storage, policy_id, account),
            Self::INTERSECT_TYPE => self.is_authorized_intersect(storage, policy_id, account),
            Self::ALLOWLIST_TYPE => storage.read_member(policy_id, account),
            Self::BLOCKLIST_TYPE => Ok(!storage.read_member(policy_id, account)?),
            _ => unreachable!("is_well_formed rejects type bytes > INTERSECT"),
        }
    }

    fn policy_exists(&self, storage: &S, policy_id: u64) -> Result<bool> {
        let policy_id = Self::base_policy_id(policy_id);
        if policy_id == Self::ALWAYS_ALLOW_ID || policy_id == Self::ALWAYS_BLOCK_ID {
            return Ok(true);
        }
        // Malformed IDs (type byte > INTERSECT) are not well-formed, so they do not exist.
        if !Self::is_well_formed(policy_id) {
            return Ok(false);
        }
        Ok(PackedPolicy::from_raw(storage.read_policy_word(policy_id)?).exists())
    }

    fn get_policy_admin(&self, storage: &S, policy_id: u64) -> Result<Address> {
        let policy_id = Self::base_policy_id(policy_id);
        if !Self::is_well_formed(policy_id) {
            return Ok(Address::ZERO);
        }
        let packed = PackedPolicy::from_raw(storage.read_policy_word(policy_id)?);
        if !packed.exists() {
            return Ok(Address::ZERO);
        }
        Ok(packed.admin())
    }

    fn pending_policy_admin(&self, storage: &S, policy_id: u64) -> Result<Address> {
        let policy_id = Self::base_policy_id(policy_id);
        if !Self::is_well_formed(policy_id) {
            return Ok(Address::ZERO);
        }
        if policy_id == Self::ALWAYS_ALLOW_ID || policy_id == Self::ALWAYS_BLOCK_ID {
            return Ok(Address::ZERO);
        }
        storage.read_pending_admin(policy_id)
    }

    fn composite_policy_child_ids(&self, storage: &S, policy_id: u64) -> Result<Vec<u64>> {
        let policy_id = Self::base_policy_id(policy_id);
        if !Self::is_well_formed(policy_id) {
            return Ok(Vec::new());
        }
        if !Self::is_composite(policy_id) {
            return Ok(Vec::new());
        }
        storage.read_children(policy_id)
    }

    fn compute_inverted_policy_id(&self, policy_id: u64) -> Result<u64> {
        Ok(Self::inverted_policy_id(policy_id))
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use base_precompile_storage::BasePrecompileError;

    use super::super::tests::{
        ADMIN, ALICE, BOB, NEW_ADMIN, create_allowlist, create_intersect, create_union,
        initialized, is_authorized, planted_composite,
    };
    use crate::{
        IPolicyRegistry, IPolicyRegistry::PolicyType, PolicyAccounting, PolicyRegistryLogic,
        PolicyRegistryV3 as Registry, PolicyVersion,
    };

    const LOGIC: Registry = Registry;

    // --- inverted policy IDs (V3 / Denim) ---

    #[test]
    fn inverted_policy_id_toggles_bit_and_round_trips() {
        let policy_id = Registry::make_id(PolicyType::ALLOWLIST as u8, 42);
        let inverted = Registry::inverted_policy_id(policy_id);
        assert_eq!(inverted, policy_id ^ Registry::INVERTED_POLICY_BIT);
        assert_eq!(Registry::inverted_policy_id(inverted), policy_id);
    }

    #[test]
    fn inverted_unknown_policy_fails_closed() {
        let rt = initialized(PolicyVersion::V3);
        let unknown_blocklist = Registry::make_id(PolicyType::BLOCKLIST as u8, 999);
        assert!(is_authorized(PolicyVersion::V3, &rt, unknown_blocklist, ALICE));
        assert!(!is_authorized(
            PolicyVersion::V3,
            &rt,
            unknown_blocklist | Registry::INVERTED_POLICY_BIT,
            ALICE,
        ));
    }

    #[test]
    fn inverted_policies_negate_simple_composite_and_builtin_authorization() {
        let mut rt = initialized(PolicyVersion::V3);
        let allowlist = create_allowlist(PolicyVersion::V3, &mut rt);
        LOGIC.update_allowlist(&mut rt, allowlist, true, vec![ALICE]).unwrap();
        let inverted_allowlist = allowlist | Registry::INVERTED_POLICY_BIT;
        assert!(!is_authorized(PolicyVersion::V3, &rt, inverted_allowlist, ALICE));
        assert!(is_authorized(PolicyVersion::V3, &rt, inverted_allowlist, BOB));

        let other = create_allowlist(PolicyVersion::V3, &mut rt);
        let composite = create_union(PolicyVersion::V3, &mut rt, vec![allowlist, other]);
        assert!(is_authorized(PolicyVersion::V3, &rt, composite, ALICE));
        assert!(!is_authorized(
            PolicyVersion::V3,
            &rt,
            composite | Registry::INVERTED_POLICY_BIT,
            ALICE,
        ));
        assert!(!is_authorized(PolicyVersion::V3, &rt, composite, BOB));
        assert!(is_authorized(
            PolicyVersion::V3,
            &rt,
            composite | Registry::INVERTED_POLICY_BIT,
            BOB,
        ));

        assert!(!is_authorized(PolicyVersion::V3, &rt, Registry::INVERTED_POLICY_BIT, ALICE));
        assert!(is_authorized(
            PolicyVersion::V3,
            &rt,
            Registry::ALWAYS_BLOCK_ID | Registry::INVERTED_POLICY_BIT,
            ALICE,
        ));
    }

    #[test]
    fn inverted_simple_children_are_valid_and_remain_verbatim() {
        let mut rt = initialized(PolicyVersion::V3);
        let allowlist = create_allowlist(PolicyVersion::V3, &mut rt);
        let exclusion = create_allowlist(PolicyVersion::V3, &mut rt);
        let inverted_exclusion = exclusion | Registry::INVERTED_POLICY_BIT;
        LOGIC.update_allowlist(&mut rt, allowlist, true, vec![ALICE]).unwrap();
        let composite =
            create_intersect(PolicyVersion::V3, &mut rt, vec![allowlist, inverted_exclusion]);

        assert_eq!(
            LOGIC.composite_policy_child_ids(&rt, composite).unwrap(),
            vec![allowlist, inverted_exclusion],
        );
        assert_eq!(
            LOGIC
                .composite_policy_child_ids(&rt, composite | Registry::INVERTED_POLICY_BIT,)
                .unwrap(),
            vec![allowlist, inverted_exclusion],
        );
        assert!(is_authorized(PolicyVersion::V3, &rt, composite, ALICE));

        LOGIC.update_allowlist(&mut rt, exclusion, true, vec![ALICE]).unwrap();
        assert!(!is_authorized(PolicyVersion::V3, &rt, composite, ALICE));
    }

    #[test]
    fn update_composite_accepts_an_inverted_simple_child() {
        let mut rt = initialized(PolicyVersion::V3);
        let first = create_allowlist(PolicyVersion::V3, &mut rt);
        let second = create_allowlist(PolicyVersion::V3, &mut rt);
        let replacement = create_allowlist(PolicyVersion::V3, &mut rt);
        let composite = create_union(PolicyVersion::V3, &mut rt, vec![first, second]);
        let inverted_replacement = replacement | Registry::INVERTED_POLICY_BIT;

        LOGIC.update_composite(&mut rt, composite, vec![first, inverted_replacement]).unwrap();
        assert_eq!(
            LOGIC.composite_policy_child_ids(&rt, composite).unwrap(),
            vec![first, inverted_replacement],
        );
    }

    #[test]
    fn inverted_composite_child_is_rejected_with_original_id() {
        let mut rt = initialized(PolicyVersion::V3);
        let first = create_allowlist(PolicyVersion::V3, &mut rt);
        let second = create_allowlist(PolicyVersion::V3, &mut rt);
        let composite = create_union(PolicyVersion::V3, &mut rt, vec![first, second]);
        let inverted_composite = composite | Registry::INVERTED_POLICY_BIT;
        let third = create_allowlist(PolicyVersion::V3, &mut rt);

        let err = LOGIC
            .create_composite_policy(
                &mut rt,
                ADMIN,
                PolicyType::INTERSECT,
                vec![third, inverted_composite],
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IPolicyRegistry::InvalidChildPolicy {
                childPolicyId: inverted_composite,
            })
        );
    }

    #[test]
    fn inverted_getters_resolve_the_base_policy() {
        let mut rt = initialized(PolicyVersion::V3);
        let policy_id = create_allowlist(PolicyVersion::V3, &mut rt);
        let inverted = policy_id | Registry::INVERTED_POLICY_BIT;
        LOGIC.stage_update_admin(&mut rt, policy_id, NEW_ADMIN).unwrap();

        assert_eq!(
            LOGIC.policy_exists(&rt, inverted).unwrap(),
            LOGIC.policy_exists(&rt, policy_id).unwrap()
        );
        assert_eq!(LOGIC.get_policy_admin(&rt, inverted).unwrap(), ADMIN);
        assert_eq!(LOGIC.pending_policy_admin(&rt, inverted).unwrap(), NEW_ADMIN);
    }

    #[test]
    fn planted_inverted_composite_child_is_unauthorized() {
        let mut rt = initialized(PolicyVersion::V3);
        let union = planted_composite(PolicyVersion::V3, &mut rt, PolicyType::UNION, &[]);
        rt.write_children(union, &[Registry::inverted_policy_id(union)]).unwrap();
        let intersect = planted_composite(PolicyVersion::V3, &mut rt, PolicyType::INTERSECT, &[]);
        rt.write_children(intersect, &[Registry::inverted_policy_id(intersect)]).unwrap();
        assert!(!is_authorized(PolicyVersion::V3, &rt, union, ALICE));
        assert!(!is_authorized(PolicyVersion::V3, &rt, intersect, ALICE));

        // ALICE fails `valid_union`, so negating it would authorize her; the guard denies it.
        let a = create_allowlist(PolicyVersion::V3, &mut rt);
        let b = create_allowlist(PolicyVersion::V3, &mut rt);
        let valid_union = create_union(PolicyVersion::V3, &mut rt, vec![a, b]);
        assert!(!is_authorized(PolicyVersion::V3, &rt, valid_union, ALICE));
        let outer = planted_composite(
            PolicyVersion::V3,
            &mut rt,
            PolicyType::UNION,
            &[Registry::inverted_policy_id(valid_union)],
        );
        assert!(!is_authorized(PolicyVersion::V3, &rt, outer, ALICE));
    }

    #[test]
    fn inverted_planted_self_referential_composite_terminates() {
        let mut rt = initialized(PolicyVersion::V3);
        let id = planted_composite(PolicyVersion::V3, &mut rt, PolicyType::UNION, &[]);
        rt.write_children(id, &[id]).unwrap();
        // Top-level inversion is unchanged: the inner union is unauthorized, so its inverse authorizes.
        assert!(is_authorized(PolicyVersion::V3, &rt, Registry::inverted_policy_id(id), ALICE));
    }

    #[test]
    fn planted_inverted_builtin_child_evaluates_unchanged() {
        let mut rt = initialized(PolicyVersion::V3);
        let inverted_block = Registry::inverted_policy_id(Registry::ALWAYS_BLOCK_ID);
        let union =
            planted_composite(PolicyVersion::V3, &mut rt, PolicyType::UNION, &[inverted_block]);
        assert!(is_authorized(PolicyVersion::V3, &rt, union, ALICE));
    }
}
