# `base-diff-cl`

Differential fuzz and mainnet replay harness for Base consensus-layer (CL) derivation. It runs
the same L1 chain through several consensus clients and compares what they derive: the payload
attributes of every L2 block (every field), the safe, finalized and unsafe heads, the derivation
origin, and the resets. The reference is base-consensus, through
[`base-diff-cl-adapter`](../diff-cl-adapter). The wire format between the harness and an adapter
is in [PROTOCOL.md](./PROTOCOL.md).

Each adapter process gets its own servers on 127.0.0.1: the case's L1 as JSON-RPC and beacon API,
and a mock L2 execution layer that builds blocks from attributes deterministically. Clients use
their own L1, beacon and engine clients against them, so retrieval, providers, the engine driver
and resets are all compared, not only the derivation pipeline.

## Cases

The generator ([`src/generator.rs`](./src/generator.rs)) simulates an L1 chain, a sequencer that
builds L2 blocks on it with base-consensus's attributes builder, and a batcher that posts them
back as calldata and blob frames (zlib or brotli channels, singular or span batches). Per case it
rolls how much goes wrong: lost, duplicated, swapped, late and garbage frames, invalid,
duplicated and missing batches, wrong signers, wrong inboxes, bad derivation versions, failed
receipts, deposits (some malformed), system config updates of every kind (batcher, fee scalars,
gas limit, EIP-1559 parameters, operator fee, minimum base fee, DA footprint), slot gaps, L1
reorgs, unsafe payloads ahead of the safe head and conflicting ones, and restarts.

Two kinds of L1 reorg reach a CL before it is told. In a silent reorg (`l1Silent`), the RPC
serves a side branch that replaces a blob batcher block, and the head report comes some ops
later. In a read switch (`l1SwitchOnRead`), the server switches to a twin of a blob batcher
block (same slot, unrelated blobs) right after the CL's Nth header read of it, so the blob fetch
that follows sees the twin's blobs. Each CL has its own count. The server can hold the answer to
the firing read for `hold_ms` while it serves other requests from the old branch, so read-ahead
that runs alongside the read still sees the block. The run records each CL's requests about the
block and its slot as `l1Trace`. `gen --silent-reorg` and `gen --read-switch` make these likely.

Profiles: `tip` (everything through Everest from genesis, 200ms blocks), `denim-transition`
(Denim and Everest activating mid-case), `holocene` (strict ordering, span batches),
`pre-holocene` (Granite/Fjord).

## Commands

```sh
cargo build --release -p base-diff-cl -p base-diff-cl-adapter
B=target/release
# One case to a file.
$B/base-diff-cl gen --seed 7 --l1-blocks 30 --out case.json
# Run saved cases.
$B/base-diff-cl run --adapter "base=$B/base-diff-cl-adapter" --adapter "tiger=tiger cl-diff-adapter" case.json
# Fuzz for a day with 8 workers.
$B/base-diff-cl fuzz --adapter "base=$B/base-diff-cl-adapter" --adapter "tiger=tiger cl-diff-adapter" \
  --jobs 8 --duration 24h --out diff-cl-out
```

The first `--adapter` is the reference. `fuzz` writes `stats.json` every minute and saves the
first case of every new divergence signature under `findings/` (and adapter failures under
`failures/`) with `case.json`, `result.json` and every op's records. Running the reference
against itself (`--adapter base=.. --adapter base2=..`) checks that the harness is deterministic.
Set `BASE_DIFF_CL_ADAPTER_STDERR=1` to see adapter logs, and for the reference
`BASE_DIFF_CL_STDERR=1 BASE_DIFF_CL_LOG=debug`.
