//! The derivation pipeline: base-consensus-derive's pipeline built the way base-consensus's
//! node builds it (`OnlinePipeline`), over this crate's L1 client and the in-process execution
//! layer, behind synchronous wrappers.

mod providers;
use providers::{LiveReads, SystemConfigs};
#[cfg(test)]
mod replay;
pub use providers::{BeaconBlobProvider, EngineL2Provider, L1ChainProvider, L2ProviderError};

use std::{
    future::Future,
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll, Waker},
    time::Instant,
};

use alloy_genesis::ChainConfig;
use alloy_primitives::{Address, B256};
use base_common_genesis::{RollupConfig, SystemConfig};
use base_consensus_derive::{
    DerivationPipeline, EthereumDataSource, OriginProvider, Pipeline, PipelineBuilder,
    PipelineErrorKind, PipelineResult, PolledAttributesQueueStage, Signal, SignalReceiver,
    StatefulAttributesBuilder, StepResult,
};
use base_protocol::{AttributesWithParent, BlockInfo, L2BlockInfo};

use base_common_consensus::BaseBlock;

use crate::{
    Engine, RpcBlock,
    l1::{BlobSchedule, L1Client, Prefetcher},
};

/// Polls `future` to completion. Every future the pipeline awaits ends in this crate's providers,
/// which answer synchronously, so the first poll completes it; anything else is a bug.
pub fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    match future.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("a derivation future is pending: providers must answer synchronously"),
    }
}

/// Wall-clock marks for the live tip test: (event, L1 block number, time).
#[cfg(test)]
pub(crate) static TRACE: std::sync::Mutex<Vec<(&str, u64, std::time::SystemTime)>> = std::sync::Mutex::new(Vec::new());

/// Records `event` for L1 block `number` in [`TRACE`].
#[cfg(test)]
pub(crate) fn trace(event: &'static str, number: u64) {
    TRACE.lock().expect("trace").push((event, number, std::time::SystemTime::now()));
}

/// The L1 settings derivation needs besides the endpoints, as base-consensus's `L1Config`.
#[derive(Debug, Clone)]
pub struct L1Config {
    /// The L1 chain's configuration (fork and blob schedule), for the L1 info transaction.
    pub chain: Arc<ChainConfig>,
    /// Take block hashes from the L1 RPC without checking them (base-consensus's default: true).
    pub trust_rpc: bool,
    /// The slot duration in seconds, instead of the beacon's `/eth/v1/config/spec`.
    pub slot_duration_override: Option<u64>,
    /// L1 blocks to keep from the L1 head (`verifier_l1_confs`); 0 for none.
    pub verifier_l1_confs: u64,
    /// The sender L1 data-availability transactions are filtered by, instead of the batcher.
    pub da_batcher_sender_override: Option<Address>,
    /// Read finalized L1 blocks, receipts and blobs ahead of the pipeline.
    pub prefetch: bool,
}

impl L1Config {
    /// base-consensus's defaults for an L1 chain: trusted RPC, the beacon's slot duration, no
    /// confirmation depth, no sender override; with read-ahead.
    pub const fn new(chain: Arc<ChainConfig>) -> Self {
        Self {
            chain,
            trust_rpc: true,
            slot_duration_override: None,
            verifier_l1_confs: 0,
            da_batcher_sender_override: None,
            prefetch: true,
        }
    }
}

/// Time spent in one kind of work, and how often.
#[derive(Debug, Default)]
pub(crate) struct Timer {
    nanos: AtomicU64,
    count: AtomicU64,
}

impl Timer {
    pub(crate) fn add(&self, started: Instant) {
        let nanos = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.nanos.fetch_add(nanos, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
    }

    fn read(&self) -> (u64, u64) {
        (self.nanos.load(Ordering::Relaxed), self.count.load(Ordering::Relaxed))
    }
}

/// Counters the providers keep, for [`DerivationStats`].
#[derive(Debug, Default)]
pub(crate) struct Stats {
    pub(crate) l1_rpc: Timer,
    pub(crate) beacon: Timer,
    pub(crate) l2: Timer,
    pub(crate) step: Timer,
    prefetch_hits: AtomicU64,
    prefetch_misses: AtomicU64,
}

impl Stats {
    pub(crate) fn count_prefetch(&self, hit: bool) {
        let counter = if hit { &self.prefetch_hits } else { &self.prefetch_misses };
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

/// Where derivation's time went since it started: totals in nanoseconds and call counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DerivationStats {
    /// Pipeline steps, and their whole time (everything below happens inside steps, except
    /// what the prefetcher does on its own threads).
    pub step: (u64, u64),
    /// L1 execution RPC requests the providers waited on (not the prefetcher's).
    pub l1_rpc: (u64, u64),
    /// Beacon blob requests the providers waited on, KZG checks included.
    pub beacon: (u64, u64),
    /// Execution layer reads (`eth_getBlockBy*` with full transactions, parsed).
    pub l2: (u64, u64),
    /// Provider lookups the prefetcher answered.
    pub prefetch_hits: u64,
    /// Provider lookups by hash it could not answer.
    pub prefetch_misses: u64,
}

type Chain = L1ChainProvider;
type L2 = EngineL2Provider;
type Data = EthereumDataSource<Chain, BeaconBlobProvider>;
type Builder = StatefulAttributesBuilder<Chain, L2>;
type Inner = DerivationPipeline<PolledAttributesQueueStage<Data, Chain, L2, Builder>, L2>;

/// The derivation pipeline over L1 and the in-process execution layer.
///
/// It starts without an origin: the driver sends a [`Signal::Reset`] with the safe head first,
/// as base-consensus does.
#[derive(Debug)]
pub struct Derivation {
    pipeline: Inner,
    prefetch: Option<Arc<Prefetcher>>,
    l1_head: Arc<AtomicU64>,
    /// The hash of that head, so the blob provider can serve its read-ahead blobs unchecked.
    l1_head_hash: Arc<std::sync::Mutex<B256>>,
    system_configs: SystemConfigs,
    /// The chain provider's live by-number answers, cleared on reset and on a new L1 head.
    live_reads: LiveReads,
    stats: Arc<Stats>,
}

impl Derivation {
    /// Builds the pipeline. Reads the beacon's genesis time and (unless overridden) slot
    /// duration, which base-consensus also reads once at start.
    pub fn new(
        rollup: Arc<RollupConfig>,
        l1_config: L1Config,
        l1: L1Client,
        engine: Arc<dyn Engine>,
    ) -> Result<Self, String> {
        let genesis_time =
            l1.beacon().genesis_time().map_err(|error| format!("beacon genesis time: {error}"))?;
        let seconds_per_slot = match l1_config.slot_duration_override {
            Some(seconds) => seconds,
            None => l1.beacon().seconds_per_slot().map_err(|error| format!("beacon spec: {error}"))?,
        };
        let stats = Arc::new(Stats::default());
        let l1_head = Arc::new(AtomicU64::new(0));
        let l1_head_hash = Arc::new(std::sync::Mutex::new(B256::ZERO));
        let prefetch = l1_config.prefetch.then(|| {
            let schedule =
                BlobSchedule { genesis_time, seconds_per_slot, batch_inbox: rollup.batch_inbox_address };
            Arc::new(Prefetcher::start(l1.clone(), schedule))
        });
        let live_reads = LiveReads::new();
        let chain = L1ChainProvider::new(
            l1.clone(),
            prefetch.clone(),
            l1_config.trust_rpc,
            Arc::clone(&l1_head),
            l1_config.verifier_l1_confs,
            live_reads.clone(),
            Arc::clone(&stats),
        );
        let system_configs = SystemConfigs::new();
        let l2 = EngineL2Provider::new(engine, Arc::clone(&rollup), system_configs.clone(), Arc::clone(&stats));
        let blobs = BeaconBlobProvider::new(
            l1,
            prefetch.clone(),
            live_reads.clone(),
            Arc::clone(&l1_head_hash),
            genesis_time,
            seconds_per_slot,
            Arc::clone(&stats),
        );
        let attributes = StatefulAttributesBuilder::new(
            Arc::clone(&rollup),
            Arc::clone(&l1_config.chain),
            l2.clone(),
            chain.clone(),
        );
        let data = EthereumDataSource::new_from_parts(chain.clone(), blobs, &rollup);
        let pipeline = PipelineBuilder::new()
            .rollup_config(rollup)
            .dap_source(data)
            .l2_chain_provider(l2)
            .chain_provider(chain)
            .builder(attributes)
            .origin(BlockInfo::default())
            .da_batcher_sender_override(l1_config.da_batcher_sender_override)
            .build_polled();
        Ok(Self { pipeline, prefetch, l1_head, l1_head_hash, system_configs, live_reads, stats })
    }

    /// Steps the pipeline once from the safe head `cursor`.
    pub fn step(&mut self, cursor: L2BlockInfo) -> StepResult {
        let started = Instant::now();
        let result = block_on(self.pipeline.step(cursor));
        self.stats.step.add(started);
        self.advance_prefetch();
        result
    }

    /// The next prepared attributes.
    pub fn peek(&self) -> Option<&AttributesWithParent> {
        self.pipeline.peek()
    }

    /// Sends the pipeline a reset, activation or flush signal.
    #[expect(clippy::result_large_err, reason = "the pipeline's own error type, passed through")]
    pub fn signal(&mut self, signal: Signal) -> PipelineResult<()> {
        if matches!(signal, Signal::Reset(_)) {
            self.live_reads.clear();
        }
        let result = block_on(self.pipeline.signal(signal));
        self.advance_prefetch();
        result
    }

    /// The L1 block the pipeline reads, if it has one.
    pub fn origin(&self) -> Option<BlockInfo> {
        self.pipeline.origin()
    }

    /// The rollup config.
    pub fn rollup_config(&self) -> &RollupConfig {
        self.pipeline.rollup_config()
    }

    /// The system config of the L2 block with hash `hash`, from the execution layer.
    #[expect(clippy::result_large_err, reason = "the pipeline's own error type, passed through")]
    pub fn system_config_by_l2_hash(&mut self, hash: B256) -> Result<SystemConfig, PipelineErrorKind> {
        block_on(self.pipeline.system_config_by_l2_hash(hash))
    }

    /// Hands over an L2 block the driver read from the EL (with full transactions, as
    /// [`crate::l2_block`] returns it), so the attributes built on it take its system config from
    /// here instead of reading it again. Only the header and the first transaction (the L1 info
    /// deposit) are used, keyed by the block's hash.
    pub fn seed_l2_block(&self, block: &RpcBlock) {
        let first = block.transactions.as_transactions().and_then(|txs| txs.first());
        let body = first.map(|tx| tx.inner.inner.inner().clone()).into_iter().collect();
        let partial = BaseBlock::new(block.header.inner.clone(), alloy_consensus::BlockBody { transactions: body, ommers: Vec::new(), withdrawals: None });
        self.system_configs.seed(block.header.hash, &partial, self.pipeline.rollup_config());
    }

    /// Records the L1 head the L1 watcher saw, for the confirmation depth
    /// (`verifier_l1_confs`); base-consensus's `L1HeadNumber`.
    /// The prefetcher also reads up to this head, so at the chain tip a new L1 block's
    /// receipts, transactions and blobs are fetched while the pipeline reads its header.
    /// A new head forgets the live by-number answers, which may predate an L1 reorg it reports.
    pub fn set_l1_head(&self, head: BlockInfo) {
        self.l1_head.store(head.number, Ordering::Relaxed);
        let previous = std::mem::replace(&mut *self.l1_head_hash.lock().expect("L1 head hash"), head.hash);
        if previous != head.hash {
            self.live_reads.clear();
        }
        if let Some(prefetch) = &self.prefetch {
            prefetch.set_head(head.number);
        }
    }

    /// Where derivation's time went so far.
    pub fn stats(&self) -> DerivationStats {
        let stats = &self.stats;
        DerivationStats {
            step: stats.step.read(),
            l1_rpc: stats.l1_rpc.read(),
            beacon: stats.beacon.read(),
            l2: stats.l2.read(),
            prefetch_hits: stats.prefetch_hits.load(Ordering::Relaxed),
            prefetch_misses: stats.prefetch_misses.load(Ordering::Relaxed),
        }
    }

    fn advance_prefetch(&self) {
        if let (Some(prefetch), Some(origin)) = (&self.prefetch, self.pipeline.origin()) {
            prefetch.advance(origin.number + 1);
        }
    }
}

/// The prepared attributes, oldest first (`next` removes one).
impl Iterator for Derivation {
    type Item = AttributesWithParent;

    fn next(&mut self) -> Option<AttributesWithParent> {
        self.pipeline.next()
    }
}

impl crate::Pipeline for Derivation {
    fn step(&mut self, cursor: L2BlockInfo) -> StepResult {
        Self::step(self, cursor)
    }

    fn next(&mut self) -> Option<AttributesWithParent> {
        Iterator::next(self)
    }

    fn signal(&mut self, signal: Signal) -> PipelineResult<()> {
        Self::signal(self, signal)
    }

    fn origin(&self) -> Option<BlockInfo> {
        Self::origin(self)
    }

    fn seed_l2_block(&self, block: &RpcBlock) {
        Self::seed_l2_block(self, block);
    }
}
