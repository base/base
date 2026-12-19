//! Policy registry golden cases shared by the V1, V2, and V3 Policy golden binaries.
//!
//! Every case drives the real `PolicyRegistryStorage::dispatch` entry for the suite's upgrade over
//! a `HashMapStorageProvider` configured with that upgrade's production storage features. Each
//! case asserts:
//!   1. exact returned ABI bytes (or the typed revert),
//!   2. resulting registry state,
//!   3. emitted events, and
//!   4. where pinned, a keccak storage hash of the registry's events and sorted storage, scoped to
//!      the registry address so it is independent of activation-registry scaffolding.
//!
//! Write ops require the `PolicyRegistry` activation feature, which `Suite::fresh` activates. Read
//! ops bypass activation. Custom policy IDs encode `(type << 56) | counter`, with the shared
//! counter starting at 2 because the built-ins `ALWAYS_ALLOW` and `ALWAYS_BLOCK` take 0 and 1.
//!
//! Each binary pins its own `Roots` and registers these cases with `policy_golden_tests!`, so it
//! keeps its original top-level test names.
use alloy_primitives::{Address, B256, Bytes, LogData, U256, keccak256};
use alloy_sol_types::{SolCall, SolError, SolEvent};
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    ActivationAdminConfig, ActivationFeature, ActivationRegistryStorage, IPolicyRegistry,
    IPolicyRegistry::PolicyType, PolicyRegistryStorage, UpgradeGatedStorageFeatures,
};
use base_precompile_storage::{HashMapStorageProvider, StorageCtx};

use crate::common::{
    ACTIVATION_ADMIN, ADMIN, ALICE, BOB, CHAIN_ID, bless_or_assert_gas, bless_or_assert_root,
};

pub struct Suite {
    pub upgrade: BaseUpgrade,
    pub roots: Roots,
}

const ADMIN2: Address = Address::repeat_byte(0xA2);
pub const OUTSIDER: Address = Address::repeat_byte(0x0F);
/// First custom BLOCKLIST id in a fresh registry: `(0 << 56) | 2`.
pub const BLOCKLIST_ID: u64 = 2;
/// First custom ALLOWLIST id in a fresh registry: `(1 << 56) | 2`.
pub const ALLOWLIST_ID: u64 = (1u64 << 56) | 2;

/// Storage hashes each binary pins for its own fork.
pub struct Roots {
    pub create_allowlist: B256,
    pub create_blocklist: B256,
    pub create_with_accounts: B256,
    pub create_with_accounts_blocklist: B256,
    pub renounce_admin: B256,
    pub stage_finalize_admin: B256,
    pub update_allowlist: B256,
    pub update_allowlist_remove: B256,
    pub update_blocklist: B256,
}

/// Registers shared Policy cases as top-level tests named after their `Suite` methods.
#[macro_export]
macro_rules! policy_golden_tests {
    (shared, $suite:expr) => {
        $crate::policy_golden_tests!($suite;
            dispatch_reverts_before_beryl,
            golden_is_authorized_empty_policies,
            golden_reads_for_nonexistent_and_builtins,
            golden_create_blocklist,
            golden_create_allowlist,
            golden_create_reverts_zero_admin,
            golden_create_with_accounts,
            golden_create_with_accounts_reverts_batch_too_large,
            golden_create_with_accounts_blocklist,
            golden_update_allowlist,
            golden_update_allowlist_remove,
            golden_update_blocklist,
            golden_update_allowlist_reverts_incompatible_type,
            golden_update_blocklist_reverts_incompatible_type,
            golden_update_allowlist_reverts_unauthorized,
            golden_update_allowlist_reverts_policy_not_found,
            golden_update_blocklist_reverts_batch_too_large,
            golden_stage_and_finalize_update_admin,
            golden_stage_update_admin_reverts_unauthorized,
            golden_finalize_reverts_no_pending,
            golden_finalize_reverts_unauthorized,
            golden_renounce_admin,
            golden_renounce_admin_reverts_unauthorized,
            golden_reverts_nonzero_value,
            golden_write_reverts_when_not_activated,
            golden_gas_footprints,
        );
    };
    ($suite:expr; $($case:ident),+ $(,)?) => {
        $(
            #[test]
            fn $case() {
                $suite.$case();
            }
        )+
    };
}

/// The policy registry precompile's singleton address.
pub const fn registry() -> Address {
    PolicyRegistryStorage::ADDRESS
}

/// Activates the `PolicyRegistry` feature so write ops are permitted.
pub fn activate(storage: &mut HashMapStorageProvider) {
    storage.set_caller(ACTIVATION_ADMIN);
    StorageCtx::enter(storage, |ctx| {
        ActivationRegistryStorage::new(ctx)
            .activate(
                ActivationFeature::PolicyRegistry.id(),
                ActivationAdminConfig::static_fallback(Some(ACTIVATION_ADMIN)),
            )
            .unwrap();
    });
}

/// Deterministic keccak hash of the per-case snapshot, scoped to the registry address: its emitted
/// events (topics + data) followed by its sorted `(slot, value)` storage entries. Scoping excludes
/// activation-registry scaffolding, so the pin captures only the registry's own effect.
pub fn hash_state(storage: HashMapStorageProvider) -> B256 {
    let mut buf = Vec::new();
    let events: Vec<LogData> = storage.get_events(registry()).clone();
    for log in &events {
        for topic in log.topics() {
            buf.extend_from_slice(topic.as_slice());
        }
        buf.extend_from_slice(&log.data);
    }
    let mut triples: Vec<(Address, U256, U256)> =
        storage.into_storage().filter(|(a, _, _)| *a == registry()).collect();
    triples.sort();
    for (_addr, slot, value) in triples {
        buf.extend_from_slice(&slot.to_be_bytes::<32>());
        buf.extend_from_slice(&value.to_be_bytes::<32>());
    }
    keccak256(&buf)
}

/// Asserts the storage hash, or prints it under `BLESS_GOLDEN` for (re)pinning.
#[track_caller]
pub fn assert_root(label: &str, storage: HashMapStorageProvider, expected: B256) {
    bless_or_assert_root(label, hash_state(storage), expected);
}

impl Suite {
    /// A fresh provider with the policy registry activated.
    pub fn fresh(&self) -> HashMapStorageProvider {
        let mut storage = HashMapStorageProvider::new_with_storage_features(
            CHAIN_ID,
            UpgradeGatedStorageFeatures::from_upgrade(self.upgrade),
        );
        activate(&mut storage);
        storage
    }

    /// Drives one registry call through `dispatch`, returning `(is_revert, bytes)`.
    pub fn call_policy(
        &self,
        storage: &mut HashMapStorageProvider,
        caller: Address,
        calldata: Vec<u8>,
    ) -> (bool, Bytes) {
        storage.set_caller(caller);
        StorageCtx::enter(storage, |ctx| {
            PolicyRegistryStorage::new(ctx).dispatch(ctx, &calldata, self.upgrade)
        })
        .map(|out| (out.is_revert(), out.bytes))
        .expect("dispatch must not fatally error")
    }

    /// Creates a policy and returns its decoded id.
    pub fn create(
        &self,
        storage: &mut HashMapStorageProvider,
        caller: Address,
        admin: Address,
        policy_type: PolicyType,
    ) -> u64 {
        let (rev, bytes) = self.call_policy(
            storage,
            caller,
            IPolicyRegistry::createPolicyCall { admin, policyType: policy_type }.abi_encode(),
        );
        assert!(!rev, "createPolicy reverted");
        IPolicyRegistry::createPolicyCall::abi_decode_returns(&bytes).unwrap()
    }

    /// Reads `isAuthorized(policy_id, account)`.
    pub fn is_authorized(
        &self,
        storage: &mut HashMapStorageProvider,
        policy_id: u64,
        account: Address,
    ) -> bool {
        let (rev, bytes) = self.call_policy(
            storage,
            OUTSIDER,
            IPolicyRegistry::isAuthorizedCall { policyId: policy_id, account }.abi_encode(),
        );
        assert!(!rev);
        IPolicyRegistry::isAuthorizedCall::abi_decode_returns(&bytes).unwrap()
    }

    pub fn dispatch_reverts_before_beryl(&self) {
        let mut s = self.fresh();
        let calldata =
            IPolicyRegistry::isAuthorizedCall { policyId: 0, account: ALICE }.abi_encode();
        s.set_caller(ALICE);
        let (rev, bytes) = StorageCtx::enter(&mut s, |ctx| {
            PolicyRegistryStorage::new(ctx).dispatch(ctx, &calldata, BaseUpgrade::Azul)
        })
        .map(|out| (out.is_revert(), out.bytes))
        .expect("dispatch must not fatally error");
        assert!(rev);
        assert!(bytes.is_empty());
    }

    pub fn golden_is_authorized_empty_policies(&self) {
        let mut s = self.fresh();
        // Empty BLOCKLIST authorizes everyone; empty ALLOWLIST rejects everyone.
        let block = self.create(&mut s, ADMIN, ADMIN, PolicyType::BLOCKLIST);
        let allow = self.create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
        assert!(self.is_authorized(&mut s, block, ALICE));
        assert!(!self.is_authorized(&mut s, allow, ALICE));
    }

    pub fn golden_reads_for_nonexistent_and_builtins(&self) {
        let mut s = self.fresh();
        // policyExists: false for unknown custom id, true for built-ins.
        let (_, bytes) = self.call_policy(
            &mut s,
            OUTSIDER,
            IPolicyRegistry::policyExistsCall { policyId: 999 }.abi_encode(),
        );
        assert_eq!(
            bytes,
            Bytes::from(IPolicyRegistry::policyExistsCall::abi_encode_returns(&false))
        );
        let (_, bytes) = self.call_policy(
            &mut s,
            OUTSIDER,
            IPolicyRegistry::policyExistsCall { policyId: PolicyRegistryStorage::ALWAYS_ALLOW_ID }
                .abi_encode(),
        );
        assert_eq!(
            bytes,
            Bytes::from(IPolicyRegistry::policyExistsCall::abi_encode_returns(&true))
        );
        // policyAdmin / pendingPolicyAdmin: zero for nonexistent, never revert.
        let (_, bytes) = self.call_policy(
            &mut s,
            OUTSIDER,
            IPolicyRegistry::policyAdminCall { policyId: 999 }.abi_encode(),
        );
        assert_eq!(
            bytes,
            Bytes::from(IPolicyRegistry::policyAdminCall::abi_encode_returns(&Address::ZERO))
        );
        let (_, bytes) = self.call_policy(
            &mut s,
            OUTSIDER,
            IPolicyRegistry::pendingPolicyAdminCall { policyId: 999 }.abi_encode(),
        );
        assert_eq!(
            bytes,
            Bytes::from(IPolicyRegistry::pendingPolicyAdminCall::abi_encode_returns(
                &Address::ZERO
            ))
        );
    }

    // createPolicy

    pub fn golden_create_blocklist(&self) {
        let mut s = self.fresh();
        let (rev, bytes) = self.call_policy(
            &mut s,
            ADMIN,
            IPolicyRegistry::createPolicyCall { admin: ADMIN, policyType: PolicyType::BLOCKLIST }
                .abi_encode(),
        );
        assert!(!rev);
        assert_eq!(
            bytes,
            Bytes::from(IPolicyRegistry::createPolicyCall::abi_encode_returns(&BLOCKLIST_ID))
        );
        let (_, exists) = self.call_policy(
            &mut s,
            OUTSIDER,
            IPolicyRegistry::policyExistsCall { policyId: BLOCKLIST_ID }.abi_encode(),
        );
        assert_eq!(
            exists,
            Bytes::from(IPolicyRegistry::policyExistsCall::abi_encode_returns(&true))
        );
        // createPolicy emits PolicyCreated then PolicyAdminUpdated (0 -> admin).
        let events = s.get_events(registry());
        assert_eq!(
            events[events.len() - 2].topics()[0],
            IPolicyRegistry::PolicyCreated::SIGNATURE_HASH
        );
        assert_eq!(
            events[events.len() - 1].topics()[0],
            IPolicyRegistry::PolicyAdminUpdated::SIGNATURE_HASH
        );
        assert_root("create_blocklist", s, self.roots.create_blocklist);
    }

    pub fn golden_create_allowlist(&self) {
        let mut s = self.fresh();
        let (rev, bytes) = self.call_policy(
            &mut s,
            ADMIN,
            IPolicyRegistry::createPolicyCall { admin: ADMIN, policyType: PolicyType::ALLOWLIST }
                .abi_encode(),
        );
        assert!(!rev);
        assert_eq!(
            bytes,
            Bytes::from(IPolicyRegistry::createPolicyCall::abi_encode_returns(&ALLOWLIST_ID))
        );
        let (_, admin) = self.call_policy(
            &mut s,
            OUTSIDER,
            IPolicyRegistry::policyAdminCall { policyId: ALLOWLIST_ID }.abi_encode(),
        );
        assert_eq!(
            admin,
            Bytes::from(IPolicyRegistry::policyAdminCall::abi_encode_returns(&ADMIN))
        );
        let events = s.get_events(registry());
        assert_eq!(
            events[events.len() - 2].topics()[0],
            IPolicyRegistry::PolicyCreated::SIGNATURE_HASH
        );
        assert_eq!(
            events[events.len() - 1].topics()[0],
            IPolicyRegistry::PolicyAdminUpdated::SIGNATURE_HASH
        );
        assert_root("create_allowlist", s, self.roots.create_allowlist);
    }

    pub fn golden_create_reverts_zero_admin(&self) {
        let mut s = self.fresh();
        let (rev, bytes) = self.call_policy(
            &mut s,
            ADMIN,
            IPolicyRegistry::createPolicyCall {
                admin: Address::ZERO,
                policyType: PolicyType::BLOCKLIST,
            }
            .abi_encode(),
        );
        assert!(rev);
        assert_eq!(bytes, Bytes::from(IPolicyRegistry::ZeroAddress {}.abi_encode()));
    }

    pub fn golden_create_with_accounts(&self) {
        let mut s = self.fresh();
        let (rev, bytes) = self.call_policy(
            &mut s,
            ADMIN,
            IPolicyRegistry::createPolicyWithAccountsCall {
                admin: ADMIN,
                policyType: PolicyType::ALLOWLIST,
                accounts: vec![ALICE, BOB],
            }
            .abi_encode(),
        );
        assert!(!rev);
        let id = IPolicyRegistry::createPolicyWithAccountsCall::abi_decode_returns(&bytes).unwrap();
        assert_eq!(id, ALLOWLIST_ID);
        assert!(self.is_authorized(&mut s, id, ALICE));
        assert!(self.is_authorized(&mut s, id, BOB));
        assert!(!self.is_authorized(&mut s, id, OUTSIDER));
        assert_eq!(
            s.get_events(registry()).last().unwrap().topics()[0],
            IPolicyRegistry::AllowlistUpdated::SIGNATURE_HASH
        );
        assert_root("create_with_accounts", s, self.roots.create_with_accounts);
    }

    pub fn golden_create_with_accounts_reverts_batch_too_large(&self) {
        let mut s = self.fresh();
        let (rev, bytes) = self.call_policy(
            &mut s,
            ADMIN,
            IPolicyRegistry::createPolicyWithAccountsCall {
                admin: ADMIN,
                policyType: PolicyType::ALLOWLIST,
                accounts: vec![ALICE; 65],
            }
            .abi_encode(),
        );
        assert!(rev);
        assert_eq!(
            bytes,
            Bytes::from(
                IPolicyRegistry::BatchSizeTooLarge { maxBatchSize: U256::from(64) }.abi_encode()
            )
        );
    }

    pub fn golden_create_with_accounts_blocklist(&self) {
        let mut s = self.fresh();
        let (rev, bytes) = self.call_policy(
            &mut s,
            ADMIN,
            IPolicyRegistry::createPolicyWithAccountsCall {
                admin: ADMIN,
                policyType: PolicyType::BLOCKLIST,
                accounts: vec![ALICE],
            }
            .abi_encode(),
        );
        assert!(!rev);
        let id = IPolicyRegistry::createPolicyWithAccountsCall::abi_decode_returns(&bytes).unwrap();
        assert_eq!(id, BLOCKLIST_ID);
        // Blocked account rejected; everyone else authorized (empty-blocklist default).
        assert!(!self.is_authorized(&mut s, id, ALICE));
        assert!(self.is_authorized(&mut s, id, BOB));
        assert_eq!(
            s.get_events(registry()).last().unwrap().topics()[0],
            IPolicyRegistry::BlocklistUpdated::SIGNATURE_HASH
        );
        assert_root("create_with_accounts_blocklist", s, self.roots.create_with_accounts_blocklist);
    }

    // updateAllowlist / updateBlocklist

    pub fn golden_update_allowlist(&self) {
        let mut s = self.fresh();
        let id = self.create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
        // Add ALICE.
        let (rev, _) = self.call_policy(
            &mut s,
            ADMIN,
            IPolicyRegistry::updateAllowlistCall {
                policyId: id,
                allowed: true,
                accounts: vec![ALICE],
            }
            .abi_encode(),
        );
        assert!(!rev);
        assert!(self.is_authorized(&mut s, id, ALICE));
        assert!(!self.is_authorized(&mut s, id, BOB));
        assert_eq!(
            s.get_events(registry()).last().unwrap().topics()[0],
            IPolicyRegistry::AllowlistUpdated::SIGNATURE_HASH
        );
        assert_root("update_allowlist", s, self.roots.update_allowlist);
    }

    pub fn golden_update_allowlist_remove(&self) {
        let mut s = self.fresh();
        let id = self.create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
        // Add then remove ALICE (exercises the membership-delete path).
        let (rev, _) = self.call_policy(
            &mut s,
            ADMIN,
            IPolicyRegistry::updateAllowlistCall {
                policyId: id,
                allowed: true,
                accounts: vec![ALICE],
            }
            .abi_encode(),
        );
        assert!(!rev, "setup: add ALICE to allowlist must succeed");
        assert!(self.is_authorized(&mut s, id, ALICE));
        let (rev, _) = self.call_policy(
            &mut s,
            ADMIN,
            IPolicyRegistry::updateAllowlistCall {
                policyId: id,
                allowed: false,
                accounts: vec![ALICE],
            }
            .abi_encode(),
        );
        assert!(!rev);
        assert!(!self.is_authorized(&mut s, id, ALICE));
        assert_root("update_allowlist_remove", s, self.roots.update_allowlist_remove);
    }

    pub fn golden_update_blocklist(&self) {
        let mut s = self.fresh();
        let id = self.create(&mut s, ADMIN, ADMIN, PolicyType::BLOCKLIST);
        let (rev, _) = self.call_policy(
            &mut s,
            ADMIN,
            IPolicyRegistry::updateBlocklistCall {
                policyId: id,
                blocked: true,
                accounts: vec![ALICE],
            }
            .abi_encode(),
        );
        assert!(!rev);
        // Blocked account rejected; others still authorized (empty-blocklist default).
        assert!(!self.is_authorized(&mut s, id, ALICE));
        assert!(self.is_authorized(&mut s, id, BOB));
        assert_eq!(
            s.get_events(registry()).last().unwrap().topics()[0],
            IPolicyRegistry::BlocklistUpdated::SIGNATURE_HASH
        );
        assert_root("update_blocklist", s, self.roots.update_blocklist);
    }

    pub fn golden_update_allowlist_reverts_incompatible_type(&self) {
        let mut s = self.fresh();
        let id = self.create(&mut s, ADMIN, ADMIN, PolicyType::BLOCKLIST);
        let (rev, bytes) = self.call_policy(
            &mut s,
            ADMIN,
            IPolicyRegistry::updateAllowlistCall {
                policyId: id,
                allowed: true,
                accounts: vec![ALICE],
            }
            .abi_encode(),
        );
        assert!(rev);
        assert_eq!(bytes, Bytes::from(IPolicyRegistry::IncompatiblePolicyType {}.abi_encode()));
    }

    pub fn golden_update_blocklist_reverts_incompatible_type(&self) {
        let mut s = self.fresh();
        let id = self.create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
        let (rev, bytes) = self.call_policy(
            &mut s,
            ADMIN,
            IPolicyRegistry::updateBlocklistCall {
                policyId: id,
                blocked: true,
                accounts: vec![ALICE],
            }
            .abi_encode(),
        );
        assert!(rev);
        assert_eq!(bytes, Bytes::from(IPolicyRegistry::IncompatiblePolicyType {}.abi_encode()));
    }

    pub fn golden_update_allowlist_reverts_unauthorized(&self) {
        let mut s = self.fresh();
        let id = self.create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
        let (rev, bytes) = self.call_policy(
            &mut s,
            OUTSIDER,
            IPolicyRegistry::updateAllowlistCall {
                policyId: id,
                allowed: true,
                accounts: vec![ALICE],
            }
            .abi_encode(),
        );
        assert!(rev);
        assert_eq!(bytes, Bytes::from(IPolicyRegistry::Unauthorized {}.abi_encode()));
    }

    pub fn golden_update_allowlist_reverts_policy_not_found(&self) {
        let mut s = self.fresh();
        // A well-formed ALLOWLIST id that was never created.
        let ghost = (1u64 << 56) | 42;
        let (rev, bytes) = self.call_policy(
            &mut s,
            ADMIN,
            IPolicyRegistry::updateAllowlistCall {
                policyId: ghost,
                allowed: true,
                accounts: vec![ALICE],
            }
            .abi_encode(),
        );
        assert!(rev);
        assert_eq!(bytes, Bytes::from(IPolicyRegistry::PolicyNotFound {}.abi_encode()));
    }

    pub fn golden_update_blocklist_reverts_batch_too_large(&self) {
        let mut s = self.fresh();
        let id = self.create(&mut s, ADMIN, ADMIN, PolicyType::BLOCKLIST);
        let (rev, bytes) = self.call_policy(
            &mut s,
            ADMIN,
            IPolicyRegistry::updateBlocklistCall {
                policyId: id,
                blocked: true,
                accounts: vec![ALICE; 65],
            }
            .abi_encode(),
        );
        assert!(rev);
        assert_eq!(
            bytes,
            Bytes::from(
                IPolicyRegistry::BatchSizeTooLarge { maxBatchSize: U256::from(64) }.abi_encode()
            )
        );
    }

    // admin lifecycle (stage / finalize / renounce)

    pub fn golden_stage_and_finalize_update_admin(&self) {
        let mut s = self.fresh();
        let id = self.create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
        // Stage ADMIN2 as pending.
        let (rev, _) = self.call_policy(
            &mut s,
            ADMIN,
            IPolicyRegistry::stageUpdateAdminCall { policyId: id, newAdmin: ADMIN2 }.abi_encode(),
        );
        assert!(!rev);
        let (_, pending) = self.call_policy(
            &mut s,
            OUTSIDER,
            IPolicyRegistry::pendingPolicyAdminCall { policyId: id }.abi_encode(),
        );
        assert_eq!(
            pending,
            Bytes::from(IPolicyRegistry::pendingPolicyAdminCall::abi_encode_returns(&ADMIN2))
        );
        assert_eq!(
            s.get_events(registry()).last().unwrap().topics()[0],
            IPolicyRegistry::PolicyAdminStaged::SIGNATURE_HASH
        );
        // Finalize by the pending admin.
        let (rev, _) = self.call_policy(
            &mut s,
            ADMIN2,
            IPolicyRegistry::finalizeUpdateAdminCall { policyId: id }.abi_encode(),
        );
        assert!(!rev);
        let (_, admin) = self.call_policy(
            &mut s,
            OUTSIDER,
            IPolicyRegistry::policyAdminCall { policyId: id }.abi_encode(),
        );
        assert_eq!(
            admin,
            Bytes::from(IPolicyRegistry::policyAdminCall::abi_encode_returns(&ADMIN2))
        );
        assert_eq!(
            s.get_events(registry()).last().unwrap().topics()[0],
            IPolicyRegistry::PolicyAdminUpdated::SIGNATURE_HASH
        );
        assert_root("stage_finalize_admin", s, self.roots.stage_finalize_admin);
    }

    pub fn golden_stage_update_admin_reverts_unauthorized(&self) {
        let mut s = self.fresh();
        let id = self.create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
        let (rev, bytes) = self.call_policy(
            &mut s,
            OUTSIDER,
            IPolicyRegistry::stageUpdateAdminCall { policyId: id, newAdmin: ADMIN2 }.abi_encode(),
        );
        assert!(rev);
        assert_eq!(bytes, Bytes::from(IPolicyRegistry::Unauthorized {}.abi_encode()));
    }

    pub fn golden_finalize_reverts_no_pending(&self) {
        let mut s = self.fresh();
        let id = self.create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
        let (rev, bytes) = self.call_policy(
            &mut s,
            ADMIN,
            IPolicyRegistry::finalizeUpdateAdminCall { policyId: id }.abi_encode(),
        );
        assert!(rev);
        assert_eq!(bytes, Bytes::from(IPolicyRegistry::NoPendingAdmin {}.abi_encode()));
    }

    pub fn golden_finalize_reverts_unauthorized(&self) {
        let mut s = self.fresh();
        let id = self.create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
        let (rev, _) = self.call_policy(
            &mut s,
            ADMIN,
            IPolicyRegistry::stageUpdateAdminCall { policyId: id, newAdmin: ADMIN2 }.abi_encode(),
        );
        assert!(!rev, "setup: staging pending admin must succeed");
        // A caller who is neither admin nor the pending admin.
        let (rev, bytes) = self.call_policy(
            &mut s,
            OUTSIDER,
            IPolicyRegistry::finalizeUpdateAdminCall { policyId: id }.abi_encode(),
        );
        assert!(rev);
        assert_eq!(bytes, Bytes::from(IPolicyRegistry::Unauthorized {}.abi_encode()));
    }

    pub fn golden_renounce_admin(&self) {
        let mut s = self.fresh();
        let id = self.create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
        let (rev, _) = self.call_policy(
            &mut s,
            ADMIN,
            IPolicyRegistry::renounceAdminCall { policyId: id }.abi_encode(),
        );
        assert!(!rev);
        let (_, admin) = self.call_policy(
            &mut s,
            OUTSIDER,
            IPolicyRegistry::policyAdminCall { policyId: id }.abi_encode(),
        );
        assert_eq!(
            admin,
            Bytes::from(IPolicyRegistry::policyAdminCall::abi_encode_returns(&Address::ZERO))
        );
        assert_eq!(
            s.get_events(registry()).last().unwrap().topics()[0],
            IPolicyRegistry::PolicyAdminUpdated::SIGNATURE_HASH
        );
        assert_root("renounce_admin", s, self.roots.renounce_admin);
    }

    pub fn golden_renounce_admin_reverts_unauthorized(&self) {
        let mut s = self.fresh();
        let id = self.create(&mut s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
        let (rev, bytes) = self.call_policy(
            &mut s,
            OUTSIDER,
            IPolicyRegistry::renounceAdminCall { policyId: id }.abi_encode(),
        );
        assert!(rev);
        assert_eq!(bytes, Bytes::from(IPolicyRegistry::Unauthorized {}.abi_encode()));
    }

    // dispatch envelope

    pub fn golden_reverts_nonzero_value(&self) {
        let mut s = self.fresh();
        let calldata =
            IPolicyRegistry::isAuthorizedCall { policyId: 0, account: ALICE }.abi_encode();
        s.set_caller(ALICE);
        s.set_call_value(U256::ONE);
        let (rev, bytes) = StorageCtx::enter(&mut s, |ctx| {
            PolicyRegistryStorage::new(ctx).dispatch(ctx, &calldata, self.upgrade)
        })
        .map(|out| (out.is_revert(), out.bytes))
        .expect("dispatch must not fatally error");
        assert!(rev);
        assert_eq!(bytes, Bytes::from(IPolicyRegistry::NonPayable {}.abi_encode()));
    }

    pub fn golden_write_reverts_when_not_activated(&self) {
        // No activation: a write op must revert; a read op still works.
        let mut s = HashMapStorageProvider::new_with_storage_features(
            CHAIN_ID,
            UpgradeGatedStorageFeatures::from_upgrade(self.upgrade),
        );
        let (rev, _) = self.call_policy(
            &mut s,
            ADMIN,
            IPolicyRegistry::createPolicyCall { admin: ADMIN, policyType: PolicyType::ALLOWLIST }
                .abi_encode(),
        );
        assert!(rev);
        // Reads bypass the activation gate.
        let (rev, bytes) = self.call_policy(
            &mut s,
            OUTSIDER,
            IPolicyRegistry::isAuthorizedCall { policyId: 0, account: ALICE }.abi_encode(),
        );
        assert!(!rev);
        assert_eq!(
            bytes,
            Bytes::from(IPolicyRegistry::isAuthorizedCall::abi_encode_returns(&true))
        );
    }

    // gas: storage-access footprint per op

    /// Runs `calldata` as `caller` after `setup`, returning `(sload, sstore, keccak256)` counts.
    pub fn gas(
        &self,
        setup: impl FnOnce(&mut HashMapStorageProvider),
        caller: Address,
        calldata: Vec<u8>,
    ) -> (u64, u64, u64) {
        let mut s = self.fresh();
        setup(&mut s);
        s.set_caller(caller);
        s.reset_counters();
        StorageCtx::enter(&mut s, |ctx| {
            PolicyRegistryStorage::new(ctx).dispatch(ctx, &calldata, self.upgrade)
        })
        .expect("gas-footprint op must succeed");
        (s.counter_sload(), s.counter_sstore(), s.counter_keccak256())
    }

    pub fn golden_gas_footprints(&self) {
        let allow_id = ALLOWLIST_ID;
        let actual: Vec<(&str, (u64, u64, u64))> = vec![
            (
                "create_policy",
                self.gas(
                    |_s| {},
                    ADMIN,
                    IPolicyRegistry::createPolicyCall {
                        admin: ADMIN,
                        policyType: PolicyType::ALLOWLIST,
                    }
                    .abi_encode(),
                ),
            ),
            (
                "update_allowlist",
                self.gas(
                    |s| {
                        self.create(s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
                    },
                    ADMIN,
                    IPolicyRegistry::updateAllowlistCall {
                        policyId: allow_id,
                        allowed: true,
                        accounts: vec![ALICE],
                    }
                    .abi_encode(),
                ),
            ),
            (
                "is_authorized",
                self.gas(
                    |s| {
                        self.create(s, ADMIN, ADMIN, PolicyType::ALLOWLIST);
                    },
                    OUTSIDER,
                    IPolicyRegistry::isAuthorizedCall { policyId: allow_id, account: ALICE }
                        .abi_encode(),
                ),
            ),
        ];

        let expected: &[(&str, (u64, u64, u64))] = &[
            ("create_policy", (2, 5, 0)),
            ("update_allowlist", (2, 1, 0)),
            ("is_authorized", (1, 0, 0)),
        ];

        bless_or_assert_gas(&actual, expected);
    }
}
