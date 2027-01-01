//! Shared test utilities for the `base-proof-tee-nitro-host` crate.
//!
//! Registry responses remain mutable across health, latch, and proving checks.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use alloy_primitives::{Address, B256};
use base_proof_contracts::TEEProverRegistryClient;
use jsonrpsee::core::async_trait;
use tokio::sync::Notify;

type ValidityGate = (Arc<Notify>, Arc<Notify>);

/// Scripted reads for one registry method, shared across mock clones.
#[derive(Debug)]
pub struct RegistryReplies<T> {
    default: Result<T, &'static str>,
    overrides: HashMap<Address, Result<T, &'static str>>,
}

impl<T: Default> Default for RegistryReplies<T> {
    fn default() -> Self {
        Self { default: Ok(T::default()), overrides: HashMap::new() }
    }
}

impl<T: Copy> RegistryReplies<T> {
    fn reset(&mut self, reply: Result<T, &'static str>) {
        self.default = reply;
        self.overrides.clear();
    }

    fn get(&self, signer: Address) -> Result<T, base_proof_contracts::ContractError> {
        self.overrides
            .get(&signer)
            .copied()
            .unwrap_or(self.default)
            .map_err(|message| base_proof_contracts::ContractError::Validation(message.into()))
    }
}

/// In-memory mock of [`TEEProverRegistryClient`] for unit tests.
#[derive(Debug, Clone, Default)]
pub struct MockRegistry {
    validity: Arc<Mutex<RegistryReplies<bool>>>,
    image_hash: Arc<Mutex<RegistryReplies<B256>>>,
    image_hash_calls: Arc<Mutex<Vec<Address>>>,
    /// Number of times `is_valid_signer` has been called.
    pub call_count: Arc<AtomicUsize>,
    /// Whether image hash reads wait forever.
    pub image_hash_should_stall: Arc<AtomicBool>,
    validity_gate: Arc<Mutex<Option<ValidityGate>>>,
}

impl MockRegistry {
    /// Error returned by a failing signer validity read.
    pub const RPC_ERROR: &'static str = "mock RPC failure";

    /// Error returned by a failing image hash read.
    pub const IMAGE_HASH_RPC_ERROR: &'static str = "mock image hash RPC failure";

    /// Creates a new mock with the given initial validity and zero call count.
    pub fn new(valid: bool) -> Self {
        let registry = Self::default();
        registry.set_validity(Ok(valid));
        registry
    }

    /// Answer every validity check with `reply`, clearing per-signer overrides.
    pub fn set_validity(&self, reply: Result<bool, &'static str>) {
        self.validity.lock().unwrap().reset(reply);
    }

    /// Answer validity checks for `signer` with `reply`.
    pub fn set_signer_validity(&self, signer: Address, reply: Result<bool, &'static str>) {
        self.validity.lock().unwrap().overrides.insert(signer, reply);
    }

    /// Answer every image hash read with `reply`, clearing per-signer overrides.
    pub fn set_image_hash(&self, reply: Result<B256, &'static str>) {
        self.image_hash.lock().unwrap().reset(reply);
    }

    /// Answer image hash reads for `signer` with `reply`.
    pub fn set_signer_image_hash(&self, signer: Address, reply: Result<B256, &'static str>) {
        self.image_hash.lock().unwrap().overrides.insert(signer, reply);
    }

    /// Signers queried for their image hash, in call order.
    pub fn image_hash_calls(&self) -> Vec<Address> {
        self.image_hash_calls.lock().unwrap().clone()
    }

    /// Pause the next `is_valid_signer` call after notifying `entered` until `release` fires.
    pub fn set_validity_gate(&self, entered: Arc<Notify>, release: Arc<Notify>) {
        *self.validity_gate.lock().unwrap() = Some((entered, release));
    }
}

#[async_trait]
impl TEEProverRegistryClient for MockRegistry {
    fn address(&self) -> Address {
        Address::ZERO
    }

    async fn nitro_validator(&self) -> Result<Address, base_proof_contracts::ContractError> {
        unimplemented!()
    }

    async fn is_valid_signer(
        &self,
        signer: Address,
    ) -> Result<bool, base_proof_contracts::ContractError> {
        self.call_count.fetch_add(1, Ordering::Relaxed);
        let gate = self.validity_gate.lock().unwrap().take();
        if let Some((entered, release)) = gate {
            entered.notify_one();
            release.notified().await;
        }
        self.validity.lock().unwrap().get(signer)
    }

    async fn signer_image_hash(
        &self,
        signer: Address,
    ) -> Result<B256, base_proof_contracts::ContractError> {
        self.image_hash_calls.lock().unwrap().push(signer);
        if self.image_hash_should_stall.load(Ordering::Relaxed) {
            std::future::pending::<()>().await;
        }
        self.image_hash.lock().unwrap().get(signer)
    }

    async fn is_registered_signer(
        &self,
        _signer: Address,
    ) -> Result<bool, base_proof_contracts::ContractError> {
        unimplemented!()
    }

    async fn get_registered_signers(
        &self,
    ) -> Result<Vec<Address>, base_proof_contracts::ContractError> {
        unimplemented!()
    }
}
