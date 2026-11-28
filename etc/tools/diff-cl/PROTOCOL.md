# CL diff adapter protocol

This is the wire protocol between `base-diff-cl`, the differential fuzz and mainnet replay
harness for consensus-layer (CL) derivation, and the adapters that put one consensus client
behind it. The reference adapter is `base-diff-cl-adapter` (base-consensus). tiger implements it
as `tiger cl-diff-adapter`.

The design is black-box. The harness serves everything outside the CL over real HTTP on
127.0.0.1, and the CL reaches it with its own clients and providers:

- **L1 JSON-RPC:** `eth_chainId`, `eth_blockNumber`, `eth_syncing`, `eth_getBlockByNumber`
  (numbers and `latest`/`safe`/`finalized`/`earliest`, with full transactions or hashes),
  `eth_getBlockByHash`, `eth_getBlockReceipts` (a plain hash, number or tag, or
  `{"blockHash": ..}`), `eth_getTransactionReceipt`, `eth_getTransactionByHash`. Batches of any
  size are accepted. Blocks of reorged-out branches stay readable by hash but not by number.
- **Beacon API** (same port, GET): `/eth/v1/config/spec`, `/eth/v1/beacon/genesis`, and
  `/eth/v1/beacon/blobs/{slot}?versioned_hashes=a,b` (plus `blob_sidecars/{slot}`). A slot with no
  canonical L1 block answers 404.
- **Mock L2 execution layer:** the Engine API without authentication (a JWT header is accepted
  and ignored): `engine_forkchoiceUpdatedV1..V4`, `engine_getPayloadV2..V5`,
  `engine_newPayloadV2..V5`, `engine_exchangeCapabilities`, `engine_getClientVersionV1`, and
  `eth_getBlockByNumber`/`eth_getBlockByHash` (full Base transactions, labels), `eth_chainId`,
  `eth_syncing`, `eth_blockNumber`. It builds blocks from payload attributes deterministically
  (see [`src/el.rs`](./src/el.rs)), refuses (`INVALID`) attributes with undecodable transactions
  or user transactions without a valid signature, and records every build, insert and forkchoice
  update. Each adapter process gets its own EL.

## Transport

One JSON object per line on the adapter's stdin, one JSON object per line back on stdout, in
order. Every response is `{"id": <request id>, "ok": true, "report": {...}}` or
`{"id": .., "ok": false, "error": "..."}`. `ok: false` means the adapter could not perform the
op; the harness reports it separately and never counts it as agreement. Logs go to stderr.

## Ops

Every op except `stop` returns once the CL has **settled**: derivation stepped until a Temporary
error other than `NotEnoughData` (the point where base-consensus's derivation actor yields), every
attribute it produced was applied through the engine driver, and the engine queue is empty.

Adapters that detect settling by silence can also poll `GET <l1Rpc>/__activity`, which returns
`{"started": n, "finished": m}`: the requests the case's L1 and EL servers have started and
finished. Requests in flight (`started != finished`) or a changed `started` mean the CL is still
working. Under load, a CL can wait on a response for tens of milliseconds without logging.

- `{"op": "start", "rollupConfig": {rollup.json}, "l1ChainConfig": {alloy ChainConfig},
  "l1Rpc": "http://127.0.0.1:P", "beacon": "http://127.0.0.1:P", "l2": "http://127.0.0.1:Q",
  "datadir": "/path", "verifierL1Confs": 0}` builds a validator CL and bootstraps it from the
  EL's labels, as the node does on startup. `datadir` is empty at the first `start`; keep the
  safe-head DB and other CL state there. `l1ChainConfig` carries no terminal total difficulty.
- `{"op": "l1Head", "number": N, "hash": "0x..", "parentHash": "0x..", "timestamp": T}` is the L1
  watcher's head update (the server's `latest` and `safe` already point at the block).
- `{"op": "l1Finalized", "number": .., "hash": .., "parentHash": .., "timestamp": ..}` is the L1
  watcher's finalized update.
- `{"op": "unsafe", "envelope": {"parentBeaconBlockRoot": .., "executionPayload": {..}}}` is an
  unsafe payload from gossip that already passed validation (base-consensus:
  `ProcessUnsafeL2BlockRequest`). A fresh validator stays in EL sync until one is inserted, so the
  harness sends block 1 after `start` and the next block after every `restart`.
- `{"op": "restart"}` drops all in-memory CL state and starts again from the `start` config and
  the same `datadir`. The EL keeps its chain.
- `{"op": "stop"}` ends the session; the process should accept a new `start` afterwards.

## Report

```json
{
  "safe": L2BlockInfo, "finalized": L2BlockInfo, "unsafe": L2BlockInfo,
  "origin": BlockInfo | null,
  "resets": [{"safeHead": L2BlockInfo}],
  "drops": [{"target": "batch_queue", "message": "Dropping batch", "reason": "..."}]
}
```

`L2BlockInfo` and `BlockInfo` use base-protocol's serde form. `safe`, `finalized` and `unsafe`
are the engine driver's forkchoice heads after the op, and `origin` is the derivation pipeline's
L1 origin. `resets` lists the `Signal::Reset` values sent to the pipeline during the op. `drops`
is optional: warnings the derivation stages logged about dropped batches, channels and frames.
It is compared only with `--drops`.

## What the harness compares

For every op, with the reference adapter's values on the left: `ok` and `error`, the report's
heads, origin and resets, every block built from attributes (number, parent, every attributes
field, and the resulting hash or rejection), the number of builds, and the EL's head, safe and
finalized labels after the op.
