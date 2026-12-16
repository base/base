//! Versioned business logic for the `PolicyRegistry` precompile.
//!
//! [`PolicyRegistryLogic`] (in [`interface`](self)) is the append-only business-logic
//! interface each version implements; [`PolicyRegistryV1`] is the first frozen
//! implementation (activated at Beryl), [`PolicyRegistryV2`] the second (activated at
//! Cobalt), and [`PolicyRegistryV3`] the third (activated at Denim). Logic methods take a
//! [`crate::PolicyAccounting`] storage port directly — there is no separate runtime wrapper.

mod interface;
pub use interface::PolicyRegistryLogic;

mod v1;
pub use v1::PolicyRegistryV1;

mod v2;
pub use v2::PolicyRegistryV2;

mod v3;
pub use v3::PolicyRegistryV3;

#[cfg(test)]
mod tests {
    //! Policy fixtures and assertions shared by the frozen registry implementations.
    use alloc::{vec, vec::Vec};

    use alloy_primitives::{Address, U256, address};
    use alloy_sol_types::SolEvent;
    use base_precompile_storage::{BasePrecompileError, Result};
    use rstest::rstest;

    use crate::{
        FakePolicyAccounting, IPolicyRegistry, IPolicyRegistry::PolicyType, PolicyRegistryStorage,
        PolicyRegistryV1, PolicyRegistryV2, PolicyRegistryV3, PolicyVersion,
    };

    pub(super) const ADMIN: Address = address!("0x1000000000000000000000000000000000000001");
    pub(super) const ALICE: Address = address!("0xA000000000000000000000000000000000000001");
    pub(super) const BOB: Address = address!("0xB000000000000000000000000000000000000001");

    // These limits are part of the shared wire format, independent of the logic under test.
    const COUNTER_MASK: u64 = (1u64 << 56) - 1;
    const BUILTIN_POLICY_COUNT: u64 = 2;
    const MAX_ACCOUNTS_PER_BATCH: usize = 64;

    type Storage = FakePolicyAccounting;

    /// Bare storage (no built-ins seeded), caller = `ADMIN`.
    fn bare() -> Storage {
        FakePolicyAccounting::with_caller(ADMIN)
    }

    pub(super) fn many_accounts(count: usize) -> Vec<Address> {
        (0..count).map(|i| Address::from_word(U256::from(i as u64 + 1).into())).collect()
    }

    impl PolicyVersion {
        fn make_id(self, kind: u8, counter: u64) -> u64 {
            match self {
                Self::V1 => PolicyRegistryV1::make_id(kind, counter),
                Self::V2 => PolicyRegistryV2::make_id(kind, counter),
                Self::V3 => PolicyRegistryV3::make_id(kind, counter),
            }
        }

        fn initialize(self, storage: &mut Storage) -> Result<u64> {
            match self {
                Self::V1 => PolicyRegistryV1.ensure_initialized_and_get_counter(storage),
                Self::V2 => PolicyRegistryV2.ensure_initialized_and_get_counter(storage),
                Self::V3 => PolicyRegistryV3.ensure_initialized_and_get_counter(storage),
            }
        }

        /// Storage with both built-in policies seeded and the counter at 2.
        pub(super) fn initialized(self) -> Storage {
            let mut storage = bare();
            self.initialize(&mut storage).unwrap();
            storage
        }

        pub(super) fn create_allowlist(self, storage: &mut Storage) -> u64 {
            storage.set_caller(ADMIN);
            self.implementation().create_policy(storage, ADMIN, PolicyType::ALLOWLIST).unwrap()
        }

        pub(super) fn create_blocklist(self, storage: &mut Storage) -> u64 {
            storage.set_caller(ADMIN);
            self.implementation().create_policy(storage, ADMIN, PolicyType::BLOCKLIST).unwrap()
        }

        pub(super) fn is_authorized(
            self,
            storage: &Storage,
            policy_id: u64,
            account: Address,
        ) -> bool {
            self.implementation().is_authorized(storage, policy_id, account).unwrap()
        }
    }

    // --- built-in IDs ---

    #[rstest]
    fn always_allow_id_authorizes_any_account(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let rt = version.initialized();
        assert!(version.is_authorized(&rt, PolicyRegistryStorage::ALWAYS_ALLOW_ID, ALICE));
        assert!(version.is_authorized(&rt, PolicyRegistryStorage::ALWAYS_ALLOW_ID, BOB));
    }

    #[rstest]
    fn always_block_id_rejects_any_account(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let rt = version.initialized();
        assert!(!version.is_authorized(&rt, PolicyRegistryStorage::ALWAYS_BLOCK_ID, ALICE));
        assert!(!version.is_authorized(&rt, PolicyRegistryStorage::ALWAYS_BLOCK_ID, BOB));
    }

    #[rstest]
    fn unknown_blocklist_policy_id_authorizes_account(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        // 0xdeadbeef has type byte 0 (BLOCKLIST); no members blocked => authorized.
        let rt = version.initialized();
        assert!(version.is_authorized(&rt, 0xdeadbeef, ALICE));
    }

    #[rstest]
    fn unknown_allowlist_policy_id_does_not_authorize_account(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let unknown_allowlist = version.make_id(PolicyType::ALLOWLIST as u8, 9999);
        let rt = version.initialized();
        assert!(!version.is_authorized(&rt, unknown_allowlist, ALICE));
    }

    #[rstest]
    fn malformed_policy_id_policy_exists_returns_false(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let malformed: u64 = (5u64 << 56) | 100;
        let rt = version.initialized();
        assert!(!logic.policy_exists(&rt, malformed).unwrap());
    }

    // --- ensure_initialized_and_get_counter ---

    #[rstest]
    fn first_create_policy_initializes_builtins_and_starts_counter_at_two(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = bare();
        let id = logic.create_policy(&mut rt, ADMIN, PolicyType::ALLOWLIST).unwrap();
        assert_eq!(id & COUNTER_MASK, 2);
        assert!(logic.policy_exists(&rt, PolicyRegistryStorage::ALWAYS_ALLOW_ID).unwrap());
        assert!(logic.policy_exists(&rt, PolicyRegistryStorage::ALWAYS_BLOCK_ID).unwrap());
        assert!(rt.initialized);
    }

    #[rstest]
    fn ensure_initialized_and_get_counter_is_idempotent(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let mut rt = bare();
        for _ in 0..3 {
            version.initialize(&mut rt).unwrap();
        }
        assert_eq!(rt.next_counter, BUILTIN_POLICY_COUNT);
    }

    // --- createPolicy ---

    #[rstest]
    fn create_policy_zero_admin_reverts(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let err = logic.create_policy(&mut rt, Address::ZERO, PolicyType::ALLOWLIST).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::ZeroAddress {}));
    }

    #[rstest]
    fn create_policy_ids_encode_type_in_top_byte_and_increment_counter(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let mut rt = version.initialized();
        let id1 = version.create_allowlist(&mut rt);
        let id2 = version.create_blocklist(&mut rt);
        assert_eq!((id1 >> 56) as u8, PolicyType::ALLOWLIST as u8);
        assert_eq!((id2 >> 56) as u8, PolicyType::BLOCKLIST as u8);
        assert_eq!(id1 & COUNTER_MASK, 2);
        assert_eq!(id2 & COUNTER_MASK, 3);
    }

    #[rstest]
    fn create_policy_at_counter_mask_reverts_with_under_overflow(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        rt.next_counter = COUNTER_MASK;
        let err = logic.create_policy(&mut rt, ADMIN, PolicyType::ALLOWLIST).unwrap_err();
        assert_eq!(err, BasePrecompileError::under_overflow());
    }

    #[rstest]
    fn create_policy_at_counter_mask_minus_one_consumes_last_slot_then_reverts(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        rt.next_counter = COUNTER_MASK - 1;
        let id = logic.create_policy(&mut rt, ADMIN, PolicyType::ALLOWLIST).unwrap();
        assert_eq!(id & COUNTER_MASK, COUNTER_MASK - 1);
        let err = logic.create_policy(&mut rt, ADMIN, PolicyType::ALLOWLIST).unwrap_err();
        assert_eq!(err, BasePrecompileError::under_overflow());
    }

    #[rstest]
    fn create_policy_emits_policy_created_and_admin_updated_events(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let mut rt = version.initialized();
        let id = version.create_allowlist(&mut rt);
        let events = &rt.events;
        assert_eq!(events.len(), 2);
        let created = IPolicyRegistry::PolicyCreated::decode_log_data(&events[0]).unwrap();
        assert_eq!(created.policyId, id);
        assert_eq!(created.creator, ADMIN);
        assert_eq!(created.policyType, PolicyType::ALLOWLIST);
    }

    #[rstest]
    fn update_allowlist_emits_allowlist_updated_event(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let id = version.create_allowlist(&mut rt);
        logic.update_allowlist(&mut rt, id, true, vec![ALICE]).unwrap();
        let updated =
            IPolicyRegistry::AllowlistUpdated::decode_log_data(rt.events.last().unwrap()).unwrap();
        assert_eq!(updated.policyId, id);
        assert_eq!(updated.updater, ADMIN);
        assert!(updated.allowed);
        assert_eq!(updated.accounts, vec![ALICE]);
    }

    // --- ALLOWLIST membership ---

    #[rstest]
    fn allowlist_non_member_is_not_authorized(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let mut rt = version.initialized();
        let id = version.create_allowlist(&mut rt);
        assert!(!version.is_authorized(&rt, id, ALICE));
    }

    #[rstest]
    fn allowlist_add_then_remove_member(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let id = version.create_allowlist(&mut rt);
        logic.update_allowlist(&mut rt, id, true, vec![ALICE]).unwrap();
        assert!(version.is_authorized(&rt, id, ALICE));
        logic.update_allowlist(&mut rt, id, false, vec![ALICE]).unwrap();
        assert!(!version.is_authorized(&rt, id, ALICE));
    }

    #[rstest]
    fn allowlist_batch_update_flips_all_accounts(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let id = version.create_allowlist(&mut rt);
        logic.update_allowlist(&mut rt, id, true, vec![ALICE, BOB]).unwrap();
        assert!(version.is_authorized(&rt, id, ALICE));
        assert!(version.is_authorized(&rt, id, BOB));
        logic.update_allowlist(&mut rt, id, false, vec![ALICE, BOB]).unwrap();
        assert!(!version.is_authorized(&rt, id, ALICE));
        assert!(!version.is_authorized(&rt, id, BOB));
    }

    #[rstest]
    fn allowlist_readding_existing_member_is_idempotent(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let id = version.create_allowlist(&mut rt);
        for _ in 0..2 {
            logic.update_allowlist(&mut rt, id, true, vec![ALICE]).unwrap();
        }
        assert!(version.is_authorized(&rt, id, ALICE));
    }

    #[rstest]
    fn allowlist_removing_non_member_is_idempotent(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let id = version.create_allowlist(&mut rt);
        logic.update_allowlist(&mut rt, id, false, vec![ALICE]).unwrap();
        assert!(!version.is_authorized(&rt, id, ALICE));
    }

    // --- BLOCKLIST membership ---

    #[rstest]
    fn blocklist_non_member_is_authorized(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let mut rt = version.initialized();
        let id = version.create_blocklist(&mut rt);
        assert!(version.is_authorized(&rt, id, ALICE));
    }

    #[rstest]
    fn blocklist_block_then_unblock_member(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let id = version.create_blocklist(&mut rt);
        logic.update_blocklist(&mut rt, id, true, vec![ALICE]).unwrap();
        assert!(!version.is_authorized(&rt, id, ALICE));
        logic.update_blocklist(&mut rt, id, false, vec![ALICE]).unwrap();
        assert!(version.is_authorized(&rt, id, ALICE));
    }

    // --- createPolicyWithAccounts ---

    #[rstest]
    fn create_policy_with_accounts_seeds_members(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let id = logic
            .create_policy_with_accounts(&mut rt, ADMIN, PolicyType::ALLOWLIST, vec![ALICE, BOB])
            .unwrap();
        assert!(version.is_authorized(&rt, id, ALICE));
        assert!(version.is_authorized(&rt, id, BOB));
    }

    #[rstest]
    fn create_policy_with_accounts_empty_batch_emits_seed_event(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let id = logic
            .create_policy_with_accounts(&mut rt, ADMIN, PolicyType::ALLOWLIST, Vec::new())
            .unwrap();
        let events = &rt.events;
        assert_eq!(events.len(), 3);
        let updated =
            IPolicyRegistry::AllowlistUpdated::decode_log_data(events.last().unwrap()).unwrap();
        assert_eq!(updated.policyId, id);
        assert_eq!(updated.updater, ADMIN);
        assert!(updated.allowed);
        assert!(updated.accounts.is_empty());
    }

    #[rstest]
    fn create_policy_with_accounts_zero_account_is_seeded(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let id = logic
            .create_policy_with_accounts(
                &mut rt,
                ADMIN,
                PolicyType::ALLOWLIST,
                vec![ALICE, Address::ZERO],
            )
            .unwrap();
        assert!(logic.is_authorized(&rt, id, Address::ZERO).unwrap());
    }

    #[rstest]
    fn create_policy_with_accounts_too_many_accounts_reverts(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let accounts = many_accounts(MAX_ACCOUNTS_PER_BATCH + 1);
        let err = logic
            .create_policy_with_accounts(&mut rt, ADMIN, PolicyType::ALLOWLIST, accounts)
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IPolicyRegistry::BatchSizeTooLarge {
                maxBatchSize: U256::from(MAX_ACCOUNTS_PER_BATCH),
            })
        );
    }

    #[rstest]
    fn create_policy_with_accounts_zero_admin_precedes_batch_size_revert(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let accounts = many_accounts(MAX_ACCOUNTS_PER_BATCH + 1);
        let err = logic
            .create_policy_with_accounts(&mut rt, Address::ZERO, PolicyType::ALLOWLIST, accounts)
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::ZeroAddress {}));
    }

    #[rstest]
    fn create_policy_with_accounts_blocklist_seeds_blocked_members(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let id = logic
            .create_policy_with_accounts(&mut rt, ADMIN, PolicyType::BLOCKLIST, vec![ALICE, BOB])
            .unwrap();
        assert!(!version.is_authorized(&rt, id, ALICE));
        assert!(!version.is_authorized(&rt, id, BOB));
    }

    // --- read helpers for built-in / unknown / malformed IDs ---

    #[rstest]
    fn policy_exists_builtin_ids_always_return_true(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let rt = bare();
        assert!(logic.policy_exists(&rt, PolicyRegistryStorage::ALWAYS_ALLOW_ID).unwrap());
        assert!(logic.policy_exists(&rt, PolicyRegistryStorage::ALWAYS_BLOCK_ID).unwrap());
    }

    #[rstest]
    fn malformed_policy_id_is_authorized_returns_false(
        #[values(PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        // Type byte 4 is above INTERSECT (3), so it is malformed (not a composite).
        let malformed: u64 = (4u64 << 56) | 42;
        let rt = version.initialized();
        assert!(!logic.is_authorized(&rt, malformed, ALICE).unwrap());
    }

    /// Precedence pin: a zero admin is rejected before the composite-type check, matching the
    /// base-std natspec order (`ZeroAddress` before `IncompatiblePolicyType`).
    #[rstest]
    fn create_policy_zero_admin_precedes_incompatible_type(
        #[values(PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        for policy_type in [PolicyType::UNION, PolicyType::INTERSECT] {
            let err = logic.create_policy(&mut rt, Address::ZERO, policy_type).unwrap_err();
            assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::ZeroAddress {}));
        }
    }
}
