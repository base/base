//! Embedded `PostgreSQL` migration runner and baseline helper for `base-prover-service-db`.

use std::{
    future::Future,
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use sqlx::{ConnectOptions as _, Connection, PgConnection, PgPool, migrate::Migrate};
use tracing::{info, warn};

use crate::DatabaseConfig;

/// Embedded `PostgreSQL` migrations for `base-prover-service-db`.
static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

/// Errors returned by [`ProverServiceMigrator`].
#[derive(Debug, thiserror::Error)]
pub enum MigrationError {
    /// Requested baseline version does not match any embedded migration.
    #[error(
        "unknown migration baseline version {version}; expected an embedded version in [{min}..={max}]"
    )]
    UnknownBaselineVersion {
        /// Requested baseline version.
        version: i64,
        /// Lowest embedded migration version.
        min: i64,
        /// Highest embedded migration version.
        max: i64,
    },
    /// Database already contains `proof_requests` without recorded `_sqlx_migrations` entries.
    #[error(
        "database already has a proof_requests table without recorded _sqlx_migrations entries \
         (likely initialized outside sqlx, e.g. docker-entrypoint-initdb.d); \
         run `base-prover-service migrate --baseline <VERSION>` with the highest \
         migration already applied (latest embedded version is {latest}; do not pass {latest} \
         unless all migrations through {latest} are already applied)"
    )]
    BaselineRequired {
        /// Latest embedded migration version.
        latest: i64,
    },
    /// Baseline was requested against a database without an existing `proof_requests` table.
    #[error(
        "refusing to baseline an empty database without a proof_requests table; \
         run `base-prover-service migrate` without --baseline instead"
    )]
    EmptyDatabaseForBaseline,
    /// Baseline was requested against a database that already has `_sqlx_migrations` rows.
    #[error(
        "refusing to baseline: _sqlx_migrations already contains {applied_count} applied migration(s); \
         run `base-prover-service migrate` without --baseline instead"
    )]
    AlreadyBaselined {
        /// Number of applied rows already recorded in `_sqlx_migrations`.
        applied_count: usize,
    },
    /// Database query, transaction, or connection error.
    #[error("{context}")]
    Database {
        /// Operation that failed.
        context: &'static str,
        /// Underlying `sqlx` error.
        #[source]
        source: sqlx::Error,
    },
    /// `sqlx` migration runner error (lock, checksum mismatch, dirty version, or SQL failure).
    #[error("{context}")]
    Migrate {
        /// Operation that failed.
        context: &'static str,
        /// Underlying `sqlx` migration error.
        #[source]
        source: sqlx::migrate::MigrateError,
    },
    /// Migration was cancelled by a shutdown signal before completing.
    #[error("database migration cancelled")]
    Cancelled,
}

/// Runs or baselines the embedded `PostgreSQL` migrations for `base-prover-service-db`.
#[derive(Debug, Clone, Copy)]
pub struct ProverServiceMigrator;

impl ProverServiceMigrator {
    /// Bound for server-side backend termination and connection shutdown after migration or
    /// cancellation.
    const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);

    /// Returns the sorted list of embedded up-migration versions.
    pub fn versions() -> Vec<i64> {
        let mut versions: Vec<i64> = MIGRATOR
            .iter()
            .filter(|m| !m.migration_type.is_down_migration())
            .map(|m| m.version)
            .collect();
        versions.sort_unstable();
        versions
    }

    /// Validates that `version` matches an embedded up-migration version.
    ///
    /// # Errors
    ///
    /// Returns [`MigrationError::UnknownBaselineVersion`] if `version` is not embedded.
    pub fn validate_baseline_version(version: i64) -> Result<(), MigrationError> {
        let versions = Self::versions();
        if versions.binary_search(&version).is_ok() {
            return Ok(());
        }

        let min = versions.first().copied().unwrap_or_default();
        let max = versions.last().copied().unwrap_or_default();
        Err(MigrationError::UnknownBaselineVersion { version, min, max })
    }

    /// Applies embedded SQL migrations to the given connection pool.
    ///
    /// Fails fast with [`MigrationError::BaselineRequired`] if the database already contains a
    /// `proof_requests` table on the active `search_path` without recorded `_sqlx_migrations`
    /// rows (for example, databases initialized via `docker-entrypoint-initdb.d` or manual
    /// `psql` scripts).
    ///
    /// # Errors
    ///
    /// Returns an error if the database requires baselining or any migration fails to apply.
    pub async fn run(pool: &PgPool) -> Result<(), MigrationError> {
        Self::execute_locked(pool, None).await
    }

    /// Records embedded migrations up to and including `through_version` as applied in
    /// `_sqlx_migrations` for an already-provisioned database, then applies any newer migrations.
    ///
    /// Table creation and baseline row inserts run inside a single transaction under `sqlx`'s
    /// migration advisory lock, so an interrupted baseline leaves no empty `_sqlx_migrations`
    /// table behind.
    ///
    /// # Errors
    ///
    /// Returns an error if `through_version` is unknown, if the database has no existing
    /// `proof_requests` table, if `_sqlx_migrations` already contains applied rows, or if any
    /// subsequent migration fails.
    pub async fn baseline(pool: &PgPool, through_version: i64) -> Result<(), MigrationError> {
        Self::validate_baseline_version(through_version)?;
        Self::execute_locked(pool, Some(through_version)).await
    }

    /// Connects directly to `PostgreSQL` and applies or baselines embedded migrations, cancelling
    /// cleanly if `cancel` resolves.
    ///
    /// On cancellation during an in-flight lock wait or migration, calls `pg_terminate_backend`
    /// for the captured migration backend (matched by `pid` and `backend_start`) and waits up to
    /// 5 seconds for `PostgreSQL` to terminate it before closing the connection so Postgres does
    /// not leave an orphaned query or session advisory lock behind.
    ///
    /// # Errors
    ///
    /// Returns an error if `baseline` is unknown, `cancel` resolves before migrations complete,
    /// or connecting or migrating fails.
    pub async fn run_with_cancel<F>(
        db_config: DatabaseConfig,
        baseline: Option<i64>,
        cancel: F,
    ) -> Result<(), MigrationError>
    where
        F: Future<Output = ()>,
    {
        if let Some(version) = baseline {
            Self::validate_baseline_version(version)?;
        }

        let mut cancel = std::pin::pin!(cancel);
        let mut conn = tokio::select! {
            biased;
            () = &mut cancel => return Err(MigrationError::Cancelled),
            res = Self::connect_migration_connection(&db_config) => res?,
        };

        let timeout = db_config.connection_timeout;
        let backend_identity = tokio::select! {
            biased;
            () = &mut cancel => {
                drop(conn);
                return Err(MigrationError::Cancelled);
            }
            res = Self::query_backend_identity(&mut conn, timeout) => match res {
                Ok(identity) => identity,
                Err(err) => {
                    drop(conn);
                    return Err(err);
                }
            },
        };

        let outcome = {
            let mut migrate_fut = std::pin::pin!(Self::lock_and_migrate(&mut conn, baseline));
            tokio::select! {
                biased;
                () = &mut cancel => None,
                res = &mut migrate_fut => Some(res),
            }
        };

        match outcome {
            Some(result) => {
                Self::close_bounded(conn.close()).await;
                result
            }
            None => {
                if let Some((pid, backend_start)) = backend_identity {
                    Self::terminate_backend(&db_config, pid, backend_start).await;
                }
                drop(conn);
                Err(MigrationError::Cancelled)
            }
        }
    }

    async fn connect_migration_connection(
        db_config: &DatabaseConfig,
    ) -> Result<PgConnection, MigrationError> {
        info!(
            host = %db_config.host,
            port = db_config.port,
            database = %db_config.database,
            username = %db_config.username,
            ssl_mode = ?db_config.ssl_mode,
            connection_timeout = ?db_config.connection_timeout,
            "connecting to database for migrations"
        );

        tokio::time::timeout(db_config.connection_timeout, db_config.connect_options().connect())
            .await
            .map_err(|_| MigrationError::Database {
                context: "timed out connecting to database for migrations",
                source: sqlx::Error::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "connection attempt timed out after {:?}",
                        db_config.connection_timeout
                    ),
                )),
            })?
            .map_err(|source| MigrationError::Database {
                context: "failed to connect to database for migrations",
                source,
            })
    }

    async fn query_backend_identity(
        conn: &mut PgConnection,
        timeout: Duration,
    ) -> Result<Option<(i32, DateTime<Utc>)>, MigrationError> {
        let query = async {
            sqlx::query_as::<_, (i32, DateTime<Utc>)>(
                "SELECT pg_backend_pid(), backend_start \
                 FROM pg_stat_activity \
                 WHERE pid = pg_backend_pid()",
            )
            .fetch_optional(conn)
            .await
        };

        match tokio::time::timeout(timeout, query).await {
            Ok(Ok(Some(identity))) => Ok(Some(identity)),
            Ok(Ok(None)) => {
                warn!("pg_stat_activity returned no row for current migration backend");
                Ok(None)
            }
            Ok(Err(err)) => {
                warn!(
                    error = %err,
                    "failed to query migration backend identity; cancellation will close the client socket only"
                );
                Ok(None)
            }
            Err(_) => Err(MigrationError::Database {
                context: "timed out querying migration backend identity",
                source: sqlx::Error::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("backend identity query timed out after {timeout:?}"),
                )),
            }),
        }
    }

    async fn terminate_backend(db_config: &DatabaseConfig, pid: i32, backend_start: DateTime<Utc>) {
        let deadline = Instant::now() + Self::CLEANUP_TIMEOUT;
        let tokio_deadline = tokio::time::Instant::from_std(deadline);
        let options = db_config.connect_options();
        let connect_result = tokio::time::timeout_at(tokio_deadline, options.connect()).await;

        let mut control = match connect_result {
            Ok(Ok(conn)) => conn,
            Ok(Err(err)) => {
                warn!(
                    backend_pid = pid,
                    error = %err,
                    "failed to connect control session to terminate PostgreSQL migration backend; check pg_stat_activity before retrying"
                );
                return;
            }
            Err(_) => {
                warn!(
                    backend_pid = pid,
                    timeout = ?Self::CLEANUP_TIMEOUT,
                    "timed out connecting control session to terminate PostgreSQL migration backend; check pg_stat_activity before retrying"
                );
                return;
            }
        };

        let remaining = deadline.saturating_duration_since(Instant::now());
        let wait_ms = Self::termination_wait_ms(remaining);
        let terminate_query = async {
            sqlx::query_scalar::<_, bool>(
                "SELECT pg_terminate_backend(pid, $3) \
                 FROM pg_stat_activity \
                 WHERE pid = $1 AND backend_start = $2",
            )
            .bind(pid)
            .bind(backend_start)
            .bind(wait_ms)
            .fetch_optional(&mut control)
            .await
        };

        match tokio::time::timeout_at(tokio_deadline, terminate_query).await {
            Ok(Ok(Some(true))) => {
                info!(backend_pid = pid, "terminated in-flight PostgreSQL migration backend");
            }
            Ok(Ok(Some(false))) => {
                warn!(
                    backend_pid = pid,
                    "PostgreSQL did not confirm migration backend exit within cleanup bound; check pg_stat_activity before retrying"
                );
            }
            Ok(Ok(None)) => {
                info!(
                    backend_pid = pid,
                    "PostgreSQL migration backend already exited before termination"
                );
            }
            Ok(Err(err)) => {
                warn!(
                    backend_pid = pid,
                    error = %err,
                    "failed to terminate in-flight PostgreSQL migration backend; check pg_stat_activity before retrying"
                );
            }
            Err(_) => {
                warn!(
                    backend_pid = pid,
                    timeout = ?Self::CLEANUP_TIMEOUT,
                    "timed out terminating in-flight PostgreSQL migration backend; check pg_stat_activity before retrying"
                );
            }
        }

        let close_budget = deadline.saturating_duration_since(Instant::now());
        if !close_budget.is_zero() {
            let _ = tokio::time::timeout(close_budget, control.close()).await;
        }
    }

    /// Computes a positive millisecond wait budget for `pg_terminate_backend(pid, timeout)`.
    ///
    /// Leaves up to 500ms of RTT headroom before the client deadline and never returns `0`,
    /// because `PostgreSQL` treats `timeout = 0` as fire-and-forget (returning `true` as soon
    /// as `SIGTERM` is sent without waiting for backend exit).
    const fn termination_wait_ms(remaining: Duration) -> i64 {
        const RTT_HEADROOM_MS: u128 = 500;
        let remaining_ms = remaining.as_millis();
        let wait_ms = if remaining_ms >= RTT_HEADROOM_MS * 2 {
            remaining_ms - RTT_HEADROOM_MS
        } else {
            remaining_ms / 2
        };
        if wait_ms == 0 {
            1
        } else if wait_ms > i64::MAX as u128 {
            i64::MAX
        } else {
            wait_ms as i64
        }
    }

    async fn close_bounded<F>(close: F)
    where
        F: Future<Output = Result<(), sqlx::Error>>,
    {
        if tokio::time::timeout(Self::CLEANUP_TIMEOUT, close).await.is_err() {
            warn!(
                timeout = ?Self::CLEANUP_TIMEOUT,
                "timed out closing migration database connection"
            );
        }
    }

    async fn execute_locked(pool: &PgPool, baseline: Option<i64>) -> Result<(), MigrationError> {
        let mut conn = pool.acquire().await.map_err(|source| MigrationError::Database {
            context: "failed to acquire database connection for migrations",
            source,
        })?;
        // Close on drop so cancelling the future tears down the client socket instead of running
        // `sqlx`'s return-to-pool `ping()` (which blocks on an in-flight query and can return a
        // locked session to a shared pool). Callers that need server-side backend termination on
        // shutdown should use `run_with_cancel`.
        conn.close_on_drop();

        let result = Self::lock_and_migrate(&mut conn, baseline).await;
        Self::close_bounded(conn.close()).await;
        result
    }

    async fn lock_and_migrate(
        conn: &mut PgConnection,
        baseline: Option<i64>,
    ) -> Result<(), MigrationError> {
        conn.lock().await.map_err(|source| MigrationError::Migrate {
            context: "failed to acquire migration advisory lock",
            source,
        })?;

        // Hold the session advisory lock continuously across the preflight/baseline check and
        // `MIGRATOR.run`. Postgres `pg_advisory_lock` is reentrant on the same session:
        // `MIGRATOR.run` increments the hold count to 2 and decrements it back to 1 on success,
        // and closing the migration session releases it to 0.
        let applied_before = match baseline {
            Some(through_version) => Self::baseline_locked(conn, through_version).await?,
            None => Self::ensure_safe_to_run(conn).await?,
        };

        let versions = Self::versions();
        let total = versions.len();
        let latest_version = versions.last().copied().unwrap_or_default();
        let started = Instant::now();

        info!(applied_before, total, latest_version, "running prover-service database migrations");
        // `run_direct` avoids `sqlx::Acquire` HRTB `Send` errors when callers spawn this future.
        MIGRATOR.run_direct(&mut *conn).await.map_err(|source| MigrationError::Migrate {
            context: "failed to run database migrations",
            source,
        })?;
        info!(
            applied = total.saturating_sub(applied_before),
            total,
            latest_version,
            elapsed = ?started.elapsed(),
            "prover-service database migrations complete"
        );
        Ok(())
    }

    async fn ensure_safe_to_run(conn: &mut PgConnection) -> Result<usize, MigrationError> {
        let (has_schema, has_sqlx_table): (bool, bool) = sqlx::query_as(
            "SELECT to_regclass('proof_requests') IS NOT NULL, \
             to_regclass('_sqlx_migrations') IS NOT NULL",
        )
        .fetch_one(&mut *conn)
        .await
        .map_err(|source| MigrationError::Database {
            context: "failed to inspect existing schema state before running migrations",
            source,
        })?;

        let applied_before = if has_sqlx_table {
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations")
                .fetch_one(&mut *conn)
                .await
                .map_err(|source| MigrationError::Database {
                    context: "failed to inspect existing _sqlx_migrations rows",
                    source,
                })?;
            usize::try_from(count).unwrap_or_default()
        } else {
            0
        };

        if has_schema && applied_before == 0 {
            let latest = Self::versions().last().copied().unwrap_or_default();
            return Err(MigrationError::BaselineRequired { latest });
        }

        Ok(applied_before)
    }

    async fn baseline_locked(
        conn: &mut PgConnection,
        through_version: i64,
    ) -> Result<usize, MigrationError> {
        let mut tx = conn.begin().await.map_err(|source| MigrationError::Database {
            context: "failed to start transaction for migration baseline",
            source,
        })?;

        let (has_schema, has_sqlx_table): (bool, bool) = sqlx::query_as(
            "SELECT to_regclass('proof_requests') IS NOT NULL, \
             to_regclass('_sqlx_migrations') IS NOT NULL",
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(|source| MigrationError::Database {
            context: "failed to check for existing schema before baselining",
            source,
        })?;

        if !has_schema {
            return Err(MigrationError::EmptyDatabaseForBaseline);
        }

        if has_sqlx_table {
            if let Some(version) =
                tx.dirty_version().await.map_err(|source| MigrationError::Migrate {
                    context: "failed to check for dirty _sqlx_migrations entries",
                    source,
                })?
            {
                return Err(MigrationError::Migrate {
                    context: "refusing to baseline database with dirty migration state",
                    source: sqlx::migrate::MigrateError::Dirty(version),
                });
            }

            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations")
                .fetch_one(&mut *tx)
                .await
                .map_err(|source| MigrationError::Database {
                    context: "failed to inspect existing _sqlx_migrations rows",
                    source,
                })?;
            let applied_count = usize::try_from(count).unwrap_or_default();
            if applied_count > 0 {
                return Err(MigrationError::AlreadyBaselined { applied_count });
            }
        } else {
            tx.ensure_migrations_table().await.map_err(|source| MigrationError::Migrate {
                context: "failed to create _sqlx_migrations table",
                source,
            })?;
        }

        let mut recorded = 0usize;
        for migration in MIGRATOR.iter() {
            if migration.migration_type.is_down_migration() || migration.version > through_version {
                continue;
            }
            sqlx::query(
                "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
                 VALUES ($1, $2, TRUE, $3, 0)",
            )
            .bind(migration.version)
            .bind(migration.description.as_ref())
            .bind(migration.checksum.as_ref())
            .execute(&mut *tx)
            .await
            .map_err(|source| MigrationError::Database {
                context: "failed to record baseline migration entry",
                source,
            })?;
            recorded += 1;
        }

        tx.commit().await.map_err(|source| MigrationError::Database {
            context: "failed to commit migration baseline transaction",
            source,
        })?;
        info!(through_version, recorded, "recorded baseline entries in _sqlx_migrations");
        Ok(recorded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_migrations_are_non_empty_and_strictly_ascending() {
        let versions = ProverServiceMigrator::versions();
        assert!(!versions.is_empty(), "embedded migrations must not be empty");
        assert_eq!(versions.first().copied(), Some(1));
        assert!(versions.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn validate_baseline_version_accepts_embedded_and_rejects_unknown() {
        let versions = ProverServiceMigrator::versions();
        let latest = *versions.last().expect("at least one embedded migration");

        ProverServiceMigrator::validate_baseline_version(1)
            .expect("version 1 should be a valid baseline");
        ProverServiceMigrator::validate_baseline_version(latest)
            .expect("latest embedded version should be a valid baseline");

        for invalid in [0, -1, latest + 1] {
            let err = ProverServiceMigrator::validate_baseline_version(invalid)
                .expect_err("unknown version should be rejected");
            assert!(
                matches!(
                    err,
                    MigrationError::UnknownBaselineVersion { version, min: 1, max }
                        if version == invalid && max == latest
                ),
                "unexpected error for {invalid}: {err:?}"
            );
        }
    }
    #[tokio::test]
    async fn run_with_cancel_validates_baseline_and_pre_cancel_before_connecting() {
        let unreachable = DatabaseConfig {
            host: "127.0.0.1".to_string(),
            port: 1,
            database: "prover".to_string(),
            username: "prover".to_string(),
            password: "prover".to_string(),
            ssl_mode: sqlx::postgres::PgSslMode::Disable,
            max_connections: DatabaseConfig::DEFAULT_MAX_CONNECTIONS,
            connection_timeout: Duration::from_secs(1),
        };

        let err = ProverServiceMigrator::run_with_cancel(
            unreachable.clone(),
            Some(0),
            std::future::pending(),
        )
        .await
        .expect_err("unknown baseline version should fail before connecting");
        assert!(matches!(err, MigrationError::UnknownBaselineVersion { version: 0, .. }));

        let err = ProverServiceMigrator::run_with_cancel(unreachable, None, std::future::ready(()))
            .await
            .expect_err("pre-cancelled migration should return Cancelled before connecting");
        assert!(matches!(err, MigrationError::Cancelled));
    }

    #[test]
    fn termination_wait_ms_is_always_positive_and_preserves_headroom() {
        assert_eq!(ProverServiceMigrator::termination_wait_ms(Duration::ZERO), 1);
        assert_eq!(ProverServiceMigrator::termination_wait_ms(Duration::from_millis(1)), 1);
        assert_eq!(ProverServiceMigrator::termination_wait_ms(Duration::from_millis(400)), 200);
        assert_eq!(ProverServiceMigrator::termination_wait_ms(Duration::from_millis(999)), 499);
        assert_eq!(ProverServiceMigrator::termination_wait_ms(Duration::from_secs(1)), 500);
        assert_eq!(ProverServiceMigrator::termination_wait_ms(Duration::from_secs(5)), 4500);
        assert_eq!(ProverServiceMigrator::termination_wait_ms(Duration::MAX), i64::MAX);
    }
}
