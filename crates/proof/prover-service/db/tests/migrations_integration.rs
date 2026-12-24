//! Integration tests for [`ProverServiceMigrator`] against a real `PostgreSQL` database.
//!
//! Each test creates a unique schema and connects with `search_path` set to that schema, so tests
//! are isolated from `public` and also verify non-`public` `search_path` behavior.
//! `run_with_cancel_terminates_postgres_backend_for_non_superuser` additionally requires
//! `DATABASE_URL` to connect as a role with `CREATEROLE` (or superuser) privileges so it can
//! create its temporary `NOSUPERUSER` test role.
//!
//! Run with:
//!   ```sh
//!   DATABASE_URL=postgres://prover:prover@localhost:5433/prover \
//!     cargo nextest run --run-ignored all -p base-prover-service-db --test migrations_integration --test-threads=1
//!   ```

use std::{future::Future, panic::AssertUnwindSafe, path::Path, str::FromStr, time::Duration};

use base_prover_service_db::{DatabaseConfig, MigrationError, ProverServiceMigrator};
use futures::FutureExt as _;
use sqlx::{
    Executor, PgPool,
    migrate::Migrate as _,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use uuid::Uuid;

struct TestSchema {
    name: String,
    admin: PgPool,
    pool: PgPool,
}

impl TestSchema {
    async fn create() -> Self {
        let url = std::env::var("DATABASE_URL")
            .unwrap_or_else(|_| "postgres://prover:prover@localhost:5433/prover".to_string());
        let name = format!("prover_mig_test_{}", Uuid::new_v4().simple());

        let admin = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(5))
            .connect(&url)
            .await
            .expect("failed to connect to test Postgres");

        admin
            .execute(format!("CREATE SCHEMA {name}").as_str())
            .await
            .expect("failed to create test schema");

        let scoped_opts = PgConnectOptions::from_str(&url)
            .expect("valid DATABASE_URL")
            .options([("search_path", name.as_str())]);
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(scoped_opts)
            .await
            .expect("failed to connect with schema search_path");

        Self { name, admin, pool }
    }

    async fn cleanup(self) {
        self.pool.close().await;
        self.admin
            .execute(format!("DROP SCHEMA IF EXISTS {} CASCADE", self.name).as_str())
            .await
            .expect("failed to drop test schema");
        self.admin.close().await;
    }

    async fn run<F, Fut>(f: F)
    where
        F: FnOnce(PgPool) -> Fut,
        Fut: Future<Output = ()>,
    {
        let test = Self::create().await;
        let pool = test.pool.clone();
        let outcome = AssertUnwindSafe(f(pool)).catch_unwind().await;
        test.cleanup().await;
        if let Err(payload) = outcome {
            std::panic::resume_unwind(payload);
        }
    }
}

async fn apply_raw_migrations_through(pool: &PgPool, through_version: i64) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    let mut entries: Vec<(i64, std::path::PathBuf)> = std::fs::read_dir(&dir)
        .expect("migrations dir should exist")
        .map(|entry| {
            let path = entry.expect("dir entry").path();
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .expect("migration file stem should be UTF-8");
            let version: i64 = stem
                .split('_')
                .next()
                .expect("migration filename should start with version")
                .parse()
                .expect("version prefix should be an integer");
            (version, path)
        })
        .collect();
    entries.sort_by_key(|(version, _)| *version);

    for (version, path) in entries {
        if version > through_version {
            break;
        }
        let sql = std::fs::read_to_string(&path).expect("migration file should be readable");
        sqlx::raw_sql(&sql).execute(pool).await.unwrap_or_else(|err| {
            panic!("failed executing raw migration {}: {err}", path.display())
        });
    }
}

async fn applied_versions(pool: &PgPool) -> Vec<i64> {
    sqlx::query_scalar("SELECT version FROM _sqlx_migrations WHERE success ORDER BY version")
        .fetch_all(pool)
        .await
        .expect("failed to query _sqlx_migrations")
}

#[tokio::test]
#[ignore = "requires a running Postgres instance"]
async fn run_applies_all_migrations_and_is_idempotent() {
    TestSchema::run(|pool| async move {
        ProverServiceMigrator::run(&pool).await.expect("initial run should apply all migrations");
        let expected = ProverServiceMigrator::versions();
        assert_eq!(applied_versions(&pool).await, expected);

        ProverServiceMigrator::run(&pool).await.expect("second run should be an idempotent no-op");
        assert_eq!(applied_versions(&pool).await, expected);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running Postgres instance"]
async fn run_fails_fast_when_schema_exists_without_sqlx_migrations_table() {
    TestSchema::run(|pool| async move {
        apply_raw_migrations_through(&pool, 18).await;

        let latest = *ProverServiceMigrator::versions().last().expect("at least one migration");
        let err = ProverServiceMigrator::run(&pool)
            .await
            .expect_err("untracked schema should require --baseline");
        assert!(
            matches!(err, MigrationError::BaselineRequired { latest: got } if got == latest),
            "unexpected error: {err:?}"
        );

        let has_sqlx_table: bool =
            sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
                .fetch_one(&pool)
                .await
                .expect("regclass query should succeed");
        assert!(!has_sqlx_table, "failed guard must not create _sqlx_migrations");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running Postgres instance"]
async fn run_fails_fast_when_schema_exists_with_empty_sqlx_migrations_table() {
    TestSchema::run(|pool| async move {
        apply_raw_migrations_through(&pool, 18).await;

        sqlx::raw_sql(
            "CREATE TABLE _sqlx_migrations ( \
                version BIGINT PRIMARY KEY, \
                description TEXT NOT NULL, \
                installed_on TIMESTAMPTZ NOT NULL DEFAULT now(), \
                success BOOLEAN NOT NULL, \
                checksum BYTEA NOT NULL, \
                execution_time BIGINT NOT NULL \
            )",
        )
        .execute(&pool)
        .await
        .expect("create empty _sqlx_migrations");

        let err = ProverServiceMigrator::run(&pool)
            .await
            .expect_err("empty _sqlx_migrations on populated schema must require --baseline");
        assert!(
            matches!(err, MigrationError::BaselineRequired { .. }),
            "unexpected error: {err:?}"
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running Postgres instance"]
async fn baseline_refuses_empty_database_without_creating_sqlx_table() {
    TestSchema::run(|pool| async move {
        let err = ProverServiceMigrator::baseline(&pool, 1)
            .await
            .expect_err("empty database must not be baselined");
        assert!(
            matches!(err, MigrationError::EmptyDatabaseForBaseline),
            "unexpected error: {err:?}"
        );

        let has_sqlx_table: bool =
            sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
                .fetch_one(&pool)
                .await
                .expect("regclass query should succeed");
        assert!(!has_sqlx_table, "refused baseline must not leave _sqlx_migrations behind");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running Postgres instance"]
async fn baseline_refuses_already_baselined_database() {
    TestSchema::run(|pool| async move {
        ProverServiceMigrator::run(&pool).await.expect("initial run should succeed");

        let expected_count = ProverServiceMigrator::versions().len();
        let err = ProverServiceMigrator::baseline(&pool, 1)
            .await
            .expect_err("already-migrated database must refuse baseline");
        assert!(
            matches!(err, MigrationError::AlreadyBaselined { applied_count } if applied_count == expected_count),
            "unexpected error: {err:?}"
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running Postgres instance"]
async fn baseline_refuses_dirty_sqlx_migrations_table() {
    TestSchema::run(|pool| async move {
        apply_raw_migrations_through(&pool, 18).await;

        sqlx::raw_sql(
            "CREATE TABLE _sqlx_migrations ( \
                version BIGINT PRIMARY KEY, \
                description TEXT NOT NULL, \
                installed_on TIMESTAMPTZ NOT NULL DEFAULT now(), \
                success BOOLEAN NOT NULL, \
                checksum BYTEA NOT NULL, \
                execution_time BIGINT NOT NULL \
            ); \
            INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
            VALUES (1, 'init schema', FALSE, E'\\\\x00', 0);",
        )
        .execute(&pool)
        .await
        .expect("seed dirty _sqlx_migrations row");

        let err = ProverServiceMigrator::baseline(&pool, 18)
            .await
            .expect_err("dirty _sqlx_migrations must refuse baseline");
        assert!(
            matches!(
                err,
                MigrationError::Migrate { source: sqlx::migrate::MigrateError::Dirty(1), .. }
            ),
            "unexpected error: {err:?}"
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running Postgres instance"]
async fn baseline_records_existing_versions_and_applies_newer_migrations() {
    TestSchema::run(|pool| async move {
        apply_raw_migrations_through(&pool, 18).await;

        ProverServiceMigrator::baseline(&pool, 18)
            .await
            .expect("baseline at 18 should record 1..=18 and apply 19..=latest");

        let expected = ProverServiceMigrator::versions();
        assert_eq!(applied_versions(&pool).await, expected);

        // Verify a post-baseline migration (021 claim_priority) actually took effect.
        let has_claim_priority: bool = sqlx::query_scalar(
            "SELECT EXISTS ( \
                SELECT 1 FROM information_schema.columns \
                WHERE table_schema = current_schema() \
                  AND table_name = 'proof_requests' \
                  AND column_name = 'claim_priority' \
            )",
        )
        .fetch_one(&pool)
        .await
        .expect("column check should succeed");
        assert!(has_claim_priority, "post-baseline migrations should have been applied");

        ProverServiceMigrator::run(&pool)
            .await
            .expect("subsequent run after baseline should succeed cleanly");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running Postgres instance"]
async fn cancelled_run_closes_pool_without_blocking_on_in_flight_lock_wait() {
    TestSchema::run(|pool| async move {
        let url = std::env::var("DATABASE_URL")
            .unwrap_or_else(|_| "postgres://prover:prover@localhost:5433/prover".to_string());
        let holder_pool = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(5))
            .connect(&url)
            .await
            .expect("failed to connect lock holder");

        let mut holder = holder_pool.acquire().await.expect("acquire holder connection");
        holder.lock().await.expect("acquire advisory lock on holder");

        // Start a migration that blocks on `pg_advisory_lock`, then cancel it mid-flight.
        let cancel_result =
            tokio::time::timeout(Duration::from_millis(200), ProverServiceMigrator::run(&pool))
                .await;
        // `close_on_drop()` tears down the blocked connection immediately instead of running
        // `return_to_pool`'s `ping()` (which would hang until the holder unlocked).
        let close_result = tokio::time::timeout(Duration::from_secs(2), pool.close()).await;

        let _ = holder.unlock().await;
        drop(holder);
        holder_pool.close().await;

        assert!(cancel_result.is_err(), "migration should block while holder owns advisory lock");
        close_result.expect("pool.close() must not hang behind an in-flight cancelled migration");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires a running Postgres instance"]
async fn run_with_cancel_terminates_postgres_backend_for_non_superuser() {
    let url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://prover:prover@localhost:5433/prover".to_string());
    let parsed = PgConnectOptions::from_str(&url).expect("valid DATABASE_URL");
    let suffix = Uuid::new_v4().simple().to_string();
    let schema = format!("prover_mig_cancel_{suffix}");
    let role = format!("prover_mig_role_{suffix}");
    let password = format!("pw_{suffix}");

    let admin = PgPoolOptions::new()
        .max_connections(2)
        .acquire_timeout(Duration::from_secs(5))
        .connect(&url)
        .await
        .expect("failed to connect admin pool");

    admin
        .execute(format!("CREATE ROLE {role} LOGIN NOSUPERUSER PASSWORD '{password}'").as_str())
        .await
        .expect("failed to create non-superuser test role");
    admin
        .execute(format!("CREATE SCHEMA AUTHORIZATION {role}").as_str())
        .await
        .expect("failed to create role-owned schema");
    admin
        .execute(format!("ALTER SCHEMA {role} RENAME TO {schema}").as_str())
        .await
        .expect("failed to rename role-owned schema");
    admin
        .execute(format!("ALTER ROLE {role} SET search_path TO {schema}").as_str())
        .await
        .expect("failed to scope role search_path");

    let db_config = DatabaseConfig {
        host: parsed.get_host().to_string(),
        port: parsed.get_port(),
        database: parsed.get_database().unwrap_or("prover").to_string(),
        username: role.clone(),
        password,
        ssl_mode: parsed.get_ssl_mode(),
        max_connections: DatabaseConfig::DEFAULT_MAX_CONNECTIONS,
        connection_timeout: Duration::from_secs(5),
    };

    let outcome = AssertUnwindSafe(async {
        let mut holder = admin.acquire().await.expect("acquire holder connection");
        holder.lock().await.expect("acquire advisory lock on holder");

        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
        let migrate_task =
            tokio::spawn(ProverServiceMigrator::run_with_cancel(db_config, None, async move {
                let _ = cancel_rx.await;
            }));

        // Wait until the migration backend is visibly blocked on `pg_advisory_lock`.
        let mut backend_pid = None;
        for _ in 0..50 {
            let pid: Option<i32> = sqlx::query_scalar(
                "SELECT pid FROM pg_stat_activity \
                 WHERE usename = $1 AND query LIKE '%pg_advisory_lock%'",
            )
            .bind(&role)
            .fetch_optional(&admin)
            .await
            .expect("query pg_stat_activity");
            if let Some(pid) = pid {
                backend_pid = Some(pid);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let backend_pid = backend_pid.expect("migration backend should appear waiting on lock");

        let _ = cancel_tx.send(());
        let err = tokio::time::timeout(Duration::from_secs(5), migrate_task)
            .await
            .expect("cancelled run_with_cancel should return promptly")
            .expect("migrate task should not panic")
            .expect_err("cancelled migration must return an error");
        assert!(matches!(err, MigrationError::Cancelled), "unexpected error: {err:?}");

        // Confirm `pg_terminate_backend` actually ended the server-side backend instead of
        // leaving it blocked on `pg_advisory_lock`.
        let mut still_running = true;
        for _ in 0..40 {
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE pid = $1 AND usename = $2)",
            )
            .bind(backend_pid)
            .bind(&role)
            .fetch_one(&admin)
            .await
            .expect("check backend termination");
            if !exists {
                still_running = false;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            !still_running,
            "cancelled migration backend {backend_pid} must be terminated on Postgres"
        );

        let _ = holder.unlock().await;
        drop(holder);
    })
    .catch_unwind()
    .await;

    let _ = admin.execute(format!("DROP SCHEMA IF EXISTS {schema} CASCADE").as_str()).await;
    let _ = admin.execute(format!("DROP ROLE IF EXISTS {role}").as_str()).await;
    admin.close().await;

    if let Err(payload) = outcome {
        std::panic::resume_unwind(payload);
    }
}
