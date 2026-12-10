//! [`BlockSource`] and [`NodeState`] over a reth provider.

use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use alloy_consensus::{Header, constants::KECCAK_EMPTY};
use alloy_eips::BlockNumHash;
use alloy_primitives::{Address, B256, Bytes, U256};
use async_trait::async_trait;
use base_archive::{
    AccountChange, AccountInfo, ArchiveError, BlockBody, BlockSource, LocalAvailability, NodeState,
    StorageChange,
};
use base_common_consensus::{BaseBlock, BaseReceipt, BaseTxEnvelope};
use reth_db_api::{tables, transaction::DbTx};
use reth_primitives_traits::{Account, NodePrimitives};
use reth_provider::{
    ProviderError, StaticFileProviderFactory, StaticFileSegment, providers::StaticFileProvider,
};
use reth_prune_types::PruneSegment;
use reth_storage_api::{
    BlockIdReader, BlockNumReader, BlockReader, ChangeSetReader, DBProvider,
    DatabaseProviderFactory, HeaderProvider, PruneCheckpointReader, ReceiptProvider,
    StateProviderFactory, StorageChangeSetReader, StorageSettingsCache,
};
use tracing::warn;

/// Provider capabilities required by the archive exporter and reader node fallback.
pub trait ArchiveProvider:
    BlockNumReader
    + BlockIdReader
    + HeaderProvider<Header = Header>
    + BlockReader<Block = BaseBlock, Transaction = BaseTxEnvelope, Receipt = BaseReceipt>
    + ReceiptProvider<Receipt = BaseReceipt>
    + ChangeSetReader
    + StorageChangeSetReader
    + PruneCheckpointReader
    + StateProviderFactory
    + DatabaseProviderFactory<Provider: DBProvider + StorageSettingsCache + BlockNumReader>
    + StaticFileProviderFactory
    + Clone
    + Send
    + Sync
    + 'static
{
}

impl<P> ArchiveProvider for P where
    P: BlockNumReader
        + BlockIdReader
        + HeaderProvider<Header = Header>
        + BlockReader<Block = BaseBlock, Transaction = BaseTxEnvelope, Receipt = BaseReceipt>
        + ReceiptProvider<Receipt = BaseReceipt>
        + ChangeSetReader
        + StorageChangeSetReader
        + PruneCheckpointReader
        + StateProviderFactory
        + DatabaseProviderFactory<Provider: DBProvider + StorageSettingsCache + BlockNumReader>
        + StaticFileProviderFactory
        + Clone
        + Send
        + Sync
        + 'static
{
}

/// Adapts a reth provider as both [`BlockSource`] (for export) and [`NodeState`] (for read
/// verification and fallback at the archive head).
#[derive(Debug, Clone)]
pub struct ProviderSource<P> {
    /// Node provider.
    pub provider: P,
    /// A finalized block loaded at startup without an exact `ChainState::LastFinalizedBlock`
    /// row (reth's seek can fall back to `LastSafeBlock`). Ignored until a forkchoice update
    /// produces a new finalized block.
    pub unproven_finalized: Arc<Mutex<Option<u64>>>,
    /// Cached `StorageSettings::is_v2()` flag for per-block static-file changeset presence checks.
    pub storage_v2: Arc<OnceLock<bool>>,
}

impl<P: ArchiveProvider> ProviderSource<P> {
    /// Wraps `provider` for reads.
    pub fn new(provider: P) -> Self {
        Self { provider, unproven_finalized: Arc::default(), storage_v2: Arc::new(OnceLock::new()) }
    }

    /// Reads the exact `ChainState::LastFinalizedBlock` row from a database provider.
    pub fn finalized_row<DB: DBProvider>(provider: &DB) -> Result<Option<u64>, ArchiveError> {
        provider
            .tx_ref()
            .get::<tables::ChainState>(tables::ChainStateKey::LastFinalizedBlock)
            .map_err(Self::local)
    }

    /// Wraps `provider` for the live exporter, suppressing any startup finalized block that
    /// lacks an exact `LastFinalizedBlock` database row.
    pub fn for_export(provider: P) -> Result<Self, ArchiveError> {
        let ro = provider.database_provider_ro().map_err(Self::local)?;
        let is_v2 = ro.cached_storage_settings().is_v2();
        let unproven = match Self::finalized_row(&ro)? {
            Some(_) => None,
            None => provider.finalized_block_number().map_err(Self::local)?,
        };
        if let Some(block) = unproven {
            warn!(
                block,
                "startup finalized block lacks exact LastFinalizedBlock row; waiting for forkchoice finality"
            );
        }
        let storage_v2 = Arc::new(OnceLock::new());
        let _ = storage_v2.set(is_v2);
        Ok(Self { provider, unproven_finalized: Arc::new(Mutex::new(unproven)), storage_v2 })
    }

    /// Returns true when the underlying datadir stores changesets in v2 static files.
    pub fn is_storage_v2(&self) -> Result<bool, ArchiveError> {
        if let Some(cached) = self.storage_v2.get() {
            return Ok(*cached);
        }
        let is_v2 = self
            .provider
            .database_provider_ro()
            .map_err(Self::local)?
            .cached_storage_settings()
            .is_v2();
        let _ = self.storage_v2.set(is_v2);
        Ok(is_v2)
    }

    /// Returns true when `files` holds a changeset jar whose `block_range` contains `block` and
    /// whose `.csoff` sidecar holds an offset entry for `block`.
    pub fn changeset_present_in_static_file<N: NodePrimitives>(
        files: &StaticFileProvider<N>,
        segment: StaticFileSegment,
        block: u64,
    ) -> Result<bool, ArchiveError> {
        match files.get_segment_provider_for_block(segment, block, None) {
            Ok(jar) => {
                if !jar.user_header().block_range().is_some_and(|range| range.contains(block)) {
                    return Ok(false);
                }
                Ok(jar.read_changeset_offset(block).map_err(Self::local)?.is_some())
            }
            Err(ProviderError::MissingStaticFileBlock(_, _)) => Ok(false),
            Err(err) => Err(Self::local(err)),
        }
    }

    /// Fails when a persisted v2 block lacks its static-file changeset entry, distinguishing a
    /// missing static file or `.csoff` sidecar from a legitimately empty changeset.
    pub fn require_changeset_present(
        &self,
        segment: StaticFileSegment,
        family: &'static str,
        number: u64,
    ) -> Result<(), ArchiveError> {
        if !self.is_storage_v2()? {
            return Ok(());
        }
        let files = self.provider.static_file_provider();
        if Self::changeset_present_in_static_file(&files, segment, number)? {
            return Ok(());
        }
        let persisted = self
            .provider
            .database_provider_ro()
            .map_err(Self::local)?
            .best_block_number()
            .map_err(Self::local)?;
        if number > persisted {
            return Ok(());
        }
        Err(Self::local(format!("missing {family} static file entry for persisted block {number}")))
    }

    /// Lowest block each table can safely export, applying the `+1` pruned-changeset boundary
    /// margin and storage-v2 static-file lowest range starts so neither the in-process exporter
    /// nor the read-only export server can serve empty changesets for expired blocks.
    pub fn export_availability(&self) -> Result<LocalAvailability, ArchiveError>
    where
        P: StaticFileProviderFactory,
    {
        let mut availability = self.availability()?;
        for changes in [&mut availability.account_changes, &mut availability.storage_changes] {
            if *changes > 0 {
                *changes = changes.saturating_add(1);
            }
        }
        let files = self.provider.static_file_provider();
        if let Some(lowest) = files.get_lowest_range_start(StaticFileSegment::AccountChangeSets) {
            availability.account_changes = availability.account_changes.max(lowest);
        }
        if let Some(lowest) = files.get_lowest_range_start(StaticFileSegment::StorageChangeSets) {
            availability.storage_changes = availability.storage_changes.max(lowest);
        }
        Ok(availability)
    }

    /// Verifies that the node can anchor archive reads at `archived`: canonical hash matches
    /// and local historical state at `archived.number` opens and reads.
    pub async fn verify_anchor(&self, archived: BlockNumHash) -> Result<(), ArchiveError> {
        self.blocking(move |p| {
            let local = p.block_hash(archived.number).map_err(Self::local)?;
            if local != Some(archived.hash) {
                return Err(Self::local(format!(
                    "archived block {} has hash {}, local canonical hash is {local:?}",
                    archived.number, archived.hash
                )));
            }
            let state = p.history_by_block_number(archived.number).map_err(Self::local)?;
            state.basic_account(&Address::ZERO).map_err(Self::local)?;
            Ok(())
        })
        .await
    }

    /// Maps a local provider error to [`ArchiveError::Local`].
    pub fn local(err: impl std::fmt::Display) -> ArchiveError {
        ArchiveError::Local { reason: err.to_string() }
    }

    /// Lowest block retained for `segment` (one past its prune checkpoint, or `0`).
    pub fn retained_from(&self, segment: PruneSegment) -> Result<u64, ArchiveError> {
        Ok(self
            .provider
            .get_prune_checkpoint(segment)
            .map_err(Self::local)?
            .and_then(|checkpoint| checkpoint.block_number)
            .map_or(0, |pruned| pruned.saturating_add(1)))
    }

    /// Converts a reth [`Account`] into archive [`AccountInfo`].
    pub fn account_info(account: Account) -> AccountInfo {
        AccountInfo {
            nonce: account.nonce,
            balance: account.balance,
            code_hash: account.bytecode_hash.unwrap_or(KECCAK_EMPTY),
        }
    }

    /// Runs a synchronous provider read on the Tokio blocking thread pool.
    pub async fn blocking<T: Send + 'static>(
        &self,
        read: impl FnOnce(&P) -> Result<T, ArchiveError> + Send + 'static,
    ) -> Result<T, ArchiveError> {
        let provider = self.provider.clone();
        tokio::task::spawn_blocking(move || read(&provider))
            .await
            .map_err(|err| Self::local(format!("provider task failed: {err}")))?
    }
}

impl<P: ArchiveProvider> BlockSource for ProviderSource<P> {
    fn finalized_block_number(&self) -> Result<Option<u64>, ArchiveError> {
        let finalized = self.provider.finalized_block_number().map_err(Self::local)?;
        let mut unproven = self.unproven_finalized.lock().unwrap_or_else(PoisonError::into_inner);
        match *unproven {
            Some(startup) if finalized == Some(startup) => Ok(None),
            Some(_) => {
                *unproven = None;
                Ok(finalized)
            }
            None => Ok(finalized),
        }
    }

    fn availability(&self) -> Result<LocalAvailability, ArchiveError> {
        let earliest = self.provider.earliest_block_number().map_err(Self::local)?;
        Ok(LocalAvailability {
            headers: 0,
            bodies: earliest.max(self.retained_from(PruneSegment::Bodies)?),
            receipts: earliest.max(self.retained_from(PruneSegment::Receipts)?),
            senders: earliest.max(self.retained_from(PruneSegment::SenderRecovery)?),
            account_changes: self.retained_from(PruneSegment::AccountHistory)?,
            storage_changes: self.retained_from(PruneSegment::StorageHistory)?,
        })
    }

    fn header(&self, number: u64) -> Result<Option<Header>, ArchiveError> {
        self.provider.header_by_number(number).map_err(Self::local)
    }

    fn body(&self, number: u64) -> Result<Option<BlockBody>, ArchiveError> {
        Ok(self.provider.block_by_number(number).map_err(Self::local)?.map(|block| BlockBody {
            transactions: block.body.transactions,
            withdrawals: block.body.withdrawals,
        }))
    }

    fn receipts(&self, number: u64) -> Result<Option<Vec<BaseReceipt>>, ArchiveError> {
        self.provider.receipts_by_block(number.into()).map_err(Self::local)
    }

    fn senders(&self, number: u64) -> Result<Option<Vec<Address>>, ArchiveError> {
        let Some(indices) = self.provider.block_body_indices(number).map_err(Self::local)? else {
            return Ok(None);
        };
        if indices.tx_count == 0 {
            return Ok(Some(Vec::new()));
        }
        Ok(self.provider.senders_by_tx_range(indices.first_tx_num..indices.next_tx_num()).ok())
    }

    fn account_changes(&self, number: u64) -> Result<Vec<AccountChange>, ArchiveError> {
        let changes = self.provider.account_block_changeset(number).map_err(Self::local)?;
        self.require_changeset_present(
            StaticFileSegment::AccountChangeSets,
            "account changesets",
            number,
        )?;
        Ok(changes
            .into_iter()
            .map(|change| AccountChange {
                address: change.address,
                before: change.info.map(Self::account_info),
            })
            .collect())
    }

    fn storage_changes(&self, number: u64) -> Result<Vec<StorageChange>, ArchiveError> {
        let changes = self.provider.storage_block_changeset(number).map_err(Self::local)?;
        self.require_changeset_present(
            StaticFileSegment::StorageChangeSets,
            "storage changesets",
            number,
        )?;
        Ok(changes
            .into_iter()
            .map(|change| StorageChange {
                address: change.address,
                slot: change.key,
                before: change.value,
            })
            .collect())
    }
}

#[async_trait]
impl<P: ArchiveProvider> NodeState for ProviderSource<P> {
    async fn canonical_hash(&self, number: u64) -> Result<Option<B256>, ArchiveError> {
        self.blocking(move |p| p.block_hash(number).map_err(Self::local)).await
    }

    async fn account_at(
        &self,
        block: u64,
        address: Address,
    ) -> Result<Option<AccountInfo>, ArchiveError> {
        self.blocking(move |p| {
            let state = p.history_by_block_number(block).map_err(Self::local)?;
            Ok(state.basic_account(&address).map_err(Self::local)?.map(Self::account_info))
        })
        .await
    }

    async fn storage_at(
        &self,
        block: u64,
        address: Address,
        slot: B256,
    ) -> Result<U256, ArchiveError> {
        self.blocking(move |p| {
            let state = p.history_by_block_number(block).map_err(Self::local)?;
            Ok(state.storage(address, slot).map_err(Self::local)?.unwrap_or_default())
        })
        .await
    }

    async fn bytecode(&self, code_hash: B256) -> Result<Option<Bytes>, ArchiveError> {
        self.blocking(move |p| {
            let state = p.latest().map_err(Self::local)?;
            Ok(state
                .bytecode_by_hash(&code_hash)
                .map_err(Self::local)?
                .map(|code| code.original_bytes()))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use alloy_consensus::Header;
    use base_execution_chainspec::BaseChainSpec;
    use base_node_runner::BaseNode;
    use base_test_utils::build_test_genesis;
    use reth_primitives_traits::SealedHeader;
    use reth_provider::{
        providers::BlockchainProvider, test_utils::create_test_provider_factory_with_node_types,
    };
    use reth_prune_types::{PruneCheckpoint, PruneMode};
    use reth_storage_api::{ChainStateBlockWriter, PruneCheckpointWriter};

    use super::*;
    use crate::ArchiveExtension;

    type TestProvider = BlockchainProvider<
        reth_node_api::NodeTypesWithDBAdapter<
            BaseNode,
            Arc<reth_db::test_utils::TempDatabase<reth_db::DatabaseEnv>>,
        >,
    >;

    fn restarted(safe: Option<u64>, finalized: Option<u64>) -> (Arc<BaseChainSpec>, TestProvider) {
        let chain_spec = Arc::new(BaseChainSpec::from_genesis(build_test_genesis()));
        let factory =
            create_test_provider_factory_with_node_types::<BaseNode>(Arc::clone(&chain_spec));
        reth_db_common::init::init_genesis(&factory).expect("genesis");
        let rw = factory.provider_rw().expect("rw");
        if let Some(safe) = safe {
            rw.save_safe_block_number(safe).expect("safe row");
        }
        if let Some(finalized) = finalized {
            rw.save_finalized_block_number(finalized).expect("finalized row");
        }
        rw.commit().expect("commit");
        (chain_spec, BlockchainProvider::new(factory).expect("provider"))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn exporter_trusts_only_an_exact_finalized_row() {
        let (_, provider) = restarted(Some(0), None);
        assert_eq!(provider.finalized_block_number().expect("read"), Some(0));
        let source = ProviderSource::for_export(provider).expect("source");
        assert_eq!(source.finalized_block_number(), Ok(None));

        let (_, provider) = restarted(Some(0), Some(0));
        let source = ProviderSource::for_export(provider).expect("source");
        assert_eq!(source.finalized_block_number(), Ok(Some(0)));

        let (_, provider) = restarted(Some(0), None);
        let source = ProviderSource::for_export(provider.clone()).expect("source");
        provider
            .canonical_in_memory_state()
            .set_finalized(SealedHeader::seal_slow(Header { number: 1, ..Default::default() }));
        assert_eq!(source.finalized_block_number(), Ok(Some(1)));
        assert_eq!(*source.unproven_finalized.lock().unwrap(), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn preflight_names_the_first_missing_family() {
        let (_, provider) = restarted(None, None);
        let source = ProviderSource::new(provider.clone());
        assert_eq!(ArchiveExtension::preflight(&source, 0), Ok(()));
        let rw = provider.database_provider_rw().expect("rw");
        let checkpoint = |block| PruneCheckpoint {
            block_number: Some(block),
            tx_number: None,
            prune_mode: PruneMode::Distance(64),
        };
        rw.save_prune_checkpoint(PruneSegment::Receipts, checkpoint(9)).expect("receipts");
        rw.save_prune_checkpoint(PruneSegment::StorageHistory, checkpoint(19)).expect("storage");
        rw.commit().expect("commit");
        for (next, family, earliest) in
            [(5, "receipts", 10), (10, "storage changesets", 21), (20, "storage changesets", 21)]
        {
            assert_eq!(
                ArchiveExtension::preflight(&source, next),
                Err(ArchiveError::ExportGap { block: next, family, earliest })
            );
        }
        assert_eq!(ArchiveExtension::preflight(&source, 21), Ok(()));
    }
}
