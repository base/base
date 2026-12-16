//! Version 1 of the `PolicyRegistry` precompile logic, activated at Beryl.

use alloc::vec::Vec;

use alloy_primitives::{Address, U256};
use alloy_sol_types::SolEvent;
use base_precompile_storage::{BasePrecompileError, Result};

use crate::{
    IPolicyRegistry, IPolicyRegistry::PolicyType, PackedPolicy, PolicyAccounting,
    PolicyRegistryLogic,
};

/// First `PolicyRegistry` implementation. Frozen as of its activation at Beryl.
#[derive(Debug, Default, Clone, Copy)]
pub struct PolicyRegistryV1;

impl PolicyRegistryV1 {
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

    /// Maximum number of accounts per membership batch (`createPolicyWithAccounts`,
    /// `updateAllowlist`, `updateBlocklist`).
    pub const MAX_ACCOUNTS_PER_BATCH: usize = 64;

    const ALLOWLIST_TYPE: u8 = PolicyType::ALLOWLIST as u8;
    const BLOCKLIST_TYPE: u8 = PolicyType::BLOCKLIST as u8;
    const POLICY_ID_TYPE_SHIFT: usize = 56;

    /// Returns the policy type encoded in the top byte of `policy_id`.
    const fn policy_id_type(policy_id: u64) -> u8 {
        (policy_id >> Self::POLICY_ID_TYPE_SHIFT) as u8
    }

    /// Encodes a policy ID from its type discriminant and counter.
    pub const fn make_id(policy_type: u8, counter: u64) -> u64 {
        (policy_type as u64) << Self::POLICY_ID_TYPE_SHIFT | (counter & Self::COUNTER_MASK)
    }

    /// Reads a custom (non-built-in) policy word, reverting `PolicyNotFound` if absent.
    fn require_custom<S: PolicyAccounting>(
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
        let packed = self.require_custom(storage, policy_id)?;
        let caller = storage.caller();
        if packed.admin() != caller {
            return Err(BasePrecompileError::revert(IPolicyRegistry::Unauthorized {}));
        }
        Ok((packed, caller))
    }

    /// Validates policy-creation inputs and returns the raw policy type discriminator.
    ///
    /// Only the simple leaf types are admissible here. Composite gates are created via
    /// `createCompositePolicy`, a selector this version's wire surface does not even declare.
    /// Inlined rather than shared with [`super::PolicyRegistryV2`] so that widening the rule for a
    /// later fork cannot reach back and change what this frozen version accepts.
    fn validate_create_policy_inputs(admin: Address, policy_type: PolicyType) -> Result<u8> {
        if !matches!(policy_type, PolicyType::BLOCKLIST | PolicyType::ALLOWLIST) {
            return Err(BasePrecompileError::enum_conversion_error());
        }
        if admin == Address::ZERO {
            return Err(BasePrecompileError::revert(IPolicyRegistry::ZeroAddress {}));
        }
        Ok(policy_type.as_discriminant())
    }

    /// First-touch setup for the registry: writes the bytecode marker and the two built-in
    /// policies, then leaves the counter at [`Self::BUILTIN_POLICY_COUNT`].
    ///
    /// Gated on the counter, so subsequent calls cost a single read and bail. The bytecode
    /// marker must precede any storage write because the EVM path can prune writes made
    /// under an empty native-precompile account. Kept inherent to V1 (off the trait) so it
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
        let packed = self.require_custom(storage, policy_id)?;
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

impl<S: PolicyAccounting> PolicyRegistryLogic<S> for PolicyRegistryV1 {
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
        let packed = self.require_custom(storage, policy_id)?;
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
        // Malformed IDs (type byte > 1) are treated as unauthorized rather than reverting.
        if Self::policy_id_type(policy_id) > PolicyType::ALLOWLIST as u8 {
            return Ok(false);
        }
        // Fast-paths for built-in IDs: ALWAYS_ALLOW_ID = 0 is the EVM default for any
        // uninitialized policy field, so this must work before initialization has run.
        if policy_id == Self::ALWAYS_ALLOW_ID {
            return Ok(true);
        }
        if policy_id == Self::ALWAYS_BLOCK_ID {
            return Ok(false);
        }
        // Read membership directly without requiring the policy slot to be written first.
        // An unwritten slot returns false, which naturally gives:
        //   ALLOWLIST  => false  (no members => not authorized)
        //   BLOCKLIST  => !false (no members blocked => authorized)
        let member = storage.read_member(policy_id, account)?;
        match Self::policy_id_type(policy_id) {
            Self::ALLOWLIST_TYPE => Ok(member),
            Self::BLOCKLIST_TYPE => Ok(!member),
            _ => unreachable!("type byte > 1 was rejected by the malformed-ID guard above"),
        }
    }

    fn policy_exists(&self, storage: &S, policy_id: u64) -> Result<bool> {
        // Malformed IDs (type byte > 1) are not well-formed, so they do not exist.
        if Self::policy_id_type(policy_id) > PolicyType::ALLOWLIST as u8 {
            return Ok(false);
        }
        if policy_id == Self::ALWAYS_ALLOW_ID || policy_id == Self::ALWAYS_BLOCK_ID {
            return Ok(true);
        }
        let packed = PackedPolicy::from_raw(storage.read_policy_word(policy_id)?);
        Ok(packed.exists())
    }

    fn get_policy_admin(&self, storage: &S, policy_id: u64) -> Result<Address> {
        if Self::policy_id_type(policy_id) > PolicyType::ALLOWLIST as u8 {
            return Ok(Address::ZERO);
        }
        let packed = PackedPolicy::from_raw(storage.read_policy_word(policy_id)?);
        if !packed.exists() {
            return Ok(Address::ZERO);
        }
        Ok(packed.admin())
    }

    fn pending_policy_admin(&self, storage: &S, policy_id: u64) -> Result<Address> {
        if Self::policy_id_type(policy_id) > PolicyType::ALLOWLIST as u8 {
            return Ok(Address::ZERO);
        }
        if policy_id == Self::ALWAYS_ALLOW_ID || policy_id == Self::ALWAYS_BLOCK_ID {
            return Ok(Address::ZERO);
        }
        storage.read_pending_admin(policy_id)
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use alloy_primitives::Address;
    use base_precompile_storage::{BasePrecompileError, Result};
    use rstest::rstest;

    use super::super::test_helpers::{
        self, ADMIN, ALICE, Cases, NEW_ADMIN, Storage, many_accounts, set_caller,
    };
    use crate::{
        IPolicyRegistry, IPolicyRegistry::PolicyType, PolicyRegistryLogic,
        PolicyRegistryV1 as Registry,
    };

    const LOGIC: Registry = Registry;
    const SUITE: Cases<Registry> = Cases { logic: LOGIC };

    test_helpers::policy_tests!(SUITE);

    #[test]
    fn malformed_policy_id_is_authorized_returns_false() {
        let malformed: u64 = (2u64 << 56) | 42;
        let rt = SUITE.initialized();
        assert!(!LOGIC.is_authorized(&rt, malformed, ALICE).unwrap());
    }

    #[test]
    fn create_policy_with_accounts_invalid_policy_type_precedes_batch_size_revert() {
        let mut rt = SUITE.initialized();
        let accounts = many_accounts(Registry::MAX_ACCOUNTS_PER_BATCH + 1);
        let err = LOGIC
            .create_policy_with_accounts(&mut rt, ADMIN, PolicyType::__Invalid, accounts)
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::enum_conversion_error());
    }

    /// Composite gates were not dialable at Beryl — this version's wire surface rejects their
    /// discriminants at decode. This pins the logic-level guard sitting behind that: `PolicyType`
    /// is the canonical (widened) enum, so a composite is representable here even though no
    /// calldata can produce one, and the frozen answer must stay `enum_conversion_error`.
    #[test]
    fn create_policy_rejects_composite_types() {
        let mut rt = SUITE.initialized();
        for policy_type in [PolicyType::UNION, PolicyType::INTERSECT] {
            let err = LOGIC.create_policy(&mut rt, ADMIN, policy_type).unwrap_err();
            assert_eq!(err, BasePrecompileError::enum_conversion_error());
        }
    }

    #[test]
    fn get_policy_admin_malformed_policy_id_returns_zero_address() {
        let rt = SUITE.initialized();
        let malformed: u64 = (2u64 << 56) | 42;
        assert_eq!(LOGIC.get_policy_admin(&rt, malformed).unwrap(), Address::ZERO);
    }

    #[test]
    fn pending_policy_admin_malformed_policy_id_returns_zero_address() {
        let rt = SUITE.initialized();
        let malformed: u64 = (2u64 << 56) | 42;
        assert_eq!(LOGIC.pending_policy_admin(&rt, malformed).unwrap(), Address::ZERO);
    }

    #[rstest]
    #[case::update_allowlist_on_blocklist(
        |rt: &mut Storage| SUITE.create_blocklist(rt),
        ADMIN,
        |mut rt: Storage, id: u64| LOGIC.update_allowlist(&mut rt, id, true, vec![ALICE]),
        BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {})
    )]
    #[case::update_blocklist_on_allowlist(
        |rt: &mut Storage| SUITE.create_allowlist(rt),
        ADMIN,
        |mut rt: Storage, id: u64| LOGIC.update_blocklist(&mut rt, id, true, vec![ALICE]),
        BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {})
    )]
    #[case::update_allowlist_on_blocklist_as_non_admin(
        |rt: &mut Storage| SUITE.create_blocklist(rt),
        ALICE,
        |mut rt: Storage, id: u64| LOGIC.update_allowlist(&mut rt, id, true, vec![ALICE]),
        BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {})
    )]
    #[case::update_blocklist_on_allowlist_as_non_admin(
        |rt: &mut Storage| SUITE.create_allowlist(rt),
        ALICE,
        |mut rt: Storage, id: u64| LOGIC.update_blocklist(&mut rt, id, true, vec![ALICE]),
        BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {})
    )]
    #[case::finalize_admin_without_pending(
        |rt: &mut Storage| SUITE.create_allowlist(rt),
        ADMIN,
        |mut rt: Storage, id: u64| LOGIC.finalize_update_admin(&mut rt, id),
        BasePrecompileError::revert(IPolicyRegistry::NoPendingAdmin {})
    )]
    #[case::stage_admin_as_non_admin(
        |rt: &mut Storage| SUITE.create_allowlist(rt),
        ALICE,
        |mut rt: Storage, id: u64| LOGIC.stage_update_admin(&mut rt, id, NEW_ADMIN),
        BasePrecompileError::revert(IPolicyRegistry::Unauthorized {})
    )]
    #[case::update_allowlist_after_renounce(
        |rt: &mut Storage| SUITE.create_allowlist(rt),
        ADMIN,
        |mut rt: Storage, id: u64| {
            LOGIC.renounce_admin(&mut rt, id).unwrap();
            LOGIC.update_allowlist(&mut rt, id, true, vec![ALICE])
        },
        BasePrecompileError::revert(IPolicyRegistry::Unauthorized {})
    )]
    #[case::renounce_admin_as_non_admin(
        |rt: &mut Storage| SUITE.create_allowlist(rt),
        ALICE,
        |mut rt: Storage, id: u64| LOGIC.renounce_admin(&mut rt, id),
        BasePrecompileError::revert(IPolicyRegistry::Unauthorized {})
    )]
    fn rejected_operation_reverts(
        #[case] create: fn(&mut Storage) -> u64,
        #[case] caller: Address,
        #[case] operation: fn(Storage, u64) -> Result<()>,
        #[case] expected: BasePrecompileError,
    ) {
        let mut rt = SUITE.initialized();
        let id = create(&mut rt);
        set_caller(&mut rt, caller);
        assert_eq!(operation(rt, id).unwrap_err(), expected);
    }
}
