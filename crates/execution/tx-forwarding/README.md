# base-tx-forwarding

Transaction forwarding service and node extension for Base. Forwards transactions from the mempool to builder RPC endpoints.

## Overview

This crate provides:

- **`TxForwardingService`**: Starts one shared `ForwardingHub` reader and one forwarder per destination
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
Under a deep backlog the hub keeps filling each destination's queue from its current lanes until the
next backstop or repair walk, inserting newly announced transactions into the existing lanes
incrementally.

The shared `ForwardingHub` runs a full `best_transactions()` backstop read about every 2 seconds
while the pool's announcement listener is open. In between, newly pending announcements are looked
up in batches via `get_all` and scheduled resends for standard protocol-nonce transactions (plus
rejection-backed-off retries) are driven from a per-destination min-heap (verified still pending
before re-enqueueing), avoiding steady-state full-pool walks. Keyed 2D-nonce and nonce-free resends
batch onto the 2s backstop pass (so they can wait up to ~2s past `resend_after`). Announcements that
cannot be placed in nonce order (a successor whose predecessor is pooled but unsent, a mid-chain
replacement behind later nonces, or keyed 2D-nonce follow-ups whose predecessor cannot be looked up
by nonce) trigger a repair full read capped at every 100ms (cost-paced by `2 * cost`). So does an
announcement listener found full, because the pool drops announcements that do not fit. The 2s
backstop catches anything else.

A slow builder backpressures only its own bounded queue (`try_reserve`), never blocking other
destinations on the shared hub. Transactions are marked as recently sent only after that builder's
queue accepts them, so another destination cannot suppress their delivery.
Each forwarder sends an isolated request immediately, but drains any other requests already waiting
for that destination into the same RPC batch up to the configured batch size. A batch of inserts
goes out as one `base_insertValidatedTransactions` call, which the builder admits as one pool batch
and answers with a result per transaction, so every destination builder must serve that method
(base v1.5.1 or later). Batches over the method's limit, or that mix in other requests, go out as a
JSON-RPC batch of single calls. `--tx-forwarding-batched-insert` is deprecated and ignored.

## Request compression

With `--tx-forwarding-zstd`, forwarders compress request bodies with zstd and send them with
`Content-Encoding: zstd`. Base nodes from this release on decode them by default: the Base
binaries default reth's `--http.decompression` to `zstd`. A builder on an older release, or one
started with a `--http.decompression` list without `zstd`, rejects every compressed request, so
turn the flag on only once every builder it forwards to is upgraded. The flag is opt-in for this
rollout and will be removed, with compression always on, in a later release.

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
| `--tx-forwarding-zstd` | bool | false | Zstd-compress forwarded requests; every builder must decode zstd |

## Usage

Enable transaction forwarding on the Base node CLI:

```bash
cargo run -p base-reth-node --release -- \
  --enable-tx-forwarding \
  --builder-rpc-urls http://builder1:8545,http://builder2:8545 \
```
