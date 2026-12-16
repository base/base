//! Policy registry cases run through the production dispatch path for the chosen upgrade.
use alloy_primitives::{Address, B256, Bytes, LogData, U256, b256, keccak256};
use alloy_sol_types::{SolCall, SolError, SolEvent};
use base_common_genesis::BaseUpgrade;
use base_common_precompiles::{
    ActivationAdminConfig, ActivationFeature, ActivationRegistryStorage, IPolicyRegistry,
    IPolicyRegistry::PolicyType, PolicyRegistryStorage, UpgradeGatedStorageFeatures,
};
use base_precompile_storage::{HashMapStorageProvider, StorageCtx};

use crate::common::{ACTIVATION_ADMIN, ADMIN, ALICE, BOB, CHAIN_ID, bless_or_assert_root};

pub struct Suite {
    pub upgrade: BaseUpgrade,
    pub roots: Roots,
}

const ADMIN2: Address = Address::repeat_byte(0xA2);
pub const OUTSIDER: Address = Address::repeat_byte(0x0F);
pub const BLOCKLIST_ID: u64 = 2;
pub const ALLOWLIST_ID: u64 = (1u64 << 56) | 2;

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
}

pub const V1_ROOTS: Roots = Roots {
    create_allowlist: b256!("d3897ed8f0dd86ed6a036e2c1386e43d3a54adfc3cf79a05bdd69fbabcdf402f"),
    create_blocklist: b256!("5ff0dab60b6daec34cbc6135f09097ddbbe31c6f662d4cdd9c6c4c7b5a589556"),
    create_with_accounts: b256!("5d5964977121364f0c16ef145e1edcafe296cfed6e5a932506cb10a35fa969c1"),
    create_with_accounts_blocklist: b256!(
        "a7935cb41217a504a2ca9bd9517aebaaef9d54fe58f685bd569a590749f3d569"
    ),
    renounce_admin: b256!("5d31ed7e17637df947521d71d43d5d9b93e75b070e6ffeee6e442ac9a2ce0e5b"),
    stage_finalize_admin: b256!("8af193788c98e688ce3bb069b241f1fea51bd8dc6d9aa95995bcd956071a111d"),
    update_allowlist: b256!("ae7e56989c3a1dab0b1de0b272dad0381a62414917d9fd82541f35764087748e"),
    update_allowlist_remove: b256!(
        "26874cf1f9e3b7a06e33cc25b500e0fe8fc03c084bb2d6eee390e6adb5cb879d"
    ),
    update_blocklist: b256!("a7935cb41217a504a2ca9bd9517aebaaef9d54fe58f685bd569a590749f3d569"),
};
