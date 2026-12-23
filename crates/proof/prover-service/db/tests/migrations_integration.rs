//! Integration tests for [`ProverServiceMigrator`] against a real `PostgreSQL` database.
//!
//! Each test creates a unique schema and connects with `search_path` set to that schema, so tests
//! are isolated from `public` and also verify non-`public` `search_path` behavior.
//!
//! Run with:
//!   ```sh
//!   DATABASE_URL=postgres://prover:prover@localhost:5433/prover \
//!     cargo nextest run --run-ignored all -p base-prover-service-db --test migrations_integration --test-threads=1
//!   ```

use std::{path::Path, str::FromStr, time::Duration};

use base_prover_service_db::{MigrationError, ProverServiceMigrator};
use sqlx::{
    Executor, PgPool,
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
    let test = TestSchema::create().await;

    ProverServiceMigrator::run(&test.pool).await.expect("initial run should apply all migrations");
    let expected = ProverServiceMigrator::versions();
    assert_eq!(applied_versions(&test.pool).await, expected);

    ProverServiceMigrator::run(&test.pool).await.expect("second run should be an idempotent no-op");
    assert_eq!(applied_versions(&test.pool).await, expected);

    test.cleanup().await;
}

#[tokio::test]
#[ignore = "requires a running Postgres instance"]
async fn run_fails_fast_when_schema_exists_without_sqlx_migrations_table() {
    let test = TestSchema::create().await;
    apply_raw_migrations_through(&test.pool, 18).await;

    let latest = *ProverServiceMigrator::versions().last().expect("at least one migration");
    let err = ProverServiceMigrator::run(&test.pool)
        .await
        .expect_err("untracked schema should require --baseline");
    assert!(
        matches!(err, MigrationError::BaselineRequired { latest: got } if got == latest),
        "unexpected error: {err:?}"
    );

    let has_sqlx_table: bool =
        sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
            .fetch_one(&test.pool)
            .await
            .expect("regclass query should succeed");
    assert!(!has_sqlx_table, "failed guard must not create _sqlx_migrations");

    test.cleanup().await;
}

#[tokio::test]
#[ignore = "requires a running Postgres instance"]
async fn run_fails_fast_when_schema_exists_with_empty_sqlx_migrations_table() {
    let test = TestSchema::create().await;
    apply_raw_migrations_through(&test.pool, 18).await;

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
    .execute(&test.pool)
    .await
    .expect("create empty _sqlx_migrations");

    let err = ProverServiceMigrator::run(&test.pool)
        .await
        .expect_err("empty _sqlx_migrations on populated schema must require --baseline");
    assert!(matches!(err, MigrationError::BaselineRequired { .. }), "unexpected error: {err:?}");

    test.cleanup().await;
}

#[tokio::test]
#[ignore = "requires a running Postgres instance"]
async fn baseline_refuses_empty_database_without_creating_sqlx_table() {
    let test = TestSchema::create().await;

    let err = ProverServiceMigrator::baseline(&test.pool, 1)
        .await
        .expect_err("empty database must not be baselined");
    assert!(matches!(err, MigrationError::EmptyDatabaseForBaseline), "unexpected error: {err:?}");

    let has_sqlx_table: bool =
        sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
            .fetch_one(&test.pool)
            .await
            .expect("regclass query should succeed");
    assert!(!has_sqlx_table, "refused baseline must not leave _sqlx_migrations behind");

    test.cleanup().await;
}

#[tokio::test]
#[ignore = "requires a running Postgres instance"]
async fn baseline_refuses_already_baselined_database() {
    let test = TestSchema::create().await;
    ProverServiceMigrator::run(&test.pool).await.expect("initial run should succeed");

    let expected_count = ProverServiceMigrator::versions().len();
    let err = ProverServiceMigrator::baseline(&test.pool, 1)
        .await
        .expect_err("already-migrated database must refuse baseline");
    assert!(
        matches!(err, MigrationError::AlreadyBaselined { applied_count } if applied_count == expected_count),
        "unexpected error: {err:?}"
    );

    test.cleanup().await;
}

#[tokio::test]
#[ignore = "requires a running Postgres instance"]
async fn baseline_records_existing_versions_and_applies_newer_migrations() {
    let test = TestSchema::create().await;
    apply_raw_migrations_through(&test.pool, 18).await;

    ProverServiceMigrator::baseline(&test.pool, 18)
        .await
        .expect("baseline at 18 should record 1..=18 and apply 19..=latest");

    let expected = ProverServiceMigrator::versions();
    assert_eq!(applied_versions(&test.pool).await, expected);

    // Verify a post-baseline migration (021 claim_priority) actually took effect.
    let has_claim_priority: bool = sqlx::query_scalar(
        "SELECT EXISTS ( \
            SELECT 1 FROM information_schema.columns \
            WHERE table_schema = current_schema() \
              AND table_name = 'proof_requests' \
              AND column_name = 'claim_priority' \
        )",
    )
    .fetch_one(&test.pool)
    .await
    .expect("column check should succeed");
    assert!(has_claim_priority, "post-baseline migrations should have been applied");

    ProverServiceMigrator::run(&test.pool)
        .await
        .expect("subsequent run after baseline should succeed cleanly");

    test.cleanup().await;
}
