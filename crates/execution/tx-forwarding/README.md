# base-tx-forwarding

Transaction forwarding service and node extension for Base. Forwards transactions from the mempool to builder RPC endpoints.

## Overview

This crate provides:

- **`TxForwardingService`**: Starts one reader and forwarder pipeline per destination
- **`TxForwardingHandle`**: Gracefully stops readers and drains destination queues
- **Per-destination delivery**: Each builder has an independent bounded queue and deduplication cache
- **Resend logic**: Automatically resends transactions that haven't been included after a configurable window; validity transactions are resent only after a failed forward, because they are expected to wait in the pool until their predicates hold and the builder keeps them until their block expiry

## Forwarding order

Each reader fills its builder's queue from two lanes. A configured percentage of picks
(`--tx-forwarding-fifo-percent`, default 20) takes the oldest pending transaction. The rest take
the highest tip-per-gas bid, ranked the same way as the builder's `coinbase-tip` pool ordering.
Picks are interleaved, so at 20% every fifth transaction in a batch comes from the FIFO lane.

- With no backlog, every pending transaction goes in the next batch and the lanes make no
  difference.
- During a burst, a high bid that arrives late still goes out in the next batch.
- The FIFO lane keeps the oldest transactions moving at the configured share of throughput, so low
  bids are delayed but never starved.
- Only a sender's earliest unsent transaction is eligible in either lane, so a sender's
  transactions are always forwarded in nonce order.

A transaction's position is fixed once it enters the queue. The queue defaults to two batches
(`--tx-forwarding-queue-capacity`), so the order is decided about one round trip before the send.
Under a deep backlog the reader keeps filling the queue from its current lanes for up to 10ms, or
as long as the last full read took if that was longer, rather than refreshing them for every free
slot. A new transaction can wait that long before it is considered.

The reader reads the whole pool about every 100ms, and no more often while the pool's
announcement listener is open. In between, it looks up each newly pending transaction the pool
announces and adds it to the current lanes, so forwarding a new transaction does not cost a pass
over every pending one. The periodic full read sends transactions due for a resend, anything whose
announcement was dropped, and announced transactions that could not be placed in nonce order (a
successor whose predecessor is pooled but unsent, or a replacement behind later nonces). 100ms is
the normal repair cadence, not a delivery ceiling: a full read can come a few milliseconds late,
and it still waits for queue capacity.

A slow builder backpressures only its own reader. Transactions are marked as recently sent only
after that builder's queue accepts them, so another destination cannot suppress their delivery.
Each forwarder sends an isolated request immediately, but drains any other requests already waiting
for that destination into the same RPC batch up to the configured batch size. A batch of inserts
goes out as one `base_insertValidatedTransactions` call, which the builder admits as one pool batch
and answers with a result per transaction, so every destination builder must serve that method
(base v1.5.1 or later). Batches over the method's limit, or that mix in other requests, go out as a
JSON-RPC batch of single calls. `--tx-forwarding-batched-insert` is deprecated and ignored.

## Request compression

Forwarders compress request bodies with zstd whenever the builder accepts them. A builder
accepts them when started with `--http.decompression zstd`, reth's request decompression.

HTTP cannot tell a client in advance whether a server decodes compressed requests, so each
forwarder sends `Content-Encoding: zstd` until its builder rejects a request. A builder without
decompression answers 400, because the compressed bytes are not JSON, and one that decodes only
other encodings answers 415. The forwarder then resends that request uncompressed and sends that
builder plain requests for a minute before trying zstd again, so enabling decompression on a
builder takes effect without restarting the mempool node. Against a builder that never decodes
zstd, this costs one extra round trip a minute.

A compressed request with no answer within half the request timeout falls back the same way.
Reth decompresses only a few request bodies at a time across the whole node, and compressed
requests queue for a turn with no deadline, while plain requests skip that queue. So a builder
with saturated or stalled decompression gets the batch plain within the remaining timeout,
rather than every retry timing out compressed in the same queue.

The level (1) and context reuse come from the `zstd_latency` bench on Base mainnet transactions:

- Batches shrink by about 80% and single-transaction requests by about 65%. Level 3 compresses no
  better and costs about twice the CPU.
- Building a zstd context costs several times more than compressing a single-transaction request,
  so each thread keeps one context and reuses it for every request it sends.
- With a reused context, compression and decompression add about 6 µs to a single-transaction
  request and 0.1 to 0.2 ms to a 50 to 100 transaction batch, most of which a 5 Gbit/s link wins
  back by sending fewer bytes.

```sh
cargo bench -p base-tx-forwarding --bench zstd_latency
```

## Forwarding without the pool

`TxForwardingService::spawn_requests` starts the same transport — batching, rate limiting, retries,
metrics and shutdown — driven by queues the caller owns rather than by draining a `TransactionPool`.
Use it when requests arrive by push, or when a producer needs its own overflow policy.

A request is anything implementing `ForwardRequest`, which supplies a per-call method name and
params. Because the method is chosen per request, one destination queue may carry several kinds of
call, and a batch preserves submission order between them:

```rust,ignore
enum Message {
    Insert(Box<ValidatedTransaction<MyExtensions>>),
    Remove(TxHash),
}

impl ForwardRequest for Message {
    fn method(&self) -> &'static str {
        match self {
            Self::Insert(_) => "base_insertValidatedTransaction",
            Self::Remove(_) => "my_removeTransaction",
        }
    }
    // ...
}

let (sender, receiver) = tokio::sync::mpsc::channel(1024);
let handle = TxForwardingService::new(config).spawn_requests(vec![(url, receiver)], &executor)?;
```

Unlike `spawn`, an endpoint that cannot be turned into a client is a `ForwardingSetupError` rather
than a logged skip, so a caller never silently forwards to fewer destinations than it asked for.

## CLI Flags

| Flag | Type | Default | Description |
|------|------|---------|-------------|
| `--enable-tx-forwarding` | bool | false | Enable the forwarding pipeline |
| `--builder-rpc-urls` | Vec<Url> | Required | Builder RPC endpoints (one forwarder per URL) |
| `--tx-forwarding-resend-after-ms` | u64 | 4000 | Resend-after window in ms (default: 2 blocks) |
| `--tx-forwarding-batch-size` | usize | 100 | Forwarder batch size |
| `--tx-forwarding-max-rps` | u32 | 200 | Average RPC requests per second per forwarder; bursts allow up to twice as many in one second |
| `--tx-forwarding-fifo-percent` | u8 | 20 | Percentage of picks taken oldest-first; the rest by highest tip (100 = pure FIFO) |
| `--tx-forwarding-queue-capacity` | usize | 2x batch size | Per-builder queue capacity |

## Usage

Enable transaction forwarding on the Base node CLI:

```bash
cargo run -p base-reth-node --release -- \
  --enable-tx-forwarding \
  --builder-rpc-urls http://builder1:8545,http://builder2:8545 \
```
