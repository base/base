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

    use crate::{
        FakePolicyAccounting, IPolicyRegistry, IPolicyRegistry::PolicyType, PolicyRegistryStorage,
        PolicyRegistryV1, PolicyRegistryV2, PolicyRegistryV3, PolicyVersion,
    };

    const ADMIN: Address = address!("0x1000000000000000000000000000000000000001");
    const ALICE: Address = address!("0xA000000000000000000000000000000000000001");
    const BOB: Address = address!("0xB000000000000000000000000000000000000001");
    const NEW_ADMIN: Address = address!("0x2000000000000000000000000000000000000002");

    // These limits are part of the shared wire format, independent of the logic under test.
    const COUNTER_MASK: u64 = (1u64 << 56) - 1;
    const BUILTIN_POLICY_COUNT: u64 = 2;
    const MAX_ACCOUNTS_PER_BATCH: usize = 64;

    type Storage = FakePolicyAccounting;

    /// Bare storage (no built-ins seeded), caller = `ADMIN`.
    fn bare() -> Storage {
        FakePolicyAccounting::with_caller(ADMIN)
    }

    fn many_accounts(count: usize) -> Vec<Address> {
        (0..count).map(|i| Address::from_word(U256::from(i as u64 + 1).into())).collect()
    }

    fn make_id(version: PolicyVersion, kind: u8, counter: u64) -> u64 {
        match version {
            PolicyVersion::V1 => PolicyRegistryV1::make_id(kind, counter),
            PolicyVersion::V2 => PolicyRegistryV2::make_id(kind, counter),
            PolicyVersion::V3 => PolicyRegistryV3::make_id(kind, counter),
        }
    }

    fn initialize(version: PolicyVersion, storage: &mut Storage) -> Result<u64> {
        match version {
            PolicyVersion::V1 => PolicyRegistryV1.ensure_initialized_and_get_counter(storage),
            PolicyVersion::V2 => PolicyRegistryV2.ensure_initialized_and_get_counter(storage),
            PolicyVersion::V3 => PolicyRegistryV3.ensure_initialized_and_get_counter(storage),
        }
    }

    /// Storage with both built-in policies seeded and the counter at 2.
    fn initialized(version: PolicyVersion) -> Storage {
        let mut storage = bare();
        initialize(version, &mut storage).unwrap();
        storage
    }

    fn create_allowlist(version: PolicyVersion, storage: &mut Storage) -> u64 {
        storage.set_caller(ADMIN);
        version.implementation().create_policy(storage, ADMIN, PolicyType::ALLOWLIST).unwrap()
    }

    fn create_blocklist(version: PolicyVersion, storage: &mut Storage) -> u64 {
        storage.set_caller(ADMIN);
        version.implementation().create_policy(storage, ADMIN, PolicyType::BLOCKLIST).unwrap()
    }

    fn is_authorized(
        version: PolicyVersion,
        storage: &Storage,
        policy_id: u64,
        account: Address,
    ) -> bool {
        version.implementation().is_authorized(storage, policy_id, account).unwrap()
    }

    fn create_union(version: PolicyVersion, rt: &mut Storage, children: Vec<u64>) -> u64 {
        rt.set_caller(ADMIN);
        version
            .implementation()
            .create_composite_policy(rt, ADMIN, PolicyType::UNION, children)
            .unwrap()
    }

    fn create_intersect(version: PolicyVersion, rt: &mut Storage, children: Vec<u64>) -> u64 {
        rt.set_caller(ADMIN);
        version
            .implementation()
            .create_composite_policy(rt, ADMIN, PolicyType::INTERSECT, children)
            .unwrap()
    }

    // --- version matrix ---

    /// Runs each listed test once per version, as `<set>::<test>::version_<n>_PolicyVersion__<V>`.
    ///
    /// `[V1, V2, V3]` is the only version list: `all` runs on every version and `composite` on
    /// every version after V1, which has no composite policies. The guard matches exhaustively on
    /// that same list, so a new `PolicyVersion` fails to compile until it is listed here, and then
    /// runs in every shared test. A shared test missing from the invocation below is dead code.
    macro_rules! version_matrix {
        (all: [$($all:ident),+ $(,)?], composite: [$($composite:ident),+ $(,)?] $(,)?) => {
            version_matrix!(@versions [V1, V2, V3] [$($all),+] [$($composite),+]);
        };
        (@versions [$first:ident, $($rest:ident),+] $all:tt $composite:tt) => {
            const _: fn(PolicyVersion) = |version| match version {
                PolicyVersion::$first $(| PolicyVersion::$rest)+ => {}
            };
            version_matrix!(@cases all (PolicyVersion::$first, $(PolicyVersion::$rest),+) $all);
            version_matrix!(@cases composite ($(PolicyVersion::$rest),+) $composite);
        };
        (@cases $set:ident $versions:tt [$($test:ident),+]) => {
            mod $set {
                use rstest::rstest;

                use crate::PolicyVersion;

                $(
                    #[rstest]
                    fn $test(#[values $versions] version: PolicyVersion) {
                        super::$test(version)
                    }
                )+
            }
        };
    }

    version_matrix! {
        all: [
            always_allow_id_authorizes_any_account,
            always_block_id_rejects_any_account,
            unknown_blocklist_policy_id_authorizes_account,
            unknown_allowlist_policy_id_does_not_authorize_account,
            malformed_policy_id_policy_exists_returns_false,
            first_create_policy_initializes_builtins_and_starts_counter_at_two,
            ensure_initialized_and_get_counter_is_idempotent,
            create_policy_zero_admin_reverts,
            create_policy_ids_encode_type_in_top_byte_and_increment_counter,
            create_policy_at_counter_mask_reverts_with_under_overflow,
            create_policy_at_counter_mask_minus_one_consumes_last_slot_then_reverts,
            create_policy_emits_policy_created_and_admin_updated_events,
            update_allowlist_emits_allowlist_updated_event,
            allowlist_non_member_is_not_authorized,
            allowlist_add_then_remove_member,
            allowlist_batch_update_flips_all_accounts,
            update_allowlist_too_many_accounts_reverts,
            update_allowlist_max_batch_size_succeeds,
            allowlist_readding_existing_member_is_idempotent,
            allowlist_removing_non_member_is_idempotent,
            blocklist_non_member_is_authorized,
            blocklist_block_then_unblock_member,
            update_blocklist_too_many_accounts_reverts,
            create_policy_with_accounts_seeds_members,
            create_policy_with_accounts_empty_batch_emits_seed_event,
            create_policy_with_accounts_zero_account_is_seeded,
            create_policy_with_accounts_too_many_accounts_reverts,
            create_policy_with_accounts_zero_admin_precedes_batch_size_revert,
            create_policy_with_accounts_blocklist_seeds_blocked_members,
            admin_transfer_two_step,
            finalize_update_admin_unauthorized_reverts,
            builtin_policies_reject_admin_mutations,
            policy_exists_builtin_ids_always_return_true,
            get_policy_admin_builtin_ids_return_zero_address,
            get_policy_admin_nonexistent_policy_returns_zero_address,
            pending_policy_admin_builtin_ids_return_zero_address,
            pending_policy_admin_builtin_ids_short_circuit_staged_slot,
            pending_policy_admin_counter_one_blocklist_reads_staged_slot,
            pending_policy_admin_unknown_id_returns_zero_address,
            pending_policy_admin_nonexistent_well_formed_policy_returns_zero_address,
            update_allowlist_on_blocklist_policy_reverts,
            update_blocklist_on_allowlist_policy_reverts,
            update_allowlist_on_blocklist_policy_by_non_admin_reverts_with_incompatible_type,
            update_blocklist_on_allowlist_policy_by_non_admin_reverts_with_incompatible_type,
            finalize_update_admin_without_pending_reverts,
            stage_update_admin_unauthorized_reverts,
            renounce_admin_freezes_policy,
            renounce_admin_unauthorized_reverts,
        ],
        composite: [
            malformed_policy_id_is_authorized_returns_false,
            create_policy_zero_admin_precedes_incompatible_type,
            get_policy_admin_malformed_policy_id_returns_zero_address,
            pending_policy_admin_malformed_policy_id_returns_zero_address,
            union_is_authorized_if_any_child_authorizes,
            intersect_is_authorized_only_if_all_children_authorize,
        ],
    }

    // --- built-in IDs ---

    fn always_allow_id_authorizes_any_account(version: PolicyVersion) {
        let rt = initialized(version);
        assert!(is_authorized(version, &rt, PolicyRegistryStorage::ALWAYS_ALLOW_ID, ALICE));
        assert!(is_authorized(version, &rt, PolicyRegistryStorage::ALWAYS_ALLOW_ID, BOB));
    }

    fn always_block_id_rejects_any_account(version: PolicyVersion) {
        let rt = initialized(version);
        assert!(!is_authorized(version, &rt, PolicyRegistryStorage::ALWAYS_BLOCK_ID, ALICE));
        assert!(!is_authorized(version, &rt, PolicyRegistryStorage::ALWAYS_BLOCK_ID, BOB));
    }

    fn unknown_blocklist_policy_id_authorizes_account(version: PolicyVersion) {
        // 0xdeadbeef has type byte 0 (BLOCKLIST); no members blocked => authorized.
        let rt = initialized(version);
        assert!(is_authorized(version, &rt, 0xdeadbeef, ALICE));
    }

    fn unknown_allowlist_policy_id_does_not_authorize_account(version: PolicyVersion) {
        let unknown_allowlist = make_id(version, PolicyType::ALLOWLIST as u8, 9999);
        let rt = initialized(version);
        assert!(!is_authorized(version, &rt, unknown_allowlist, ALICE));
    }

    fn malformed_policy_id_policy_exists_returns_false(version: PolicyVersion) {
        let logic = version.implementation();
        let malformed: u64 = (5u64 << 56) | 100;
        let rt = initialized(version);
        assert!(!logic.policy_exists(&rt, malformed).unwrap());
    }

    // --- ensure_initialized_and_get_counter ---

    fn first_create_policy_initializes_builtins_and_starts_counter_at_two(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = bare();
        let id = logic.create_policy(&mut rt, ADMIN, PolicyType::ALLOWLIST).unwrap();
        assert_eq!(id & COUNTER_MASK, 2);
        assert!(logic.policy_exists(&rt, PolicyRegistryStorage::ALWAYS_ALLOW_ID).unwrap());
        assert!(logic.policy_exists(&rt, PolicyRegistryStorage::ALWAYS_BLOCK_ID).unwrap());
        assert!(rt.initialized);
    }

    fn ensure_initialized_and_get_counter_is_idempotent(version: PolicyVersion) {
        let mut rt = bare();
        for _ in 0..3 {
            initialize(version, &mut rt).unwrap();
        }
        assert_eq!(rt.next_counter, BUILTIN_POLICY_COUNT);
    }

    // --- createPolicy ---

    fn create_policy_zero_admin_reverts(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        let err = logic.create_policy(&mut rt, Address::ZERO, PolicyType::ALLOWLIST).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::ZeroAddress {}));
    }

    fn create_policy_ids_encode_type_in_top_byte_and_increment_counter(version: PolicyVersion) {
        let mut rt = initialized(version);
        let id1 = create_allowlist(version, &mut rt);
        let id2 = create_blocklist(version, &mut rt);
        assert_eq!((id1 >> 56) as u8, PolicyType::ALLOWLIST as u8);
        assert_eq!((id2 >> 56) as u8, PolicyType::BLOCKLIST as u8);
        assert_eq!(id1 & COUNTER_MASK, 2);
        assert_eq!(id2 & COUNTER_MASK, 3);
    }

    fn create_policy_at_counter_mask_reverts_with_under_overflow(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        rt.next_counter = COUNTER_MASK;
        let err = logic.create_policy(&mut rt, ADMIN, PolicyType::ALLOWLIST).unwrap_err();
        assert_eq!(err, BasePrecompileError::under_overflow());
    }

    fn create_policy_at_counter_mask_minus_one_consumes_last_slot_then_reverts(
        version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        rt.next_counter = COUNTER_MASK - 1;
        let id = logic.create_policy(&mut rt, ADMIN, PolicyType::ALLOWLIST).unwrap();
        assert_eq!(id & COUNTER_MASK, COUNTER_MASK - 1);
        let err = logic.create_policy(&mut rt, ADMIN, PolicyType::ALLOWLIST).unwrap_err();
        assert_eq!(err, BasePrecompileError::under_overflow());
    }

    fn create_policy_emits_policy_created_and_admin_updated_events(version: PolicyVersion) {
        let mut rt = initialized(version);
        let id = create_allowlist(version, &mut rt);
        let events = &rt.events;
        assert_eq!(events.len(), 2);
        let created = IPolicyRegistry::PolicyCreated::decode_log_data(&events[0]).unwrap();
        assert_eq!(created.policyId, id);
        assert_eq!(created.creator, ADMIN);
        assert_eq!(created.policyType, PolicyType::ALLOWLIST);
    }

    fn update_allowlist_emits_allowlist_updated_event(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        let id = create_allowlist(version, &mut rt);
        logic.update_allowlist(&mut rt, id, true, vec![ALICE]).unwrap();
        let updated =
            IPolicyRegistry::AllowlistUpdated::decode_log_data(rt.events.last().unwrap()).unwrap();
        assert_eq!(updated.policyId, id);
        assert_eq!(updated.updater, ADMIN);
        assert!(updated.allowed);
        assert_eq!(updated.accounts, vec![ALICE]);
    }

    // --- ALLOWLIST membership ---

    fn allowlist_non_member_is_not_authorized(version: PolicyVersion) {
        let mut rt = initialized(version);
        let id = create_allowlist(version, &mut rt);
        assert!(!is_authorized(version, &rt, id, ALICE));
    }

    fn allowlist_add_then_remove_member(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        let id = create_allowlist(version, &mut rt);
        logic.update_allowlist(&mut rt, id, true, vec![ALICE]).unwrap();
        assert!(is_authorized(version, &rt, id, ALICE));
        logic.update_allowlist(&mut rt, id, false, vec![ALICE]).unwrap();
        assert!(!is_authorized(version, &rt, id, ALICE));
    }

    fn allowlist_batch_update_flips_all_accounts(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        let id = create_allowlist(version, &mut rt);
        logic.update_allowlist(&mut rt, id, true, vec![ALICE, BOB]).unwrap();
        assert!(is_authorized(version, &rt, id, ALICE));
        assert!(is_authorized(version, &rt, id, BOB));
        logic.update_allowlist(&mut rt, id, false, vec![ALICE, BOB]).unwrap();
        assert!(!is_authorized(version, &rt, id, ALICE));
        assert!(!is_authorized(version, &rt, id, BOB));
    }

    fn update_allowlist_too_many_accounts_reverts(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        let id = create_allowlist(version, &mut rt);
        let accounts = many_accounts(MAX_ACCOUNTS_PER_BATCH + 1);
        let err = logic.update_allowlist(&mut rt, id, true, accounts).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IPolicyRegistry::BatchSizeTooLarge {
                maxBatchSize: U256::from(MAX_ACCOUNTS_PER_BATCH),
            })
        );
    }

    fn update_allowlist_max_batch_size_succeeds(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        let id = create_allowlist(version, &mut rt);
        let accounts = many_accounts(MAX_ACCOUNTS_PER_BATCH);
        logic.update_allowlist(&mut rt, id, true, accounts).unwrap();
    }

    fn allowlist_readding_existing_member_is_idempotent(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        let id = create_allowlist(version, &mut rt);
        for _ in 0..2 {
            logic.update_allowlist(&mut rt, id, true, vec![ALICE]).unwrap();
        }
        assert!(is_authorized(version, &rt, id, ALICE));
    }

    fn allowlist_removing_non_member_is_idempotent(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        let id = create_allowlist(version, &mut rt);
        logic.update_allowlist(&mut rt, id, false, vec![ALICE]).unwrap();
        assert!(!is_authorized(version, &rt, id, ALICE));
    }

    // --- BLOCKLIST membership ---

    fn blocklist_non_member_is_authorized(version: PolicyVersion) {
        let mut rt = initialized(version);
        let id = create_blocklist(version, &mut rt);
        assert!(is_authorized(version, &rt, id, ALICE));
    }

    fn blocklist_block_then_unblock_member(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        let id = create_blocklist(version, &mut rt);
        logic.update_blocklist(&mut rt, id, true, vec![ALICE]).unwrap();
        assert!(!is_authorized(version, &rt, id, ALICE));
        logic.update_blocklist(&mut rt, id, false, vec![ALICE]).unwrap();
        assert!(is_authorized(version, &rt, id, ALICE));
    }

    fn update_blocklist_too_many_accounts_reverts(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        let id = create_blocklist(version, &mut rt);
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

    fn create_policy_with_accounts_seeds_members(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        let id = logic
            .create_policy_with_accounts(&mut rt, ADMIN, PolicyType::ALLOWLIST, vec![ALICE, BOB])
            .unwrap();
        assert!(is_authorized(version, &rt, id, ALICE));
        assert!(is_authorized(version, &rt, id, BOB));
    }

    fn create_policy_with_accounts_empty_batch_emits_seed_event(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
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

    fn create_policy_with_accounts_zero_account_is_seeded(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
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

    fn create_policy_with_accounts_too_many_accounts_reverts(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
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

    fn create_policy_with_accounts_zero_admin_precedes_batch_size_revert(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        let accounts = many_accounts(MAX_ACCOUNTS_PER_BATCH + 1);
        let err = logic
            .create_policy_with_accounts(&mut rt, Address::ZERO, PolicyType::ALLOWLIST, accounts)
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::ZeroAddress {}));
    }

    fn create_policy_with_accounts_blocklist_seeds_blocked_members(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        let id = logic
            .create_policy_with_accounts(&mut rt, ADMIN, PolicyType::BLOCKLIST, vec![ALICE, BOB])
            .unwrap();
        assert!(!is_authorized(version, &rt, id, ALICE));
        assert!(!is_authorized(version, &rt, id, BOB));
    }

    // --- two-step admin transfer ---

    fn admin_transfer_two_step(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        let id = create_allowlist(version, &mut rt);
        logic.stage_update_admin(&mut rt, id, NEW_ADMIN).unwrap();
        rt.set_caller(NEW_ADMIN);
        logic.finalize_update_admin(&mut rt, id).unwrap();
        logic.update_allowlist(&mut rt, id, true, vec![ALICE]).unwrap();
        assert!(is_authorized(version, &rt, id, ALICE));
        assert_eq!(logic.get_policy_admin(&rt, id).unwrap(), NEW_ADMIN);
    }

    fn finalize_update_admin_unauthorized_reverts(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        let id = create_allowlist(version, &mut rt);
        logic.stage_update_admin(&mut rt, id, NEW_ADMIN).unwrap();
        rt.set_caller(ALICE);
        let err = logic.finalize_update_admin(&mut rt, id).unwrap_err();
        assert!(matches!(err, BasePrecompileError::Revert(_)));
    }

    fn builtin_policies_reject_admin_mutations(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        for policy_id in
            [PolicyRegistryStorage::ALWAYS_ALLOW_ID, PolicyRegistryStorage::ALWAYS_BLOCK_ID]
        {
            let err = logic.stage_update_admin(&mut rt, policy_id, ALICE).unwrap_err();
            assert!(matches!(err, BasePrecompileError::Revert(_)));
        }
    }

    // --- read helpers for built-in / unknown / malformed IDs ---

    fn policy_exists_builtin_ids_always_return_true(version: PolicyVersion) {
        let logic = version.implementation();
        let rt = bare();
        assert!(logic.policy_exists(&rt, PolicyRegistryStorage::ALWAYS_ALLOW_ID).unwrap());
        assert!(logic.policy_exists(&rt, PolicyRegistryStorage::ALWAYS_BLOCK_ID).unwrap());
    }

    fn get_policy_admin_builtin_ids_return_zero_address(version: PolicyVersion) {
        let logic = version.implementation();
        let rt = initialized(version);
        assert_eq!(
            logic.get_policy_admin(&rt, PolicyRegistryStorage::ALWAYS_ALLOW_ID).unwrap(),
            Address::ZERO
        );
        assert_eq!(
            logic.get_policy_admin(&rt, PolicyRegistryStorage::ALWAYS_BLOCK_ID).unwrap(),
            Address::ZERO
        );
    }

    fn get_policy_admin_nonexistent_policy_returns_zero_address(version: PolicyVersion) {
        let logic = version.implementation();
        let rt = initialized(version);
        assert_eq!(logic.get_policy_admin(&rt, 0xdeadbeef).unwrap(), Address::ZERO);
    }

    fn pending_policy_admin_builtin_ids_return_zero_address(version: PolicyVersion) {
        let logic = version.implementation();
        let rt = initialized(version);
        assert_eq!(
            logic.pending_policy_admin(&rt, PolicyRegistryStorage::ALWAYS_ALLOW_ID).unwrap(),
            Address::ZERO
        );
        assert_eq!(
            logic.pending_policy_admin(&rt, PolicyRegistryStorage::ALWAYS_BLOCK_ID).unwrap(),
            Address::ZERO
        );
    }

    fn pending_policy_admin_builtin_ids_short_circuit_staged_slot(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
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

    fn pending_policy_admin_counter_one_blocklist_reads_staged_slot(version: PolicyVersion) {
        let logic = version.implementation();
        // BLOCKLIST counter=1 is not ALWAYS_BLOCK_ID, which is ALLOWLIST counter=1.
        let counter_one_blocklist = make_id(version, PolicyType::BLOCKLIST as u8, 1);
        assert_ne!(counter_one_blocklist, PolicyRegistryStorage::ALWAYS_BLOCK_ID);
        let mut rt = initialized(version);
        rt.pending_admins.insert(counter_one_blocklist, NEW_ADMIN);
        assert_eq!(logic.pending_policy_admin(&rt, counter_one_blocklist).unwrap(), NEW_ADMIN);
    }

    fn pending_policy_admin_unknown_id_returns_zero_address(version: PolicyVersion) {
        let logic = version.implementation();
        let rt = initialized(version);
        assert_eq!(logic.pending_policy_admin(&rt, 0xdeadbeef).unwrap(), Address::ZERO);
    }

    fn pending_policy_admin_nonexistent_well_formed_policy_returns_zero_address(
        version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let rt = initialized(version);
        let nonexistent = make_id(version, 0, 999);
        assert_eq!(logic.pending_policy_admin(&rt, nonexistent).unwrap(), Address::ZERO);
    }

    fn malformed_policy_id_is_authorized_returns_false(version: PolicyVersion) {
        let logic = version.implementation();
        // Type byte 4 is above INTERSECT (3), so it is malformed (not a composite).
        let malformed: u64 = (4u64 << 56) | 42;
        let rt = initialized(version);
        assert!(!logic.is_authorized(&rt, malformed, ALICE).unwrap());
    }

    fn update_allowlist_on_blocklist_policy_reverts(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        let id = create_blocklist(version, &mut rt);
        let err = logic.update_allowlist(&mut rt, id, true, vec![ALICE]).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {}));
    }

    fn update_blocklist_on_allowlist_policy_reverts(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        let id = create_allowlist(version, &mut rt);
        let err = logic.update_blocklist(&mut rt, id, true, vec![ALICE]).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {}));
    }

    fn update_allowlist_on_blocklist_policy_by_non_admin_reverts_with_incompatible_type(
        version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        let id = create_blocklist(version, &mut rt);
        rt.set_caller(ALICE);
        let member = if version == PolicyVersion::V1 { ALICE } else { BOB };
        let err = logic.update_allowlist(&mut rt, id, true, vec![member]).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {}));
    }

    fn update_blocklist_on_allowlist_policy_by_non_admin_reverts_with_incompatible_type(
        version: PolicyVersion,
    ) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        let id = create_allowlist(version, &mut rt);
        rt.set_caller(ALICE);
        let member = if version == PolicyVersion::V1 { ALICE } else { BOB };
        let err = logic.update_blocklist(&mut rt, id, true, vec![member]).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {}));
    }

    /// Precedence pin: a zero admin is rejected before the composite-type check, matching the
    /// base-std natspec order (`ZeroAddress` before `IncompatiblePolicyType`).
    fn create_policy_zero_admin_precedes_incompatible_type(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        for policy_type in [PolicyType::UNION, PolicyType::INTERSECT] {
            let err = logic.create_policy(&mut rt, Address::ZERO, policy_type).unwrap_err();
            assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::ZeroAddress {}));
        }
    }

    fn finalize_update_admin_without_pending_reverts(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        let id = create_allowlist(version, &mut rt);
        let err = logic.finalize_update_admin(&mut rt, id).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::NoPendingAdmin {}));
    }

    fn stage_update_admin_unauthorized_reverts(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        let id = create_allowlist(version, &mut rt);
        rt.set_caller(ALICE);
        let err = logic.stage_update_admin(&mut rt, id, NEW_ADMIN).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::Unauthorized {}));
    }

    // --- renounceAdmin ---

    fn renounce_admin_freezes_policy(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        let id = create_allowlist(version, &mut rt);
        logic.renounce_admin(&mut rt, id).unwrap();
        let err = logic.update_allowlist(&mut rt, id, true, vec![ALICE]).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::Unauthorized {}));
    }

    fn renounce_admin_unauthorized_reverts(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        let id = create_allowlist(version, &mut rt);
        rt.set_caller(ALICE);
        let err = logic.renounce_admin(&mut rt, id).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::Unauthorized {}));
    }

    fn get_policy_admin_malformed_policy_id_returns_zero_address(version: PolicyVersion) {
        let logic = version.implementation();
        let rt = initialized(version);
        let malformed: u64 = (4u64 << 56) | 42;
        assert_eq!(logic.get_policy_admin(&rt, malformed).unwrap(), Address::ZERO);
    }

    fn pending_policy_admin_malformed_policy_id_returns_zero_address(version: PolicyVersion) {
        let logic = version.implementation();
        let rt = initialized(version);
        let malformed: u64 = (4u64 << 56) | 42;
        assert_eq!(logic.pending_policy_admin(&rt, malformed).unwrap(), Address::ZERO);
    }

    // --- composite policies (UNION / INTERSECT) ---

    fn union_is_authorized_if_any_child_authorizes(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        let a = create_allowlist(version, &mut rt);
        let b = create_allowlist(version, &mut rt);
        logic.update_allowlist(&mut rt, a, true, vec![ALICE]).unwrap();
        logic.update_allowlist(&mut rt, b, true, vec![BOB]).unwrap();
        let id = create_union(version, &mut rt, vec![a, b]);
        assert!(logic.is_authorized(&rt, id, ALICE).unwrap());
        assert!(logic.is_authorized(&rt, id, BOB).unwrap());
        assert!(!logic.is_authorized(&rt, id, NEW_ADMIN).unwrap());
    }

    fn intersect_is_authorized_only_if_all_children_authorize(version: PolicyVersion) {
        let logic = version.implementation();
        let mut rt = initialized(version);
        let a = create_allowlist(version, &mut rt);
        let b = create_allowlist(version, &mut rt);
        logic.update_allowlist(&mut rt, a, true, vec![ALICE, BOB]).unwrap();
        logic.update_allowlist(&mut rt, b, true, vec![ALICE]).unwrap();
        let id = create_intersect(version, &mut rt, vec![a, b]);
        assert!(logic.is_authorized(&rt, id, ALICE).unwrap());
        assert!(!logic.is_authorized(&rt, id, BOB).unwrap());
    }
}
