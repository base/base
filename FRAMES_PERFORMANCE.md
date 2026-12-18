# Post-Quantum Frame Transaction Performance (Zenith Devnet)

This document reports measured mempool admission, batcher proving, L1 data availability (DA), bounded prover concurrency, and cold L1-only derivation results for post-quantum EIP-8141 frame transactions (`leanSPHINCS` detached signatures aggregated with `leanVM` STARK proofs) on the local Zenith devnet (chain `84538453`, Fulu/BPO2 21-blob L1).

Measured data from completed runs, partial batcher logs from a timed-out run, sampled checks, and analytical capacity estimates are reported separately below. All changes preserve compact canonical type `0x06` transactions with zero detached signatures on L1, signatures-only CL P2P gossip (`PQB1`), fail-fast canonical-head EIP-8141 admission (no arbitrary admission waits or retry-hidden failures), and peerless L1-only derivation (`EL=0, CL=0` peers).

---

## 1. Environment & Methodology

- **Host:** Apple M4 Max (`Darwin arm64`, 18 logical cores). Host release `base-batcher` was compiled with `RUSTFLAGS="-C target-cpu=native" CARGO_PROFILE_RELEASE_LTO=false`.
- **Isolated Devnet VM:** Podman Linux VM (`8 CPUs`, `33.5 GiB` RAM), dedicated networks `pqopt-default` (`10.111.0.0/24`) and `pqopt-replay` (`10.112.0.0/24`). The warm validator (`pqopt-client`) and cold replay node (`pqopt-cold-client`) attached only to `pqopt-replay` and asserted `net_peerCount == 0` and `opp2p_peerStats.connected == 0`.
- **Chain & batcher settings:** L1 slot `12 s`; L2 block time `200 ms` (`5 blocks/s`); observed live L2 block gas limit `6,000,000` (`30M gas/s`); `BASE_NODE_VERIFIER_L1_CONFS=1`; batcher flags `--max-pending-transactions=8 --max-channel-duration=2 --poll-interval=1 --sub-safety-margin=0 --num-confirmations=1` (optimized batcher runs added `--brotli-quality=4`).
- **Node build profile:** Both baseline (`localhost/base:pq-multi`) and optimized (`localhost/base:pq-opt`) node containers ran `--dev` profile `bin/base` binaries for apples-to-apples before/after comparison. Release-mode `lean_sphincs::verify` throughput was measured only standalone on the host (Section 6), not inside the container node.
- **Zero-retry admission harness ([pq_benchmark.py](etc/scripts/devnet/frames/pq_benchmark.py)):** Pre-signed `PQS1` transactions (`~85,000` gas limit each) across `160` unique deployed contract accounts (all owned by one 36-byte `leanSPHINCS` key), sent once via `eth_sendRawTransaction` with **no retries**. The first rejected transaction for a sender is counted as a **primary reject**; subsequent pre-signed nonces from that same sender are counted as **cascading rejects**.
- **Artifact / binary provenance & teardown:**
  - The 6 completed optimized burst sweeps (`/tmp/pqopt/opt_results.json`) ran against `localhost/base:pq-opt` + `opt-batcher` (before `PROVE_LOCK` was added to `crates/consensus/protocol/src/pq.rs`).
  - The timed-out 12,000-tx run logged batcher channel data under `opt-batcher-v2` (with `PROVE_LOCK`, `/tmp/pqopt/batcher-opt-v2.log`).
  - The `CachedFrameFees` struct refactor in `crates/execution/txpool/src/{validator,lib}.rs` (replacing the 6-tuple in the 8-head ring cache) was clippy-checked and unit-tested after `localhost/base:pq-opt` was built; `localhost/base:pq-opt` was not rebuilt afterwards.
  - All temporary benchmark containers (`pqopt-*`, `pqopt-cold-client`) and the host batcher (`opt-batcher-v2`) were stopped and removed after testing. Paths under `/tmp/pqopt/` refer to the original local run, not repository files.

---

## 2. Clean Regime Separation: 9-Blob Baseline vs 21-Blob Control vs Optimized Burst Sweeps

All rows below are **completed runs** with verified warm-validator peerless receipt parity (`val_peers=(0,0)`). Burst `safe_tps_wall = verified_txs / (send_s + drain_s)` includes the fixed channel-timeout and L1-confirmation drain tail (`44–88 s`) and is **not** a steady-state sustained safe TPS measurement.

| Regime (Artifact) | L1 Blob Cap | Prover / Target | Workload | Verified Txs | Drain / Run Wall | L1 Blobs (Peak/Blk) | Compressed DA | L1 Blob Usable (Raw) | RPC p95 |
|---|---:|---|---|---:|---:|---:|---:|---:|---:|
| **9-blob baseline** (`baseline.json`, `pq_load.py` w/ retry) | 9 (BPO2 target 14) | `StableProver`, `TARGET=128`, `MAX_BLOCKS=128` | 40 TPS × 30s (12 accts) | 1,200 / 1,200 | `57.37 s` / `87.37 s`* | `25` (`<=9`) | `2,453.8 B/tx` | `2,709.3 B/tx` (`2,730.7 B/tx`) | not recorded |
| **9-blob baseline** (`baseline.json`, `pq_load.py` w/ retry) | 9 (BPO2 target 14) | `StableProver`, `TARGET=128`, `MAX_BLOCKS=128` | 80 TPS × 30s (12 accts) | **failed** (`31` claims) | aborted | `2` | n/a | n/a | n/a |
| **9-blob baseline** (`prep80/80.raw`, `6` stale retries) | 9 (BPO2 target 14) | `StableProver`, `TARGET=128`, `MAX_BLOCKS=128` | 80 TPS × 30s (48 accts) | 2,400 / 2,400 | `87.81 s` / `118.62 s` | `46` (`9`) | `2,339 B/tx` | `2,492 B/tx` | `40.68 ms` |
| **21-blob L1 control** (`b21_ctrl.json`, unmodified binaries) | 21 (BPO2 target 14) | `StableProver`, `TARGET=128`, `MAX_BLOCKS=128` | 80 TPS × 30s (48 accts) | 2,400 / 2,400 | `57.86 s` / `88.56 s` | `45` (**`18`** at L1 #220) | not re-parsed | `2,438.3 B/tx` | not recorded |
| **Optimized burst** (`opt_results.json`, 0 retries) | 21 (BPO2 target 14) | `ExperimentalProver`, `TARGET=2048`, `MAX_BLOCKS=255`, Brotli-4 | 40 TPS × 30s (160 accts) | 1,200 / 1,200 | `51.63 s` / `81.62 s` | `4` (`2`) | `391.1 B/tx` | `433.5 B/tx` | `11.26 ms` |
| **Optimized burst** (`opt_results.json`, 0 retries) | 21 (BPO2 target 14) | `ExperimentalProver`, `TARGET=2048`, `MAX_BLOCKS=255`, Brotli-4 | 80 TPS × 30s (160 accts) | 2,252 / 2,252 | `51.90 s` / `81.90 s` | `6` (`3`) | `266.1 B/tx` | `346.5 B/tx` | `10.79 ms` |
| **Optimized burst** (`opt_results.json`, 0 retries) | 21 (BPO2 target 14) | `ExperimentalProver`, `TARGET=2048`, `MAX_BLOCKS=255`, Brotli-4 | 100 TPS × 30s (160 accts) | 2,839 / 2,839 | `44.09 s` / `74.09 s` | `6` (`3`) | `249.2 B/tx` | `274.8 B/tx` | `10.50 ms` |
| **Optimized burst** (`opt_results.json`, 0 retries) | 21 (BPO2 target 14) | `ExperimentalProver`, `TARGET=2048`, `MAX_BLOCKS=255`, Brotli-4 | 200 TPS × 30s (160 accts) | 5,541 / 5,541 | `48.40 s` / `78.41 s` | `10` (`6`) | `214.8 B/tx` | `234.7 B/tx` | `11.50 ms` |
| **Optimized burst** (`opt_results.json`, 0 retries) | 21 (BPO2 target 14) | `ExperimentalProver`, `TARGET=2048`, `MAX_BLOCKS=255`, Brotli-4 | 300 TPS × 20s (160 accts) | 4,988 / 4,988 | `53.21 s` / `73.22 s` | `8` (`5`) | `193.3 B/tx` | `208.6 B/tx` | `14.81 ms` |
| **Optimized burst** (`opt_results.json`, 0 retries) | 21 (BPO2 target 14) | `ExperimentalProver`, `TARGET=2048`, `MAX_BLOCKS=255`, Brotli-4 | 400 TPS × 20s (160 accts) | 6,335 / 6,335 | `71.23 s` / `91.25 s` | `12` (`6`) | `201.1 B/tx` | `246.3 B/tx` | `40.50 ms` |

\* `baseline.json` `wall_s = 116.69 s` included account deployment before the 30s load window; `30.0 s + 57.37 s = 87.37 s` was load + drain.

### 21-Blob L1 Protocol Verification
- `etc/docker/docker-compose.yml` raises Reth L1 `--builder.max-blobs` to `21` (BPO2 max; target `14`; slot time unchanged at `12 s`) and appends Lighthouse Fulu `BLOB_SCHEDULE: [{EPOCH: 0, MAX_BLOBS_PER_BLOCK: 21}]` to `cl/config.yaml` during `setup-devnet` (Lighthouse v8.2.2 ignores `MAX_BLOBS_PER_BLOCK_FULU` alone).
- The 21-blob unmodified control run (`b21_ctrl.json`) verified canonical inclusion of **18 blobs in L1 block `#220`** (`14` blobs in L1 block `#219`), `45` total blobs across `20` L1 txs, `2,400/2,400` warm peerless validator receipt parity (`val_peers=(0,0)`), and drain time dropping from `87.81 s` (9-blob) to `57.86 s` (21-blob) with unchanged node/batcher binaries.

---

## 3. Mempool Admission Diagnosis & Zero-Retry Measurements

### Diagnosed Bottlenecks Behind the Baseline 80 TPS Failure
1. **Generator / sender count vs EIP-8141 reservation rule (generator limit):** Reth's `FrameReservations` allows at most one pending EIP-8141 frame transaction per sender (`12 accounts × 5 blocks/s = 60 TPS`). Exceeding 60 TPS with 12 accounts causes sender nonce `k+1` to validate against pre-`k` state (`EIP-8141 public mempool policy: validation prefix execution failed`). Expanding to `>= 48` (and `160`) unique senders eliminated primary prefix failures across all completed sweeps (`0` primary prefix failures in `26,600` offered txs).
2. **Synchronous per-tx `redb` fsync on ingress (`PqSidecars::admit`):** Previously committed and fsynced every incoming PQ sidecar before pool submission, driving RPC p95 to `40.68 ms` at 80 TPS and persisting rejected transactions to disk.
   - **Implemented (`crates/consensus/protocol/src/sidecars.rs`, `crates/execution/rpc/src/eth/transaction.rs`):** Two-phase `verify_transport` (on `spawn_blocking`) -> `stage_local` (in-memory `hot` `RwLock<HashMap>`) -> `send_pool_transaction` -> `commit_local` (background `pq-sidecar-writer` thread group-committing up to `4,096` ops per `redb` transaction, with `flush()` before `prune` and drop) or `unstage_local` on rejection.
3. **Global mutex contention in `PqAuth` (`crates/common/consensus/src/pq.rs`):** Replaced `Mutex<BTreeSet<B256>>` (`CAPACITY = 8,192`) with `RwLock<HashSet<B256>>` (`CAPACITY = 262,144`) and split per-tx `MAX_TX_CLAIMS = 256` from aggregate `PqAuth::MAX = 4,096`.
4. **Per-block full-pool frame revalidation (`crates/execution/txpool/src/validator.rs`):** Implemented `TransactionValidator::frame_validation_context` backed by a bounded 8-head `CachedFrameFees` ring cache so unaffected EIP-8141 transactions skip full revalidation on 200ms blocks when Base L1/operator fee inputs and spec are unchanged.

### Completed Zero-Retry Admission Sweeps (`opt_results.json`, Fail-Fast, No Sleeps)

| Offered Rate | Offered | Accepted & Sequenced | Accepted TPS | Burst `safe_tps_wall` | Primary Rejects (`stale head`) | Cascading Rejects (`validation prefix execution failed`) | RPC p50 | RPC p95 | RPC p99 | RPC Max |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 40 TPS × 30s | 1,200 | 1,200 | 40.01 | 14.70 | `0` (`0.00%`) | `0` | `9.44 ms` | `11.26 ms` | `13.74 ms` | `18.13 ms` |
| 80 TPS × 30s | 2,400 | 2,252 | 75.07 | 27.50 | `10` (`0.42%`) | `138` | `8.31 ms` | `10.79 ms` | `12.33 ms` | `35.80 ms` |
| 100 TPS × 30s | 3,000 | 2,839 | 94.64 | 38.32 | `9` (`0.30%`) | `152` | `7.97 ms` | `10.50 ms` | `11.51 ms` | `45.06 ms` |
| 200 TPS × 30s | 6,000 | 5,541 | 184.64 | 70.67 | `16` (`0.27%`) | `443` | `8.73 ms` | `11.50 ms` | `24.28 ms` | `72.03 ms` |
| 300 TPS × 20s | 6,000 | 4,988 | 249.28 | 68.12 | `40` (`0.67%`) | `972` | `9.48 ms` | `14.81 ms` | `47.73 ms` | `85.54 ms` |
| 400 TPS × 20s | 8,000 | 6,335 | 316.38 | 69.42 | `54` (`0.68%`) | `1,611` | `16.26 ms` | `40.50 ms` | `122.82 ms` | `214.58 ms` |

- Across all 6 completed sweeps (`23,155` accepted/sequenced transactions), `reverted_txs = 0`, `missing_txs = 0`, and `validator_mismatches = 0` against the warm peerless validator (`8545`).
- **Observed head-transition timing diagnostic:** In a separate zero-retry 200 TPS × 10s diagnostic (`2,000` txs, `53` observed `eth_blockNumber` changes polled every `5 ms`), `16` primary `"stale head"` rejects (`0.80%`) occurred; their client completion timestamps fell `[0.3, 0.4, 0.4, 0.5, 0.9, 0.9, 1.2, 1.9, 2.2, 2.3, 2.6, 2.9, 3.9, 4.4, 6.4, 7.0]` ms from the nearest observed `eth_blockNumber` change.
- **Architectural note:** Upstream Reth's `validate_frame_transaction` (`reth-transaction-pool/src/validate/frame.rs:88`) reads `client.latest_header()`, while `FrameReservations` checks `metadata.head_hash == self.head_hash` updated asynchronously via `CanonStateNotification`. Base keeps **fail-fast admission with zero artificial wait** (`crates/execution/txpool/src/pool.rs` unmodified) rather than delaying searchers; eliminating the remaining head-transition race cleanly requires an upstream Reth change to validate against a consistent pool head snapshot or update `FrameReservations` atomically with head visibility.

---

## 4. Batcher, Proving & L1 DA Changes + Partial Log Data from Timed-Out 12,000-Tx Run

### Implemented Batcher & Protocol Changes
1. **Prover upgrade (`crates/consensus/protocol/src/pq.rs`):** Switched `devnet-pq` from `StableProver` to `ExperimentalProver` (`experimental_lean_vm_core`, leanVM rev `c61a17c`).
2. **Channel sizing & adaptive STARK rate (`crates/common/consensus/src/pq.rs`, `crates/consensus/protocol/src/pq.rs`, `crates/batcher/encoder/src/channel.rs`):** Raised `PqAuth::MAX` to `4,096`, `Channel::TARGET_CLAIMS` to `2,048`, and `PqBatch::MAX_BLOCKS` to `255`; set adaptive `log_inv_rate` (`<= 256 => 3`, `257..=1024 => 2`, `> 1024 => 1`), shrinking a 2-tx PQ channel from 2 blobs to 1 blob.
3. **Bounded pipelining & `PROVE_LOCK` (`crates/batcher/encoder/src/encoder.rs`, `crates/consensus/protocol/src/pq.rs`, `crates/batcher/core/src/driver.rs`, `crates/batcher/service/src/service.rs`):** Pipelined up to `MAX_PROVING_CHANNELS = 2` with FIFO finalization, increased sidecar RPC concurrency from `.buffered(8)` to `.buffered(32)`, lowered driver `encoding_pending()` wakeup from `100 ms` to `5 ms`, and serialized `aggregate::<ExperimentalProver>` with `PROVE_LOCK` so sidecar fetch/decode/verify overlaps without in-process global-pool contention.
4. **Compression:** Operated optimized host batcher with `--brotli-quality=4`.

### Partial Channel Log Observations from Timed-Out 12,000-Offered Run (`opt-batcher-v2.log`)
**Important caveat:** The `200 TPS × 60s` (`12,000` offered txs) Python harness **timed out at `420 s`** after spending `299.9 s` pre-signing transactions. It **did not** finish draining, **did not** write `sustained200_60s.json`, and **did not** measure RPC latencies, reject counts, safe-lag trajectories, sustained safe TPS, or per-receipt validator parity.

The only actual measurements from that run are the 6 channel close / aggregate log entries recorded by `opt-batcher-v2` (`/tmp/pqopt/batcher-opt-v2.log`):

| Logged Channel | Claims | `log_inv_rate` | `prep_ms` | `wait_ms` | `prove_ms` | `proof_bytes` | `compressed_bytes` | `compressed_bytes / claim` (derived) | Logged L1 Confirmation |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---|
| Ch 1 (`soft_target`) | 2,077 | 1 | `38 ms` | `0 ms` | `9,214 ms` | `349,856 B` | `361,786 B` | `174.2 B` | `SubmissionId(11)` L1 #209 |
| Ch 2 (`soft_target`) | 2,065 | 1 | `27 ms` | `0 ms` | `9,198 ms` | `352,064 B` | `360,940 B` | `174.8 B` | `SubmissionId(12)` L1 #210 |
| Ch 3 (`soft_target`) | 2,069 | 1 | `27 ms` | `0 ms` | `8,963 ms` | `350,112 B` | `358,949 B` | `173.5 B` | `SubmissionId(13)` L1 #211 |
| Ch 4 (`soft_target`) | 2,061 | 1 | `27 ms` | `0 ms` | `8,223 ms` | `350,336 B` | `359,084 B` | `174.2 B` | `SubmissionId(14)` L1 #212 |
| Ch 5 (`soft_target`) | 2,067 | 1 | `28 ms` | `0 ms` | `8,666 ms` | `350,816 B` | `359,519 B` | `173.9 B` | `SubmissionId(15)` L1 #212 |
| Ch 6 (`timeout` tail) | 270 | 2 | `4 ms` | `0 ms` | `618 ms` | `213,736 B` | `219,926 B` | `814.5 B` | `SubmissionId(16)` L1 #213 |

- **What these log lines do establish:** On full `~2,068`-claim channels with shared-owner pubkeys, compressed channel size was **`358,949–361,786 B`** (`173.5–174.8 B/claim`, fitting in `3` blobs = `188.7 B/claim` blob usable space, vs `2,453.8 B/tx` compressed / `2,709.3 B/tx` blob usable in the 9-blob baseline); live multi-threaded prep (`prep_ms`) was `27–38 ms`; single-channel prove time (`prove_ms`) was `8,223–9,214 ms`; `PROVE_LOCK` wait (`wait_ms`) was `0 ms` on all 6 logged channels.
- **What these log lines do NOT establish:** Sustained safe TPS, safe-head lag stability over time, zero-retry acceptance rate for that 60s run, or per-receipt parity for those `10,609` claims.
- **Unique-pubkey sensitivity (analytical bound):** Because the 160 test accounts share one 36-byte `leanSPHINCS` key, Brotli compresses the pubkey table aggressively. With distinct random 36-byte pubkeys per transaction, incompressible pubkey bytes add up to `36 B/claim` (`~210 B/claim` compressed, `~225 B/claim` blob usable).

---

## 5. Bounded Pipeline Concurrency Experiment (Standalone Host Benchmark)

Measured standalone on the M4 Max host (`RUSTFLAGS="-C target-cpu=native"`, Jemalloc, pre-cached unique real `leanSPHINCS` witnesses in `/tmp/pqopt/conc_bench`, `log_inv_rate = 1`) at a **fixed 16-thread total budget**:

| Prover & Mode | Topology | Claims / Proof | Proofs (Total Claims) | Wall Time | Throughput | Per-Proof Time | vs `1×16t` |
|---|---|---:|---:|---:|---:|---:|---:|
| `ExperimentalProver` (isolated procs) | `1 × 16t` | 256 | 8 (`2,048`) | `5.828 s` | `351.4 sig/s` | `0.729 s` | `1.00×` |
| `ExperimentalProver` (isolated procs) | `2 × 8t` | 256 | 8 (`2,048`) | `4.029 s` | `508.3 sig/s` | `1.007 s` | `+44.7%` |
| `ExperimentalProver` (isolated procs) | `4 × 4t` | 256 | 8 (`2,048`) | `3.705 s` | `552.8 sig/s` | `1.853 s` | `+57.3%` |
| `ExperimentalProver` (isolated procs) | `8 × 2t` | 256 | 8 (`2,048`) | `3.700 s` | `553.5 sig/s` | `3.700 s` | `+57.5%` |
| `ExperimentalProver` (isolated procs) | `1 × 16t` | 1,024 | 4 (`4,096`) | `13.985 s` | `292.9 sig/s` | `3.496 s` | `1.00×` |
| `ExperimentalProver` (isolated procs) | `2 × 8t` | 1,024 | 4 (`4,096`) | `10.064 s` | `407.0 sig/s` | `5.032 s` | `+39.0%` |
| `ExperimentalProver` (isolated procs) | `4 × 4t` | 1,024 | 4 (`4,096`) | `7.829 s` | `523.2 sig/s` | `7.829 s` | `+78.6%` |
| `ExperimentalProver` (`1` thread) | `1 × 16t` | 1,024 | 2 (`2,048`) | `6.408 s` | `319.6 sig/s` | `3.204 s` | `1.00×` |
| `ExperimentalProver` (**2 in-proc threads**) | `1 × 16t` | 1,024 | 2 (`2,048`) | `7.155 s` | `286.2 sig/s` | `7.155 s` | **`-10.5%`** |
| `ExperimentalProver` (2 isolated procs) | `2 × 8t` | 1,024 | 2 (`2,048`) | `4.451 s` | `460.1 sig/s` | `4.451 s` | `+44.0%` |
| `ExperimentalProver` (isolated procs) | `1 × 16t` | 2,048 | 2 (`4,096`) | `14.019 s` | `292.2 sig/s` | `7.010 s` | `1.00×` |
| `ExperimentalProver` (isolated procs) | `2 × 8t` | 2,048 | 2 (`4,096`) | `9.421 s` | `434.8 sig/s` | `9.421 s` | `+48.8%` |
| `ExperimentalProver` (isolated procs) | `4 × 4t` | 2,048 | 4 (`8,192`) | `25.122 s` | `326.1 sig/s` | `25.122 s` | `+11.6%` |
| `StableProver` (isolated procs) | `1 × 16t` | 256 | 4 (`1,024`) | `4.684 s` | `218.6 sig/s` | `1.171 s` | `1.00×` |
| `StableProver` (isolated procs) | `2 × 8t` | 256 | 4 (`1,024`) | `3.568 s` | `287.0 sig/s` | `1.784 s` | `+31.3%` |
| `StableProver` (isolated procs) | `4 × 4t` | 256 | 4 (`1,024`) | `3.404 s` | `300.8 sig/s` | `3.404 s` | `+37.6%` |
| `StableProver` (isolated procs) | `1 × 16t` | 1,024 | 2 (`2,048`) | `9.171 s` | `223.3 sig/s` | `4.585 s` | `1.00×` |
| `StableProver` (isolated procs) | `2 × 8t` | 1,024 | 2 (`2,048`) | `8.345 s` | `245.4 sig/s` | `8.345 s` | `+9.9%` |

- **Measured prep cost:** Single-threaded `lean_sphincs::verify` on `2,048` claims took `247.71 ms` (`0.121 ms/sig`) on the host release build; live multi-threaded `prep_ms` inside `opt-batcher-v2` was `27–38 ms` for `~2,068` claims.
- **Intra-proof vs inter-proof takeaway:** Both `StableProver` and `ExperimentalProver` (`experimental_prover/parallel/src/lib.rs:104,139`) use a single process-global `static POOL` with `dispatch: Mutex<()>`. Running two proofs in-process (`exp_inproc2`) reduced throughput by `10.5%` (`286.2` vs `319.6 sig/s`), justifying `PROVE_LOCK` inside a single batcher process. Scaling inter-proof concurrency on the same 16 cores requires isolated processes (`+39%` to `+79%`, peaking at `523.2 sig/s` for `4×4t @ 1024` and `434.8 sig/s` for `2×8t @ 2048`, before dropping to `326.1 sig/s` at `4×4t @ 2048`).

---

## 6. Analytical Stage-by-Stage Capacity Estimates (Not Yet End-to-End Measured)

The following ceilings are **calculations from measured component numbers**, not end-to-end live measurements:

| Pipeline Stage | Basis (Measured Input) | Estimated Ceiling |
|---|---|---|
| L1 DA (21 blobs / 12s = `227.5 KB/s`; target 14 = `151.7 KB/s`) | `175–210 B/tx` compressed (`189–225 B/tx` blob usable) | `~1,010–1,200 TPS` at 21 blobs (`~675–800 TPS` at 14-blob target) |
| L2 block gas limit (`6,000,000` gas / `200 ms` = `30M gas/s`) | `~85,000` gas/tx workload | `~350 TPS` (requires `--builder.gaslimit >= 14M` for 800 TPS) |
| Single-process batcher proving (`ExperimentalProver`) | `292 sig/s` standalone (`1×16t @ 2048`); `8.22–9.21 s` per `~2,068` claims live (`~225–251 sig/s`) | `~225–290 TPS` single-process; `~435–523 TPS` estimated with isolated multi-process provers on 16 cores |
| Container node admission (`--dev` build) | Observed `316.38` accepted TPS at 400 offered TPS (`p95 = 40.50 ms`) | Saturates around `~320–400 TPS` in debug; release-build node admission was **not** benchmarked live |

---

## 7. Cold L1-Only Replay Check & Automated Verification

### Sampled Cold Empty-Datadir Replay (`pqopt-cold-client`)
- Booted `localhost/base:pq-opt` (`pqopt-cold-client`) from an **empty `/data` directory** on `pqopt-replay` (`EL=0, CL=0` peers verified after sync).
- Derived from genesis through `safe_l2.number = 16,718` (`>=` target `#16,576`, covering L1 blocks `#1..=#215`) in `160.3 s`.
- **What was checked (sampled headers, NOT all-receipt verification):** Compared `hash`, `stateRoot`, `receiptsRoot`, and `transactionsRoot` across sequencer (`7545`), warm peerless validator (`8545`), and cold validator (`9545`) on **15 sampled blocks** (`100, 101, 1184, 1334, 2264, 2414, 3444, 3594, 4440, 4590, 5615, 5715, 7140, 7240, 16576`), all matching bit-for-bit up to `#16576` (`0x934d59181f1225ed23559050488c586b77ba45d93232d0a03759e6a16013e54c`). Individual transaction receipts were **not** queried on `pqopt-cold-client`.

### Automated Tests & Static Checks Passed
- `cargo test -p base-protocol --features pq-sidecars,devnet-pq sidecars` (3/3 passed, including `staged_sidecar_is_visible_unstaged_on_reject_and_durable_on_commit`)
- `cargo test -p base-protocol --features pq-sidecars,devnet-pq pq` (2/2 passed)
- `cargo test -p base-execution-txpool --lib validator::tests` (3/3 passed, including `frame_validation_context_reuses_when_l1_fees_unchanged_and_revalidates_on_change`)
- `cargo test -p base-batcher-encoder --test encoder` (50/50 passed, including `pq_pipeline_overlaps_next_channel_while_proving_and_bounds_in_flight` and `zenith_pq_aggregate_derives_exact_transactions_from_blobs`)
- `cargo clippy` (`-D warnings`) clean on `base-common-consensus --lib`, `base-protocol --features pq-sidecars,devnet-pq --lib --tests`, `base-execution-txpool --lib`, `base-execution-rpc --lib`, `base-batcher-{encoder,core,service} --lib --tests`; `cargo check --locked -p base-frame-aggregation` clean; `./etc/scripts/ci/check-crate-deps.sh` passed.

---

## 8. Untested Gates & Remaining Gaps

1. **Completed sustained (`>= 60 s`) steady-state safe-TPS and safe-lag run:** The 12,000-offered run timed out at `420 s` after `299.9 s` of pre-signing; no completed steady-state sustained safe-TPS run with verified safe-head lag and per-receipt parity exists yet.
2. **Live `400–800+` TPS sustained run:** Requires raising `--builder.gaslimit` above `6M`, building the node container in `--release`, and integrating multi-process prover workers (or dedicated prover nodes) beyond single-process `ExperimentalProver`.
3. **Post-refactor container rebuild + `opt-batcher-v2` full sweep:** `localhost/base:pq-opt` was not rebuilt after the `CachedFrameFees` refactor, and the 6 completed `opt_results.json` sweeps predated adding `PROVE_LOCK`.
4. **Full per-receipt cold replay verification:** Cold replay checked 15 sampled block headers (including chain tip `#16576`), not every block's individual RPC transaction receipts.
5. **Upstream Reth head-transition race fix:** Fail-fast admission still exhibits `0.27%–0.80%` primary `"stale head"` rejects at `80–400 TPS` (without sleeps or retries); removing that window without waiting requires an upstream Reth pool/validator head-snapshot change.
6. **Full workspace CI & SP1 execution proving:** Full workspace `cargo test` / `just ci` was not run (`cargo clippy --all-targets` on `base-common-consensus` hits a pre-existing `Sealed<TxDeposit>: arbitrary::Arbitrary` bound in `envelope.rs:26`), and SP1 ZK execution proving remains deferred.
