# `base-prover-service`

Standalone JSON-RPC binary for the Base prover service.

Runs the prover-service requester and worker APIs, backed by Postgres. It queues
proof requests, leases work to external workers, tracks heartbeats, and stores
submitted results.

This binary does not run proving backends in-process. ZK and TEE proof
generation runs in separate worker processes that claim jobs through the worker
API.

## Security Model

The unauthenticated requester and worker APIs are internal service endpoints.
Restrict them to trusted components with private-network controls; never expose
them publicly. Wildcard binds support container networking: the in-container
listener must accept forwarded traffic, so the deployment — not
`RPC_LISTEN_ADDR` — decides who can reach it.

The requester API is the more sensitive of the two. It accepts a
caller-controlled `zk_backend`, including the paid `network` variant, so a
reachable port lets any caller spend the deployment's requester funds, with no
cumulative cap. It also exposes `deleteProofRequest`, `deleteProofsByTeeSigner`,
and `listProofs`, so a reachable port allows deleting proofs already paid for.

The standalone Compose stack therefore publishes the requester port on
`127.0.0.1` only (see `etc/docker/docker-compose.prover.yml`). It uses a NAT
bridge network rather than `routed` or `nat-unprotected`, and `just prover up`
rejects reused networks with direct-routing options. Reaching it from another
host requires putting your own authenticated proxy in front of the loopback
port, not republishing the port on a public interface. See
[`docs/guides/STANDALONE_PROVING.md`](../../../docs/guides/STANDALONE_PROVING.md).

## Health Probes and Shutdown

The binary always runs an HTTP health server on `0.0.0.0:8080` by default
(`--health.addr` / `--health.port`, or `BASE_PROVER_SERVICE_HEALTH_ADDR` /
`BASE_PROVER_SERVICE_HEALTH_PORT`):

- `GET /healthz` returns `200` while the process is alive, including during database
  initialization and shutdown drain.
- `GET /readyz` returns `503` until Postgres connects and both JSON-RPC listeners
  are bound and serving, `200` while serving, and `503` once shutdown starts.

On `SIGINT` or `SIGTERM`, the service flips `/readyz` to `503`, stops accepting new
RPC connections immediately, drains in-flight RPCs and `StatusPoller` for up to 15
seconds, and then stops the health server and closes the database pool for up to 5
seconds. Exceeding either shutdown deadline logs the unfinished components, aborts hung
background tasks (`StatusPoller` and the health server), and exits non-zero (any wedged
JSON-RPC handlers are torn down when the runtime exits).

In Kubernetes, configure a `preStop` sleep long enough for `EndpointSlice` removal to
propagate to load balancers before `SIGTERM` closes the RPC listeners, and set
`terminationGracePeriodSeconds` above `preStop` plus 20 seconds. Because `preStop`
runs before `SIGTERM` (while `/readyz` still returns `200`), deployments whose load
balancers deregister solely by polling `/readyz` need a proxy or termination hook in
front of the service.

## Database Migrations

Apply embedded `PostgreSQL` migrations before starting the service:

```sh
base-prover-service migrate
```

The `migrate` subcommand ignores service, metrics, health, and `OpenTelemetry` tracing flags and environment variables. It opens a single direct connection configured from `POSTGRES_*` (plus standard `sqlx`/`libpq` variables such as `PGSSLROOTCERT`) and logs using `BASE_PROVER_SERVICE_LOG_*` (or `RUST_LOG`).

Run one migrator at a time (for example, a single Kubernetes Job or init container). Non-transactional migrations such as `022_add_job_claim_priority_index.sql` (`CREATE INDEX CONCURRENTLY`) can deadlock if a second migrator blocks on `sqlx`'s advisory lock. On `SIGINT` or `SIGTERM`, `migrate` stops waiting, calls `pg_terminate_backend` on the migration session and waits up to 5 seconds for `PostgreSQL` to terminate it (aborting in-flight statements and releasing the advisory lock), closes the connection, and exits non-zero. If `pg_terminate_backend` fails or does not confirm exit (for example, on network loss), check `pg_stat_activity` for an orphaned backend before retrying. If `022` was interrupted before version 22 was recorded, the index may exist in a valid or `INVALID` state; drop it with `DROP INDEX CONCURRENTLY IF EXISTS idx_proof_requests_job_claim_priority;` before retrying.

Databases initialized outside `sqlx` (for example through `docker-entrypoint-initdb.d`) lack `_sqlx_migrations` entries; `migrate` fails fast on those rather than replaying DDL from `001`. Adopt an existing database once by passing the highest migration version already applied:

```sh
base-prover-service migrate --baseline <VERSION>
```

If `--baseline` is run with a version lower than the schema already applied, baseline rows up through `<VERSION>` commit before later migrations run, and idempotent or newer migrations may also commit before a conflict stops the run. Recover by inspecting `_sqlx_migrations` and the database schema to determine the highest version actually applied, then running `DROP TABLE _sqlx_migrations;` and re-running `--baseline` with that version.
