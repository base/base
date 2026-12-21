//! Embedded SP1 program bytes and verifying-key setup.

use anyhow::{Context, Result};
use base_proof_succinct_elfs::{AGGREGATION_ELF, RANGE_ELF_EMBEDDED};
use sp1_sdk::{
    Elf, ProvingKey, SP1VerifyingKey,
    blocking::{LightProver, Prover as BlockingProver},
};

/// Get the range ELF.
pub const fn get_range_elf_embedded() -> &'static [u8] {
    RANGE_ELF_EMBEDDED
}

/// Compute the verifying keys for the range and aggregation ELFs.
///
/// Uses [`LightProver`] which skips heavy local prover initialization. Runs in `spawn_blocking`
/// because the blocking prover creates its own runtime internally.
pub async fn cluster_setup_vkeys() -> Result<(SP1VerifyingKey, SP1VerifyingKey)> {
    tokio::task::spawn_blocking(|| {
        let prover = LightProver::new();
        let range_pk = prover
            .setup(Elf::Static(get_range_elf_embedded()))
            .context("range ELF setup failed")?;
        let range_vk = range_pk.verifying_key().clone();
        let agg_pk = prover.setup(Elf::Static(AGGREGATION_ELF)).context("agg ELF setup failed")?;
        let agg_vk = agg_pk.verifying_key().clone();
        anyhow::Ok((range_vk, agg_vk))
    })
    .await?
}
