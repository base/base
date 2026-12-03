<p align="center">
  <img src="assets/tiger.svg" alt="tiger logo" width="160">
</p>

<h1 align="center">tiger</h1>

<p align="center">
  <b>A small, fast, relentlessly fuzzed Base node, written in Rust.</b><br>
  Execution and consensus in one binary. No reth. No revm. It reads and writes base-reth's datadir byte for byte.
</p>

<p align="center">
  <img alt="43k lines of Rust" src="https://img.shields.io/badge/code-43k%20lines%20(EL%2031k%20%C2%B7%20CL%2012k)-0052FF">
  <img alt="281 crates" src="https://img.shields.io/badge/dependencies-281%20crates-0052FF">
  <img alt="0 reth crates" src="https://img.shields.io/badge/reth%20crates-0-0A0B0D">
  <img alt="60M+ fuzzed RPC requests" src="https://img.shields.io/badge/fuzzed-60M%2B%20RPC%20requests-2ea44f">
  <img alt="0 open divergences" src="https://img.shields.io/badge/open%20divergences-0-2ea44f">
</p>

<p align="center">
  <img src="assets/tiger-mainnet.gif" alt="tiger following the Base mainnet tip behind base-consensus" width="820">
  <br>
  <sub>tiger following the Base mainnet tip behind <code>base-consensus</code> (eagle, 2026-11-28; replayed from the node's own log at its real timing): 5 blocks/s, one every 200 ms, median <code>newPayload</code> 11.4 ms over 451 blocks.</sub>
</p>

---

Tiger is a complete Base node. Its execution layer (EL) validates and imports Base blocks, keeps
state in base-reth's on-disk format and serves the JSON-RPC methods Base nodes use. Its embedded
consensus layer (CL, `tiger node --cl`) follows unsafe blocks over the Base libp2p gossip network,
derives the safe chain from L1 and drives the EL in-process, with no Engine API hop. The EL also
runs on its own behind `base-consensus`, exactly where base-reth goes.

Its contract is simple: **for everything Base uses, behave exactly like base-reth and
base-consensus.** [SCOPE.md](SCOPE.md) lists what is in, what is out, and the few accepted
differences; [cl/README.md](cl/README.md) covers the consensus layer.

## Why tiger

A Base node today is base-reth plus base-consensus: about 330,000 lines of first-party Rust (base
and reth crates) and about 930 crates. Tiger asks how small a Base node can be when it carries
only what Base actually runs, and then proves that the small version gives the same answers and
is at least as fast.

### 1. Less code

|  | tiger | base (base-reth + base-consensus) |
| --- | --- | --- |
| Rust, own code | **43.4k lines** | 329.3k lines (reth 196.7k + base 132.6k) |
| … execution layer | **28.0k** (+3.1k tp2p) | base-reth: 286.0k |
| … consensus layer | **12.3k** (libp2p subset 5.3k) | base-consensus: 172.7k |
| base/base crates it reuses | 23.4k lines (8.8k of them the derivation spec) | (included above) |
| Crates in the build | **281** | 931 |
| reth or revm crates | **0** | 98 reth crates |

<sub>Lines: non-blank, non-comment Rust in `src/`, without tests, test helpers, examples, bench
tools and generated bindings, counted the same way for both, over each binary's default-feature
build closure (`cargo tree -e normal`; tiger at 1ededa716). The EL and CL columns overlap on the
base side, because base-reth and base-consensus share crates. Fuzz adapters and edge coverage
(1.6k lines) build only with their features and are not counted. Crates: `cargo tree -e
normal,build`.</sub>

How it stays small:

- **Only what Base runs.** No mempool, no snap sync, no blob transactions, no generic chain or
  network abstractions. One execution path, one storage layout, one consensus driver.
- **Reuse the specification.** Execution runs on [evm2](https://github.com/alloy-rs/evm2); Base
  types, fees, fork rules and transitions come from the shared `base-common-*` crates, and the
  derivation rules (frames, channels, batches, pipeline stages) from `base-protocol` and
  `base-consensus-derive`, unchanged.
- **Copy, then simplify.** Where tiger must match bytes (MDBX, static files, codecs, libp2p wire
  formats, jsonrpsee envelopes), it copies the format and rewrites the code around it. Every
  copied file is listed in [Code copied from other projects](#code-copied-from-other-projects).
- **No async runtime.** The CL polls the derivation pipeline to completion on its own threads,
  and the libp2p stack (noise, yamux, gossipsub v1.2, discv5) is a sans-IO subset of what Base
  uses, 5.3k lines in place of rust-libp2p and tokio.
- **Cut ruthlessly, measure every cut.** The native precompiles went from 15.6k to 5.1k lines and
  the trie from 5.2k to 3.3k, each step checked against base-reth by the fuzzer and benchmarked on
  mainnet blocks.

### 2. Proven by differential fuzzing

A small client is only useful if it is right. The differential fuzz harnesses (`etc/tools/diff-*`)
run base-reth and base-consensus as the reference with tiger next to them, feed both the same
inputs, and flag any difference in state roots, receipts, return data, logs, headers, derived
blocks, safe heads or RPC answers. Campaigns weight the current forks: about 88% of cases run on
Denim and Everest.

**Execution layer**

| Campaign | What it does | Volume so far |
| --- | --- | --- |
| Single-transaction fuzz | Coverage-guided transactions on every fork | 10.5M+ cases |
| Everest fuzz | The same, focused on the Everest upgrade | 8.7M+ cases |
| Chain fuzz | Whole blocks and chains, forks and reorgs | 10.2M+ blocks |
| Native precompiles | Every method of every version, succeeding and reverting | 930k+ cases, 930k+ blocks |
| Mainnet fuzz | Mutated real Base mainnet transactions | 4.0M+ cases |
| State | Reorgs, restarts, `kill -9`, torn writes, full disks | 79k+ inputs, 620k+ blocks |
| Sync | Full sync, stateless start, base-reth ↔ tiger datadir handoff | ~2,300 runs |
| RPC | Three live nodes answering the same requests | 60M+ requests |
| Mainnet replay | Real blocks from every era, Regolith to Denim | 8,252 blocks, identical results |

**Consensus layer**

| Campaign | What it does | Volume so far |
| --- | --- | --- |
| Derivation | Simulated L1 with lost, reordered, late and garbage frames, bad batches, every system config update, L1 reorgs and restarts; every derived attribute and head compared | 660 cases, 200k+ safe blocks, 1,020 resets |
| Derivation, mainnet | Random recent 300-block windows of real Base mainnet, derived from real L1 and blobs | every block identical, 0 resets |
| Node RPC | Every `optimism_*`, `opp2p_*` and `admin_*` method on live devnet nodes, compared to the byte | 14k+ cases |
| Gossip | Block validation verdicts and message ids against base-consensus; ENR admission; peer scoring against rust-libp2p | 50k cases, 10k ENRs, 715k score events |
| Crash | `kill -9` mid-derivation and disk faults; safe-head database and EL heads checked after every reopen | running, 0 divergences |

On top of that, a Jepsen-style chaos harness (`etc/tools/tiger-chaos`) kills and corrupts tiger
mid-write, including inside MDBX's parallel commit, while concurrent readers check that every read
is consistent with a forkchoice that could have been current. After every run base-reth opens
tiger's datadir and must agree. Over 39M checked reads and 1,000+ crash reopens, each landing
exactly on the last committed block.

Every divergence the harnesses found in tiger was fixed at its root, usually with a regression
test, and none are open. The only accepted differences are listed in [SCOPE.md](SCOPE.md); each
needs an RPC state override, differs only in an error message's wording, or needs a genesis Base
mainnet doesn't have.

On Base mainnet, `tiger node --cl` matched base-consensus's safe and finalized hashes in every
sample (30/30 and 35/35), and its `optimism_outputAtBlock` matched an output root recomputed from
base-reth.

### 3. Fast

Following the Base mainnet tip on the same host as base-reth (eagle), `newPayload` latency as the
consensus node sees it:

| | p50 | p90 | p99 |
| --- | --- | --- | --- |
| **tiger** | **11.7 ms** | **26 ms** | **72 ms** |
| base-reth | 12.8 ms | 26 ms | 77 ms |

<sub>10-minute windows, 2026-11-26. Changes since then have only reduced tiger's work per
block.</sub>

Replaying the same 6,200 mainnet blocks on eagle, tiger and base-reth interleaved in one session
per round (means over the rounds since tiger's batch prefetch landed; ranges for latency):

| | Write to disk, per block | `newPayload` p50 / p99 | `forkchoiceUpdated` p99 |
| --- | --- | --- | --- |
| **tiger** | **38.4 ms** (about 2.3×) | **9.6–10.6 / 83–134 ms** | **3.0–3.2 ms** |
| base-reth, no pruning | 86.9 ms | 17.2–18.7 / 257–311 ms | 5.4–7.1 ms |
| base-reth, production pruning | 89.5 ms + 11.6 ms pruning | 17.4–17.6 / 275–324 ms | 5.7–6.5 ms |

<sub>The ratio is the median over 2 same-session rounds, 2.1–2.5× (42.0 vs 86.5 and 34.7 vs 87.2
ms per block). "No pruning" keeps only the senders pruning the snapshot already has (tiger writes
no senders there either). Production pruning (`--full` with the 14M-block history distances) was
measured in an earlier session, where base-reth without pruning wrote 96.0 ms per block; its
pruner runs apart from the block writes, 71 s per 6,200 blocks. Both clients depend on the page
cache: tiger wrote 34–48 ms per block warm and up to 72 ms cold (60 ms warm without its batch
prefetch), base-reth 85–98.</sub>

The consensus layer:

| | tiger | base-consensus |
| --- | --- | --- |
| Derivation, 2,000 mainnet blocks | **76 µs/block** (24×) | 1,794 µs/block |
| Same setup, like for like (no read-ahead, L2 over HTTP) | 1,827 µs/block | 1,794 µs/block |
| Reset to first attributes | **4.6 s** | 9.7 s |
| L1 header to validated blobs, per batcher block | **~800 ms** | ~1,420 ms |
| Gossip block to import, same devnet mesh | **0.6 ms earlier** (median) | — |

Where the speed comes from:

- **A parallel state root** over threads started once, with large storage tries on jobs of their
  own, that skips trie reads the stored branches already answer.
- **Prewarming and run-ahead.** Transactions execute speculatively ahead of the serial block, and
  a run-ahead reads a slow transaction's cold storage slots concurrently, one dependency level per
  pass.
- **Persistence off the import path**, batched like base-reth's engine tree, with MDBX's commit
  pages written from several threads, so disk writes never hold up the next block.
- **An in-process CL.** Engine calls are function calls, L1 blocks, receipts and blobs are read
  ahead in batches, and KZG checks run in parallel.
- **Measured, not guessed.** `tiger bench` replays real mainnet blocks through the validation path
  and reports per-phase percentiles; every hot-path change lands with an instruction-count A/B.

## Quick start

Tiger is its own Cargo workspace, so its lockfile and dependency tree stay small:

```sh
cd tiger
cargo build --release
cargo test
```

Run a complete Base node in one process (CL flags use base-consensus's names):

```sh
./target/release/tiger node --chain base --datadir /data/base --http \
  --cl --l1 <l1-rpc> --l1.beacon <l1-beacon>
```

Or run the EL behind `base-consensus`, exactly where base-reth would go:

```sh
# Execution layer: a base-reth datadir or snapshot works as is.
./target/release/tiger node --chain base --datadir /data/base \
  --http --authrpc.jwtsecret jwt.hex

# Consensus layer, pointed at tiger's Engine API.
base-consensus node --chain 8453 \
  --l1 <l1-rpc> --l1.beacon <l1-beacon> \
  --l2 http://127.0.0.1:8551 --l2.jwt-secret jwt.hex
```

Other ways to start:

- **From nothing (stateless):** `--stateless.upstream <rpc> --stateless.start finalized` starts at
  a recent block with no state and fills it in from an upstream's proofs and witnesses, or from
  tiger peers over tp2p.
- **From base-reth, and back:** tiger opens a base-reth datadir, and base-reth opens tiger's.
- **EL sync from peers** over devp2p (discv5, RLPx, eth/69), as base-reth does.

Running `tiger` with no arguments prints every flag. They use base-reth's and base-consensus's
names, such as `--engine.persistence-threshold` and `--p2p.no-discovery`.

Building: RocksDB's C++ is most of a clean build (about 700 CPU-seconds); incremental builds take
about 2 s. For repeated clean builds set `RUSTC_WRAPPER=sccache`, which also caches the C and C++,
and a clean dev build drops from about 80 s to 17 s on 16 cores. The fuzz harnesses drive tiger
through `tiger diff-adapter` and `tiger cl-diff-adapter`, built with
`cargo build --release -p base-tiger --features diff-adapter,cl-diff-adapter`.

## What tiger does

- **Every Base fork from genesis through Everest:** deposits, L1 data and operator fees, Base
  transactions, the native precompiles, and each upgrade's transitions.
- **Engine API validation and import:** `newPayload`, `forkchoiceUpdated`, payload building from
  the consensus node's attributes, side blocks and reorgs.
- **An embedded consensus layer:** base-consensus's engine driver, derivation from L1 calldata and
  blobs, finality, unsafe block gossip over libp2p, the safe-head database, the node RPC
  (`optimism_*`, `opp2p_*`, `admin_*`), and the L1 upgrade schedule at startup.
- **base-reth's datadir format:** MDBX, static files and RocksDB, byte-identical, with crash
  recovery in the same order base-reth uses.
- **JSON-RPC:** the `eth_*` methods Base nodes serve, including proofs, state overrides and
  sequencer forwarding, `debug_getRaw*`, tracing (`debug_traceBlock*`,
  `debug_traceTransaction`, `debug_traceCall` and `debug_traceCallMany` with every built-in
  tracer, `trace_block`, `trace_transaction`, `trace_get`, `trace_filter`, `trace_call`,
  `trace_callMany`, `trace_rawTransaction` and `trace_replay*`), matching base-reth's responses, and `debug_executionWitness` for recent
  blocks.
- **Proofs history** (`--proofs-history`): `eth_getProof` and `debug_executionWitness` for past
  blocks over a retention window, in base-reth's proofs-history format, so a node starts from
  Base's "Archive + Proofs" snapshot as it is. `--proofs-history.block-cache <MiB>` (tiger
  only, default base-reth's 1024) sizes its RocksDB block cache, which bounds historical
  witness speed on a large store; 4096 is recommended for nodes that serve historical witnesses
  (see [proofs/README.md](proofs/README.md)).
- **Fault injection:** `TIGER_FAULT` crashes, tears writes, fails fsyncs or fills the disk at
  chosen writes, so the harnesses can test recovery.
- **Experimental `tp2p`:** a compact p2p protocol that can replace both the EL and CL p2p
  networks, bridged to libp2p for the CL, with witness serving so stateless nodes sync from peers
  instead of an RPC. On a loaded devnet hour, a stateless node fed only by tp2p stayed within 3
  blocks of the sequencer.

## How tiger is built

Tiger follows [TigerStyle](https://github.com/tigerbeetle/tigerbeetle/blob/main/docs/TIGER_STYLE.md):

- **Simple, explicit code** over abstraction: concrete types, few traits, no generic chain layer.
- **Assertions** on every invariant that matters, so bugs crash loudly instead of corrupting state.
- **Bounded everything:** caches, queues, message sizes, retries, and the unwind journal all have
  fixed limits.
- **Few dependencies,** each one justified in [Dependencies](#dependencies).

```
        L1 RPC + beacon            Base gossip (libp2p ⇄ tp2p)
               │                              │
               ▼                              ▼
 ┌───────────────────────────────────────────────────────────┐
 │ cl      derivation · engine driver · safe-head DB · RPC   │
 │            │ in-process Engine calls                      │
 │            ▼                    (or base-consensus, JWT)  │
 │ node    Engine API · JSON-RPC · chain · persistence       │
 │   ├─ evm     Base execution on evm2, native precompiles   │
 │   ├─ trie    state roots, proofs, state database          │
 │   ├─ store   MDBX · static files · RocksDB, reth's format │
 │   └─ net     discv5 · RLPx · eth/69 sync                  │
 └───────────────────────────────────────────────────────────┘
                       │
                       ▼
            base-reth-compatible datadir
```

# Reference

The rest of this page is for people working on tiger.

## Benchmarks

`tiger bench` replays real blocks through a full node's validation path (prewarm, the cross-block
execution cache, the in-memory layer, `set_canonical`) on a datadir without persisting, checks
each state root, and prints per-phase percentiles (execution, state root, canonical update) with
blocks/s and Mgas/s. The datadir must be a full base mainnet datadir at the block before the
first replayed one; it is opened but not written, so one datadir (a ZFS clone of a snapshot, for
example) replays the same blocks again.

```sh
# The replay set: the 2,000 blocks after the datadir's tip, from any base mainnet RPC that serves
# debug_getRawBlock (base-reth does). On eagle: tip 61,858,621 (snapshot tiger-20261124).
tiger bench fetch --rpc http://127.0.0.1:8545 --from 61858622 --count 2000 --out blocks.bin
tiger bench replay --chain base --datadir <datadir> --blocks blocks.bin [--skip N] [--count N] [--no-prewarm] [--no-cache]
```

A run's numbers depend on the page cache: the first replay of a block range reads the datadir
from disk, later ones from memory. Compare builds on the same range back to back, and say which
kind of run a number comes from. `TIGER_VALIDATION_LOG=1` prints the same execution and state
root split for every block a running node validates.

`--skip N` replays N blocks before the timed ones, so two runs can measure different block
ranges. With `TIGER_BENCH_PERF_CTL=<fifo>` the replay enables and disables
`perf stat -D -1 --control fifo:<fifo>` around the timed blocks, so the counters (user cycles and
instructions, which load on a shared host disturbs far less than wall time) cover only them.

## Optimized builds

`cargo build --release` is the plain, reproducible build. Two opt-in builds do less work per
block:

- `cargo build --profile maxperf`: fat LTO and one codegen unit. Reproducible like `release`;
  the final link takes a few minutes longer.
- `./pgo.sh --datadir <datadir> --blocks blocks.bin`: profile-guided `maxperf`, trained on
  `tiger bench replay` of the first 500 blocks after the datadir's tip (`--count`, `--profile
  release`). Needs `rustup component add llvm-tools`; writes
  `target/pgo-use/<host>/maxperf/tiger`. The profile data stays under `target/`. A PGO build is
  reproducible only from the same profile, so keep the `.profdata` file next to a binary you
  deploy.

Measured on eagle (Ryzen AI Max+ 395) at 5b7a0af3c, warm, on blocks 501–1000 after the snapshot
tip while PGO trained on blocks 1–500: 11 rounds, the builds in rotated order, counters only over
the timed blocks, each build's ratio to `release` in the same round (median):

| Build | User instructions | User cycles | Validate p50 | Exec p50 |
| --- | --- | --- | --- | --- |
| `release` again (control) | 1.000 | 0.99 | 1.00 | 0.99 |
| PGO (`release`) | 0.929 | 0.94 | 0.90 | 0.89 |
| `maxperf` | 0.964 | 0.92 | 0.84 | 0.86 |
| PGO (`maxperf`) | 0.914 | 0.93 | 0.79 | 0.84 |
| `-Ctarget-cpu=native` | 0.932 | 0.96 | 0.96 | 0.96 |

User instructions vary by about ±0.5% between runs of one binary, and every optimized build ran
fewer in all 11 of 11 rounds: PGO (`maxperf`) 0.914, about 8.6% less work per block. Cycles and
wall times also came out lower in most rounds (PGO `maxperf` in 8 of 11), but eagle was shared
with other work and those differences were not significant there. Following the mainnet tip
(10-minute windows after a 20-minute warm-up, same commit, trained on older blocks), PGO
`maxperf` showed no newPayload p50 gain over `release` (29.0 vs 28.2 ms, exec 10.8 vs 10.2 ms,
within the host's noise): there, latency is mostly cold reads, not CPU. So PGO is optional and
its wall-clock gain unproven.
CPU-specific builds cut instructions but not cycles. At 14b4f55b9 (9 rounds, same method),
against `release`: `-Ctarget-cpu=native` ran 0.939 of the user instructions in 9 of 9 rounds
but 0.95 of the cycles (control 0.955); `-Ctarget-cpu=x86-64-v3 -Ctarget-feature=+pclmulqdq`
(RocksDB's build needs the second flag) 0.946 and 0.97; `CFLAGS=-march=native` for the C
dependencies alone (secp256k1, libmdbx, RocksDB; `-Ctarget-cpu` does not reach them) 0.988 and
0.98. Such a binary also runs only on CPUs like the build host's, so none is recommended. On
Zen 5, `sha3-asm` keeps keccak on its scalar code even with AVX-512 enabled. `GLIBC_TUNABLES=glibc.malloc.hugetlb=1` (transparent huge pages
for malloc) made exec p90 slower in every round.

## Layout

| Directory | Crate | What it holds |
| --- | --- | --- |
| `evm/` | `base-tiger-evm` | Base block execution on evm2: fork schedule, transactions, fees, precompiles, system calls, upgrade transitions. |
| `store/` | `base-tiger-store` | Storage in base-reth's datadir format: MDBX (vendored libmdbx), static files, RocksDB indices; `TIGER_FAULT` crash injection. |
| `trie/` | `base-tiger-trie` | Merkle Patricia trie, state roots, proofs, and the state database over the store. |
| `precompiles/` | `base-tiger-precompiles` | Base native precompiles (activation and policy registries, B-20 tokens and factory, transaction context, nonce manager), ported from `base-common-precompiles`, with their storage module: the `PrecompileStorageProvider` boundary, the fixed gas schedule, and the slot and string/array helpers the hand-written storage layouts use. |
| `net/` | `base-tiger-net` | Peer-to-peer networking and EL sync: discv5, RLPx, eth/69 (client and server), peers, header and body downloader. |
| `p2p/` | `base-tiger-p2p` | Experimental tp2p protocol (feature `tp2p`, off by default): Noise XK transport, peer exchange, EL block and witness sync, and the CL gossip transport `base-consensus` can use. |
| `cl/` | `base-tiger-cl` | The embedded consensus layer (`tiger node --cl`): base-consensus's engine driver, derivation actor and L1 watcher over the in-process EL, the L1 and beacon clients, the safe-head database, unsafe block gossip over libp2p (an in-tree subset: discv5 from `base-tiger-net` with the `opstack` ENR, noise, yamux, gossipsub v1.2 with base-consensus's scoring) and tp2p with its bridge, the node RPC, and (feature `diff-adapter`) the CL fuzz adapter. |
| `proofs/` | `base-tiger-proofs` | The proofs history: trie nodes and hashed state over a retention window in base-reth's proofs-history RocksDB format, versioned cursors and proofs over it. |
| `node/` | `base-tiger` | The `tiger` binary: node, Engine API, JSON-RPC, and (feature `diff-adapter`) the differential fuzz adapter. |

## Dependencies

Every direct dependency and why it is here. Anything not listed is pulled in by these.

| Dependency | Reason |
| --- | --- |
| `evm2` | The EVM interpreter, gas schedule, and standard precompiles. |
| `evm2-inspectors` | The access list inspector for `eth_createAccessList`, and the geth and parity tracers (`DebugInspector`, `TracingInspector`: revm-inspectors' ports) for `debug_trace*` and `trace_*`, with tiger correcting where the port differs from revm-inspectors 0.44.3 (base-reth's): empty accounts in prestates, `limit`, `onlyTopCall`, halt names, and parity's `vmTrace` and `stateDiff`, which tiger builds itself. |
| `alloy-primitives` | Addresses, hashes, U256, keccak. `map-foldhash`: alloy maps (B256Map, AddressMap) hash with foldhash instead of std SipHash, about 0.2% of import. |
| `alloy-rlp` | RLP encoding of headers, transactions, receipts and trie nodes. |
| `alloy-consensus`, `alloy-eips` | Ethereum header, transaction, receipt and EIP types that Base types build on. |
| `base-common-consensus` | Base transaction and receipt envelopes, deposits, L1 info decoding, predeploy addresses. |
| `base-common-genesis` | Base upgrade list and feature gates, rollup and system config types (without its `hardforks` and `runtime-registry` features, which bring alloy-hardforks and spin). |
| `base-common-l1-fees` | L1 data fee and operator fee math. |
| `base-common-flz` | FastLZ size estimate for Fjord L1 fees and the Jovian DA footprint. |
| `base-common-evm2` | The fork activations, the Canyon, Denim (`BaseTime`) and Everest block-boundary state transitions, and the block executor's error types, shared with the base workspace's evm2 execution crate (its dev-only revm parity harnesses are not in tiger's tree). |
| `base-common-base-tx` | Intrinsic gas schedule shared with the Base transaction type, and the nonce manager's storage slots for `eth_getTransactionCount` with a nonce key. |
| `alloy-trie` | Trie node types, nibbles and ordered trie roots (transactions, receipts, proofs). |
| `alloy-genesis` | Parsing geth-style genesis files, the format base-reth takes as `--chain`. |
| `alloy-rpc-types-engine`, `base-common-rpc-types-engine` | Engine API payload, attribute, forkchoice and envelope wire types, and base-reth's payload id. |
| `alloy-rpc-types-eth`, `base-common-rpc-types` | JSON-RPC block, transaction and receipt shapes, so responses serialize as base-reth's do. |
| `alloy-rpc-types-trace` | The tracing options and trace result types, so traces parse and serialize as base-reth's do (already in the tree through `evm2-inspectors`). |
| `serde`, `serde_json` | JSON-RPC and the diff adapter protocol. |
| `secp256k1` | Node keys, ECDH and signatures for RLPx, discv5 and ENRs, and (cl) the libp2p identity key: peer ids, noise handshake signatures (libsecp256k1, already in evm2's tree). |
| `aes`, `ctr` | AES-256-CTR for RLPx ECIES and frame encryption, and AES-128-CTR for discv5 packet headers (`ring` has no CTR mode). |
| `ring` | SHA-256 and HMAC for the RLPx ECIES KDF and MAC, discv5's HKDF, and HS256 Engine API JWTs; AES-128-GCM for discv5 messages (already in the tree as rustls's provider). In the CL's libp2p transport: SHA-256 for noise and peer ids, ChaCha20-Poly1305 for noise, Ed25519 verification of peers' identity keys. Its X25519 is not used: ring's agreement keys are single-use and noise XX uses each ephemeral key twice, so `cl/src/libp2p/x25519.rs` is a hand-written RFC 7748 ladder. |
| `getrandom` | Random node keys, nonces and ephemeral keys from the OS (also the CL's noise keys). |
| `rustls` | TLS for an `https://` stateless upstream (operators' proof endpoints are https) and, in the consensus layer, for `https://` L1 RPC and beacon endpoints; `ring` provider, no aws-lc, with the post-quantum hybrid `X25519MLKEM768` added and preferred (`cl/src/http.rs`). |
| `libcrux-ml-kem` | ML-KEM (FIPS 203), formally verified: ML-KEM-1024 in tp2p's handshake and ML-KEM-768 in TLS's `X25519MLKEM768`. `ring` exposes no ML-KEM. |
| `webpki-roots` | The Mozilla root certificates rustls verifies the upstream's certificate against. |
| `base-protocol`, `base-consensus-derive`, `base-consensus-upgrades` (cl) | The derivation specification, reused unchanged as the EL reuses `base-common-*`: frames, channels, singular and span batches and their validity rules, the pipeline stages (Holocene and later), the attributes builder and the upgrade transactions. No reth or revm in their trees; they bring `brotli` and `miniz_oxide` (channel decompression, which tiger would otherwise have to write) and `unsigned-varint`. |
| `c-kzg` (cl) | KZG commitments of L1 blobs, checked against their versioned hashes as base-consensus's beacon client does, with the Ethereum trusted setup it embeds (brings `blst`). About 50 ms per blob, computed on the prefetch threads during sync. |
| `async-trait` (cl) | The derivation pipeline's provider traits are `async_trait`s; tiger implements them with synchronous bodies and polls the pipeline to completion without a runtime. |
| `cc` (build) | Compiles the vendored libmdbx C sources. |
| `rocksdb` | base-reth storage v2 keeps five tables (history indices, transaction hash numbers, block access lists) in RocksDB; tiger must read and write the same files. base-reth's proofs history (`--proofs-history.db=rocksdb`) is RocksDB too. Features `lz4`, `zstd` (reth's column family compression), `bindgen-runtime`. |
| `zstd` | base-reth's compact transaction and receipt encodings in static files are zstd-compressed with reth's dictionaries. |
| `base-common-consensus` (store) | The Base transaction and receipt types the static-file codecs encode. |
| `alloy-sol-types` | Solidity ABI encoding and decoding of the native precompile interfaces (`sol!`), and the node's decoding of revert reasons into RPC error messages as reth does. |
| `snap` (cl) | Snappy for unsafe block gossip: the gossipsub message id hashes the decompressed payload as base-consensus does (already in the tree through `base-common-rpc-types-engine`, whose envelope codecs the CL reuses to decode and encode gossip). |
| `k256` (dev) | Signing EIP-2612 permits in the B-20 permit tests (already in the tree through `alloy-primitives/k256`). |

## Code copied from other projects

| Tiger path | Source | Upstream revision | Notes |
| --- | --- | --- | --- |
| `store/libmdbx/` | reth `crates/storage/libmdbx-rs/mdbx-sys/libmdbx/` (libmdbx 0.13.12, Apache-2.0) | base/reth `2b20e42de9c42b51ea0fb56599fda3c2f22640ef` | `mdbx.c`, `mdbx.h`, licenses. Patched: fault hooks around `pwrite`/`fsync`, a longer unsorted dirty-page tail in `dpl_search`, and commit page writes from several threads (`TIGER_MDBX_WRITERS`, default 4) (search `tiger`). |
| `store/src/mdbx_sys.rs` | generated by reth's `reth-mdbx-sys` build script (bindgen 0.72.1) | same | Pre-generated so the build needs no libclang. |
| `store/src/mdbx.rs` | simplified from reth `crates/storage/libmdbx-rs/src/` (Apache-2.0) | same | Environment flags as reth's `DatabaseEnv::open`, without `MDBX_WRITEMAP`. |
| `store/src/static_files.rs` | hand-written after reth `crates/storage/nippy-jar/src/` and `crates/static-file/types/src/` (MIT/Apache-2.0) | same | Same file formats (`.conf` bincode, `.off`, `.csoff`), commit order and heal rules; LZ4 writes literal-only blocks. |
| `store/src/rocks.rs` | options from reth `crates/storage/provider/src/providers/rocksdb/provider.rs`; roaring treemap format of the `roaring` crate 0.11 as reth's `IntegerList` uses it | same | Hand-written roaring serializer (array and bitmap containers) and history sharding as reth's. |
| `store/src/block_codec.rs` | hand-written after reth-codecs 0.8.2 (`alloy/transaction/*`, `alloy/{signature,access_list,authorization_list,log}.rs`, the `Compact`/`CompactZstd` derives) and base/base `crates/common/consensus/src/reth_compat.rs` (MIT/Apache-2.0) | reth-codecs 0.8.2 at base/reth `2b20e42` | Byte-identical against a base-reth datadir (Base native transactions: round-trip tested only). |
| `store/zstd/*_dictionary.bin` | `reth-zstd-compressors` 0.8.2 (MIT OR Apache-2.0) | same | Unchanged. |
| `cl/src/libp2p/router.rs`, `cl/src/libp2p/score.rs` | hand-written after rust-libp2p `protocols/gossipsub/src/{behaviour,peer_score,mcache,gossip_promises}.rs` (MIT) | libp2p-gossipsub 0.49.5 | Sans-IO port of the behaviour and peer score base-consensus runs, with base-consensus's parameters; backoffs expire by time instead of heartbeat buckets. |
| `cl/src/libp2p/{protobuf,rpc,noise,yamux,multistream}.rs` | hand-written after quick-protobuf 0.8, libp2p-noise 0.46, yamux 0.13.10 and multistream-select 0.13 (MIT) | as named | Wire formats and their decoders' quirks (varint rules, field order, empty payloads), not code. |
| `store/src/codec.rs` (header) | reth-codecs 0.8.2 `alloy/header.rs` | same | Hand-written, byte-identical against a base-reth datadir. |
| `store/src/datadir.rs` | commit order and heal after reth's static file and RocksDB consistency checks | same | Hand-written. |
| `store/build.rs` | reth `crates/storage/libmdbx-rs/mdbx-sys/build.rs` | same | Without bindgen. |
| `cl/src/rpc/jsonrpc.rs`, `cl/src/rpc/forward.rs` | jsonrpsee 0.26.0 `jsonrpsee-types` `request.rs`, `params.rs`, `response.rs` (MIT) | crates.io 0.26.0 | The request, notification, id, params and response serde types, so what parses and the error text match base-consensus's RPC server. |
| `precompiles/` | base/base `crates/common/precompiles/` (MIT) | base/base `3001b65c30e2ebb4e28bb19242ceade6bc604e4b` | Without revm adapters, metrics, observers and Ethereum precompile caps; dispatch through `NativePrecompiles::run`. |
| `precompiles/src/storage/` | base/base `crates/common/precompile-storage/` (MIT) | same | Own `Checkpoint` and fixed `GasSchedule` instead of revm types; the evm2 provider lives in `evm/src/native_precompiles.rs`. The `#[contract]`/`Storable` macro framework (base/base `crates/common/precompile-macros/`) and its typed handlers are replaced by hand-written layouts with the same slots and access order. |
