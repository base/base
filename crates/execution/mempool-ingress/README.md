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

Anything else is `-32601`.

A transaction that is not held gets one JSON-RPC error, built once from the typed cause where it is
known (`SubmitError`, in `base-mempool-rpc`): by the leader for its refusals, by the ingress for
what its stateless check refuses. The ingress passes the leader's error on as is; nobody parses a
message. The error states the fact that decided the refusal, not a guess at whether a later block
accepts the same bytes:

| Code | When | `data` |
| --- | --- | --- |
| `-32602` | undecodable bytes, an invalid signature, invalid validity predicates (empty, too many, a storage mask, a flashblock index, a missing, passed or too distant block-number bound) | `{reason, index?, ...}`; a refused predicate signature keeps the mempool-off answer: its label string (`missing`, `unexpected`, `missing_chain_id`, `invalid`) |
| `-32000` | a rule a node checks on its own: `nonce too low`, `intrinsic gas too low`, `invalid chain ID`, a size or gas limit, `replacement transaction underpriced`, the same transaction held with different predicates | `{reason, ...}` |
| `-32003` | `insufficient funds for gas * price + value`, `transaction underpriced` (max priority fee below the node's minimum), `txpool is full` (a full pool, or an account charged by the most pooled transactions allowed), and the other refusals | `{reason, ...}` |
| `-32002` | no decision is known | `{status: "unknown", reason}` |

The messages are those wallets match where the rule has one, so a client that reads messages
keeps working. `data.reason` is a stable camelCase name and the other fields are camelCase, with
quantities as hex: for example `{reason: "nonceTooLow", nonce, next}`,
`{reason: "insufficientFunds", account, balance, cost}` (the account may be the payer),
`{reason: "replacementUnderpriced", minMaxFeePerGas, minMaxPriorityFeePerGas}`,
`{reason: "accountLimitReached", account, limit}`, and `{reason: "poolFull",
minEffectiveTipPerGas?}`. `minEffectiveTipPerGas` is the minimum coinbase payment per gas, a lower
bound on the priority fee, `min(maxPriorityFeePerGas, maxFeePerGas - base fee)`, plus any coinbase
tip per gas: no lower payment could have made room at the leader then. It is no quote, as room can
take more than one eviction, and it is absent when the refusal says nothing about the payment.
`RefusalData` lists every reason.

`-32002` means no decision is known, and the sender can retry with the same bytes, predicates and signature. Its `data.reason` is `noLeader` when every replica that
may lead answered without leading or could not take the transaction (as during a handover),
`timeout` when no verdict came within the call timeout, and, when the leader took no decision,
`stopping`, `stateUnavailable`, `headMoving` or `internal` (its check panicked). These are the
public contract, apart from the leader's metric labels. None says whether the pool holds the
transaction: another submission of the same bytes may have added it.
The user waits for the leader's answer, or until each replica that may lead has answered or failed
its call, at most the 5 s call timeout, even when calls are queued ahead of it.
`base_sendRawTransactionValidity` without predicates is refused, as a node refuses it.

A request the server cannot parse is refused before the handler: `-32602` `Invalid params`, with
the parser's text as `data`. That includes more than 64 validity predicates: the bounded decoder
stops at the 65th, so a request cannot make the ingress allocate more, as with the mempool off. No
`data.reason` is given then.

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

The leader returns ordered verdicts (`{"leader":[...]}`); each other replica returns only the number
processed (`{"follower":n}`), including refusals and failures. The ingress treats a verdict list
or count that does not match the batch size as a failed call, even for a ping. Only a sequencer
answering as leader can supply user verdicts or become the read target, never a shadow builder.

- Any failure drops the batch: a replica that cannot be reached, a timeout (5 s), an error answer,
  an HTTP status other than success, a request over the client's limit. So does a transaction
  that would overflow the outbox. The replica's next batch then carries `gap: true`, and the replica reloads the other replicas' pools.
- A starting ingress sends `gap: true` in its first call to each replica, as it cannot know what
  the ingress it replaces lost: a failed batch, a gap not delivered yet, an outbox not drained.
  The replica coalesces the asks of every ingress that starts, and rests for its reload cooldown
  after each reload, so a gap reported meanwhile waits for the cooldown to end.
- `stop` drains: the server finishes the calls in flight, then each replica gets what its outbox
  still holds, within 5 s.

## Metrics

Scope `ingress`: `verdicts_total{status}` (`held`, `refused` for the leader's refusals,
`refused_at_ingress` for the stateless check's, `failed` when the leader took no decision,
`unknown` when no replica answered as the leader), `verdict_seconds`,
`batch_seconds{copy}` (its count is the calls), `dropped_total{copy,kind}`, `failed_total{copy,kind}`,
`gaps_total{copy}`, `leader{copy}` and `outbox_bytes{copy}`.

## License

Licensed under the [MIT License](https://github.com/base/base/blob/main/LICENSE).
