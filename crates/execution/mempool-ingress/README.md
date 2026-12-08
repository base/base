# `base-mempool-ingress`

The stateless transaction ingress of the Base mempool: the front door users send transactions
to. It refuses what needs no chain state to refuse, sends every other transaction to every copy
of the mempool (the sequencers and the observers), and answers the user with the verdict of the
copy that leads. It holds no transaction past its delivery, so any number of ingresses can run
side by side, and `base ingress` runs one.

## What it serves

| Method | What the ingress does |
| --- | --- |
| `eth_sendRawTransaction`, `base_sendRawTransactionValidity` | `Check::shape` and a 1 ETH fee cap, then the fan-out; the answer is the leader's verdict. |
| `eth_getTransactionCount`, `eth_getTransactionByHash`, `base_transactionStatus` | Forwarded as they came to the copy that last answered as the leader. |
| `eth_sendRawTransactionSync` | Refused with `-32601`: an RPC node forwards and waits for the receipt. |
| `GET /` | 200 while listening: readiness is listening, so one copy down never takes an ingress out. |

Anything else is `-32601`. A refusal carries `data: { status, reason }`, with `status` one of
`final` (`-32003`), `notNow` (`-32005`, retry later) and `unknown` (`-32002`). `unknown` means no
copy that may lead answered within 3 s: the transaction may be held, and resubmitting the same
bytes is safe, since a copy answers a hash it holds without a check.

The validity-signature mode should be `verify-if-present` or stronger. The copies trust what
the ingress sends, so the ingress is the only place a predicate signature is verified, and its
mode must be at least theirs.

## How it delivers

Each copy has an outbox bounded in bytes (64 mebibytes) and one call in flight:
`base_insertValidatedTransactionsV2(txs, gap)`, in submission order, up to 1,024 transactions
or 8 mebibytes a batch. An idle copy gets an empty batch every 500 ms, which keeps the leader known.

- A call whose connection failed is retried with the same batch: the copy missed nothing.
- A call that timed out (5 s) or that the copy refused is dropped, and so is a transaction that
  would overflow the outbox. The copy's next batch then carries `gap: true`, and the copy reloads
  its peers' pools.
- `stop` drains: the server finishes the calls in flight, then each copy gets what its outbox
  still holds, within 5 s.

## Metrics

Scope `ingress`: `verdicts_total{status}`, `verdict_seconds`, `batches_total{copy}`,
`batch_seconds{copy}`, `dropped_total{copy,kind}`, `failed_total{copy,kind}`,
`gaps_total{copy}`, `leader{copy}` and `outbox_bytes{copy}`.

## License

Licensed under the [MIT License](https://github.com/base/base/blob/main/LICENSE).
