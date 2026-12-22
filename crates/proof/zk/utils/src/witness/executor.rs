//! Pipeline construction and block execution for Succinct witness and range programs.

use std::{fmt::Debug, sync::Arc};

use alloy_genesis::ChainConfig;
use alloy_primitives::Sealed;
use anyhow::{Result, anyhow};
use base_common_genesis::RollupConfig;
use base_consensus_derive::{BlobProvider, EthereumDataSource, Pipeline, SignalReceiver};
use base_proof::{
    BaseExecutor, BootInfo, IntermediateRootSampler, OracleL1ChainProvider, OracleL2ChainProvider,
    OraclePipeline, new_oracle_pipeline_cursor,
};
use base_proof_driver::{Driver, DriverPipeline, PipelineCursor};
use base_proof_executor::TrieDBProvider;
use base_proof_preimage::{CommsClient, FlushableCache};
use spin::RwLock;
use tracing::info;

use crate::{
    client::{Sp1CycleTracker, fetch_safe_head_hash},
    precompiles::{CustomCrypto, ZkvmBaseEvmFactory},
};

/// Gets the inputs for constructing the derivation pipeline.
///
/// Returns (`BootInfo`, pipeline components, `safe_head_block_number`).
/// The safe head block number is the L2 block number of the agreed-upon safe head,
/// i.e. the starting block of the proven range.
pub async fn get_inputs_for_pipeline<O>(
    oracle: Arc<O>,
) -> Result<(
    BootInfo,
    (Arc<RwLock<PipelineCursor>>, OracleL1ChainProvider<O>, OracleL2ChainProvider<O>),
    u64,
)>
where
    O: CommsClient + FlushableCache + Send + Sync + Debug,
{
    let boot = match BootInfo::load(oracle.as_ref()).await {
        Ok(boot) => boot,
        Err(e) => {
            return Err(anyhow!("Failed to load boot info: {e:?}"));
        }
    };

    let boot_clone = boot.clone();

    let rollup_config = Arc::new(boot.rollup_config);
    let safe_head_hash = fetch_safe_head_hash(oracle.as_ref(), boot.agreed_l2_output_root).await?;

    let mut l1_provider = OracleL1ChainProvider::new(boot.l1_head, Arc::clone(&oracle));
    let mut l2_provider =
        OracleL2ChainProvider::new(safe_head_hash, Arc::clone(&rollup_config), Arc::clone(&oracle));

    // Fetch the safe head's block header.
    let safe_head = l2_provider
        .header_by_hash(safe_head_hash)
        .map(|header| Sealed::new_unchecked(header, safe_head_hash))?;

    let safe_head_number = safe_head.number;

    // If the claimed L2 block number is less than the safe head of the L2 chain, the claim is
    // invalid.
    if boot.claimed_l2_block_number < safe_head.number {
        return Err(anyhow!(
            "Claimed L2 block number {claimed} is less than the safe head {safe}",
            claimed = boot.claimed_l2_block_number,
            safe = safe_head.number
        ));
    }

    // Create a new derivation driver with the given boot information and oracle.
    let cursor = new_oracle_pipeline_cursor(
        rollup_config.as_ref(),
        safe_head,
        boot.agreed_l2_output_root,
        &mut l1_provider,
        &mut l2_provider,
    )
    .await?;
    l2_provider.set_cursor(Arc::clone(&cursor));

    Ok((boot_clone, (cursor, l1_provider, l2_provider), safe_head_number))
}

/// Derivation and execution pipeline for Ethereum DA.
#[derive(Debug)]
pub struct WitnessExecutor<O, B>
where
    O: CommsClient + FlushableCache + Send + Sync + Debug,
    B: BlobProvider + Send + Sync + Debug + Clone,
{
    _marker: std::marker::PhantomData<(O, B)>,
}

#[allow(clippy::new_without_default)]
impl<O, B> WitnessExecutor<O, B>
where
    O: CommsClient + FlushableCache + Send + Sync + Debug,
    B: BlobProvider + Send + Sync + Debug + Clone,
{
    /// Create a new executor.
    pub const fn new() -> Self {
        Self { _marker: std::marker::PhantomData }
    }

    /// Build the derivation pipeline from the given providers.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_pipeline(
        &self,
        rollup_config: Arc<RollupConfig>,
        l1_config: Arc<ChainConfig>,
        cursor: Arc<RwLock<PipelineCursor>>,
        oracle: Arc<O>,
        beacon: B,
        l1_provider: OracleL1ChainProvider<O>,
        l2_provider: OracleL2ChainProvider<O>,
    ) -> Result<
        OraclePipeline<
            O,
            OracleL1ChainProvider<O>,
            OracleL2ChainProvider<O>,
            EthereumDataSource<OracleL1ChainProvider<O>, B>,
        >,
    > {
        let da_provider =
            EthereumDataSource::new_from_parts(l1_provider.clone(), beacon, &rollup_config);
        Ok(OraclePipeline::new(
            rollup_config,
            l1_config,
            cursor,
            oracle,
            da_provider,
            l1_provider,
            l2_provider,
        )
        .await?)
    }

    /// Run derivation and block execution to produce the proven boot info and derived L2 block.
    ///
    /// Intermediate roots are sampled every `boot.intermediate_block_interval` blocks, so the
    /// proven range must span a non-zero multiple of that interval.
    pub async fn run<DP, P>(
        &self,
        boot: BootInfo,
        pipeline: DP,
        cursor: Arc<RwLock<PipelineCursor>>,
        l2_provider: OracleL2ChainProvider<O>,
    ) -> Result<(BootInfo, u64, Vec<alloy_primitives::B256>)>
    where
        DP: DriverPipeline<P> + Send + Sync + Debug,
        P: Pipeline + SignalReceiver + Send + Sync + Debug,
    {
        // Install custom crypto provider for SP1-accelerated precompiles (sha256, ecrecover,
        // p256verify, and KZG point evaluation).
        static INSTALLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        anyhow::ensure!(
            *INSTALLED.get_or_init(|| evm2::install_crypto(CustomCrypto::default())),
            "EVM2 crypto already initialized without the proof CustomCrypto provider"
        );

        let boot_clone = boot.clone();
        let activation_admin_address = boot.activation_admin_address;

        let rollup_config = Arc::new(boot.rollup_config);

        let executor = BaseExecutor::new(
            rollup_config.as_ref(),
            l2_provider.clone(),
            l2_provider,
            ZkvmBaseEvmFactory::new_with_activation_admin_address(activation_admin_address),
            None,
        );
        let mut driver = Driver::new(cursor, executor, pipeline);
        // Run the derivation pipeline until we are able to produce the output root of the claimed
        // L2 block.

        #[cfg(target_os = "zkvm")]
        println!("cycle-tracker-report-start: block-execution-and-derivation");
        let mut intermediate_roots = IntermediateRootSampler::new(boot.intermediate_block_interval);
        // `on_block` cannot fail, so the first sampling error is kept and returned once the driver
        // stops.
        let mut sampled = Ok(());
        let (safe_head, output_root) = driver
            .advance_to_target(
                rollup_config.as_ref(),
                Some(boot.claimed_l2_block_number),
                Sp1CycleTracker,
                |l2_info, output_root| {
                    if sampled.is_ok() {
                        sampled = intermediate_roots.push(l2_info.block_info.number, output_root);
                    }
                },
            )
            .await?;
        sampled?;
        #[cfg(target_os = "zkvm")]
        println!("cycle-tracker-report-end: block-execution-and-derivation");

        ////////////////////////////////////////////////////////////////
        //                          EPILOGUE                          //
        ////////////////////////////////////////////////////////////////

        let derived_l2_block_number = safe_head.block_info.number;
        // Before `finish`, so a derivation that exhausts its source reports the short block range
        // rather than an intermediate-root sampling error.
        ensure_derived_block_matches_claim(derived_l2_block_number, boot.claimed_l2_block_number)?;
        let intermediate_roots = intermediate_roots.finish()?;

        if output_root != boot.claimed_l2_output_root {
            return Err(anyhow!(
                "Failed to validate L2 block #{number} with claimed output root {claimed_output_root}. Got {output_root} instead",
                number = derived_l2_block_number,
                output_root = output_root,
                claimed_output_root = boot.claimed_l2_output_root,
            ));
        }

        info!(
            target: "client",
            block_number = derived_l2_block_number,
            output_root = %output_root,
            "successfully validated L2 block"
        );

        // SAFETY: Inside the zkVM, the process exits after proof generation completes.
        // Dropping `driver` and `rollup_config` triggers deep recursive destructors that
        // waste significant zkVM cycles without benefit, since all memory is reclaimed
        // on process exit. We intentionally leak them to avoid this overhead.
        #[cfg(target_os = "zkvm")]
        {
            std::mem::forget(driver);
            std::mem::forget(rollup_config);
        }

        Ok((boot_clone, derived_l2_block_number, intermediate_roots))
    }
}

/// Ensures the derived L2 safe-head block number matches the boot's claimed L2 block number.
pub fn ensure_derived_block_matches_claim(
    safe_head_number: u64,
    claimed_block_number: u64,
) -> Result<()> {
    if safe_head_number != claimed_block_number {
        return Err(anyhow!(
            "Derived safe head L2 block #{safe_head_number} does not match claimed L2 block number #{claimed_block_number}",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::ensure_derived_block_matches_claim;

    #[test]
    fn returns_ok_when_derived_equals_claimed() {
        assert!(ensure_derived_block_matches_claim(0, 0).is_ok());
        assert!(ensure_derived_block_matches_claim(123_456, 123_456).is_ok());
        assert!(ensure_derived_block_matches_claim(u64::MAX, u64::MAX).is_ok());
    }

    #[test]
    fn returns_err_with_both_numbers_when_derived_below_claimed() {
        let err = ensure_derived_block_matches_claim(50, 100).expect_err("expected mismatch error");
        let msg = err.to_string();
        assert!(msg.contains("#50"), "missing derived block number in: {msg}");
        assert!(msg.contains("#100"), "missing claimed block number in: {msg}");
        assert!(
            msg.contains("Derived safe head") && msg.contains("claimed L2 block number"),
            "missing expected labels in: {msg}",
        );
    }

    #[test]
    fn returns_err_with_both_numbers_when_derived_above_claimed() {
        let err =
            ensure_derived_block_matches_claim(150, 100).expect_err("expected mismatch error");
        let msg = err.to_string();
        assert!(msg.contains("#150"));
        assert!(msg.contains("#100"));
    }
}
