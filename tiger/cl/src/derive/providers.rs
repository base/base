//! The providers the derivation pipeline reads through, with base-consensus's semantics
//! (`crates/consensus/providers`): its caches, its confirmation depth, and its error mapping.
//!
//! Every method answers at once (the async signatures are the pipeline's), so the pipeline is
//! polled to completion by [`super::block_on`]. Like base-consensus's providers, each clone owns
//! its caches: the pipeline's stages each hold a clone.

use std::{
    collections::{BTreeMap, HashMap},
    hash::Hash,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use alloy_consensus::{Header, Receipt, TxEnvelope};
use alloy_eips::{BlockId, eip4844::Blob};
use alloy_primitives::B256;
use async_trait::async_trait;
use base_common_consensus::BaseBlock;
use base_common_genesis::{RollupConfig, SystemConfig};
use base_consensus_derive::{
    BlobProvider, BlobProviderError, ChainProvider, L2ChainProvider, PipelineError,
    PipelineErrorKind, ResetError,
};
use base_protocol::{BatchValidationProvider, BlockInfo, L2BlockInfo, to_system_config};

use super::Stats;
use crate::{
    Engine,
    l2::{self, L2BlockId},
    l1::{BeaconError, BlockTag, L1Client, L1Error, Prefetcher},
};

/// Entries in each provider cache, as base-consensus's `DERIVATION_PROVIDER_CACHE_SIZE`.
pub(crate) const CACHE_SIZE: usize = 1024;

/// A least-recently-used map of at most `capacity` entries; `get` and `put` both make an entry
/// the most recent, as the `lru` crate base-consensus uses does.
#[derive(Debug, Clone)]
pub(crate) struct Lru<K, V> {
    entries: HashMap<K, (V, u64)>,
    order: BTreeMap<u64, K>,
    tick: u64,
    capacity: usize,
}

impl<K: Hash + Eq + Clone, V> Lru<K, V> {
    pub(crate) fn new(capacity: usize) -> Self {
        assert!(capacity > 0);
        Self { entries: HashMap::with_capacity(capacity), order: BTreeMap::new(), tick: 0, capacity }
    }

    pub(crate) fn get(&mut self, key: &K) -> Option<&V> {
        let (_, used) = self.entries.get_mut(key)?;
        self.tick += 1;
        let key = self.order.remove(used).expect("ordered");
        *used = self.tick;
        self.order.insert(self.tick, key.clone());
        self.entries.get(&key).map(|(value, _)| value)
    }

    pub(crate) fn put(&mut self, key: K, value: V) {
        self.tick += 1;
        if let Some((_, used)) = self.entries.insert(key.clone(), (value, self.tick)) {
            self.order.remove(&used);
        }
        self.order.insert(self.tick, key);
        if self.entries.len() > self.capacity {
            let (_, oldest) = self.order.pop_first().expect("over capacity");
            self.entries.remove(&oldest);
        }
        assert_eq!(self.entries.len(), self.order.len());
    }
}

impl From<L1Error> for PipelineErrorKind {
    fn from(error: L1Error) -> Self {
        match error {
            L1Error::Transport(error) => {
                Self::Temporary(PipelineError::Provider(format!("Transport error: {error}")))
            }
            // By hash, a missing block was reorged out and retrying cannot succeed, so reset; by
            // number, the next block is not produced yet, so wait.
            L1Error::BlockNotFound(id @ BlockId::Hash(_)) => ResetError::BlockNotFound(id).reset(),
            L1Error::BlockNotFound(id) => {
                Self::Temporary(PipelineError::Provider(format!("L1 Block not found: {id}")))
            }
            L1Error::ReceiptsConversion(_) => Self::Temporary(PipelineError::Provider(
                "Failed to convert RPC receipts into consensus receipts".to_string(),
            )),
        }
    }
}

/// The L1 chain provider: base-consensus's `AlloyChainProvider` wrapped in its
/// `ConfDepthProvider`, over [`L1Client`] and the [`Prefetcher`].
#[derive(Debug, Clone)]
pub struct L1ChainProvider {
    l1: L1Client,
    prefetch: Option<Arc<Prefetcher>>,
    /// Whether to take block hashes from the RPC without checking them.
    trust_rpc: bool,
    /// The L1 head number the L1 watcher last saw (0: not yet known).
    l1_head: Arc<AtomicU64>,
    /// Blocks to keep from the L1 head (`verifier_l1_confs`).
    conf_depth: u64,
    headers: Lru<B256, Header>,
    receipts: Lru<B256, Vec<Receipt>>,
    blocks: Lru<B256, (BlockInfo, Vec<TxEnvelope>)>,
    live_reads: LiveReads,
    stats: Arc<Stats>,
}

impl L1ChainProvider {
    pub(crate) fn new(
        l1: L1Client,
        prefetch: Option<Arc<Prefetcher>>,
        trust_rpc: bool,
        l1_head: Arc<AtomicU64>,
        conf_depth: u64,
        live_reads: LiveReads,
        stats: Arc<Stats>,
    ) -> Self {
        Self {
            live_reads,
            l1,
            prefetch,
            trust_rpc,
            l1_head,
            conf_depth,
            headers: Lru::new(CACHE_SIZE),
            receipts: Lru::new(CACHE_SIZE),
            blocks: Lru::new(CACHE_SIZE),
            stats,
        }
    }

    fn verify_hash(&self, header: &Header, expected: B256) -> Result<(), L1Error> {
        if self.trust_rpc {
            return Ok(());
        }
        let actual = header.hash_slow();
        if actual != expected {
            return Err(L1Error::Transport(format!(
                "Header hash mismatch: expected {expected:?}, got {actual:?}"
            )));
        }
        Ok(())
    }

    fn prefetched_by_hash(&self, hash: &B256) -> Option<Arc<crate::l1::Prefetched>> {
        let block = self.prefetch.as_ref()?.by_hash(hash);
        self.stats.count_prefetch(block.is_some());
        block
    }
}

#[async_trait]
impl ChainProvider for L1ChainProvider {
    type Error = L1Error;

    async fn header_by_hash(&mut self, hash: B256) -> Result<Header, L1Error> {
        if let Some(header) = self.headers.get(&hash) {
            return Ok(header.clone());
        }
        let header = match self.prefetched_by_hash(&hash) {
            Some(block) => block.header.clone(),
            None => {
                let started = Instant::now();
                let block = self.l1.block_by_hash(hash, false);
                self.stats.l1_rpc.add(started);
                let header = block?.ok_or(L1Error::BlockNotFound(hash.into()))?.header;
                self.verify_hash(&header, hash)?;
                header
            }
        };
        self.headers.put(hash, header.clone());
        Ok(header)
    }

    async fn block_info_by_number(&mut self, number: u64) -> Result<BlockInfo, L1Error> {
        if self.conf_depth > 0 {
            let l1_head = self.l1_head.load(Ordering::Relaxed);
            // Only once the L1 head is known: a number-based not-found is a temporary error, so
            // the pipeline yields until the chain is deep enough.
            if l1_head > 0 && l1_head.saturating_sub(number) < self.conf_depth {
                return Err(L1Error::BlockNotFound(number.into()));
            }
        }
        if let Some(block) = self.prefetch.as_ref().and_then(|prefetch| prefetch.by_number(number)) {
            self.stats.count_prefetch(true);
            return Ok(block.info);
        }
        let started = Instant::now();
        let block = self.l1.block(BlockTag::Number(number), false);
        self.stats.l1_rpc.add(started);
        let info = block?.ok_or(L1Error::BlockNotFound(number.into()))?.info();
        self.live_reads.record(number, info.hash);
        Ok(info)
    }

    async fn receipts_by_hash(&mut self, hash: B256) -> Result<Vec<Receipt>, L1Error> {
        if let Some(receipts) = self.receipts.get(&hash) {
            return Ok(receipts.clone());
        }
        let receipts = match self.prefetched_by_hash(&hash) {
            Some(block) => block.receipts.clone(),
            None => {
                let started = Instant::now();
                let receipts = self.l1.receipts(hash);
                self.stats.l1_rpc.add(started);
                receipts?.ok_or(L1Error::BlockNotFound(hash.into()))?
            }
        };
        self.receipts.put(hash, receipts.clone());
        Ok(receipts)
    }

    async fn block_info_and_transactions_by_hash(
        &mut self,
        hash: B256,
    ) -> Result<(BlockInfo, Vec<TxEnvelope>), L1Error> {
        if let Some(block) = self.blocks.get(&hash) {
            return Ok(block.clone());
        }
        let prefetched = self.prefetched_by_hash(&hash);
        let (info, transactions) = match prefetched.as_ref().and_then(|block| Some((block.info, block.transactions.clone()?))) {
            Some(found) => found,
            None => {
                let started = Instant::now();
                let block = self.l1.block_by_hash(hash, true);
                self.stats.l1_rpc.add(started);
                let block = block?.ok_or(L1Error::BlockNotFound(hash.into()))?;
                self.verify_hash(&block.header, hash)?;
                // The requested hash, already checked when the RPC is not trusted.
                let info = BlockInfo {
                    hash,
                    number: block.header.number,
                    parent_hash: block.header.parent_hash,
                    timestamp: block.header.timestamp,
                };
                (info, block.transactions)
            }
        };
        self.blocks.put(hash, (info, transactions.clone()));
        Ok((info, transactions))
    }
}

/// The blob provider: base-consensus's `OnlineBlobProvider` over the beacon client, with the
/// genesis time and slot duration read once at start.
#[derive(Debug, Clone)]
pub struct BeaconBlobProvider {
    l1: L1Client,
    prefetch: Option<Arc<Prefetcher>>,
    live_reads: LiveReads,
    /// The hash of the L1 head the watcher last reported.
    l1_head_hash: Arc<Mutex<B256>>,
    genesis_time: u64,
    seconds_per_slot: u64,
    stats: Arc<Stats>,
}

impl BeaconBlobProvider {
    pub(crate) const fn new(
        l1: L1Client,
        prefetch: Option<Arc<Prefetcher>>,
        live_reads: LiveReads,
        l1_head_hash: Arc<Mutex<B256>>,
        genesis_time: u64,
        seconds_per_slot: u64,
        stats: Arc<Stats>,
    ) -> Self {
        Self { l1, prefetch, live_reads, l1_head_hash, genesis_time, seconds_per_slot, stats }
    }

    /// The beacon slot of an L1 block with timestamp `timestamp`.
    pub const fn slot(genesis: u64, slot_time: u64, timestamp: u64) -> Result<u64, BlobProviderError> {
        if timestamp < genesis || slot_time == 0 {
            return Err(BlobProviderError::SlotDerivation);
        }
        Ok((timestamp - genesis) / slot_time)
    }
}

#[async_trait]
impl BlobProvider for BeaconBlobProvider {
    type Error = BlobProviderError;

    async fn get_and_validate_blobs(
        &mut self,
        block_ref: &BlockInfo,
        blob_hashes: &[B256],
    ) -> Result<Vec<Box<Blob>>, BlobProviderError> {
        if blob_hashes.is_empty() {
            return Ok(Vec::new());
        }
        let slot = Self::slot(self.genesis_time, self.seconds_per_slot, block_ref.timestamp)?;
        #[cfg(test)]
        super::trace("blobs.request", block_ref.number);
        if let Some(block) = self.prefetch.as_ref().and_then(|prefetch| prefetch.by_hash(&block_ref.hash)) {
            let blobs: Option<Vec<Box<Blob>>> =
                blob_hashes.iter().map(|hash| block.blobs.get(hash).cloned()).collect();
            // The beacon serves a slot's canonical blobs only, so blobs read ahead for a block
            // past finalized are served only while that block is still canonical: it is the L1
            // head the watcher last reported, the traversal's live read of its number just
            // answered it, or the L1 node still has it at its number. A block reorged out goes to
            // the beacon, which answers for the slot's new block, as base-consensus would.
            let canonical = || {
                let started = Instant::now();
                let info = self.l1.block_info(BlockTag::Number(block_ref.number));
                self.stats.l1_rpc.add(started);
                matches!(info, Ok(Some(info)) if info.hash == block_ref.hash)
            };
            let head = *self.l1_head_hash.lock().expect("L1 head hash") == block_ref.hash;
            let live = self.live_reads.matches(block_ref);
            let blobs = blobs.filter(|_| block.finalized || head || live || canonical());
            self.stats.count_prefetch(blobs.is_some());
            if let Some(blobs) = blobs {
                #[cfg(test)]
                super::trace("blobs.prefetched", block_ref.number);
                return Ok(blobs);
            }
        }
        let started = Instant::now();
        let blobs = self.l1.beacon().blobs(slot, blob_hashes);
        self.stats.beacon.add(started);
        #[cfg(test)]
        super::trace("blobs.beacon", block_ref.number);
        // A 404 means the slot was missed or orphaned: its blobs never come, so the pipeline
        // resets instead of retrying.
        blobs.map_err(|error| match error {
            BeaconError::SlotNotFound(slot) => {
                BlobProviderError::BlobNotFound { slot, reason: error.to_string() }
            }
            error => BlobProviderError::Backend(error.to_string()),
        })
    }
}

/// An error reading the L2 chain from the execution layer, as base-consensus's
/// `AlloyL2ChainProviderError`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum L2ProviderError {
    /// The call failed or its answer was unreadable.
    Transport(String),
    /// No block at this number.
    BlockNotFound(u64),
    /// No block with this hash.
    BlockHashNotFound(B256),
    /// The block at this number has no valid L1 info deposit.
    L2BlockInfoConstruction(u64),
    /// The block with this hash has no valid L1 info deposit.
    L2BlockInfoByHashConstruction(B256),
    /// The block with this hash gives no system config.
    SystemConfigConversion(B256),
}

impl std::fmt::Display for L2ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(error) => write!(f, "{error}"),
            Self::BlockNotFound(number) => write!(f, "Failed to fetch block {number}"),
            Self::BlockHashNotFound(hash) => write!(f, "Failed to fetch block {hash}"),
            Self::L2BlockInfoConstruction(number) => {
                write!(f, "Failed to construct L2BlockInfo from block {number} and genesis")
            }
            Self::L2BlockInfoByHashConstruction(hash) => {
                write!(f, "Failed to construct L2BlockInfo from block {hash} and genesis")
            }
            Self::SystemConfigConversion(hash) => write!(f, "Failed to convert block {hash} into SystemConfig"),
        }
    }
}

impl From<L2ProviderError> for PipelineErrorKind {
    fn from(error: L2ProviderError) -> Self {
        match error {
            L2ProviderError::Transport(error) => {
                Self::Temporary(PipelineError::Provider(format!("Transport error: {error}")))
            }
            L2ProviderError::BlockNotFound(number) => ResetError::BlockNotFound(BlockId::Number(number.into())).reset(),
            L2ProviderError::BlockHashNotFound(hash) => ResetError::BlockNotFound(hash.into()).reset(),
            L2ProviderError::L2BlockInfoConstruction(_) | L2ProviderError::L2BlockInfoByHashConstruction(_) => {
                Self::Temporary(PipelineError::Provider("L2 block info construction failed".to_string()))
            }
            L2ProviderError::SystemConfigConversion(_) => {
                Self::Temporary(PipelineError::Provider("system config conversion failed".to_string()))
            }
        }
    }
}

/// The L2 chain provider: base-consensus's `AlloyL2ChainProvider` over the in-process
/// execution layer, with the same two caches (a block found by hash does not enter the
/// number-keyed cache, since it carries no claim to be canonical at its height).
///
/// base-consensus retries a block that is not visible yet five times, 20 ms apart, because its
/// EL is behind HTTP; the in-process EL makes a block visible before `newPayload` returns, so a
/// missing block is reported at once.
#[derive(Clone)]
pub struct EngineL2Provider {
    engine: Arc<dyn Engine>,
    rollup: Arc<RollupConfig>,
    by_number: Lru<u64, Arc<BaseBlock>>,
    by_hash: Lru<B256, Arc<BaseBlock>>,
    /// System configs by L2 block hash, shared by every clone and seeded by the driver with the
    /// blocks it already read (see [`SystemConfigs`]).
    system_configs: SystemConfigs,
    stats: Arc<Stats>,
}

/// The system configs of L2 blocks, by block hash. base-consensus decodes a block's system
/// config from the block it reads by hash for every attributes; a block's system config is a
/// function of its hash (any change to the block changes the hash), so keeping it by hash, or
/// taking it from a block the driver already read, gives the same config.
#[derive(Debug, Clone)]
pub(crate) struct SystemConfigs(Arc<Mutex<Lru<B256, SystemConfig>>>);

/// Entries in [`LiveReads`]: well beyond the L1 blocks one pipeline step reads.
const LIVE_READS: usize = 256;

/// The hash the L1 RPC last answered for each block number the chain provider read by number
/// live (never from a cache), shared by the providers' clones. The blob provider takes a match
/// for the block whose blobs it serves as the canonicality read it would otherwise make: the
/// traversal confirmed that hash at that number moments before, under the same L1 head. Cleared
/// on pipeline reset and when the L1 watcher reports a new head.
#[derive(Debug, Clone)]
pub(crate) struct LiveReads(Arc<Mutex<Lru<u64, B256>>>);

impl LiveReads {
    pub(crate) fn new() -> Self {
        Self(Arc::new(Mutex::new(Lru::new(LIVE_READS))))
    }

    fn record(&self, number: u64, hash: B256) {
        self.0.lock().expect("live reads").put(number, hash);
    }

    fn matches(&self, block: &BlockInfo) -> bool {
        self.0.lock().expect("live reads").get(&block.number) == Some(&block.hash)
    }

    pub(crate) fn clear(&self) {
        *self.0.lock().expect("live reads") = Lru::new(LIVE_READS);
    }
}

impl SystemConfigs {
    pub(crate) fn new() -> Self {
        Self(Arc::new(Mutex::new(Lru::new(CACHE_SIZE))))
    }

    fn get(&self, hash: &B256) -> Option<SystemConfig> {
        self.0.lock().expect("system configs").get(hash).copied()
    }

    /// Records the system config of `block`, whose hash is `hash`, unless it has none (the
    /// provider then fails on it as base-consensus does).
    pub(crate) fn seed(&self, hash: B256, block: &BaseBlock, rollup: &RollupConfig) {
        if let Ok(config) = to_system_config(block, rollup) {
            self.0.lock().expect("system configs").put(hash, config);
        }
    }
}

impl std::fmt::Debug for EngineL2Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineL2Provider").finish_non_exhaustive()
    }
}

impl EngineL2Provider {
    pub(crate) fn new(
        engine: Arc<dyn Engine>,
        rollup: Arc<RollupConfig>,
        system_configs: SystemConfigs,
        stats: Arc<Stats>,
    ) -> Self {
        Self {
            engine,
            rollup,
            by_number: Lru::new(CACHE_SIZE),
            by_hash: Lru::new(CACHE_SIZE),
            system_configs,
            stats,
        }
    }

    /// Reads a block with full transactions, with the hash the EL gives it; `None` when the EL
    /// has none.
    fn read(&self, id: L2BlockId) -> Result<Option<(B256, BaseBlock)>, L2ProviderError> {
        let started = Instant::now();
        let block = l2::block(self.engine.as_ref(), id);
        self.stats.l2.add(started);
        let block = block.map_err(|error| L2ProviderError::Transport(error.to_string()))?;
        Ok(block.map(|block| {
            let hash = block.header.hash;
            (hash, block.into_consensus().map_transactions(|tx| tx.inner.inner.into_inner()))
        }))
    }

    fn block_by_hash(&mut self, hash: B256) -> Result<Arc<BaseBlock>, L2ProviderError> {
        if let Some(block) = self.by_hash.get(&hash) {
            return Ok(Arc::clone(block));
        }
        let (_, block) = self
            .read(L2BlockId::Hash(hash))?
            .ok_or(L2ProviderError::BlockHashNotFound(hash))?;
        let block = Arc::new(block);
        self.by_hash.put(hash, Arc::clone(&block));
        Ok(block)
    }

    /// The block canonical at `number`, read past the number-keyed cache.
    fn fetch_by_number(&mut self, number: u64) -> Result<BaseBlock, L2ProviderError> {
        let (hash, block) = self
            .read(L2BlockId::Number(number))?
            .ok_or(L2ProviderError::BlockNotFound(number))?;
        self.by_hash.put(hash, Arc::new(block.clone()));
        Ok(block)
    }
}

#[async_trait]
impl BatchValidationProvider for EngineL2Provider {
    type Error = L2ProviderError;

    async fn l2_block_info_by_number(&mut self, number: u64) -> Result<L2BlockInfo, L2ProviderError> {
        let block = self.fetch_by_number(number)?;
        L2BlockInfo::from_block_and_genesis(&block, &self.rollup.genesis)
            .map_err(|_| L2ProviderError::L2BlockInfoConstruction(number))
    }

    async fn l2_block_info_by_hash(&mut self, hash: B256) -> Result<L2BlockInfo, L2ProviderError> {
        let block = self.block_by_hash(hash)?;
        L2BlockInfo::from_block_and_genesis(&block, &self.rollup.genesis)
            .map_err(|_| L2ProviderError::L2BlockInfoByHashConstruction(hash))
    }

    async fn block_by_number(&mut self, number: u64) -> Result<BaseBlock, L2ProviderError> {
        if let Some(block) = self.by_number.get(&number) {
            return Ok((**block).clone());
        }
        let block = self.fetch_by_number(number)?;
        self.by_number.put(number, Arc::new(block.clone()));
        Ok(block)
    }
}

#[async_trait]
impl L2ChainProvider for EngineL2Provider {
    type Error = L2ProviderError;

    async fn system_config_by_l2_hash(
        &mut self,
        hash: B256,
        rollup_config: Arc<RollupConfig>,
    ) -> Result<SystemConfig, L2ProviderError> {
        if let Some(config) = self.system_configs.get(&hash) {
            return Ok(config);
        }
        let block = self.block_by_hash(hash)?;
        let config =
            to_system_config(&block, &rollup_config).map_err(|_| L2ProviderError::SystemConfigConversion(hash))?;
        self.system_configs.0.lock().expect("system configs").put(hash, config);
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use alloy_eips::BlockNumHash;
    use base_consensus_derive::{OriginAdvancer, OriginProvider, PollingTraversal, StageReset};

    use super::{super::block_on, *};
    use crate::l1::{
        BlobSchedule, Prefetched,
        prefetch_tests::{NO_FORK, TestL1, header, header_on, serve_l1, serve_test_l1},
    };

    fn info_on(number: u64, fork: u64) -> BlockInfo {
        let header = header_on(number, fork);
        BlockInfo::new(header.hash_slow(), number, header.parent_hash, header.timestamp)
    }

    /// The L1 traversal stage over the providers and a prefetcher on `l1`, at origin `origin`.
    fn traversal(l1: &L1Client, prefetch: &Arc<Prefetcher>, origin: u64) -> PollingTraversal<L1ChainProvider> {
        let chain = L1ChainProvider::new(
            l1.clone(),
            Some(Arc::clone(prefetch)),
            true,
            Arc::new(AtomicU64::new(0)),
            0,
            LiveReads::new(),
            Arc::default(),
        );
        let mut traversal = PollingTraversal::new(chain, Arc::new(RollupConfig::default()));
        block_on(traversal.reset(BlockNumHash { number: origin, hash: B256::ZERO }, SystemConfig::default()))
            .unwrap();
        traversal
    }

    /// Waits until the prefetcher holds the block with hash `hash`.
    fn wait_read(prefetch: &Prefetcher, hash: B256) {
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while prefetch.by_hash(&hash).is_none() {
            assert!(Instant::now() < deadline, "block {hash} never read");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    const SCHEDULE: BlobSchedule =
        BlobSchedule { genesis_time: 0, seconds_per_slot: 12, batch_inbox: alloy_primitives::Address::ZERO };

    /// The derivation fuzzer's trigger: L1's head is a 3-deep side branch (from #27) while the
    /// finalized label is the main chain's #28, the node restarts, and L1's heads go back to the
    /// main chain. The side branch's #27 and #28 were read by number at or below the finalized
    /// number, but they are never served as finalized: traversal moves onto the main chain.
    #[test]
    fn a_finalized_label_off_the_side_branch_is_not_trusted() {
        let node = TestL1::new(27, 28, NO_FORK);
        let l1 = L1Client::new(&serve_test_l1(Arc::clone(&node)), "http://127.0.0.1:1").unwrap();
        // The restarted node's prefetcher reads the label and the side branch by number.
        let prefetch = Arc::new(Prefetcher::start(l1.clone(), SCHEDULE));
        prefetch.advance(26);
        prefetch.set_head(29);
        wait_read(&prefetch, info_on(29, 27).hash);
        for number in [27, 28] {
            assert!(prefetch.by_number(number).is_none(), "side branch #{number} served by number");
        }
        // L1 is back on the main chain.
        node.fork.store(NO_FORK, std::sync::atomic::Ordering::SeqCst);
        prefetch.set_head(30);
        let mut traversal = traversal(&l1, &prefetch, 26);
        for number in [27, 28] {
            block_on(traversal.advance_origin()).unwrap();
            assert_eq!(traversal.origin().map(|origin| origin.hash), Some(header(number).hash_slow()));
        }
    }

    /// A 3-deep L1 reorg above finalized: the first read after it sees the new branch, and
    /// traversal reports the reorg, as base-consensus's would.
    #[test]
    fn a_reorg_above_finalized_resets_at_the_first_read() {
        let node = TestL1::new(NO_FORK, 5, NO_FORK);
        let l1 = L1Client::new(&serve_test_l1(Arc::clone(&node)), "http://127.0.0.1:1").unwrap();
        let prefetch = Arc::new(Prefetcher::start(l1.clone(), SCHEDULE));
        prefetch.advance(8);
        prefetch.set_head(10);
        wait_read(&prefetch, header(10).hash_slow());
        let mut traversal = traversal(&l1, &prefetch, 7);
        block_on(traversal.advance_origin()).unwrap();
        assert_eq!(traversal.origin().map(|origin| origin.hash), Some(header(8).hash_slow()));
        // L1 reorgs #8 to #10 and grows to #11 on the new branch.
        node.fork.store(8, std::sync::atomic::Ordering::SeqCst);
        prefetch.set_head(11);
        let error = block_on(traversal.advance_origin()).unwrap_err();
        assert_eq!(
            error,
            ResetError::ReorgDetected(header(8).hash_slow(), info_on(9, 8).parent_hash).reset(),
            "{error:?}"
        );
    }

    #[test]
    fn lru_evicts_the_least_recently_used() {
        let mut lru = Lru::new(2);
        lru.put(1, "a");
        lru.put(2, "b");
        assert_eq!(lru.get(&1), Some(&"a"));
        lru.put(3, "c");
        assert_eq!(lru.get(&2), None, "2 was used least recently");
        assert_eq!((lru.get(&1).copied(), lru.get(&3).copied()), (Some("a"), Some("c")));
        lru.put(1, "a2");
        lru.put(4, "d");
        assert_eq!(
            (lru.get(&1).copied(), lru.get(&3).copied(), lru.get(&4).copied()),
            (Some("a2"), None, Some("d"))
        );
    }

    #[test]
    fn l1_not_found_resets_by_hash_and_waits_by_number() {
        let by_hash: PipelineErrorKind = L1Error::BlockNotFound(B256::ZERO.into()).into();
        assert!(matches!(by_hash, PipelineErrorKind::Reset(_)));
        let by_number: PipelineErrorKind = L1Error::BlockNotFound(7u64.into()).into();
        assert!(matches!(by_number, PipelineErrorKind::Temporary(_)));
        let l2: PipelineErrorKind = L2ProviderError::BlockNotFound(7).into();
        assert!(matches!(l2, PipelineErrorKind::Reset(_)));
    }

    /// Blobs read ahead for a block past finalized are served while the block is canonical (the
    /// L1 node has it at its number, or it is the L1 head just reported); once it is reorged out
    /// they come from the beacon, as base-consensus reads them (here the beacon is unreachable, so
    /// that read fails).
    #[test]
    fn prefetched_blobs_of_a_reorged_out_block_come_from_the_beacon() {
        let blob_hash = B256::repeat_byte(7);
        let prefetched = |header: Header| Prefetched {
            info: BlockInfo::new(header.hash_slow(), header.number, header.parent_hash, header.timestamp),
            finalized: false,
            header,
            transactions: None,
            receipts: Vec::new(),
            blobs: HashMap::from([(blob_hash, Box::new(Blob::repeat_byte(1)))]),
        };
        let canonical = prefetched(header(6));
        let orphan = prefetched(Header { extra_data: vec![1].into(), ..header(7) });
        let (canonical_info, orphan_info) = (canonical.info, orphan.info);
        let prefetch = Arc::new(Prefetcher::holding(vec![canonical, orphan]));
        let l1 = L1Client::new(&serve_l1(), "http://127.0.0.1:1").unwrap();
        let head = Arc::new(Mutex::new(B256::ZERO));
        let mut blobs = BeaconBlobProvider::new(
            l1,
            Some(prefetch),
            LiveReads::new(),
            Arc::clone(&head),
            0,
            12,
            Arc::default(),
        );

        let served = block_on(blobs.get_and_validate_blobs(&canonical_info, &[blob_hash])).unwrap();
        assert_eq!(served, vec![Box::new(Blob::repeat_byte(1))]);
        let refetched = block_on(blobs.get_and_validate_blobs(&orphan_info, &[blob_hash]));
        assert!(
            matches!(refetched, Err(BlobProviderError::Backend(_))),
            "the orphan's blobs did not come from the beacon"
        );
        // The L1 head the watcher just reported is served without asking the L1 node.
        *head.lock().unwrap() = orphan_info.hash;
        let served = block_on(blobs.get_and_validate_blobs(&orphan_info, &[blob_hash])).unwrap();
        assert_eq!(served, vec![Box::new(Blob::repeat_byte(1))]);
    }

    /// Blobs read ahead for a block past finalized are served without a canonicality read when
    /// the chain provider's last live read of its number answered its hash. A different answer,
    /// or none, falls back to that read; and a reset forgets the answers.
    #[test]
    fn a_live_read_of_the_block_stands_for_the_canonicality_read() {
        let blob_hash = B256::repeat_byte(7);
        let prefetched = |header: Header| Prefetched {
            info: BlockInfo::new(header.hash_slow(), header.number, header.parent_hash, header.timestamp),
            finalized: false,
            header,
            transactions: None,
            receipts: Vec::new(),
            blobs: HashMap::from([(blob_hash, Box::new(Blob::repeat_byte(1)))]),
        };
        let (main, orphan, unread) = (prefetched(header(7)), prefetched(header_on(8, 8)), prefetched(header(9)));
        let (main_info, orphan_info, unread_info) = (main.info, orphan.info, unread.info);
        let prefetch = Arc::new(Prefetcher::holding(vec![main, orphan, unread]));
        let node = TestL1::new(NO_FORK, 5, NO_FORK);
        let l1 = L1Client::new(&serve_test_l1(Arc::clone(&node)), "http://127.0.0.1:1").unwrap();
        let live = LiveReads::new();
        let mut chain =
            L1ChainProvider::new(l1.clone(), None, true, Arc::new(AtomicU64::new(0)), 0, live.clone(), Arc::default());
        let mut blobs = BeaconBlobProvider::new(
            l1,
            Some(prefetch),
            live.clone(),
            Arc::new(Mutex::new(B256::ZERO)),
            0,
            12,
            Arc::default(),
        );
        let calls = || node.calls.load(std::sync::atomic::Ordering::SeqCst);
        let blob = vec![Box::new(Blob::repeat_byte(1))];

        // A recorded match: served with no RPC.
        for number in [7, 8] {
            block_on(chain.block_info_by_number(number)).unwrap();
        }
        let before = calls();
        assert_eq!(block_on(blobs.get_and_validate_blobs(&main_info, &[blob_hash])).unwrap(), blob);
        assert_eq!(calls(), before, "a recorded match made an RPC");
        // A recorded mismatch: the canonicality read finds #8 reorged out, so the beacon (here
        // unreachable) is asked.
        let fetched = block_on(blobs.get_and_validate_blobs(&orphan_info, &[blob_hash]));
        assert!(matches!(fetched, Err(BlobProviderError::Backend(_))), "{fetched:?}");
        assert_eq!(calls(), before + 1, "a recorded mismatch skipped the canonicality read");
        // No entry: the canonicality read finds #9 canonical.
        assert_eq!(block_on(blobs.get_and_validate_blobs(&unread_info, &[blob_hash])).unwrap(), blob);
        assert_eq!(calls(), before + 2, "no entry skipped the canonicality read");
        // A reset forgets the answers: #7 is read again.
        live.clear();
        assert_eq!(block_on(blobs.get_and_validate_blobs(&main_info, &[blob_hash])).unwrap(), blob);
        assert_eq!(calls(), before + 3, "a cleared entry skipped the canonicality read");
    }

    #[test]
    fn slots_from_genesis_and_slot_time() {
        assert_eq!(BeaconBlobProvider::slot(100, 12, 136), Ok(3));
        assert_eq!(BeaconBlobProvider::slot(100, 12, 99), Err(BlobProviderError::SlotDerivation));
        assert_eq!(BeaconBlobProvider::slot(0, 0, 12), Err(BlobProviderError::SlotDerivation));
    }
}
