//! Shared test utilities for the `base-proof-tee-nitro-host` crate.
//!
//! Registry responses remain mutable across health, latch, and proving checks.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use alloy_primitives::{Address, B256};
use base_proof_contracts::TEEProverRegistryClient;
use jsonrpsee::core::async_trait;

/// In-memory mock of [`TEEProverRegistryClient`] for unit tests.
///
/// Tracks call counts and supports injecting failures via [`should_fail`](Self::should_fail).
#[derive(Debug, Clone, Default)]
pub struct MockRegistry {
    /// Whether `is_valid_signer` returns `true`.
    pub valid: Arc<AtomicBool>,
    /// Number of times `is_valid_signer` has been called.
    pub call_count: Arc<AtomicUsize>,
    /// When `true`, `is_valid_signer` returns a [`ContractError::Validation`] error.
    pub should_fail: Arc<AtomicBool>,
    /// Registered image hash returned for every signer.
    pub image_hash: Arc<Mutex<B256>>,
    /// Number of image hash reads.
    pub image_hash_call_count: Arc<AtomicUsize>,
    /// Whether image hash reads fail independently of validity reads.
    pub image_hash_should_fail: Arc<AtomicBool>,
    /// Whether image hash reads wait forever.
    pub image_hash_should_stall: Arc<AtomicBool>,
    /// Per-address validity map; addresses not in the map default to `false`.
    pub validity_map: Arc<Mutex<HashMap<Address, bool>>>,
    /// Per-address override; validity reads for any signer in this set return an error.
    pub fail_signers: Arc<Mutex<HashSet<Address>>>,
    /// Registered image hashes; missing entries read as zero.
    pub image_hashes: Arc<Mutex<HashMap<Address, B256>>>,
    /// Signers queried for their image hash, in call order.
    pub image_hash_calls: Arc<Mutex<Vec<Address>>>,
    /// Signers whose image hash reads fail independently of validity reads.
    pub image_hash_fail_signers: Arc<Mutex<HashSet<Address>>>,
}

impl MockRegistry {
    /// Creates a new mock with the given initial validity and zero call count.
    pub fn new(valid: bool) -> Self {
        Self { valid: Arc::new(AtomicBool::new(valid)), ..Default::default() }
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
        if self.should_fail.load(Ordering::Relaxed)
            || self.fail_signers.lock().unwrap().contains(&signer)
        {
            return Err(base_proof_contracts::ContractError::Validation("mock RPC failure".into()));
        }
        Ok(self
            .validity_map
            .lock()
            .unwrap()
            .get(&signer)
            .copied()
            .unwrap_or_else(|| self.valid.load(Ordering::Relaxed)))
    }

    async fn signer_image_hash(
        &self,
        signer: Address,
    ) -> Result<B256, base_proof_contracts::ContractError> {
        self.image_hash_call_count.fetch_add(1, Ordering::Relaxed);
        self.image_hash_calls.lock().unwrap().push(signer);
        if self.image_hash_should_stall.load(Ordering::Relaxed) {
            std::future::pending::<()>().await;
        }
        if self.image_hash_should_fail.load(Ordering::Relaxed)
            || self.image_hash_fail_signers.lock().unwrap().contains(&signer)
        {
            return Err(base_proof_contracts::ContractError::Validation(
                "mock image hash RPC failure".into(),
            ));
        }
        Ok(self
            .image_hashes
            .lock()
            .unwrap()
            .get(&signer)
            .copied()
            .unwrap_or_else(|| *self.image_hash.lock().unwrap()))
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
