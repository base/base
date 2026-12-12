//! Store access: a small trait over the Exoware SDK so tests can inject write faults.

use std::{
    fmt,
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use bytes::Bytes;
use exoware_sdk::{
    PrefixedStoreClient, RangeMode, ReadSession, StoreClient, StoreKeyPrefix, StoreWriteBatch,
    limits::{MAX_RESPONSE_MESSAGE_BYTES, MAX_VALUE_LEN},
    prune_policy::PrunePolicy,
    transport::BalancedHttp2Config,
};

use crate::ArchiveError;

/// Default namespace under which every archive key is stored.
pub const DEFAULT_NAMESPACE: &str = "base-archive/";

/// Default per-request timeout.
pub const DEFAULT_STORE_TIMEOUT: Duration = Duration::from_secs(5);

/// Rows per `GetMany` and `Range` response frame. Any row may hold a value of up to
/// [`MAX_VALUE_LEN`], so a frame of this many rows stays within the SDK's
/// [`MAX_RESPONSE_MESSAGE_BYTES`] whatever the values are; streams keep reading frames.
pub const GET_MANY_BATCH: u32 = (MAX_RESPONSE_MESSAGE_BYTES / (MAX_VALUE_LEN + 1024)) as u32;

/// Reads that share one monotonic sequence floor: once a read observes a sequence number,
/// later reads in the session see every write sequenced at or before it.
#[async_trait]
pub trait StoreSession: Send + Sync {
    /// Reads one key.
    async fn get(&self, key: &Bytes) -> Result<Option<Bytes>, ArchiveError>;

    /// Reads several keys; the result is in request order.
    async fn get_many(&self, keys: &[Bytes]) -> Result<Vec<Option<Bytes>>, ArchiveError>;

    /// Reads the inclusive range `[start, end]`, fully consuming the stream.
    async fn range(
        &self,
        start: &Bytes,
        end: &Bytes,
        limit: usize,
        mode: RangeMode,
    ) -> Result<Vec<(Bytes, Bytes)>, ArchiveError>;

    /// Reads the inclusive range `[start, end]` forward, like [`Self::range`], but stops once
    /// the keys and values read pass `max_bytes`: the row that passes it is dropped and the
    /// rest of the range is not read. Returns the rows kept and whether the read stopped
    /// early. At most `max_bytes` plus one row is held.
    async fn range_within(
        &self,
        start: &Bytes,
        end: &Bytes,
        limit: usize,
        max_bytes: usize,
    ) -> Result<(Vec<(Bytes, Bytes)>, bool), ArchiveError>;

    /// Store calls this session has made.
    fn calls(&self) -> u64;

    /// The highest store sequence number this session's reads observed, if any.
    fn observed(&self) -> Option<u64>;
}

/// The store operations the archive needs. Keys are logical: the implementation applies the
/// namespace.
#[async_trait]
pub trait ArchiveStore: Send + Sync + fmt::Debug + 'static {
    /// Session type.
    type Session: StoreSession;

    /// Opens a monotonic read session that also sees every write made through this store.
    fn session(&self) -> Self::Session;

    /// Opens a session whose read floor stays at `floor` (none when `None`), for readers of
    /// published rows. Published rows never change and every row a marker covers was written
    /// before it, so the sequence at which a reader first saw a marker is all its reads of
    /// that marker's segments need; a floor that kept rising to the newest sequence seen would
    /// make reads wait for query replicas to catch up with unrelated writes.
    fn fixed_session(&self, floor: Option<u64>) -> Self::Session;

    /// Writes `rows` in one atomic `Put` and returns its sequence number. On error the write
    /// may or may not have been applied.
    async fn put(&self, rows: &[(Bytes, Bytes)]) -> Result<u64, ArchiveError>;

    /// Applies prune policies, in order, to this namespace.
    async fn prune(&self, policies: &[PrunePolicy]) -> Result<(), ArchiveError>;

    /// Length of the physical key prefix added to every key, for request-size accounting.
    fn key_prefix_len(&self) -> usize;
}

/// [`ArchiveStore`] over an Exoware [`PrefixedStoreClient`].
#[derive(Debug, Clone)]
pub struct ExowareStore {
    /// Namespaced client.
    pub client: PrefixedStoreClient,
    /// Per-request timeout.
    pub timeout: Duration,
    /// One more than the highest sequence number a [`ArchiveStore::put`] through this handle or
    /// any clone of it returned; 0 before the first write. Sessions start at that sequence, so a
    /// query replica that lags ingest still returns this writer's own rows.
    pub written: Arc<AtomicU64>,
}

impl ExowareStore {
    /// Creates a store for `url` under `namespace`. The SDK reads the API key from
    /// `EXOWARE_API_KEY` when set.
    ///
    /// An `https` URL makes the SDK build a rustls client, which needs a process-level crypto
    /// provider: with both of rustls's backends enabled, as in the node, rustls cannot pick one
    /// and panics. This installs the workspace's `ring` provider unless one is already installed.
    pub fn connect(url: &str, namespace: &str, timeout: Duration) -> Result<Self, ArchiveError> {
        Self::connect_with(url, namespace, timeout, 0)
    }

    /// [`Self::connect`] over `connections` independent HTTP/2 connections, each request on
    /// the one with the fewest responses in progress, so requests spread over the servers
    /// behind a connection-level load balancer and large responses do not queue behind each
    /// other on one connection. 0 keeps the SDK's default transport (one pooled client, HTTP/2
    /// when the server offers it, else HTTP/1.1). The store must accept HTTP/2 (h2c for
    /// `http`, ALPN `h2` for `https`) for `connections` above 0.
    pub fn connect_with(
        url: &str,
        namespace: &str,
        timeout: Duration,
        connections: usize,
    ) -> Result<Self, ArchiveError> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut builder = StoreClient::builder().url(url);
        if let Some(connections) = NonZeroUsize::new(connections) {
            builder = builder.balanced_http2_transport(
                BalancedHttp2Config::default()
                    .with_connections_per_origin(connections)
                    .with_request_timeout(timeout),
            );
        }
        let client = builder.build().map_err(|e| ArchiveError::store("connect", e))?;
        Self::new(client, namespace, timeout)
    }

    /// Wraps an existing client under `namespace`.
    pub fn new(
        client: StoreClient,
        namespace: &str,
        timeout: Duration,
    ) -> Result<Self, ArchiveError> {
        Self::validate_namespace(namespace)?;
        let prefix = StoreKeyPrefix::new(Bytes::copy_from_slice(namespace.as_bytes()))
            .map_err(|e| ArchiveError::InvalidConfig { reason: format!("namespace: {e}") })?;
        Ok(Self { client: client.prefixed(prefix), timeout, written: Arc::default() })
    }

    /// Requires `namespace` to match `^[a-z0-9-]+/$`: one segment of lowercase letters, digits
    /// and dashes followed by a single trailing slash. No valid namespace is then a byte prefix
    /// of another, so one archive's ranges and prunes never reach a neighbor's keys.
    pub fn validate_namespace(namespace: &str) -> Result<(), ArchiveError> {
        let body = namespace.strip_suffix('/').unwrap_or_default();
        if body.is_empty()
            || !body.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(ArchiveError::InvalidConfig {
                reason: format!("namespace {namespace:?} must match ^[a-z0-9-]+/$"),
            });
        }
        Ok(())
    }

    /// Runs `fut` under the store timeout.
    pub async fn bounded<T, E: fmt::Display>(
        timeout: Duration,
        op: &'static str,
        fut: impl Future<Output = Result<T, E>>,
    ) -> Result<T, ArchiveError> {
        tokio::time::timeout(timeout, fut).await.map_or_else(
            |_| Err(ArchiveError::store(op, format!("timed out after {timeout:?}"))),
            |result| result.map_err(|e| ArchiveError::store(op, e)),
        )
    }
}

#[async_trait]
impl ArchiveStore for ExowareStore {
    type Session = ExowareSession;

    /// Starts at the highest sequence this store wrote, so reads see its own writes.
    fn session(&self) -> Self::Session {
        let session = self.written.load(Ordering::Acquire).checked_sub(1).map_or_else(
            || self.client.create_session(),
            |sequence| self.client.create_session_with_sequence(sequence),
        );
        ExowareSession { session, timeout: self.timeout, calls: Arc::default() }
    }

    fn fixed_session(&self, floor: Option<u64>) -> Self::Session {
        ExowareSession {
            session: ReadSession::fixed(self.client.clone(), floor),
            timeout: self.timeout,
            calls: Arc::default(),
        }
    }

    async fn put(&self, rows: &[(Bytes, Bytes)]) -> Result<u64, ArchiveError> {
        let mut batch = StoreWriteBatch::new();
        batch.reserve(rows.len());
        for (key, value) in rows {
            batch.push(&self.client, key, value).map_err(|e| ArchiveError::store("put", e))?;
        }
        let sequence =
            Self::bounded(self.timeout, "put", self.client.ingest().put_prepared(&batch)).await?;
        self.written.fetch_max(sequence.saturating_add(1), Ordering::AcqRel);
        Ok(sequence)
    }

    async fn prune(&self, policies: &[PrunePolicy]) -> Result<(), ArchiveError> {
        Self::bounded(self.timeout, "prune", self.client.prune().prune(policies)).await
    }

    fn key_prefix_len(&self) -> usize {
        self.client.key_prefix().prefix().len()
    }
}

/// [`StoreSession`] over an Exoware monotonic [`ReadSession`].
#[derive(Debug, Clone)]
pub struct ExowareSession {
    /// SDK session.
    pub session: ReadSession,
    /// Per-request timeout.
    pub timeout: Duration,
    /// Store calls made so far.
    pub calls: Arc<AtomicU64>,
}

impl ExowareSession {
    /// Counts one store call.
    pub fn count(&self) {
        self.calls.fetch_add(1, Ordering::Relaxed);
    }
}

#[async_trait]
impl StoreSession for ExowareSession {
    async fn get(&self, key: &Bytes) -> Result<Option<Bytes>, ArchiveError> {
        self.count();
        ExowareStore::bounded(self.timeout, "get", self.session.get(key)).await
    }

    async fn get_many(&self, keys: &[Bytes]) -> Result<Vec<Option<Bytes>>, ArchiveError> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        self.count();
        let refs: Vec<&Bytes> = keys.iter().collect();
        let found = ExowareStore::bounded(self.timeout, "get_many", async {
            self.session.get_many(&refs, GET_MANY_BATCH).await?.collect().await
        })
        .await?;
        Ok(keys.iter().map(|key| found.get(key).cloned()).collect())
    }

    async fn range(
        &self,
        start: &Bytes,
        end: &Bytes,
        limit: usize,
        mode: RangeMode,
    ) -> Result<Vec<(Bytes, Bytes)>, ArchiveError> {
        self.count();
        ExowareStore::bounded(self.timeout, "range", async {
            self.session
                .range_stream_with_mode(start, end, limit, GET_MANY_BATCH as usize, mode)
                .await?
                .collect()
                .await
        })
        .await
    }

    /// Streams one row per frame and stops consuming the stream at the byte budget.
    async fn range_within(
        &self,
        start: &Bytes,
        end: &Bytes,
        limit: usize,
        max_bytes: usize,
    ) -> Result<(Vec<(Bytes, Bytes)>, bool), ArchiveError> {
        self.count();
        ExowareStore::bounded(self.timeout, "range", async {
            let mut stream = self
                .session
                .range_stream_with_mode(start, end, limit, 1, RangeMode::Forward)
                .await?;
            let mut rows = Vec::new();
            let mut bytes = 0usize;
            while let Some(chunk) = stream.next_chunk().await? {
                for (key, value) in chunk.rows {
                    bytes = bytes.saturating_add(key.len() + value.len());
                    if bytes > max_bytes {
                        return Ok((rows, true));
                    }
                    rows.push((key, value));
                }
            }
            Ok::<_, exoware_sdk::ClientError>((rows, false))
        })
        .await
    }

    fn calls(&self) -> u64 {
        self.calls.load(Ordering::Relaxed)
    }

    fn observed(&self) -> Option<u64> {
        self.session.evaluated_sequence()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::TestSimulator;

    /// Sessions start at the highest sequence any clone of the store wrote, never lower, so a
    /// query replica behind that write cannot answer them; the store sends that floor to the
    /// server, which rejects a floor it has not reached.
    #[tokio::test(flavor = "multi_thread")]
    async fn sessions_read_from_the_highest_sequence_this_store_wrote() {
        let sim = TestSimulator::start().await;
        let store = ExowareStore::clone(&sim.store("floor/"));
        assert_eq!(store.session().session.min_sequence_number(), None, "no write, no floor");

        let key = Bytes::from_static(b"config");
        let first = store.put(&[(key.clone(), Bytes::from_static(b"v1"))]).await.unwrap();
        assert_eq!(store.session().session.min_sequence_number(), Some(first), "first write");

        let clone = store.clone();
        let writes = (0..16u8).map(|i| {
            let writer = if i % 2 == 0 { store.clone() } else { clone.clone() };
            tokio::spawn(async move {
                writer.put(&[(Bytes::from(vec![b'k', i]), Bytes::from_static(b"x"))]).await
            })
        });
        let mut highest = first;
        for write in futures::future::join_all(writes).await {
            highest = highest.max(write.unwrap().unwrap());
        }
        assert!(highest > first, "later writes are sequenced after the first");
        for handle in [&store, &clone] {
            assert_eq!(
                handle.session().session.min_sequence_number(),
                Some(highest),
                "every clone starts at the highest write of any clone"
            );
        }
        assert_eq!(store.session().get(&key).await.unwrap(), Some(Bytes::from_static(b"v1")));

        let zero = ExowareStore::clone(&sim.store("floor/"));
        zero.written.store(1, Ordering::Release);
        assert_eq!(zero.session().session.min_sequence_number(), Some(0), "a write at 0 floors");

        let ahead = ExowareStore::clone(&sim.store("floor/"));
        ahead.written.store(highest + 1_000, Ordering::Release);
        assert!(ahead.session().get(&key).await.is_err(), "the server enforces the floor");
    }

    /// An `https` store builds its TLS client without a network call and without panicking,
    /// although the workspace enables both of rustls's crypto backends.
    #[test]
    fn https_store_connects_without_a_crypto_provider_panic() {
        let store = ExowareStore::connect("https://localhost:1", "test/", Duration::from_secs(1));
        assert!(store.is_ok(), "an https store is built: {store:?}");
    }

    /// Frames are bounded by bytes: a worst-case frame of maximum-size values fits the SDK's
    /// response budget. This checks the constant only; that `get_many` and `range` pass it to
    /// the SDK is visible at their call sites (the SDK session is a concrete type with no
    /// recording seam).
    #[test]
    fn frame_rows_fit_the_response_budget() {
        assert_eq!(GET_MANY_BATCH, 15, "15 rows of up to 32 MiB per frame");
        assert!(
            GET_MANY_BATCH as usize * (MAX_VALUE_LEN + 1024) <= MAX_RESPONSE_MESSAGE_BYTES,
            "a worst-case frame fits the response budget"
        );
    }

    /// Single-segment lowercase namespaces with one trailing slash are accepted; anything that
    /// could be a byte prefix of another namespace is rejected.
    #[test]
    fn namespace_validation() {
        for ok in ["base-archive/", "a/", "mainnet-2/", "0/"] {
            assert_eq!(ExowareStore::validate_namespace(ok), Ok(()), "{ok:?} accepted");
            assert!(
                ExowareStore::new(
                    StoreClient::new("http://127.0.0.1:1"),
                    ok,
                    DEFAULT_STORE_TIMEOUT
                )
                .is_ok(),
                "{ok:?} accepted by the constructor"
            );
        }
        for bad in ["", "/", "base-archive", "a/b/", "a//", "A/", "a_b/", "a/x", "a b/", "é/"] {
            assert!(
                matches!(
                    ExowareStore::validate_namespace(bad),
                    Err(ArchiveError::InvalidConfig { .. })
                ),
                "{bad:?} rejected"
            );
            assert!(
                matches!(
                    ExowareStore::new(
                        StoreClient::new("http://127.0.0.1:1"),
                        bad,
                        DEFAULT_STORE_TIMEOUT
                    ),
                    Err(ArchiveError::InvalidConfig { .. })
                ),
                "{bad:?} rejected by the constructor"
            );
        }
    }
}
