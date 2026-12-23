//! Shared test fixtures for the registrar crate.

use alloy_primitives::Address;
use async_trait::async_trait;
use base_proof_contracts::TEEProverRegistryClient;
use hex_literal::hex;
use k256::ecdsa::SigningKey;

use crate::{CertManagerResolver, InstanceHealthStatus, ProverClient, ProverInstance, Result};

mod crl_server;
pub use crl_server::{CrlGate, CrlTestResponse, CrlTestServer};

mod nitro_pki;
pub use nitro_pki::{TestCrlOptions, TestCrlSigAlg, TestNitroPki};

mod nitro_fixtures;
pub use nitro_fixtures::{
    INTER1_EXPECTED_CRL_URL, INTER1_HEX, INTER2_EXPECTED_CRL_URL, INTER2_HEX, INTER3_HEX, LEAF_HEX,
    REAL_AWS_NITRO_ROOT_CRL_HEX, REAL_AWS_NITRO_ROOT_CRL_NEWER_HEX, ROOT_HEX, real_nitro_chain,
};

/// Well-known Hardhat / Anvil account #0 private key.
pub const HARDHAT_KEY_0: [u8; 32] =
    hex!("ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80");

/// Hardhat / Anvil account #1 private key.
pub const HARDHAT_KEY_1: [u8; 32] =
    hex!("59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d");

/// Hardhat / Anvil account #2 private key.
pub const HARDHAT_KEY_2: [u8; 32] =
    hex!("5de4111afa1a4b94908f83103eb1f1706367c2e68ca870fc3fb9a804cdab365a");

/// Prover instance endpoint #1 used in registrar tests.
pub const EP1: &str = "10.0.0.1:8000";

/// Prover instance endpoint #2 used in registrar tests.
pub const EP2: &str = "10.0.0.2:8000";

/// Prover instance endpoint #3 used in registrar tests.
pub const EP3: &str = "10.0.0.3:8000";

/// Placeholder registry contract address used in registrar test configs.
pub const TEST_REGISTRY_ADDRESS: Address = Address::repeat_byte(0x01);

/// Certificate-manager resolver that returns the same binding for every attempt, for tests that do
/// not model a registry upgrade.
#[derive(Debug, Clone)]
pub struct StaticCertManagerResolver<C>(pub C);

#[async_trait]
impl<C> CertManagerResolver<C> for StaticCertManagerResolver<C>
where
    C: Clone + Send + Sync + std::fmt::Debug,
{
    async fn resolve(&self, _registry: &dyn TEEProverRegistryClient) -> Result<C> {
        Ok(self.0.clone())
    }
}

/// Derives the uncompressed 65-byte public key from a private key.
pub fn public_key_from_private(private_key: &[u8; 32]) -> Vec<u8> {
    let signing_key = SigningKey::from_slice(private_key).unwrap();
    signing_key.verifying_key().to_encoded_point(false).as_bytes().to_vec()
}

/// Derives the signer address for a private key.
pub fn signer_from_private_key(private_key: &[u8; 32]) -> Address {
    ProverClient::derive_address(&public_key_from_private(private_key)).unwrap()
}

/// Builds a test [`ProverInstance`] with a deterministic instance id.
pub fn prover_instance(host_port: &str, health_status: InstanceHealthStatus) -> ProverInstance {
    ProverInstance {
        instance_id: format!("i-{host_port}"),
        endpoint: url::Url::parse(&format!("http://{host_port}")).unwrap(),
        health_status,
    }
}

/// Builds a healthy test [`ProverInstance`].
pub fn healthy_prover_instance(host_port: &str) -> ProverInstance {
    prover_instance(host_port, InstanceHealthStatus::Healthy)
}
