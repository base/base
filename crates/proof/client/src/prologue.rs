use alloc::sync::Arc;
use core::{fmt::Debug, num::NonZeroUsize};

use alloy_consensus::Sealed;
use alloy_evm::{EvmFactory, FromRecoveredTx, FromTxWithEncoded};
use alloy_primitives::B256;
use base_common_evm::{BaseEvmFactory, BaseTxEnv};
use base_consensus_derive::EthereumDataSource;
use base_proof::{
    BootInfo, CachingOracle, HintType, OracleBlobProvider, OracleL1ChainProvider,
    OracleL2ChainProvider, OraclePipeline, new_oracle_pipeline_cursor,
};
use base_proof_executor::TrieDBProvider;
use base_proof_preimage::{CommsClient, HintWriterClient, PreimageKey, PreimageOracleClient};

use crate::{FaultProofDriver, FaultProofProgramError};

/// The prologue phase — loads boot information and initializes the derivation pipeline.
#[derive(Debug)]
pub struct Prologue<P, H> {
    oracle_client: P,
    hint_writer: H,
    evm_factory: BaseEvmFactory,
    oracle_cache_size: NonZeroUsize,
}

impl<P, H> Prologue<P, H>
where
    P: PreimageOracleClient + Send + Sync + Clone + Debug + 'static,
    H: HintWriterClient + Send + Sync + Clone + Debug + 'static,
    <BaseEvmFactory as EvmFactory>::Tx: FromTxWithEncoded<base_common_consensus::BaseTxEnvelope>
        + FromRecoveredTx<base_common_consensus::BaseTxEnvelope>
        + BaseTxEnv,
{
    /// Default number of preimages kept by the oracle cache.
    ///
    /// Each block re-opens its state from the parent state root, so the trie nodes, code and
    /// headers shared by consecutive blocks are fetched again for every block. When a cache miss
    /// costs a round trip to a preimage server, as in host witness capture, the cache should hold
    /// the preimages of several blocks.
    ///
    /// The cache is bounded by entry count, not bytes. Its index is allocated for all `1 << 16`
    /// entries when the cache is created, whatever the witness size: about 2.3 MB on a 64-bit
    /// target (131,072 hash table buckets, each a key pointer and an entry pointer plus one
    /// control byte), and about half that on a 32-bit target. Each cached entry also holds a
    /// full copy of its preimage, so payload memory is bounded only by the entry count and the
    /// sizes of the preimages the proof reads, which depend on the workload. Account and storage
    /// trie nodes are at most 532 bytes and headers about 600 bytes. Contract code and
    /// transaction and receipt trie leaves, which hold full encoded transactions and receipts,
    /// have no such bound and can be much larger. As a workload-dependent estimate, a full cache
    /// of mostly account and storage trie nodes and headers holds about 45 MB.
    pub const DEFAULT_ORACLE_CACHE_SIZE: NonZeroUsize = NonZeroUsize::new(1 << 16).unwrap();

    /// Creates a new prologue whose oracle cache holds
    /// [`DEFAULT_ORACLE_CACHE_SIZE`](Self::DEFAULT_ORACLE_CACHE_SIZE) preimages.
    pub const fn new(oracle_client: P, hint_writer: H, evm_factory: BaseEvmFactory) -> Self {
        Self {
            oracle_client,
            hint_writer,
            evm_factory,
            oracle_cache_size: Self::DEFAULT_ORACLE_CACHE_SIZE,
        }
    }

    /// Sets the number of preimages kept by the oracle cache.
    ///
    /// The cap is an entry count, not a byte limit. The cache allocates its index for
    /// `oracle_cache_size` entries up front, and each entry holds a full copy of its preimage, so
    /// memory grows with the cap and the sizes of the preimages read. See
    /// [`DEFAULT_ORACLE_CACHE_SIZE`](Self::DEFAULT_ORACLE_CACHE_SIZE).
    pub const fn with_oracle_cache_size(mut self, oracle_cache_size: NonZeroUsize) -> Self {
        self.oracle_cache_size = oracle_cache_size;
        self
    }

    /// Loads boot information and initializes the derivation pipeline.
    ///
    /// # Errors
    ///
    /// Returns an error if boot information cannot be loaded or pipeline initialization fails.
    pub async fn load(
        self,
    ) -> Result<FaultProofDriver<P, H, BaseEvmFactory>, FaultProofProgramError> {
        let oracle = Arc::new(CachingOracle::new(
            self.oracle_cache_size.get(),
            self.oracle_client.clone(),
            self.hint_writer.clone(),
        ));
        let boot = BootInfo::load(oracle.as_ref()).await?;
        let evm_factory =
            self.evm_factory.with_activation_admin_address(boot.activation_admin_address);
        let l1_config = boot.l1_config;
        let rollup_config = Arc::new(boot.rollup_config);

        let safe_head_hash =
            fetch_safe_head_hash(oracle.as_ref(), boot.agreed_l2_output_root).await?;

        let mut l1_provider = OracleL1ChainProvider::new(boot.l1_head, Arc::clone(&oracle));
        let mut l2_provider = OracleL2ChainProvider::new(
            safe_head_hash,
            Arc::clone(&rollup_config),
            Arc::clone(&oracle),
        );
        let beacon = OracleBlobProvider::new(Arc::clone(&oracle));

        let safe_head = l2_provider
            .header_by_hash(safe_head_hash)
            .map(|header| Sealed::new_unchecked(header, safe_head_hash))?;

        if boot.claimed_l2_block_number < safe_head.number {
            error!(
                claimed = boot.claimed_l2_block_number,
                safe = safe_head.number,
                "claimed L2 block number is less than the safe head"
            );
            return Err(FaultProofProgramError::InvalidClaim {
                computed: boot.agreed_l2_output_root,
                claimed: boot.claimed_l2_output_root,
            });
        }

        // If the claim targets the safe head block itself, no derivation is needed. This is the
        // trace-extension leaf case where the trace is capped at the root-claim block number.
        // The only valid output root here is the agreed output root (a zero-step transition).
        if boot.claimed_l2_block_number == safe_head.number {
            if boot.claimed_l2_output_root != boot.agreed_l2_output_root {
                error!(
                    claimed = boot.claimed_l2_block_number,
                    safe = safe_head.number,
                    expected_output_root = ?boot.agreed_l2_output_root,
                    claimed_output_root = ?boot.claimed_l2_output_root,
                    "claimed output root does not match agreed output root at safe head"
                );
                return Err(FaultProofProgramError::InvalidClaim {
                    computed: boot.agreed_l2_output_root,
                    claimed: boot.claimed_l2_output_root,
                });
            }
            info!("trace extension detected");
            return Err(FaultProofProgramError::TraceExtension);
        }

        let cursor = new_oracle_pipeline_cursor(
            rollup_config.as_ref(),
            safe_head,
            boot.agreed_l2_output_root,
            &mut l1_provider,
            &mut l2_provider,
        )
        .await
        .map_err(|e| {
            error!(error = ?e, "failed to create pipeline cursor");
            e
        })?;
        l2_provider.set_cursor(Arc::clone(&cursor));

        let da_provider =
            EthereumDataSource::new_from_parts(l1_provider.clone(), beacon, &rollup_config);
        let pipeline = OraclePipeline::new(
            Arc::clone(&rollup_config),
            l1_config.into(),
            Arc::clone(&cursor),
            Arc::clone(&oracle),
            da_provider,
            l1_provider.clone(),
            l2_provider.clone(),
        )
        .await?;

        Ok(FaultProofDriver::new(
            rollup_config,
            boot.claimed_l2_block_number,
            boot.claimed_l2_output_root,
            cursor,
            pipeline,
            l2_provider,
            evm_factory,
        ))
    }
}

async fn fetch_safe_head_hash<O>(
    caching_oracle: &O,
    agreed_l2_output_root: B256,
) -> Result<B256, FaultProofProgramError>
where
    O: CommsClient,
{
    let mut output_preimage = [0u8; 128];
    HintType::StartingL2Output
        .with_data(&[agreed_l2_output_root.as_ref()])
        .send(caching_oracle)
        .await?;
    caching_oracle
        .get_exact(PreimageKey::new_keccak256(*agreed_l2_output_root), output_preimage.as_mut())
        .await?;
    Ok(B256::from_slice(&output_preimage[96..128]))
}
