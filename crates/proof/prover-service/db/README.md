# `base-prover-service-db`

`PostgreSQL` persistence layer for prover-service proof requests and sessions.

## Worker Job Ownership

`proof_requests` is the canonical queue for requester-submitted proof work.
Requester lifecycle is stored in `status`; worker lifecycle is stored in
`job_status`. New protocol-native requests are inserted with
`job_status = 'PENDING'` and are claimed through the worker API with lock
fencing, heartbeats, and guarded proof submission.

External workers claim both ZK and TEE jobs directly from `proof_requests`.
`proof_sessions` remains available for backend-specific ZK session tracking.

## Configuration

`DatabaseConfig::from_env` builds `PgConnectOptions` directly from environment
variables. Values are passed to `PostgreSQL` verbatim without URL escaping or
percent-decoding.

| Variable                           | Required | Default   | Description                                                                                                       |
| ---------------------------------- | -------- | --------- | ----------------------------------------------------------------------------------------------------------------- |
| `POSTGRES_HOST`                    | Yes      | -         | `PostgreSQL` hostname or IP address (non-empty, no leading/trailing whitespace).                                  |
| `POSTGRES_PORT`                    | Yes      | -         | `PostgreSQL` port (`1..=65535`).                                                                                  |
| `POSTGRES_DB`                      | Yes      | -         | Database name (non-empty, no leading/trailing whitespace).                                                        |
| `POSTGRES_USER`                    | Yes      | -         | Role to authenticate as (non-empty, no leading/trailing whitespace).                                              |
| `POSTGRES_PASSWORD`                | Yes      | -         | Password for `POSTGRES_USER` (non-empty, no `\t`, `\n`, or `\r`).                                                 |
| `POSTGRES_SSLMODE`                 | No       | `require` | `PostgreSQL` TLS mode (`disable`, `allow`, `prefer`, `require`, `verify-ca`, `verify-full`; honors `PGSSLROOTCERT`). |
| `POSTGRES_MAX_CONNECTIONS`         | No       | `10`      | Maximum pool connections (`>= 1`).                                                                                |
| `POSTGRES_CONNECTION_TIMEOUT_SECS` | No       | `30`      | Connection acquire timeout in seconds (`>= 1`).                                                                   |

## Migrations

`ProverServiceMigrator` embeds the SQL files under `migrations/` using `sqlx::migrate!`:

- `ProverServiceMigrator::run(&pool)` applies pending migrations under `sqlx`'s advisory lock. It fails fast with `MigrationError::BaselineRequired` if `proof_requests` exists on the active `search_path` without recorded `_sqlx_migrations` rows. Run one migrator at a time because non-transactional `CREATE INDEX CONCURRENTLY` migrations (such as `022`) can deadlock against a concurrent migrator waiting on the advisory lock.
- `ProverServiceMigrator::baseline(&pool, through_version)` atomically creates `_sqlx_migrations` (if absent) and records embedded versions `<= through_version` inside one transaction for databases provisioned outside `sqlx`, then applies any newer migrations.
- `ProverServiceMigrator::run_with_cancel(db_config, baseline, cancel)` connects a single-connection pool, runs or baselines migrations, and terminates the Postgres backend with `pg_terminate_backend` (bounded by 5 seconds) if `cancel` resolves mid-flight.
