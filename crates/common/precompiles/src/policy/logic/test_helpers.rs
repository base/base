//! Policy fixtures and assertions shared by the frozen registry implementations.
use alloc::{vec, vec::Vec};

use alloy_primitives::{Address, U256, address};
use alloy_sol_types::SolEvent;
use base_precompile_storage::{BasePrecompileError, Result};

use crate::{
    FakePolicyAccounting, IPolicyRegistry, IPolicyRegistry::PolicyType, PolicyRegistryLogic,
    PolicyRegistryV1, PolicyRegistryV2, PolicyRegistryV3, macros::test_group,
};

pub(super) const ADMIN: Address = address!("0x1000000000000000000000000000000000000001");
pub(super) const ALICE: Address = address!("0xA000000000000000000000000000000000000001");
pub(super) const BOB: Address = address!("0xB000000000000000000000000000000000000001");
pub(super) const NEW_ADMIN: Address = address!("0x2000000000000000000000000000000000000002");

// These constants and the bootstrap operation are intentionally outside the ABI trait.
pub(super) trait Registry: PolicyRegistryLogic<Storage> {
    const ALWAYS_ALLOW_ID: u64;
    const ALWAYS_BLOCK_ID: u64;
    const BUILTIN_POLICY_COUNT: u64;
    const COUNTER_MASK: u64;
    const MAX_ACCOUNTS_PER_BATCH: usize;
    fn make_id(kind: u8, counter: u64) -> u64;
    fn initialize(&self, storage: &mut Storage) -> Result<u64>;
}

macro_rules! registry {
    ($ty:ty) => {
        impl Registry for $ty {
            const ALWAYS_ALLOW_ID: u64 = <$ty>::ALWAYS_ALLOW_ID;
            const ALWAYS_BLOCK_ID: u64 = <$ty>::ALWAYS_BLOCK_ID;
            const BUILTIN_POLICY_COUNT: u64 = <$ty>::BUILTIN_POLICY_COUNT;
            const COUNTER_MASK: u64 = <$ty>::COUNTER_MASK;
            const MAX_ACCOUNTS_PER_BATCH: usize = <$ty>::MAX_ACCOUNTS_PER_BATCH;
            fn make_id(kind: u8, counter: u64) -> u64 {
                <$ty>::make_id(kind, counter)
            }
            fn initialize(&self, storage: &mut Storage) -> Result<u64> {
                self.ensure_initialized_and_get_counter(storage)
            }
        }
    };
}

registry!(PolicyRegistryV1);
registry!(PolicyRegistryV2);
registry!(PolicyRegistryV3);

pub(super) struct Cases<L> {
    pub(super) logic: L,
}

pub(super) type Storage = FakePolicyAccounting;

/// Bare storage (no built-ins seeded), caller = `ADMIN`.
pub(super) fn bare() -> Storage {
    FakePolicyAccounting::with_caller(ADMIN)
}

pub(super) fn set_caller(storage: &mut Storage, caller: Address) {
    storage.set_caller(caller);
}

pub(super) fn many_accounts(count: usize) -> Vec<Address> {
    (0..count).map(|i| Address::from_word(U256::from(i as u64 + 1).into())).collect()
}

impl<L: Registry> Cases<L> {
    /// Storage with both built-in policies seeded and the counter at 2.
    pub(super) fn initialized(&self) -> Storage {
        let mut storage = bare();
        self.logic.initialize(&mut storage).unwrap();
        storage
    }

    pub(super) fn create_allowlist(&self, storage: &mut Storage) -> u64 {
        set_caller(storage, ADMIN);
        self.logic.create_policy(storage, ADMIN, PolicyType::ALLOWLIST).unwrap()
    }

    pub(super) fn create_blocklist(&self, storage: &mut Storage) -> u64 {
        set_caller(storage, ADMIN);
        self.logic.create_policy(storage, ADMIN, PolicyType::BLOCKLIST).unwrap()
    }

    pub(super) fn is_authorized(
        &self,
        storage: &Storage,
        policy_id: u64,
        account: Address,
    ) -> bool {
        self.logic.is_authorized(storage, policy_id, account).unwrap()
    }

    // --- built-in IDs ---

    pub(super) fn always_allow_id_authorizes_any_account(&self) {
        let rt = self.initialized();
        assert!(self.is_authorized(&rt, L::ALWAYS_ALLOW_ID, ALICE));
        assert!(self.is_authorized(&rt, L::ALWAYS_ALLOW_ID, BOB));
    }

    pub(super) fn always_block_id_rejects_any_account(&self) {
        let rt = self.initialized();
        assert!(!self.is_authorized(&rt, L::ALWAYS_BLOCK_ID, ALICE));
        assert!(!self.is_authorized(&rt, L::ALWAYS_BLOCK_ID, BOB));
    }

    pub(super) fn unknown_blocklist_policy_id_authorizes_account(&self) {
        // 0xdeadbeef has type byte 0 (BLOCKLIST); no members blocked => authorized.
        let rt = self.initialized();
        assert!(self.is_authorized(&rt, 0xdeadbeef, ALICE));
    }

    pub(super) fn unknown_allowlist_policy_id_does_not_authorize_account(&self) {
        let unknown_allowlist = L::make_id(PolicyType::ALLOWLIST as u8, 9999);
        let rt = self.initialized();
        assert!(!self.is_authorized(&rt, unknown_allowlist, ALICE));
    }

    pub(super) fn malformed_policy_id_policy_exists_returns_false(&self) {
        let malformed: u64 = (5u64 << 56) | 100;
        let rt = self.initialized();
        assert!(!self.logic.policy_exists(&rt, malformed).unwrap());
    }

    // --- ensure_initialized_and_get_counter ---

    pub(super) fn first_create_policy_initializes_builtins_and_starts_counter_at_two(&self) {
        let mut rt = bare();
        let id = self.logic.create_policy(&mut rt, ADMIN, PolicyType::ALLOWLIST).unwrap();
        assert_eq!(id & L::COUNTER_MASK, 2);
        assert!(self.logic.policy_exists(&rt, L::ALWAYS_ALLOW_ID).unwrap());
        assert!(self.logic.policy_exists(&rt, L::ALWAYS_BLOCK_ID).unwrap());
        assert!(rt.initialized);
    }

    pub(super) fn ensure_initialized_and_get_counter_is_idempotent(&self) {
        let mut rt = bare();
        for _ in 0..3 {
            self.logic.initialize(&mut rt).unwrap();
        }
        assert_eq!(rt.next_counter, L::BUILTIN_POLICY_COUNT);
    }

    // --- createPolicy ---

    pub(super) fn create_policy_zero_admin_reverts(&self) {
        let mut rt = self.initialized();
        let err =
            self.logic.create_policy(&mut rt, Address::ZERO, PolicyType::ALLOWLIST).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::ZeroAddress {}));
    }

    pub(super) fn create_policy_ids_encode_type_in_top_byte_and_increment_counter(&self) {
        let mut rt = self.initialized();
        let id1 = self.create_allowlist(&mut rt);
        let id2 = self.create_blocklist(&mut rt);
        assert_eq!((id1 >> 56) as u8, PolicyType::ALLOWLIST as u8);
        assert_eq!((id2 >> 56) as u8, PolicyType::BLOCKLIST as u8);
        assert_eq!(id1 & L::COUNTER_MASK, 2);
        assert_eq!(id2 & L::COUNTER_MASK, 3);
    }

    pub(super) fn create_policy_at_counter_mask_reverts_with_under_overflow(&self) {
        let mut rt = self.initialized();
        rt.next_counter = L::COUNTER_MASK;
        let err = self.logic.create_policy(&mut rt, ADMIN, PolicyType::ALLOWLIST).unwrap_err();
        assert_eq!(err, BasePrecompileError::under_overflow());
    }

    pub(super) fn create_policy_at_counter_mask_minus_one_consumes_last_slot_then_reverts(&self) {
        let mut rt = self.initialized();
        rt.next_counter = L::COUNTER_MASK - 1;
        let id = self.logic.create_policy(&mut rt, ADMIN, PolicyType::ALLOWLIST).unwrap();
        assert_eq!(id & L::COUNTER_MASK, L::COUNTER_MASK - 1);
        let err = self.logic.create_policy(&mut rt, ADMIN, PolicyType::ALLOWLIST).unwrap_err();
        assert_eq!(err, BasePrecompileError::under_overflow());
    }

    pub(super) fn create_policy_emits_policy_created_and_admin_updated_events(&self) {
        let mut rt = self.initialized();
        let id = self.create_allowlist(&mut rt);
        let events = &rt.events;
        assert_eq!(events.len(), 2);
        let created = IPolicyRegistry::PolicyCreated::decode_log_data(&events[0]).unwrap();
        assert_eq!(created.policyId, id);
        assert_eq!(created.creator, ADMIN);
        assert_eq!(created.policyType, PolicyType::ALLOWLIST);
    }

    pub(super) fn update_allowlist_emits_allowlist_updated_event(&self) {
        let mut rt = self.initialized();
        let id = self.create_allowlist(&mut rt);
        self.logic.update_allowlist(&mut rt, id, true, vec![ALICE]).unwrap();
        let updated =
            IPolicyRegistry::AllowlistUpdated::decode_log_data(rt.events.last().unwrap()).unwrap();
        assert_eq!(updated.policyId, id);
        assert_eq!(updated.updater, ADMIN);
        assert!(updated.allowed);
        assert_eq!(updated.accounts, vec![ALICE]);
    }

    // --- ALLOWLIST membership ---

    pub(super) fn allowlist_non_member_is_not_authorized(&self) {
        let mut rt = self.initialized();
        let id = self.create_allowlist(&mut rt);
        assert!(!self.is_authorized(&rt, id, ALICE));
    }

    pub(super) fn allowlist_add_then_remove_member(&self) {
        let mut rt = self.initialized();
        let id = self.create_allowlist(&mut rt);
        self.logic.update_allowlist(&mut rt, id, true, vec![ALICE]).unwrap();
        assert!(self.is_authorized(&rt, id, ALICE));
        self.logic.update_allowlist(&mut rt, id, false, vec![ALICE]).unwrap();
        assert!(!self.is_authorized(&rt, id, ALICE));
    }

    pub(super) fn allowlist_batch_update_flips_all_accounts(&self) {
        let mut rt = self.initialized();
        let id = self.create_allowlist(&mut rt);
        self.logic.update_allowlist(&mut rt, id, true, vec![ALICE, BOB]).unwrap();
        assert!(self.is_authorized(&rt, id, ALICE));
        assert!(self.is_authorized(&rt, id, BOB));
        self.logic.update_allowlist(&mut rt, id, false, vec![ALICE, BOB]).unwrap();
        assert!(!self.is_authorized(&rt, id, ALICE));
        assert!(!self.is_authorized(&rt, id, BOB));
    }

    pub(super) fn update_allowlist_too_many_accounts_reverts(&self) {
        let mut rt = self.initialized();
        let id = self.create_allowlist(&mut rt);
        let accounts = many_accounts(L::MAX_ACCOUNTS_PER_BATCH + 1);
        let err = self.logic.update_allowlist(&mut rt, id, true, accounts).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IPolicyRegistry::BatchSizeTooLarge {
                maxBatchSize: U256::from(L::MAX_ACCOUNTS_PER_BATCH),
            })
        );
    }

    pub(super) fn update_allowlist_max_batch_size_succeeds(&self) {
        let mut rt = self.initialized();
        let id = self.create_allowlist(&mut rt);
        let accounts = many_accounts(L::MAX_ACCOUNTS_PER_BATCH);
        self.logic.update_allowlist(&mut rt, id, true, accounts).unwrap();
    }

    pub(super) fn allowlist_readding_existing_member_is_idempotent(&self) {
        let mut rt = self.initialized();
        let id = self.create_allowlist(&mut rt);
        for _ in 0..2 {
            self.logic.update_allowlist(&mut rt, id, true, vec![ALICE]).unwrap();
        }
        assert!(self.is_authorized(&rt, id, ALICE));
    }

    pub(super) fn allowlist_removing_non_member_is_idempotent(&self) {
        let mut rt = self.initialized();
        let id = self.create_allowlist(&mut rt);
        self.logic.update_allowlist(&mut rt, id, false, vec![ALICE]).unwrap();
        assert!(!self.is_authorized(&rt, id, ALICE));
    }

    // --- BLOCKLIST membership ---

    pub(super) fn blocklist_non_member_is_authorized(&self) {
        let mut rt = self.initialized();
        let id = self.create_blocklist(&mut rt);
        assert!(self.is_authorized(&rt, id, ALICE));
    }

    pub(super) fn blocklist_block_then_unblock_member(&self) {
        let mut rt = self.initialized();
        let id = self.create_blocklist(&mut rt);
        self.logic.update_blocklist(&mut rt, id, true, vec![ALICE]).unwrap();
        assert!(!self.is_authorized(&rt, id, ALICE));
        self.logic.update_blocklist(&mut rt, id, false, vec![ALICE]).unwrap();
        assert!(self.is_authorized(&rt, id, ALICE));
    }

    pub(super) fn update_blocklist_too_many_accounts_reverts(&self) {
        let mut rt = self.initialized();
        let id = self.create_blocklist(&mut rt);
        let accounts = many_accounts(L::MAX_ACCOUNTS_PER_BATCH + 1);
        let err = self.logic.update_blocklist(&mut rt, id, true, accounts).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IPolicyRegistry::BatchSizeTooLarge {
                maxBatchSize: U256::from(L::MAX_ACCOUNTS_PER_BATCH),
            })
        );
    }

    // --- createPolicyWithAccounts ---

    pub(super) fn create_policy_with_accounts_seeds_members(&self) {
        let mut rt = self.initialized();
        let id = self
            .logic
            .create_policy_with_accounts(&mut rt, ADMIN, PolicyType::ALLOWLIST, vec![ALICE, BOB])
            .unwrap();
        assert!(self.is_authorized(&rt, id, ALICE));
        assert!(self.is_authorized(&rt, id, BOB));
    }

    pub(super) fn create_policy_with_accounts_empty_batch_emits_seed_event(&self) {
        let mut rt = self.initialized();
        let id = self
            .logic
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

    pub(super) fn create_policy_with_accounts_zero_account_is_seeded(&self) {
        let mut rt = self.initialized();
        let id = self
            .logic
            .create_policy_with_accounts(
                &mut rt,
                ADMIN,
                PolicyType::ALLOWLIST,
                vec![ALICE, Address::ZERO],
            )
            .unwrap();
        assert!(self.logic.is_authorized(&rt, id, Address::ZERO).unwrap());
    }

    pub(super) fn create_policy_with_accounts_too_many_accounts_reverts(&self) {
        let mut rt = self.initialized();
        let accounts = many_accounts(L::MAX_ACCOUNTS_PER_BATCH + 1);
        let err = self
            .logic
            .create_policy_with_accounts(&mut rt, ADMIN, PolicyType::ALLOWLIST, accounts)
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IPolicyRegistry::BatchSizeTooLarge {
                maxBatchSize: U256::from(L::MAX_ACCOUNTS_PER_BATCH),
            })
        );
    }

    pub(super) fn create_policy_with_accounts_zero_admin_precedes_batch_size_revert(&self) {
        let mut rt = self.initialized();
        let accounts = many_accounts(L::MAX_ACCOUNTS_PER_BATCH + 1);
        let err = self
            .logic
            .create_policy_with_accounts(&mut rt, Address::ZERO, PolicyType::ALLOWLIST, accounts)
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::ZeroAddress {}));
    }

    pub(super) fn create_policy_with_accounts_blocklist_seeds_blocked_members(&self) {
        let mut rt = self.initialized();
        let id = self
            .logic
            .create_policy_with_accounts(&mut rt, ADMIN, PolicyType::BLOCKLIST, vec![ALICE, BOB])
            .unwrap();
        assert!(!self.is_authorized(&rt, id, ALICE));
        assert!(!self.is_authorized(&rt, id, BOB));
    }

    // --- two-step admin transfer ---

    pub(super) fn admin_transfer_two_step(&self) {
        let mut rt = self.initialized();
        let id = self.create_allowlist(&mut rt);
        self.logic.stage_update_admin(&mut rt, id, NEW_ADMIN).unwrap();
        set_caller(&mut rt, NEW_ADMIN);
        self.logic.finalize_update_admin(&mut rt, id).unwrap();
        self.logic.update_allowlist(&mut rt, id, true, vec![ALICE]).unwrap();
        assert!(self.is_authorized(&rt, id, ALICE));
        assert_eq!(self.logic.get_policy_admin(&rt, id).unwrap(), NEW_ADMIN);
    }

    pub(super) fn finalize_update_admin_unauthorized_reverts(&self) {
        let mut rt = self.initialized();
        let id = self.create_allowlist(&mut rt);
        self.logic.stage_update_admin(&mut rt, id, NEW_ADMIN).unwrap();
        set_caller(&mut rt, ALICE);
        let err = self.logic.finalize_update_admin(&mut rt, id).unwrap_err();
        assert!(matches!(err, BasePrecompileError::Revert(_)));
    }

    pub(super) fn builtin_policies_reject_admin_mutations(&self) {
        let mut rt = self.initialized();
        for policy_id in [L::ALWAYS_ALLOW_ID, L::ALWAYS_BLOCK_ID] {
            let err = self.logic.stage_update_admin(&mut rt, policy_id, ALICE).unwrap_err();
            assert!(matches!(err, BasePrecompileError::Revert(_)));
        }
    }

    // --- read helpers for built-in / unknown / malformed IDs ---

    pub(super) fn policy_exists_builtin_ids_always_return_true(&self) {
        let rt = bare();
        assert!(self.logic.policy_exists(&rt, L::ALWAYS_ALLOW_ID).unwrap());
        assert!(self.logic.policy_exists(&rt, L::ALWAYS_BLOCK_ID).unwrap());
    }

    pub(super) fn get_policy_admin_builtin_ids_return_zero_address(&self) {
        let rt = self.initialized();
        assert_eq!(self.logic.get_policy_admin(&rt, L::ALWAYS_ALLOW_ID).unwrap(), Address::ZERO);
        assert_eq!(self.logic.get_policy_admin(&rt, L::ALWAYS_BLOCK_ID).unwrap(), Address::ZERO);
    }

    pub(super) fn get_policy_admin_nonexistent_policy_returns_zero_address(&self) {
        let rt = self.initialized();
        assert_eq!(self.logic.get_policy_admin(&rt, 0xdeadbeef).unwrap(), Address::ZERO);
    }

    pub(super) fn pending_policy_admin_builtin_ids_return_zero_address(&self) {
        let rt = self.initialized();
        assert_eq!(
            self.logic.pending_policy_admin(&rt, L::ALWAYS_ALLOW_ID).unwrap(),
            Address::ZERO
        );
        assert_eq!(
            self.logic.pending_policy_admin(&rt, L::ALWAYS_BLOCK_ID).unwrap(),
            Address::ZERO
        );
    }

    pub(super) fn pending_policy_admin_builtin_ids_short_circuit_staged_slot(&self) {
        let mut rt = self.initialized();
        for policy_id in [L::ALWAYS_ALLOW_ID, L::ALWAYS_BLOCK_ID] {
            rt.pending_admins.insert(policy_id, NEW_ADMIN);
            assert_eq!(
                self.logic.pending_policy_admin(&rt, policy_id).unwrap(),
                Address::ZERO,
                "built-in policy {policy_id} must ignore a staged pending slot"
            );
        }
    }

    pub(super) fn pending_policy_admin_counter_one_blocklist_reads_staged_slot(&self) {
        // BLOCKLIST counter=1 is not ALWAYS_BLOCK_ID, which is ALLOWLIST counter=1.
        let counter_one_blocklist = L::make_id(PolicyType::BLOCKLIST as u8, 1);
        assert_ne!(counter_one_blocklist, L::ALWAYS_BLOCK_ID);
        let mut rt = self.initialized();
        rt.pending_admins.insert(counter_one_blocklist, NEW_ADMIN);
        assert_eq!(self.logic.pending_policy_admin(&rt, counter_one_blocklist).unwrap(), NEW_ADMIN);
    }

    pub(super) fn pending_policy_admin_unknown_id_returns_zero_address(&self) {
        let rt = self.initialized();
        assert_eq!(self.logic.pending_policy_admin(&rt, 0xdeadbeef).unwrap(), Address::ZERO);
    }

    pub(super) fn pending_policy_admin_nonexistent_well_formed_policy_returns_zero_address(&self) {
        let rt = self.initialized();
        let nonexistent = L::make_id(0, 999);
        assert_eq!(self.logic.pending_policy_admin(&rt, nonexistent).unwrap(), Address::ZERO);
    }

    pub(super) fn malformed_policy_id_is_authorized_returns_false(&self) {
        // Type byte 4 is above INTERSECT (3), so it is malformed (not a composite).
        let malformed: u64 = (4u64 << 56) | 42;
        let rt = self.initialized();
        assert!(!self.logic.is_authorized(&rt, malformed, ALICE).unwrap());
    }

    pub(super) fn update_allowlist_on_blocklist_policy_reverts(&self) {
        let mut rt = self.initialized();
        let id = self.create_blocklist(&mut rt);
        let err = self.logic.update_allowlist(&mut rt, id, true, vec![ALICE]).unwrap_err();
        assert!(matches!(err, BasePrecompileError::Revert(_)));
    }

    pub(super) fn update_blocklist_on_allowlist_policy_reverts(&self) {
        let mut rt = self.initialized();
        let id = self.create_allowlist(&mut rt);
        let err = self.logic.update_blocklist(&mut rt, id, true, vec![ALICE]).unwrap_err();
        assert!(matches!(err, BasePrecompileError::Revert(_)));
    }

    pub(super) fn update_allowlist_on_blocklist_policy_by_non_admin_reverts_with_incompatible_type(
        &self,
    ) {
        let mut rt = self.initialized();
        let id = self.create_blocklist(&mut rt);
        set_caller(&mut rt, ALICE);
        let err = self.logic.update_allowlist(&mut rt, id, true, vec![BOB]).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {}));
    }

    pub(super) fn update_blocklist_on_allowlist_policy_by_non_admin_reverts_with_incompatible_type(
        &self,
    ) {
        let mut rt = self.initialized();
        let id = self.create_allowlist(&mut rt);
        set_caller(&mut rt, ALICE);
        let err = self.logic.update_blocklist(&mut rt, id, true, vec![BOB]).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {}));
    }

    /// Precedence pin for the shared validator on the `createPolicyWithAccounts` path: a composite
    /// type is rejected with `IncompatiblePolicyType` before the batch-size guard runs, matching
    /// base-std's `ZeroAddress` -> `IncompatiblePolicyType` -> `BatchSizeTooLarge` order. Composite
    /// discriminants (2/3) are the only invalid-type values that decode at V2 and reach the logic;
    /// out-of-range bytes are rejected earlier at ABI decode (see `dispatch` tests).
    pub(super) fn create_policy_with_accounts_composite_type_precedes_batch_size_revert(&self) {
        let mut rt = self.initialized();
        let accounts = many_accounts(L::MAX_ACCOUNTS_PER_BATCH + 1);
        for policy_type in [PolicyType::UNION, PolicyType::INTERSECT] {
            let err = self
                .logic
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
    pub(super) fn create_policy_rejects_composite_types(&self) {
        let mut rt = self.initialized();
        for policy_type in [PolicyType::UNION, PolicyType::INTERSECT] {
            let err = self.logic.create_policy(&mut rt, ADMIN, policy_type).unwrap_err();
            assert_eq!(
                err,
                BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {})
            );
        }
    }

    /// Precedence pin: a zero admin is rejected before the composite-type check, matching the
    /// base-std natspec order (`ZeroAddress` before `IncompatiblePolicyType`).
    pub(super) fn create_policy_zero_admin_precedes_incompatible_type(&self) {
        let mut rt = self.initialized();
        for policy_type in [PolicyType::UNION, PolicyType::INTERSECT] {
            let err = self.logic.create_policy(&mut rt, Address::ZERO, policy_type).unwrap_err();
            assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::ZeroAddress {}));
        }
    }

    pub(super) fn finalize_update_admin_without_pending_reverts(&self) {
        let mut rt = self.initialized();
        let id = self.create_allowlist(&mut rt);
        let err = self.logic.finalize_update_admin(&mut rt, id).unwrap_err();
        assert!(matches!(err, BasePrecompileError::Revert(_)));
    }

    pub(super) fn stage_update_admin_unauthorized_reverts(&self) {
        let mut rt = self.initialized();
        let id = self.create_allowlist(&mut rt);
        set_caller(&mut rt, ALICE);
        let err = self.logic.stage_update_admin(&mut rt, id, NEW_ADMIN).unwrap_err();
        assert!(matches!(err, BasePrecompileError::Revert(_)));
    }

    // --- renounceAdmin ---

    pub(super) fn renounce_admin_freezes_policy(&self) {
        let mut rt = self.initialized();
        let id = self.create_allowlist(&mut rt);
        self.logic.renounce_admin(&mut rt, id).unwrap();
        let err = self.logic.update_allowlist(&mut rt, id, true, vec![ALICE]).unwrap_err();
        assert!(matches!(err, BasePrecompileError::Revert(_)));
    }

    pub(super) fn renounce_admin_unauthorized_reverts(&self) {
        let mut rt = self.initialized();
        let id = self.create_allowlist(&mut rt);
        set_caller(&mut rt, ALICE);
        let err = self.logic.renounce_admin(&mut rt, id).unwrap_err();
        assert!(matches!(err, BasePrecompileError::Revert(_)));
    }

    pub(super) fn get_policy_admin_malformed_policy_id_returns_zero_address(&self) {
        let rt = self.initialized();
        let malformed: u64 = (4u64 << 56) | 42;
        assert_eq!(self.logic.get_policy_admin(&rt, malformed).unwrap(), Address::ZERO);
    }

    pub(super) fn pending_policy_admin_malformed_policy_id_returns_zero_address(&self) {
        let rt = self.initialized();
        let malformed: u64 = (4u64 << 56) | 42;
        assert_eq!(self.logic.pending_policy_admin(&rt, malformed).unwrap(), Address::ZERO);
    }

    pub(super) fn composite_policy_child_ids_malformed_policy_id_returns_empty(&self) {
        let rt = self.initialized();
        let malformed: u64 = (4u64 << 56) | 42;
        assert!(self.logic.composite_policy_child_ids(&rt, malformed).unwrap().is_empty());
    }

    // --- composite policies (UNION / INTERSECT) ---

    pub(super) fn create_union(&self, rt: &mut Storage, children: Vec<u64>) -> u64 {
        set_caller(rt, ADMIN);
        self.logic.create_composite_policy(rt, ADMIN, PolicyType::UNION, children).unwrap()
    }

    pub(super) fn create_intersect(&self, rt: &mut Storage, children: Vec<u64>) -> u64 {
        set_caller(rt, ADMIN);
        self.logic.create_composite_policy(rt, ADMIN, PolicyType::INTERSECT, children).unwrap()
    }

    pub(super) fn create_composite_encodes_gate_in_top_byte_and_is_observable(&self) {
        let mut rt = self.initialized();
        let a = self.create_allowlist(&mut rt);
        let b = self.create_allowlist(&mut rt);
        let id = self.create_union(&mut rt, vec![a, b]);
        assert_eq!((id >> 56) as u8, PolicyType::UNION as u8);
        assert!(self.logic.policy_exists(&rt, id).unwrap());
        assert_eq!(self.logic.get_policy_admin(&rt, id).unwrap(), ADMIN);
    }

    pub(super) fn create_composite_emits_created_admin_and_composite_updated_events(&self) {
        let mut rt = self.initialized();
        let a = self.create_allowlist(&mut rt);
        let b = self.create_allowlist(&mut rt);
        let before = rt.events.len();
        let id = self.create_union(&mut rt, vec![a, b]);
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

    pub(super) fn union_is_authorized_if_any_child_authorizes(&self) {
        let mut rt = self.initialized();
        let a = self.create_allowlist(&mut rt);
        let b = self.create_allowlist(&mut rt);
        self.logic.update_allowlist(&mut rt, a, true, vec![ALICE]).unwrap();
        self.logic.update_allowlist(&mut rt, b, true, vec![BOB]).unwrap();
        let id = self.create_union(&mut rt, vec![a, b]);
        assert!(self.logic.is_authorized(&rt, id, ALICE).unwrap());
        assert!(self.logic.is_authorized(&rt, id, BOB).unwrap());
        assert!(!self.logic.is_authorized(&rt, id, NEW_ADMIN).unwrap());
    }

    pub(super) fn intersect_is_authorized_only_if_all_children_authorize(&self) {
        let mut rt = self.initialized();
        let a = self.create_allowlist(&mut rt);
        let b = self.create_allowlist(&mut rt);
        self.logic.update_allowlist(&mut rt, a, true, vec![ALICE, BOB]).unwrap();
        self.logic.update_allowlist(&mut rt, b, true, vec![ALICE]).unwrap();
        let id = self.create_intersect(&mut rt, vec![a, b]);
        assert!(self.logic.is_authorized(&rt, id, ALICE).unwrap());
        assert!(!self.logic.is_authorized(&rt, id, BOB).unwrap());
    }

    pub(super) fn composite_evaluates_children_live(&self) {
        let mut rt = self.initialized();
        let a = self.create_allowlist(&mut rt);
        let b = self.create_allowlist(&mut rt);
        self.logic.update_allowlist(&mut rt, a, true, vec![ALICE]).unwrap();
        let id = self.create_intersect(&mut rt, vec![a, b]);
        // ALICE is in A but not B, so the intersection rejects.
        assert!(!self.logic.is_authorized(&rt, id, ALICE).unwrap());
        // Adding ALICE to B flips the result live, without touching the composite.
        self.logic.update_allowlist(&mut rt, b, true, vec![ALICE]).unwrap();
        assert!(self.logic.is_authorized(&rt, id, ALICE).unwrap());
    }

    pub(super) fn update_composite_replaces_child_set(&self) {
        let mut rt = self.initialized();
        let a = self.create_allowlist(&mut rt);
        let b = self.create_allowlist(&mut rt);
        let c = self.create_allowlist(&mut rt);
        self.logic.update_allowlist(&mut rt, a, true, vec![ALICE]).unwrap();
        self.logic.update_allowlist(&mut rt, c, true, vec![BOB]).unwrap();
        let id = self.create_union(&mut rt, vec![a, b]);
        assert!(self.logic.is_authorized(&rt, id, ALICE).unwrap());
        assert!(!self.logic.is_authorized(&rt, id, BOB).unwrap());
        // Replace [a, b] with [b, c]: ALICE (only in a) drops out, BOB (in c) joins.
        set_caller(&mut rt, ADMIN);
        self.logic.update_composite(&mut rt, id, vec![b, c]).unwrap();
        assert!(!self.logic.is_authorized(&rt, id, ALICE).unwrap());
        assert!(self.logic.is_authorized(&rt, id, BOB).unwrap());
    }

    pub(super) fn composite_policy_child_ids_returns_the_set_in_creation_order(&self) {
        let mut rt = self.initialized();
        let a = self.create_allowlist(&mut rt);
        let b = self.create_allowlist(&mut rt);
        let c = self.create_allowlist(&mut rt);
        let id = self.create_union(&mut rt, vec![c, a, b]);
        // Order is preserved verbatim; the registry never sorts or dedupes the child set.
        assert_eq!(self.logic.composite_policy_child_ids(&rt, id).unwrap(), vec![c, a, b]);
    }

    pub(super) fn composite_policy_child_ids_tracks_update_composite(&self) {
        let mut rt = self.initialized();
        let a = self.create_allowlist(&mut rt);
        let b = self.create_allowlist(&mut rt);
        let c = self.create_allowlist(&mut rt);
        let id = self.create_intersect(&mut rt, vec![a, b]);
        assert_eq!(self.logic.composite_policy_child_ids(&rt, id).unwrap(), vec![a, b]);
        set_caller(&mut rt, ADMIN);
        self.logic.update_composite(&mut rt, id, vec![b, c]).unwrap();
        // Full replacement, not a merge — `a` is gone rather than retained as a stale tail.
        assert_eq!(self.logic.composite_policy_child_ids(&rt, id).unwrap(), vec![b, c]);
    }

    pub(super) fn composite_policy_child_ids_matches_the_emitted_event(&self) {
        let mut rt = self.initialized();
        let a = self.create_allowlist(&mut rt);
        let b = self.create_allowlist(&mut rt);
        let before = rt.events.len();
        let id = self.create_union(&mut rt, vec![a, b]);
        let emitted =
            IPolicyRegistry::CompositePolicyUpdated::decode_log_data(&rt.events[before + 2])
                .unwrap()
                .childPolicyIds;
        assert_eq!(self.logic.composite_policy_child_ids(&rt, id).unwrap(), emitted);
    }

    pub(super) fn composite_policy_child_ids_returns_empty_for_non_composites(&self) {
        let mut rt = self.initialized();
        let simple = self.create_allowlist(&mut rt);
        let malformed = L::make_id(9, 1);
        let uncreated_union = L::make_id(PolicyType::UNION as u8, 999);

        for policy_id in
            [simple, L::ALWAYS_ALLOW_ID, L::ALWAYS_BLOCK_ID, malformed, uncreated_union]
        {
            assert!(
                self.logic.composite_policy_child_ids(&rt, policy_id).unwrap().is_empty(),
                "expected an empty child set for policy {policy_id}"
            );
        }
    }

    pub(super) fn create_composite_zero_admin_reverts(&self) {
        let mut rt = self.initialized();
        let a = self.create_allowlist(&mut rt);
        let b = self.create_allowlist(&mut rt);
        let err = self
            .logic
            .create_composite_policy(&mut rt, Address::ZERO, PolicyType::UNION, vec![a, b])
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::ZeroAddress {}));
    }

    pub(super) fn create_composite_non_composite_type_reverts(&self) {
        let mut rt = self.initialized();
        let a = self.create_allowlist(&mut rt);
        let b = self.create_allowlist(&mut rt);
        let err = self
            .logic
            .create_composite_policy(&mut rt, ADMIN, PolicyType::ALLOWLIST, vec![a, b])
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {}));
    }

    pub(super) fn create_composite_child_count_out_of_range_reverts(&self) {
        let mut rt = self.initialized();
        let ids: Vec<u64> = (0..5).map(|_| self.create_allowlist(&mut rt)).collect();
        let range_err =
            BasePrecompileError::revert(IPolicyRegistry::ChildPoliciesOutsideOfRange {});
        // Too few (1) and too many (5) both revert with the same range error.
        let too_few = self
            .logic
            .create_composite_policy(&mut rt, ADMIN, PolicyType::UNION, vec![ids[0]])
            .unwrap_err();
        let too_many =
            self.logic.create_composite_policy(&mut rt, ADMIN, PolicyType::UNION, ids).unwrap_err();
        assert_eq!(too_few, range_err);
        assert_eq!(too_many, range_err);
    }

    pub(super) fn create_composite_nonexistent_child_reverts_policy_not_found(&self) {
        let mut rt = self.initialized();
        let a = self.create_allowlist(&mut rt);
        let missing = L::make_id(PolicyType::ALLOWLIST as u8, 999);
        let err = self
            .logic
            .create_composite_policy(&mut rt, ADMIN, PolicyType::UNION, vec![a, missing])
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::PolicyNotFound {}));
    }

    pub(super) fn create_composite_builtin_child_reverts_invalid_child(&self) {
        let mut rt = self.initialized();
        let a = self.create_allowlist(&mut rt);
        let err = self
            .logic
            .create_composite_policy(&mut rt, ADMIN, PolicyType::UNION, vec![a, L::ALWAYS_ALLOW_ID])
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IPolicyRegistry::InvalidChildPolicy {
                childPolicyId: L::ALWAYS_ALLOW_ID,
            })
        );
    }

    pub(super) fn create_composite_composite_child_reverts_invalid_child(&self) {
        let mut rt = self.initialized();
        let a = self.create_allowlist(&mut rt);
        let b = self.create_allowlist(&mut rt);
        let inner = self.create_union(&mut rt, vec![a, b]);
        let c = self.create_allowlist(&mut rt);
        let err = self
            .logic
            .create_composite_policy(&mut rt, ADMIN, PolicyType::INTERSECT, vec![c, inner])
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IPolicyRegistry::InvalidChildPolicy {
                childPolicyId: inner
            })
        );
    }

    pub(super) fn create_composite_nonexistent_child_precedes_invalid_child(&self) {
        // Two-pass validation: a missing child reverts PolicyNotFound even when another child
        // is an invalid built-in (which would otherwise revert InvalidChildPolicy).
        let mut rt = self.initialized();
        let missing = L::make_id(PolicyType::ALLOWLIST as u8, 999);
        let err = self
            .logic
            .create_composite_policy(
                &mut rt,
                ADMIN,
                PolicyType::UNION,
                vec![L::ALWAYS_ALLOW_ID, missing],
            )
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::PolicyNotFound {}));
    }

    pub(super) fn update_composite_nonexistent_reverts_policy_not_found(&self) {
        let mut rt = self.initialized();
        let a = self.create_allowlist(&mut rt);
        let b = self.create_allowlist(&mut rt);
        let missing = L::make_id(PolicyType::UNION as u8, 999);
        let err = self.logic.update_composite(&mut rt, missing, vec![a, b]).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::PolicyNotFound {}));
    }

    pub(super) fn update_composite_on_simple_policy_reverts_incompatible_type(&self) {
        let mut rt = self.initialized();
        let a = self.create_allowlist(&mut rt);
        let b = self.create_allowlist(&mut rt);
        let err = self.logic.update_composite(&mut rt, a, vec![a, b]).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::IncompatiblePolicyType {}));
    }

    pub(super) fn update_composite_unauthorized_reverts(&self) {
        let mut rt = self.initialized();
        let a = self.create_allowlist(&mut rt);
        let b = self.create_allowlist(&mut rt);
        let id = self.create_union(&mut rt, vec![a, b]);
        set_caller(&mut rt, ALICE);
        let err = self.logic.update_composite(&mut rt, id, vec![a, b]).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::Unauthorized {}));
    }

    pub(super) fn update_composite_invalid_child_reverts(&self) {
        let mut rt = self.initialized();
        let a = self.create_allowlist(&mut rt);
        let b = self.create_allowlist(&mut rt);
        let id = self.create_union(&mut rt, vec![a, b]);
        set_caller(&mut rt, ADMIN);
        let err =
            self.logic.update_composite(&mut rt, id, vec![a, L::ALWAYS_BLOCK_ID]).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IPolicyRegistry::InvalidChildPolicy {
                childPolicyId: L::ALWAYS_BLOCK_ID,
            })
        );
    }
}

test_group!(
    policy_tests,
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
);

test_group!(
    policy_v2_plus_tests,
    malformed_policy_id_is_authorized_returns_false,
    update_allowlist_on_blocklist_policy_reverts,
    update_blocklist_on_allowlist_policy_reverts,
    update_allowlist_on_blocklist_policy_by_non_admin_reverts_with_incompatible_type,
    update_blocklist_on_allowlist_policy_by_non_admin_reverts_with_incompatible_type,
    create_policy_with_accounts_composite_type_precedes_batch_size_revert,
    create_policy_rejects_composite_types,
    create_policy_zero_admin_precedes_incompatible_type,
    finalize_update_admin_without_pending_reverts,
    stage_update_admin_unauthorized_reverts,
    renounce_admin_freezes_policy,
    renounce_admin_unauthorized_reverts,
    get_policy_admin_malformed_policy_id_returns_zero_address,
    pending_policy_admin_malformed_policy_id_returns_zero_address,
    composite_policy_child_ids_malformed_policy_id_returns_empty,
    create_composite_encodes_gate_in_top_byte_and_is_observable,
    create_composite_emits_created_admin_and_composite_updated_events,
    union_is_authorized_if_any_child_authorizes,
    intersect_is_authorized_only_if_all_children_authorize,
    composite_evaluates_children_live,
    update_composite_replaces_child_set,
    composite_policy_child_ids_returns_the_set_in_creation_order,
    composite_policy_child_ids_tracks_update_composite,
    composite_policy_child_ids_matches_the_emitted_event,
    composite_policy_child_ids_returns_empty_for_non_composites,
    create_composite_zero_admin_reverts,
    create_composite_non_composite_type_reverts,
    create_composite_child_count_out_of_range_reverts,
    create_composite_nonexistent_child_reverts_policy_not_found,
    create_composite_builtin_child_reverts_invalid_child,
    create_composite_composite_child_reverts_invalid_child,
    create_composite_nonexistent_child_precedes_invalid_child,
    update_composite_nonexistent_reverts_policy_not_found,
    update_composite_on_simple_policy_reverts_incompatible_type,
    update_composite_unauthorized_reverts,
    update_composite_invalid_child_reverts,
);
