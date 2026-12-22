use std::{
    any::Any,
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
    panic::AssertUnwindSafe,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use alloy_consensus::{EMPTY_ROOT_HASH, Header};
use alloy_eips::{
    BlockId, BlockNumberOrTag, eip2718::Encodable2718, eip4844::FIELD_ELEMENTS_PER_BLOB,
};
use alloy_network::Network;
use alloy_primitives::{Address, B64, B256, Bytes, keccak256};
use alloy_provider::Provider;
use alloy_rlp::Decodable;
use alloy_rpc_types::{Block, debug::ExecutionWitness};
use alloy_transport::{TransportError, TransportErrorKind};
use ark_ff::{BigInteger, PrimeField};
use base_common_consensus::{HoloceneExtraData, JovianExtraData, Predeploys};
use base_common_genesis::BaseFeature;
use base_common_network::Base;
use base_common_rpc_types_engine::BasePayloadAttributes;
use base_consensus_providers::BlobWithCommitmentAndProof;
use base_proof::{Hint, HintType, ROOTS_OF_UNITY};
use base_proof_preimage::{PreimageKey, PreimageKeyType};
use base_protocol::{BlockInfo, OutputRoot};
use futures::FutureExt;
use tokio::sync::{Semaphore, watch};
use tracing::{debug, error, warn};

use crate::{
    HostConfig, HostError, HostProviders, Metrics, Result, SharedKeyValueStore, store_ordered_trie,
};

const HOST_SERVER_TARGET: &str = "host_server";
const PAYLOAD_WITNESS_PREFETCH_LOOKAHEAD_BLOCKS: u64 = 10;
const PAYLOAD_WITNESS_PREFETCH_MAX_IN_FLIGHT: usize = 10;
const PAYLOAD_WITNESS_PREFETCH_MAX_READY: usize = 16;
const PAYLOAD_WITNESS_PREFETCH_MAX_SCHEDULED_BLOCKS: usize = 128;
const PAYLOAD_WITNESS_PREFETCH_MAX_SCHEDULED_LOOKAHEADS: usize = 128;
const PAYLOAD_WITNESS_PREFETCH_PREIMAGE_WRITE_BATCH_SIZE: usize = 1024;
/// Deadline for a single `debug_executePayload` call.
pub const PAYLOAD_WITNESS_RPC_TIMEOUT: Duration = Duration::from_secs(300);
/// JSON-RPC error code jsonrpsee returns when a response exceeds the server's size limit.
pub(crate) const OVERSIZED_RESPONSE_CODE: i64 = -32008;
/// JSON-RPC error code for an unsupported method.
pub(crate) const METHOD_NOT_FOUND_CODE: i64 = -32601;
/// JSON-RPC error code for invalid method parameters.
pub(crate) const INVALID_PARAMS_CODE: i64 = -32602;
const L1_HEADER_PREFETCH_LOOKBEHIND_BLOCKS: u64 = 512;
// Keep several lookbehind windows ready without retaining every header seen by a long proof. Raw
// L1 headers are hundreds of bytes each, so this bounds cached header bytes to a few MiB.
const L1_HEADER_PREFETCH_MAX_READY: usize = 4096;
const L1_HEADER_PREFETCH_MAX_IN_FLIGHT: usize = 32;
// Scheduled entries are just block numbers, but failed prefetches remove them while holding the
// cache mutex. Keep the bound close to the active lookbehind window so failed RPC bursts do not scan
// a long history of already-prefetched blocks.
const L1_HEADER_PREFETCH_MAX_SCHEDULED_BLOCKS: usize = 4096;

#[derive(Debug, Default)]
struct PayloadWitnessPrefetchState {
    ready: HashMap<B256, B256>,
    ready_order: VecDeque<B256>,
    scheduled_blocks: HashSet<u64>,
    scheduled_block_order: VecDeque<u64>,
    scheduled_lookaheads: HashSet<B256>,
    scheduled_lookahead_order: VecDeque<B256>,
    // Claims on a payload's RPC, keyed by parent hash, held by a prefetch (bounded by its semaphore)
    // or by the foreground hint handler (one at a time). Waiters are woken when the sender in
    // `InFlightGuard` is dropped.
    in_flight: HashMap<B256, (B256, watch::Receiver<()>)>,
}

#[derive(Debug)]
struct PayloadWitnessPrefetchInner {
    cfg: Arc<HostConfig>,
    providers: Arc<HostProviders>,
    state: Mutex<PayloadWitnessPrefetchState>,
    semaphore: Semaphore,
    without_bytecode_unsupported: AtomicBool,
}

/// Best-effort host-only prefetch cache for `debug_executePayload` witnesses.
///
/// The guest still sends and validates the real `L2PayloadWitness` hint. Prefetch results are only
/// used to skip the foreground RPC when the prefetched payload attributes match the hinted payload
/// attributes for the same parent block hash.
#[derive(Debug, Clone)]
pub(crate) struct PayloadWitnessPrefetcher {
    inner: Arc<PayloadWitnessPrefetchInner>,
}

impl PayloadWitnessPrefetcher {
    pub(crate) fn new(cfg: Arc<HostConfig>, providers: Arc<HostProviders>) -> Self {
        Self {
            inner: Arc::new(PayloadWitnessPrefetchInner {
                cfg,
                providers,
                state: Mutex::new(PayloadWitnessPrefetchState::default()),
                semaphore: Semaphore::new(PAYLOAD_WITNESS_PREFETCH_MAX_IN_FLIGHT),
                without_bytecode_unsupported: AtomicBool::new(false),
            }),
        }
    }

    pub(crate) fn without_bytecode_unsupported(&self) -> &AtomicBool {
        &self.inner.without_bytecode_unsupported
    }

    pub(crate) fn is_without_bytecode_unsupported(&self) -> bool {
        self.inner.without_bytecode_unsupported.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn take_ready(&self, parent_block_hash: B256, payload_attributes_digest: B256) -> bool {
        Self::take_ready_locked(
            &mut self.lock_state(),
            parent_block_hash,
            payload_attributes_digest,
        )
    }

    fn take_ready_locked(
        state: &mut PayloadWitnessPrefetchState,
        parent_block_hash: B256,
        payload_attributes_digest: B256,
    ) -> bool {
        if state.ready.get(&parent_block_hash) != Some(&payload_attributes_digest) {
            return false;
        }
        state.ready.remove(&parent_block_hash);
        state.ready_order.retain(|hash| hash != &parent_block_hash);
        true
    }

    /// Serves the hint from a finished prefetch, waiting for one of the same payload that is still
    /// in flight. Otherwise returns `Err` so the caller fetches the witness itself, holding a claim
    /// (when none conflicts) that makes a prefetch starting later skip this payload.
    ///
    /// The ready check, in-flight check and claim happen under one lock, so a foreground request
    /// and a prefetch can never both issue `debug_executePayload` for the same payload.
    async fn take_ready_or_claim(
        &self,
        parent_block_hash: B256,
        payload_attributes_digest: B256,
    ) -> std::result::Result<(), Option<InFlightGuard>> {
        loop {
            let mut rx = {
                let mut state = self.lock_state();
                if Self::take_ready_locked(&mut state, parent_block_hash, payload_attributes_digest)
                {
                    return Ok(());
                }
                match state.in_flight.get(&parent_block_hash) {
                    Some((digest, rx)) if *digest == payload_attributes_digest => rx.clone(),
                    // A prefetch for different attributes can't serve this hint.
                    Some(_) => return Err(None),
                    None => {
                        return Err(Some(self.claim_locked(
                            &mut state,
                            parent_block_hash,
                            payload_attributes_digest,
                        )));
                    }
                }
            };
            // The sender never sends; this resolves once the prefetch drops its claim, after
            // marking the witness ready on success. On failure the next pass claims it instead.
            let _ = rx.changed().await;
        }
    }

    /// Claims the payload for a prefetch unless it is already ready or claimed.
    fn mark_in_flight(
        &self,
        parent_block_hash: B256,
        payload_attributes_digest: B256,
    ) -> Option<InFlightGuard> {
        let mut state = self.lock_state();
        if state.ready.contains_key(&parent_block_hash)
            || state.in_flight.contains_key(&parent_block_hash)
        {
            return None;
        }
        Some(self.claim_locked(&mut state, parent_block_hash, payload_attributes_digest))
    }

    fn claim_locked(
        &self,
        state: &mut PayloadWitnessPrefetchState,
        parent_block_hash: B256,
        payload_attributes_digest: B256,
    ) -> InFlightGuard {
        let (tx, rx) = watch::channel(());
        state.in_flight.insert(parent_block_hash, (payload_attributes_digest, rx));
        InFlightGuard { prefetcher: self.clone(), parent_block_hash, _tx: tx }
    }

    pub(crate) async fn schedule_lookahead(
        &self,
        kv: SharedKeyValueStore,
        parent_block_hash: B256,
    ) {
        if !self.inner.cfg.prover.enable_experimental_witness_endpoint {
            return;
        }
        if !self.mark_lookahead_scheduled(parent_block_hash) {
            return;
        }

        let prefetcher = self.clone();
        std::mem::drop(tokio::spawn(async move {
            let result = AssertUnwindSafe(async move {
                let mut scheduled_guard =
                    ScheduledLookaheadGuard::new(prefetcher.clone(), parent_block_hash);
                if prefetcher.schedule_lookahead_inner(kv, parent_block_hash).await {
                    scheduled_guard.keep_scheduled();
                }
            })
            .catch_unwind()
            .await;

            if let Err(panic) = result {
                warn!(
                    target: HOST_SERVER_TARGET,
                    ?parent_block_hash,
                    panic = %panic_payload_message(panic.as_ref()),
                    "payload witness lookahead task panicked"
                );
            }
        }));
    }

    async fn schedule_lookahead_inner(
        &self,
        kv: SharedKeyValueStore,
        parent_block_hash: B256,
    ) -> bool {
        let parent_block = match self.inner.providers.l2.get_block_by_hash(parent_block_hash).await
        {
            Ok(Some(block)) => block,
            Ok(None) => {
                debug!(
                    target: HOST_SERVER_TARGET,
                    ?parent_block_hash,
                    "payload witness prefetch skipped: parent block not found"
                );
                return false;
            }
            Err(err) => {
                debug!(
                    target: HOST_SERVER_TARGET,
                    ?parent_block_hash,
                    error = %err,
                    "payload witness prefetch skipped: failed to fetch parent block"
                );
                return false;
            }
        };

        // The witness hint identifies the current payload by parent hash plus payload
        // attributes, so the current payload number is the parent block number plus one.
        let parent_block_number = parent_block.header.inner.number;
        let Some(current_block_number) = parent_block_number.checked_add(1) else {
            debug!(
                target: HOST_SERVER_TARGET,
                parent_block_number,
                "payload witness prefetch skipped: block number overflow"
            );
            return false;
        };
        let Some(first_prefetch_block) = current_block_number.checked_add(1) else {
            debug!(
                target: HOST_SERVER_TARGET,
                current_block_number,
                "payload witness prefetch skipped: no future block number available"
            );
            return false;
        };
        let last_prefetch_block =
            current_block_number.saturating_add(PAYLOAD_WITNESS_PREFETCH_LOOKAHEAD_BLOCKS);

        for block_number in first_prefetch_block..=last_prefetch_block {
            self.spawn_prefetch_block(Arc::clone(&kv), block_number);
        }

        true
    }

    fn spawn_prefetch_block(&self, kv: SharedKeyValueStore, block_number: u64) {
        if !self.mark_block_scheduled(block_number) {
            return;
        }

        let prefetcher = self.clone();
        std::mem::drop(tokio::spawn(async move {
            let result =
                AssertUnwindSafe(prefetcher.prefetch_block(kv, block_number)).catch_unwind().await;

            if let Err(panic) = result {
                warn!(
                    target: HOST_SERVER_TARGET,
                    block_number,
                    panic = %panic_payload_message(panic.as_ref()),
                    "payload witness prefetch task panicked"
                );
            }
        }));
    }

    fn mark_block_scheduled(&self, block_number: u64) -> bool {
        let mut state = self.lock_state();
        if state.scheduled_blocks.contains(&block_number) {
            return false;
        }

        while state.scheduled_blocks.len() >= PAYLOAD_WITNESS_PREFETCH_MAX_SCHEDULED_BLOCKS {
            let Some(oldest) = state.scheduled_block_order.pop_front() else {
                break;
            };
            state.scheduled_blocks.remove(&oldest);
        }

        state.scheduled_blocks.insert(block_number);
        state.scheduled_block_order.push_back(block_number);

        true
    }

    fn unmark_block_scheduled(&self, block_number: u64) {
        let mut state = self.lock_state();
        state.scheduled_blocks.remove(&block_number);
        state.scheduled_block_order.retain(|scheduled| scheduled != &block_number);
    }

    fn mark_lookahead_scheduled(&self, parent_block_hash: B256) -> bool {
        let mut state = self.lock_state();
        if state.scheduled_lookaheads.contains(&parent_block_hash) {
            return false;
        }

        while state.scheduled_lookaheads.len() >= PAYLOAD_WITNESS_PREFETCH_MAX_SCHEDULED_LOOKAHEADS
        {
            let Some(oldest) = state.scheduled_lookahead_order.pop_front() else {
                break;
            };
            state.scheduled_lookaheads.remove(&oldest);
        }

        state.scheduled_lookaheads.insert(parent_block_hash);
        state.scheduled_lookahead_order.push_back(parent_block_hash);

        true
    }

    fn unmark_lookahead_scheduled(&self, parent_block_hash: B256) {
        let mut state = self.lock_state();
        state.scheduled_lookaheads.remove(&parent_block_hash);
        state.scheduled_lookahead_order.retain(|scheduled| scheduled != &parent_block_hash);
    }

    fn mark_ready(&self, parent_block_hash: B256, payload_attributes_digest: B256) {
        let mut state = self.lock_state();
        if state.ready.remove(&parent_block_hash).is_some() {
            state.ready_order.retain(|hash| hash != &parent_block_hash);
        }

        while state.ready.len() >= PAYLOAD_WITNESS_PREFETCH_MAX_READY {
            let Some(oldest) = state.ready_order.pop_front() else {
                break;
            };
            state.ready.remove(&oldest);
        }

        state.ready.insert(parent_block_hash, payload_attributes_digest);
        state.ready_order.push_back(parent_block_hash);
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, PayloadWitnessPrefetchState> {
        // The prefetch cache is best-effort, and every mutation under this lock is an individual
        // collection insert or remove. Recovering from poisoning can leave a stale cache entry, but
        // it cannot leave structurally invalid state that affects proof correctness.
        self.inner.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    async fn prefetch_block(&self, kv: SharedKeyValueStore, block_number: u64) {
        let mut scheduled_guard = ScheduledBlockGuard::new(self.clone(), block_number);
        if self.prefetch_block_inner(kv, block_number).await {
            scheduled_guard.keep_scheduled();
        }
    }

    async fn prefetch_block_inner(&self, kv: SharedKeyValueStore, block_number: u64) -> bool {
        // Scheduled tasks wait here, so the semaphore bounds concurrent prefetch RPC work rather
        // than the number of detached tasks created by a lookahead.
        let _permit = match self.inner.semaphore.acquire().await {
            Ok(permit) => permit,
            Err(_) => return false,
        };

        let block = match self
            .inner
            .providers
            .l2
            .get_block_by_number(BlockNumberOrTag::Number(block_number))
            .full()
            .await
        {
            Ok(Some(block)) => block,
            Ok(None) => {
                debug!(
                    target: HOST_SERVER_TARGET,
                    block_number,
                    "payload witness prefetch skipped: block not found"
                );
                return false;
            }
            Err(err) => {
                debug!(
                    target: HOST_SERVER_TARGET,
                    block_number,
                    error = %err,
                    "payload witness prefetch skipped: failed to fetch block"
                );
                return false;
            }
        };

        let parent_block_hash = block.header.inner.parent_hash;
        let payload_attributes = match payload_attributes_from_l2_block(&self.inner.cfg, block) {
            Ok(payload_attributes) => payload_attributes,
            Err(err) => {
                debug!(
                    target: HOST_SERVER_TARGET,
                    block_number,
                    error = %err,
                    "payload witness prefetch skipped: failed to reconstruct payload attributes"
                );
                return false;
            }
        };
        // This is a best-effort duplicate-RPC guard; another task may still mark the same parent
        // ready before this task finishes.
        if self.lock_state().ready.contains_key(&parent_block_hash) {
            return false;
        }

        let payload_attributes_digest = match payload_attributes_digest(&payload_attributes) {
            Ok(digest) => digest,
            Err(err) => {
                warn!(
                    target: HOST_SERVER_TARGET,
                    block_number,
                    ?parent_block_hash,
                    error = %err,
                    "payload witness prefetch skipped: failed to digest payload attributes"
                );
                return false;
            }
        };

        // Lets a foreground request for the same payload wait for this prefetch instead of
        // issuing a duplicate RPC. Dropped after `mark_ready`, or on any failure path.
        let Some(_in_flight_guard) =
            self.mark_in_flight(parent_block_hash, payload_attributes_digest)
        else {
            return false;
        };

        let mut skip_full_witness = false;
        let execute_payload_response =
            match base_metrics::time!(Metrics::l2_proof_node_rpc_latency_seconds(), {
                fetch_payload_witness(
                    &self.inner.providers.l2,
                    parent_block_hash,
                    payload_attributes,
                    tokio::time::Instant::now() + PAYLOAD_WITNESS_RPC_TIMEOUT,
                    PAYLOAD_WITNESS_RPC_TIMEOUT,
                    Some(self.without_bytecode_unsupported()),
                    &mut skip_full_witness,
                )
                .await
            }) {
                Ok(response) => response,
                Err(err) => {
                    error!(
                        target: HOST_SERVER_TARGET,
                        block_number,
                        ?parent_block_hash,
                        error = %err,
                        "payload witness prefetch failed: debug_executePayload failed"
                    );
                    // Keep doomed blocks marked scheduled on terminal RPC errors so subsequent
                    // lookaheads do not repeatedly re-schedule the same failing block.
                    return is_terminal_proactive_rpc_error(&err);
                }
            };

        if let Err(err) =
            insert_execution_witness_preimages_batched(Arc::clone(&kv), execute_payload_response)
                .await
        {
            warn!(
                target: HOST_SERVER_TARGET,
                block_number,
                ?parent_block_hash,
                error = %err,
                "payload witness prefetch failed: preimage insertion failed"
            );
            return false;
        }

        self.mark_ready(parent_block_hash, payload_attributes_digest);

        true
    }
}

#[derive(Debug)]
struct InFlightGuard {
    prefetcher: PayloadWitnessPrefetcher,
    parent_block_hash: B256,
    _tx: watch::Sender<()>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        // `_tx` is dropped after this runs, waking waiters once the entry is gone.
        self.prefetcher.lock_state().in_flight.remove(&self.parent_block_hash);
    }
}

#[derive(Debug)]
struct ScheduledLookaheadGuard {
    prefetcher: PayloadWitnessPrefetcher,
    parent_block_hash: B256,
    keep_scheduled: bool,
}

impl ScheduledLookaheadGuard {
    const fn new(prefetcher: PayloadWitnessPrefetcher, parent_block_hash: B256) -> Self {
        Self { prefetcher, parent_block_hash, keep_scheduled: false }
    }

    const fn keep_scheduled(&mut self) {
        self.keep_scheduled = true;
    }
}

impl Drop for ScheduledLookaheadGuard {
    fn drop(&mut self) {
        if !self.keep_scheduled {
            self.prefetcher.unmark_lookahead_scheduled(self.parent_block_hash);
        }
    }
}

#[derive(Debug)]
struct ScheduledBlockGuard {
    prefetcher: PayloadWitnessPrefetcher,
    block_number: u64,
    keep_scheduled: bool,
}

impl ScheduledBlockGuard {
    const fn new(prefetcher: PayloadWitnessPrefetcher, block_number: u64) -> Self {
        Self { prefetcher, block_number, keep_scheduled: false }
    }

    const fn keep_scheduled(&mut self) {
        self.keep_scheduled = true;
    }
}

impl Drop for ScheduledBlockGuard {
    fn drop(&mut self) {
        if !self.keep_scheduled {
            self.prefetcher.unmark_block_scheduled(self.block_number);
        }
    }
}

#[derive(Debug, Default)]
struct L1HeaderPrefetchState {
    ready: HashMap<B256, Bytes>,
    ready_order: VecDeque<B256>,
    scheduled_blocks: HashSet<u64>,
    scheduled_block_order: VecDeque<u64>,
}

#[derive(Debug)]
struct L1HeaderCacheInner {
    state: Mutex<L1HeaderPrefetchState>,
    semaphore: Semaphore,
}

/// Shared host-only cache for L1 header prefetch results.
#[derive(Debug, Clone)]
pub(crate) struct L1HeaderCache {
    inner: Arc<L1HeaderCacheInner>,
}

impl L1HeaderCache {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(L1HeaderCacheInner {
                state: Mutex::new(L1HeaderPrefetchState::default()),
                semaphore: Semaphore::new(L1_HEADER_PREFETCH_MAX_IN_FLIGHT),
            }),
        }
    }

    fn get_ready(&self, hash: B256) -> Option<Bytes> {
        self.lock_state().ready.get(&hash).cloned()
    }

    fn mark_ready(&self, hash: B256, raw_header: Bytes) {
        let mut state = self.lock_state();
        if state.ready.remove(&hash).is_some() {
            state.ready_order.retain(|ready_hash| ready_hash != &hash);
        }

        while state.ready.len() >= L1_HEADER_PREFETCH_MAX_READY {
            let Some(oldest) = state.ready_order.pop_front() else {
                break;
            };
            state.ready.remove(&oldest);
        }

        state.ready.insert(hash, raw_header);
        state.ready_order.push_back(hash);
    }

    fn mark_blocks_scheduled<I>(&self, block_numbers: I) -> Vec<u64>
    where
        I: IntoIterator<Item = u64>,
    {
        let mut newly_scheduled = Vec::new();
        let mut state = self.lock_state();

        // Schedule a bounded lookbehind batch while holding the mutex once. This can briefly block
        // ready-cache access, but the batch is capped at `L1_HEADER_PREFETCH_LOOKBEHIND_BLOCKS` and
        // each step is an amortized O(1) collection operation.
        for block_number in block_numbers {
            if state.scheduled_blocks.contains(&block_number) {
                continue;
            }

            while state.scheduled_blocks.len() >= L1_HEADER_PREFETCH_MAX_SCHEDULED_BLOCKS {
                let Some(oldest) = state.scheduled_block_order.pop_front() else {
                    break;
                };
                state.scheduled_blocks.remove(&oldest);
            }

            state.scheduled_blocks.insert(block_number);
            state.scheduled_block_order.push_back(block_number);
            newly_scheduled.push(block_number);
        }

        newly_scheduled
    }

    fn unmark_block_scheduled(&self, block_number: u64) {
        let mut state = self.lock_state();
        state.scheduled_blocks.remove(&block_number);
        state.scheduled_block_order.retain(|scheduled| scheduled != &block_number);
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, L1HeaderPrefetchState> {
        // The L1 header cache is best-effort. Entries are validated by hash-keyed preimage reads in
        // the guest, so recovering from poisoning can at worst leave stale prefetch metadata.
        self.inner.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Default for L1HeaderCache {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug)]
struct L1HeaderPrefetchInner {
    providers: Arc<HostProviders>,
    cache: L1HeaderCache,
}

/// Best-effort host-only L1 header prefetcher.
///
/// The guest still requests headers by hash and validates the parent chain. Prefetch fetches
/// nearby older blocks by number, then stores each header under its actual header hash so a reorged
/// or otherwise non-ancestor block cannot satisfy a different guest request.
#[derive(Debug, Clone)]
pub(crate) struct L1HeaderPrefetcher {
    inner: Arc<L1HeaderPrefetchInner>,
}

impl L1HeaderPrefetcher {
    pub(crate) fn new(providers: Arc<HostProviders>, cache: L1HeaderCache) -> Self {
        Self { inner: Arc::new(L1HeaderPrefetchInner { providers, cache }) }
    }

    fn get_ready(&self, hash: B256) -> Option<Bytes> {
        self.inner.cache.get_ready(hash)
    }

    fn mark_ready(&self, hash: B256, raw_header: Bytes) {
        self.inner.cache.mark_ready(hash, raw_header);
    }

    pub(crate) fn schedule_lookbehind(&self, kv: SharedKeyValueStore, header: &Header) {
        let Some(first_prefetch_block) = header.number.checked_sub(1) else {
            return;
        };
        let last_prefetch_block =
            header.number.saturating_sub(L1_HEADER_PREFETCH_LOOKBEHIND_BLOCKS);

        let block_numbers = self
            .inner
            .cache
            .mark_blocks_scheduled((last_prefetch_block..=first_prefetch_block).rev());

        for block_number in block_numbers {
            self.spawn_scheduled_prefetch_block(Arc::clone(&kv), block_number);
        }
    }

    fn spawn_scheduled_prefetch_block(&self, kv: SharedKeyValueStore, block_number: u64) {
        let prefetcher = self.clone();
        std::mem::drop(tokio::spawn(async move {
            let result =
                AssertUnwindSafe(prefetcher.prefetch_block(kv, block_number)).catch_unwind().await;

            if let Err(panic) = result {
                warn!(
                    target: HOST_SERVER_TARGET,
                    block_number,
                    panic = %panic_payload_message(panic.as_ref()),
                    "l1 header prefetch task panicked"
                );
            }
        }));
    }

    fn unmark_block_scheduled(&self, block_number: u64) {
        self.inner.cache.unmark_block_scheduled(block_number);
    }

    async fn prefetch_block(&self, kv: SharedKeyValueStore, block_number: u64) {
        let mut scheduled_guard = ScheduledL1HeaderBlockGuard::new(self.clone(), block_number);
        if self.prefetch_block_inner(kv, block_number).await {
            scheduled_guard.keep_scheduled();
        }
    }

    async fn prefetch_block_inner(&self, kv: SharedKeyValueStore, block_number: u64) -> bool {
        let _permit = match self.inner.cache.inner.semaphore.acquire().await {
            Ok(permit) => permit,
            Err(_) => return false,
        };

        let raw_header: Bytes = match self
            .inner
            .providers
            .l1
            .client()
            .request("debug_getRawHeader", (BlockId::number(block_number),))
            .await
        {
            Ok(raw_header) => raw_header,
            Err(err) => {
                debug!(
                    target: HOST_SERVER_TARGET,
                    block_number,
                    error = %err,
                    "l1 header prefetch skipped: failed to fetch raw header"
                );
                return false;
            }
        };
        let decoded_header = match Header::decode(&mut raw_header.as_ref()) {
            Ok(header) => header,
            Err(err) => {
                debug!(
                    target: HOST_SERVER_TARGET,
                    block_number,
                    error = %err,
                    "l1 header prefetch skipped: failed to decode raw header"
                );
                return false;
            }
        };
        if decoded_header.number != block_number {
            warn!(
                target: HOST_SERVER_TARGET,
                block_number,
                decoded_block_number = decoded_header.number,
                "l1 header prefetch skipped: raw header number mismatch"
            );
            return false;
        }

        let hash = decoded_header.hash_slow();

        if let Err(err) = insert_l1_header_preimage(Arc::clone(&kv), hash, raw_header.clone()).await
        {
            warn!(
                target: HOST_SERVER_TARGET,
                block_number,
                hash = %hash,
                error = %err,
                "l1 header prefetch failed: preimage insertion failed"
            );
            return false;
        }

        self.mark_ready(hash, raw_header);
        true
    }
}

#[derive(Debug)]
struct ScheduledL1HeaderBlockGuard {
    prefetcher: L1HeaderPrefetcher,
    block_number: u64,
    keep_scheduled: bool,
}

impl ScheduledL1HeaderBlockGuard {
    const fn new(prefetcher: L1HeaderPrefetcher, block_number: u64) -> Self {
        Self { prefetcher, block_number, keep_scheduled: false }
    }

    const fn keep_scheduled(&mut self) {
        self.keep_scheduled = true;
    }
}

impl Drop for ScheduledL1HeaderBlockGuard {
    fn drop(&mut self) {
        if !self.keep_scheduled {
            self.prefetcher.unmark_block_scheduled(self.block_number);
        }
    }
}

fn execution_witness_preimages(
    execute_payload_response: ExecutionWitness,
) -> impl Iterator<Item = (PreimageKey, Vec<u8>)> {
    execute_payload_response
        .state
        .into_iter()
        .chain(execute_payload_response.codes)
        .chain(execute_payload_response.keys)
        .map(|preimage| {
            let preimage_bytes: Vec<u8> = preimage.into();
            let computed_hash = keccak256(&preimage_bytes);
            (PreimageKey::new_keccak256(*computed_hash), preimage_bytes)
        })
}

async fn insert_execution_witness_preimages(
    kv: SharedKeyValueStore,
    execute_payload_response: ExecutionWitness,
) -> Result<()> {
    let mut kv_lock = kv.write().await;
    for (key, preimage_bytes) in execution_witness_preimages(execute_payload_response) {
        kv_lock.set(key.into(), preimage_bytes)?;
    }
    Ok(())
}

async fn insert_execution_witness_preimages_batched(
    kv: SharedKeyValueStore,
    execute_payload_response: ExecutionWitness,
) -> Result<()> {
    let mut preimages = execution_witness_preimages(execute_payload_response).peekable();

    while preimages.peek().is_some() {
        {
            let mut kv_lock = kv.write().await;
            for _ in 0..PAYLOAD_WITNESS_PREFETCH_PREIMAGE_WRITE_BATCH_SIZE {
                let Some((key, preimage_bytes)) = preimages.next() else {
                    break;
                };
                kv_lock.set(key.into(), preimage_bytes)?;
            }
        }
        tokio::task::yield_now().await;
    }
    Ok(())
}

fn panic_payload_message(payload: &(dyn Any + Send)) -> &str {
    if let Some(message) = payload.downcast_ref::<&'static str>() {
        message
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.as_str()
    } else {
        "unknown panic payload"
    }
}

fn payload_attributes_digest(payload_attributes: &BasePayloadAttributes) -> Result<B256> {
    Ok(keccak256(serde_json::to_vec(payload_attributes)?))
}

/// Fetches the execution witness for a payload, retrying without bytecode if the full witness is
/// too large for the proof node to return.
///
/// A block that loads thousands of large contracts produces a full witness larger than the proof
/// node's RPC response limit. Without bytecode the witness stays small, and the guest fetches each
/// bytecode on demand through its `L2Code` hint. If the retry also fails, timeouts and transient
/// retry errors are returned directly, while a terminal retry failure preserves an oversized-response
/// error from the full request (or returns the terminal retry error if the full request dropped).
async fn fetch_payload_witness(
    provider: &alloy_provider::RootProvider<Base>,
    parent_block_hash: B256,
    payload_attributes: BasePayloadAttributes,
    deadline: tokio::time::Instant,
    timeout_budget: Duration,
    without_bytecode_unsupported: Option<&AtomicBool>,
    skip_full_witness: &mut bool,
) -> Result<ExecutionWitness> {
    let mut full_oversized_error = None;
    if !*skip_full_witness {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(HostError::PayloadWitnessTimeout(timeout_budget));
        }
        let full_witness = payload_witness_request(
            provider.client().request::<(B256, BasePayloadAttributes), ExecutionWitness>(
                "debug_executePayload",
                (parent_block_hash, payload_attributes.clone()),
            ),
            remaining,
        )
        .await
        .map_err(|error| {
            if matches!(error, HostError::PayloadWitnessTimeout(_)) {
                HostError::PayloadWitnessTimeout(timeout_budget)
            } else {
                error
            }
        });
        let error = match full_witness {
            Err(error) if is_oversized_response_error(&error) => error,
            result => return result,
        };

        if is_oversized_rpc_error(&error) {
            *skip_full_witness = true;
        }
        if without_bytecode_unsupported
            .is_some_and(|unsupported| unsupported.load(Ordering::Relaxed))
        {
            return Err(error);
        }

        warn!(
            target: HOST_SERVER_TARGET,
            ?parent_block_hash,
            error = %error,
            "full payload witness request failed, retrying without bytecode"
        );
        full_oversized_error = Some(error);
    }

    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return Err(HostError::PayloadWitnessTimeout(timeout_budget));
    }

    payload_witness_request(
        provider.client().request::<(B256, BasePayloadAttributes), ExecutionWitness>(
            "debug_executePayloadWithoutCodes",
            (parent_block_hash, payload_attributes),
        ),
        remaining,
    )
    .await
    .map_err(|retry_error| {
        warn!(
            target: HOST_SERVER_TARGET,
            ?parent_block_hash,
            error = %retry_error,
            "payload witness fetch without bytecode failed"
        );
        if is_method_not_found_rpc_error(&retry_error)
            && let Some(unsupported) = without_bytecode_unsupported
        {
            unsupported.store(true, Ordering::Relaxed);
        }
        if matches!(retry_error, HostError::PayloadWitnessTimeout(_)) {
            HostError::PayloadWitnessTimeout(timeout_budget)
        } else if let Some(full_error) = full_oversized_error {
            if is_method_not_found_rpc_error(&retry_error) {
                // Preserve `-32008` as terminal, and preserve a transient full-request drop so the
                // caller can still retry `debug_executePayload` while skipping this unsupported
                // fallback on subsequent attempts.
                full_error
            } else if is_terminal_proactive_rpc_error(&retry_error) {
                if is_oversized_rpc_error(&full_error) { full_error } else { retry_error }
            } else {
                retry_error
            }
        } else {
            retry_error
        }
    })
}

/// Returns whether a proactive RPC error is deterministic and cannot succeed on retry.
pub(crate) fn is_terminal_proactive_rpc_error(error: &HostError) -> bool {
    let HostError::Transport(transport_error) = error else {
        return false;
    };
    transport_error.error_code().is_some_and(|code| {
        matches!(code, OVERSIZED_RESPONSE_CODE | METHOD_NOT_FOUND_CODE | INVALID_PARAMS_CODE)
    })
}

fn is_oversized_rpc_error(error: &HostError) -> bool {
    let HostError::Transport(transport_error) = error else {
        return false;
    };
    transport_error.error_code() == Some(OVERSIZED_RESPONSE_CODE)
}

fn is_method_not_found_rpc_error(error: &HostError) -> bool {
    let HostError::Transport(transport_error) = error else {
        return false;
    };
    transport_error.error_code() == Some(METHOD_NOT_FOUND_CODE)
}

/// Returns whether a witness request failed in a way an oversized response causes.
///
/// jsonrpsee answers an oversized response with [`OVERSIZED_RESPONSE_CODE`], but a node can also
/// drop the connection while serializing one. Excludes HTTP error statuses (429/5xx/etc.) and
/// connect/timeout failures so transient transport errors retry normally without firing a second
/// full execution.
fn is_oversized_response_error(error: &HostError) -> bool {
    if is_oversized_rpc_error(error) {
        return true;
    }
    let HostError::Transport(transport_error) = error else {
        return false;
    };
    let Some(TransportErrorKind::Custom(custom)) = transport_error.as_transport_err() else {
        return false;
    };
    let Some(reqwest_err) = custom.downcast_ref::<reqwest::Error>() else {
        return false;
    };
    !reqwest_err.is_connect()
        && !reqwest_err.is_timeout()
        && !reqwest_err.is_builder()
        && !reqwest_err.is_redirect()
        && !reqwest_err.is_status()
        && (reqwest_err.is_body() || reqwest_err.is_request())
}

async fn payload_witness_request<F>(request: F, timeout: Duration) -> Result<ExecutionWitness>
where
    F: Future<Output = std::result::Result<ExecutionWitness, TransportError>>,
{
    tokio::time::timeout(timeout, request)
        .await
        .map_err(|_| HostError::PayloadWitnessTimeout(timeout))?
        .map_err(HostError::from)
}

fn payload_attributes_from_l2_block(
    cfg: &HostConfig,
    block: Block<<Base as Network>::TransactionResponse, <Base as Network>::HeaderResponse>,
) -> Result<BasePayloadAttributes> {
    let timestamp = block.header.inner.timestamp;
    let mut payload_attributes = BasePayloadAttributes::default();
    payload_attributes.payload_attributes.timestamp = timestamp;
    payload_attributes.payload_attributes.prev_randao = block.header.inner.mix_hash;
    payload_attributes.payload_attributes.suggested_fee_recipient = block.header.inner.beneficiary;
    payload_attributes.payload_attributes.parent_beacon_block_root =
        block.header.inner.parent_beacon_block_root;
    payload_attributes.payload_attributes.withdrawals =
        block.withdrawals.as_ref().map(|withdrawals| withdrawals.0.clone());
    payload_attributes.transactions = Some(
        block
            .transactions
            .into_transactions()
            .map(|tx| tx.as_ref().encoded_2718().into())
            .collect(),
    );
    payload_attributes.no_tx_pool = Some(true);
    payload_attributes.gas_limit = Some(block.header.inner.gas_limit);

    if cfg.prover.rollup_config.is_feature_active_cascading(BaseFeature::MinBaseFee, timestamp) {
        let (elasticity, denominator, min_base_fee) =
            JovianExtraData::decode(&block.header.inner.extra_data)
                .map_err(|err| HostError::Custom(err.to_string()))?;
        payload_attributes.eip_1559_params =
            Some(encode_payload_eip_1559_params(elasticity, denominator));
        payload_attributes.min_base_fee = Some(min_base_fee);
    } else if cfg
        .prover
        .rollup_config
        .is_feature_active_cascading(BaseFeature::DynamicBaseFeeParameters, timestamp)
    {
        let (elasticity, denominator) = HoloceneExtraData::decode(&block.header.inner.extra_data)
            .map_err(|err| HostError::Custom(err.to_string()))?;
        payload_attributes.eip_1559_params =
            Some(encode_payload_eip_1559_params(elasticity, denominator));
    }

    Ok(payload_attributes)
}

fn encode_payload_eip_1559_params(elasticity: u32, denominator: u32) -> B64 {
    let mut encoded = [0u8; 8];
    encoded[..4].copy_from_slice(&denominator.to_be_bytes());
    encoded[4..].copy_from_slice(&elasticity.to_be_bytes());
    B64::from(encoded)
}

async fn insert_l1_header_preimage(
    kv: SharedKeyValueStore,
    hash: B256,
    raw_header: Bytes,
) -> Result<()> {
    let mut kv_lock = kv.write().await;
    kv_lock.set(PreimageKey::new_keccak256(*hash).into(), raw_header.into())?;
    Ok(())
}

/// Parses a blob hint, supporting both legacy (48-byte) and new (40-byte) formats.
///
/// Returns the blob hash and timestamp.
///
/// ## Formats
/// - Legacy: hash (32 bytes) + index (8 bytes) + timestamp (8 bytes) = 48 bytes
/// - New: hash (32 bytes) + timestamp (8 bytes) = 40 bytes
///
/// The legacy index field is parsed but ignored.
pub fn parse_blob_hint(hint_data: &[u8]) -> Result<(B256, u64)> {
    match hint_data.len() {
        48 => {
            let hash_data_bytes: [u8; 32] = hint_data[0..32].try_into()?;
            let _index_data_bytes: [u8; 8] = hint_data[32..40].try_into()?;
            let timestamp_data_bytes: [u8; 8] = hint_data[40..48].try_into()?;

            let hash: B256 = hash_data_bytes.into();
            let timestamp = u64::from_be_bytes(timestamp_data_bytes);
            Ok((hash, timestamp))
        }
        40 => {
            let hash_data_bytes: [u8; 32] = hint_data[0..32].try_into()?;
            let timestamp_data_bytes: [u8; 8] = hint_data[32..40].try_into()?;

            let hash: B256 = hash_data_bytes.into();
            let timestamp = u64::from_be_bytes(timestamp_data_bytes);
            Ok((hash, timestamp))
        }
        _ => Err(HostError::Custom(format!(
            "Invalid blob hint length: expected 40 or 48 bytes, got {}",
            hint_data.len()
        ))),
    }
}

/// Fetches data in response to a hint.
pub async fn handle_hint(
    hint: Hint<HintType>,
    cfg: &HostConfig,
    providers: &HostProviders,
    kv: SharedKeyValueStore,
) -> Result<()> {
    let mut payload_witness =
        PayloadWitnessFetchState::new(tokio::time::Instant::now() + PAYLOAD_WITNESS_RPC_TIMEOUT);
    handle_hint_with_prefetchers(hint, cfg, providers, kv, None, None, &mut payload_witness).await
}

/// Shared per-hint state for payload witness fetching across proactive retry attempts.
#[derive(Debug)]
pub(crate) struct PayloadWitnessFetchState {
    deadline: tokio::time::Instant,
    skip_full_witness: bool,
}

impl PayloadWitnessFetchState {
    pub(crate) const fn new(deadline: tokio::time::Instant) -> Self {
        Self { deadline, skip_full_witness: false }
    }

    pub(crate) const fn skip_full_witness(&self) -> bool {
        self.skip_full_witness
    }
}

pub(crate) async fn handle_hint_with_prefetchers(
    hint: Hint<HintType>,
    cfg: &HostConfig,
    providers: &HostProviders,
    kv: SharedKeyValueStore,
    payload_witness_prefetcher: Option<PayloadWitnessPrefetcher>,
    l1_header_prefetcher: Option<L1HeaderPrefetcher>,
    payload_witness: &mut PayloadWitnessFetchState,
) -> Result<()> {
    let hint_type_label: &str = hint.ty.into();

    Metrics::hint_requests_total(hint_type_label).increment(1);
    let _timer = base_metrics::timed!(Metrics::hint_duration_seconds(hint_type_label));

    let result = Box::pin(handle_hint_inner(
        hint,
        cfg,
        providers,
        kv,
        payload_witness_prefetcher,
        l1_header_prefetcher,
        payload_witness,
    ))
    .await;

    if result.is_err() {
        Metrics::hint_errors_total(hint_type_label).increment(1);
    }

    result
}

async fn handle_hint_inner(
    hint: Hint<HintType>,
    cfg: &HostConfig,
    providers: &HostProviders,
    kv: SharedKeyValueStore,
    payload_witness_prefetcher: Option<PayloadWitnessPrefetcher>,
    l1_header_prefetcher: Option<L1HeaderPrefetcher>,
    payload_witness: &mut PayloadWitnessFetchState,
) -> Result<()> {
    match hint.ty {
        HintType::L1BlockHeader => {
            if hint.data.len() != 32 {
                return Err(HostError::InvalidHintDataLength);
            }

            let hash: B256 = hint.data.as_ref().try_into()?;
            let (raw_header, should_mark_ready) = if let Some(prefetcher) =
                l1_header_prefetcher.as_ref()
                && let Some(raw_header) = prefetcher.get_ready(hash)
            {
                debug!(
                    target: HOST_SERVER_TARGET,
                    hash = %hash,
                    "l1 header served from prefetch cache"
                );
                (raw_header, false)
            } else {
                let raw_header: Bytes =
                    providers.l1.client().request("debug_getRawHeader", [hash]).await?;
                (raw_header, true)
            };
            let header = Header::decode(&mut raw_header.as_ref())?;
            let decoded_hash = header.hash_slow();
            if decoded_hash != hash {
                return Err(HostError::HeaderPreimageHashMismatch {
                    expected: hash,
                    actual: decoded_hash,
                });
            }

            insert_l1_header_preimage(Arc::clone(&kv), hash, raw_header.clone()).await?;
            if should_mark_ready && let Some(prefetcher) = l1_header_prefetcher.as_ref() {
                prefetcher.mark_ready(hash, raw_header);
            }

            if let Some(prefetcher) = l1_header_prefetcher {
                prefetcher.schedule_lookbehind(Arc::clone(&kv), &header);
            }
        }
        HintType::L1Transactions => {
            if hint.data.len() != 32 {
                return Err(HostError::InvalidHintDataLength);
            }

            let hash: B256 = hint.data.as_ref().try_into()?;
            let Block { transactions, .. } = providers
                .l1
                .get_block_by_hash(hash)
                .full()
                .await?
                .ok_or(HostError::BlockNotFound(hash))?;
            let encoded_transactions = transactions
                .into_transactions()
                .map(|tx| tx.inner.encoded_2718())
                .collect::<Vec<_>>();

            store_ordered_trie(kv.as_ref(), encoded_transactions.as_slice()).await?;
        }
        HintType::L1Receipts => {
            if hint.data.len() != 32 {
                return Err(HostError::InvalidHintDataLength);
            }

            let hash: B256 = hint.data.as_ref().try_into()?;
            let raw_receipts: Vec<Bytes> =
                providers.l1.client().request("debug_getRawReceipts", [hash]).await?;

            store_ordered_trie(kv.as_ref(), raw_receipts.as_slice()).await?;
        }
        HintType::L1Blob => {
            let (hash, timestamp) = parse_blob_hint(&hint.data)?;

            let partial_block_ref = BlockInfo { timestamp, ..Default::default() };

            let mut blobs = providers
                .blobs
                .fetch_blobs_with_proofs(&partial_block_ref, &[hash])
                .await
                .map_err(|e| HostError::BlobSidecarFetchFailed(e.to_string()))?;
            if blobs.len() != 1 {
                return Err(HostError::BlobCountMismatch { expected: 1, actual: blobs.len() });
            }
            let BlobWithCommitmentAndProof { blob, kzg_proof: proof, kzg_commitment: commitment } =
                blobs.pop().expect("Expected 1 blob");

            let mut kv_lock = kv.write().await;

            kv_lock.set(
                PreimageKey::new(*hash, PreimageKeyType::Sha256).into(),
                commitment.to_vec(),
            )?;

            let mut blob_key = [0u8; 80];
            blob_key[..48].copy_from_slice(commitment.as_ref());
            for i in 0..FIELD_ELEMENTS_PER_BLOB {
                blob_key[48..].copy_from_slice(
                    ROOTS_OF_UNITY[i as usize].into_bigint().to_bytes_be().as_ref(),
                );
                let blob_key_hash = keccak256(blob_key.as_ref());

                kv_lock.set(PreimageKey::new_keccak256(*blob_key_hash).into(), blob_key.into())?;
                kv_lock.set(
                    PreimageKey::new(*blob_key_hash, PreimageKeyType::Blob).into(),
                    blob.as_ref()[(i as usize) << 5..(i as usize + 1) << 5].to_vec(),
                )?;
            }

            blob_key[72..].copy_from_slice(FIELD_ELEMENTS_PER_BLOB.to_be_bytes().as_ref());
            let blob_key_hash = keccak256(blob_key.as_ref());

            kv_lock.set(PreimageKey::new_keccak256(*blob_key_hash).into(), blob_key.into())?;
            kv_lock.set(
                PreimageKey::new(*blob_key_hash, PreimageKeyType::Blob).into(),
                proof.to_vec(),
            )?;
        }
        HintType::L1Precompile => {
            if hint.data.len() < 28 {
                return Err(HostError::InvalidHintDataLength);
            }

            let input_hash = keccak256(hint.data.as_ref());

            // Keep the FPVM hint protocol: a zero status byte signals no accelerated result.
            let result = vec![0u8; 1];

            let mut kv_lock = kv.write().await;
            kv_lock.set(PreimageKey::new_keccak256(*input_hash).into(), hint.data.into())?;
            kv_lock
                .set(PreimageKey::new(*input_hash, PreimageKeyType::Precompile).into(), result)?;
        }
        HintType::L2BlockHeader => {
            if hint.data.len() != 32 {
                return Err(HostError::InvalidHintDataLength);
            }

            let hash: B256 = hint.data.as_ref().try_into()?;
            let raw_header: Bytes =
                providers.l2.client().request("debug_getRawHeader", [hash]).await?;

            let mut kv_lock = kv.write().await;
            kv_lock.set(PreimageKey::new_keccak256(*hash).into(), raw_header.into())?;
        }
        HintType::L2Transactions => {
            if hint.data.len() != 32 {
                return Err(HostError::InvalidHintDataLength);
            }

            let hash: B256 = hint.data.as_ref().try_into()?;
            let Block { transactions, .. } = providers
                .l2
                .get_block_by_hash(hash)
                .full()
                .await?
                .ok_or(HostError::BlockNotFound(hash))?;

            let encoded_transactions = transactions
                .into_transactions()
                .map(|tx| tx.inner.inner.encoded_2718())
                .collect::<Vec<_>>();
            store_ordered_trie(kv.as_ref(), encoded_transactions.as_slice()).await?;
        }
        HintType::StartingL2Output => {
            if hint.data.len() != 32 {
                return Err(HostError::InvalidHintDataLength);
            }

            let raw_header: Bytes = providers
                .l2
                .client()
                .request("debug_getRawHeader", &[cfg.request.agreed_l2_head_hash])
                .await?;
            let header = Header::decode(&mut raw_header.as_ref())?;

            // After Isthmus the header's withdrawals root is the message passer storage root.
            let message_passer_storage_root = match header.withdrawals_root {
                Some(root)
                    if cfg.prover.rollup_config.is_isthmus_active(header.timestamp)
                        && root != EMPTY_ROOT_HASH =>
                {
                    root
                }
                _ => {
                    providers
                        .l2
                        .get_proof(Predeploys::L2_TO_L1_MESSAGE_PASSER, Default::default())
                        .block_id(cfg.request.agreed_l2_head_hash.into())
                        .await?
                        .storage_hash
                }
            };

            let output_root = OutputRoot::from_parts(
                header.state_root,
                message_passer_storage_root,
                cfg.request.agreed_l2_head_hash,
            );
            let output_root_hash = output_root.hash();

            if output_root_hash != cfg.request.agreed_l2_output_root {
                return Err(HostError::OutputRootMismatch);
            }

            let mut kv_write_lock = kv.write().await;
            kv_write_lock.set(
                PreimageKey::new_keccak256(*output_root_hash).into(),
                output_root.encode().into(),
            )?;
        }
        HintType::L2Code => {
            const CODE_PREFIX: u8 = b'c';

            if hint.data.len() != 32 {
                return Err(HostError::InvalidHintDataLength);
            }

            let hash: B256 = hint.data.as_ref().try_into()?;

            let code_key = [&[CODE_PREFIX], hash.as_slice()].concat();
            let code = providers
                .l2
                .client()
                .request::<&[Bytes; 1], Bytes>("debug_dbGet", &[code_key.into()])
                .await;

            let code = match code {
                Ok(code) => code,
                Err(_) => providers
                    .l2
                    .client()
                    .request::<&[B256; 1], Bytes>("debug_dbGet", &[hash])
                    .await
                    .map_err(|e| HostError::CodeHashPreimageFetchFailed(e.to_string()))?,
            };

            let mut kv_lock = kv.write().await;
            kv_lock.set(PreimageKey::new_keccak256(*hash).into(), code.into())?;
        }
        HintType::L2StateNode => {
            if hint.data.len() != 32 {
                return Err(HostError::InvalidHintDataLength);
            }

            let hash: B256 = hint.data.as_ref().try_into()?;

            error!(node_hash = %hash, "debug_executePayload failed to return a complete witness");

            let preimage: Bytes = providers.l2.client().request("debug_dbGet", &[hash]).await?;
            let actual_hash = keccak256(preimage.as_ref());
            if actual_hash != hash {
                return Err(HostError::StateNodePreimageHashMismatch {
                    expected: hash,
                    actual: actual_hash,
                });
            }

            let mut kv_write_lock = kv.write().await;
            kv_write_lock.set(PreimageKey::new_keccak256(*hash).into(), preimage.into())?;
        }
        HintType::L2AccountProof => {
            if hint.data.len() != 8 + 20 {
                return Err(HostError::InvalidHintDataLength);
            }

            let block_number = u64::from_be_bytes(hint.data.as_ref()[..8].try_into()?);
            let address = Address::from_slice(&hint.data.as_ref()[8..28]);

            let proof_response = providers
                .l2
                .get_proof(address, Default::default())
                .block_id(block_number.into())
                .await?;

            let mut kv_lock = kv.write().await;
            proof_response.account_proof.into_iter().try_for_each(|node| {
                let node_hash = keccak256(node.as_ref());
                let key = PreimageKey::new_keccak256(*node_hash);
                kv_lock.set(key.into(), node.into())?;
                Ok::<(), HostError>(())
            })?;
        }
        HintType::L2AccountStorageProof => {
            if hint.data.len() != 8 + 20 + 32 {
                return Err(HostError::InvalidHintDataLength);
            }

            let block_number = u64::from_be_bytes(hint.data.as_ref()[..8].try_into()?);
            let address = Address::from_slice(&hint.data.as_ref()[8..28]);
            let slot = B256::from_slice(&hint.data.as_ref()[28..]);

            let proof_response =
                providers.l2.get_proof(address, vec![slot]).block_id(block_number.into()).await?;

            let mut kv_lock = kv.write().await;

            proof_response.account_proof.into_iter().try_for_each(|node| {
                let node_hash = keccak256(node.as_ref());
                let key = PreimageKey::new_keccak256(*node_hash);
                kv_lock.set(key.into(), node.into())?;
                Ok::<(), HostError>(())
            })?;

            let storage_proof = proof_response
                .storage_proof
                .into_iter()
                .next()
                .ok_or_else(|| HostError::Custom("empty storage proof from RPC".into()))?;
            storage_proof.proof.into_iter().try_for_each(|node| {
                let node_hash = keccak256(node.as_ref());
                let key = PreimageKey::new_keccak256(*node_hash);
                kv_lock.set(key.into(), node.into())?;
                Ok::<(), HostError>(())
            })?;
        }
        HintType::L2PayloadWitness => {
            if !cfg.prover.enable_experimental_witness_endpoint {
                warn!("L2PayloadWitness hint sent but payload witness is disabled, skipping");
                return Ok(());
            }

            if hint.data.len() < 32 {
                return Err(HostError::InvalidHintDataLength);
            }

            let parent_block_hash = B256::from_slice(&hint.data.as_ref()[..32]);
            let encoded_payload_attributes = &hint.data[32..];

            let mut _claim = None;
            if let Some(prefetcher) = payload_witness_prefetcher.as_ref() {
                match tokio::time::timeout_at(
                    payload_witness.deadline,
                    prefetcher.take_ready_or_claim(
                        parent_block_hash,
                        keccak256(encoded_payload_attributes),
                    ),
                )
                .await
                {
                    Ok(Ok(())) => {
                        // Prefetched preimages are written into the same proof-session KV store,
                        // which is append-only for the lifetime of a proof request. The guest emits
                        // this hint with serde_json::to_vec(BasePayloadAttributes), matching the
                        // digest stored by prefetch, so the ready cache does not retain or compare
                        // full transaction bytes.
                        debug!(
                            target: HOST_SERVER_TARGET,
                            ?parent_block_hash,
                            "payload witness served from prefetch cache"
                        );
                        prefetcher.schedule_lookahead(Arc::clone(&kv), parent_block_hash).await;
                        return Ok(());
                    }
                    // Held until this handler's own fetch finishes, so a prefetch of the same
                    // payload skips instead of issuing a duplicate RPC.
                    Ok(Err(claim)) => _claim = claim,
                    Err(_) => {
                        return Err(HostError::PayloadWitnessTimeout(PAYLOAD_WITNESS_RPC_TIMEOUT));
                    }
                }
            }

            let payload_attributes: BasePayloadAttributes =
                serde_json::from_slice(encoded_payload_attributes)?;

            let execute_payload_response =
                base_metrics::time!(Metrics::l2_proof_node_rpc_latency_seconds(), {
                    fetch_payload_witness(
                        &providers.l2,
                        parent_block_hash,
                        payload_attributes,
                        payload_witness.deadline,
                        PAYLOAD_WITNESS_RPC_TIMEOUT,
                        payload_witness_prefetcher
                            .as_ref()
                            .map(PayloadWitnessPrefetcher::without_bytecode_unsupported),
                        &mut payload_witness.skip_full_witness,
                    )
                    .await
                })?;

            insert_execution_witness_preimages(Arc::clone(&kv), execute_payload_response).await?;

            if let Some(prefetcher) = payload_witness_prefetcher {
                prefetcher.schedule_lookahead(Arc::clone(&kv), parent_block_hash).await;
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        net::TcpListener,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use alloy_genesis::ChainConfig;
    use alloy_provider::{RootProvider, builder as provider_builder, mock::Asserter};
    use alloy_rlp::Encodable;
    use base_common_genesis::RollupConfig;
    use base_common_network::Base;
    use base_consensus_providers::{OnlineBeaconClient, OnlineBlobProvider};
    use base_proof_primitives::ProofRequest;
    use httpmock::{Method::POST, MockServer};
    use tokio::sync::RwLock;

    use super::*;
    use crate::{MemoryKeyValueStore, ProverConfig};

    const TEST_HASH: B256 = B256::new([0x42u8; 32]);
    /// The method a request body names when it asks for a witness without bytecode.
    const WITHOUT_BYTECODE_METHOD: &str = "debug_executePayloadWithoutCodes";
    const METHOD_NOT_FOUND_CODE: i64 = -32601;
    const TEST_TIMESTAMP: u64 = 1234567890;

    const LEGACY_HINT: [u8; 48] = [
        0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42,
        0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42,
        0x42, 0x42, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xFA, 0xCA, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x96, 0x02, 0xD2,
    ];

    const NEW_HINT: [u8; 40] = [
        0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42,
        0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42,
        0x42, 0x42, 0x00, 0x00, 0x00, 0x00, 0x49, 0x96, 0x02, 0xD2,
    ];

    fn test_cfg() -> HostConfig {
        HostConfig {
            request: ProofRequest::for_tests(600, 30),
            prover: ProverConfig {
                l1_eth_url: "http://127.0.0.1:1".to_string(),
                l2_eth_url: "http://127.0.0.1:1".to_string(),
                l2_node_url: "http://127.0.0.1:1".to_string(),
                l1_beacon_url: "http://127.0.0.1:1".to_string(),
                l2_chain_id: 0,
                rollup_config: RollupConfig::default(),
                l1_config: ChainConfig::default(),
                enable_experimental_witness_endpoint: false,
            },
        }
    }

    fn test_providers_with_l1(l1: RootProvider, l2: RootProvider<Base>) -> HostProviders {
        let beacon = OnlineBeaconClient::new_http("http://127.0.0.1:1".to_string());
        let blobs =
            OnlineBlobProvider { beacon_client: beacon, genesis_time: 0, slot_interval: 12 };
        let l2_node = RootProvider::new_http("http://127.0.0.1:1".parse().unwrap());
        HostProviders { l1, blobs, l2, l2_node }
    }

    fn test_providers(l2: RootProvider<Base>) -> HostProviders {
        let l1 = RootProvider::new_http("http://127.0.0.1:1".parse().unwrap());
        test_providers_with_l1(l1, l2)
    }

    fn test_prefetcher() -> PayloadWitnessPrefetcher {
        let l2 = RootProvider::new_http("http://127.0.0.1:1".parse().unwrap());
        PayloadWitnessPrefetcher::new(Arc::new(test_cfg()), Arc::new(test_providers(l2)))
    }

    fn test_l1_header_prefetcher() -> L1HeaderPrefetcher {
        let l2 = RootProvider::new_http("http://127.0.0.1:1".parse().unwrap());
        L1HeaderPrefetcher::new(Arc::new(test_providers(l2)), L1HeaderCache::new())
    }

    fn test_l1_header_prefetcher_with_cache(cache: L1HeaderCache) -> L1HeaderPrefetcher {
        let l2 = RootProvider::new_http("http://127.0.0.1:1".parse().unwrap());
        L1HeaderPrefetcher::new(Arc::new(test_providers(l2)), cache)
    }

    #[test]
    fn test_parse_blob_hint_formats() {
        let (legacy_hash, legacy_timestamp) = parse_blob_hint(&LEGACY_HINT).unwrap();
        let (new_hash, new_timestamp) = parse_blob_hint(&NEW_HINT).unwrap();

        assert_eq!(legacy_hash, TEST_HASH);
        assert_eq!(legacy_timestamp, TEST_TIMESTAMP);
        assert_eq!(new_hash, TEST_HASH);
        assert_eq!(new_timestamp, TEST_TIMESTAMP);
    }

    #[test]
    fn test_parse_blob_hint_invalid_length() {
        let hint_data = vec![0u8; 35];
        let result = parse_blob_hint(&hint_data);

        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("Invalid blob hint length"));
        assert!(err_msg.contains("expected 40 or 48 bytes"));
        assert!(err_msg.contains("got 35"));
    }

    #[test]
    fn test_payload_witness_ready_cache_evicts_oldest_entry() {
        let prefetcher = test_prefetcher();
        let payload_attributes = BasePayloadAttributes::default();
        let digest = payload_attributes_digest(&payload_attributes).unwrap();

        for i in 0..=PAYLOAD_WITNESS_PREFETCH_MAX_READY {
            prefetcher.mark_ready(B256::new([i as u8; 32]), digest);
        }

        assert!(!prefetcher.take_ready(B256::new([0; 32]), digest));
        assert!(prefetcher.take_ready(B256::new([1; 32]), digest));
    }

    #[test]
    fn test_l1_header_ready_cache_evicts_oldest_entry() {
        let cache = L1HeaderCache::new();

        for i in 0..=L1_HEADER_PREFETCH_MAX_READY as u64 {
            let mut hash = [0; 32];
            hash[24..].copy_from_slice(&i.to_be_bytes());
            cache.mark_ready(B256::new(hash), Bytes::from(vec![i as u8]));
        }

        assert!(cache.get_ready(B256::ZERO).is_none());

        let mut second_hash = [0; 32];
        second_hash[24..].copy_from_slice(&1u64.to_be_bytes());
        assert_eq!(cache.get_ready(B256::new(second_hash)), Some(Bytes::from(vec![1])));
    }

    #[test]
    fn test_payload_witness_ready_cache_keeps_mismatched_attributes() {
        let prefetcher = test_prefetcher();
        let parent_block_hash = B256::new([1; 32]);
        let payload_attributes = BasePayloadAttributes::default();
        let digest = payload_attributes_digest(&payload_attributes).unwrap();
        let mismatched_payload_attributes =
            BasePayloadAttributes { gas_limit: Some(1), ..Default::default() };
        let mismatched_digest = payload_attributes_digest(&mismatched_payload_attributes).unwrap();

        prefetcher.mark_ready(parent_block_hash, digest);

        assert!(!prefetcher.take_ready(parent_block_hash, mismatched_digest));
        assert!(prefetcher.take_ready(parent_block_hash, digest));
    }

    #[test]
    fn test_payload_witness_scheduled_cache_evicts_oldest_entry() {
        let prefetcher = test_prefetcher();

        for i in 0..=PAYLOAD_WITNESS_PREFETCH_MAX_SCHEDULED_BLOCKS {
            assert!(prefetcher.mark_block_scheduled(i as u64));
        }

        assert!(!prefetcher.mark_block_scheduled(1));
        assert!(prefetcher.mark_block_scheduled(0));
    }

    #[test]
    fn test_payload_witness_lookahead_cache_dedupes_parent_hash() {
        let prefetcher = test_prefetcher();
        let parent_block_hash = B256::new([7; 32]);

        assert!(prefetcher.mark_lookahead_scheduled(parent_block_hash));
        assert!(!prefetcher.mark_lookahead_scheduled(parent_block_hash));

        prefetcher.unmark_lookahead_scheduled(parent_block_hash);

        assert!(prefetcher.mark_lookahead_scheduled(parent_block_hash));
    }

    #[test]
    fn test_scheduled_lookahead_guard_unmarks_on_drop() {
        let prefetcher = test_prefetcher();
        let parent_block_hash = B256::new([7; 32]);
        assert!(prefetcher.mark_lookahead_scheduled(parent_block_hash));

        {
            let _guard = ScheduledLookaheadGuard::new(prefetcher.clone(), parent_block_hash);
        }

        assert!(prefetcher.mark_lookahead_scheduled(parent_block_hash));
    }

    #[test]
    fn test_scheduled_lookahead_guard_keeps_successful_lookahead_scheduled() {
        let prefetcher = test_prefetcher();
        let parent_block_hash = B256::new([7; 32]);
        assert!(prefetcher.mark_lookahead_scheduled(parent_block_hash));

        {
            let mut guard = ScheduledLookaheadGuard::new(prefetcher.clone(), parent_block_hash);
            guard.keep_scheduled();
        }

        assert!(!prefetcher.mark_lookahead_scheduled(parent_block_hash));
    }

    #[test]
    fn test_scheduled_block_guard_unmarks_on_drop() {
        let prefetcher = test_prefetcher();
        assert!(prefetcher.mark_block_scheduled(7));

        {
            let _guard = ScheduledBlockGuard::new(prefetcher.clone(), 7);
        }

        assert!(prefetcher.mark_block_scheduled(7));
    }

    #[test]
    fn test_scheduled_block_guard_keeps_successful_prefetch_scheduled() {
        let prefetcher = test_prefetcher();
        assert!(prefetcher.mark_block_scheduled(7));

        {
            let mut guard = ScheduledBlockGuard::new(prefetcher.clone(), 7);
            guard.keep_scheduled();
        }

        assert!(!prefetcher.mark_block_scheduled(7));
    }

    #[test]
    fn test_l1_header_scheduled_cache_dedupes_block_number() {
        let prefetcher = test_l1_header_prefetcher();

        assert_eq!(prefetcher.inner.cache.mark_blocks_scheduled([7]), vec![7]);
        assert!(prefetcher.inner.cache.mark_blocks_scheduled([7]).is_empty());

        prefetcher.unmark_block_scheduled(7);

        assert_eq!(prefetcher.inner.cache.mark_blocks_scheduled([7]), vec![7]);
    }

    #[test]
    fn test_l1_header_cache_is_shared_between_prefetchers() {
        let cache = L1HeaderCache::new();
        let prefetcher_a = test_l1_header_prefetcher_with_cache(cache.clone());
        let prefetcher_b = test_l1_header_prefetcher_with_cache(cache);
        let raw_header = Bytes::from(vec![1, 2, 3]);

        prefetcher_a.mark_ready(TEST_HASH, raw_header.clone());

        assert_eq!(prefetcher_b.get_ready(TEST_HASH), Some(raw_header));
    }

    #[test]
    fn test_scheduled_l1_header_block_guard_unmarks_on_drop() {
        let prefetcher = test_l1_header_prefetcher();
        assert_eq!(prefetcher.inner.cache.mark_blocks_scheduled([7]), vec![7]);

        {
            let _guard = ScheduledL1HeaderBlockGuard::new(prefetcher.clone(), 7);
        }

        assert_eq!(prefetcher.inner.cache.mark_blocks_scheduled([7]), vec![7]);
    }

    #[test]
    fn test_scheduled_l1_header_block_guard_keeps_successful_prefetch_scheduled() {
        let prefetcher = test_l1_header_prefetcher();
        assert_eq!(prefetcher.inner.cache.mark_blocks_scheduled([7]), vec![7]);

        {
            let mut guard = ScheduledL1HeaderBlockGuard::new(prefetcher.clone(), 7);
            guard.keep_scheduled();
        }

        assert!(prefetcher.inner.cache.mark_blocks_scheduled([7]).is_empty());
    }

    #[tokio::test]
    async fn test_insert_l1_header_preimage_uses_header_hash() {
        let header = Header { number: 7, parent_hash: TEST_HASH, ..Default::default() };
        let hash = header.hash_slow();
        let mut encoded_header = Vec::new();
        header.encode(&mut encoded_header);
        let raw_header = Bytes::from(encoded_header);
        let kv: SharedKeyValueStore = Arc::new(RwLock::new(MemoryKeyValueStore::new()));

        insert_l1_header_preimage(Arc::clone(&kv), hash, raw_header.clone()).await.unwrap();

        let stored = kv
            .read()
            .await
            .get(PreimageKey::new_keccak256(*hash).into())
            .expect("header preimage should be stored under its hash");
        assert_eq!(stored, raw_header);
    }

    #[tokio::test]
    async fn test_l2_state_node_rejects_hash_mismatch() {
        const MALFORMED_PREIMAGE: [u8; 3] = [0xC2, 0x80, 0x80];

        let requested_hash = TEST_HASH;
        let preimage = Bytes::from(MALFORMED_PREIMAGE.to_vec());
        let actual_hash = keccak256(preimage.as_ref());
        let asserter = Asserter::new();
        asserter.push_success(&preimage);
        let l2 = provider_builder::<Base>().connect_mocked_client(asserter);
        let providers = test_providers(l2);
        let kv: SharedKeyValueStore = Arc::new(RwLock::new(MemoryKeyValueStore::new()));
        let hint = HintType::L2StateNode.with_data(&[requested_hash.as_slice()]);

        let err = handle_hint(hint, &test_cfg(), &providers, Arc::clone(&kv)).await.unwrap_err();

        match err {
            HostError::StateNodePreimageHashMismatch { expected, actual } => {
                assert_eq!(expected, requested_hash);
                assert_eq!(actual, actual_hash);
            }
            other => panic!("unexpected error: {other}"),
        }
        assert!(kv.read().await.get(PreimageKey::new_keccak256(*requested_hash).into()).is_none());
    }

    #[tokio::test]
    async fn test_l1_block_header_rejects_hash_mismatch() {
        let requested_hash = TEST_HASH;
        let header = Header { number: 7, parent_hash: B256::new([0x24; 32]), ..Default::default() };
        let actual_hash = header.hash_slow();
        let mut encoded_header = Vec::new();
        header.encode(&mut encoded_header);
        let raw_header = Bytes::from(encoded_header);
        let asserter = Asserter::new();
        asserter.push_success(&raw_header);
        let l1 = provider_builder().connect_mocked_client(asserter);
        let l2 = RootProvider::new_http("http://127.0.0.1:1".parse().unwrap());
        let providers = test_providers_with_l1(l1, l2);
        let kv: SharedKeyValueStore = Arc::new(RwLock::new(MemoryKeyValueStore::new()));
        let hint = HintType::L1BlockHeader.with_data(&[requested_hash.as_slice()]);

        let err = handle_hint(hint, &test_cfg(), &providers, Arc::clone(&kv)).await.unwrap_err();

        match err {
            HostError::HeaderPreimageHashMismatch { expected, actual } => {
                assert_eq!(expected, requested_hash);
                assert_eq!(actual, actual_hash);
            }
            other => panic!("unexpected error: {other}"),
        }
        assert!(kv.read().await.get(PreimageKey::new_keccak256(*requested_hash).into()).is_none());
        assert!(kv.read().await.get(PreimageKey::new_keccak256(*actual_hash).into()).is_none());
    }

    #[tokio::test]
    async fn test_starting_l2_output_reads_message_passer_root_from_header_after_isthmus() {
        const ISTHMUS_TIME: u64 = 100;
        let proof_storage_hash = B256::repeat_byte(0xCD);
        let isthmus_root = B256::repeat_byte(0xEE);
        // (timestamp, withdrawals_root, whether eth_getProof is answered, expected storage root)
        let cases = [
            (ISTHMUS_TIME, Some(isthmus_root), false, isthmus_root),
            (ISTHMUS_TIME - 1, Some(isthmus_root), true, proof_storage_hash),
            (ISTHMUS_TIME, Some(EMPTY_ROOT_HASH), true, proof_storage_hash),
        ];

        for (timestamp, withdrawals_root, serve_proof, storage_root) in cases {
            let header = Header {
                timestamp,
                withdrawals_root,
                // RLP needs every earlier optional field set for `withdrawals_root` to decode.
                base_fee_per_gas: Some(1),
                state_root: B256::repeat_byte(0x01),
                ..Default::default()
            };
            let mut encoded_header = Vec::new();
            header.encode(&mut encoded_header);
            let asserter = Asserter::new();
            asserter.push_success(&Bytes::from(encoded_header));
            if serve_proof {
                asserter.push_success(&serde_json::json!({
                    "address": Predeploys::L2_TO_L1_MESSAGE_PASSER,
                    "balance": "0x0",
                    "codeHash": B256::ZERO,
                    "nonce": "0x0",
                    "storageHash": proof_storage_hash,
                    "accountProof": [],
                    "storageProof": [],
                }));
            }
            let providers =
                test_providers(provider_builder::<Base>().connect_mocked_client(asserter));
            let mut cfg = test_cfg();
            cfg.prover.rollup_config.upgrades.isthmus_time = Some(ISTHMUS_TIME);
            let output_root = OutputRoot::from_parts(
                header.state_root,
                storage_root,
                cfg.request.agreed_l2_head_hash,
            );
            cfg.request.agreed_l2_output_root = output_root.hash();
            let kv: SharedKeyValueStore = Arc::new(RwLock::new(MemoryKeyValueStore::new()));
            let hint = HintType::StartingL2Output
                .with_data(&[cfg.request.agreed_l2_output_root.as_slice()]);

            handle_hint(hint, &cfg, &providers, Arc::clone(&kv)).await.unwrap();

            let stored = kv
                .read()
                .await
                .get(PreimageKey::new_keccak256(*output_root.hash()).into())
                .unwrap();
            assert_eq!(stored, output_root.encode().to_vec(), "timestamp {timestamp}");
        }
    }

    async fn handle_payload_witness_hint(
        server: &MockServer,
        kv: SharedKeyValueStore,
    ) -> Result<()> {
        let l2 = RootProvider::new_http(server.url("/").parse().unwrap());
        let providers = test_providers(l2);
        let mut cfg = test_cfg();
        cfg.prover.enable_experimental_witness_endpoint = true;
        let encoded_attributes = serde_json::to_vec(&BasePayloadAttributes::default()).unwrap();
        let hint = HintType::L2PayloadWitness
            .with_data(&[TEST_HASH.as_slice(), encoded_attributes.as_slice()]);

        handle_hint(hint, &cfg, &providers, kv).await
    }

    fn rpc_error(id: u64, code: i64, message: &str) -> serde_json::Value {
        serde_json::json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
    }

    fn rpc_error_code(error: &HostError) -> Option<i64> {
        let HostError::Transport(error) = error else {
            return None;
        };
        error.as_error_resp().map(|payload| payload.code)
    }

    #[tokio::test]
    async fn test_payload_witness_retries_without_bytecode_when_too_large() {
        let server = MockServer::start_async().await;
        let state_node = Bytes::from_static(&[0xC2, 0x80, 0x80]);
        let witness = ExecutionWitness { state: vec![state_node.clone()], ..Default::default() };
        let full = server
            .mock_async(|when, then| {
                when.method(POST).body_excludes(WITHOUT_BYTECODE_METHOD);
                then.json_body(rpc_error(0, OVERSIZED_RESPONSE_CODE, "Response is too big"));
            })
            .await;
        let without_bytecode = server
            .mock_async(|when, then| {
                when.method(POST).body_includes(WITHOUT_BYTECODE_METHOD);
                then.json_body(serde_json::json!({ "jsonrpc": "2.0", "id": 1, "result": witness }));
            })
            .await;
        let kv: SharedKeyValueStore = Arc::new(RwLock::new(MemoryKeyValueStore::new()));

        handle_payload_witness_hint(&server, Arc::clone(&kv)).await.unwrap();

        full.assert_calls_async(1).await;
        without_bytecode.assert_calls_async(1).await;
        let key = PreimageKey::new_keccak256(*keccak256(&state_node));
        assert_eq!(kv.read().await.get(key.into()), Some(state_node.to_vec()));
    }

    #[tokio::test]
    async fn test_payload_witness_unrelated_rpc_failure_is_propagated_without_retry() {
        const HEADER_NOT_FOUND_CODE: i64 = -32000;
        let server = MockServer::start_async().await;
        let full = server
            .mock_async(|when, then| {
                when.method(POST).body_excludes(WITHOUT_BYTECODE_METHOD);
                then.json_body(rpc_error(0, HEADER_NOT_FOUND_CODE, "header not found"));
            })
            .await;
        let without_bytecode = server
            .mock_async(|when, then| {
                when.method(POST).body_includes(WITHOUT_BYTECODE_METHOD);
                then.json_body(rpc_error(1, METHOD_NOT_FOUND_CODE, "method not found"));
            })
            .await;
        let kv: SharedKeyValueStore = Arc::new(RwLock::new(MemoryKeyValueStore::new()));

        let error = handle_payload_witness_hint(&server, kv).await.unwrap_err();

        assert_eq!(rpc_error_code(&error), Some(HEADER_NOT_FOUND_CODE));
        full.assert_calls_async(1).await;
        without_bytecode.assert_calls_async(0).await;
    }

    #[tokio::test]
    async fn test_payload_witness_keeps_oversized_error_when_retry_fails() {
        let server = MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.method(POST).body_excludes(WITHOUT_BYTECODE_METHOD);
                then.json_body(rpc_error(0, OVERSIZED_RESPONSE_CODE, "Response is too big"));
            })
            .await;
        server
            .mock_async(|when, then| {
                when.method(POST).body_includes(WITHOUT_BYTECODE_METHOD);
                then.json_body(rpc_error(1, METHOD_NOT_FOUND_CODE, "method not found"));
            })
            .await;
        let kv: SharedKeyValueStore = Arc::new(RwLock::new(MemoryKeyValueStore::new()));

        let error = handle_payload_witness_hint(&server, kv).await.unwrap_err();

        assert_eq!(rpc_error_code(&error), Some(OVERSIZED_RESPONSE_CODE));
    }

    #[tokio::test]
    async fn test_payload_witness_fallback_shares_single_deadline() {
        let timeout = Duration::from_millis(250);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let connections = Arc::new(AtomicUsize::new(0));
        let accepted = Arc::clone(&connections);
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                let count = accepted.fetch_add(1, Ordering::SeqCst);
                if count == 0 {
                    // Drop `debug_executePayload` after consuming most of the budget.
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(150)).await;
                        drop(socket);
                    });
                } else {
                    // Keep `debug_executePayloadWithoutCodes` open until the remaining budget expires.
                    held.push(socket);
                }
            }
        });
        let l2 = RootProvider::<Base>::new_http(url.parse().unwrap());

        let start = tokio::time::Instant::now();
        let mut skip_full_witness = false;
        let error = fetch_payload_witness(
            &l2,
            TEST_HASH,
            BasePayloadAttributes::default(),
            start + timeout,
            timeout,
            None,
            &mut skip_full_witness,
        )
        .await
        .unwrap_err();
        let elapsed = start.elapsed();

        assert!(matches!(error, HostError::PayloadWitnessTimeout(d) if d == timeout));
        assert_eq!(connections.load(Ordering::SeqCst), 2);
        assert!(
            elapsed >= timeout && elapsed < Duration::from_millis(360),
            "expected single shared deadline across fallback, took {elapsed:?}",
        );
    }
    #[tokio::test]
    async fn test_payload_witness_retries_without_bytecode_after_dropped_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let connections = Arc::new(AtomicUsize::new(0));
        let accepted = Arc::clone(&connections);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                accepted.fetch_add(1, Ordering::SeqCst);
                drop(stream);
            }
        });
        let l2 = RootProvider::<Base>::new_http(url.parse().unwrap());

        let mut skip_full_witness = false;
        let error = fetch_payload_witness(
            &l2,
            TEST_HASH,
            BasePayloadAttributes::default(),
            tokio::time::Instant::now() + PAYLOAD_WITNESS_RPC_TIMEOUT,
            PAYLOAD_WITNESS_RPC_TIMEOUT,
            None,
            &mut skip_full_witness,
        )
        .await
        .unwrap_err();

        assert!(is_oversized_response_error(&error));
        assert_eq!(connections.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn test_payload_witness_foreground_waits_for_in_flight_prefetch() {
        // No responses are queued, so any foreground RPC would fail the hint.
        let l2 = provider_builder::<Base>().connect_mocked_client(Asserter::new());
        let providers = test_providers(l2);
        let prefetcher = test_prefetcher();
        let kv: SharedKeyValueStore = Arc::new(RwLock::new(MemoryKeyValueStore::new()));
        let mut cfg = test_cfg();
        cfg.prover.enable_experimental_witness_endpoint = true;
        let encoded_attributes = serde_json::to_vec(&BasePayloadAttributes::default()).unwrap();
        let digest = keccak256(&encoded_attributes);
        let hint = HintType::L2PayloadWitness
            .with_data(&[TEST_HASH.as_slice(), encoded_attributes.as_slice()]);

        let in_flight_guard = prefetcher.mark_in_flight(TEST_HASH, digest).unwrap();
        let foreground = tokio::spawn({
            let prefetcher = prefetcher.clone();
            async move {
                let mut payload_witness = PayloadWitnessFetchState::new(
                    tokio::time::Instant::now() + PAYLOAD_WITNESS_RPC_TIMEOUT,
                );
                handle_hint_with_prefetchers(
                    hint,
                    &cfg,
                    &providers,
                    kv,
                    Some(prefetcher),
                    None,
                    &mut payload_witness,
                )
                .await
            }
        });
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(!foreground.is_finished());

        prefetcher.mark_ready(TEST_HASH, digest);
        drop(in_flight_guard);

        foreground.await.unwrap().unwrap();
        assert!(prefetcher.lock_state().in_flight.is_empty());
    }

    #[tokio::test]
    async fn test_payload_witness_foreground_wait_consumes_shared_deadline() {
        let budget = Duration::from_millis(250);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let connections = Arc::new(AtomicUsize::new(0));
        let accepted = Arc::clone(&connections);
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                accepted.fetch_add(1, Ordering::SeqCst);
                held.push(socket);
            }
        });
        let l2 = RootProvider::<Base>::new_http(url.parse().unwrap());
        let providers = test_providers(l2);
        let prefetcher = test_prefetcher();
        let kv: SharedKeyValueStore = Arc::new(RwLock::new(MemoryKeyValueStore::new()));
        let mut cfg = test_cfg();
        cfg.prover.enable_experimental_witness_endpoint = true;
        let encoded_attributes = serde_json::to_vec(&BasePayloadAttributes::default()).unwrap();
        let digest = keccak256(&encoded_attributes);
        let hint = HintType::L2PayloadWitness
            .with_data(&[TEST_HASH.as_slice(), encoded_attributes.as_slice()]);

        let in_flight_guard = prefetcher.mark_in_flight(TEST_HASH, digest).unwrap();
        tokio::spawn(async move {
            // Simulate a prefetch that fails after consuming most of the shared deadline.
            tokio::time::sleep(Duration::from_millis(150)).await;
            drop(in_flight_guard);
        });

        let start = tokio::time::Instant::now();
        let mut payload_witness = PayloadWitnessFetchState::new(start + budget);
        let error = handle_hint_with_prefetchers(
            hint,
            &cfg,
            &providers,
            kv,
            Some(prefetcher),
            None,
            &mut payload_witness,
        )
        .await
        .unwrap_err();
        let elapsed = start.elapsed();

        assert!(matches!(error, HostError::PayloadWitnessTimeout(_)));
        assert_eq!(connections.load(Ordering::SeqCst), 1);
        assert!(
            elapsed >= budget && elapsed < Duration::from_millis(360),
            "expected in-flight wait and foreground fetch to share one deadline, took {elapsed:?}",
        );
    }

    #[tokio::test]
    async fn test_payload_witness_foreground_claim_blocks_later_prefetch() {
        let prefetcher = test_prefetcher();
        let digest = keccak256(b"attributes");

        // Nothing ready or in flight: the foreground claims the payload, so a prefetch that
        // reaches its claim afterwards skips instead of issuing a second RPC.
        let claim = prefetcher.take_ready_or_claim(TEST_HASH, digest).await.unwrap_err();
        assert!(claim.is_some());
        assert!(prefetcher.mark_in_flight(TEST_HASH, digest).is_none());

        drop(claim);
        assert!(prefetcher.lock_state().in_flight.is_empty());
        let prefetch_claim = prefetcher.mark_in_flight(TEST_HASH, digest);
        assert!(prefetch_claim.is_some());

        // A finished prefetch also blocks a new prefetch claim.
        drop(prefetch_claim);
        prefetcher.mark_ready(TEST_HASH, digest);
        assert!(prefetcher.mark_in_flight(TEST_HASH, digest).is_none());
    }

    #[tokio::test]
    async fn test_payload_witness_request_times_out() {
        let request =
            std::future::pending::<std::result::Result<ExecutionWitness, TransportError>>();
        let timeout = Duration::from_millis(1);

        let error = payload_witness_request(request, timeout).await.unwrap_err();

        assert!(matches!(error, HostError::PayloadWitnessTimeout(actual) if actual == timeout));
    }

    #[tokio::test]
    async fn test_payload_witness_http_500_does_not_trigger_fallback() {
        use httpmock::{Method::POST, MockServer};

        let server = MockServer::start_async().await;
        let full = server
            .mock_async(|when, then| {
                when.method(POST).body_excludes("debug_executePayloadWithoutCodes");
                then.status(500).body("internal server error");
            })
            .await;
        let without_bytecode = server
            .mock_async(|when, then| {
                when.method(POST).body_includes("debug_executePayloadWithoutCodes");
                then.status(500).body("unexpected fallback");
            })
            .await;
        let l2 = RootProvider::<Base>::new_http(server.url("/").parse().unwrap());
        let mut skip_full_witness = false;

        let error = fetch_payload_witness(
            &l2,
            TEST_HASH,
            BasePayloadAttributes::default(),
            tokio::time::Instant::now() + PAYLOAD_WITNESS_RPC_TIMEOUT,
            PAYLOAD_WITNESS_RPC_TIMEOUT,
            None,
            &mut skip_full_witness,
        )
        .await
        .unwrap_err();

        assert!(matches!(error, HostError::Transport(_)));
        assert!(!is_terminal_proactive_rpc_error(&error));
        assert!(!skip_full_witness);
        full.assert_calls_async(1).await;
        without_bytecode.assert_calls_async(0).await;
    }

    #[tokio::test]
    async fn test_payload_witness_connect_refused_does_not_trigger_fallback() {
        // Bind and drop immediately so the port actively refuses connections.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let l2 = RootProvider::<Base>::new_http(url.parse().unwrap());
        let mut skip_full_witness = false;

        let error = fetch_payload_witness(
            &l2,
            TEST_HASH,
            BasePayloadAttributes::default(),
            tokio::time::Instant::now() + PAYLOAD_WITNESS_RPC_TIMEOUT,
            PAYLOAD_WITNESS_RPC_TIMEOUT,
            None,
            &mut skip_full_witness,
        )
        .await
        .unwrap_err();

        assert!(matches!(error, HostError::Transport(_)));
        assert!(!is_oversized_response_error(&error));
        assert!(!skip_full_witness);
    }
}
