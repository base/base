//! Hermetic fixtures for Exoware archive tests: fault-injecting store wrapper and an in-process
//! Exoware simulator, layered over [`base_archive::test_utils`].
//!
//! [`FaultyStore`] is hand-rolled rather than a `mockall` mock because a lost acknowledgement
//! must apply the write to the real store and then fail.

use std::{
    ops::ControlFlow,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
pub use base_archive::test_utils::{
    BLOCK_TIME, CONTRACT_CODE, ChainFixture, FixtureNode, FixtureState, GENESIS_TIMESTAMP,
    SPARSE_BLOCKS, SPARSE_SLOT, TEST_N, TEST_TIMEOUT,
};
use bytes::Bytes;
use exoware_sdk::{RangeMode, StoreClient, prune_policy::PrunePolicy};

use crate::{
    ArchiveConfig, ArchiveError, ArchiveKey, ArchiveStore, BlockSource, BlockVerifier,
    ExowareArchive, ExowareStore, Family, PublisherOptions, SegmentPublisher, StoreSession,
};

/// Builds an [`ArchiveConfig`] matching `fixture`.
pub fn fixture_config(
    fixture: &ChainFixture,
    blocks_per_segment: u64,
    start_segment: u64,
    retain: Option<u64>,
) -> ArchiveConfig {
    ArchiveConfig::new(
        fixture.chain_spec.chain.id(),
        fixture.blocks[0].hash(),
        blocks_per_segment,
        start_segment,
        retain,
    )
    .expect("valid config")
}

/// Which `Put` a [`PutFault`] matches.
#[derive(Debug, Clone, Copy)]
pub enum PutMatch {
    /// 1-based `Put` index.
    Index(usize),
    /// Marker put of segment `segment`.
    Marker(u64),
}

impl PutMatch {
    /// Whether this matcher matches `index` and `rows`.
    pub fn matches(&self, index: usize, rows: &[(Bytes, Bytes)]) -> bool {
        match *self {
            Self::Index(n) => index == n,
            Self::Marker(seg) => rows.iter().any(|(k, _)| {
                ArchiveKey::family(k) == Some(Family::Marker) && ArchiveKey::number(k) == Some(seg)
            }),
        }
    }
}

/// How a [`PutFault`] fails.
#[derive(Debug, Clone, Copy)]
pub enum FaultKind {
    /// Fail before forwarding the write.
    BeforeWrite,
    /// Apply the write, then return an error (lost acknowledgement).
    LostAck,
}

/// One scripted write fault.
#[derive(Debug, Clone, Copy)]
pub struct PutFault {
    /// Which `Put` triggers this fault.
    pub when: PutMatch,
    /// Failure mode.
    pub kind: FaultKind,
}

/// Store wrapper injecting scripted write faults, read failures, and a first-put barrier.
#[derive(Debug)]
pub struct FaultyStore<S> {
    /// Inner store.
    pub inner: Arc<S>,
    /// Scripted faults (each fires once).
    pub faults: Mutex<Vec<Option<PutFault>>>,
    /// Put counter.
    pub puts: AtomicUsize,
    /// Remaining read calls to fail.
    pub read_failures: Arc<AtomicUsize>,
    /// Read failures armed once a scripted `Put` fault fires.
    pub read_failures_after_put_fault: AtomicUsize,
    /// Recorded `get` keys.
    pub gets: Arc<Mutex<Vec<Bytes>>>,
    /// Recorded `get_many` batch sizes.
    pub get_manys: Arc<Mutex<Vec<usize>>>,
    /// Recorded `range` / `range_within` `(start, end)` bounds.
    pub ranges: Arc<Mutex<Vec<(Bytes, Bytes)>>>,
    /// Optional barrier waited on before the first `Put`.
    pub first_put_barrier: Option<Arc<tokio::sync::Barrier>>,
}

impl<S: ArchiveStore> FaultyStore<S> {
    /// Wraps `inner` with scripted `faults`.
    pub fn new(inner: Arc<S>, faults: Vec<PutFault>) -> Self {
        Self {
            inner,
            faults: Mutex::new(faults.into_iter().map(Some).collect()),
            puts: AtomicUsize::new(0),
            read_failures: Arc::new(AtomicUsize::new(0)),
            read_failures_after_put_fault: AtomicUsize::new(0),
            gets: Arc::default(),
            get_manys: Arc::default(),
            ranges: Arc::default(),
            first_put_barrier: None,
        }
    }

    /// Synchronizes two writers on their first `Put`.
    pub fn with_first_put_barrier(mut self, barrier: Arc<tokio::sync::Barrier>) -> Self {
        self.first_put_barrier = Some(barrier);
        self
    }

    /// Fails the next `reads` session read operations.
    pub fn fail_reads(&self, reads: usize) {
        self.read_failures.store(reads, Ordering::Relaxed);
    }

    /// Arms `reads` session read failures immediately after the next scripted `Put` fault fires.
    pub fn fail_reads_after_put_fault(&self, reads: usize) {
        self.read_failures_after_put_fault.store(reads, Ordering::Relaxed);
    }

    /// Number of `Put` calls attempted.
    pub fn put_count(&self) -> usize {
        self.puts.load(Ordering::Relaxed)
    }

    /// Drains and returns recorded `get` keys.
    pub fn take_gets(&self) -> Vec<Bytes> {
        std::mem::take(&mut *self.gets.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Drains and returns recorded `get_many` batch sizes.
    pub fn take_get_manys(&self) -> Vec<usize> {
        std::mem::take(&mut *self.get_manys.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Drains and returns recorded `range` bounds.
    pub fn take_ranges(&self) -> Vec<(Bytes, Bytes)> {
        std::mem::take(&mut *self.ranges.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// Session wrapper enforcing [`FaultyStore::read_failures`] and recording reads.
#[derive(Debug)]
pub struct FaultySession<Sess> {
    /// Inner session.
    pub inner: Sess,
    /// Shared failure budget.
    pub read_failures: Arc<AtomicUsize>,
    /// Shared `get` log.
    pub gets: Arc<Mutex<Vec<Bytes>>>,
    /// Shared `get_many` log.
    pub get_manys: Arc<Mutex<Vec<usize>>>,
    /// Shared `range` log.
    pub ranges: Arc<Mutex<Vec<(Bytes, Bytes)>>>,
}

impl<Sess: StoreSession> FaultySession<Sess> {
    fn maybe_fail(&self, op: &'static str) -> Result<(), ArchiveError> {
        let prev = self
            .read_failures
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1));
        if prev.is_ok() {
            return Err(ArchiveError::store(op, "injected read failure"));
        }
        Ok(())
    }
}

#[async_trait]
impl<Sess: StoreSession> StoreSession for FaultySession<Sess> {
    async fn get(&self, key: &Bytes) -> Result<Option<Bytes>, ArchiveError> {
        self.gets.lock().unwrap_or_else(PoisonError::into_inner).push(key.clone());
        self.maybe_fail("get")?;
        self.inner.get(key).await
    }

    async fn get_many(&self, keys: &[Bytes]) -> Result<Vec<Option<Bytes>>, ArchiveError> {
        self.get_manys.lock().unwrap_or_else(PoisonError::into_inner).push(keys.len());
        self.maybe_fail("get_many")?;
        self.inner.get_many(keys).await
    }

    async fn range(
        &self,
        start: &Bytes,
        end: &Bytes,
        limit: usize,
        mode: RangeMode,
    ) -> Result<Vec<(Bytes, Bytes)>, ArchiveError> {
        self.ranges
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((start.clone(), end.clone()));
        self.maybe_fail("range")?;
        self.inner.range(start, end, limit, mode).await
    }

    async fn range_visit(
        &self,
        start: &Bytes,
        end: &Bytes,
        limit: usize,
        visit: &mut (dyn FnMut(Bytes, Bytes) -> Result<ControlFlow<()>, ArchiveError> + Send),
    ) -> Result<(), ArchiveError> {
        self.ranges
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((start.clone(), end.clone()));
        self.maybe_fail("range")?;
        self.inner.range_visit(start, end, limit, visit).await
    }

    async fn range_within(
        &self,
        start: &Bytes,
        end: &Bytes,
        limit: usize,
        max_bytes: usize,
    ) -> Result<(Vec<(Bytes, Bytes)>, bool), ArchiveError> {
        self.ranges
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((start.clone(), end.clone()));
        self.maybe_fail("range")?;
        self.inner.range_within(start, end, limit, max_bytes).await
    }

    fn calls(&self) -> u64 {
        self.inner.calls()
    }

    fn observed(&self) -> Option<u64> {
        self.inner.observed()
    }
}

#[async_trait]
impl<S: ArchiveStore> ArchiveStore for FaultyStore<S> {
    type Session = FaultySession<S::Session>;

    fn session(&self) -> Self::Session {
        FaultySession {
            inner: self.inner.session(),
            read_failures: Arc::clone(&self.read_failures),
            gets: Arc::clone(&self.gets),
            get_manys: Arc::clone(&self.get_manys),
            ranges: Arc::clone(&self.ranges),
        }
    }

    fn fixed_session(&self, floor: Option<u64>) -> Self::Session {
        FaultySession {
            inner: self.inner.fixed_session(floor),
            read_failures: Arc::clone(&self.read_failures),
            gets: Arc::clone(&self.gets),
            get_manys: Arc::clone(&self.get_manys),
            ranges: Arc::clone(&self.ranges),
        }
    }

    async fn put(&self, rows: &[(Bytes, Bytes)]) -> Result<u64, ArchiveError> {
        let index = self.puts.fetch_add(1, Ordering::Relaxed) + 1;
        if index == 1
            && let Some(barrier) = &self.first_put_barrier
        {
            barrier.wait().await;
        }
        let fault = {
            let mut faults = self.faults.lock().unwrap_or_else(PoisonError::into_inner);
            faults
                .iter_mut()
                .find(|slot| slot.is_some_and(|f| f.when.matches(index, rows)))
                .and_then(Option::take)
        };
        if fault.is_some() {
            let arm = self.read_failures_after_put_fault.swap(0, Ordering::Relaxed);
            if arm > 0 {
                self.read_failures.fetch_add(arm, Ordering::Relaxed);
            }
        }
        match fault.map(|f| f.kind) {
            Some(FaultKind::BeforeWrite) => Err(ArchiveError::store("put", "injected write fault")),
            Some(FaultKind::LostAck) => {
                let _ = self.inner.put(rows).await?;
                Err(ArchiveError::store("put", "injected lost ack"))
            }
            None => self.inner.put(rows).await,
        }
    }

    async fn prune(&self, policies: &[PrunePolicy]) -> Result<(), ArchiveError> {
        self.inner.prune(policies).await
    }

    fn key_prefix_len(&self) -> usize {
        self.inner.key_prefix_len()
    }
}

/// In-process Exoware simulator started for one test.
#[derive(Debug)]
pub struct TestSimulator {
    /// Simulator HTTP URL.
    pub url: String,
    /// Server task aborted on drop.
    pub task: tokio::task::JoinHandle<()>,
}

impl TestSimulator {
    /// Starts an isolated simulator backed by a temporary directory.
    pub async fn start() -> Self {
        let (task, url) = exoware_simulator::open_temp().await.expect("simulator starts");
        Self { url, task }
    }

    /// Connects a store handle to `namespace`.
    pub fn store(&self, namespace: &str) -> Arc<ExowareStore> {
        let client = StoreClient::new(&self.url);
        Arc::new(
            ExowareStore::new(client, namespace, Duration::from_secs(30)).expect("valid namespace"),
        )
    }

    /// Creates and provisions an archive namespace with `config`.
    pub async fn archive(
        &self,
        namespace: &str,
        config: &ArchiveConfig,
    ) -> ExowareArchive<ExowareStore> {
        let archive = ExowareArchive::new(self.store(namespace));
        archive.provision(config).await.expect("provision");
        archive
    }
}

impl Drop for TestSimulator {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Dumps every logical `(key, value)` row in `store` in ascending key order.
pub async fn dump<S: ArchiveStore>(store: &S) -> Vec<(Bytes, Bytes)> {
    ExowareArchive::<S>::range_all(
        &store.session(),
        &Bytes::from_static(&[0x00]),
        &Bytes::from_static(&[0xff; 64]),
        1_024,
    )
    .await
    .expect("dump")
}

/// Fast retry/idle tuning for unit tests.
pub fn fast_options() -> PublisherOptions {
    PublisherOptions {
        initial_backoff: Duration::from_millis(5),
        max_backoff: Duration::from_millis(20),
        idle_interval: Duration::from_millis(10),
        ..PublisherOptions::default()
    }
}

/// Opens a [`SegmentPublisher`] for tests.
pub async fn publisher<S: ArchiveStore, B: BlockSource + ?Sized>(
    archive: ExowareArchive<S>,
    source: Arc<B>,
    verifier: BlockVerifier,
    config: ArchiveConfig,
    options: PublisherOptions,
) -> SegmentPublisher<S, B> {
    SegmentPublisher::open(archive, source, verifier, config, options)
        .await
        .expect("publisher opens")
}

/// Publishes segments `config.start_segment..=last_segment` from `fixture`.
pub async fn publish_through<S: ArchiveStore>(
    archive: &ExowareArchive<S>,
    fixture: &Arc<ChainFixture>,
    config: ArchiveConfig,
    last_segment: u64,
) {
    let p = publisher(
        archive.clone(),
        Arc::new(FixtureNode::new(Arc::clone(fixture))),
        fixture.verifier(),
        config,
        fast_options(),
    )
    .await;
    for segment in config.start_segment..=last_segment {
        p.publish_segment(segment).await.expect("publish segment");
    }
}

/// Runs `fut` with [`TEST_TIMEOUT`], panicking on timeout.
pub async fn bounded<F: std::future::Future>(fut: F) -> F::Output {
    tokio::time::timeout(TEST_TIMEOUT, fut).await.expect("test timed out")
}

/// Creates a standard fixture, provisions `namespace`, and publishes segments `0..=3`.
pub async fn published(
    sim: &TestSimulator,
    namespace: &str,
) -> (Arc<ChainFixture>, ExowareArchive<ExowareStore>) {
    let fixture = Arc::new(ChainFixture::standard());
    let config = fixture_config(&fixture, TEST_N, 0, None);
    let archive = sim.archive(namespace, &config).await;
    publish_through(&archive, &fixture, config, 3).await;
    (fixture, archive)
}

/// Opens an [`crate::ArchiveReader`] for `node` with `head_ttl = Duration::ZERO`.
pub async fn reader<S: ArchiveStore>(
    archive: ExowareArchive<S>,
    node: FixtureNode,
) -> crate::ArchiveReader<S, FixtureNode> {
    reader_with(
        archive,
        node,
        crate::ReaderLimits { head_ttl: Duration::ZERO, ..Default::default() },
    )
    .await
}

/// Opens an [`crate::ArchiveReader`] for `node` with custom `limits`.
pub async fn reader_with<S: ArchiveStore>(
    archive: ExowareArchive<S>,
    node: FixtureNode,
    limits: crate::ReaderLimits,
) -> crate::ArchiveReader<S, FixtureNode> {
    let fixture = Arc::clone(&node.fixture);
    crate::ArchiveReader::open(
        archive,
        fixture.verifier(),
        Arc::new(node),
        fixture.chain_spec.chain.id(),
        fixture.blocks[0].hash(),
        limits,
    )
    .await
    .expect("reader opens")
}

/// Spawns a local [`crate::ExportServer`] backed by `node` on an ephemeral loopback port,
/// returning `(url, block_request_counter, stop_tx, join_handle)`.
#[cfg(feature = "export-server")]
pub async fn spawn_export_server<B: crate::BlockSource + 'static>(
    node: Arc<B>,
    chain_id: u64,
    genesis_hash: alloy_primitives::B256,
    config: crate::ExportServerConfig,
) -> (String, Arc<AtomicUsize>, tokio::sync::oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&hits);
    let server = crate::ExportServer::new(node, chain_id, genesis_hash, config.clone());
    let router = server.router().layer(axum::middleware::from_fn(
        move |req: axum::http::Request<axum::body::Body>, next: axum::middleware::Next| {
            let counted = Arc::clone(&counted);
            async move {
                if req.uri().path() == crate::ROUTE_EXPORT_BLOCKS {
                    counted.fetch_add(1, Ordering::Relaxed);
                }
                next.run(req).await
            }
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let transport = config.clone();
    let task = tokio::spawn(async move {
        let _ = transport
            .serve_router(router, listener, async move {
                let _ = stop_rx.await;
            })
            .await;
    });
    (url, hits, stop_tx, task)
}

/// Spawns an arbitrary `axum::Router` on an ephemeral loopback port, returning `(url, handle)`.
#[cfg(feature = "export-server")]
pub async fn spawn_router(router: axum::Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (url, task)
}
