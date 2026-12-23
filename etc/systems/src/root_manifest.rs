//! `base-bench root-manifest`: records the store manifest that deferred state root (EIP-7862)
//! experiment admission checks a restored snapshot datadir against.

use std::{
    fs,
    path::{Path, PathBuf},
};

use alloy_primitives::B256;
use base_common_consensus::BasePrimitives;
use base_node_runner::{DeferredStateRootAdmission, DeferredStateRootSnapshot};
use clap::Args;
use eyre::{Result, WrapErr, eyre};
use reth_provider::{BlockHashReader, StaticFileSegment, providers::StaticFileProviderBuilder};

use crate::SnapshotChainConfig;

/// Arguments for writing a deferred state root snapshot manifest.
#[derive(Debug, Args)]
pub struct RootManifestArgs {
    /// Built-in Base chain name or path to a Base genesis JSON file.
    #[arg(long, default_value = "mainnet")]
    pub chain: String,
    /// Rollup config JSON for a custom chain JSON whose chain ID is not built in.
    #[arg(long)]
    pub rollup_config: Option<PathBuf>,
    /// Offline, immutable source snapshot datadir that run datadirs are restored from.
    #[arg(long)]
    pub datadir: PathBuf,
    /// Human-readable snapshot source and revision recorded in the manifest.
    #[arg(long)]
    pub provenance: String,
    /// Manifest output path. It must not already exist.
    #[arg(long)]
    pub output: PathBuf,
}

impl RootManifestArgs {
    /// Hashes every store file and records the snapshot tip.
    ///
    /// The tip is read from static-file headers only: opening `RocksDB`, even read-only, can rotate
    /// its `LOG` files and change the source bytes this manifest pins.
    pub fn run(self) -> Result<()> {
        let chain = SnapshotChainConfig { chain: self.chain, rollup_config: self.rollup_config }
            .resolve()?;
        let files = DeferredStateRootAdmission::store_digests(&self.datadir)
            .wrap_err("failed to hash snapshot stores")?;
        let (tip_number, tip_hash) =
            Self::static_tip(&self.datadir, chain.chain_spec.genesis().number.unwrap_or_default())?;
        let manifest = DeferredStateRootSnapshot {
            provenance: self.provenance,
            genesis_hash: chain.chain_spec.genesis_hash(),
            tip_hash,
            tip_number,
            files,
        };
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&self.output)
            .wrap_err_with(|| format!("failed to create manifest {}", self.output.display()))?;
        serde_json::to_writer_pretty(&file, &manifest)?;
        file.sync_all()?;
        println!(
            "wrote {} store digests at tip {tip_number} ({tip_hash}) to {}",
            manifest.files.len(),
            self.output.display()
        );
        Ok(())
    }

    /// Reads a datadir's tip number and hash from its static-file headers without opening the
    /// databases.
    pub fn static_tip(datadir: &Path, genesis_number: u64) -> Result<(u64, B256)> {
        let static_files = StaticFileProviderBuilder::read_only(datadir.join("static_files"))
            .with_genesis_block_number(genesis_number)
            .build::<BasePrimitives>()?;
        let tip_number = static_files
            .get_highest_static_file_block(StaticFileSegment::Headers)
            .ok_or_else(|| eyre!("snapshot has no static-file headers"))?;
        let tip_hash = static_files
            .block_hash(tip_number)?
            .ok_or_else(|| eyre!("snapshot tip header {tip_number} is missing"))?;
        Ok((tip_number, tip_hash))
    }
}
