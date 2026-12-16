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
    pub(super) const NEW_ADMIN: Address = address!("0x2000000000000000000000000000000000000002");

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

        pub(super) fn create_union(self, rt: &mut Storage, children: Vec<u64>) -> u64 {
            rt.set_caller(ADMIN);
            self.implementation()
                .create_composite_policy(rt, ADMIN, PolicyType::UNION, children)
                .unwrap()
        }

        pub(super) fn create_intersect(self, rt: &mut Storage, children: Vec<u64>) -> u64 {
            rt.set_caller(ADMIN);
            self.implementation()
                .create_composite_policy(rt, ADMIN, PolicyType::INTERSECT, children)
                .unwrap()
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
    fn update_allowlist_too_many_accounts_reverts(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let id = version.create_allowlist(&mut rt);
        let accounts = many_accounts(MAX_ACCOUNTS_PER_BATCH + 1);
        let err = logic.update_allowlist(&mut rt, id, true, accounts).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IPolicyRegistry::BatchSizeTooLarge {
                maxBatchSize: U256::from(MAX_ACCOUNTS_PER_BATCH),
            })
        );
    }

    #[rstest]
    fn update_allowlist_max_batch_size_succeeds(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let id = version.create_allowlist(&mut rt);
        let accounts = many_accounts(MAX_ACCOUNTS_PER_BATCH);
        logic.update_allowlist(&mut rt, id, true, accounts).unwrap();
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

    #[rstest]
    fn update_blocklist_too_many_accounts_reverts(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let id = version.create_blocklist(&mut rt);
        let accounts = many_accounts(MAX_ACCOUNTS_PER_BATCH + 1);
        let err = logic.update_blocklist(&mut rt, id, true, accounts).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IPolicyRegistry::BatchSizeTooLarge {
                maxBatchSize: U256::from(MAX_ACCOUNTS_PER_BATCH),
            })
        );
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

    // --- two-step admin transfer ---

    #[rstest]
    fn admin_transfer_two_step(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let id = version.create_allowlist(&mut rt);
        logic.stage_update_admin(&mut rt, id, NEW_ADMIN).unwrap();
        rt.set_caller(NEW_ADMIN);
        logic.finalize_update_admin(&mut rt, id).unwrap();
        logic.update_allowlist(&mut rt, id, true, vec![ALICE]).unwrap();
        assert!(version.is_authorized(&rt, id, ALICE));
        assert_eq!(logic.get_policy_admin(&rt, id).unwrap(), NEW_ADMIN);
    }

    #[rstest]
    fn finalize_update_admin_unauthorized_reverts(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let id = version.create_allowlist(&mut rt);
        logic.stage_update_admin(&mut rt, id, NEW_ADMIN).unwrap();
        rt.set_caller(ALICE);
        let err = logic.finalize_update_admin(&mut rt, id).unwrap_err();
        assert!(matches!(err, BasePrecompileError::Revert(_)));
    }

    #[rstest]
    fn builtin_policies_reject_admin_mutations(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        for policy_id in
            [PolicyRegistryStorage::ALWAYS_ALLOW_ID, PolicyRegistryStorage::ALWAYS_BLOCK_ID]
        {
            let err = logic.stage_update_admin(&mut rt, policy_id, ALICE).unwrap_err();
            assert!(matches!(err, BasePrecompileError::Revert(_)));
        }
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
    fn get_policy_admin_builtin_ids_return_zero_address(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let rt = version.initialized();
        assert_eq!(
            logic.get_policy_admin(&rt, PolicyRegistryStorage::ALWAYS_ALLOW_ID).unwrap(),
            Address::ZERO
        );
        assert_eq!(
            logic.get_policy_admin(&rt, PolicyRegistryStorage::ALWAYS_BLOCK_ID).unwrap(),
            Address::ZERO
        );
    }

    #[rstest]
    fn get_policy_admin_nonexistent_policy_returns_zero_address(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let rt = version.initialized();
        assert_eq!(logic.get_policy_admin(&rt, 0xdeadbeef).unwrap(), Address::ZERO);
    }

    #[rstest]
    fn pending_policy_admin_builtin_ids_return_zero_address(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let rt = version.initialized();
        assert_eq!(
            logic.pending_policy_admin(&rt, PolicyRegistryStorage::ALWAYS_ALLOW_ID).unwrap(),
            Address::ZERO
        );
        assert_eq!(
            logic.pending_policy_admin(&rt, PolicyRegistryStorage::ALWAYS_BLOCK_ID).unwrap(),
            Address::ZERO
        );
    }

    #[rstest]
    fn pending_policy_admin_builtin_ids_short_circuit_staged_slot(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        for policy_id in
            [PolicyRegistryStorage::ALWAYS_ALLOW_ID, PolicyRegistryStorage::ALWAYS_BLOCK_ID]
        {
            rt.pending_admins.insert(policy_id, NEW_ADMIN);
            assert_eq!(
                logic.pending_policy_admin(&rt, policy_id).unwrap(),
                Address::ZERO,
                "built-in policy {policy_id} must ignore a staged pending slot"
            );
        }
    }

    #[rstest]
    fn pending_policy_admin_counter_one_blocklist_reads_staged_slot(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        // BLOCKLIST counter=1 is not ALWAYS_BLOCK_ID, which is ALLOWLIST counter=1.
        let counter_one_blocklist = version.make_id(PolicyType::BLOCKLIST as u8, 1);
        assert_ne!(counter_one_blocklist, PolicyRegistryStorage::ALWAYS_BLOCK_ID);
        let mut rt = version.initialized();
        rt.pending_admins.insert(counter_one_blocklist, NEW_ADMIN);
        assert_eq!(logic.pending_policy_admin(&rt, counter_one_blocklist).unwrap(), NEW_ADMIN);
    }

    #[rstest]
    fn pending_policy_admin_unknown_id_returns_zero_address(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let rt = version.initialized();
        assert_eq!(logic.pending_policy_admin(&rt, 0xdeadbeef).unwrap(), Address::ZERO);
    }

    #[rstest]
    fn pending_policy_admin_nonexistent_well_formed_policy_returns_zero_address(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let rt = version.initialized();
        let nonexistent = version.make_id(0, 999);
        assert_eq!(logic.pending_policy_admin(&rt, nonexistent).unwrap(), Address::ZERO);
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

    #[rstest]
    fn update_allowlist_on_blocklist_policy_reverts(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let id = version.create_blocklist(&mut rt);
        let err = logic.update_allowlist(&mut rt, id, true, vec![ALICE]).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {}));
    }

    #[rstest]
    fn update_blocklist_on_allowlist_policy_reverts(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let id = version.create_allowlist(&mut rt);
        let err = logic.update_blocklist(&mut rt, id, true, vec![ALICE]).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {}));
    }

    #[rstest]
    fn update_allowlist_on_blocklist_policy_by_non_admin_reverts_with_incompatible_type(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let id = version.create_blocklist(&mut rt);
        rt.set_caller(ALICE);
        let member = if version == PolicyVersion::V1 { ALICE } else { BOB };
        let err = logic.update_allowlist(&mut rt, id, true, vec![member]).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {}));
    }

    #[rstest]
    fn update_blocklist_on_allowlist_policy_by_non_admin_reverts_with_incompatible_type(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let id = version.create_allowlist(&mut rt);
        rt.set_caller(ALICE);
        let member = if version == PolicyVersion::V1 { ALICE } else { BOB };
        let err = logic.update_blocklist(&mut rt, id, true, vec![member]).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {}));
    }

    /// Precedence pin for the shared validator on the `createPolicyWithAccounts` path: a composite
    /// type is rejected with `IncompatiblePolicyType` before the batch-size guard runs, matching
    /// base-std's `ZeroAddress` -> `IncompatiblePolicyType` -> `BatchSizeTooLarge` order. Composite
    /// discriminants (2/3) are the only invalid-type values that decode at V2 and reach the logic;
    /// out-of-range bytes are rejected earlier at ABI decode (see `dispatch` tests).
    #[rstest]
    fn create_policy_with_accounts_composite_type_precedes_batch_size_revert(
        #[values(PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let accounts = many_accounts(MAX_ACCOUNTS_PER_BATCH + 1);
        for policy_type in [PolicyType::UNION, PolicyType::INTERSECT] {
            let err = logic
                .create_policy_with_accounts(&mut rt, ADMIN, policy_type, accounts.clone())
                .unwrap_err();
            assert_eq!(
                err,
                BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {})
            );
        }
    }

    /// `createPolicy` admits only simple leaf types. `create_composite_policy` is the sole path
    /// that validates children and writes a child set, so admitting a composite here would mint a
    /// gate whose ID says UNION/INTERSECT over an empty child list.
    #[rstest]
    fn create_policy_rejects_composite_types(
        #[values(PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        for policy_type in [PolicyType::UNION, PolicyType::INTERSECT] {
            let err = logic.create_policy(&mut rt, ADMIN, policy_type).unwrap_err();
            assert_eq!(
                err,
                BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {})
            );
        }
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

    #[rstest]
    fn finalize_update_admin_without_pending_reverts(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let id = version.create_allowlist(&mut rt);
        let err = logic.finalize_update_admin(&mut rt, id).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::NoPendingAdmin {}));
    }

    #[rstest]
    fn stage_update_admin_unauthorized_reverts(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let id = version.create_allowlist(&mut rt);
        rt.set_caller(ALICE);
        let err = logic.stage_update_admin(&mut rt, id, NEW_ADMIN).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::Unauthorized {}));
    }

    // --- renounceAdmin ---

    #[rstest]
    fn renounce_admin_freezes_policy(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let id = version.create_allowlist(&mut rt);
        logic.renounce_admin(&mut rt, id).unwrap();
        let err = logic.update_allowlist(&mut rt, id, true, vec![ALICE]).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::Unauthorized {}));
    }

    #[rstest]
    fn renounce_admin_unauthorized_reverts(
        #[values(PolicyVersion::V1, PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let id = version.create_allowlist(&mut rt);
        rt.set_caller(ALICE);
        let err = logic.renounce_admin(&mut rt, id).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::Unauthorized {}));
    }

    #[rstest]
    fn get_policy_admin_malformed_policy_id_returns_zero_address(
        #[values(PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let rt = version.initialized();
        let malformed: u64 = (4u64 << 56) | 42;
        assert_eq!(logic.get_policy_admin(&rt, malformed).unwrap(), Address::ZERO);
    }

    #[rstest]
    fn pending_policy_admin_malformed_policy_id_returns_zero_address(
        #[values(PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let rt = version.initialized();
        let malformed: u64 = (4u64 << 56) | 42;
        assert_eq!(logic.pending_policy_admin(&rt, malformed).unwrap(), Address::ZERO);
    }

    #[rstest]
    fn composite_policy_child_ids_malformed_policy_id_returns_empty(
        #[values(PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let rt = version.initialized();
        let malformed: u64 = (4u64 << 56) | 42;
        assert!(logic.composite_policy_child_ids(&rt, malformed).unwrap().is_empty());
    }

    // --- composite policies (UNION / INTERSECT) ---

    #[rstest]
    fn create_composite_encodes_gate_in_top_byte_and_is_observable(
        #[values(PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let a = version.create_allowlist(&mut rt);
        let b = version.create_allowlist(&mut rt);
        let id = version.create_union(&mut rt, vec![a, b]);
        assert_eq!((id >> 56) as u8, PolicyType::UNION as u8);
        assert!(logic.policy_exists(&rt, id).unwrap());
        assert_eq!(logic.get_policy_admin(&rt, id).unwrap(), ADMIN);
    }

    #[rstest]
    fn create_composite_emits_created_admin_and_composite_updated_events(
        #[values(PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let mut rt = version.initialized();
        let a = version.create_allowlist(&mut rt);
        let b = version.create_allowlist(&mut rt);
        let before = rt.events.len();
        let id = version.create_union(&mut rt, vec![a, b]);
        let events = &rt.events[before..];
        assert_eq!(events.len(), 3);
        assert_eq!(
            IPolicyRegistry::PolicyCreated::decode_log_data(&events[0]).unwrap().policyId,
            id
        );
        assert_eq!(
            IPolicyRegistry::PolicyAdminUpdated::decode_log_data(&events[1]).unwrap().newAdmin,
            ADMIN
        );
        let updated = IPolicyRegistry::CompositePolicyUpdated::decode_log_data(&events[2]).unwrap();
        assert_eq!(updated.policyId, id);
        assert_eq!(updated.updater, ADMIN);
        assert_eq!(updated.childPolicyIds, vec![a, b]);
    }

    #[rstest]
    fn union_is_authorized_if_any_child_authorizes(
        #[values(PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let a = version.create_allowlist(&mut rt);
        let b = version.create_allowlist(&mut rt);
        logic.update_allowlist(&mut rt, a, true, vec![ALICE]).unwrap();
        logic.update_allowlist(&mut rt, b, true, vec![BOB]).unwrap();
        let id = version.create_union(&mut rt, vec![a, b]);
        assert!(logic.is_authorized(&rt, id, ALICE).unwrap());
        assert!(logic.is_authorized(&rt, id, BOB).unwrap());
        assert!(!logic.is_authorized(&rt, id, NEW_ADMIN).unwrap());
    }

    #[rstest]
    fn intersect_is_authorized_only_if_all_children_authorize(
        #[values(PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let a = version.create_allowlist(&mut rt);
        let b = version.create_allowlist(&mut rt);
        logic.update_allowlist(&mut rt, a, true, vec![ALICE, BOB]).unwrap();
        logic.update_allowlist(&mut rt, b, true, vec![ALICE]).unwrap();
        let id = version.create_intersect(&mut rt, vec![a, b]);
        assert!(logic.is_authorized(&rt, id, ALICE).unwrap());
        assert!(!logic.is_authorized(&rt, id, BOB).unwrap());
    }

    #[rstest]
    fn composite_evaluates_children_live(
        #[values(PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let a = version.create_allowlist(&mut rt);
        let b = version.create_allowlist(&mut rt);
        logic.update_allowlist(&mut rt, a, true, vec![ALICE]).unwrap();
        let id = version.create_intersect(&mut rt, vec![a, b]);
        // ALICE is in A but not B, so the intersection rejects.
        assert!(!logic.is_authorized(&rt, id, ALICE).unwrap());
        // Adding ALICE to B flips the result live, without touching the composite.
        logic.update_allowlist(&mut rt, b, true, vec![ALICE]).unwrap();
        assert!(logic.is_authorized(&rt, id, ALICE).unwrap());
    }

    #[rstest]
    fn update_composite_replaces_child_set(
        #[values(PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let a = version.create_allowlist(&mut rt);
        let b = version.create_allowlist(&mut rt);
        let c = version.create_allowlist(&mut rt);
        logic.update_allowlist(&mut rt, a, true, vec![ALICE]).unwrap();
        logic.update_allowlist(&mut rt, c, true, vec![BOB]).unwrap();
        let id = version.create_union(&mut rt, vec![a, b]);
        assert!(logic.is_authorized(&rt, id, ALICE).unwrap());
        assert!(!logic.is_authorized(&rt, id, BOB).unwrap());
        // Replace [a, b] with [b, c]: ALICE (only in a) drops out, BOB (in c) joins.
        rt.set_caller(ADMIN);
        logic.update_composite(&mut rt, id, vec![b, c]).unwrap();
        assert!(!logic.is_authorized(&rt, id, ALICE).unwrap());
        assert!(logic.is_authorized(&rt, id, BOB).unwrap());
    }

    #[rstest]
    fn composite_policy_child_ids_returns_the_set_in_creation_order(
        #[values(PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let a = version.create_allowlist(&mut rt);
        let b = version.create_allowlist(&mut rt);
        let c = version.create_allowlist(&mut rt);
        let id = version.create_union(&mut rt, vec![c, a, b]);
        // Order is preserved verbatim; the registry never sorts or dedupes the child set.
        assert_eq!(logic.composite_policy_child_ids(&rt, id).unwrap(), vec![c, a, b]);
    }

    #[rstest]
    fn composite_policy_child_ids_tracks_update_composite(
        #[values(PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let a = version.create_allowlist(&mut rt);
        let b = version.create_allowlist(&mut rt);
        let c = version.create_allowlist(&mut rt);
        let id = version.create_intersect(&mut rt, vec![a, b]);
        assert_eq!(logic.composite_policy_child_ids(&rt, id).unwrap(), vec![a, b]);
        rt.set_caller(ADMIN);
        logic.update_composite(&mut rt, id, vec![b, c]).unwrap();
        // Full replacement, not a merge — `a` is gone rather than retained as a stale tail.
        assert_eq!(logic.composite_policy_child_ids(&rt, id).unwrap(), vec![b, c]);
    }

    #[rstest]
    fn composite_policy_child_ids_matches_the_emitted_event(
        #[values(PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let a = version.create_allowlist(&mut rt);
        let b = version.create_allowlist(&mut rt);
        let before = rt.events.len();
        let id = version.create_union(&mut rt, vec![a, b]);
        let emitted =
            IPolicyRegistry::CompositePolicyUpdated::decode_log_data(&rt.events[before + 2])
                .unwrap()
                .childPolicyIds;
        assert_eq!(logic.composite_policy_child_ids(&rt, id).unwrap(), emitted);
    }

    #[rstest]
    fn composite_policy_child_ids_returns_empty_for_non_composites(
        #[values(PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let simple = version.create_allowlist(&mut rt);
        let malformed = version.make_id(9, 1);
        let uncreated_union = version.make_id(PolicyType::UNION as u8, 999);

        for policy_id in [
            simple,
            PolicyRegistryStorage::ALWAYS_ALLOW_ID,
            PolicyRegistryStorage::ALWAYS_BLOCK_ID,
            malformed,
            uncreated_union,
        ] {
            assert!(
                logic.composite_policy_child_ids(&rt, policy_id).unwrap().is_empty(),
                "expected an empty child set for policy {policy_id}"
            );
        }
    }

    #[rstest]
    fn create_composite_zero_admin_reverts(
        #[values(PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let a = version.create_allowlist(&mut rt);
        let b = version.create_allowlist(&mut rt);
        let err = logic
            .create_composite_policy(&mut rt, Address::ZERO, PolicyType::UNION, vec![a, b])
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::ZeroAddress {}));
    }

    #[rstest]
    fn create_composite_non_composite_type_reverts(
        #[values(PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let a = version.create_allowlist(&mut rt);
        let b = version.create_allowlist(&mut rt);
        let err = logic
            .create_composite_policy(&mut rt, ADMIN, PolicyType::ALLOWLIST, vec![a, b])
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {}));
    }

    #[rstest]
    fn create_composite_child_count_out_of_range_reverts(
        #[values(PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let ids: Vec<u64> = (0..5).map(|_| version.create_allowlist(&mut rt)).collect();
        let range_err =
            BasePrecompileError::revert(IPolicyRegistry::ChildPoliciesOutsideOfRange {});
        // Too few (1) and too many (5) both revert with the same range error.
        let too_few = logic
            .create_composite_policy(&mut rt, ADMIN, PolicyType::UNION, vec![ids[0]])
            .unwrap_err();
        let too_many =
            logic.create_composite_policy(&mut rt, ADMIN, PolicyType::UNION, ids).unwrap_err();
        assert_eq!(too_few, range_err);
        assert_eq!(too_many, range_err);
    }

    #[rstest]
    fn create_composite_nonexistent_child_reverts_policy_not_found(
        #[values(PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let a = version.create_allowlist(&mut rt);
        let missing = version.make_id(PolicyType::ALLOWLIST as u8, 999);
        let err = logic
            .create_composite_policy(&mut rt, ADMIN, PolicyType::UNION, vec![a, missing])
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::PolicyNotFound {}));
    }

    #[rstest]
    fn create_composite_builtin_child_reverts_invalid_child(
        #[values(PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let a = version.create_allowlist(&mut rt);
        let err = logic
            .create_composite_policy(
                &mut rt,
                ADMIN,
                PolicyType::UNION,
                vec![a, PolicyRegistryStorage::ALWAYS_ALLOW_ID],
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IPolicyRegistry::InvalidChildPolicy {
                childPolicyId: PolicyRegistryStorage::ALWAYS_ALLOW_ID,
            })
        );
    }

    #[rstest]
    fn create_composite_composite_child_reverts_invalid_child(
        #[values(PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let a = version.create_allowlist(&mut rt);
        let b = version.create_allowlist(&mut rt);
        let inner = version.create_union(&mut rt, vec![a, b]);
        let c = version.create_allowlist(&mut rt);
        let err = logic
            .create_composite_policy(&mut rt, ADMIN, PolicyType::INTERSECT, vec![c, inner])
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IPolicyRegistry::InvalidChildPolicy {
                childPolicyId: inner
            })
        );
    }

    #[rstest]
    fn create_composite_nonexistent_child_precedes_invalid_child(
        #[values(PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        // Two-pass validation: a missing child reverts PolicyNotFound even when another child
        // is an invalid built-in (which would otherwise revert InvalidChildPolicy).
        let mut rt = version.initialized();
        let missing = version.make_id(PolicyType::ALLOWLIST as u8, 999);
        let err = logic
            .create_composite_policy(
                &mut rt,
                ADMIN,
                PolicyType::UNION,
                vec![PolicyRegistryStorage::ALWAYS_ALLOW_ID, missing],
            )
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::PolicyNotFound {}));
    }

    #[rstest]
    fn update_composite_nonexistent_reverts_policy_not_found(
        #[values(PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let a = version.create_allowlist(&mut rt);
        let b = version.create_allowlist(&mut rt);
        let missing = version.make_id(PolicyType::UNION as u8, 999);
        let err = logic.update_composite(&mut rt, missing, vec![a, b]).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::PolicyNotFound {}));
    }

    #[rstest]
    fn update_composite_on_simple_policy_reverts_incompatible_type(
        #[values(PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let a = version.create_allowlist(&mut rt);
        let b = version.create_allowlist(&mut rt);
        let err = logic.update_composite(&mut rt, a, vec![a, b]).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {}));
    }

    #[rstest]
    fn update_composite_unauthorized_reverts(
        #[values(PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let a = version.create_allowlist(&mut rt);
        let b = version.create_allowlist(&mut rt);
        let id = version.create_union(&mut rt, vec![a, b]);
        rt.set_caller(ALICE);
        let err = logic.update_composite(&mut rt, id, vec![a, b]).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::Unauthorized {}));
    }

    #[rstest]
    fn update_composite_invalid_child_reverts(
        #[values(PolicyVersion::V2, PolicyVersion::V3)] version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = version.initialized();
        let a = version.create_allowlist(&mut rt);
        let b = version.create_allowlist(&mut rt);
        let id = version.create_union(&mut rt, vec![a, b]);
        rt.set_caller(ADMIN);
        let err = logic
            .update_composite(&mut rt, id, vec![a, PolicyRegistryStorage::ALWAYS_BLOCK_ID])
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IPolicyRegistry::InvalidChildPolicy {
                childPolicyId: PolicyRegistryStorage::ALWAYS_BLOCK_ID,
            })
        );
    }
}
