//! Store access: a small trait over the Exoware SDK so tests can inject write faults.

use std::{
    fmt,
    num::NonZeroUsize,
    ops::ControlFlow,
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

    /// Streams the inclusive range `[start, end]` forward (up to `limit` rows, one row per
    /// frame), invoking `visit` on each row until the stream finishes, `visit` returns
    /// [`ControlFlow::Break`], or `visit` returns an error. Dropping the stream early stops
    /// reading further rows from the store.
    async fn range_visit(
        &self,
        start: &Bytes,
        end: &Bytes,
        limit: usize,
        visit: &mut (dyn FnMut(Bytes, Bytes) -> Result<ControlFlow<()>, ArchiveError> + Send),
    ) -> Result<(), ArchiveError>;

    /// Reads the inclusive range `[start, end]` forward, stopping once the keys and values
    /// read pass `max_bytes` (the row that passes it is dropped). Returns the rows kept and
    /// whether the read stopped early.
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
    /// published rows.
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
#[derive(Clone)]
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

impl fmt::Debug for ExowareStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExowareStore")
            .field("timeout", &self.timeout)
            .field("written", &self.written.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl ExowareStore {
    /// Creates a store for `url` under `namespace`. The SDK reads the API key from
    /// `EXOWARE_API_KEY` when set.
    ///
    /// An `https` URL makes the SDK build a rustls client, which needs a process-level crypto
    /// provider: with both rustls backends unified in the node, rustls cannot pick one and
    /// panics. This installs the workspace's `ring` provider unless one is already installed.
    pub fn connect(url: &str, namespace: &str, timeout: Duration) -> Result<Self, ArchiveError> {
        Self::connect_with(url, namespace, timeout, 0)
    }

    /// [`Self::connect`] over `connections` independent HTTP/2 connections, each request on
    /// the one with the fewest responses in progress. `0` keeps the SDK's default transport.
    /// The store must accept HTTP/2 (h2c for `http`, ALPN `h2` for `https`) when `connections`
    /// is above 0.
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
        let client = builder
            .build()
            .map_err(|e| ArchiveError::store("connect", Self::redact_userinfo(&e.to_string())))?;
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

    /// Strips any embedded `userinfo@` segment from URLs appearing in error text so credentials
    /// placed in a store URL cannot leak into logs.
    pub fn redact_userinfo(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(scheme_end) = rest.find("://") {
            let after_scheme = scheme_end + 3;
            out.push_str(&rest[..after_scheme]);
            rest = &rest[after_scheme..];
            let authority_end = rest
                .find(|c: char| c == '/' || c == '?' || c == '#' || c.is_whitespace())
                .unwrap_or(rest.len());
            let authority = &rest[..authority_end];
            if let Some(at) = authority.rfind('@') {
                out.push_str("<redacted>@");
                out.push_str(&authority[at + 1..]);
            } else {
                out.push_str(authority);
            }
            rest = &rest[authority_end..];
        }
        out.push_str(rest);
        out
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
            |result| {
                result.map_err(|e| ArchiveError::store(op, Self::redact_userinfo(&e.to_string())))
            },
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

/// [`StoreSession`] over an Exoware [`ReadSession`].
#[derive(Clone)]
pub struct ExowareSession {
    /// SDK session.
    pub session: ReadSession,
    /// Per-request timeout.
    pub timeout: Duration,
    /// Store calls made so far.
    pub calls: Arc<AtomicU64>,
}

impl fmt::Debug for ExowareSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Omit `session` so credentials or URLs held inside the SDK client never leak (T7).
        f.debug_struct("ExowareSession")
            .field("timeout", &self.timeout)
            .field("calls", &self.calls.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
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

    /// Streams one row per frame into `visit` and drops the stream immediately on break or error.
    async fn range_visit(
        &self,
        start: &Bytes,
        end: &Bytes,
        limit: usize,
        visit: &mut (dyn FnMut(Bytes, Bytes) -> Result<ControlFlow<()>, ArchiveError> + Send),
    ) -> Result<(), ArchiveError> {
        self.count();
        let timeout = self.timeout;
        tokio::time::timeout(timeout, async {
            let mut stream = self
                .session
                .range_stream_with_mode(start, end, limit, 1, RangeMode::Forward)
                .await
                .map_err(|e| {
                    ArchiveError::store("range", ExowareStore::redact_userinfo(&e.to_string()))
                })?;
            while let Some(chunk) = stream.next_chunk().await.map_err(|e| {
                ArchiveError::store("range", ExowareStore::redact_userinfo(&e.to_string()))
            })? {
                for (key, value) in chunk.rows {
                    if visit(key, value)?.is_break() {
                        return Ok(());
                    }
                }
            }
            Ok(())
        })
        .await
        .map_err(|_| ArchiveError::store("range", format!("timed out after {timeout:?}")))?
    }

    /// Streams one row per frame and stops consuming the stream at the byte budget.
    async fn range_within(
        &self,
        start: &Bytes,
        end: &Bytes,
        limit: usize,
        max_bytes: usize,
    ) -> Result<(Vec<(Bytes, Bytes)>, bool), ArchiveError> {
        let mut rows = Vec::new();
        let mut bytes = 0usize;
        let mut stopped = false;
        self.range_visit(start, end, limit, &mut |key, value| {
            bytes = bytes.saturating_add(key.len() + value.len());
            if bytes > max_bytes {
                stopped = true;
                return Ok(ControlFlow::Break(()));
            }
            rows.push((key, value));
            Ok(ControlFlow::Continue(()))
        })
        .await?;
        Ok((rows, stopped))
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

    /// Sessions start with no floor before any write, track sequence 0 and concurrent puts
    /// across clones, and honor an unreached floor on the simulator.
    #[tokio::test(flavor = "multi_thread")]
    async fn sessions_track_written_sequence_floor() {
        let sim = TestSimulator::start().await;
        let a = sim.store("floor/");
        let b = Arc::new((*a).clone());
        assert_eq!(a.session().session.min_sequence_number(), None, "no floor before any write");

        let seq0 = a.put(&[(Bytes::from_static(b"k0"), Bytes::from_static(b"v0"))]).await.unwrap();
        assert_eq!(a.session().session.min_sequence_number(), Some(seq0));
        assert_eq!(b.session().session.min_sequence_number(), Some(seq0));

        let mut writes = tokio::task::JoinSet::new();
        for i in 1u8..=8 {
            let store = if i % 2 == 0 { Arc::clone(&a) } else { Arc::clone(&b) };
            writes.spawn(async move {
                store.put(&[(Bytes::from(vec![b'k', i]), Bytes::from_static(b"v"))]).await.unwrap()
            });
        }
        let mut highest = seq0;
        while let Some(seq) = writes.join_next().await {
            highest = highest.max(seq.unwrap());
        }
        assert_eq!(a.session().session.min_sequence_number(), Some(highest));
        assert_eq!(
            b.session().get(&Bytes::from_static(b"k0")).await.unwrap(),
            Some(Bytes::from_static(b"v0"))
        );

        // An unreached sequence floor is enforced by the simulator rather than silently ignored.
        a.written.store(highest + 100, Ordering::Release);
        assert!(matches!(
            a.session().get(&Bytes::from_static(b"k0")).await,
            Err(ArchiveError::Store { op: "get", .. })
        ));
    }

    /// Building an HTTPS client installs rustls's `ring` provider instead of panicking when
    /// multiple crypto backends are unified in the binary.
    #[test]
    fn https_store_connects_without_crypto_provider_panic() {
        let store =
            ExowareStore::connect("https://localhost:1", DEFAULT_NAMESPACE, DEFAULT_STORE_TIMEOUT)
                .expect("https client builds without panicking");
        assert_eq!(store.key_prefix_len(), DEFAULT_NAMESPACE.len());
    }

    /// Valid single-segment namespaces are accepted; prefix-overlapping or malformed ones fail.
    #[test]
    fn namespace_validation_and_userinfo_redaction() {
        for ok in [DEFAULT_NAMESPACE, "a/", "base-mainnet-v1/"] {
            assert!(ExowareStore::validate_namespace(ok).is_ok(), "{ok} should be valid");
        }
        for bad in ["", "/", "base-archive", "Base/", "a/b/", "a_b/", "a /"] {
            assert!(ExowareStore::validate_namespace(bad).is_err(), "{bad:?} should fail");
        }
        assert_eq!(
            ExowareStore::redact_userinfo("connect https://user:secret@host.example:443/path"),
            "connect https://<redacted>@host.example:443/path"
        );
        assert_eq!(
            ExowareStore::redact_userinfo("connect https://host.example:443/path"),
            "connect https://host.example:443/path"
        );
        let secret_store = ExowareStore::connect(
            "https://user:secret@localhost:1",
            DEFAULT_NAMESPACE,
            DEFAULT_STORE_TIMEOUT,
        )
        .expect("store builds");
        let debug = format!("{secret_store:?}");
        assert!(
            !debug.contains("user:secret") && !debug.contains("secret"),
            "ExowareStore Debug must omit client URL/credentials: {debug}"
        );
        let session_debug = format!("{:?}", secret_store.session());
        assert!(
            !session_debug.contains("user:secret") && !session_debug.contains("secret"),
            "ExowareSession Debug must omit SDK session URL/credentials: {session_debug}"
        );
    }
}
