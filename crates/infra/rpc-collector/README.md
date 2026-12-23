# base-rpc-collector

Library behind `rpc-collector`, a monitoring service that polls L1 (Ethereum) and L2 (Base) JSON-RPC
endpoints and reports chain and node metrics to Datadog over `DogStatsD`.

## How it works

- One [`Collector`] per chain starts at the current head and walks forward block by block. Every
  [`Recorder`] of that chain runs concurrently on each block. When the collector is behind, it
  processes all available blocks without waiting for the next poll. Blocks produced while the
  service is down are not replayed.
- Chain recorders cover block contents, fees and receipts, contract events, balances, batches,
  output proposals, dispute game proofs and reorgs.
- Receipt and event log requests that fail for a transient reason, such as a node that does not know
  the block yet, are retried up to 3 times with short delays. Requests for blocks older than 30
  seconds are not retried, so that a collector that is behind can catch up.
- A recorder that still fails is logged and skipped for that block. A failed block fetch, including the
  first one, is retried on the next poll.
- [`NodeHealthChecker`] compares the head of each configured node with its grace period and, on L2,
  with the sequencer. L2 nodes are skipped for a round in which the sequencer cannot be read.
- Each canary builder gets a [`ShadowBuilderMonitor`] for liveness and a [`ShadowBlockComposer`]
  that measures the blocks it built before it reorgs to the canonical chain.
- [`SnapshotsCollector`] checks the age and size of published snapshots hourly, if configured.
- [`RpcCollector`] builds the recorders and runs all services in a [`TaskGroup`]. If any service
  stops or panics, the others are cancelled and the process exits with an error. Shutdown waits up to
  15 seconds for them to stop, then up to 2 seconds to send the remaining metrics.
- `GET /_health` on port 3001 returns `{"status":"healthy"}` while the process runs. It does not
  reflect the state of the RPC endpoints.

## Configuration

Every option of [`RpcCollectorArgs`] is a flag and an environment variable; run
`rpc-collector --help` for the list. Lists are comma-separated, and surrounding whitespace, double
quotes and empty entries are ignored. An empty string leaves an optional value unset.

Output proposals are read from the dispute game factory if one is set, or else from the output
oracle. The factory also needs `--dispute-game-type`, the type of the games to read. Update it when
the chain moves to another game type, or `base.output.latest.block` stays at the last game of the
old type.

RPC endpoints must use HTTP or HTTPS. Endpoint URLs can carry credentials, so [`RpcUrl`] hides them
in debug output, errors from [`Rpc`] providers never include them, and metrics are tagged with the
scheme and host at most. Snapshot bucket URLs must not carry credentials, because they are logged
and used as tags exactly as configured.

Metrics go to `STATSD_ADDRESS` (`host:port` or `unix:///path/to/socket`), or else to port 8125 of
`DD_AGENT_HOST`, or else to `127.0.0.1:8125`. An empty `STATSD_ADDRESS` disables them.
`STATSD_DEFAULT_TAGS` is a JSON object of tags added to every metric.

## Metrics

[`MetricNames`] lists every metric with its type and unit. Dashboards and alerts depend on the exact
names, types and tags.

## Adding a recorder or service

Implement [`Recorder`] and add it to `RpcCollector::l1_recorders` or `RpcCollector::l2_recorders`.
Services that do not follow a chain block by block implement [`Poller`] and are spawned in
`RpcCollector::run`.
