use core::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use base_proof_primitives::{ProofResult, ProverBackend};
use base_proof_tee_nitro_enclave::{EnclaveClient, Oracle};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::{AfterProveReport, NitroHostError};

/// TEE proof backend that dispatches to a Nitro Enclave via [`EnclaveClient`].
pub struct NitroBackend {
    enclave_client: Arc<EnclaveClient>,
    enclave_index: usize,
    stats_cancel: CancellationToken,
    stats_inflight: Arc<Semaphore>,
}

impl fmt::Debug for NitroBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NitroBackend").finish_non_exhaustive()
    }
}

impl NitroBackend {
    /// Create a new backend dispatching proofs to the given enclave.
    pub fn new(enclave_client: Arc<EnclaveClient>) -> Self {
        Self {
            enclave_client,
            enclave_index: 0,
            stats_cancel: CancellationToken::new(),
            stats_inflight: Arc::new(Semaphore::new(1)),
        }
    }

    /// Configure the enclave index and shutdown token used for post-prove stats reporting.
    #[must_use]
    pub fn with_stats_context(
        mut self,
        enclave_index: usize,
        stats_cancel: CancellationToken,
    ) -> Self {
        self.enclave_index = enclave_index;
        self.stats_cancel = stats_cancel;
        self
    }
}

#[async_trait]
impl ProverBackend for NitroBackend {
    type Oracle = Oracle;
    type Error = NitroHostError;

    fn create_oracle(&self) -> Oracle {
        Oracle::empty()
    }

    fn prover_label(&self) -> &'static str {
        base_proof_host::Metrics::PROVER_NITRO
    }

    async fn prove(&self, witness: Oracle) -> Result<ProofResult, NitroHostError> {
        let preimages = witness.into_preimages().map_err(NitroHostError::Enclave)?;
        #[cfg(feature = "metrics")]
        base_proof_host::Metrics::witness_size_bytes(base_proof_host::Metrics::PROVER_NITRO)
            .record(preimages.iter().map(|(_, value)| value.len()).sum::<usize>() as f64);
        let mut report = AfterProveReport::new(
            self.enclave_index,
            Arc::clone(&self.enclave_client),
            self.stats_cancel.clone(),
            Arc::clone(&self.stats_inflight),
        );
        let result = self.enclave_client.prove(preimages).await?;
        report.mark_succeeded();
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use base_proof_preimage::{PreimageKey, PreimageKeyType, WitnessOracle};
    use base_proof_tee_nitro_enclave::Server;

    use super::*;

    #[tokio::test]
    async fn into_preimages_extracts_all_entries() {
        let oracle = Oracle::empty();

        let key = PreimageKey::new([2u8; 32], PreimageKeyType::Local);
        oracle.insert_preimage(key, b"hello").unwrap();

        let preimages = oracle.into_preimages().unwrap();
        assert_eq!(preimages.len(), 1);
        assert_eq!(preimages[0], (key, b"hello".to_vec()));
    }

    #[tokio::test]
    async fn backend_create_oracle_returns_empty() {
        let server = Arc::new(Server::new_local().unwrap());
        let enclave_client = Arc::new(EnclaveClient::in_process(server));
        let backend = NitroBackend::new(enclave_client);

        let oracle = backend.create_oracle();
        let preimages = oracle.into_preimages().unwrap();
        assert!(preimages.is_empty());
    }
}
