/// Enclave server — manages keys, attestation, signing, and proof execution.
use std::sync::LazyLock;

use alloy_primitives::{Address, B256, Bytes, keccak256, map::HashMap};
use alloy_signer_local::PrivateKeySigner;
use base_common_chains::ChainConfig;
use base_common_evm::BaseEvmFactory;
use base_common_genesis::RollupConfig;
use base_proof::{BootInfo, IntermediateRootSampler};
use base_proof_client::Prologue;
use base_proof_preimage::PreimageKey;
use base_proof_primitives::{PerChainConfig, ProofJournal, ProofResult, Proposal};
use k256::elliptic_curve::zeroize::Zeroizing;
use rand_08::rngs::OsRng;
use tracing::info;

use crate::{
    Ecdsa, NsmSession, ProofOracle, Signing,
    error::{NitroError, NsmError, Result},
};

/// Environment variable for setting the signer key in local mode.
const SIGNER_KEY_ENV_VAR: &str = "BASE_ENCLAVE_SIGNER_KEY";

/// PCR0 is a SHA-384 hash (48 bytes) per the AWS Nitro Enclaves specification.
const PCR0_LENGTH: usize = 48;

/// Per-chain config hashes derived from [`ChainConfig::all`] at first access.
///
/// Each entry is `keccak256(PerChainConfig::marshal_binary())` with defaults applied.
/// Chains that lack a `system_config` in their rollup config are skipped.
static CONFIG_HASHES: LazyLock<HashMap<u64, B256>> = LazyLock::new(|| {
    let mut map = HashMap::default();
    for cfg in ChainConfig::all() {
        let rollup = RollupConfig::from(cfg);
        if let Some(mut per_chain) = PerChainConfig::from_rollup_config(&rollup) {
            per_chain.force_defaults();
            map.insert(cfg.chain_id, per_chain.hash());
        }
    }
    map
});

/// Look up the config hash for a supported chain.
fn config_hash_for_chain(chain_id: u64) -> Result<B256> {
    CONFIG_HASHES.get(&chain_id).copied().ok_or(NitroError::UnsupportedChain(chain_id))
}

/// The enclave server.
///
/// Manages cryptographic keys and attestation for the enclave.
/// Supports both Nitro Enclave mode (with NSM) and local mode (for development).
#[derive(Debug)]
pub struct Server {
    /// PCR0 measurement (empty in local mode).
    pcr0: Vec<u8>,
    /// ECDSA signing key.
    signer_key: PrivateKeySigner,
    /// TEE image hash (keccak256 of PCR0 in enclave mode, zero in local mode).
    tee_image_hash: B256,
}

impl Server {
    /// Create a new server instance that requires NSM.
    ///
    /// Reads PCR0, keccak256-hashes it to derive `tee_image_hash`, and uses the
    /// hardware RNG for key generation. Returns an error if NSM is unavailable.
    pub fn new() -> Result<Self> {
        let session = NsmSession::open()?.ok_or_else(|| {
            NsmError::SessionOpen("NSM device unavailable; cannot run in enclave mode".into())
        })?;
        Self::new_enclave(&session)
    }

    /// Create a new server from an existing NSM session.
    pub fn new_enclave(session: &NsmSession) -> Result<Self> {
        let pcr0 = session.describe_pcr0()?;
        if pcr0.len() != PCR0_LENGTH {
            return Err(NsmError::DescribePcr(format!(
                "unexpected PCR0 length {}, expected {PCR0_LENGTH}",
                pcr0.len()
            ))
            .into());
        }

        let tee_image_hash = keccak256(&pcr0);

        let signer_key = Self::generate_key_from_entropy(|buf| session.fill_random(buf))?;

        Ok(Self { pcr0, signer_key, tee_image_hash })
    }

    /// Create a new server instance in local mode for development.
    ///
    /// Uses the OS RNG and sets `tee_image_hash` to zero. Optionally reads a
    /// signer key from the `BASE_ENCLAVE_SIGNER_KEY` environment variable.
    pub fn new_local() -> Result<Self> {
        let signer_key = match std::env::var(SIGNER_KEY_ENV_VAR) {
            Ok(hex_key) => {
                info!("using signer key from environment variable");
                Ecdsa::from_hex(&hex_key)?
            }
            Err(_) => Ecdsa::generate(&mut OsRng)?,
        };

        Ok(Self { pcr0: Vec::new(), signer_key, tee_image_hash: B256::ZERO })
    }

    /// Generate an ECDSA signing key strictly from the provided hardware entropy source.
    ///
    /// Uses rejection sampling for secp256k1 scalars and zeroizes the raw key buffer before
    /// returning. Fails closed if the entropy source errors or fails to yield a valid scalar.
    fn generate_key_from_entropy(
        mut fill_32: impl FnMut(&mut [u8; 32]) -> Result<()>,
    ) -> Result<PrivateKeySigner> {
        const MAX_KEYGEN_ATTEMPTS: usize = 16;

        let mut key_bytes = Zeroizing::new([0u8; 32]);
        for _ in 0..MAX_KEYGEN_ATTEMPTS {
            fill_32(&mut key_bytes)?;
            if let Ok(key) = Ecdsa::from_bytes(key_bytes.as_slice()) {
                return Ok(key);
            }
        }

        Err(NsmError::Random("failed to derive valid secp256k1 key from NSM entropy".into()).into())
    }

    /// Check if the server is running in local mode.
    #[must_use]
    pub const fn is_local_mode(&self) -> bool {
        self.pcr0.is_empty()
    }

    /// Get the signer's public key as a 65-byte uncompressed EC point.
    #[must_use]
    pub fn signer_public_key(&self) -> Vec<u8> {
        Ecdsa::public_key_bytes(&self.signer_key)
    }

    /// Get the signer's Ethereum address.
    #[must_use]
    pub const fn signer_address(&self) -> Address {
        self.signer_key.address()
    }

    /// Get an attestation document containing the signer's public key.
    ///
    /// Optional `user_data` and `nonce` bind the attestation to a specific request.
    pub fn signer_attestation(
        &self,
        user_data: Option<Vec<u8>>,
        nonce: Option<Vec<u8>>,
    ) -> Result<Vec<u8>> {
        let session = NsmSession::open()?
            .ok_or_else(|| NsmError::SessionOpen("NSM not available".to_string()))?;
        let public_key = self.signer_public_key();
        session.get_attestation(public_key, user_data, nonce)
    }

    /// Run the proof-client pipeline for the given preimages and sign one aggregate proposal
    /// covering the whole range, committing to the roots sampled at the game's intermediate
    /// block interval.
    ///
    /// Fails without signing if the pipeline read a non-local preimage the witness lacks.
    pub async fn prove(
        &self,
        preimages: impl IntoIterator<Item = (PreimageKey, Vec<u8>)>,
    ) -> Result<ProofResult> {
        let (journal, l1_origin_number) =
            ProofOracle::run(preimages, |oracle| self.execute(oracle)).await?;

        let signature = Signing::sign(&self.signer_key, &journal.encode())?;

        let aggregate_proposal = Proposal {
            output_root: journal.output_root,
            signature: Bytes::from(signature.to_vec()),
            l1_origin_hash: journal.l1_origin_hash,
            l1_origin_number,
            l2_block_number: journal.ending_l2_block,
            prev_output_root: journal.prev_output_root,
            config_hash: journal.config_hash,
            schedule_id: journal.schedule_id,
        };

        Ok(ProofResult::Tee {
            aggregate_proposal,
            intermediate_roots: journal.intermediate_roots,
            tee_signer: self.signer_address(),
        })
    }

    /// Run the proof-client pipeline and return the journal to sign with the L1 head number.
    async fn execute(&self, oracle: ProofOracle) -> Result<(ProofJournal, u64)> {
        let boot_info =
            BootInfo::load(&oracle).await.map_err(|e| NitroError::ProofPipeline(e.to_string()))?;
        let config_hash = config_hash_for_chain(boot_info.chain_id)?;

        let prologue = Prologue::new(oracle.clone(), oracle, BaseEvmFactory::default());
        let driver = prologue.load().await.map_err(|e| NitroError::ProofPipeline(e.to_string()))?;
        let (epilogue, block_results) = driver
            .execute_with_intermediates()
            .await
            .map_err(|e| NitroError::ProofPipeline(e.to_string()))?;

        let mut sampler = IntermediateRootSampler::new(boot_info.intermediate_block_interval);
        for (_, output_root) in &block_results {
            sampler.push(*output_root);
        }
        let intermediate_roots =
            sampler.finish().map_err(|e| NitroError::ProofPipeline(e.to_string()))?;

        // Trust-critical: validate final output root against claim
        let output_root = epilogue.output_root;
        let ending_l2_block = epilogue.safe_head.block_info.number;
        epilogue.validate().map_err(|e| NitroError::ProofPipeline(e.to_string()))?;
        let starting_l2_block =
            ending_l2_block.checked_sub(block_results.len() as u64).ok_or_else(|| {
                NitroError::ProofPipeline("derived range starts before block 0".into())
            })?;

        let journal = ProofJournal {
            proposer: boot_info.proposer,
            l1_origin_hash: boot_info.l1_head,
            prev_output_root: boot_info.agreed_l2_output_root,
            starting_l2_block,
            output_root,
            ending_l2_block,
            intermediate_roots,
            config_hash,
            tee_image_hash: self.tee_image_hash,
            schedule_id: boot_info.schedule_id,
        };
        Ok((journal, boot_info.l1_head_number))
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{U256, b256};
    use base_proof::{
        INTERMEDIATE_BLOCK_INTERVAL_KEY, L1_HEAD_KEY, L2_CHAIN_ID_KEY, L2_CLAIM_BLOCK_NUMBER_KEY,
        L2_CLAIM_KEY, L2_OUTPUT_ROOT_KEY, L2_ROLLUP_CONFIG_KEY,
    };

    use super::*;

    #[test]
    fn test_server_new_local_mode() {
        let server = Server::new_local().expect("failed to create server");
        assert!(server.is_local_mode());

        let public_key = server.signer_public_key();
        assert_eq!(public_key.len(), 65);
        assert_eq!(public_key[0], 0x04);
    }

    #[test]
    #[cfg(not(target_os = "linux"))]
    fn test_server_new_requires_nsm() {
        let result = Server::new();
        assert!(result.is_err());
    }

    #[test]
    fn test_signer_address_consistency() {
        let server = Server::new_local().expect("failed to create server");

        let addr1 = server.signer_address();
        let addr2 = server.signer_address();
        assert_eq!(addr1, addr2);

        let pk1 = server.signer_public_key();
        let pk2 = server.signer_public_key();
        assert_eq!(pk1, pk2);
    }

    #[tokio::test]
    async fn prove_fails_without_signing_when_witness_lacks_a_preimage() {
        let chain_config = ChainConfig::MAINNET;
        let agreed_output_root = B256::repeat_byte(0x22);
        let local = |key: U256, value: Vec<u8>| (PreimageKey::new_local(key.to()), value);
        // Boot inputs only: the first chain-data read, the agreed output root preimage, misses.
        let preimages = vec![
            local(L1_HEAD_KEY, B256::repeat_byte(0x11).to_vec()),
            local(L2_OUTPUT_ROOT_KEY, agreed_output_root.to_vec()),
            local(L2_CLAIM_KEY, B256::repeat_byte(0x33).to_vec()),
            local(L2_CLAIM_BLOCK_NUMBER_KEY, 100u64.to_be_bytes().to_vec()),
            local(L2_CHAIN_ID_KEY, chain_config.chain_id.to_be_bytes().to_vec()),
            local(L2_ROLLUP_CONFIG_KEY, serde_json::to_vec(&chain_config.rollup_config()).unwrap()),
            local(INTERMEDIATE_BLOCK_INTERVAL_KEY, 30u64.to_be_bytes().to_vec()),
        ];

        let result = Server::new_local().unwrap().prove(preimages).await;

        assert!(matches!(
            result,
            Err(NitroError::MissingPreimage(key))
                if key == PreimageKey::new_keccak256(*agreed_output_root)
        ));
    }

    #[test]
    fn config_hash_unknown_chain() {
        assert!(config_hash_for_chain(999999).is_err());
    }

    #[test]
    fn config_hashes_match_chain_configs() {
        for cfg in ChainConfig::all() {
            let chain_id = cfg.chain_id;
            let rollup = base_common_chains::rollup_config!(cfg);
            let Some(mut per_chain) = PerChainConfig::from_rollup_config(&rollup) else {
                continue;
            };
            per_chain.force_defaults();

            let cached = config_hash_for_chain(chain_id)
                .unwrap_or_else(|_| panic!("missing config hash for chain {chain_id}"));
            assert_eq!(per_chain.hash(), cached, "config hash mismatch for chain {chain_id}");
        }
    }

    /// Print config hashes for supported chains so they can be hardcoded in the
    /// enclave server. Run with:
    /// `cargo test -p base-proof-tee-nitro-enclave print_real_config_hashes -- --nocapture --ignored`
    #[test]
    #[ignore]
    fn print_real_config_hashes() {
        for cfg in ChainConfig::all() {
            let chain_id = cfg.chain_id;
            let rollup = base_common_chains::rollup_config!(cfg);
            let mut per_chain = match PerChainConfig::from_rollup_config(&rollup) {
                Some(pc) => pc,
                None => {
                    println!("chain {chain_id}: skipped (no system_config)");
                    continue;
                }
            };
            per_chain.force_defaults();
            println!("chain {chain_id}: {:?}", per_chain.hash());
        }
    }

    #[test]
    fn config_hash_known_values() {
        assert_eq!(
            config_hash_for_chain(8453).unwrap(),
            b256!("1607709d90d40904f790574404e2ad614eac858f6162faa0ec34c6bf5e5f3c57"),
        );
        assert_eq!(
            config_hash_for_chain(84532).unwrap(),
            b256!("12e9c45f19f9817c6d4385fad29e7a70c355502cf0883e76a9a7e478a85d1360"),
        );
        assert_eq!(
            config_hash_for_chain(84538453).unwrap(),
            b256!("846b1fd10a5e22fb7572cc4ac794454d301b382c64ab934091e519486e5200be"),
        );
        assert_eq!(
            config_hash_for_chain(763360).unwrap(),
            b256!("d14ddabfc0ad1dd737d6e5917cf271fd479bd539c9b3d85a602589c679a9983a"),
        );
    }

    #[test]
    fn generate_key_from_entropy_fails_closed_on_error() {
        let err = Server::generate_key_from_entropy(|_| {
            Err(NsmError::Random("hardware rng failed".into()).into())
        })
        .unwrap_err();
        assert!(matches!(err, NitroError::Nsm(NsmError::Random(_))));
    }

    #[test]
    fn generate_key_from_entropy_retries_invalid_scalar_and_succeeds() {
        let mut attempt = 0usize;
        let key = Server::generate_key_from_entropy(|buf| {
            attempt += 1;
            if attempt == 1 {
                buf.fill(0);
            } else {
                buf.fill(0x11);
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(attempt, 2);
        assert_eq!(Ecdsa::public_key_bytes(&key).len(), 65);
    }

    #[test]
    fn generate_key_from_entropy_fails_after_max_attempts() {
        let err = Server::generate_key_from_entropy(|buf| {
            buf.fill(0);
            Ok(())
        })
        .unwrap_err();
        assert!(matches!(err, NitroError::Nsm(NsmError::Random(_))));
    }
}
