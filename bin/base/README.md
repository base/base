# `base`

Unified Base node binary.

## Flags

`base rpc`, `base mempool`, `base sequencer`, `base follow`, `base execution`, and `base consensus`
accept only a Base-chosen set of execution, consensus, and (for `sequencer`) builder flags.
`-h`/`--help` lists the curated flags needed to run a node; `--help-all` adds the advanced flags,
such as metering and upgrade-signal settings. Transaction pool limits apply only on `base mempool`
and `base sequencer`, transaction forwarding flags only on `base mempool`, follow flags only on
`base follow`, and proofs-history flags (`--proofs-history`, `--proofs-history.*`) on `base follow`
and `base execution`. `base sequencer` also supports every `--builder.*` flag. Standalone
`base execution` and `base consensus` keep their Engine API transport flags (`--authrpc.*`,
`--auth-ipc*`, `--l2.engine.*`); the integrated commands reject them because consensus calls
execution in memory. Any other flag is rejected, whether it comes from the command line or its
environment variable. The node refuses to start and prints one error that lists every unsupported
flag, along with any command that supports it. The full lists live in `src/surface.rs`.

Flag names start with the layer or feature they configure, such as `--execution.rpc.*`,
`--consensus.rpc.*`, `--execution.p2p.*`, `--consensus.p2p.*`, `--sequencer.*`, and `--txpool.*`. On/off switches end
in `.enabled`. The old spellings are still accepted as hidden aliases, on every node command that
has the flag:

| Old                                              | New                                                  |
| ------------------------------------------------ | ---------------------------------------------------- |
| `--http`, `--http.*`, `--ws`, `--ws.*`, `--ipcpath` | `--execution.rpc.http`, `--execution.rpc.http.*`, `--execution.rpc.ws`, `--execution.rpc.ws.*`, `--execution.rpc.ipc.path` |
| `--rpc.*` (execution), such as `--rpc.gascap`      | `--execution.rpc.*`, such as `--execution.rpc.gascap` |
| `--port`, `--addr`, `--nat`, `--bootnodes`, `--trusted-peers`, `--max-peers` | `--execution.p2p.port`, `--execution.p2p.addr`, and so on |
| `--discovery.*`, `--p2p-secret-key`, `--disable-discovery` | `--execution.p2p.discovery.*`, `--execution.p2p.secret-key`, `--execution.p2p.disable-discovery` |
| `--p2p.*`                                        | `--consensus.p2p.*`                                  |
| `--rpc.addr`, `--rpc.port`, `--rpc.*` (consensus) | `--consensus.rpc.addr`, `--consensus.rpc.port`, `--consensus.rpc.*` |
| `--p2p.sequencer.*`, `--p2p.signer.*`, `--conductor.*` | `--sequencer.*`, `--sequencer.signer.*`, `--sequencer.conductor.*` |
| `--rollup.txpool-*`, `--rollup.mempool-*`        | `--txpool.*`                                         |
| `--rollup.validity-*`                            | `--txpool.validity-*`                                |
| `--enable-metering`, `--enable-shadow-indexer`, `--enable-tx-forwarding` | `--metering.enabled`, `--shadow-indexer.enabled`, `--tx-forwarding.enabled` |
| `--builder-rpc-urls`, `--rollup.payer`, `--rollup.payer-enabled` | `--tx-forwarding.builder-urls`, `--payer.url`, `--payer.enabled` |
| `--tx-forwarding-*`                              | `--tx-forwarding.*`                                  |
| `--transaction-event-journal-path`               | `--transaction-event-journal.path`                   |
| `--validity-*`, `--execution-chain`              | `--validity.*`, `--execution.chain`                  |
| `--l1-eth-rpc`, `--l1-beacon`, `--l1-*`, `--l2-config-file`, `--l2-trust-rpc` | `--l1.rpc`, `--l1.beacon`, `--l1.*`, `--l2.config-file`, `--l2.trust-rpc` |
| `--l2-engine-*`                                  | `--l2.engine.*`                                      |
| `--source-l2-rpc`, `--l2-rpc-url`                | `--follow.source-rpc`, `--follow.local-rpc`          |
| `--rollup.sequencer`, `--rollup.sequencer-headers`, `--min-suggested-priority-fee` | `--execution.rpc.sequencer`, `--execution.rpc.sequencer-headers`, `--execution.rpc.min-suggested-priority-fee` |
| `--logs-otlp*`, `--tracing-otlp*`                | `--logs.otlp*`, `--tracing.otlp*`                    |

The execution-layer renames skip `base consensus` and `base bootnode`, whose `--port` and `--nat`
mean something else. On `base consensus`, `--port` (and `--rpc.port`) rename to
`--consensus.rpc.port`.

Supported flags keep their existing environment variables, such as `BASE_NODE_L1_ETH_RPC` for
`--l1.rpc` and `BASE_CHAIN` for `--chain`. `BASE_NODE_NETWORK` is rejected on node commands so
operators cannot silently fall back to Mainnet; use `--chain` or `BASE_CHAIN` instead. Supported
flags without one take `BASE_` plus the flag name in upper case, with `.` and `-` turned into `_`,
for example `BASE_EXECUTION_RPC_HTTP_API`. Names that would end in `_PORT` end in `_PORT_NUMBER`
instead, such as `BASE_EXECUTION_RPC_HTTP_PORT_NUMBER`, because Kubernetes sets `<SERVICE>_PORT` to
`tcp://<ip>:<port>` for every Service.

Prometheus metrics are configured uniformly across all commands with `--metrics.enabled`,
`--metrics.addr`, and `--metrics.port` (default `0.0.0.0:9090`). On commands with an embedded
execution node (`rpc`, `mempool`, `sequencer`, `follow`, `execution`, `dev`), these flags drive
reth's Prometheus endpoint (which serves both execution and consensus metrics, plus
`/debug/pprof/heap` when built with `jemalloc-prof`). The legacy `--metrics <IP:PORT>` flag stays
accepted as a hidden fallback when `--metrics.enabled` is not set. `--metrics.interval` applies
only to standalone-metrics commands (`consensus`, `bootnode`, `batcher`), since embedded execution
nodes collect metrics on scrape.

Consensus calls the embedded execution node's Engine API in memory, so Engine API transport
flags such as `--authrpc.port`, `--authrpc.jwtsecret`, `--l2.engine.jwt-secret`, and
`--l2.engine.timeout` are rejected too, with an error that explains why.

## OTLP Tracing

Unified commands, including `rpc`, `follow`, and `sequencer`, support the same
OTLP span-export options as the standalone nodes. Set
`OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`, `OTEL_EXPORTER_OTLP_PROTOCOL` (`http` or
`grpc`), and `OTEL_SERVICE_NAME`, or use their CLI equivalents:

```text
base rpc --tracing.otlp=http://localhost:4317 --tracing.otlp.protocol=grpc --tracing.otlp.filter=info,reth=debug
```

Tracing flags work before or after the subcommand. `--tracing.otlp.filter`
controls exported spans independently of stdout/file logging verbosity, and
`--tracing.otlp.sample-ratio` controls sampling. Export is disabled unless an
endpoint is configured; HTTP endpoints use `/v1/traces` and gRPC endpoints use
the collector address without that path.

## `base batcher`

`base batcher` submits L2 batch data to L1. It uses the shared logging and metrics
flags and `BASE_NODE_LOG_*` / `BASE_NODE_METRICS_*` variables (metrics port: 9090).
L1 RPC uses `--l1-rpc-url` / `BASE_NODE_L1_ETH_RPC`;
`--l1-eth-rpc` remains an alias. Other batcher settings use `BASE_BATCHER_*`,
including `BASE_BATCHER_PRIVATE_KEY` and `BASE_BATCHER_SEQUENCER_URLS`.

The batcher discovers chain configuration from its RPC endpoints, including the
batch inbox and fork configuration from the rollup config of the node whose
derivation it follows. Top-level `--chain` / `BASE_CHAIN` selection is rejected.

```text
base batcher --l1-rpc-url <url> --sequencer-urls <url>[,<url>...] --private-key <key>
```

The former standalone binary's `BATCHER_*` environment variables are replaced by
these shared or `BASE_BATCHER_*` names.

## `base rpc`

`base rpc` starts a validator-oriented node by launching an embedded execution node and an embedded
consensus node in the same process. The consensus node calls the execution node's Engine API
handlers in memory, with no socket, IPC, or JWT in between. Engine API calls also skip JSON-RPC
encoding; L2 reads, such as block queries, are still dispatched as JSON-RPC into the auth module.

The execution CLI surface is shared with the standalone execution binaries through
`base-execution-cli`. `base rpc` intentionally rejects flags for roles it does not run, including
sequencer, builder, conductor, transaction pool, and transaction-forwarding options. A query node
forwards each submitted transaction to the sequencer before it keeps a local copy, so pool limits
do not change what it sends upstream.

Supported forms:

```text
base rpc --l1.rpc <url> --l1.beacon <url>
base rpc --chain sepolia --l1.rpc <url> --l1.beacon <url>
base rpc -c 84532 --l1.rpc <url> --l1.beacon <url>
base rpc --chain ./chain.toml --l1.rpc <url> --l1.beacon <url>
```

The command also accepts an execution chain override when the `--chain` selection is used only
for consensus chain resolution:

```text
base rpc --execution.chain dev
```

The command also accepts metering flags such as `--metering.enabled` for trusted local devnet
simulation nodes.

## `base mempool`

`base mempool` runs the same embedded execution and consensus nodes as `base rpc`, and forwards
its transaction pool to builders with `base_insertValidatedTransactions`. Forwarding is always on,
so `--tx-forwarding.builder-urls` is required. The command adds the transaction pool and validity
pool limits (`--txpool.*`) and the forwarding tuning flags (`--tx-forwarding.*`) to the `base rpc`
flags.

```text
base mempool --l1.rpc <url> --l1.beacon <url> --tx-forwarding.builder-urls <url>[,<url>...]
```

`--enable-tx-forwarding` and `--tx-forwarding.enabled` are still accepted and have no effect.

## `base sequencer`

`base sequencer` starts a sequencing node by launching an embedded execution node, embedded block
builder, and embedded consensus node in the same process. The consensus node calls the
execution node's Engine API handlers in memory, with no socket, IPC, or JWT in between. Engine API
calls also skip JSON-RPC encoding; L2 reads are still dispatched as JSON-RPC into the auth module.

The command accepts the shared execution flags, builder flags, and sequencer consensus flags. It
requires L1 execution and beacon RPC endpoints, and sequencer mode requires a signing key provided
by one of `--sequencer.key`, `--sequencer.key.path`, or `--sequencer.signer.endpoint`.

Supported forms:

```text
base sequencer --l1.rpc <url> --l1.beacon <url> --sequencer.key.path <path>
base sequencer --chain sepolia --l1.rpc <url> --l1.beacon <url> --sequencer.signer.endpoint <url>
base sequencer --chain ./chain.toml --l1.rpc <url> --l1.beacon <url> --sequencer.key.path <path>
```

Useful sequencer-specific flags include:

- `--sequencer.stopped` starts the process with sequencing disabled until the admin API starts it.
  It is implied by `--sequencer.conductor.rpc`: a conductor-managed sequencer always starts stopped
  and waits for the conductor to start it.
- `--sequencer.recover` enables recovery mode and forces empty block production.
- `--sequencer.conductor.rpc` enables conductor-backed leader checks.
- `--sequencer.conductor.binary-commit` uses the conductor binary commit endpoint.
- `--builder.transaction-events.enabled` journals the builder's transaction events. Because the
  consensus node runs in the same process, the journal is gated on its own `admin_sequencerActive`
  (requires `--consensus.rpc.enable-admin`) without setting
  `--builder.transaction-events.consensus-url`.
  The gate starts closed and opens on the first `true` answer, so a restarted standby journals
  nothing while its consensus node comes up.
  With the admin API or RPC server disabled, an ephemeral `--consensus.rpc.port 0`, and no
  explicit URL,
  startup logs a warning and every sequencer journals, standbys included. The gate covers every
  event the process journals, including `TXPOOL_SEND_RAW_TRANSACTION*` for transactions submitted
  to the sequencer directly.

## `base dev`

From a checkout, download a snapshot once (optional if you already have a disposable copy), then
run it in the foreground:

```sh
just devnet snapshot download --dir "$HOME/data/my-devnet"
just devnet snapshot run --dir "$HOME/data/my-devnet"
```

These native recipes incrementally build `base` with Cargo; Docker is not required. Install the
repository's [Rust toolchain](../../rust-toolchain.toml), `just`, Go, a C/C++ compiler, libclang,
`OpenSSL` development headers, pkg-config, `CMake`, and protoc. The RPC examples below additionally use
Foundry `cast` and `jq`. See [CONTRIBUTING.md](../../CONTRIBUTING.md) for development tooling;
bare `just devnet snapshot` lists the commands.

**Use disposable data, never a running node's datadir or your only mainnet copy.** Development blocks
and minted balances permanently diverge from mainnet. To return to mainnet, restore a clean backup.
Only one process may open the database for writing.

`base dev` continues an existing snapshot datadir as a local chain: an embedded execution node and
an L1-free standalone sequencer in one process, connected in memory. It never creates,
downloads, or reinitializes data. Discovery and peers are disabled, and HTTP and WS RPC listen on
loopback. The snapshot head must be past Denim; block timestamps continue from it on the chain's
Denim schedule. Datadirs from an older `base dev` that activated Denim locally cannot be resumed;
download a current snapshot.

HTTP defaults to `http://127.0.0.1:8545`, WS to `ws://127.0.0.1:8546`; both expose ordinary `eth_*`,
`debug_*`, and `trace_*` methods. Keep these unauthenticated endpoints private: impersonation can act
as any account. Startup prints endpoints and the starting head; database repair and history-index
rebuilds can take time before sequencing starts.

```sh
just devnet snapshot run --dir "$HOME/data/my-devnet" --execution.rpc.http.port 9545 --execution.rpc.ws.port 9546
# Direct binary usage; mainnet is the default.
target/release/base dev --dir "$HOME/data/my-devnet"
# For another supported chain, select the same chain for download and run.
env -u BASE_CHAIN just devnet snapshot download --chain sepolia --dir "$HOME/data/sepolia-devnet"
BASE_CHAIN=sepolia just devnet snapshot run --dir "$HOME/data/sepolia-devnet"
```

Download has its own `--chain` flag and rejects the root `BASE_CHAIN` selector; keep it unset when
downloading. Run accepts `BASE_CHAIN`, or root `--chain` before `dev` in direct binary usage.

Stop with Ctrl+C, then rerun the same command to resume. Head, state, storage layout and pruning
settings stay in the same datadir. Downtime does not produce catch-up blocks or advance logical time.
Denim targets 200ms slots, but disk/CPU load can delay arrivals and transaction inclusion. Header
timestamps have whole-second resolution; `BaseTime` deposits carry the 200ms progression. A ten-block
wait becomes roughly two logical seconds instead of twenty; a twenty-second timestamp lock remains
twenty header seconds, with up to one second of rounding relative to `BaseTime`. Neither is a
guarantee about wall-clock latency. A receipt confirms canonical execution, not a disk flush:
forced termination can lose recent in-memory blocks as well as pending requests.

This mode tests local execution, not L1-backed derivation, bridges, safe/finalized advancement or
proofs. Use the existing [Docker/Anvil devnets](../../etc/docker/README.md) for full-stack tests and
the [snapshot benchmark harness](../../etc/systems/README.md) for benchmarks.

### Download selection and interruptions

`download` fetches full current state and headers with 1,339,200 blocks of transactions, receipts,
and account/storage history, rounded outward to archive chunk boundaries. That is 31 days of
pre-Denim 2s blocks, not archive history. `--full` keeps 13,392,000 blocks, which is 31 days at
Denim's 200ms cadence but about 310 days of 2s blocks: a mainnet `--full` download needs about
1.9 TB and unpacks to about 3.7 TB. The recipe's mainnet download in October 2026 was about
890 GB and about 1.4 TB on disk. It stops after downloading; it does not create a validator copy,
start nodes or configure a fork. The recipe allows up to 16 simultaneous HTTP downloads
(`--download-concurrency 16`).

Fresh downloads generate `reth.toml` with block bodies, receipts, and account/storage history at
pruning distance 1,339,200. The recipe removes the generated `transaction_lookup = "full"` line so
the persisted transaction-hash index is kept. The snapshot does not ship that index or the history
indices, so the first `run` rebuilds them before sequencing starts: RPC answers within seconds, but
no blocks are produced until the rebuild finishes (about 22 minutes for a mainnet download in
testing). This takes more disk space and startup work than `--minimal`. Pruning follows persisted
blocks and static-file boundaries, not an exact wall-clock expiry. Hash-based lookups still require
the corresponding transaction bodies and receipts to be retained.

An existing `reth.toml` is not overwritten. Rerunning the recipe does not upgrade a previous
minimal datadir's pruning or rebuild its missing transaction-hash index. Use a fresh directory for
a new download; never download over a datadir that has produced development blocks.

Pin a manifest when resuming an interrupted download. Verified, unchanged archive outputs are
reused; an interrupted large archive may restart from the beginning. Do not rerun download over a
datadir that has already produced development blocks; resume it with `run` instead.

```sh
# Inspect the exact archives and sizes without creating a datadir or downloading archives.
just devnet snapshot download --dir "$HOME/data/my-devnet" --print-plan-json
# Add --manifest-url <published-manifest-url> to pin a particular snapshot for download/resume.
# Equivalent direct binary download; afterwards delete `transaction_lookup = "full"` from reth.toml.
target/release/base snapshot download --download-concurrency 16 --with-txs-distance 1339200 \
  --with-receipts-distance 1339200 --with-state-history-distance 1339200 --dir "$HOME/data/my-devnet"
```

### `dev_impersonateTransaction`

Only `base dev` serves this method on its HTTP and WS RPC. It executes a call as any account
without its key, so it can fund accounts and make privileged calls:

```text
dev_impersonateTransaction({from, to?, input?, value?, gas, mint?}) -> txHash
```

`from` and `gas` are required. `input` defaults to empty, and `value` and `mint` to zero. `mint` wei
is credited to `from` before the call. Omitting `to` creates a contract. The request becomes a
deposit transaction, not a signed one: it skips signature, nonce, and fee checks, and pays no fees.
Its receipt has type `0x7e`, `effectiveGasPrice` zero, and `from` set to the impersonated account,
and each request increments that account's nonce. Use signed transactions to test admission and
fees. The dev chain keeps the snapshot's chain ID, so a transaction signed here is also valid on that
network: act as real accounts through impersonation and sign only with throwaway keys.

A returned hash means the request is queued, not mined. Requests are added in order after the
system deposits of the next block with enough gas, alongside ordinary pool transactions. Poll
`eth_getTransactionReceipt` for the hash to confirm inclusion. A call
that reverts or runs out of gas is still included, with status `0`; minted ETH is kept even then.
Each request is a distinct transaction, so repeating it runs it again.

Requests that fail validation return error `-32602`: gas below the intrinsic or calldata floor cost,
gas above the block gas limit minus 2,000,000 for system deposits, calldata over 131,072 bytes, or
init code over 49,152 bytes. Error `-32000` means retry later: the chain has not started sequencing,
or 256 requests are already pending. Pending requests are held in memory and are lost if the process stops before
they are included.

Fund a newly generated throwaway key, wait for inclusion, then submit a normal signed transfer:

```sh
RPC=http://127.0.0.1:8545
DEV_KEY=$(cast wallet new --json | jq -er '(if type == "array" then . else .data end)[0].private_key')
ACCOUNT=$(cast wallet address --private-key "$DEV_KEY")
HASH=$(cast rpc --rpc-url "$RPC" dev_impersonateTransaction \
  "{\"from\":\"$ACCOUNT\",\"to\":\"$ACCOUNT\",\"gas\":\"0x5208\",\"mint\":\"0xde0b6b3a7640000\"}" | jq -r .)
cast receipt --rpc-url "$RPC" "$HASH"
cast send --rpc-url "$RPC" --private-key "$DEV_KEY" \
  0x000000000000000000000000000000000000dEaD --value 1wei
```

For a privileged contract call, set `from` to its authorized account, `to` to the contract, and
`input` to ABI calldata (for example, `cast calldata 'setValue(uint256)' 42`). Set an adequate `gas`
limit, submit through the same method, and inspect the receipt's `status`. Application-level
signature checks inside contracts are not bypassed. Do not resubmit just because a receipt is not
available yet: a second request executes again.

### Optional container usage

An image containing this version of `base` runs the same command. On Linux, host networking keeps
the default RPC bindings on host loopback. Stop the native node before opening the same datadir:

```sh
docker run --rm -it --network host --user "$(id -u):$(id -g)" \
  -v "$HOME/data/my-devnet:/data" --entrypoint /app/base \
  "ghcr.io/base/node:<tag-containing-dev>" dev --dir /data
```

## `base execution` and `base consensus`

`base execution` runs only the execution layer, and `base consensus` runs only the consensus layer.
Use them to pair one Base half with the other, or with a third-party counterpart, over the standard
JWT-authenticated Engine API. Base's own fleets use the integrated `rpc` and `sequencer` commands.

`base execution` accepts the same execution flags as `base rpc`. It serves the Engine API on
`--authrpc.addr`/`--authrpc.port` (default `127.0.0.1:8551`). Pass `--authrpc.jwtsecret <path>`
to use a shared secret; without it, a secret is generated at `<datadir>/jwt.hex`. A configured
`--upgrade-signal.contract` requires `--upgrade-signal.l1-rpc`. For chains without a built-in
chainspec, pass a genesis file with `--execution.chain <genesis.json>`.

`base consensus` accepts the standalone consensus flags, including `--mode` (default `validator`). It
requires `--l1.rpc`, `--l1.beacon`, and `--l2.engine.rpc`. Pass the execution client's secret with
`--l2.engine.jwt-secret <path>` or `--l2.engine.jwt-encoded <hex>`.

Pair the two halves:

```text
openssl rand -hex 32 > /tmp/jwt.hex
base execution --chain sepolia --datadir ./el --authrpc.jwtsecret /tmp/jwt.hex
base consensus --chain sepolia --l1.rpc <url> --l1.beacon <url> \
  --l2.engine.rpc http://127.0.0.1:8551 --l2.engine.jwt-secret /tmp/jwt.hex
```

To use a third-party consensus client, point it at the `base execution` auth endpoint and JWT
secret. To use a third-party execution client, point `base consensus --l2.engine.rpc` at that
client's authenticated Engine API and pass its JWT secret.

## `base update`

`base update` updates the installed `base` binary by running `baseup --bin base` against the same
directory as the currently running executable. `baseup` downloads the `GitHub` release artifact,
checks the archive checksum, verifies the release signature, and installs the verified binary.

Supported forms:

```text
base update
base update --install v0.6.0
base update --update-installer
```

## Chain Selection

`--chain`/`-c` (or `BASE_CHAIN`) goes after `rpc`, `mempool`, `sequencer`, `follow`, `execution`,
`consensus`, or `bootnode`. The older `base --chain <chain> <command>` form is still accepted and
takes precedence over `BASE_CHAIN`; passing `--chain` both before and after the subcommand is an
error.

Chain selection supports:

- built-in names: `mainnet`, `sepolia`, `zeronet`, `dev`
- canonical chain names: `base`, `base-sepolia`, `base-zeronet`
- built-in L2 chain IDs: `8453`, `84532`, `763360`, `84538453`
- TOML files for custom chains:

```toml
name = "custom-chain"
l2_chain_id = 84532
l1_chain_id = 11155111
```

TOML values can be overridden with environment variables using the `BASE_CHAIN_` prefix.
