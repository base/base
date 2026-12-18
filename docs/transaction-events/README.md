# Transaction Event Journal

This document defines `transaction-event/v1`, the shared business event journal
contract for Base transaction observability. Producers write newline-delimited
JSON records to a dedicated file. Stdout/stderr logs continue through the normal
Kubernetes Datadog path and must not be reused for this journal.

Vector tails these same JSONL files and ships newline-delimited event records to
`audit-archiver`. The audit HTTP ingest endpoint is collector-facing and expects
one event JSON object per line, not a wrapped JSON batch.

## Postgres Retention

`audit-archiver` stores events in Postgres for operational queries. Postgres is
not the long-term archive. Events are partitioned by retention class and UTC
day of `event_time`, and a background worker drops whole day partitions once
they age out: high-volume proxy and builder-decision events default to 3 days,
ingress and forwarding events default to 7 days, and failures, drops,
inclusion, and legacy flashblock events default to 30 days. Ingest rejects events
whose `event_time` is already outside its window or more than an hour in the
future. A retried `event_id` dedupes only within the same UTC hour of its
`event_time`. `TXPOOL_SEND_RAW_TRANSACTION_VALIDITY` uses the same warm window as
`TXPOOL_SEND_RAW_TRANSACTION`. `BUILDER_EXPIRED` and
`BUILDER_DEFERRED` use the same hot window as the other per-attempt builder
decisions.

## Configuration Fields

Rust producers should expose these config fields directly or with a
producer-specific prefix:

| Field | Type | Meaning |
| --- | --- | --- |
| `enabled` | boolean | Enables transaction event journal writes. |
| `file_path` | string | Dedicated JSONL file path tailed by Vector. |
| `queue_capacity` | integer | Bounded in-process event queue size. Producers drop on backpressure instead of blocking transaction serving paths. |
| `max_file_bytes` | integer | Maximum size of the active JSONL segment before it is renamed and a new segment is opened. |
| `max_files` | integer | Maximum number of JSONL segments retained, including the active segment. |
| `required` | boolean | If true, fail service initialization when the file writer cannot open. Runtime write failures remain observable and non-fatal. |
| `producer` | string | One of the producer identities below. |
| `network` | string | Network label, for example `base-mainnet` or `base-sepolia`. |

For Go/proxyd, mirror the same names in TOML:

```toml
[transaction_events]
enabled = true
file_path = "/var/log/base/transaction-events.jsonl"
queue_capacity = 16384
max_file_bytes = 134217728
max_files = 8
required = false
producer = "base-routing/proxyd"
network = "base-mainnet"
```

## Envelope

Each line is one JSON object:

```json
{
  "schema_version": "transaction-event/v1",
  "event_id": "0x7d5c4f...",
  "event_time": "2026-06-02T00:00:00.000000000Z",
  "producer": "base-reth-node",
  "event_type": "TXPOOL_PENDING",
  "network": "base-mainnet",
  "tx_hash": "0x1111111111111111111111111111111111111111111111111111111111111111",
  "block_hash": null,
  "block_number": null,
  "payload_id": null,
  "request_id": null,
  "data": {
    "pool": "pending"
  }
}
```

Required fields:

- `schema_version`
- `event_id`
- `event_time`
- `producer`
- `event_type`

At least one join key should normally be present: `tx_hash`,
`block_hash`/`block_number`, or `payload_id`. `request_id` is optional but useful
for proxy and ingress correlation. Producers should not emit transaction journal
events for aggregate operational conditions that cannot be tied to one of these
join keys. For example, broadcast lag is reported through logs and metrics
because the receiver only knows a skipped count, while
`INGRESS_METERING_SEND_DROPPED` is emitted once per dropped transaction only
when ingress still has the original `tx_hash`.

Producer-specific fields belong in `data`. Do not write raw transaction bytes,
calldata, full request bodies, API keys, secrets, private keys, bearer tokens,
authorization headers, raw forwarding headers, or raw client IP forwarding
chains.

Collector sidecars may add deployment-specific source metadata under
`data.observability_source` before shipping events to `audit-archiver`.
`audit-archiver` stores this object with the rest of `data`, but the shared
contract does not validate its shape.

The Rust `TransactionEvent::validate` helper rejects the wrong schema version,
empty `event_id`, and a small exact unsafe `data` key denylist such as `raw_tx`,
`calldata`, `request_body`, `authorization`, `api_key`, `headers`, and
`x-forwarded-for`. Vector collector pipelines should reject broader
case/delimiter variants such as `rawTransaction`, `requestBody`, `secret_key`,
and `privateKey` before ingest.

## Local Devnet Verification

Core devnet (`just devnet up` / `just devnet up-single`) enables durable
transaction event journals on `base-client` and `base-builder`, writing JSONL
under `.devnet/transaction-events/`. The tx-observability overlay adds the collection
pipeline (Vector, Postgres, `audit-archiver`) plus the proxyd producer; it
does not own node journal config.

```bash
just devnet tx-observability
just devnet tx-observability-smoke
```

Set `BASE_ROUTING_CONTEXT` to a local `protocols/base-routing` checkout when
testing proxyd transaction events before that implementation has landed in the
default proxyd image:

```bash
BASE_ROUTING_CONTEXT=/path/to/base-routing just devnet tx-observability
just devnet tx-observability-smoke
```

The smoke test sends one transaction through proxyd, waits for Vector to ship
JSONL events from proxyd, txpool tracing, and builder producers, and
verifies `audit-archiver` can read the persisted events back from Postgres by
transaction hash.

For local Vector health, alert or inspect `component_discarded_events_total`.
`parse_transaction_events` drops malformed JSONL lines, and
`validate_transaction_events` drops parsed events with unsafe `data` keys.

## Producer Values

- `base-reth-node`
- `base-builder`
- `base-routing/proxyd`
- `base-ingress`
- `ingress-rpc` (retired; retained so historical events remain readable)

## Txpool Tracing Example

`base-reth-node` txpool tracing can emit the existing live LRU events to the
durable journal when `--enable-transaction-event-journal` and
`--transaction-event-journal-path` are set:

```json
{"schema_version":"transaction-event/v1","event_id":"0x4d6d...","event_time":"2026-06-02T00:00:00Z","producer":"base-reth-node","event_type":"TXPOOL_PENDING","network":"base-mainnet","tx_hash":"0x1111111111111111111111111111111111111111111111111111111111111111","block_hash":null,"block_number":null,"payload_id":null,"request_id":null,"data":{"event_source":"txpool-tracing","txpool_event":"pending","event_index":0,"node_role":"mempool","pool":"pending"}}
```

## Event Vocabulary

Edge/proxy:

- `PROXY_RECEIVED` (retired; see below)
- `PROXY_REJECTED`
- `PROXY_VALIDATION_ACCEPTED`
- `PROXY_VALIDATION_REJECTED`
- `PROXY_ROUTED_TO_BACKEND`
- `PROXY_BACKEND_SUCCESS`
- `PROXY_BACKEND_FAILURE`
- `PROXY_INGRESS_RPC_ATTEMPT` (retired)
- `PROXY_INGRESS_RPC_SUCCESS` (retired)
- `PROXY_INGRESS_RPC_FAILURE` (retired)

proxyd terminal events for a decoded `eth_sendRawTransaction`: `PROXY_REJECTED`
when the address check rejects the transaction; otherwise exactly one of
`PROXY_BACKEND_SUCCESS` or `PROXY_BACKEND_FAILURE` per request per completed
`Backend.Forward` call, with `data.attempt` set to the backend index. Failover
across backends therefore produces one event per backend tried, and a batch
whose deadline expires before it is forwarded produces no terminal event.
`PROXY_BACKEND_FAILURE` covers both transport failures and backends that answer
with a JSON-RPC error (`nonce too low`, `already known`, ...); the latter carry
`rpc_error_code` and `rpc_error_message_class` in `data`. Terminal events carry
`received_at` (Unix milliseconds) in `data`, the time proxyd decoded that
request's transaction, which is why the separate `PROXY_RECEIVED` event was
retired. It is retained in the vocabulary so historical rows remain readable.

Ingress/audit (retired producer; retained so historical events remain readable):

- `INGRESS_RECEIVED`
- `SIMULATION_STARTED`
- `SIMULATION_SUCCEEDED`
- `SIMULATION_FAILED`
- `INGRESS_METERING_SEND_ATTEMPT`
- `INGRESS_METERING_SEND_SUCCESS`
- `INGRESS_METERING_SEND_FAILURE`
- `INGRESS_METERING_SEND_DROPPED`

Mempool/node:

- `TXPOOL_PENDING`
- `TXPOOL_QUEUED`
- `TXPOOL_PENDING_TO_QUEUED`
- `TXPOOL_QUEUED_TO_PENDING`
- `TXPOOL_DROPPED`
- `TXPOOL_REPLACED`
- `TXPOOL_TRACKING_OVERFLOWED`
- `TXPOOL_SEND_RAW_TRANSACTION`
- `TXPOOL_SEND_RAW_TRANSACTION_VALIDITY`

`TXPOOL_SEND_RAW_TRANSACTION` and `TXPOOL_SEND_RAW_TRANSACTION_VALIDITY` are
one-time RPC-admission events, one per unique submit path. With the new mempool
off (`--mempool.mode off`), the node that receives the transaction
(`base-reth-node`) emits them after decoding it and before sequencer forwarding or
pool insertion. With it on, the ingress (`base-ingress`) emits them after its
stateless check and before it sends the transaction to the replicas.
`tx_hash` is the join key. They are distinct from `TXPOOL_PENDING` /
`TXPOOL_QUEUED`, which record later subpool membership.
`TXPOOL_SEND_RAW_TRANSACTION_VALIDITY` is the **only** event that records a
non-empty `data.validity_predicates` (the serialized `balance`, `nonce`,
`storage`, and `block_number` list; `flashblock_index` predicates are rejected before this
event). The ingress's `TXPOOL_SEND_RAW_TRANSACTION` carries an empty list.
Downstream lifecycle events —
including `BUILDER_EXPIRED`, `BUILDER_ACCEPTED`, and
`BUILDER_INCLUDED` — must not repeat that list; join them back by `tx_hash`. A
replacement is a fresh admission with its own `tx_hash` and/or predicate list;
`TXPOOL_REPLACED.replacement_hash` links the outgoing transaction to the
incoming one. The builder insert, `base_insertValidatedTransaction(s)` with the
mempool off and `base_insertValidatedTransactionsV2` with it on (`data.rpc_method`),
uses `TXPOOL_VALIDATED_INSERT_ACCEPTED` / `TXPOOL_VALIDATED_INSERT_REJECTED`.

With the mempool off, txpool tracing journals the pool events above. With it on,
the node's own pool refuses every transaction and the builder's mempool journals
`TXPOOL_PENDING`, `TXPOOL_QUEUED`, the two moves, `TXPOOL_REPLACED` and
`TXPOOL_DROPPED` (cause in `data.reason`: `slot_consumed`, `expired`, `evicted`,
`refused`, `state_unavailable` or `check_panicked`), as producer
`base-reth-node` and only on the leader (see Leader gating). A transaction back
from a recheck or a reorg gets no new entry or move event, and its
`TXPOOL_REPLACED` carries no `replacement_hash`.

Forwarding:

- `TXPOOL_BUILDER_CONSUMED` (retired)
- `TXPOOL_BUILDER_FORWARD_ATTEMPT` (mempool off only)
- `TXPOOL_BUILDER_FORWARD_SUCCESS` (retired)
- `TXPOOL_BUILDER_FORWARD_FAILURE` (retired)
- `TXPOOL_BUILDER_FORWARD_DROPPED`
- `TXPOOL_VALIDATED_INSERT_ACCEPTED`
- `TXPOOL_VALIDATED_INSERT_REJECTED`

With the mempool off, a mempool node (`base-reth-node`) forwards each pending
transaction to every configured builder, and forwards it again every
`--tx-forwarding-resend-after-ms` while it stays pending; a transaction carrying
validity predicates is resent only after its forward to that builder failed. It
emits `TXPOOL_BUILDER_FORWARD_ATTEMPT` only for RPC retries (`data.attempt` >= 1),
and `TXPOOL_BUILDER_FORWARD_DROPPED` when a send still fails after its retries
(`data.drop_reason = "rpc_failure"`).
With it on, the ingress (`base ingress`, producer `base-ingress`) sends each
transaction once to every replica of the mempool: the sequencers and the shadow
builders. It records a transaction that never reaches a replica as
`TXPOOL_BUILDER_FORWARD_DROPPED`, with the replica in `data.copy` and the cause in
`data.kind`: `bytes` (the replica's outbox was full), `transport`, `timeout` or
`refused`. The ingress metrics count the same drops per replica, under the `copy`
label.

Neither journals a successful hand-off. `TXPOOL_BUILDER_CONSUMED`,
`TXPOOL_BUILDER_FORWARD_SUCCESS` and `TXPOOL_BUILDER_FORWARD_FAILURE` are retired
and stay in the schema so historical journals still parse. A send that reaches a
builder is recorded by that builder as `TXPOOL_VALIDATED_INSERT_ACCEPTED` or
`TXPOOL_VALIDATED_INSERT_REJECTED`, whose event ID includes the builder host and
which only the active sequencer journals. Every builder receives every
transaction, so a sender-side row per destination would duplicate the leader's
verdict and add the verdicts of standby and shadow builders, which never decide
inclusion.

One builder verdict is not journaled: a capacity discard. With the mempool off, a
store of the builder's pool (validity, standard or Base transaction sidecar) that
is full evicts the newcomer on arrival (`PoolErrorKind::DiscardedOnInsert`). With
it on, the mempool refuses it for now because the pool or one of its accounts is
full. The insert RPC still returns the error, but the builder emits no
`TXPOOL_VALIDATED_INSERT_REJECTED`. A full pool discards on most inserts, and only
the aggregate is needed to tell that a pool is full:
`txpool.builder_rpc.txs_rejected` counts the discards, under
`reason="discarded_on_insert"` with the mempool off and `reason="pool_full"` or
`"account_full"` with it on. `txpool.validity.evicted` and
`txpool.validity.pool_transactions` give the old validity pool's evictions and
occupancy (in Datadog: `base.reth_txpool_builder_rpc_txs_rejected.count`,
`base.reth_txpool_validity_evicted.count` and
`base.reth_txpool_validity_pool_transactions`). Every other pool rejection
reason is still journaled. With the mempool off, a rejection for a lasting reason (such as
`ReplacementUnderpriced`) is journaled once while the builder remembers it (up
to 30 s, fewer if the cache is full and drops it, and for an underpriced
replacement only while the recorded incumbent holds the sender's nonce slot and
the configured price bump still rules out the replacement): until then the builder answers
resends of that extension-free transaction from the earlier rejection, without
asking the pool again, and emits no second row. That row would share the first one's event
ID; `txpool.builder_rpc.txs_rejected` still counts every answer. Consequence for readers: a forwarded transaction with
neither `TXPOOL_VALIDATED_INSERT_ACCEPTED` nor `TXPOOL_VALIDATED_INSERT_REJECTED`
from the leader did not necessarily fail to reach it. Capacity discards leave no
verdict, and neither do inserts the builder refuses before asking the pool
(undecodable bytes, extension or validity-signature policy, an oversized batch).

Builder:

- `BUILDER_ACCEPTED`
- `BUILDER_REJECTED`
- `BUILDER_DEFERRED`
- `BUILDER_EXPIRED`
- `BUILDER_INCLUDED`
- `BUILDER_PAYLOAD_FINALIZED`
- `BUILDER_FLASHBLOCK_STARTED` (legacy)
- `BUILDER_FLASHBLOCK_PUBLISHED` (legacy)
- `BUILDER_FLASHBLOCK_BUILD_STOPPED` (legacy)

The three `BUILDER_FLASHBLOCK_*` types are legacy events from the retired
Flashblocks builder: they stay in the schema so historical journals still parse,
and no current builder emits them.
Older builders journaled `BUILDER_DEFERRED` when they parked a validity
transaction, with `data.defer_reason` set to
`validity_predicate_not_satisfied` or `predicate_eval_budget_exhausted`; no
current builder emits those two reasons.

Leader gating: every sequencer runs a builder, and the mempool nodes (mempool
off) or the ingress (on) send every transaction to every builder, so without
gating each builder journals its own `TXPOOL_VALIDATED_INSERT_ACCEPTED` or
`TXPOOL_VALIDATED_INSERT_REJECTED` verdict for the same transaction (five rows per transaction on mainnet). Only
the active sequencer builds blocks, so only its journal, verdicts included, is
kept. The builder polls the local consensus node's
`admin_sequencerActive` when `--builder.consensus-url` (for
example `http://localhost:9545`) is set, every
`--builder.leader-poll-interval-ms` (default 500), and
journals nothing while the answer is `false`. The unified `base sequencer`
binary runs the consensus node in the same process and defaults the URL to that
node's own admin RPC (`--rpc.addr`/`--rpc.port`, requires `--rpc.enable-admin`),
so it needs no URL, and its gate starts closed until the first `true` answer.
Leadership is read live rather than configured because it moves between
sequencers without a redeploy. Until the first answer the standalone builder
journals; a request that fails or times out keeps
the last answer and counts in
`base_builder_sequencer_leadership_poll_errors_total`, and
`base_builder_sequencer_active` reports the answer in force. Events the gate
withholds count in `transaction_events_gated_events`. Consequences for readers:
a builder's events start at the moment it became leader, so a transaction it
accepted while inactive has `BUILDER_*` events without an earlier
`TXPOOL_VALIDATED_INSERT_ACCEPTED` from that host, a rejection is journaled
only when the leader's pool rejects it, and around a transfer, for
one poll interval plus the request's latency, either both or neither sequencer
may journal.

Builder caveat: `BUILDER_ACCEPTED`, `BUILDER_REJECTED`, `BUILDER_DEFERRED`, and
`BUILDER_EXPIRED` are emitted per payload-building attempt and include
`payload_id` and `block_number`. The same transaction can therefore produce
multiple decision events across build attempts. The builder does not emit
`BUILDER_CONSIDERED`. The native builder journals only validity-gated
candidates. A candidate whose predicates pass but which the build then skips
gets `BUILDER_REJECTED` when it is rejected for good (`data.permanent` is
always `true`), and `BUILDER_DEFERRED`, with the reason in `data.defer_reason`
and its detail in `data.defer_detail`, when a later build may still include it.
In both modes, resource metering that excludes it for good rejects it, and block
gas, DA or size limits, resource metering for this block or a failed state read
defer it. With the mempool on, an EVM failure no earlier write of the block
explains rejects it, while one such a write explains (a lack of funds or a nonce
failure) and the coinbase tip defer it. With it off, a pool blob or deposit
transaction, a used nonce, and a self-paid sender that cannot cover its maximum
cost, its prepay or its fee reject it; other EVM failures and coinbase-tip
shortfalls, and a stale manifest precheck, defer it. Earlier builders journaled
the deferred cases as `BUILDER_REJECTED` with `data.permanent = false`. A
deferred candidate is deferred again on each build that reaches it and skips it,
so the same reason repeats until it is included or removed. The mempool's build
stops once the smallest transaction no longer fits the block, so the candidates behind that point get no event from
that build. A candidate
the builder parks gets no event, whether its predicate is not satisfied or
the build had already spent its time budget for evaluating validity
predicates. Parking is the most frequent builder decision and almost never
precedes an inclusion, so it is only counted, in
`base_builder_validity_predicate_evaluations_total` under
`outcome="not_satisfied"` and `outcome="budget_exhausted"`. A validity
transaction with no builder decision event may therefore have been parked,
skipped or never reached in a build; the journal does not tell those apart.
`BUILDER_EXPIRED` is the terminal discard for builder-side
windows that can never become valid again, such as an expired bundle validity
window or an expired position predicate.
`BUILDER_ACCEPTED` carries three gas figures for the transaction it executed:
`data.tx_gas_limit` is the declared limit; `data.gas_used` is the gas the
transaction was billed and its receipt reports; `data.metered_gas_used` is the
gas it actually consumed, defined as the gas it would have been billed without
gas-limit billing (gas spent less the EIP-3529-capped refund, raised to the
EIP-7623 floor; for Base transactions, sender gas raised to the sender's floor, plus
payer authentication). Before the gas-limit billing feature (Everest)
`metered_gas_used == gas_used`; after it, `gas_used` is `tx_gas_limit` for
standard transactions and `tx_gas_limit + payer_auth_gas_reserved` for Base transactions, where
`data.payer_auth_gas_reserved` (`null` for every other transaction type) is the
payer-authentication gas reserved on top of the sender's limit. The column is
continuous across the activation, so `tx_gas_limit / metered_gas_used` measures
how limits relate to consumption on both sides of it. The builder reads the
metered value from the EVM right after execution; if the EVM published none,
both metered fields are `null` rather than guessed. No receipt, header, state
root, or RPC response changes.
`BUILDER_INCLUDED` is emitted when the builder finalizes the payload it can
serve via `engine_getPayload` and includes
`data.inclusion_signal = "builder_finalized_payload"`. The payload loop emits
nonce and validation skips as `BUILDER_REJECTED` or `BUILDER_DEFERRED` rather
than inventing replacement relationships. `BUILDER_PAYLOAD_FINALIZED` is emitted once for each
built payload and links `payload_id` to the builder's block hash and number even
when the payload contains no user transactions. It includes `data.parent_hash`,
`data.transaction_count`, `data.gas_used`, `data.gas_limit`, and
`data.timestamp`.
The legacy `BUILDER_FLASHBLOCK_STARTED`, `BUILDER_FLASHBLOCK_PUBLISHED`, and
`BUILDER_FLASHBLOCK_BUILD_STOPPED` events in historical journals are
payload/flashblock-scoped. They include top-level `payload_id` and
`block_number`, plus `data.parent_hash`, `data.flashblock_index`, and
`data.target_flashblock_count`. Published events also include top-level
`block_hash`, `data.transaction_count`, `data.byte_size`, and
`data.build_duration_ms`. Build-stopped events use `data.reason` to distinguish
control-flow stops such as payload resolution winning before publish.

Canonicality caveat: builder events are local payload construction signals, not
canonical-chain or consensus-finality observations. A builder event with
`block_hash` means the builder computed or published that payload shape; it does
not by itself prove that the block later became canonical. Canonical block
history should be linked through canonical-state observers such as txpool
tracing by matching `block_hash`, `block_number`, and transaction hashes.

## Event ID Guidance

Use deterministic `event_id` values wherever the source has stable inputs.
Recommended components:

- `producer`
- `event_type`
- source timestamp bucket or source sequence
- `tx_hash`
- `request_id`
- backend/node identifier when applicable
- attempt index when applicable

If a source cannot produce an exactly deterministic ID, document why in the
producer implementation and include enough fields in `data` for
`audit-archiver` to enforce database-side uniqueness.

## proxyd Examples

Backend rejected the transaction with a JSON-RPC error:

```json
{
  "schema_version": "transaction-event/v1",
  "event_id": "0x1f3f...",
  "event_time": "2026-06-02T00:00:00.000000000Z",
  "producer": "base-routing/proxyd",
  "event_type": "PROXY_BACKEND_FAILURE",
  "network": "base-mainnet",
  "tx_hash": "0x2222222222222222222222222222222222222222222222222222222222222222",
  "block_hash": null,
  "block_number": null,
  "payload_id": null,
  "request_id": "req-abc",
  "data": {
    "rpc_method": "eth_sendRawTransaction",
    "received_at": 1780358399987,
    "backend_group": "main",
    "backend": "reth-mainnet-0",
    "attempt": 0,
    "latency_ms": 13,
    "rpc_error_code": -32000,
    "rpc_error_message_class": "nonce_too_low"
  }
}
```

Validation rejection:

```json
{
  "schema_version": "transaction-event/v1",
  "event_id": "0x2a4b...",
  "event_time": "2026-06-02T00:00:00.000000000Z",
  "producer": "base-routing/proxyd",
  "event_type": "PROXY_VALIDATION_REJECTED",
  "network": "base-mainnet",
  "tx_hash": "0x2222222222222222222222222222222222222222222222222222222222222222",
  "block_hash": null,
  "block_number": null,
  "payload_id": null,
  "request_id": "req-abc",
  "data": {
    "rpc_method": "eth_sendRawTransaction",
    "validation_service": "tx-validation",
    "fail_open": false
  }
}
```

Routed to node:

```json
{
  "schema_version": "transaction-event/v1",
  "event_id": "0x3b5c...",
  "event_time": "2026-06-02T00:00:00.000000000Z",
  "producer": "base-routing/proxyd",
  "event_type": "PROXY_ROUTED_TO_BACKEND",
  "network": "base-mainnet",
  "tx_hash": "0x2222222222222222222222222222222222222222222222222222222222222222",
  "block_hash": null,
  "block_number": null,
  "payload_id": null,
  "request_id": "req-abc",
  "data": {
    "backend": "reth-mainnet-0",
    "attempt_index": 0
  }
}
```

## Mempool / Builder Examples

Validity admission. This is the only event that carries `data.validity_predicates`.
Join later expiry, accept, and include events by `tx_hash`:

```json
{
  "schema_version": "transaction-event/v1",
  "event_id": "0x4c6d...",
  "event_time": "2026-06-02T00:00:00.000000000Z",
  "producer": "base-reth-node",
  "event_type": "TXPOOL_SEND_RAW_TRANSACTION_VALIDITY",
  "network": "base-mainnet",
  "tx_hash": "0x3333333333333333333333333333333333333333333333333333333333333333",
  "block_hash": null,
  "block_number": null,
  "payload_id": null,
  "request_id": null,
  "data": {
    "rpc_method": "base_sendRawTransactionValidity",
    "validity_predicates": [
      {
        "type": "storage",
        "params": {
          "address": "0xabababababababababababababababababababab",
          "slot": "0x1",
          "mask": "0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
          "op": "=",
          "value": "0x1"
        }
      }
    ]
  }
}
```

Terminal builder-side expiry:

```json
{
  "schema_version": "transaction-event/v1",
  "event_id": "0x6e8f...",
  "event_time": "2026-06-02T00:00:00.400000000Z",
  "producer": "base-builder",
  "event_type": "BUILDER_EXPIRED",
  "network": "base-mainnet",
  "tx_hash": "0x4444444444444444444444444444444444444444444444444444444444444444",
  "block_hash": null,
  "block_number": 123,
  "payload_id": "0x0102030405060708",
  "request_id": null,
  "data": {
    "builder_mode": "native",
    "source_queue": "txpool_best",
    "parent_hash": "0x5555555555555555555555555555555555555555555555555555555555555555",
    "expire_reason": "validity_predicate_expired",
    "expire_detail": "a validity predicate can no longer be satisfied at or after the current block"
  }
}
```

Accepted under gas-limit billing. `gas_used` is the billed gas (here the
declared `tx_gas_limit`) and `metered_gas_used` the gas the transfer consumed;
`payer_auth_gas_reserved` is non-null only for Base transactions:

```json
{
  "schema_version": "transaction-event/v1",
  "event_id": "0x7f90...",
  "event_time": "2026-06-02T00:00:00.600000000Z",
  "producer": "base-builder",
  "event_type": "BUILDER_ACCEPTED",
  "network": "base-mainnet",
  "tx_hash": "0x3333333333333333333333333333333333333333333333333333333333333333",
  "block_hash": null,
  "block_number": 123,
  "payload_id": "0x0102030405060708",
  "request_id": null,
  "data": {
    "builder_mode": "native",
    "source_queue": "txpool_best",
    "parent_hash": "0x5555555555555555555555555555555555555555555555555555555555555555",
    "tx_gas_limit": 100000,
    "gas_used": 100000,
    "metered_gas_used": 21000,
    "payer_auth_gas_reserved": null
  }
}
```
