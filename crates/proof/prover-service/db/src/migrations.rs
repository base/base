//! Embedded `PostgreSQL` migration runner and baseline helper for `base-prover-service-db`.

use sqlx::{Connection, PgConnection, PgPool, migrate::Migrate};
use tracing::info;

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
}

/// Runs or baselines the embedded `PostgreSQL` migrations for `base-prover-service-db`.
#[derive(Debug, Clone, Copy)]
pub struct ProverServiceMigrator;

impl ProverServiceMigrator {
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

    async fn execute_locked(pool: &PgPool, baseline: Option<i64>) -> Result<(), MigrationError> {
        let mut conn = pool.acquire().await.map_err(|source| MigrationError::Database {
            context: "failed to acquire database connection for migrations",
            source,
        })?;
        // Close on drop so cancelling the future mid-query or while holding the advisory lock
        // sends Postgres `Terminate` and tears down the socket instead of running `sqlx`'s
        // return-to-pool `ping()` (which blocks on an in-flight query and can return a locked
        // session to a shared pool).
        conn.close_on_drop();

        conn.lock().await.map_err(|source| MigrationError::Migrate {
            context: "failed to acquire migration advisory lock",
            source,
        })?;

        // Hold the session advisory lock continuously across the preflight/baseline check and
        // `MIGRATOR.run`. Postgres `pg_advisory_lock` is reentrant on the same session:
        // `MIGRATOR.run` increments the hold count to 2 and decrements it back to 1 on success;
        // our outer `unlock` releases it to 0. On any error we close the session, releasing all
        // advisory locks immediately.
        let result = Self::prepare_and_migrate_locked(&mut conn, baseline).await;
        if result.is_err() {
            let _ = conn.close().await;
            return result;
        }

        let unlock_result = conn.unlock().await.map_err(|source| MigrationError::Migrate {
            context: "failed to release migration advisory lock",
            source,
        });
        let _ = conn.close().await;
        unlock_result
    }

    async fn prepare_and_migrate_locked(
        conn: &mut PgConnection,
        baseline: Option<i64>,
    ) -> Result<(), MigrationError> {
        match baseline {
            Some(through_version) => Self::baseline_locked(conn, through_version).await?,
            None => Self::ensure_safe_to_run(conn).await?,
        }

        info!("running prover-service database migrations");
        MIGRATOR.run(&mut *conn).await.map_err(|source| MigrationError::Migrate {
            context: "failed to run database migrations",
            source,
        })?;
        info!("prover-service database migrations complete");
        Ok(())
    }

    async fn ensure_safe_to_run(conn: &mut PgConnection) -> Result<(), MigrationError> {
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

        if !has_schema {
            return Ok(());
        }

        let has_recorded_migrations = if has_sqlx_table {
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM _sqlx_migrations)")
                .fetch_one(&mut *conn)
                .await
                .map_err(|source| MigrationError::Database {
                    context: "failed to inspect existing _sqlx_migrations rows",
                    source,
                })?
        } else {
            false
        };

        if !has_recorded_migrations {
            let latest = Self::versions().last().copied().unwrap_or_default();
            return Err(MigrationError::BaselineRequired { latest });
        }

        Ok(())
    }

    async fn baseline_locked(
        conn: &mut PgConnection,
        through_version: i64,
    ) -> Result<(), MigrationError> {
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
            let applied =
                tx.list_applied_migrations().await.map_err(|source| MigrationError::Migrate {
                    context: "failed to list existing _sqlx_migrations entries",
                    source,
                })?;

            if !applied.is_empty() {
                return Err(MigrationError::AlreadyBaselined { applied_count: applied.len() });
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
        Ok(())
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
}
