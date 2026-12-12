# `base-mempool-ingress`

The stateless transaction ingress of the Base mempool: the front door users send transactions
to. It refuses what needs no chain state to refuse, sends every other transaction to every replica
of the mempool (the sequencers and the shadow builders), and answers the user with the verdict of the
replica that leads. It holds no transaction past its delivery, so any number of ingresses can run
side by side, and `base ingress` runs one.

## What it serves

| Method | What the ingress does |
| --- | --- |
| `eth_sendRawTransaction`, `base_sendRawTransactionValidity` | `Check::shape`, then the fan-out; the answer is the leader's verdict. |
| `eth_getTransactionCount`, `eth_getTransactionByHash`, `base_transactionStatus` | Forwarded as they came to the replica that leads, over connections of their own. |
| `eth_sendRawTransactionSync` | Refused with `-32601`: an RPC node forwards and waits for the receipt. |
| `GET /` | 200 while listening: readiness is listening, so one replica down never takes an ingress out. |

Readiness equals liveness: `stop` closes the listener first, so a probe fails the moment the
ingress stops taking traffic.

Anything else is `-32601`. A refusal carries `data: { status, reason }`, with `status` one of
`final` (`-32003`), `notNow` (`-32005`, retry later) and `unknown` (`-32002`). `unknown` means no
replica answered as the leader: every replica that may lead answered without leading or could not take
the transaction (reason `no_leader`, as during a handover), or no verdict came within the call
timeout (reason `timeout`). The user waits for the leader's
answer, or until each replica that may lead has answered or failed its call, at most the 5 s call
timeout, even when calls are queued ahead of it. The transaction may be held, and resubmitting the same bytes is safe, since a replica
answers a hash it holds without a check. `base_sendRawTransactionValidity` without predicates
is refused, as a node refuses it. A `notNow` for a full pool adds `minPriorityFeePerGas`
(hex, wei) when a fee can help: a lower bound on the `min(maxPriorityFeePerGas, maxFeePerGas -
base fee)`, plus any coinbase tip per gas, that could admit it at the leader then. It is not a
quote: a transaction that needs more than one eviction's pool room may need more.

Reads go to the last replica that answered as the leader, until another does or a call to it
fails, so they keep working during a handover. A forwarded read is `-32002` while no replica has
answered as the leader yet, or after the last one failed. At most `MAX_READS` reads are in flight to the leader at once; more wait
for a slot, so reads cannot take the leader's connections. The request timeout (5 s) bounds a
read, its wait for a slot included.

The validity-signature mode should be `verify-if-present` or stronger. The replicas trust what
the ingress sends, so the ingress is the only place a predicate signature is verified, and its
mode must be at least theirs.

## How it delivers

Each transaction is encoded once, and its encoded length is what it counts for. Each replica has
an outbox bounded in bytes (64 mebibytes) and one call in flight:
`base_insertValidatedTransactionsV2(txs, gap)`, in submission order, at most 1,024 transactions
and as many as fit in one request of `MAX_MESSAGE_BYTES` (10 mebibytes, the client's default).
The count bound keeps a batch's checks well within the call timeout. An idle replica
gets an empty batch every 500 ms, the pace at which a replica learns whether its sequencer leads,
which keeps the leader known.

- Any failure drops the batch: a replica that cannot be reached, a timeout (5 s), an error answer,
  an HTTP status other than success, a request over the client's limit. So does a transaction
  that would overflow the outbox. The replica's next batch then carries `gap: true`, and the replica reloads the other replicas' pools.
- `stop` drains: the server finishes the calls in flight, then each replica gets what its outbox
  still holds, within 5 s.

## Metrics

Scope `ingress`: `verdicts_total{status}` (`held`, `not_now`, `final` for the leader's refusals,
`final_at_ingress` for the stateless check's, `unknown`), `verdict_seconds`,
`batch_seconds{copy}` (its count is the calls), `dropped_total{copy,kind}`, `failed_total{copy,kind}`,
`gaps_total{copy}`, `leader{copy}` and `outbox_bytes{copy}`.

## License

Licensed under the [MIT License](https://github.com/base/base/blob/main/LICENSE).
