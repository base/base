//! Base defaults for the merkle and hashing stage sections of `reth.toml`.

use std::path::Path;

use eyre::Result;
use reth_config::Config;
use tracing::info;

/// Merkle and hashing stage settings tuned for Base's 200ms blocks, written when a `reth.toml` is
/// created.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct MerkleStageDefaults;

impl MerkleStageDefaults {
    /// Pipeline ranges longer than this many blocks rebuild the whole trie instead of applying
    /// the range's changes.
    ///
    /// A mainnet rebuild takes 4-8 hours whatever the range. Reth's default of 100,000 blocks is
    /// about 5.5 hours of 200ms blocks (vs ~13.9 days at 12s L1 blocks and ~2.3 days at 2s L2
    /// blocks), so a node catching up across a multi-hour gap rebuilds every round and struggles
    /// to reach the tip. 1,450,000 blocks (~3.35 days at 200ms) keeps multi-day catch-ups
    /// incremental and stays below [`Self::HASHING_CLEAN_THRESHOLD`], past which pruned nodes
    /// skip the changesets an incremental run reads.
    pub const REBUILD_THRESHOLD: u64 = 1_450_000;

    /// Pipeline ranges longer than this many blocks clear and re-hash `HashedAccounts` and
    /// `HashedStorages` from plain state instead of incrementally hashing changesets.
    ///
    /// Reth's default of 500,000 blocks (~69.4 days at 12s L1 blocks, ~11.6 days at 2s L2 blocks)
    /// is only ~27.8 hours at 200ms blocks. Raising this to 1,500,000 blocks (~3.47 days at 200ms)
    /// also raises `StageConfig::execution_external_clean_threshold()`, ensuring `ExecutionStage`
    /// keeps changesets for the full [`Self::REBUILD_THRESHOLD`] window.
    pub const HASHING_CLEAN_THRESHOLD: u64 = 1_500_000;

    /// Creates the `reth.toml` at `path` with reth's defaults plus [`Self::REBUILD_THRESHOLD`]
    /// and [`Self::HASHING_CLEAN_THRESHOLD`].
    ///
    /// An existing file is left as it is.
    pub fn create(path: &Path) -> Result<()> {
        if path.exists() {
            return Ok(());
        }
        Self::apply(path)
    }

    /// Sets [`Self::REBUILD_THRESHOLD`] and [`Self::HASHING_CLEAN_THRESHOLD`] in the `reth.toml`
    /// at `path`, creating it with reth's defaults when missing. Call only on a file that was just
    /// generated.
    pub fn apply(path: &Path) -> Result<()> {
        let mut config = Config::from_path(path)?;
        config.stages.merkle.rebuild_threshold = Self::REBUILD_THRESHOLD;
        config.stages.account_hashing.clean_threshold = Self::HASHING_CLEAN_THRESHOLD;
        config.stages.storage_hashing.clean_threshold = Self::HASHING_CLEAN_THRESHOLD;
        config.save(path)?;
        info!(
            target: "base-runner",
            path = %path.display(),
            rebuild_threshold = Self::REBUILD_THRESHOLD,
            hashing_clean_threshold = Self::HASHING_CLEAN_THRESHOLD,
            "wrote merkle and hashing stage thresholds"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use reth_config::config::{HashingConfig, MerkleConfig};

    use super::*;

    #[test]
    fn create_writes_base_thresholds_to_missing_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reth.toml");

        MerkleStageDefaults::create(&path).unwrap();

        let loaded = Config::from_path(&path).unwrap();
        assert_eq!(loaded.stages.merkle.rebuild_threshold, MerkleStageDefaults::REBUILD_THRESHOLD);
        assert_eq!(
            loaded.stages.account_hashing.clean_threshold,
            MerkleStageDefaults::HASHING_CLEAN_THRESHOLD
        );
        assert_eq!(
            loaded.stages.storage_hashing.clean_threshold,
            MerkleStageDefaults::HASHING_CLEAN_THRESHOLD
        );
    }

    #[test]
    fn create_leaves_existing_config_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reth.toml");
        Config::default().save(&path).unwrap();

        MerkleStageDefaults::create(&path).unwrap();

        let loaded = Config::from_path(&path).unwrap();
        assert_eq!(
            loaded.stages.merkle.rebuild_threshold,
            MerkleConfig::default().rebuild_threshold
        );
        assert_eq!(
            loaded.stages.account_hashing.clean_threshold,
            HashingConfig::default().clean_threshold
        );
        assert_eq!(
            loaded.stages.storage_hashing.clean_threshold,
            HashingConfig::default().clean_threshold
        );
    }

    #[test]
    fn apply_sets_base_thresholds_and_keeps_other_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reth.toml");
        let mut config = Config::default();
        config.stages.merkle.incremental_threshold = 1_000;
        config.stages.account_hashing.commit_threshold = 25_000;
        config.save(&path).unwrap();

        MerkleStageDefaults::apply(&path).unwrap();

        let loaded = Config::from_path(&path).unwrap();
        assert_eq!(loaded.stages.merkle.rebuild_threshold, MerkleStageDefaults::REBUILD_THRESHOLD);
        assert_eq!(
            loaded.stages.account_hashing.clean_threshold,
            MerkleStageDefaults::HASHING_CLEAN_THRESHOLD
        );
        assert_eq!(
            loaded.stages.storage_hashing.clean_threshold,
            MerkleStageDefaults::HASHING_CLEAN_THRESHOLD
        );
        assert_eq!(loaded.stages.merkle.incremental_threshold, 1_000);
        assert_eq!(loaded.stages.account_hashing.commit_threshold, 25_000);
    }
}
