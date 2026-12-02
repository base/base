//! [`BlockSource`] and [`NodeState`] over a reth provider.

use std::sync::{Arc, Mutex, PoisonError};

use alloy_consensus::{Header, constants::KECCAK_EMPTY};
use alloy_eips::BlockNumHash;
use alloy_primitives::{Address, B256, Bytes, U256};
use async_trait::async_trait;
use base_common_consensus::{BaseBlock, BaseReceipt, BaseTxEnvelope};
use base_exoware_archive::{
    AccountChange, AccountInfo, ArchiveError, BlockBody, BlockSource, LocalAvailability, NodeState,
    StorageChange,
};
use reth_primitives_traits::Account;
use reth_prune_types::PruneSegment;
use reth_storage_api::{
    BlockIdReader, BlockNumReader, BlockReader, ChangeSetReader, DatabaseProviderFactory,
    HeaderProvider, PruneCheckpointReader, ReceiptProvider, StateProviderFactory,
    StorageChangeSetReader,
};
use tracing::warn;

use crate::PersistedHead;

/// Provider capabilities the exporter and the reader's node fallback need.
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
        + Clone
        + Send
        + Sync
        + 'static
{
}

/// The node's provider as the exporter's [`BlockSource`] and the reader's [`NodeState`].
#[derive(Debug, Clone)]
pub struct ProviderSource<P> {
    /// Node provider.
    pub provider: P,
    /// A finalized block the node loaded at startup without an exact `ChainState`
    /// `LastFinalizedBlock` row. Pinned reth seeks that key, so a datadir with only a
    /// `LastSafeBlock` row loads its safe block as finalized. While the node still reports this
    /// block, [`BlockSource::finalized_block_number`] reports no finality; the first different
    /// value (a forkchoice update) clears it.
    pub unproven_finalized: Arc<Mutex<Option<u64>>>,
}

impl<P: ArchiveProvider> ProviderSource<P> {
    /// Wraps a provider.
    pub fn new(provider: P) -> Self {
        Self { provider, unproven_finalized: Arc::default() }
    }

    /// Wraps a provider for the exporter: when the datadir has no exact `LastFinalizedBlock`
    /// row, the finalized block the node loaded at startup is not trusted (see
    /// [`Self::unproven_finalized`]).
    pub fn for_export(provider: P) -> Result<Self, ArchiveError>
    where
        P: DatabaseProviderFactory,
    {
        let row =
            PersistedHead::finalized_row(&provider.database_provider_ro().map_err(Self::local)?)
                .map_err(Self::local)?;
        let unproven = match row {
            Some(_) => None,
            None => provider.finalized_block_number().map_err(Self::local)?,
        };
        if let Some(block) = unproven {
            warn!(
                block,
                "the node loaded finalized block {block} without a LastFinalizedBlock row; the \
                 exporter waits for a forkchoice update to finalize a block"
            );
        }
        Ok(Self { provider, unproven_finalized: Arc::new(Mutex::new(unproven)) })
    }

    /// Checks that the node can anchor archive reads at `archived`, the last block of the
    /// highest marker: its canonical header has the marker's hash, and its state at that block
    /// opens and reads (archived state reads of unchanged keys fall back to it).
    pub async fn verify_anchor(&self, archived: BlockNumHash) -> Result<(), ArchiveError> {
        self.blocking(move |p| {
            let local = p.block_hash(archived.number).map_err(Self::local)?;
            if local != Some(archived.hash) {
                return Err(Self::local(format!(
                    "archived block {} has hash {}, the node's canonical hash is {local:?}",
                    archived.number, archived.hash
                )));
            }
            let state = p.history_by_block_number(archived.number).map_err(Self::local)?;
            state.basic_account(&Address::ZERO).map_err(Self::local)?;
            Ok(())
        })
        .await
    }

    /// Maps a provider error.
    pub fn local(err: impl std::fmt::Display) -> ArchiveError {
        ArchiveError::Local { reason: err.to_string() }
    }

    /// Lowest block a prune segment still holds: one past its checkpoint, or 0.
    pub fn retained_from(&self, segment: PruneSegment) -> Result<u64, ArchiveError> {
        Ok(self
            .provider
            .get_prune_checkpoint(segment)
            .map_err(Self::local)?
            .and_then(|checkpoint| checkpoint.block_number)
            .map_or(0, |pruned| pruned.saturating_add(1)))
    }

    /// The archive's account fields of a reth account. An account without code has
    /// `KECCAK_EMPTY` as its code hash.
    pub fn account_info(account: Account) -> AccountInfo {
        AccountInfo {
            nonce: account.nonce,
            balance: account.balance,
            code_hash: account.bytecode_hash.unwrap_or(KECCAK_EMPTY),
        }
    }

    /// Runs a provider read on the blocking pool.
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
        // A pruned or never-written sender table reads short; the loader then recovers.
        Ok(self.provider.senders_by_tx_range(indices.first_tx_num..indices.next_tx_num()).ok())
    }

    fn account_changes(&self, number: u64) -> Result<Vec<AccountChange>, ArchiveError> {
        Ok(self
            .provider
            .account_block_changeset(number)
            .map_err(Self::local)?
            .into_iter()
            .map(|change| AccountChange {
                address: change.address,
                before: change.info.map(Self::account_info),
            })
            .collect())
    }

    fn storage_changes(&self, number: u64) -> Result<Vec<StorageChange>, ArchiveError> {
        Ok(self
            .provider
            .storage_block_changeset(number)
            .map_err(Self::local)?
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
    use std::{sync::Arc, time::Duration};

    use alloy_consensus::Header;
    use base_execution_chainspec::BaseChainSpec;
    use base_exoware_archive::{
        ArchiveConfig, BlockVerifier, ExowareArchive, ExowareStore, PublisherOptions,
        SegmentPublisher, StepOutcome,
    };
    use base_node_runner::BaseNode;
    use base_test_utils::build_test_genesis;
    use reth_chainspec::EthChainSpec;
    use reth_primitives_traits::SealedHeader;
    use reth_provider::{
        providers::BlockchainProvider, test_utils::create_test_provider_factory_with_node_types,
    };
    use reth_prune_types::{PruneCheckpoint, PruneMode};
    use reth_storage_api::{ChainStateBlockWriter, DBProvider, PruneCheckpointWriter};

    use super::*;
    use crate::ExowareArchiveExtension;

    /// The Base provider over a test database.
    type TestProvider = BlockchainProvider<
        reth_node_api::NodeTypesWithDBAdapter<
            BaseNode,
            Arc<reth_db::test_utils::TempDatabase<reth_db::DatabaseEnv>>,
        >,
    >;

    /// A Base provider over a fresh test database at genesis whose `ChainState` holds the
    /// given safe and finalized rows, opened after the rows are written (as on a restart).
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

    /// Publishes with a one-block segment: `step` publishes segment 0 (genesis) only when the
    /// exporter trusts block 0 as finalized.
    async fn step<P: ArchiveProvider>(
        chain_spec: &Arc<BaseChainSpec>,
        source: ProviderSource<P>,
    ) -> StepOutcome {
        let (simulator, url) = exoware_simulator::open_temp().await.expect("simulator");
        let store = Arc::new(
            ExowareStore::connect(&url, "a3-finality/", Duration::from_secs(5)).expect("store"),
        );
        let config =
            ArchiveConfig::new(chain_spec.chain().id(), chain_spec.genesis_hash(), 1, 0, None)
                .expect("config");
        let archive = ExowareArchive::new(store);
        archive.provision(&config).await.expect("provision");
        let publisher = SegmentPublisher::open(
            archive,
            Arc::new(source),
            BlockVerifier::new(Arc::clone(chain_spec)),
            config,
            PublisherOptions::default(),
        )
        .await
        .expect("publisher");
        let outcome = publisher.step().await.expect("step");
        simulator.abort();
        outcome
    }

    /// A3: pinned reth loads a safe-only `ChainState` as finalized. The exporter's source does
    /// not trust that value, so no marker advances; with both rows it publishes; with neither,
    /// it has no finality until a forkchoice update sets a finalized block.
    #[tokio::test(flavor = "multi_thread")]
    async fn exporter_trusts_only_an_exact_finalized_row() {
        let (chain_spec, provider) = restarted(Some(0), None);
        assert_eq!(
            provider.finalized_block_number().expect("read"),
            Some(0),
            "pinned reth loads the safe-only row as finalized"
        );
        let source = ProviderSource::for_export(provider.clone()).expect("source");
        assert_eq!(
            *source.unproven_finalized.lock().unwrap(),
            Some(0),
            "the loaded value is unproven"
        );
        assert_eq!(source.finalized_block_number(), Ok(None), "a safe-only row is no finality");
        assert_eq!(
            step(&chain_spec, source).await,
            StepOutcome::Waiting { segment: 0, finalized: None },
            "a safe-only restart cannot advance a marker"
        );

        let (chain_spec, provider) = restarted(Some(0), Some(0));
        let source = ProviderSource::for_export(provider).expect("source");
        assert_eq!(source.finalized_block_number(), Ok(Some(0)), "an exact row is trusted");
        assert!(
            matches!(step(&chain_spec, source).await, StepOutcome::Advanced { segment: 0, .. }),
            "with both rows segment 0 is published"
        );

        let (_, provider) = restarted(None, None);
        let source = ProviderSource::for_export(provider.clone()).expect("source");
        assert_eq!(source.finalized_block_number(), Ok(None), "no rows, no finality");
        let finalized = SealedHeader::seal_slow(Header { number: 1, ..Default::default() });
        provider.canonical_in_memory_state().set_finalized(finalized);
        assert_eq!(source.finalized_block_number(), Ok(Some(1)), "a forkchoice update finalizes");

        let (_, provider) = restarted(Some(0), None);
        let source = ProviderSource::for_export(provider.clone()).expect("source");
        provider
            .canonical_in_memory_state()
            .set_finalized(SealedHeader::seal_slow(Header { number: 1, ..Default::default() }));
        assert_eq!(
            source.finalized_block_number(),
            Ok(Some(1)),
            "a new finalized block is trusted"
        );
        assert_eq!(
            *source.unproven_finalized.lock().unwrap(),
            None,
            "and clears the unproven value"
        );
    }

    /// A2: the exporter's next block must be held for bodies, receipts and both changesets; a
    /// changeset checkpoint counts one block past it as possibly partial. The error names the
    /// block, the family and the node's earliest block of that family.
    #[tokio::test(flavor = "multi_thread")]
    async fn preflight_names_the_first_missing_family() {
        let (_, provider) = restarted(None, None);
        let source = ProviderSource::new(provider.clone());
        assert_eq!(ExowareArchiveExtension::preflight(&source, 0).await, Ok(()), "unpruned");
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
            let err = ExowareArchiveExtension::preflight(&source, next).await.expect_err("gap");
            assert_eq!(
                err,
                ArchiveError::ExportGap { block: next, family, earliest },
                "next block {next}"
            );
        }
        assert_eq!(ExowareArchiveExtension::preflight(&source, 21).await, Ok(()), "21 is held");
        let err = ExowareArchiveExtension::preflight(&source, 5).await.expect_err("gap");
        assert_eq!(
            err.to_string(),
            "archive gap: the exporter's next block is 5, but the node's local receipts start at \
             block 10, so blocks 5..=9 are in neither the node nor the archive; backfill them with \
             `base archive-backfill` from a datadir that holds them, or start from a datadir that \
             still has them (for a new archive only, --archive.exoware.start-block may instead be \
             set to at least 10, rounded up to a segment)",
            "the error names the block, the family, the boundary and the remedies"
        );
    }
}
