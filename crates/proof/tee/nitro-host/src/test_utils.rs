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
    /// Replace all replies, including any previous signer overrides.
    pub fn reset(&mut self, reply: Result<T, &'static str>) {
        self.default = reply;
        self.overrides.clear();
    }

    /// Set a single signer's response.
    pub fn set(&mut self, signer: Address, reply: Result<T, &'static str>) {
        self.overrides.insert(signer, reply);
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
    /// Responses for signer validity checks.
    pub validity: Arc<Mutex<RegistryReplies<bool>>>,
    /// Responses for registered image hash checks.
    pub image_hash: Arc<Mutex<RegistryReplies<B256>>>,
    /// Number of times `is_valid_signer` has been called.
    pub call_count: Arc<AtomicUsize>,
    /// Whether image hash reads wait forever.
    pub image_hash_should_stall: Arc<AtomicBool>,
    /// Signers queried for their image hash, in call order.
    pub image_hash_calls: Arc<Mutex<Vec<Address>>>,
}

impl MockRegistry {
    /// Creates a new mock with the given initial validity and zero call count.
    pub fn new(valid: bool) -> Self {
        let registry = Self::default();
        registry.validity.lock().unwrap().reset(Ok(valid));
        registry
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
