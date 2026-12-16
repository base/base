type Storage = FakePolicyAccounting;

/// Bare storage (no built-ins seeded), caller = `ADMIN`.
fn bare() -> Storage {
    FakePolicyAccounting::with_caller(ADMIN)
}

/// Storage with both built-in policies seeded and the counter at 2.
fn initialized() -> Storage {
    let mut storage = bare();
    LOGIC.ensure_initialized_and_get_counter(&mut storage).unwrap();
    storage
}

fn set_caller(storage: &mut Storage, caller: Address) {
    storage.set_caller(caller);
}

fn create_allowlist(storage: &mut Storage) -> u64 {
    set_caller(storage, ADMIN);
    LOGIC.create_policy(storage, ADMIN, PolicyType::ALLOWLIST).unwrap()
}

fn create_blocklist(storage: &mut Storage) -> u64 {
    set_caller(storage, ADMIN);
    LOGIC.create_policy(storage, ADMIN, PolicyType::BLOCKLIST).unwrap()
}

fn is_authorized(storage: &Storage, policy_id: u64, account: Address) -> bool {
    LOGIC.is_authorized(storage, policy_id, account).unwrap()
}

fn many_accounts(count: usize) -> Vec<Address> {
    (0..count).map(|i| Address::from_word(U256::from(i as u64 + 1).into())).collect()
}

// --- built-in IDs ---

#[test]
fn always_allow_id_authorizes_any_account() {
    let rt = initialized();
    assert!(is_authorized(&rt, Registry::ALWAYS_ALLOW_ID, ALICE));
    assert!(is_authorized(&rt, Registry::ALWAYS_ALLOW_ID, BOB));
}

#[test]
fn always_block_id_rejects_any_account() {
    let rt = initialized();
    assert!(!is_authorized(&rt, Registry::ALWAYS_BLOCK_ID, ALICE));
    assert!(!is_authorized(&rt, Registry::ALWAYS_BLOCK_ID, BOB));
}

#[test]
fn unknown_blocklist_policy_id_authorizes_account() {
    // 0xdeadbeef has type byte 0 (BLOCKLIST); no members blocked => authorized.
    let rt = initialized();
    assert!(is_authorized(&rt, 0xdeadbeef, ALICE));
}

#[test]
fn unknown_allowlist_policy_id_does_not_authorize_account() {
    let unknown_allowlist = Registry::make_id(PolicyType::ALLOWLIST as u8, 9999);
    let rt = initialized();
    assert!(!is_authorized(&rt, unknown_allowlist, ALICE));
}

#[test]
fn malformed_policy_id_policy_exists_returns_false() {
    let malformed: u64 = (5u64 << 56) | 100;
    let rt = initialized();
    assert!(!LOGIC.policy_exists(&rt, malformed).unwrap());
}

// --- ensure_initialized_and_get_counter ---

#[test]
fn first_create_policy_initializes_builtins_and_starts_counter_at_two() {
    let mut rt = bare();
    let id = LOGIC.create_policy(&mut rt, ADMIN, PolicyType::ALLOWLIST).unwrap();
    assert_eq!(id & Registry::COUNTER_MASK, 2);
    assert!(LOGIC.policy_exists(&rt, Registry::ALWAYS_ALLOW_ID).unwrap());
    assert!(LOGIC.policy_exists(&rt, Registry::ALWAYS_BLOCK_ID).unwrap());
    assert!(rt.initialized);
}

#[test]
fn ensure_initialized_and_get_counter_is_idempotent() {
    let mut rt = bare();
    for _ in 0..3 {
        LOGIC.ensure_initialized_and_get_counter(&mut rt).unwrap();
    }
    assert_eq!(rt.next_counter, Registry::BUILTIN_POLICY_COUNT);
}

// --- createPolicy ---

#[test]
fn create_policy_zero_admin_reverts() {
    let mut rt = initialized();
    let err = LOGIC.create_policy(&mut rt, Address::ZERO, PolicyType::ALLOWLIST).unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::ZeroAddress {}));
}

#[test]
fn create_policy_ids_encode_type_in_top_byte_and_increment_counter() {
    let mut rt = initialized();
    let id1 = create_allowlist(&mut rt);
    let id2 = create_blocklist(&mut rt);
    assert_eq!((id1 >> 56) as u8, PolicyType::ALLOWLIST as u8);
    assert_eq!((id2 >> 56) as u8, PolicyType::BLOCKLIST as u8);
    assert_eq!(id1 & Registry::COUNTER_MASK, 2);
    assert_eq!(id2 & Registry::COUNTER_MASK, 3);
}

#[test]
fn create_policy_at_counter_mask_reverts_with_under_overflow() {
    let mut rt = initialized();
    rt.next_counter = Registry::COUNTER_MASK;
    let err = LOGIC.create_policy(&mut rt, ADMIN, PolicyType::ALLOWLIST).unwrap_err();
    assert_eq!(err, BasePrecompileError::under_overflow());
}

#[test]
fn create_policy_at_counter_mask_minus_one_consumes_last_slot_then_reverts() {
    let mut rt = initialized();
    rt.next_counter = Registry::COUNTER_MASK - 1;
    let id = LOGIC.create_policy(&mut rt, ADMIN, PolicyType::ALLOWLIST).unwrap();
    assert_eq!(id & Registry::COUNTER_MASK, Registry::COUNTER_MASK - 1);
    let err = LOGIC.create_policy(&mut rt, ADMIN, PolicyType::ALLOWLIST).unwrap_err();
    assert_eq!(err, BasePrecompileError::under_overflow());
}

#[test]
fn create_policy_emits_policy_created_and_admin_updated_events() {
    let mut rt = initialized();
    let id = create_allowlist(&mut rt);
    let events = &rt.events;
    assert_eq!(events.len(), 2);
    let created = IPolicyRegistry::PolicyCreated::decode_log_data(&events[0]).unwrap();
    assert_eq!(created.policyId, id);
    assert_eq!(created.creator, ADMIN);
    assert_eq!(created.policyType, PolicyType::ALLOWLIST);
}

#[test]
fn update_allowlist_emits_allowlist_updated_event() {
    let mut rt = initialized();
    let id = create_allowlist(&mut rt);
    LOGIC.update_allowlist(&mut rt, id, true, vec![ALICE]).unwrap();
    let updated =
        IPolicyRegistry::AllowlistUpdated::decode_log_data(rt.events.last().unwrap()).unwrap();
    assert_eq!(updated.policyId, id);
    assert_eq!(updated.updater, ADMIN);
    assert!(updated.allowed);
    assert_eq!(updated.accounts, vec![ALICE]);
}

// --- ALLOWLIST membership ---

#[test]
fn allowlist_non_member_is_not_authorized() {
    let mut rt = initialized();
    let id = create_allowlist(&mut rt);
    assert!(!is_authorized(&rt, id, ALICE));
}

#[test]
fn allowlist_add_then_remove_member() {
    let mut rt = initialized();
    let id = create_allowlist(&mut rt);
    LOGIC.update_allowlist(&mut rt, id, true, vec![ALICE]).unwrap();
    assert!(is_authorized(&rt, id, ALICE));
    LOGIC.update_allowlist(&mut rt, id, false, vec![ALICE]).unwrap();
    assert!(!is_authorized(&rt, id, ALICE));
}

#[test]
fn allowlist_batch_update_flips_all_accounts() {
    let mut rt = initialized();
    let id = create_allowlist(&mut rt);
    LOGIC.update_allowlist(&mut rt, id, true, vec![ALICE, BOB]).unwrap();
    assert!(is_authorized(&rt, id, ALICE));
    assert!(is_authorized(&rt, id, BOB));
    LOGIC.update_allowlist(&mut rt, id, false, vec![ALICE, BOB]).unwrap();
    assert!(!is_authorized(&rt, id, ALICE));
    assert!(!is_authorized(&rt, id, BOB));
}

#[test]
fn update_allowlist_too_many_accounts_reverts() {
    let mut rt = initialized();
    let id = create_allowlist(&mut rt);
    let accounts = many_accounts(Registry::MAX_ACCOUNTS_PER_BATCH + 1);
    let err = LOGIC.update_allowlist(&mut rt, id, true, accounts).unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IPolicyRegistry::BatchSizeTooLarge {
            maxBatchSize: U256::from(Registry::MAX_ACCOUNTS_PER_BATCH),
        })
    );
}

#[test]
fn update_allowlist_max_batch_size_succeeds() {
    let mut rt = initialized();
    let id = create_allowlist(&mut rt);
    let accounts = many_accounts(Registry::MAX_ACCOUNTS_PER_BATCH);
    LOGIC.update_allowlist(&mut rt, id, true, accounts).unwrap();
}

#[test]
fn allowlist_readding_existing_member_is_idempotent() {
    let mut rt = initialized();
    let id = create_allowlist(&mut rt);
    for _ in 0..2 {
        LOGIC.update_allowlist(&mut rt, id, true, vec![ALICE]).unwrap();
    }
    assert!(is_authorized(&rt, id, ALICE));
}

#[test]
fn allowlist_removing_non_member_is_idempotent() {
    let mut rt = initialized();
    let id = create_allowlist(&mut rt);
    LOGIC.update_allowlist(&mut rt, id, false, vec![ALICE]).unwrap();
    assert!(!is_authorized(&rt, id, ALICE));
}

// --- BLOCKLIST membership ---

#[test]
fn blocklist_non_member_is_authorized() {
    let mut rt = initialized();
    let id = create_blocklist(&mut rt);
    assert!(is_authorized(&rt, id, ALICE));
}

#[test]
fn blocklist_block_then_unblock_member() {
    let mut rt = initialized();
    let id = create_blocklist(&mut rt);
    LOGIC.update_blocklist(&mut rt, id, true, vec![ALICE]).unwrap();
    assert!(!is_authorized(&rt, id, ALICE));
    LOGIC.update_blocklist(&mut rt, id, false, vec![ALICE]).unwrap();
    assert!(is_authorized(&rt, id, ALICE));
}

#[test]
fn update_blocklist_too_many_accounts_reverts() {
    let mut rt = initialized();
    let id = create_blocklist(&mut rt);
    let accounts = many_accounts(Registry::MAX_ACCOUNTS_PER_BATCH + 1);
    let err = LOGIC.update_blocklist(&mut rt, id, true, accounts).unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IPolicyRegistry::BatchSizeTooLarge {
            maxBatchSize: U256::from(Registry::MAX_ACCOUNTS_PER_BATCH),
        })
    );
}

// --- createPolicyWithAccounts ---

#[test]
fn create_policy_with_accounts_seeds_members() {
    let mut rt = initialized();
    let id = LOGIC
        .create_policy_with_accounts(&mut rt, ADMIN, PolicyType::ALLOWLIST, vec![ALICE, BOB])
        .unwrap();
    assert!(is_authorized(&rt, id, ALICE));
    assert!(is_authorized(&rt, id, BOB));
}

#[test]
fn create_policy_with_accounts_empty_batch_emits_seed_event() {
    let mut rt = initialized();
    let id = LOGIC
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

#[test]
fn create_policy_with_accounts_zero_account_is_seeded() {
    let mut rt = initialized();
    let id = LOGIC
        .create_policy_with_accounts(
            &mut rt,
            ADMIN,
            PolicyType::ALLOWLIST,
            vec![ALICE, Address::ZERO],
        )
        .unwrap();
    assert!(LOGIC.is_authorized(&rt, id, Address::ZERO).unwrap());
}

#[test]
fn create_policy_with_accounts_too_many_accounts_reverts() {
    let mut rt = initialized();
    let accounts = many_accounts(Registry::MAX_ACCOUNTS_PER_BATCH + 1);
    let err = LOGIC
        .create_policy_with_accounts(&mut rt, ADMIN, PolicyType::ALLOWLIST, accounts)
        .unwrap_err();
    assert_eq!(
        err,
        BasePrecompileError::revert(IPolicyRegistry::BatchSizeTooLarge {
            maxBatchSize: U256::from(Registry::MAX_ACCOUNTS_PER_BATCH),
        })
    );
}

#[test]
fn create_policy_with_accounts_zero_admin_precedes_batch_size_revert() {
    let mut rt = initialized();
    let accounts = many_accounts(Registry::MAX_ACCOUNTS_PER_BATCH + 1);
    let err = LOGIC
        .create_policy_with_accounts(&mut rt, Address::ZERO, PolicyType::ALLOWLIST, accounts)
        .unwrap_err();
    assert_eq!(err, BasePrecompileError::revert(IPolicyRegistry::ZeroAddress {}));
}

#[test]
fn create_policy_with_accounts_blocklist_seeds_blocked_members() {
    let mut rt = initialized();
    let id = LOGIC
        .create_policy_with_accounts(&mut rt, ADMIN, PolicyType::BLOCKLIST, vec![ALICE, BOB])
        .unwrap();
    assert!(!is_authorized(&rt, id, ALICE));
    assert!(!is_authorized(&rt, id, BOB));
}

// --- two-step admin transfer ---

#[test]
fn admin_transfer_two_step() {
    let mut rt = initialized();
    let id = create_allowlist(&mut rt);
    LOGIC.stage_update_admin(&mut rt, id, NEW_ADMIN).unwrap();
    set_caller(&mut rt, NEW_ADMIN);
    LOGIC.finalize_update_admin(&mut rt, id).unwrap();
    LOGIC.update_allowlist(&mut rt, id, true, vec![ALICE]).unwrap();
    assert!(is_authorized(&rt, id, ALICE));
    assert_eq!(LOGIC.get_policy_admin(&rt, id).unwrap(), NEW_ADMIN);
}

#[test]
fn finalize_update_admin_unauthorized_reverts() {
    let mut rt = initialized();
    let id = create_allowlist(&mut rt);
    LOGIC.stage_update_admin(&mut rt, id, NEW_ADMIN).unwrap();
    set_caller(&mut rt, ALICE);
    let err = LOGIC.finalize_update_admin(&mut rt, id).unwrap_err();
    assert!(matches!(err, BasePrecompileError::Revert(_)));
}

#[test]
fn builtin_policies_reject_admin_mutations() {
    let mut rt = initialized();
    for policy_id in [Registry::ALWAYS_ALLOW_ID, Registry::ALWAYS_BLOCK_ID] {
        let err = LOGIC.stage_update_admin(&mut rt, policy_id, ALICE).unwrap_err();
        assert!(matches!(err, BasePrecompileError::Revert(_)));
    }
}

// --- read helpers for built-in / unknown / malformed IDs ---

#[test]
fn policy_exists_builtin_ids_always_return_true() {
    let rt = bare();
    assert!(LOGIC.policy_exists(&rt, Registry::ALWAYS_ALLOW_ID).unwrap());
    assert!(LOGIC.policy_exists(&rt, Registry::ALWAYS_BLOCK_ID).unwrap());
}

#[test]
fn get_policy_admin_builtin_ids_return_zero_address() {
    let rt = initialized();
    assert_eq!(LOGIC.get_policy_admin(&rt, Registry::ALWAYS_ALLOW_ID).unwrap(), Address::ZERO);
    assert_eq!(LOGIC.get_policy_admin(&rt, Registry::ALWAYS_BLOCK_ID).unwrap(), Address::ZERO);
}

#[test]
fn get_policy_admin_nonexistent_policy_returns_zero_address() {
    let rt = initialized();
    assert_eq!(LOGIC.get_policy_admin(&rt, 0xdeadbeef).unwrap(), Address::ZERO);
}

#[test]
fn pending_policy_admin_builtin_ids_return_zero_address() {
    let rt = initialized();
    assert_eq!(LOGIC.pending_policy_admin(&rt, Registry::ALWAYS_ALLOW_ID).unwrap(), Address::ZERO);
    assert_eq!(LOGIC.pending_policy_admin(&rt, Registry::ALWAYS_BLOCK_ID).unwrap(), Address::ZERO);
}

#[test]
fn pending_policy_admin_builtin_ids_short_circuit_staged_slot() {
    let mut rt = initialized();
    for policy_id in [Registry::ALWAYS_ALLOW_ID, Registry::ALWAYS_BLOCK_ID] {
        rt.pending_admins.insert(policy_id, NEW_ADMIN);
        assert_eq!(
            LOGIC.pending_policy_admin(&rt, policy_id).unwrap(),
            Address::ZERO,
            "built-in policy {policy_id} must ignore a staged pending slot"
        );
    }
}

#[test]
fn pending_policy_admin_counter_one_blocklist_reads_staged_slot() {
    // BLOCKLIST counter=1 is not ALWAYS_BLOCK_ID, which is ALLOWLIST counter=1.
    let counter_one_blocklist = Registry::make_id(PolicyType::BLOCKLIST as u8, 1);
    assert_ne!(counter_one_blocklist, Registry::ALWAYS_BLOCK_ID);
    let mut rt = initialized();
    rt.pending_admins.insert(counter_one_blocklist, NEW_ADMIN);
    assert_eq!(LOGIC.pending_policy_admin(&rt, counter_one_blocklist).unwrap(), NEW_ADMIN);
}

#[test]
fn pending_policy_admin_unknown_id_returns_zero_address() {
    let rt = initialized();
    assert_eq!(LOGIC.pending_policy_admin(&rt, 0xdeadbeef).unwrap(), Address::ZERO);
}

#[test]
fn pending_policy_admin_nonexistent_well_formed_policy_returns_zero_address() {
    let rt = initialized();
    let nonexistent = Registry::make_id(0, 999);
    assert_eq!(LOGIC.pending_policy_admin(&rt, nonexistent).unwrap(), Address::ZERO);
}
